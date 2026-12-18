//! Gemini / CRAGGemini WAF v2 pre-sanitizer (`GeminiWafPreSanitizer`).
//!
//! Strictly enforces the C5 locked 6-stage canonical execution pipeline on per-attempt [`AttemptDraft`]:
//! - **Hard Exemption**: `ctx.is_exempt_api_direct()` immediately returns `Ok(())` without cloning
//!   or mutating any section of `AttemptDraft`.
//! - **Step A (Classify & `agy_cli` strip)**: captures `had_caller_leading_system` (excluding
//!   any operator `global_prompt`), detects compact-request exemptions, and strips official
//!   Antigravity/CLI `<identity>` headers BEFORE WAF alters identities.
//! - **Step B1 (Policy pre-WAF)**: runs `KeywordReplace` (`craggemini_system_prompt_rules`) and
//!   directive `replacement-rules` strictly on caller `Leading` directives, applies `StrictPure`
//!   strip, and inserts operator `global_prompt` as a distinctly tracked `Leading` directive.
//! - **Step C (Transport hygiene & DataURL image promotion)**: strips ANSI escapes and illegal
//!   `Cc` control chars; promotes validated `>= 8192B` `data:image/*;base64,...` inline URLs in
//!   `User` text items into `FlatBlock::Media` (up to 16 images / 15 MiB) and folds over-limit or
//!   non-user data URLs into safe text placeholders.
//! - **Step D (WAF 429 v2 three-track + Tools scrubbing)**: freezes KV-Cache prefix boundary at
//!   `first_assistant`, applies `Header` / `System` / `Anchored` + `Tools` tracks (and `All`-scoped
//!   `replacement-rules`), scrubs ALL `Leading` directives (`global_prompt` + caller system) with
//!   `deconflict_system_host_tags`, and guards Turn-1 user prose via `had_caller_leading_system`.
//! - **Step B2 (Place post-WAF)**: when effective placement is `UserAttachment` (and not compact
//!   exempt), drops empty post-WAF caller `Leading` directives, escapes inner
//!   `<system_prompt>` wrapper tags (configurable), checks the Turn-1 `190 KB` UTF-8 budget, and relocates
//!   caller system into a distinct Turn-1 `FlatItem` after leading `ToolResult` blocks.
//! - **Step E (Post-processing)**: runs AFTER `Place` to prune empty blocks with `AfterItem` index
//!   remapping, hoist `Thinking` blocks first within each `Assistant` turn, and resolve agy bridge
//!   `toolSummary` parameter collisions in `draft.id_map`.

use crate::{PlatformPreSanitizer, SanitizeError};
use aho_corasick::AhoCorasick;
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, DirectiveOrigin, DirectivePos, FenceProtectionMode, FlatBlock, FlatItem,
    FlatMedia, FlatRole, FlatTextVisitor, MediaKind, MediaSource, OfficialHarnessKind, SealedBlob,
    SlotContext, SystemDirective, TargetChannel, TextVisitorScope, ToolChoice, VendorProto,
    transform_with_protection,
};
use parking_lot::Mutex;
use regex::{Captures, Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

/// Production-verified neutral identity target (#14 / #18: never leaks official Antigravity text).
pub const GEMINI_NEUTRAL_IDENTITY: &str = "You are a coding assistant.";

/// Canonical replacement identity for OpenClaw / Hermes third-party harnesses.
pub const GEMINI_ANTIGRAVITY_CLI_IDENTITY: &str = "You are a coding assistant in Antigravity CLI.";

/// Canonical replacement identity for `<competitor>-harness` (e.g. `deepseek-harness`) declarations.
pub const GEMINI_ANTIGRAVITY_HARNESS_IDENTITY: &str = "You are a coding assistant in Antigravity.";

/// Default single brand-neutral custom agent profile slug for `acp_custom_agent_v1`
/// (`system_prompt_mode=zero`). Regular slug without `crag` or third-party vendor/CLI names.
pub const CUSTOM_AGENT_DEFAULT: &str = "coding-agent";

/// `agy` reserved names plus legacy profile aliases that always mean "the default agent".
/// Shared vectors: `test/fixtures/gemini-custom-agent-profile-golden.json`.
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

/// Why a custom agent profile slug is unusable: `"format"` (not `[a-z0-9][a-z0-9_-]{0,63}`),
/// `"reserved"` (reserved name / legacy alias / `coordinator-*`) or `"brand"` (`crag` or a
/// third-party brand token). `None` means usable. Mirrors Node `cragGeminiCustomAgentProfileProblem`.
pub fn custom_agent_profile_problem(raw: &str) -> Option<&'static str> {
    let slug = raw.trim();
    if slug.is_empty() || slug.len() > 64 {
        return Some("format");
    }
    let bytes = slug.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return Some("format");
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return Some("format");
    }
    if CUSTOM_AGENT_RESERVED_NAMES.contains(&slug) || slug.starts_with("coordinator-") {
        return Some("reserved");
    }
    if CUSTOM_AGENT_FORBIDDEN_TOKENS
        .iter()
        .any(|tok| slug.contains(tok))
    {
        return Some("brand");
    }
    None
}

/// Validate a custom agent profile slug: regular `[a-z0-9][a-z0-9_-]{0,63}`, not reserved,
/// and free of `crag` or third-party brand tokens.
pub fn is_valid_custom_agent_profile(raw: &str) -> bool {
    custom_agent_profile_problem(raw).is_none()
}

/// Read-path normalizer for `routing.compatibility.craggemini_custom_agent_profile`: empty,
/// invalid, reserved or brand-tainted values fail safe back to [`CUSTOM_AGENT_DEFAULT`].
///
/// Shares the exact contract with Node `normalizeCragGeminiCustomAgentProfile`.
pub fn normalize_custom_agent_profile(raw: &str) -> String {
    if is_valid_custom_agent_profile(raw) {
        raw.trim().to_owned()
    } else {
        CUSTOM_AGENT_DEFAULT.to_owned()
    }
}

fn default_custom_agent_profile() -> String {
    CUSTOM_AGENT_DEFAULT.to_owned()
}

fn de_custom_agent_profile<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.map_or_else(default_custom_agent_profile, |s| {
        normalize_custom_agent_profile(&s)
    }))
}

/// Per-track character scan window for Pi agent `codemode -> codem0de` neutralization.
pub const PI_CODEMODE_SCAN_MAX_CHARS: usize = 20_000;

/// Minimum base64 payload byte length before inline `data:...;base64,...` URLs are promoted/folded.
pub const DEFAULT_TEXT_DATA_URL_MIN_BYTES: usize = 8_192;

/// Maximum promoted inline base64 images per request.
pub const MAX_TEXT_DATA_URL_ATTACHMENTS: usize = 16;

/// Maximum total base64 payload bytes promoted into `FlatBlock::Media` per request (15 MiB).
pub const MAX_TEXT_DATA_URL_ATTACHED_BYTES: usize = 15 * 1024 * 1024;

/// Maximum active custom `replacement-rules` evaluated per request.
pub const MAX_REPLACEMENT_RULES: usize = 64;

/// Hard byte ceiling (`256 KiB`) for any single field produced by custom `replacement-rules`.
pub const MAX_REPLACEMENT_OUTPUT_BYTES: usize = 256 * 1024;

/// Hard byte ceiling (`512 KiB`) for inbound `craggemini_system_prompt_rules` (`keyword_replace`).
pub const MAX_INBOUND_SYSTEM_PROMPT_BYTES: usize = 512 * 1024;

/// Maximum matches evaluated per inbound `craggemini_system_prompt_rules` pass.
pub const MAX_INBOUND_SYSTEM_RULE_MATCHES: usize = 512;

/// Maximum global `craggemini_system_prompt` length in Unicode scalar values.
pub const MAX_GLOBAL_SYSTEM_PROMPT_CHARS: usize = 32_768;

const CODE_PLACEHOLDER_PREFIX: &str = "__PROMPT_SANITIZER_CODE_BLOCK_";

/// Outbound semantic normalization mode (`routing.compatibility.craggemini_prompt_normalization`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptNormalizationMode {
    /// Scrubs system directives, Turn 1 leading/anchored system blocks, Turn 2+ `<system-*>`
    /// envelopes, and tool descriptions, while leaving ordinary user prose untouched.
    #[default]
    Auto,
    /// Also scrubs client/vendor persona declarations in ordinary user prose outside fenced code.
    Strict,
    /// Disables semantic/identity normalization (retaining optional billing strip & custom rules).
    Off,
}

/// Inbound system prompt policy mode (`routing.compatibility.craggemini_inbound_system_mode`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboundSystemMode {
    #[default]
    Default,
    /// Strips caller-supplied inbound `systemInstruction` / leading system directives completely.
    StrictPure,
    /// Applies `system_prompt_rules` (`craggemini_system_prompt_rules`) strictly to inbound
    /// `Leading` system directives before prepending `global_prompt`.
    KeywordReplace,
}

/// Action for an inbound `craggemini_system_prompt_rules` or `waf_sanitizer.custom_rules` entry.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    #[default]
    Remove,
    Replace,
}

/// Inbound `craggemini_system_prompt_rules` entry (`keyword_replace` mode).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct InboundSystemPromptRule {
    #[serde(default)]
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub match_type: ReplacementMatchMode,
    pub pattern: String,
    #[serde(default)]
    pub action: RuleAction,
    #[serde(default)]
    pub replacement: String,
    #[serde(default)]
    pub case_sensitive: bool,
}

/// Scope for `routing.gemini.waf_sanitizer.custom_rules`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WafCustomRuleScope {
    #[default]
    All,
    Prompt,
    Tools,
}

/// Custom rule entry in `routing.gemini.waf_sanitizer.custom_rules`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WafCustomRule {
    #[serde(default)]
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub scope: WafCustomRuleScope,
    #[serde(default)]
    pub match_type: ReplacementMatchMode,
    pub pattern: String,
    #[serde(default = "default_replace_action")]
    pub action: RuleAction,
    #[serde(default)]
    pub replacement: String,
    #[serde(default)]
    pub case_sensitive: bool,
}

const fn default_replace_action() -> RuleAction {
    RuleAction::Replace
}

/// CTF / dual-use security boilerplate strip policy (`waf_sanitizer.strip_ctf_policy`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CtfPolicyStripMode {
    Off,
    HarnessOnly,
    Auto,
    #[default]
    All,
}

/// Inline `data:...;base64,...` handling mode (`waf_sanitizer.text_data_url_mode`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataUrlMode {
    /// Promote valid user inline images to `FlatBlock::Media` and fold non-user/over-limit URLs.
    #[default]
    Attach,
    /// Fold all `>= min_data_url_bytes` data URLs into compact length placeholders.
    Omit,
    /// Leave inline data URLs untouched.
    Keep,
}

/// Default single-request Turn-1 UTF-8 byte ceiling on CRAGGemini ACP (`config/agy-acp-spec.json`).
pub const DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES: usize = 190_000;

/// Inbound system prompt placement policy (`routing.compatibility.craggemini_system_placement`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum SystemPlacementMode {
    /// Keep leading directives in `systemInstruction` (`directives`, canonical `"system_prompt_append"`).
    System,
    /// Relocate caller leading directives into `<system_prompt>` (see [`GeminiWafConfig::system_prompt_tag`])
    /// on the first `User` turn (`"contents"`, default).
    #[default]
    UserAttachment,
    /// Strip caller leading directives completely (retaining optional `global_prompt`, `"strip"`).
    Strip,
}

impl SystemPlacementMode {
    /// Returns the canonical SSOT policy name for this placement mode.
    pub const fn as_canonical_str(self) -> &'static str {
        match self {
            Self::System => "system_prompt_append",
            Self::UserAttachment => "contents",
            Self::Strip => "strip",
        }
    }

    /// Parses canonical SSOT policy strings and legacy aliases.
    pub fn from_policy_str(raw: &str, allow_strip: bool) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "contents" | "user_attachment" | "userattachment" | "attach" | "user_contents" => {
                Self::UserAttachment
            }
            "strip" | "stripped" | "drop" | "none" | "strict_pure" if allow_strip => Self::Strip,
            "system_prompt_append" | "system" | "append" | "system_instruction" => Self::System,
            _ => Self::UserAttachment,
        }
    }
}

impl std::fmt::Display for SystemPlacementMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_canonical_str())
    }
}

impl Serialize for SystemPlacementMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_canonical_str())
    }
}

impl<'de> Deserialize<'de> for SystemPlacementMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Option::<String>::deserialize(deserializer)?;
        Ok(match raw.as_deref() {
            Some(s) => Self::from_policy_str(s, true),
            None => Self::UserAttachment,
        })
    }
}

/// Optional slash-command escaping policy for user prompts (`U+200B` zero-width prefix).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlashEscapeMode {
    #[default]
    None,
    /// Escape leading `/command` at line start outside fenced code (`\u{200B}/command`).
    CliLeading,
    /// Escape any whitespace-preceded `/...` token outside fenced code (`\u{200B}/...`).
    AllWhitespacePreceded,
}

/// Target scope for custom `replacement-rules`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplacementScope {
    /// Applies only to `Leading` system directives.
    #[default]
    System,
    /// Applies to `Leading` directives, mutable conversation items, and tool descriptions.
    All,
}

/// Pattern matching mode for custom `replacement-rules`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplacementMatchMode {
    #[default]
    Literal,
    Wildcard,
    Regex,
}

/// Single RE2-compatible custom text replacement rule.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReplacementRule {
    #[serde(default)]
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub scope: ReplacementScope,
    #[serde(default)]
    pub mode: ReplacementMatchMode,
    pub pattern: String,
    #[serde(default)]
    pub flags: String,
    #[serde(default)]
    pub replacement: String,
}

const fn default_true() -> bool {
    true
}

/// Static/default configuration for [`GeminiWafPreSanitizer`].
/// Supports both production `routing.json` (`compatibility.*` + `gemini.waf_sanitizer.*`) via
/// [`GeminiWafConfig::from_routing_json`] and per-request overrides via
/// `draft.passthrough().extra_fields["gemini_inbound_policy"]`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GeminiWafConfig {
    #[serde(default)]
    pub system_placement: SystemPlacementMode,
    #[serde(default)]
    pub inbound_system_mode: InboundSystemMode,
    #[serde(default)]
    pub preserve_thought_signatures: bool,
    #[serde(default)]
    pub system_prompt_rules: Vec<InboundSystemPromptRule>,
    #[serde(default)]
    pub global_prompt: Option<String>,
    #[serde(default)]
    pub persona_preset: Option<String>,
    #[serde(default)]
    pub prompt_normalization: PromptNormalizationMode,
    #[serde(default = "default_true")]
    pub official_passthrough: bool,
    #[serde(default = "default_true")]
    pub waf_enabled: bool,
    #[serde(default = "default_true")]
    pub strip_billing_headers: bool,
    #[serde(default = "default_true")]
    pub strip_sdk_intro: bool,
    #[serde(default)]
    pub strip_ctf_policy: CtfPolicyStripMode,
    #[serde(default = "default_true")]
    pub rewrite_agent_guidelines: bool,
    #[serde(default = "default_true")]
    pub rewrite_codemode: bool,
    #[serde(default = "default_true")]
    pub sanitize_tools_description: bool,
    #[serde(default = "default_true")]
    pub tool_name_rewrite: bool,
    #[serde(default)]
    pub data_url_mode: DataUrlMode,
    #[serde(default)]
    pub waf_custom_rules: Vec<WafCustomRule>,
    #[serde(default)]
    pub escape_slashes: SlashEscapeMode,
    #[serde(default)]
    pub replacement_rules: Vec<ReplacementRule>,
    #[serde(default)]
    pub acp_admission_v1: bool,
    #[serde(default)]
    pub acp_custom_agent_v1: bool,
    #[serde(default = "default_min_data_url_bytes")]
    pub min_data_url_bytes: usize,
    /// Wrapper XML tag name used for caller system directives relocated into `contents[]`
    /// (`routing.compatibility.craggemini_system_prompt_tag`, default `system_prompt`).
    ///
    /// Deserialization and every read path funnel through [`normalize_system_prompt_tag`], so an
    /// invalid or host-reserved value fails safe back to `system_prompt` instead of emitting a
    /// malformed or spoofable envelope.
    #[serde(
        default = "default_system_prompt_tag",
        deserialize_with = "de_system_prompt_tag"
    )]
    pub system_prompt_tag: String,
    /// Zero-inject custom agent (`agy acp --agent <name>`) from
    /// `routing.compatibility.craggemini_custom_agent_profile`; always normalized via
    /// [`normalize_custom_agent_profile`] (default `coding-agent`).
    #[serde(
        default = "default_custom_agent_profile",
        deserialize_with = "de_custom_agent_profile"
    )]
    pub custom_agent_profile: String,
}

/// Default wrapper tag for caller system directives relocated into `contents[]`.
pub const DEFAULT_SYSTEM_PROMPT_TAG: &str = "system_prompt";

/// Legacy wrapper tag emitted up to `v2.0.195`. NEVER emitted outbound anymore; kept ONLY as an
/// inbound spoof-guard alias so a client literally injecting `<attached_system_prompt>` (or a
/// Turn-1 envelope left behind by an older control plane) is still detected, escaped and
/// de-duplicated instead of reaching the upstream.
pub const LEGACY_SYSTEM_PROMPT_TAG: &str = "attached_system_prompt";

/// Host-reserved tags that may NOT be reused as the wrapper tag (case-insensitive). Mirrors
/// `src/lib/gemini/inbound-system-policy.mjs` `CRAGGEMINI_SYSTEM_PROMPT_TAG_RESERVED`.
pub const RESERVED_SYSTEM_PROMPT_TAGS: &[&str] = &[
    "identity",
    "user_request",
    "user_rules",
    "user_information",
    "additional_metadata",
    "antigravity",
    "agy_internal",
    "system_prompt_boundary",
    "skills",
    "artifacts",
    "guidelines",
    "work_efficiently",
    "communication_style",
    "slash_commands",
    "messaging",
    "subagents",
    "terminal_sandbox",
    "conversation_transcript",
    "mcp_servers",
    "workflows",
    "cli_overrides",
];

fn default_system_prompt_tag() -> String {
    DEFAULT_SYSTEM_PROMPT_TAG.to_owned()
}

/// Strips whitespace plus one matched `<`/`>` pair, validates the safe-XML-identifier shape and
/// rejects host-reserved names, falling back to [`DEFAULT_SYSTEM_PROMPT_TAG`] on any violation.
///
/// Shares the exact contract with Node `normalizeCragGeminiSystemPromptTag`.
pub fn normalize_system_prompt_tag(raw: &str) -> String {
    let mut candidate = raw.trim();
    if candidate.len() >= 3 && candidate.starts_with('<') && candidate.ends_with('>') {
        candidate = candidate[1..candidate.len() - 1].trim();
    }
    if candidate.is_empty() || candidate.len() > 64 {
        return default_system_prompt_tag();
    }
    let mut chars = candidate.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !first_ok || !rest_ok {
        return default_system_prompt_tag();
    }
    let lower = candidate.to_ascii_lowercase();
    if RESERVED_SYSTEM_PROMPT_TAGS.contains(&lower.as_str()) {
        return default_system_prompt_tag();
    }
    candidate.to_owned()
}

fn de_system_prompt_tag<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.map_or_else(default_system_prompt_tag, |s| {
        normalize_system_prompt_tag(&s)
    }))
}

const fn default_min_data_url_bytes() -> usize {
    DEFAULT_TEXT_DATA_URL_MIN_BYTES
}

impl Default for GeminiWafConfig {
    fn default() -> Self {
        Self {
            system_placement: SystemPlacementMode::UserAttachment,
            inbound_system_mode: InboundSystemMode::Default,
            preserve_thought_signatures: false,
            system_prompt_rules: Vec::new(),
            global_prompt: None,
            persona_preset: None,
            prompt_normalization: PromptNormalizationMode::Auto,
            official_passthrough: true,
            waf_enabled: true,
            strip_billing_headers: true,
            strip_sdk_intro: true,
            strip_ctf_policy: CtfPolicyStripMode::All,
            rewrite_agent_guidelines: true,
            rewrite_codemode: true,
            sanitize_tools_description: true,
            tool_name_rewrite: true,
            data_url_mode: DataUrlMode::Attach,
            waf_custom_rules: Vec::new(),
            escape_slashes: SlashEscapeMode::None,
            replacement_rules: Vec::new(),
            acp_admission_v1: false,
            acp_custom_agent_v1: false,
            min_data_url_bytes: DEFAULT_TEXT_DATA_URL_MIN_BYTES,
            system_prompt_tag: default_system_prompt_tag(),
            custom_agent_profile: default_custom_agent_profile(),
        }
    }
}

impl GeminiWafConfig {
    /// Builds [`GeminiWafConfig`] from a production `routing.json` object (or wrapped `{ routing: ... }`).
    pub fn from_routing_json(routing: &Value) -> Self {
        let mut cfg = Self::default();
        let root = routing
            .get("routing")
            .filter(|v| v.is_object())
            .unwrap_or(routing);
        if let Some(obj) = root.as_object() {
            cfg.apply_policy_object(obj);
        }
        cfg
    }

    /// Applies production `routing.json` (`compatibility.*`, `gemini.waf_sanitizer.*`,
    /// `gemini.acp_spec.*`) and flat per-request policy overrides onto `self`.
    pub fn apply_policy_object(&mut self, obj: &serde_json::Map<String, Value>) {
        // 1. Nested `compatibility` section (`routing.compatibility.*`)
        if let Some(compat) = obj.get("compatibility").and_then(Value::as_object) {
            self.apply_compatibility_fields(compat);
        }
        // Also support flat `craggemini_*` keys directly on `obj`
        self.apply_compatibility_fields(obj);

        // 2. Nested `gemini.official_passthrough`, `gemini.protocols`, `gemini.waf_sanitizer`,
        //    and `gemini.acp_spec` sections
        if let Some(gem) = obj.get("gemini").and_then(Value::as_object) {
            if let Some(opt) = gem
                .get("official_passthrough")
                .or_else(|| gem.get("officialPassthrough"))
                .and_then(Value::as_bool)
            {
                self.official_passthrough = opt;
            }
            if gem
                .get("protocols")
                .and_then(Value::as_object)
                .and_then(|p| p.get("google.gemini"))
                .and_then(Value::as_object)
                .and_then(|g| g.get("mode"))
                .and_then(Value::as_str)
                .is_some_and(|m| m.trim().eq_ignore_ascii_case("convert"))
            {
                self.official_passthrough = false;
            }
            if let Some(waf) = gem.get("waf_sanitizer").and_then(Value::as_object) {
                self.apply_waf_sanitizer_fields(waf);
            }
            if let Some(acp) = gem.get("acp_spec").and_then(Value::as_object) {
                if let Some(esc) = acp.get("escape_slash_in_acp") {
                    self.escape_slashes = parse_slash_escape_mode(esc, self.escape_slashes);
                }
            }
        }
        if let Some(opt) = obj
            .get("official_passthrough")
            .or_else(|| obj.get("officialPassthrough"))
            .and_then(Value::as_bool)
        {
            self.official_passthrough = opt;
        }
        if let Some(waf) = obj
            .get("waf_sanitizer")
            .or_else(|| obj.get("wafSanitizer"))
            .and_then(Value::as_object)
        {
            self.apply_waf_sanitizer_fields(waf);
        }
        // Direct flat `waf_enabled` / `enabled` override support on `gemini_inbound_policy`
        if let Some(en) = obj.get("waf_enabled").and_then(Value::as_bool) {
            self.waf_enabled = en;
        }

        // 3. Legacy / direct test override keys (applied when explicitly present)
        if obj.get("craggemini_system_placement").is_none() {
            if let Some(sp) = obj.get("system_placement").and_then(Value::as_str) {
                self.system_placement = SystemPlacementMode::from_policy_str(sp, true);
            }
        }
        if let Some(gp) = obj
            .get("global_prompt")
            .or_else(|| obj.get("globalPrompt"))
            .and_then(Value::as_str)
        {
            self.set_clamped_global_prompt(gp);
        }
        if let Some(es) = obj
            .get("escape_slashes")
            .or_else(|| obj.get("escapeSlashes"))
            .or_else(|| obj.get("escape_slash_in_acp"))
        {
            self.escape_slashes = parse_slash_escape_mode(es, self.escape_slashes);
        }
        if let Some(rules_val) = obj.get("replacement_rules") {
            if let Ok(parsed_rules) =
                serde_json::from_value::<Vec<ReplacementRule>>(rules_val.clone())
            {
                self.replacement_rules = parsed_rules;
            }
        }
        if let Some(min_b) = obj.get("min_data_url_bytes").and_then(Value::as_u64) {
            if min_b >= 128 {
                self.min_data_url_bytes = min_b as usize;
            }
        }
        if let Some(acp_adm) = extract_acp_admission_flag(obj) {
            self.acp_admission_v1 = acp_adm;
        }
        if let Some(acp_ca) = extract_acp_custom_agent_flag(obj) {
            self.acp_custom_agent_v1 = acp_ca;
        }
    }

    fn set_clamped_global_prompt(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.global_prompt = None;
        } else {
            let clamped: String = trimmed
                .chars()
                .take(MAX_GLOBAL_SYSTEM_PROMPT_CHARS)
                .collect();
            self.global_prompt = Some(clamped);
        }
    }

    fn apply_compatibility_fields(&mut self, compat: &serde_json::Map<String, Value>) {
        if let Some(rewrite) = compat
            .get("tool_name_rewrite")
            .or_else(|| compat.get("toolNameRewrite"))
            .or_else(|| compat.get("gemini_tool_name_rewrite"))
            .and_then(Value::as_bool)
        {
            self.tool_name_rewrite = rewrite;
        }
        if let Some(preserve) = compat
            .get("craggemini_preserve_thought_signatures")
            .and_then(Value::as_bool)
        {
            self.preserve_thought_signatures = preserve;
        }
        if let Some(preset) = compat
            .get("craggemini_persona_preset")
            .or_else(|| compat.get("persona_preset"))
            .or_else(|| compat.get("preset"))
            .and_then(Value::as_str)
        {
            let norm = match preset.trim().to_ascii_lowercase().as_str() {
                "zero" | "0" | "replace" | "zero-inject" | "zero_inject" | "0-inject"
                | "0inject" => "zero",
                _ => "official_full",
            };
            self.persona_preset = Some(norm.to_owned());
        }

        if let Some(gp) = compat
            .get("craggemini_system_prompt")
            .and_then(Value::as_str)
        {
            self.set_clamped_global_prompt(gp);
        }

        if let Some(norm) = compat
            .get("craggemini_prompt_normalization")
            .or_else(|| compat.get("prompt_normalization"))
            .or_else(|| compat.get("normalization"))
            .and_then(Value::as_str)
        {
            self.prompt_normalization = match norm.trim().to_ascii_lowercase().as_str() {
                "strict" => PromptNormalizationMode::Strict,
                "off" | "false" | "0" | "none" => PromptNormalizationMode::Off,
                _ => PromptNormalizationMode::Auto,
            };
        }

        if let Some(mode_str) = compat
            .get("craggemini_inbound_system_mode")
            .or_else(|| compat.get("inbound_system_mode"))
            .or_else(|| compat.get("inboundSystemMode"))
            .and_then(Value::as_str)
        {
            match mode_str.trim().to_ascii_lowercase().as_str() {
                "strict_pure" => {
                    self.inbound_system_mode = InboundSystemMode::StrictPure;
                }
                "keyword_replace" => {
                    self.inbound_system_mode = InboundSystemMode::KeywordReplace;
                }
                _ => {
                    self.inbound_system_mode = InboundSystemMode::Default;
                }
            }
        }

        if let Some(sp_val) = compat
            .get("craggemini_system_placement")
            .or_else(|| compat.get("system_placement"))
            .or_else(|| compat.get("systemPlacement"))
        {
            match sp_val {
                Value::String(s) => {
                    self.system_placement = SystemPlacementMode::from_policy_str(s, false);
                }
                Value::Null => {
                    self.system_placement = SystemPlacementMode::UserAttachment;
                }
                _ => {}
            }
        }

        if let Some(sys_rules_val) = compat
            .get("craggemini_system_prompt_rules")
            .or_else(|| compat.get("system_prompt_rules"))
            .or_else(|| compat.get("systemPromptRules"))
            .and_then(Value::as_array)
        {
            self.system_prompt_rules = parse_inbound_system_prompt_rules(sys_rules_val);
        }

        if let Some(tag_val) = compat
            .get("craggemini_system_prompt_tag")
            .or_else(|| compat.get("system_prompt_tag"))
            .or_else(|| compat.get("systemPromptTag"))
        {
            // `Null` / invalid / host-reserved values fail safe back to `system_prompt`.
            self.system_prompt_tag = tag_val
                .as_str()
                .map_or_else(default_system_prompt_tag, normalize_system_prompt_tag);
        }

        if let Some(agent_val) = compat.get("craggemini_custom_agent_profile") {
            // `Null` / invalid / reserved / brand-tainted values fail safe back to `coding-agent`.
            self.custom_agent_profile = agent_val
                .as_str()
                .map_or_else(default_custom_agent_profile, normalize_custom_agent_profile);
        }
    }

    fn apply_waf_sanitizer_fields(&mut self, waf: &serde_json::Map<String, Value>) {
        if let Some(en) = waf.get("enabled").and_then(Value::as_bool) {
            self.waf_enabled = en;
        }
        if let Some(sb) = waf
            .get("strip_billing_headers")
            .or_else(|| waf.get("stripBillingHeaders"))
            .and_then(Value::as_bool)
        {
            self.strip_billing_headers = sb;
        }
        if let Some(sdk) = waf
            .get("strip_sdk_intro")
            .or_else(|| waf.get("stripSdkIntroLines"))
            .and_then(Value::as_bool)
        {
            self.strip_sdk_intro = sdk;
        }
        if let Some(ctf_val) = waf
            .get("strip_ctf_policy")
            .or_else(|| waf.get("stripCtfPolicy"))
        {
            self.strip_ctf_policy = match ctf_val {
                Value::Bool(false) => CtfPolicyStripMode::Off,
                Value::Bool(true) => CtfPolicyStripMode::All,
                Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "false" | "off" | "0" | "none" => CtfPolicyStripMode::Off,
                    "harness_only" => CtfPolicyStripMode::HarnessOnly,
                    "auto" => CtfPolicyStripMode::Auto,
                    _ => CtfPolicyStripMode::All,
                },
                _ => self.strip_ctf_policy,
            };
        }
        if let Some(rag) = waf
            .get("rewrite_agent_guidelines")
            .or_else(|| waf.get("rewriteAgentGuidelines"))
            .and_then(Value::as_bool)
        {
            self.rewrite_agent_guidelines = rag;
        }
        if let Some(rcm) = waf
            .get("rewrite_codemode")
            .or_else(|| waf.get("rewriteCodemode"))
            .and_then(Value::as_bool)
        {
            self.rewrite_codemode = rcm;
        }
        if let Some(std_flag) = waf
            .get("sanitize_tools_description")
            .or_else(|| waf.get("sanitizeToolsDescription"))
            .and_then(Value::as_bool)
        {
            self.sanitize_tools_description = std_flag;
        }
        if let Some(dum) = waf
            .get("text_data_url_mode")
            .or_else(|| waf.get("data_url_mode"))
            .or_else(|| waf.get("dataUrlMode"))
            .and_then(Value::as_str)
        {
            self.data_url_mode = match dum.trim().to_ascii_lowercase().as_str() {
                "omit" | "strip" => DataUrlMode::Omit,
                "keep" | "off" | "false" | "0" => DataUrlMode::Keep,
                _ => DataUrlMode::Attach,
            };
        }
        if let Some(cr_arr) = waf
            .get("custom_rules")
            .or_else(|| waf.get("customRules"))
            .and_then(Value::as_array)
        {
            self.waf_custom_rules = parse_waf_custom_rules(cr_arr);
        }
    }
}

fn parse_slash_escape_mode(val: &Value, fallback: SlashEscapeMode) -> SlashEscapeMode {
    match val {
        Value::Bool(true) => SlashEscapeMode::AllWhitespacePreceded,
        Value::Bool(false) => SlashEscapeMode::None,
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "all" | "all_whitespace_preceded" | "true" => SlashEscapeMode::AllWhitespacePreceded,
            "cli" | "cli_leading" => SlashEscapeMode::CliLeading,
            "none" | "false" | "off" | "0" => SlashEscapeMode::None,
            _ => fallback,
        },
        _ => fallback,
    }
}

fn parse_inbound_system_prompt_rules(arr: &[Value]) -> Vec<InboundSystemPromptRule> {
    let mut out = Vec::new();
    for item in arr.iter().take(MAX_REPLACEMENT_RULES) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let Some(pattern) = obj
            .get("pattern")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let match_type = match obj
            .get("match_type")
            .or_else(|| obj.get("mode"))
            .and_then(Value::as_str)
            .unwrap_or("literal")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "regex" => ReplacementMatchMode::Regex,
            "wildcard" => ReplacementMatchMode::Wildcard,
            _ => ReplacementMatchMode::Literal,
        };
        let action = match obj
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("remove")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "replace" => RuleAction::Replace,
            _ => RuleAction::Remove,
        };
        let replacement = obj
            .get("replacement")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let case_sensitive = obj
            .get("case_sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        out.push(InboundSystemPromptRule {
            id,
            enabled,
            match_type,
            pattern: pattern.to_owned(),
            action,
            replacement,
            case_sensitive,
        });
    }
    out
}

fn parse_waf_custom_rules(arr: &[Value]) -> Vec<WafCustomRule> {
    let mut out = Vec::new();
    for item in arr.iter().take(MAX_REPLACEMENT_RULES) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let Some(pattern) = obj
            .get("pattern")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let scope = match obj
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("all")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "prompt" => WafCustomRuleScope::Prompt,
            "tools" => WafCustomRuleScope::Tools,
            _ => WafCustomRuleScope::All,
        };
        let match_type = match obj
            .get("match_type")
            .or_else(|| obj.get("mode"))
            .and_then(Value::as_str)
            .unwrap_or("literal")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "regex" => ReplacementMatchMode::Regex,
            "wildcard" => ReplacementMatchMode::Wildcard,
            _ => ReplacementMatchMode::Literal,
        };
        let action = match obj
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("replace")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "remove" => RuleAction::Remove,
            _ => RuleAction::Replace,
        };
        let replacement = obj
            .get("replacement")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let case_sensitive = obj
            .get("case_sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        out.push(WafCustomRule {
            id,
            enabled,
            scope,
            match_type,
            pattern: pattern.to_owned(),
            action,
            replacement,
            case_sensitive,
        });
    }
    out
}

#[derive(Clone, Debug)]
struct CompiledReplacementRule {
    scope: ReplacementScope,
    matcher: CompiledMatcher,
    replacement: String,
}

#[derive(Clone, Debug)]
enum CompiledMatcher {
    LiteralExact(String),
    Regex(Regex),
}

#[derive(Clone, Debug)]
struct CompiledWafCustomRule {
    scope: WafCustomRuleScope,
    matcher: CompiledMatcher,
    replacement: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HeaderCleanOptions {
    strip_billing_headers: bool,
    strip_sdk_intro: bool,
    strip_ctf_policy: CtfPolicyStripMode,
    rewrite_agent_guidelines: bool,
    rewrite_codemode: bool,
}

impl HeaderCleanOptions {
    fn from_config(cfg: &GeminiWafConfig) -> Self {
        if !cfg.waf_enabled {
            return Self {
                strip_billing_headers: false,
                strip_sdk_intro: false,
                strip_ctf_policy: CtfPolicyStripMode::Off,
                rewrite_agent_guidelines: false,
                rewrite_codemode: false,
            };
        }
        if cfg.prompt_normalization == PromptNormalizationMode::Off {
            return Self {
                strip_billing_headers: cfg.strip_billing_headers,
                strip_sdk_intro: false,
                strip_ctf_policy: CtfPolicyStripMode::Off,
                rewrite_agent_guidelines: false,
                rewrite_codemode: false,
            };
        }
        Self {
            strip_billing_headers: cfg.strip_billing_headers,
            strip_sdk_intro: cfg.strip_sdk_intro,
            strip_ctf_policy: cfg.strip_ctf_policy,
            rewrite_agent_guidelines: cfg.rewrite_agent_guidelines,
            rewrite_codemode: cfg.rewrite_codemode,
        }
    }

    fn is_noop(&self) -> bool {
        !self.strip_billing_headers
            && !self.strip_sdk_intro
            && self.strip_ctf_policy == CtfPolicyStripMode::Off
            && !self.rewrite_agent_guidelines
            && !self.rewrite_codemode
    }
}

#[derive(Clone, Debug, Default)]
pub struct GeminiWafPreSanitizer {
    config: GeminiWafConfig,
}

impl GeminiWafPreSanitizer {
    pub fn new(config: GeminiWafConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &GeminiWafConfig {
        &self.config
    }

    /// Resolves effective policy by merging `self.config` with optional per-request
    /// `draft.passthrough().extra_fields["gemini_inbound_policy"]` (or `routing_config`).
    fn resolve_effective_config(&self, draft: &AttemptDraft) -> GeminiWafConfig {
        let extra = &draft.passthrough().extra_fields;
        let mut cfg = self.config.clone();
        if let Some(routing_val) = extra.get("gemini_routing_config") {
            let root = routing_val
                .get("routing")
                .filter(|v| v.is_object())
                .unwrap_or(routing_val);
            if let Some(obj) = root.as_object() {
                cfg.apply_policy_object(obj);
            }
        }
        if let Some(policy_val) = extra.get("gemini_inbound_policy") {
            let root = policy_val
                .get("routing")
                .filter(|v| v.is_object())
                .unwrap_or(policy_val);
            if let Some(obj) = root.as_object() {
                cfg.apply_policy_object(obj);
            }
        }
        cfg
    }

    /// Step A (C5): Strip inbound official host/CLI prompts (Antigravity, Gemini CLI,
    /// and when WAF/strict_pure is active, Claude Code & Codex boilerplate) across
    /// `DirectivePos::Leading`, `DirectivePos::AfterItem`, and user `<system-reminder>` /
    /// context items BEFORE Step B placement/mode gates, while preserving concatenated custom text.
    ///
    /// Returns `true` ONLY for verified `ClientOrigin::AgyCli` requests (`skip_contents_system_waf`
    /// in Step D non-official `contents[]` WAF); NEVER bypasses Step B (`apply_step_b_with_config`)
    /// or conflates `agy_cli_strip` with `strict_pure` (#2989 / #3006).
    pub fn apply_agy_cli_strip(&self, draft: &mut AttemptDraft) -> bool {
        let cfg = self.resolve_effective_config(draft);
        self.apply_agy_cli_strip_with_config(draft, &cfg)
    }

    fn apply_agy_cli_strip_with_config(
        &self,
        draft: &mut AttemptDraft,
        cfg: &GeminiWafConfig,
    ) -> bool {
        let origin_is_agy = draft.facts().client_origin.is_agy_cli();
        let strip_cc_codex =
            cfg.waf_enabled || cfg.inbound_system_mode == InboundSystemMode::StrictPure;

        // 1. Strip official prompts from ALL directives (`Leading` AND `AfterItem`), preserving
        //    mixed custom instructions and `turn_controls` metadata.
        let mut dir_updates: Vec<Option<String>> = Vec::with_capacity(draft.directives().len());
        let mut any_dir_mutated = false;
        for dir in draft.directives() {
            let is_agy_origin =
                dir.origin == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::AgyCliIdentity);
            let is_cc_origin = matches!(
                dir.origin,
                DirectiveOrigin::OfficialHarness(
                    OfficialHarnessKind::TopSystemBoilerplate
                        | OfficialHarnessKind::OfficialEnvBlock
                        | OfficialHarnessKind::OfficialAttributionBlock
                )
            );
            // Classify raw directive text BEFORE stripping `<identity>` / `<user_information>` /
            // `<skills>` (otherwise `is_agy_cli_system_text` sees already-stripped text and fails).
            let raw_is_agy = is_agy_cli_system_text(&dir.text);
            let strip_full_agy = raw_is_agy || is_agy_origin || origin_is_agy;
            let stripped =
                strip_inbound_official_text_with_agy(&dir.text, strip_cc_codex, strip_full_agy);
            let next = if is_cc_origin && strip_cc_codex && stripped == dir.text {
                // Pure official CC/Env/Attribution block that did not carry mixed custom remainder.
                String::new()
            } else {
                stripped
            };
            if next != dir.text {
                any_dir_mutated = true;
                dir_updates.push(Some(next));
            } else {
                dir_updates.push(None);
            }
        }
        if any_dir_mutated {
            let dirs = draft.directives_mut();
            let mut idx = 0usize;
            dirs.retain_mut(|dir| {
                if let Some(updated) = dir_updates[idx].take() {
                    dir.text = updated;
                    // RC-3: When official boilerplate is peeled off an `OfficialHarness` directive
                    // and custom user instructions remain, downgrade `dir.origin` so downstream
                    // builders (`GeminiNativeBuilder::fill`) preserve the non-official remainder.
                    if !dir.text.trim().is_empty()
                        && matches!(dir.origin, DirectiveOrigin::OfficialHarness(_))
                    {
                        dir.origin = match dir.position {
                            DirectivePos::Leading => DirectiveOrigin::CustomSystem,
                            DirectivePos::AfterItem(_) => DirectiveOrigin::MidTurnContext,
                        };
                    }
                }
                idx += 1;
                !dir.text.trim().is_empty()
                    || dir
                        .turn_controls
                        .as_ref()
                        .is_some_and(|tc| tc.has_any_control())
            });
        }

        // 2. Strip official prompts inside user-message `is_system_context` items and paired
        //    `<system-reminder>` / context envelopes across ALL turns (`..len()`), keeping fenced
        //    code and benign custom prose intact. For verified `AgyCli` traffic, also unwrap
        //    `<USER_REQUEST>`, strip `<ADDITIONAL_METADATA>` / `<USER_SETTINGS_CHANGE>`, and strip
        //    nested `Created At / Completed At` wrappers on inbound tool results so outer
        //    `agy 1.5.20` never double-wraps them.
        let mut item_updates: Vec<(usize, String)> = Vec::new();
        let mut tool_result_updates: Vec<(usize, String)> = Vec::new();
        for (idx, it) in draft.items().iter().enumerate() {
            if it.readonly_protected {
                continue;
            }
            match &it.block {
                FlatBlock::Text {
                    text,
                    signature: None,
                    ..
                } if it.role == FlatRole::User => {
                    let item_has_agy_identity = is_agy_cli_system_text(text);
                    let mut cleaned = strip_inbound_official_from_user_item(
                        text,
                        it.is_system_context,
                        strip_cc_codex,
                        item_has_agy_identity,
                        &cfg.system_prompt_tag,
                    );
                    if origin_is_agy || item_has_agy_identity {
                        cleaned = strip_agy_cli_user_envelopes(&cleaned);
                    }
                    if cleaned != *text {
                        item_updates.push((idx, cleaned));
                    }
                }
                FlatBlock::ToolResult { output_text, .. } if origin_is_agy => {
                    if output_text.contains("Created At:") && output_text.contains("Completed At:")
                    {
                        let cleaned = strip_agy_tool_result_timestamps(output_text);
                        if cleaned != *output_text {
                            tool_result_updates.push((idx, cleaned));
                        }
                    }
                }
                _ => {}
            }
        }
        if !item_updates.is_empty() || !tool_result_updates.is_empty() {
            let items = draft.items_mut();
            for (idx, updated) in item_updates {
                if let FlatBlock::Text { text, .. } = &mut items[idx].block {
                    *text = updated;
                }
            }
            for (idx, updated) in tool_result_updates {
                if let FlatBlock::ToolResult { output_text, .. } = &mut items[idx].block {
                    *output_text = updated;
                }
            }
            retain_items_with_remap(draft, |_idx, it| {
                if !it.readonly_protected && it.role == FlatRole::User {
                    if let FlatBlock::Text {
                        text,
                        signature: None,
                        ..
                    } = &it.block
                    {
                        return !text.trim().is_empty();
                    }
                }
                true
            });
        }

        origin_is_agy
    }

    /// Step B (standalone): Apply `system`-scoped and `all`-scoped `replacement-rules` + inbound
    /// system policy & placement (`System` | `UserAttachment` `<system_prompt>` | `Strip`)
    /// + `global_prompt` directly for standalone callers outside [`Self::sanitize`].
    pub fn apply_inbound_system_placement(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<(), SanitizeError> {
        let cfg = self.resolve_effective_config(draft);
        self.apply_step_b_with_config(draft, ctx, &cfg)
    }

    /// Step B.2 (C5): Standalone entry point for custom `replacement-rules` (kept for direct unit tests).
    pub fn apply_replacement_rules(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<(), SanitizeError> {
        let cfg = self.resolve_effective_config(draft);
        let compiled = compile_replacement_rules(&cfg.replacement_rules)?;
        let op_mask = compute_pool_operator_directive_mask(draft, ctx, &cfg);
        apply_compiled_rules_to_directives(draft, &compiled, &op_mask)?;
        apply_compiled_rules_to_body_and_tools(draft, &compiled)
    }

    fn apply_step_b_with_config(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
        cfg: &GeminiWafConfig,
    ) -> Result<(), SanitizeError> {
        let is_compact_exempt = is_gemini_compact_exempt(draft);
        let compiled = compile_replacement_rules(&cfg.replacement_rules)?;
        let existing_gp = detach_existing_global_prompt(draft, ctx, cfg);
        let is_operator_leading =
            apply_step_b1_policy_with_compiled(draft, ctx, cfg, &compiled, existing_gp)?;
        if compiled.iter().any(|r| r.scope == ReplacementScope::All) {
            apply_compiled_rules_to_body_and_tools(draft, &compiled)?;
        }
        apply_step_b2_place(draft, cfg, is_compact_exempt, &is_operator_leading);
        Ok(())
    }

    /// Step C (C5): Strip ANSI escapes & illegal `Cc` control chars, and promote validated
    /// `>= 8192B` `data:image/*;base64,...` inline URLs in `User` text items to `FlatBlock::Media`.
    pub fn apply_transport_hygiene_and_data_urls(
        &self,
        draft: &mut AttemptDraft,
        min_b64_len: usize,
    ) {
        self.apply_transport_hygiene_and_data_urls_with_mode(
            draft,
            min_b64_len,
            DataUrlMode::Attach,
        );
    }

    fn apply_transport_hygiene_and_data_urls_with_mode(
        &self,
        draft: &mut AttemptDraft,
        min_b64_len: usize,
        data_url_mode: DataUrlMode,
    ) {
        // 1. ANSI & control-char hygiene on directives
        let mut dir_edits: Vec<(usize, String)> = Vec::new();
        for (idx, dir) in draft.directives().iter().enumerate() {
            let cleaned = strip_ansi_and_illegal_controls(&dir.text);
            let folded = match data_url_mode {
                DataUrlMode::Keep => cleaned,
                DataUrlMode::Attach | DataUrlMode::Omit => {
                    Cow::Owned(fold_all_large_data_urls(&cleaned, min_b64_len).into_owned())
                }
            };
            if folded != dir.text {
                dir_edits.push((idx, folded.into_owned()));
            }
        }
        if !dir_edits.is_empty() {
            let dirs = draft.directives_mut();
            for (idx, updated) in dir_edits {
                dirs[idx].text = updated;
            }
        }

        // 2. Items: ANSI & control-char hygiene + User image promotion / non-user folding
        let mut attached_count = draft
            .items()
            .iter()
            .filter(|it| matches!(it.block, FlatBlock::Media(_)))
            .count();
        let mut attached_b64_bytes: usize = draft
            .items()
            .iter()
            .map(|it| match &it.block {
                FlatBlock::Media(FlatMedia {
                    source: MediaSource::Base64 { data },
                    ..
                }) => data.len(),
                _ => 0,
            })
            .sum();
        let mut dedup_media: HashMap<(String, String), usize> = HashMap::new();

        let mut any_item_changed = false;
        let old_len = draft.items().len();
        let mut staged_items: Vec<(usize, FlatItem)> = Vec::with_capacity(old_len);

        for (old_idx, item) in draft.items().iter().enumerate() {
            if item.readonly_protected {
                staged_items.push((old_idx, item.clone()));
                continue;
            }
            match &item.block {
                FlatBlock::Text {
                    text,
                    signature: None,
                    ..
                } => {
                    let hygienic = strip_ansi_and_illegal_controls(text);
                    if data_url_mode == DataUrlMode::Keep {
                        if hygienic != *text {
                            any_item_changed = true;
                            let mut updated_item = item.clone();
                            updated_item.block = FlatBlock::text(hygienic.into_owned());
                            staged_items.push((old_idx, updated_item));
                        } else {
                            staged_items.push((old_idx, item.clone()));
                        }
                    } else if item.role == FlatRole::User && data_url_mode == DataUrlMode::Attach {
                        let (rewritten, promoted) = extract_or_fold_user_data_urls(
                            &hygienic,
                            min_b64_len,
                            &mut attached_count,
                            &mut attached_b64_bytes,
                            &mut dedup_media,
                        );
                        if rewritten != *text || !promoted.is_empty() {
                            any_item_changed = true;
                            let mut updated_item = item.clone();
                            updated_item.block = FlatBlock::text(rewritten.into_owned());
                            staged_items.push((old_idx, updated_item));
                            for media in promoted {
                                staged_items.push((
                                    old_idx,
                                    FlatItem {
                                        turn_index: item.turn_index,
                                        role: FlatRole::User,
                                        block: FlatBlock::Media(media),
                                        block_boundary: true,
                                        cache_ttl: None,
                                        cache_scope: None,
                                        is_system_context: false,
                                        readonly_protected: true,
                                    },
                                ));
                            }
                        } else {
                            staged_items.push((old_idx, item.clone()));
                        }
                    } else {
                        let folded = fold_all_large_data_urls(&hygienic, min_b64_len);
                        if folded != *text {
                            any_item_changed = true;
                            let mut updated_item = item.clone();
                            updated_item.block = FlatBlock::text(folded.into_owned());
                            staged_items.push((old_idx, updated_item));
                        } else {
                            staged_items.push((old_idx, item.clone()));
                        }
                    }
                }
                FlatBlock::ToolResult { output_text, .. } => {
                    let hygienic = strip_ansi_and_illegal_controls(output_text);
                    let folded = match data_url_mode {
                        DataUrlMode::Keep => hygienic,
                        DataUrlMode::Attach | DataUrlMode::Omit => Cow::Owned(
                            fold_all_large_data_urls(&hygienic, min_b64_len).into_owned(),
                        ),
                    };
                    if folded != *output_text {
                        any_item_changed = true;
                        let mut updated_item = item.clone();
                        if let FlatBlock::ToolResult {
                            output_text: ref mut out,
                            ..
                        } = updated_item.block
                        {
                            *out = folded.into_owned();
                        }
                        staged_items.push((old_idx, updated_item));
                    } else {
                        staged_items.push((old_idx, item.clone()));
                    }
                }
                _ => {
                    staged_items.push((old_idx, item.clone()));
                }
            }
        }

        if any_item_changed {
            apply_staged_items_with_remap(draft, old_len, staged_items);
        }

        // 3. Tools: ANSI & control-char hygiene on description and schema descriptions
        let mut tool_edits: Vec<(usize, Option<String>, Option<Value>)> = Vec::new();
        for (t_idx, tool) in draft.tools().iter().enumerate() {
            let new_desc = tool.description.as_deref().and_then(|d| {
                let c = strip_ansi_and_illegal_controls(d);
                (c != d).then(|| c.into_owned())
            });
            let new_schema = scrub_schema_descriptions(&tool.input_schema, &mut |desc| {
                strip_ansi_and_illegal_controls(desc).into_owned()
            });
            if new_desc.is_some() || new_schema.is_some() {
                tool_edits.push((t_idx, new_desc, new_schema));
            }
        }
        if !tool_edits.is_empty() {
            let tools = draft.tools_mut();
            for (t_idx, new_desc, new_schema) in tool_edits {
                if let Some(d) = new_desc {
                    tools[t_idx].description = Some(d);
                }
                if let Some(s) = new_schema {
                    tools[t_idx].input_schema = s;
                }
            }
        }
    }

    /// Step D (C5): Three-track WAF 429 v2 sanitization over `Leading` + `Anchored` + `Content` + `Tools`.
    pub fn apply_waf_v2_three_tracks(&self, draft: &mut AttemptDraft, ctx: &SlotContext) {
        let cfg = self.resolve_effective_config(draft);
        let had_leading = draft
            .directives()
            .iter()
            .any(|d| d.position == DirectivePos::Leading && !d.text.trim().is_empty());
        let _ = self.apply_waf_v2_internal(draft, ctx, &cfg, false, had_leading, None);
    }

    fn apply_waf_v2_internal(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
        cfg: &GeminiWafConfig,
        skip_contents_system_waf: bool,
        had_caller_leading_system: bool,
        mut global_prompt_flags: Option<&mut Vec<bool>>,
    ) -> Result<(), SanitizeError> {
        // Respect `waf_sanitizer.enabled = false` hard switch (#68 #1 / #75 #1).
        if !cfg.waf_enabled {
            return Ok(());
        }

        let header_opts = HeaderCleanOptions::from_config(cfg);
        let compiled_waf_custom = compile_waf_custom_rules(&cfg.waf_custom_rules)?;
        let has_prompt_custom = compiled_waf_custom.iter().any(|r| {
            matches!(
                r.scope,
                WafCustomRuleScope::All | WafCustomRuleScope::Prompt
            )
        });
        let has_tool_custom = compiled_waf_custom
            .iter()
            .any(|r| matches!(r.scope, WafCustomRuleScope::All | WafCustomRuleScope::Tools));

        // Step D.0: Physically drop standalone single-line `x-anthropic-billing-header:` blocks
        // BEFORE locking track indices so part indices never drift mid-pass.
        if header_opts.strip_billing_headers {
            if draft
                .directives()
                .iter()
                .any(|d| is_standalone_billing_metadata(&d.text))
            {
                if let Some(ref mut gp_flags) = global_prompt_flags {
                    let mut idx = 0usize;
                    let mut next_flags = Vec::with_capacity(gp_flags.len());
                    draft.directives_mut().retain(|d| {
                        let flag = gp_flags.get(idx).copied().unwrap_or(false);
                        idx += 1;
                        let keep = !is_standalone_billing_metadata(&d.text);
                        if keep {
                            next_flags.push(flag);
                        }
                        keep
                    });
                    **gp_flags = next_flags;
                } else {
                    draft
                        .directives_mut()
                        .retain(|d| !is_standalone_billing_metadata(&d.text));
                }
            }
            if draft.items().iter().any(|it| {
                !it.readonly_protected
                    && matches!(&it.block, FlatBlock::Text { text, signature: None, .. } if is_standalone_billing_metadata(text))
            }) {
                retain_items_with_remap(draft, |_idx, it| {
                    if !it.readonly_protected {
                        if let FlatBlock::Text {
                            text,
                            signature: None,
                            ..
                        } = &it.block
                        {
                            return !is_standalone_billing_metadata(text);
                        }
                    }
                    true
                });
            }
        }

        let mut prompt_codemode_budget = if header_opts.rewrite_codemode {
            PI_CODEMODE_SCAN_MAX_CHARS
        } else {
            0
        };
        // #73 Iron Law: Host-reserved XML tag deconfliction (`<caller_*>`) runs on
        // `Leading` directives (both `global_prompt` and caller system) in `official_full` mode OR
        // whenever `acp_admission_v1` is supported — closing `craggemini` `session/prompt` host-tag
        // injection gap when caller system is later relocated to `contents[]`!
        let deconflict_system_host_tags = compute_deconflict_system_host_tags(draft, ctx, cfg);

        let norm_mode = cfg.prompt_normalization;
        let rewrite_harness = cfg.rewrite_agent_guidelines;

        // Step D.1: Directives — System Track (never deduplicating neutral identity across parts)
        let mut dir_updates: Vec<(usize, String)> = Vec::new();
        for (idx, dir) in draft.directives().iter().enumerate() {
            let mut current =
                clean_header_text(&dir.text, &mut prompt_codemode_budget, false, header_opts);
            if has_prompt_custom && !current.is_empty() {
                current = apply_waf_custom_rules_to_text(
                    &current,
                    &compiled_waf_custom,
                    WafCustomRuleScope::Prompt,
                )?;
            }
            if norm_mode != PromptNormalizationMode::Off {
                let is_operator_dir = global_prompt_flags
                    .as_deref()
                    .and_then(|flags| flags.get(idx))
                    .copied()
                    .unwrap_or(false);
                let deconflict_dir = dir.position == DirectivePos::Leading
                    && (deconflict_system_host_tags
                        || (!is_operator_dir
                            && cfg.system_placement == SystemPlacementMode::UserAttachment));
                current = scrub_system_track_with_options(
                    &current,
                    deconflict_dir,
                    rewrite_harness,
                    norm_mode,
                );
            }
            if current != dir.text {
                dir_updates.push((idx, current));
            }
        }
        if !dir_updates.is_empty() {
            let dirs = draft.directives_mut();
            for (idx, updated) in dir_updates {
                dirs[idx].text = updated;
            }
        }

        // Step D.2: Conversation Items — KV-Cache prefix boundary frozen strictly at `first_assistant`
        let items_len = draft.items().len();
        let first_assistant = draft.first_assistant_index().unwrap_or(items_len);
        let cur_text_idx = draft.items()[..first_assistant].iter().rposition(|it| {
            it.role == FlatRole::User
                && !it.readonly_protected
                && matches!(
                    it.block,
                    FlatBlock::Text {
                        signature: None,
                        ..
                    }
                )
        });
        let allow_leading_persona_fallback = !had_caller_leading_system;

        let clean_tool_billing = header_opts.strip_billing_headers && !skip_contents_system_waf;
        let mut item_updates: Vec<(usize, String)> = Vec::new();
        for (idx, item) in draft.items().iter().enumerate() {
            if item.readonly_protected {
                continue;
            }
            match &item.block {
                // `Thinking` (signed or unsigned), `Media`, `ToolCall`, and signed `Text` are 100% immutable!
                FlatBlock::Thinking { .. } | FlatBlock::Media(_) | FlatBlock::InlineToolOp(_) => {}
                FlatBlock::ToolCall { .. } => {}
                FlatBlock::ToolResult { output_text, .. } => {
                    if clean_tool_billing {
                        let cleaned = clean_tool_output_billing_leaks(output_text);
                        if cleaned != *output_text {
                            item_updates.push((idx, cleaned));
                        }
                    }
                }
                FlatBlock::Text {
                    text,
                    signature: None,
                    ..
                } => {
                    if item.role != FlatRole::User {
                        // `model` (`Assistant`) unsigned text: ONLY Header track + custom rules;
                        // NEVER System/Anchored/Identity/Envelope rules (#73 Iron Law).
                        let mut next_model =
                            clean_header_text(text, &mut prompt_codemode_budget, true, header_opts);
                        if has_prompt_custom && !next_model.is_empty() {
                            next_model = apply_waf_custom_rules_to_text(
                                &next_model,
                                &compiled_waf_custom,
                                WafCustomRuleScope::Prompt,
                            )?;
                        }
                        if next_model != *text {
                            item_updates.push((idx, next_model));
                        }
                        continue;
                    }

                    let is_turn1_preceding = !skip_contents_system_waf
                        && idx < first_assistant
                        && matches!(cur_text_idx, Some(cur) if idx < cur);
                    let is_turn1_anchored = !skip_contents_system_waf
                        && idx < first_assistant
                        && matches!(cur_text_idx, Some(cur) if idx == cur);

                    let preserve_layout = !is_turn1_preceding;
                    let mut current = clean_header_text(
                        text,
                        &mut prompt_codemode_budget,
                        preserve_layout,
                        header_opts,
                    );
                    if has_prompt_custom && !current.is_empty() {
                        current = apply_waf_custom_rules_to_text(
                            &current,
                            &compiled_waf_custom,
                            WafCustomRuleScope::Prompt,
                        )?;
                    }

                    if norm_mode != PromptNormalizationMode::Off && !skip_contents_system_waf {
                        if is_turn1_preceding {
                            // Turn 1 preceding user item (`<system_prompt>` wrapper or leading system part):
                            // Never deconflicts `<USER_REQUEST>`/`<identity>` in `contents[]` (#73).
                            current = scrub_system_item_preserving_attachment_envelope(
                                &current,
                                false,
                                rewrite_harness,
                                norm_mode,
                                &cfg.system_prompt_tag,
                            );
                        } else if is_turn1_anchored {
                            // Turn 1 final user item: Anchored tags (`<environment*>` excluded) +
                            // relocated-system fallback when no caller system + user envelope guards.
                            current = scrub_anchored_track_with_options(
                                &current,
                                allow_leading_persona_fallback,
                                rewrite_harness,
                                norm_mode,
                            );
                            current = scrub_user_turn_envelopes_and_guards(
                                &current,
                                false,
                                rewrite_harness,
                                norm_mode,
                                &cfg.system_prompt_tag,
                            );
                        } else {
                            // Turn 2+ (`idx >= first_assistant`) `User` turn (#73 Multi-Turn Iron Law):
                            // ONLY scrubs `<system-reminder>`/`<system_instruction>`/`<instructions>`/
                            // `<user_instructions>`/`<permissions instructions>`/`<agent_instructions>`
                            // envelopes, `[System Context]`, `[System Instructions]`, and
                            // `USER_TURN_REJECTED_IDENTITY_RE` (plus `Strict`-only prose scan).
                            // Ordinary user prose, `<environment*>`, `<identity>`, and `<USER_REQUEST>`
                            // remain 100% untouched!
                            current = scrub_user_turn_envelopes_and_guards(
                                &current,
                                true,
                                rewrite_harness,
                                norm_mode,
                                &cfg.system_prompt_tag,
                            );
                        }
                    }

                    if current != *text {
                        item_updates.push((idx, current));
                    }
                }
                FlatBlock::Text {
                    signature: Some(_), ..
                } => {}
            }
        }

        if !item_updates.is_empty() {
            let items = draft.items_mut();
            for (idx, updated) in item_updates {
                match &mut items[idx].block {
                    FlatBlock::Text { text, .. } => *text = updated,
                    FlatBlock::ToolResult { output_text, .. } => *output_text = updated,
                    _ => {}
                }
            }
        }

        // Step D.3: Tools Track — independent 20K `codemode` budget; runs Header + Custom +
        // System/CLI-harness identity scrub on BOTH `tools[].description` AND nested schema
        // property `description`s (#68 #5 / #70 A1 / #75 #1). Never mutates `name` or schema keys/types!
        if cfg.sanitize_tools_description
            && (norm_mode != PromptNormalizationMode::Off || has_tool_custom)
        {
            let mut tools_codemode_budget = if header_opts.rewrite_codemode {
                PI_CODEMODE_SCAN_MAX_CHARS
            } else {
                0
            };
            let mut schema_codemode_budget = if header_opts.rewrite_codemode {
                PI_CODEMODE_SCAN_MAX_CHARS
            } else {
                0
            };
            let mut tool_err: Option<SanitizeError> = None;
            let mut tool_updates: Vec<(usize, Option<String>, Option<Value>)> = Vec::new();

            let tool_cache_flags = (!has_tool_custom)
                .then(|| ToolCacheFlags::new(norm_mode, rewrite_harness, header_opts));

            for (t_idx, tool) in draft.tools().iter().enumerate() {
                if let Some(flags) = tool_cache_flags {
                    let hash = compute_tool_cache_hash(
                        flags,
                        tool.description.as_deref(),
                        &tool.input_schema,
                    );
                    let cached_hit = {
                        let cache = GEMINI_WAF_TOOL_CACHE.lock();
                        cache.get(&hash).and_then(|bucket| {
                            bucket.iter().find_map(|entry| {
                                if entry.flags == flags
                                    && entry.orig_desc.as_deref() == tool.description.as_deref()
                                    && entry.orig_schema == tool.input_schema
                                    && tools_codemode_budget >= entry.desc_codemode_spent
                                    && schema_codemode_budget >= entry.schema_codemode_spent
                                    && (!entry.desc_had_codemode || tools_codemode_budget > 0)
                                    && (!entry.schema_had_codemode || schema_codemode_budget > 0)
                                {
                                    Some((
                                        entry.new_desc.clone(),
                                        entry.new_schema.clone(),
                                        entry.desc_codemode_spent,
                                        entry.schema_codemode_spent,
                                    ))
                                } else {
                                    None
                                }
                            })
                        })
                    };
                    if let Some((new_desc, new_schema, desc_spent, schema_spent)) = cached_hit {
                        tools_codemode_budget = tools_codemode_budget.saturating_sub(desc_spent);
                        schema_codemode_budget =
                            schema_codemode_budget.saturating_sub(schema_spent);
                        if new_desc.is_some() || new_schema.is_some() {
                            tool_updates.push((t_idx, new_desc, new_schema));
                        }
                        continue;
                    }
                }

                let desc_budget_before = tools_codemode_budget;
                let schema_budget_before = schema_codemode_budget;

                let new_desc = match tool.description.as_deref() {
                    Some(desc) if !desc.is_empty() => {
                        let mut d: Cow<'_, str> = if norm_mode != PromptNormalizationMode::Off {
                            clean_header_text_cow(
                                desc,
                                &mut tools_codemode_budget,
                                false,
                                header_opts,
                            )
                        } else {
                            Cow::Borrowed(desc)
                        };
                        if has_tool_custom && !d.is_empty() {
                            let updated = apply_waf_custom_rules_to_text(
                                &d,
                                &compiled_waf_custom,
                                WafCustomRuleScope::Tools,
                            )?;
                            if updated != d.as_ref() {
                                d = Cow::Owned(updated);
                            }
                        }
                        if norm_mode != PromptNormalizationMode::Off && !d.is_empty() {
                            if let Cow::Owned(updated) = scrub_system_track_with_options_cow(
                                &d,
                                false,
                                rewrite_harness,
                                norm_mode,
                            ) {
                                d = Cow::Owned(updated);
                            }
                        }
                        match d {
                            Cow::Owned(s) if s != desc => Some(s),
                            _ => None,
                        }
                    }
                    _ => None,
                };

                let new_schema = scrub_schema_descriptions_cow(&tool.input_schema, &mut |desc| {
                    if tool_err.is_some() || desc.is_empty() {
                        return Cow::Borrowed(desc);
                    }
                    let mut d: Cow<'_, str> = if norm_mode != PromptNormalizationMode::Off {
                        clean_header_text_cow(desc, &mut schema_codemode_budget, false, header_opts)
                    } else {
                        Cow::Borrowed(desc)
                    };
                    if has_tool_custom && !d.is_empty() {
                        match apply_waf_custom_rules_to_text(
                            &d,
                            &compiled_waf_custom,
                            WafCustomRuleScope::Tools,
                        ) {
                            Ok(updated) => {
                                if updated != d.as_ref() {
                                    d = Cow::Owned(updated);
                                }
                            }
                            Err(e) => {
                                tool_err = Some(e);
                                return Cow::Borrowed(desc);
                            }
                        }
                    }
                    if norm_mode != PromptNormalizationMode::Off && !d.is_empty() {
                        if let Cow::Owned(updated) = scrub_system_track_with_options_cow(
                            &d,
                            false,
                            rewrite_harness,
                            norm_mode,
                        ) {
                            d = Cow::Owned(updated);
                        }
                    }
                    d
                });
                if let Some(err) = tool_err {
                    return Err(err);
                }

                if let Some(flags) = tool_cache_flags {
                    // Cache when neither budget ran out mid-tool (so budget truncation isn't frozen).
                    let desc_ok = !header_opts.rewrite_codemode || tools_codemode_budget > 0;
                    let schema_ok = !header_opts.rewrite_codemode || schema_codemode_budget > 0;
                    if desc_ok && schema_ok {
                        let hash = compute_tool_cache_hash(
                            flags,
                            tool.description.as_deref(),
                            &tool.input_schema,
                        );
                        let desc_had_codemode = tool
                            .description
                            .as_deref()
                            .is_some_and(|s| contains_ascii_ci(s, b"codemode"));
                        let schema_had_codemode =
                            schema_contains_codemode_ci(&tool.input_schema, 0);
                        let entry = GeminiWafToolCacheEntry {
                            flags,
                            orig_desc: tool.description.clone(),
                            orig_schema: tool.input_schema.clone(),
                            new_desc: new_desc.clone(),
                            new_schema: new_schema.clone(),
                            desc_codemode_spent: desc_budget_before
                                .saturating_sub(tools_codemode_budget),
                            schema_codemode_spent: schema_budget_before
                                .saturating_sub(schema_codemode_budget),
                            desc_had_codemode,
                            schema_had_codemode,
                        };
                        let mut cache = GEMINI_WAF_TOOL_CACHE.lock();
                        if cache.len() >= GEMINI_WAF_TOOL_CACHE_MAX {
                            cache.clear();
                        }
                        let bucket = cache.entry(hash).or_default();
                        if bucket.len() < 4 {
                            bucket.push(entry);
                        }
                    }
                }

                if new_desc.is_some() || new_schema.is_some() {
                    tool_updates.push((t_idx, new_desc, new_schema));
                }
            }

            if !tool_updates.is_empty() {
                let tools = draft.tools_mut();
                for (t_idx, new_desc, new_schema) in tool_updates {
                    if let Some(d) = new_desc {
                        tools[t_idx].description = Some(d);
                    }
                    if let Some(s) = new_schema {
                        tools[t_idx].input_schema = s;
                    }
                }
            }
        }

        Ok(())
    }

    /// Step E (C5): Prune empty non-thinking text blocks, hoist `Thinking` blocks first per
    /// `Assistant` turn, and resolve agy bridge `toolSummary` parameter collisions in `draft.id_map`.
    pub fn apply_post_processing(&self, draft: &mut AttemptDraft) {
        self.apply_post_processing_with_config(
            draft,
            &self.config,
            gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN,
        );
    }

    fn apply_post_processing_with_config(
        &self,
        draft: &mut AttemptDraft,
        cfg: &GeminiWafConfig,
        max_wire_tool_len: usize,
    ) {
        // 1. Prune directives that became whitespace-only (unless carrying turn_controls).
        if draft.directives().iter().any(|d| {
            d.text.trim().is_empty()
                && d.turn_controls
                    .as_ref()
                    .is_none_or(|tc| !tc.has_any_control())
        }) {
            draft.directives_mut().retain(|d| {
                !d.text.trim().is_empty()
                    || d.turn_controls
                        .as_ref()
                        .is_some_and(|tc| tc.has_any_control())
            });
        }

        // 2. Prune unsigned non-thinking `Text` items that became whitespace-only after scrubbing.
        if draft.items().iter().any(|it| {
            !it.readonly_protected
                && matches!(&it.block, FlatBlock::Text { text, signature: None, .. } if text.trim().is_empty())
        }) {
            retain_items_with_remap(draft, |_idx, it| {
                if !it.readonly_protected {
                    if let FlatBlock::Text {
                        text,
                        signature: None,
                        ..
                    } = &it.block
                    {
                        return !text.trim().is_empty();
                    }
                }
                true
            });
        }

        // 3. Hoist `Thinking` items to the start of each contiguous `Assistant` segment.
        hoist_thinking_blocks_first(draft);

        // 4. Register deterministic 46-byte CRAGGemini wire tool names in `draft.id_map` so
        //    non-MCP / third-party harness tools bridge through valid 3-segment `mcp__ext__*`
        //    aliases and long (>46B) or special-char tool names round-trip losslessly across tool
        //    turns without double-truncation or collision in `agy` (`mcp_crag_<wire>` <= 55B, and
        //    even a defensive `mcp_crag_<8hex>_<wire>` <= 64B).
        //    NOTE: Do NOT rename `toolSummary` -> `_client_toolSummary` outbound; CRAGGemini
        //    strips/recovers client `toolSummary` natively so Google sees only official `agy`
        //    `toolSummary` with zero `_client_toolSummary` fingerprint.
        register_gemini_wire_tool_names(draft, max_wire_tool_len, cfg.tool_name_rewrite);
    }
}

impl PlatformPreSanitizer for GeminiWafPreSanitizer {
    fn sanitizer_name(&self) -> &'static str {
        "gemini_waf_pre_sanitizer"
    }

    fn sanitize(&self, draft: &mut AttemptDraft, ctx: &SlotContext) -> Result<(), SanitizeError> {
        // Hard exemption (#3026 / C4): Gemini API-Direct is 100% exempt from WAF v2 & placement.
        if ctx.is_exempt_api_direct() {
            return Ok(());
        }

        let is_google_ai_plan = ctx.channel == TargetChannel::GoogleAiPlan;
        let mut cfg = self.resolve_effective_config(draft);
        let pool_is_zero = draft
            .passthrough()
            .extra_fields
            .get("pool_prompt_mode")
            .and_then(Value::as_str)
            .is_some_and(|s| {
                matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "zero"
                        | "0"
                        | "replace"
                        | "zero-inject"
                        | "zero_inject"
                        | "0-inject"
                        | "0inject"
                )
            });
        let explicit_preset = ctx
            .persona_preset
            .as_deref()
            .or(cfg.persona_preset.as_deref());
        let is_zero_preset = !is_google_ai_plan
            && match explicit_preset {
                Some(raw) => matches!(
                    raw.trim().to_ascii_lowercase().as_str(),
                    "zero"
                        | "0"
                        | "replace"
                        | "zero-inject"
                        | "zero_inject"
                        | "0-inject"
                        | "0inject"
                ),
                None => pool_is_zero,
            };
        let user_waf_enabled = cfg.waf_enabled;
        if is_zero_preset {
            // Pure Google zero-injection: ALL system prompts (operator `global_prompt` + caller
            // system) go directly into the custom agent system prompt (`systemInstruction`),
            // bypassing inbound content policies (`strict_pure` / `keyword_replace`) and
            // `contents` placement while ALWAYS enforcing WAF third-party brand scrubbing.
            // Preserve non-identity image/DataURL behavior identically to `official_full`:
            // if the user disabled WAF, keep `data_url_mode = Keep` rather than silently enabling
            // DataURL folding/attaching.
            cfg.inbound_system_mode = InboundSystemMode::Default;
            cfg.system_placement = SystemPlacementMode::System;
            cfg.waf_enabled = true;
            cfg.rewrite_agent_guidelines = true;
            if !user_waf_enabled {
                cfg.data_url_mode = DataUrlMode::Keep;
            }
            if cfg.prompt_normalization == PromptNormalizationMode::Off {
                cfg.prompt_normalization = PromptNormalizationMode::Auto;
            }
            let supports_acp_custom_agent =
                cfg.acp_custom_agent_v1 || draft_supports_acp_custom_agent_v1(draft);
            if supports_acp_custom_agent {
                let profile = normalize_custom_agent_profile(&cfg.custom_agent_profile);
                draft
                    .passthrough_mut()
                    .extra_fields
                    .insert("custom_agent_profile".to_owned(), Value::String(profile));
            }
        }
        if is_google_ai_plan {
            // Google AI Plan Interactions API carries `system_instruction` natively, preserves
            // `thought.signature` / `thoughtSignature`, and enforces a 64B wire tool-name ceiling.
            cfg.preserve_thought_signatures = true;
            cfg.system_placement = SystemPlacementMode::System;
            cfg.escape_slashes = SlashEscapeMode::None;
        }
        draft.preserve_thinking_signatures = cfg.preserve_thought_signatures;
        if !cfg.preserve_thought_signatures {
            strip_gemini_thought_signatures(draft);
        }

        // Step A (Classify): capture compact exemption, `had_caller_leading_system` (excluding any
        // pre-existing operator `global_prompt`), and detect/strip official `agy_cli` / harness
        // prompts BEFORE Policy/WAF mutates identities.
        let is_compact_exempt = is_gemini_compact_exempt(draft);
        let existing_gp = detach_existing_global_prompt(draft, ctx, &cfg);
        let had_caller_leading_system = has_caller_leading_system_before_policy(draft, ctx, &cfg);
        let skip_contents_system_waf = self.apply_agy_cli_strip_with_config(draft, &cfg);
        let official_agy_passthrough =
            ctx.official_passthrough && draft.facts().client_origin.is_agy_cli();

        // Step B1 (Policy pre-WAF): apply KeywordReplace + directive replacement-rules ONLY to
        // caller directives, apply StrictPure strip, and insert operator `global_prompt` as a
        // distinctly tracked `Leading` directive alongside pool `override` / `append` prompts.
        let compiled_rules = compile_replacement_rules(&cfg.replacement_rules)?;
        let mut is_operator_leading =
            apply_step_b1_policy_with_compiled(draft, ctx, &cfg, &compiled_rules, existing_gp)?;

        // Step C (Hygiene): transport char strip & `>= 8192B` DataURL image promotion.
        let effective_data_url_mode = if cfg.waf_enabled {
            cfg.data_url_mode
        } else {
            DataUrlMode::Keep
        };
        self.apply_transport_hygiene_and_data_urls_with_mode(
            draft,
            cfg.min_data_url_bytes,
            effective_data_url_mode,
        );

        // Apply `All`-scoped legacy replacement-rules to items & tools after DataURL promotion and
        // before WAF v2 identity scrubbing (so rewritten brand strings are still neutralized).
        if compiled_rules
            .iter()
            .any(|r| r.scope == ReplacementScope::All)
        {
            apply_compiled_rules_to_body_and_tools(draft, &compiled_rules)?;
        }

        // Step D (WAF v2): three-track sanitization (`Header` / `System` / `Anchored` + `Tools`),
        // scrubbing ALL `Leading` directives (`global_prompt` + caller system) with
        // `deconflict_system_host_tags` and guarding Turn-1 user prose via `had_caller_leading_system`.
        // Bypassed for verified official `agycli` passthrough traffic (`official_passthrough=true`)
        // so user text & tool descriptions are not mangled by third-party WAF rules while Step A/C/E/F
        // still enforce official tag/envelope stripping and wire hygiene.
        if !official_agy_passthrough {
            self.apply_waf_v2_internal(
                draft,
                ctx,
                &cfg,
                skip_contents_system_waf,
                had_caller_leading_system,
                Some(&mut is_operator_leading),
            )?;
        }

        // Step B2 (Place post-WAF): relocate post-WAF caller leading directives into Turn-1
        // `<system_prompt>` when `effective_placement == UserAttachment`, respecting
        // compact exemption, empty-directive elimination, inner-tag escaping, 190 KB budget
        // fallback, and leading `ToolResult` anchor order.
        apply_step_b2_place(draft, &cfg, is_compact_exempt, &is_operator_leading);

        // Post-WAF ACP slash escaping (`U+200B` zero-width separator before `/`, default off when
        // `supports_clean_acp_text` / `escape_slash_in_acp == false`, aligned with `postProcessCragContents`).
        if cfg.escape_slashes != SlashEscapeMode::None {
            apply_slash_escaping(draft, cfg.escape_slashes);
        }

        // Step E (Post): empty block pruning, `Thinking` hoist-first, & wire tool-name bridging
        // AFTER `Place` so `AfterItem(idx)` indices remain exact!
        let max_wire_tool_len = if is_google_ai_plan {
            gateway_proto::wire::gemini::MAX_DIRECT_GEMINI_WIRE_TOOL_NAME_LEN
        } else {
            gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN
        };
        self.apply_post_processing_with_config(draft, &cfg, max_wire_tool_len);

        // Step F (Session-switch purification, aligned with Node `resetInboundRequestFeaturesForFailover`):
        // When switching Google accounts or running on a post-switch purified session, strip stale
        // caller correlation/cache fields and apply deterministic per-account Feistel tool-ID mapping
        // for explicit non-synthetic tool IDs (`draft.id_map.set_tool_id_seed` enables symmetric restore).
        if ctx.slot_switched || ctx.session_purified {
            purify_gemini_session_for_slot(draft, ctx);
        }

        Ok(())
    }
}

fn strip_gemini_thought_signatures(draft: &mut AttemptDraft) {
    for index in 0..draft.items().len() {
        let signature = match &draft.items()[index].block {
            FlatBlock::Text { signature, .. }
            | FlatBlock::Thinking { signature, .. }
            | FlatBlock::ToolCall { signature, .. } => signature,
            _ => continue,
        };
        if !signature
            .as_ref()
            .is_some_and(|sig| sig.proto == VendorProto::Gemini)
        {
            continue;
        }
        let item = &mut draft.items_mut()[index];
        match &mut item.block {
            FlatBlock::Text { signature, .. } | FlatBlock::ToolCall { signature, .. } => {
                *signature = None
            }
            FlatBlock::Thinking {
                signature, sealed, ..
            } => {
                *signature = None;
                if let Some(SealedBlob::Opaque {
                    proto: VendorProto::Gemini,
                    payload: Value::Object(part),
                }) = sealed
                {
                    part.remove("thoughtSignature");
                    part.remove("thought_signature");
                }
            }
            _ => continue,
        }
        item.readonly_protected = item.block.has_readonly_asset();
    }
}

const GEMINI_STALE_EXTRA_KEYS: &[&str] = &[
    "cachedContent",
    "cached_content",
    "conversation_id",
    "conversationId",
    "session_id",
    "sessionId",
    "thread_id",
    "threadId",
    "prompt_cache_key",
    "prompt_cache_retention",
    "thread",
    "diagnostics",
    "_kinAccountId",
    "extension",
    "labels",
    "client_metadata",
    "client_request_id",
    "safety_identifier",
];

fn purify_gemini_session_for_slot(draft: &mut AttemptDraft, ctx: &SlotContext) {
    let has_items = !draft.items().is_empty();
    let need_pt_clean = draft.passthrough().prompt_cache_key.is_some()
        || (has_items && draft.passthrough().previous_response_id.is_some())
        || GEMINI_STALE_EXTRA_KEYS
            .iter()
            .any(|k| draft.passthrough().extra_fields.contains_key(*k));
    if need_pt_clean {
        let pt = draft.passthrough_mut();
        pt.prompt_cache_key = None;
        if has_items {
            pt.previous_response_id = None;
        }
        for key in GEMINI_STALE_EXTRA_KEYS {
            pt.extra_fields.remove(*key);
        }
    }

    let acct = ctx.account_id.trim();
    if acct.is_empty() {
        return;
    }
    let seed = format!("gemini:{acct}");
    draft.id_map.set_tool_id_seed(&seed);

    let mut pending: Vec<(usize, String, String)> = Vec::new();
    for (idx, item) in draft.items().iter().enumerate() {
        match &item.block {
            FlatBlock::ToolCall { call_id, .. } | FlatBlock::ToolResult { call_id, .. } => {
                let trimmed = call_id.trim();
                if trimmed.is_empty()
                    || gateway_proto::wire::gemini::is_synthetic_auto_call_id(trimmed)
                {
                    continue;
                }
                let mapped = gateway_proto::tool_id::map_tool_use_id_for_account(&seed, trimmed);
                if mapped != trimmed {
                    pending.push((idx, trimmed.to_owned(), mapped));
                }
            }
            _ => {}
        }
    }
    if !pending.is_empty() {
        {
            let items_mut = draft.items_mut();
            for (idx, _, mapped_id) in &pending {
                match &mut items_mut[*idx].block {
                    FlatBlock::ToolCall { call_id, .. } | FlatBlock::ToolResult { call_id, .. } => {
                        *call_id = mapped_id.clone();
                    }
                    _ => {}
                }
            }
        }
        for (_, orig_id, mapped_id) in pending {
            draft.id_map.record_tool_id(orig_id, mapped_id);
        }
    }
}

// ============================================================================
// Step A Helpers: `agy_cli` Detection & Item Remapping
// ============================================================================

static RE_AGY_CLI_IDENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?is)<identity>\s*You\s+are\s+Antigravity\b",
        r"|You\s+are\s+Antigravity\b[\s\S]{0,160}?\bGoogle\s+Deepmind\b",
        r"|<user_information>[\s\S]{0,600}?\.gemini[/\\]antigravity-cli\b",
        r"|\bantigravity-cli[/\\]builtin[/\\]skills\b"
    ))
    .unwrap()
});

fn is_agy_cli_system_text(text: &str) -> bool {
    let lower_fast = text.contains("Antigravity") || text.contains("antigravity");
    lower_fast && RE_AGY_CLI_IDENTITY.is_match(text)
}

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

fn extract_acp_admission_flag(obj: &serde_json::Map<String, Value>) -> Option<bool> {
    extract_acp_admission_from_lookup(|k| obj.get(k))
}

fn draft_supports_acp_admission_v1(draft: &AttemptDraft) -> bool {
    let extra = &draft.passthrough().extra_fields;
    extract_acp_admission_from_lookup(|k| extra.get(k)).unwrap_or(false)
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

fn extract_acp_custom_agent_flag(obj: &serde_json::Map<String, Value>) -> Option<bool> {
    extract_acp_custom_agent_from_lookup(|k| obj.get(k))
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

fn draft_pool_preset_override(draft: &AttemptDraft) -> Option<&'static str> {
    match draft
        .passthrough()
        .extra_fields
        .get("pool_prompt_mode")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("zero_inject" | "zero-inject" | "zero" | "override") => Some("zero"),
        Some("official" | "official_full") => Some("official_full"),
        _ => None,
    }
}

static RE_AGY_IDENTITY_TAG_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<identity>\s*([\s\S]*?)\s*</identity>").unwrap());

static RE_AGY_USER_INFO_TAG_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<user_information>\s*([\s\S]*?)\s*</user_information>").unwrap()
});

static RE_AGY_SKILLS_TAG_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<skills>\s*([\s\S]*?)\s*</skills>").unwrap());

static RE_AGY_OPENING_SENTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*You\s+are\s+Antigravity\b[^\r\n]{0,220}?\b(?:Google\s+Deep[Mm]ind|agentic\s+AI)\b[^\r\n.!?;]*(?:[.!?;][ \t]*|\r?\n|$)",
    )
    .unwrap()
});

static RE_GEMINI_CLI_OFFICIAL_SENTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*(?:You\s+are\s+(?:Gemini\s+CLI|Gemini\s+Code\s+Assist)\b|You\s+are\s+an\s+interactive\s+CLI\s+agent\s+specializing\s+in\s+software\s+engineering\s+tasks\b)[^\r\n.!?;]*(?:[.!?;][ \t]*|\r?\n|$)",
    )
    .unwrap()
});

static RE_OFFICIAL_BILLING_OR_BOUNDARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*(?:x-anthropic-billing-header:[^\r\n]*|__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__)[ \t]*(?:\r?\n|$)",
    )
    .unwrap()
});

static RE_COWORK_APP_DETAILS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)<application_details>[\s\S]*?Claude\s+is\s+powering\s+Cowork\s+mode[\s\S]*?</application_details>",
    )
    .unwrap()
});

static RE_CC_OFFICIAL_ENV_SECTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*#[ \t]*Environment[ \t]*\r?\n(?:[ \t]*(?:-\s*)?(?:Primary\s+working\s+directory|Is\s+a\s+git\s+repository|Platform|OS\s+Version|Shell|Today's\s+date|Current\s+working\s+directory|Working\s+directory)\s*:[^\r\n]*(?:\r?\n|$))+",
    )
    .unwrap()
});

static RE_CC_CODEX_OFFICIAL_SENTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)(?:",
        r"^[ \t]*You\s+are\s+Claude\s+Code\s*,\s*Anthropic(?:'s|’s)\s+official\s+CLI\s+for\s+Claude(?:\s*,\s*running\s+within\s+(?:the\s+)?Claude\s+Agent\s+SDK)?\s*[.!]?[ \t]*(?:\r?\n|$)",
        r"|^[ \t]*You\s+are\s+Claude\s+Code\s*,\s*built\s+on\s+Anthropic(?:'s|’s)\s+Claude\s+Agent\s+SDK\s*[.!]?[ \t]*(?:\r?\n|$)",
        r"|^[ \t]*You\s+are\s+a\s+Claude\s+agent\s*,\s*built\s+on\s+Anthropic(?:'s|’s)\s+Claude\s+Agent\s+SDK\s*[.!]?[ \t]*(?:\r?\n|$)",
        r"|^[ \t]*You\s+are\s+(?:Anthropic\s+)?Claude\s+Agent\s+SDK\s*[.!]?[ \t]*(?:\r?\n|$)",
        r"|^[ \t]*You\s+are\s+Claude\s+Code\s*,\s*official\s+CLI\s+for\s+Claude\s*[.!]?[ \t]*(?:\r?\n|$)",
        r"|^[ \t]*You\s+are\s+Claude\s+Code\s*[.!]?[ \t]*(?:\r?\n|$)",
        r"|^[ \t]*You\s+are\s+an\s+interactive\s+agent\s+that\s+helps\s+users\s+with\s+software\s+engineering\s+tasks[^\r\n.!?;]*(?:[.!?;][ \t]*|\r?\n|$)",
        r"|^[ \t]*(?:You\s+are\s+a\s+file\s+search\s+specialist\s+for\s+Claude\s+Code|You\s+are\s+an\s+interactive\s+CLI\s+tool\s+that\s+helps\s+users|You\s+are\s+an\s+assistant\s+for\s+performing\s+a\s+web\s+search\s+tool\s+use|You\s+write\s+short\s+session\s+titles|You\s+are\s+naming\s+a\s+coding\s+session\s+so\s+the\s+user\s+can\s+pick\s+it\s+out\s+of\s+a\s+long\s+list\s+of\s+sessions\.)[^\r\n.!?;]*(?:[.!?;][ \t]*|\r?\n|$)",
        r"|^[ \t]*(?:You\s+are\s+Codex\s*,\s*(?:based\s+on\s+GPT-[0-9a-z.-]+|OpenAI(?:'s|’s)\s+(?:official\s+)?(?:coding|software\s+engineering)\s+(?:agent|CLI|assistant)|an?\s+(?:coding\s+)?agent\s+based\s+on\s+GPT-[0-9a-z.-]+)|You\s+are\s+(?:a\s+)?coding\s+agent\s+running\s+in\s+(?:the\s+)?Codex\s+CLI|Codex\s+CLI\s+is\s+an\s+open[- ]source\s+project\s+led\s+by\s+OpenAI|You\s+are\s+OpenAI\s+Codex\b)[^\r\n.!?;]*(?:[.!?;][ \t]*|\r?\n|$)",
        r")"
    ))
    .unwrap()
});

/// Envelope regex for the DEFAULT wrapper tag plus the legacy alias (hot path, no allocation).
static RE_ATTACHED_SYSTEM_PROMPT_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| build_system_prompt_block_re(DEFAULT_SYSTEM_PROMPT_TAG));

/// Builds the `<tag>...</tag>` envelope regex for `tag` plus the legacy
/// `<attached_system_prompt>` alias so inbound spoofed/stale envelopes stay covered.
fn build_system_prompt_block_re(tag: &str) -> Regex {
    // `regex` has no backreferences, so each accepted tag gets its own fully spelled-out
    // `<tag>...</tag>` alternative; the open/close tags can therefore never be mismatched.
    let esc = regex::escape(tag);
    let pattern = if tag.eq_ignore_ascii_case(LEGACY_SYSTEM_PROMPT_TAG) {
        format!(r"(?is)<({esc})>\s*([\s\S]*?)\s*</{esc}>")
    } else {
        format!(
            r"(?is)(?:<({esc})>\s*([\s\S]*?)\s*</{esc}>|<({LEGACY_SYSTEM_PROMPT_TAG})>\s*([\s\S]*?)\s*</{LEGACY_SYSTEM_PROMPT_TAG}>)"
        )
    };
    Regex::new(&pattern).unwrap()
}

/// Reads the `(tag, inner)` pair from a [`build_system_prompt_block_re`] capture, transparently
/// handling the configured-tag branch (groups 1/2) and the legacy-alias branch (groups 3/4).
fn system_prompt_block_captures<'t>(caps: &Captures<'t>) -> (&'t str, &'t str) {
    match (caps.get(1), caps.get(2)) {
        (Some(tag), Some(inner)) => (tag.as_str(), inner.as_str()),
        _ => (
            caps.get(3).map_or("", |m| m.as_str()),
            caps.get(4).map_or("", |m| m.as_str()),
        ),
    }
}

/// Cheap pre-check: does `text` mention the configured wrapper tag or the legacy alias at all?
fn mentions_system_prompt_tag(text: &str, tag: &str) -> bool {
    if !text.contains('<') {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains(&format!("<{}", tag.to_ascii_lowercase()))
        || lower.contains(&format!("<{LEGACY_SYSTEM_PROMPT_TAG}"))
}

/// Cached envelope regex for `tag`: returns the shared static for the default tag, otherwise
/// compiles on demand (custom tags are rare and only re-compiled per request path).
fn system_prompt_block_re(tag: &str) -> Cow<'static, Regex> {
    if tag == DEFAULT_SYSTEM_PROMPT_TAG {
        Cow::Borrowed(&RE_ATTACHED_SYSTEM_PROMPT_BLOCK)
    } else {
        Cow::Owned(build_system_prompt_block_re(tag))
    }
}

fn strip_cc_structural_sections(seg: &str) -> String {
    let has_cc_anchor = (seg.contains("You are an agent working with the user toward their goals")
        && seg.contains("# Harness"))
        || seg.contains("When you use a pronoun for someone")
        || seg.contains("Write code that reads like the surrounding code")
        || (seg.contains("# Doing tasks") && seg.contains("# Tone and style"));

    // Split on top-level markdown `# Heading` boundaries while preserving non-official sections.
    let mut sections: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let bytes = seg.as_bytes();
    for (idx, b) in bytes.iter().enumerate() {
        if *b == b'\n'
            && seg[idx + 1..]
                .trim_start_matches([' ', '\t'])
                .starts_with("# ")
        {
            sections.push(&seg[start..=idx]);
            start = idx + 1;
        }
    }
    sections.push(&seg[start..]);

    let mut kept: Vec<&str> = Vec::with_capacity(sections.len());
    let mut removed_any = false;
    for (idx, sec) in sections.iter().copied().enumerate() {
        let trimmed = sec.trim_start();
        let next_is_harness = sections
            .get(idx + 1)
            .is_some_and(|next| next.trim_start().starts_with("# Harness"));
        let is_official_sec = (trimmed
            .starts_with("You are an agent working with the user toward their goals")
            && (has_cc_anchor || next_is_harness))
            || (has_cc_anchor
                && (trimmed.starts_with("# Harness")
                    || trimmed.starts_with("# Doing tasks")
                    || trimmed.starts_with("# Tone and style")
                    || trimmed.starts_with("# Reporting outcomes")))
            || trimmed.contains("When you use a pronoun for someone")
            || trimmed.contains("Write code that reads like the surrounding code")
            || (trimmed.starts_with("# Reporting outcomes")
                && (trimmed.contains("tool output") || trimmed.contains("never fabricate")));
        if is_official_sec {
            removed_any = true;
        } else if (has_cc_anchor || next_is_harness)
            && sec.contains("You are an agent working with the user toward their goals")
        {
            if let Some(pos) = sec.find("You are an agent working with the user toward their goals")
            {
                let prefix = &sec[..pos];
                if !prefix.trim().is_empty() {
                    kept.push(prefix);
                }
                removed_any = true;
            } else {
                kept.push(sec);
            }
        } else {
            kept.push(sec);
        }
    }
    if removed_any {
        kept.concat()
    } else {
        seg.to_owned()
    }
}

const AGY_OFFICIAL_SECTION_TAGS: &[&str] = &[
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
    "user_information",
    "user_rules",
    "mcp_servers",
    "workflows",
];

const AGY_USER_STRIP_ENVELOPE_TAGS: &[&str] = &["ADDITIONAL_METADATA", "USER_SETTINGS_CHANGE"];

static RE_AGY_TOOL_TIMESTAMP_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*(?:Created At|Completed At):[ \t]*\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}[^\r\n]*[ \t]*(?:\r?\n|$)",
    )
    .unwrap()
});

/// Finds an opening XML tag `<tag>` or `<tag ...>` starting at `pos` (where `bytes[pos] == b'<'`),
/// returning `(open_end, is_self_closing)` if it matches `tag` (ASCII case-insensitive).
fn match_open_xml_tag(text: &str, pos: usize, tag: &str) -> Option<(usize, bool)> {
    let bytes = text.as_bytes();
    let tag_bytes = tag.as_bytes();
    let start = pos + 1;
    if start + tag_bytes.len() >= bytes.len() {
        return None;
    }
    if !bytes[start..start + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes) {
        return None;
    }
    let after_name = start + tag_bytes.len();
    let next_b = bytes[after_name];
    if next_b != b'>' && next_b != b'/' && !next_b.is_ascii_whitespace() {
        return None;
    }
    let rel_gt = text[after_name..].find('>')?;
    let gt_pos = after_name + rel_gt;
    let is_self_closing = gt_pos > after_name && bytes[gt_pos - 1] == b'/';
    Some((gt_pos + 1, is_self_closing))
}

/// Finds a closing XML tag `</tag>` starting at `pos` (where `bytes[pos] == b'<'`),
/// returning `close_end` if it matches `tag` (ASCII case-insensitive).
fn match_close_xml_tag(text: &str, pos: usize, tag: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let tag_bytes = tag.as_bytes();
    if pos + 2 + tag_bytes.len() >= bytes.len() || bytes[pos + 1] != b'/' {
        return None;
    }
    let start = pos + 2;
    if !bytes[start..start + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes) {
        return None;
    }
    let mut cur = start + tag_bytes.len();
    while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
        cur += 1;
    }
    if cur < bytes.len() && bytes[cur] == b'>' {
        Some(cur + 1)
    } else {
        None
    }
}

/// Finds the matching closing tag span `(close_start, close_end)` for an opening tag whose inner
/// content starts at `after_open`, tracking same-name nesting depth.
fn find_matching_close_xml_tag(text: &str, after_open: usize, tag: &str) -> Option<(usize, usize)> {
    let mut depth = 1usize;
    let mut scan = after_open;
    while let Some(rel) = text[scan..].find('<') {
        let lt = scan + rel;
        if let Some(close_end) = match_close_xml_tag(text, lt, tag) {
            depth -= 1;
            if depth == 0 {
                return Some((lt, close_end));
            }
            scan = close_end;
            continue;
        }
        if let Some((open_end, is_self_closing)) = match_open_xml_tag(text, lt, tag) {
            if !is_self_closing {
                depth += 1;
            }
            scan = open_end;
            continue;
        }
        scan = lt + 1;
    }
    None
}

fn strip_named_xml_blocks(text: &str, tags: &[&str]) -> String {
    if !text.contains('<') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut mutated = false;
    while let Some(rel) = text[cursor..].find('<') {
        let lt = cursor + rel;
        let mut matched: Option<usize> = None;
        for tag in tags {
            if let Some((open_end, is_self_closing)) = match_open_xml_tag(text, lt, tag) {
                if is_self_closing {
                    matched = Some(open_end);
                    break;
                }
                if let Some((_, close_end)) = find_matching_close_xml_tag(text, open_end, tag) {
                    matched = Some(close_end);
                    break;
                }
            }
        }
        if let Some(skip_to) = matched {
            out.push_str(&text[cursor..lt]);
            cursor = skip_to;
            mutated = true;
        } else {
            out.push_str(&text[cursor..lt + 1]);
            cursor = lt + 1;
        }
    }
    if !mutated {
        return text.to_owned();
    }
    out.push_str(&text[cursor..]);
    out
}

fn unwrap_named_xml_blocks(text: &str, tag: &str) -> String {
    if !text.contains('<') {
        return text.to_owned();
    }
    let mut current = text.to_owned();
    for _ in 0..4 {
        let mut out = String::with_capacity(current.len());
        let mut cursor = 0usize;
        let mut mutated = false;
        while let Some(rel) = current[cursor..].find('<') {
            let lt = cursor + rel;
            if let Some((open_end, is_self_closing)) = match_open_xml_tag(&current, lt, tag) {
                if is_self_closing {
                    out.push_str(&current[cursor..lt]);
                    cursor = open_end;
                    mutated = true;
                    continue;
                }
                if let Some((close_start, close_end)) =
                    find_matching_close_xml_tag(&current, open_end, tag)
                {
                    out.push_str(&current[cursor..lt]);
                    out.push_str(current[open_end..close_start].trim());
                    cursor = close_end;
                    mutated = true;
                    continue;
                }
            }
            out.push_str(&current[cursor..lt + 1]);
            cursor = lt + 1;
        }
        if !mutated {
            break;
        }
        out.push_str(&current[cursor..]);
        current = out;
    }
    current
}

fn strip_agy_cli_user_envelopes(text: &str) -> String {
    if !text.contains('<') {
        return text.to_owned();
    }
    let transformed = transform_with_protection(text, FenceProtectionMode::FencedOnly, |seg| {
        let stripped = strip_named_xml_blocks(seg, AGY_USER_STRIP_ENVELOPE_TAGS);
        let unwrapped = unwrap_named_xml_blocks(&stripped, "USER_REQUEST");
        Cow::Owned(unwrapped)
    });
    if transformed == text {
        return text.to_owned();
    }
    let collapsed = RE_MULTI_NEWLINE.replace_all(transformed.as_ref(), "\n\n");
    collapsed.trim().to_owned()
}

fn strip_agy_tool_result_timestamps(text: &str) -> String {
    let stripped = RE_AGY_TOOL_TIMESTAMP_LINE.replace_all(text, "");
    if stripped == text {
        return text.to_owned();
    }
    stripped.trim_matches(['\r', '\n']).to_owned()
}

fn strip_agy_tag_blocks_with_mode(text: &str, strip_full_agy: bool) -> String {
    let mut current = if strip_full_agy {
        Cow::Owned(strip_named_xml_blocks(text, AGY_OFFICIAL_SECTION_TAGS))
    } else {
        Cow::Borrowed(text)
    };
    if current.contains("<identity") || current.contains("<IDENTITY") {
        let next = RE_AGY_IDENTITY_TAG_BLOCK.replace_all(&current, |caps: &Captures| {
            let inner = &caps[1];
            if is_agy_cli_system_text(inner)
                || inner.to_ascii_lowercase().contains("you are antigravity")
            {
                String::new()
            } else {
                caps[0].to_owned()
            }
        });
        if let Cow::Owned(s) = next {
            current = Cow::Owned(s);
        }
    }
    if current.contains("<user_information") || current.contains("<USER_INFORMATION") {
        let next = RE_AGY_USER_INFO_TAG_BLOCK.replace_all(&current, |caps: &Captures| {
            let inner_lower = caps[1].to_ascii_lowercase();
            if inner_lower.contains(".gemini/antigravity-cli")
                || inner_lower.contains(".gemini\\antigravity-cli")
                || inner_lower.contains("antigravity-cli/builtin/skills")
                || inner_lower.contains("antigravity-cli\\builtin\\skills")
            {
                String::new()
            } else {
                caps[0].to_owned()
            }
        });
        if let Cow::Owned(s) = next {
            current = Cow::Owned(s);
        }
    }
    if current.contains("<skills") || current.contains("<SKILLS") {
        let next = RE_AGY_SKILLS_TAG_BLOCK.replace_all(&current, |caps: &Captures| {
            let inner_lower = caps[1].to_ascii_lowercase();
            if inner_lower.contains("antigravity-cli/builtin/skills")
                || inner_lower.contains("antigravity-cli\\builtin\\skills")
            {
                String::new()
            } else {
                caps[0].to_owned()
            }
        });
        if let Cow::Owned(s) = next {
            current = Cow::Owned(s);
        }
    }
    current.into_owned()
}

fn strip_official_from_unprotected_with_agy(
    seg: &str,
    strip_cc_codex: bool,
    strip_full_agy: bool,
) -> String {
    let mut cur = strip_agy_tag_blocks_with_mode(seg, strip_full_agy);
    if cur.contains("Antigravity") || cur.contains("antigravity") {
        cur = RE_AGY_OPENING_SENTENCE.replace_all(&cur, "").into_owned();
    }
    if cur.contains("Gemini") || cur.contains("interactive CLI agent specializing") {
        cur = RE_GEMINI_CLI_OFFICIAL_SENTENCE
            .replace_all(&cur, "")
            .into_owned();
    }
    if strip_cc_codex {
        cur = RE_OFFICIAL_BILLING_OR_BOUNDARY
            .replace_all(&cur, "")
            .into_owned();
        if cur.contains("<application_details") && cur.contains("Cowork") {
            cur = RE_COWORK_APP_DETAILS.replace_all(&cur, "").into_owned();
        }
        if cur.contains("# Environment") {
            cur = RE_CC_OFFICIAL_ENV_SECTION
                .replace_all(&cur, "")
                .into_owned();
        }
        cur = RE_CC_CODEX_OFFICIAL_SENTENCE
            .replace_all(&cur, "")
            .into_owned();
        cur = strip_cc_structural_sections(&cur);
    }
    cur
}

fn strip_official_from_unprotected(seg: &str, strip_cc_codex: bool) -> String {
    strip_official_from_unprotected_with_agy(seg, strip_cc_codex, false)
}

fn strip_inbound_official_text_with_agy(
    text: &str,
    strip_cc_codex: bool,
    strip_full_agy: bool,
) -> String {
    if text.trim().is_empty() {
        return text.to_owned();
    }
    let stripped = transform_with_protection(text, FenceProtectionMode::FencedOnly, |seg| {
        Cow::Owned(strip_official_from_unprotected_with_agy(
            seg,
            strip_cc_codex,
            strip_full_agy,
        ))
    });
    if stripped == text {
        return text.to_owned();
    }
    let collapsed = RE_MULTI_NEWLINE.replace_all(stripped.as_ref(), "\n\n");
    collapsed.trim().to_owned()
}

fn strip_inbound_official_from_user_item(
    text: &str,
    is_system_context: bool,
    strip_cc_codex: bool,
    strip_full_agy: bool,
    system_prompt_tag: &str,
) -> String {
    if text.trim().is_empty() {
        return text.to_owned();
    }
    let (mut protected, placeholders) = protect_code_spans(text, false);
    let mut mutated = false;

    if is_system_context {
        let next =
            strip_official_from_unprotected_with_agy(&protected, strip_cc_codex, strip_full_agy);
        if next != protected {
            protected = next;
            mutated = true;
        }
    } else {
        let next_agy = strip_agy_tag_blocks_with_mode(&protected, strip_full_agy);
        if next_agy != protected {
            protected = next_agy;
            mutated = true;
        }
    }

    if protected.contains('<') {
        let spans = find_user_system_envelope_spans(&protected);
        if !spans.is_empty() {
            for (outer_range, inner_range) in spans.into_iter().rev() {
                let inner = &protected[inner_range.clone()];
                let cleaned_inner = strip_official_from_unprotected(inner, strip_cc_codex);
                let trimmed_inner = RE_MULTI_NEWLINE
                    .replace_all(cleaned_inner.trim(), "\n\n")
                    .into_owned();
                if trimmed_inner.is_empty() && (cleaned_inner != inner || mutated) {
                    protected.replace_range(outer_range, "");
                    mutated = true;
                } else if trimmed_inner != inner.trim() || cleaned_inner != inner {
                    let replacement = if inner.starts_with('\n') && inner.ends_with('\n') {
                        format!("\n{trimmed_inner}\n")
                    } else {
                        trimmed_inner
                    };
                    protected.replace_range(inner_range, &replacement);
                    mutated = true;
                }
            }
        }
        if mentions_system_prompt_tag(&protected, system_prompt_tag) {
            let prev_mutated = mutated;
            let block_re = system_prompt_block_re(system_prompt_tag);
            let next_attached = block_re.replace_all(&protected, |caps: &Captures| {
                let (matched_tag, inner) = system_prompt_block_captures(caps);
                let cleaned_inner = strip_official_from_unprotected(inner, strip_cc_codex);
                let trimmed_inner = RE_MULTI_NEWLINE
                    .replace_all(cleaned_inner.trim(), "\n\n")
                    .into_owned();
                if trimmed_inner.is_empty() && (cleaned_inner != inner || prev_mutated) {
                    String::new()
                } else if cleaned_inner != inner
                    || !matched_tag.eq_ignore_ascii_case(system_prompt_tag)
                {
                    // A legacy `<attached_system_prompt>` envelope is re-wrapped with the configured
                    // tag so the retired tag is never emitted outbound.
                    format!("<{system_prompt_tag}>\n{trimmed_inner}\n</{system_prompt_tag}>")
                } else {
                    caps[0].to_owned()
                }
            });
            if next_attached != protected {
                protected = next_attached.into_owned();
                mutated = true;
            }
        }
    }

    if protected.contains("[System Context]") {
        let prev_mutated = mutated;
        let next_ctx = RE_SYSTEM_CONTEXT_BLOCK.replace_all(&protected, |caps: &Captures| {
            let inner = &caps[1];
            let cleaned_inner = strip_official_from_unprotected(inner, strip_cc_codex);
            let trimmed_inner = RE_MULTI_NEWLINE
                .replace_all(cleaned_inner.trim(), "\n\n")
                .into_owned();
            if trimmed_inner.is_empty() && (cleaned_inner != inner || prev_mutated) {
                String::new()
            } else if cleaned_inner != inner {
                format!("[System Context]{trimmed_inner}[/System Context]")
            } else {
                caps[0].to_owned()
            }
        });
        if next_ctx != protected {
            protected = next_ctx.into_owned();
            mutated = true;
        }
    }

    if protected.starts_with("[System Instructions]") {
        let prev_mutated = mutated;
        let next_inst = RE_SYSTEM_INSTRUCTIONS_HEADER.replace(&protected, |caps: &Captures| {
            let header = &caps[1];
            let body = &caps[2];
            let cleaned_body = strip_official_from_unprotected(body, strip_cc_codex);
            let trimmed_body = RE_MULTI_NEWLINE
                .replace_all(cleaned_body.trim(), "\n\n")
                .into_owned();
            if trimmed_body.is_empty() && (cleaned_body != body || prev_mutated) {
                String::new()
            } else if cleaned_body != body {
                format!("{header}{trimmed_body}")
            } else {
                caps[0].to_owned()
            }
        });
        if next_inst != protected {
            protected = next_inst.into_owned();
            mutated = true;
        }
    }

    if !mutated {
        return text.to_owned();
    }
    let restored = restore_code_spans(&protected, &placeholders);
    let collapsed = RE_MULTI_NEWLINE.replace_all(&restored, "\n\n");
    collapsed.trim().to_owned()
}

fn retain_items_with_remap<F>(draft: &mut AttemptDraft, mut keep: F)
where
    F: FnMut(usize, &FlatItem) -> bool,
{
    let old_len = draft.items().len();
    let mut staged = Vec::with_capacity(old_len);
    let mut changed = false;
    for (idx, item) in draft.items().iter().enumerate() {
        if keep(idx, item) {
            staged.push((idx, item.clone()));
        } else {
            changed = true;
        }
    }
    if changed {
        apply_staged_items_with_remap(draft, old_len, staged);
    }
}

fn apply_staged_items_with_remap(
    draft: &mut AttemptDraft,
    old_len: usize,
    staged: Vec<(usize, FlatItem)>,
) {
    let mut old_to_new_last: Vec<Option<usize>> = vec![None; old_len];
    let mut new_items: Vec<FlatItem> = Vec::with_capacity(staged.len());
    let mut current_turn = 0u32;
    let mut prev_role: Option<FlatRole> = None;

    for (old_idx, mut item) in staged {
        if let Some(prev) = prev_role {
            if prev != item.role {
                current_turn += 1;
            }
        }
        item.turn_index = current_turn;
        prev_role = Some(item.role);
        let new_idx = new_items.len();
        new_items.push(item);
        if old_idx < old_len {
            old_to_new_last[old_idx] = Some(new_idx);
        }
    }

    *draft.items_mut() = new_items;

    let has_after_item = draft
        .directives()
        .iter()
        .any(|d| matches!(d.position, DirectivePos::AfterItem(_)));
    if has_after_item {
        for dir in draft.directives_mut() {
            if let DirectivePos::AfterItem(old_idx) = dir.position {
                if old_to_new_last.is_empty() {
                    dir.position = DirectivePos::Leading;
                } else {
                    let capped = old_idx.min(old_to_new_last.len() - 1);
                    let mapped = (0..=capped).rev().find_map(|i| old_to_new_last[i]);
                    dir.position = match mapped {
                        Some(new_idx) => DirectivePos::AfterItem(new_idx),
                        None => DirectivePos::Leading,
                    };
                }
            }
        }
    }
}

// ============================================================================
// Step B1/B2 Helpers: Classify, Policy, `<system_prompt>` Place, Slash Escape
// ============================================================================

/// Inner wrapper-tag regex for the DEFAULT wrapper tag plus the legacy alias.
static RE_INNER_ATTACHED_SYSTEM_PROMPT_TAGS: LazyLock<Regex> =
    LazyLock::new(|| build_inner_system_prompt_tags_re(DEFAULT_SYSTEM_PROMPT_TAG));

fn build_inner_system_prompt_tags_re(tag: &str) -> Regex {
    let alt = if tag.eq_ignore_ascii_case(LEGACY_SYSTEM_PROMPT_TAG) {
        regex::escape(tag)
    } else {
        format!("{}|{}", regex::escape(tag), LEGACY_SYSTEM_PROMPT_TAG)
    };
    Regex::new(&format!(r"(?i)<(/?)({alt})(\b[^<>]*)?>")).unwrap()
}

fn inner_system_prompt_tags_re(tag: &str) -> Cow<'static, Regex> {
    if tag == DEFAULT_SYSTEM_PROMPT_TAG {
        Cow::Borrowed(&RE_INNER_ATTACHED_SYSTEM_PROMPT_TAGS)
    } else {
        Cow::Owned(build_inner_system_prompt_tags_re(tag))
    }
}

fn resolve_effective_placement(
    cfg: &GeminiWafConfig,
    is_compact_exempt: bool,
) -> SystemPlacementMode {
    if cfg.inbound_system_mode == InboundSystemMode::StrictPure {
        SystemPlacementMode::Strip
    } else if cfg.system_placement == SystemPlacementMode::UserAttachment && is_compact_exempt {
        SystemPlacementMode::System
    } else {
        cfg.system_placement
    }
}

fn is_gemini_compact_exempt(draft: &AttemptDraft) -> bool {
    let extra = &draft.passthrough().extra_fields;
    let flag_compact = [
        "is_compact",
        "body_is_compact",
        "is_responses_compact_route",
    ]
    .iter()
    .any(|k| extra.get(*k).and_then(Value::as_bool) == Some(true));
    flag_compact
        || gateway_proto::wire::openai_responses::is_compact_flat_request(
            draft.directives(),
            draft.items(),
        )
}

fn compute_deconflict_system_host_tags(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
) -> bool {
    if ctx.channel == TargetChannel::GoogleAiPlan {
        return false;
    }
    let effective_preset = ctx
        .persona_preset
        .as_deref()
        .or(cfg.persona_preset.as_deref())
        .or_else(|| draft_pool_preset_override(draft));
    let supports_acp_admission_v1 = cfg.acp_admission_v1 || draft_supports_acp_admission_v1(draft);
    supports_acp_admission_v1
        || !matches!(
            effective_preset,
            Some("zero" | "0" | "replace" | "zero-inject" | "zero_inject" | "0-inject" | "0inject")
        )
}

fn preview_scrubbed_global_prompt(
    raw_gp: &str,
    draft: &AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
) -> String {
    let effective_data_url_mode = if cfg.waf_enabled {
        cfg.data_url_mode
    } else {
        DataUrlMode::Keep
    };
    let hygienic = strip_ansi_and_illegal_controls(raw_gp);
    let after_data_url = match effective_data_url_mode {
        DataUrlMode::Keep => hygienic.into_owned(),
        DataUrlMode::Attach | DataUrlMode::Omit => {
            fold_all_large_data_urls(&hygienic, cfg.min_data_url_bytes).into_owned()
        }
    };
    if !cfg.waf_enabled {
        return after_data_url.trim().to_owned();
    }
    let header_opts = HeaderCleanOptions::from_config(cfg);
    if header_opts.strip_billing_headers && is_standalone_billing_metadata(&after_data_url) {
        return String::new();
    }
    let mut budget = if header_opts.rewrite_codemode {
        PI_CODEMODE_SCAN_MAX_CHARS
    } else {
        0
    };
    let mut current = clean_header_text(&after_data_url, &mut budget, false, header_opts);
    if let Ok(compiled_custom) = compile_waf_custom_rules(&cfg.waf_custom_rules) {
        let has_prompt_custom = compiled_custom.iter().any(|r| {
            matches!(
                r.scope,
                WafCustomRuleScope::All | WafCustomRuleScope::Prompt
            )
        });
        if has_prompt_custom && !current.is_empty() {
            if let Ok(updated) = apply_waf_custom_rules_to_text(
                &current,
                &compiled_custom,
                WafCustomRuleScope::Prompt,
            ) {
                current = updated;
            }
        }
    }
    if cfg.prompt_normalization != PromptNormalizationMode::Off {
        let deconflict = compute_deconflict_system_host_tags(draft, ctx, cfg);
        current = scrub_system_track_with_options(
            &current,
            deconflict,
            cfg.rewrite_agent_guidelines,
            cfg.prompt_normalization,
        );
    }
    current.trim().to_owned()
}

fn is_matching_global_prompt_directive(
    dir: &SystemDirective,
    raw_gp: &str,
    scrubbed_gp: Option<&str>,
) -> bool {
    let trimmed = dir.text.trim();
    !trimmed.is_empty()
        && dir.position == DirectivePos::Leading
        && dir.origin == DirectiveOrigin::CustomSystem
        && dir.wrapper == gateway_ir::ReminderWrapper::Plain
        && dir.cache_control.is_none()
        && dir.turn_controls.is_none()
        && (trimmed == raw_gp || scrubbed_gp.is_some_and(|sgp| trimmed == sgp))
}

fn detach_existing_global_prompt(
    draft: &mut AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
) -> Option<SystemDirective> {
    let raw_gp = cfg
        .global_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let scrubbed_gp = preview_scrubbed_global_prompt(raw_gp, draft, ctx, cfg);
    let scrubbed_opt = (!scrubbed_gp.is_empty()).then_some(scrubbed_gp.as_str());
    let first_non_empty_leading = draft
        .directives()
        .iter()
        .position(|d| d.position == DirectivePos::Leading && !d.text.trim().is_empty())?;
    let candidate = &draft.directives()[first_non_empty_leading];
    if is_matching_global_prompt_directive(candidate, raw_gp, scrubbed_opt) {
        Some(draft.directives_mut().remove(first_non_empty_leading))
    } else {
        None
    }
}

/// True when `text` is exactly one wrapper envelope (configured tag, or the legacy alias so a
/// stale Turn-1 envelope from an older control plane is still recognized).
fn is_attached_system_prompt_envelope(text: &str, tag: &str) -> bool {
    let trimmed = text.trim();
    for candidate in [tag, LEGACY_SYSTEM_PROMPT_TAG] {
        let open = format!("<{candidate}>");
        let close = format!("</{candidate}>");
        if trimmed.starts_with(&open)
            && trimmed.ends_with(&close)
            && trimmed.find(&close) == Some(trimmed.len() - close.len())
        {
            return true;
        }
        if candidate == LEGACY_SYSTEM_PROMPT_TAG {
            break;
        }
    }
    false
}

fn contains_attached_system_prompt_outside_fences(text: &str, tag: &str) -> bool {
    if !mentions_system_prompt_tag(text, tag) {
        return false;
    }
    let (protected, _placeholders) = protect_code_spans(text, false);
    system_prompt_block_re(tag).is_match(&protected)
}

fn strip_turn1_attached_envelopes_for_strict_pure(draft: &mut AttemptDraft, tag: &str) {
    let first_assistant = draft.first_assistant_index().unwrap_or(draft.items().len());
    let has_turn1_attached = draft.items()[..first_assistant].iter().any(|it| {
        it.role == FlatRole::User
            && !it.readonly_protected
            && matches!(
                &it.block,
                FlatBlock::Text {
                    text,
                    signature: None,
                    ..
                } if is_attached_system_prompt_envelope(text, tag)
                    || contains_attached_system_prompt_outside_fences(text, tag)
            )
    });
    if !has_turn1_attached {
        return;
    }

    let mut text_updates: Vec<(usize, String)> = Vec::new();
    for (idx, it) in draft.items()[..first_assistant].iter().enumerate() {
        if it.role != FlatRole::User || it.readonly_protected {
            continue;
        }
        let FlatBlock::Text {
            text,
            signature: None,
            ..
        } = &it.block
        else {
            continue;
        };
        if is_attached_system_prompt_envelope(text, tag) {
            text_updates.push((idx, String::new()));
        } else if contains_attached_system_prompt_outside_fences(text, tag) {
            let (protected, placeholders) = protect_code_spans(text, false);
            let stripped = system_prompt_block_re(tag).replace_all(&protected, "");
            let restored = restore_code_spans(&stripped, &placeholders);
            let cleaned = restored.trim_start().to_owned();
            if cleaned != *text {
                text_updates.push((idx, cleaned));
            }
        }
    }
    if !text_updates.is_empty() {
        let items = draft.items_mut();
        for (idx, updated) in text_updates {
            items[idx].block = FlatBlock::text(updated);
        }
        retain_items_with_remap(draft, |idx, it| {
            if idx < first_assistant && it.role == FlatRole::User && !it.readonly_protected {
                if let FlatBlock::Text {
                    text,
                    signature: None,
                    ..
                } = &it.block
                {
                    return !text.trim().is_empty();
                }
            }
            true
        });
    }
}

fn compute_pool_operator_directive_mask(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
) -> Vec<bool> {
    let mut mask = vec![false; draft.directives().len()];
    let extra = &draft.passthrough().extra_fields;
    let pool_mode = extra
        .get("pool_prompt_mode")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    let Some(mode) = pool_mode.as_deref() else {
        return mask;
    };
    if mode != "override" && mode != "append" {
        return mask;
    }
    let pool_text = extra
        .get("pool_prompt_text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let Some(pt) = pool_text else {
        if mode == "override" {
            for (idx, d) in draft.directives().iter().enumerate() {
                if d.position == DirectivePos::Leading {
                    mask[idx] = true;
                }
            }
        }
        return mask;
    };

    let scrubbed_pt = preview_scrubbed_global_prompt(&pt, draft, ctx, cfg);
    let matches_pool = |d: &SystemDirective| -> bool {
        if d.position != DirectivePos::Leading {
            return false;
        }
        let trimmed = d.text.trim();
        trimmed == pt || (!scrubbed_pt.is_empty() && trimmed == scrubbed_pt)
    };

    let dirs = draft.directives();
    if mode == "override" {
        if let Some(first_leading) = dirs
            .iter()
            .position(|d| d.position == DirectivePos::Leading && !d.text.trim().is_empty())
        {
            if matches_pool(&dirs[first_leading]) {
                mask[first_leading] = true;
                return mask;
            }
        }
    }
    if let Some(last_match) = dirs.iter().rposition(&matches_pool) {
        mask[last_match] = true;
    }
    mask
}

fn has_caller_leading_system_before_policy(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
) -> bool {
    let strip_billing = cfg.waf_enabled && cfg.strip_billing_headers;
    let pool_mask = compute_pool_operator_directive_mask(draft, ctx, cfg);
    let has_caller_dir = draft.directives().iter().enumerate().any(|(idx, d)| {
        if pool_mask.get(idx).copied().unwrap_or(false)
            || d.position != DirectivePos::Leading
            || d.text.trim().is_empty()
        {
            return false;
        }
        !(strip_billing && is_standalone_billing_metadata(&d.text))
    });
    if has_caller_dir {
        return true;
    }
    let first_assistant = draft.first_assistant_index().unwrap_or(draft.items().len());
    draft.items()[..first_assistant].iter().any(|it| {
        it.role == FlatRole::User
            && matches!(
                &it.block,
                FlatBlock::Text {
                    text,
                    signature: None,
                    ..
                } if is_attached_system_prompt_envelope(text, &cfg.system_prompt_tag)
                    || contains_attached_system_prompt_outside_fences(text, &cfg.system_prompt_tag)
            )
    })
}

fn apply_step_b1_policy_with_compiled(
    draft: &mut AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
    compiled: &[CompiledReplacementRule],
    existing_gp: Option<SystemDirective>,
) -> Result<Vec<bool>, SanitizeError> {
    let mut is_operator_leading = compute_pool_operator_directive_mask(draft, ctx, cfg);

    // 0. Run production `craggemini_inbound_system_mode == keyword_replace` rules strictly
    //    on inbound caller `Leading` directives BEFORE `global_prompt` is prepended.
    if cfg.inbound_system_mode == InboundSystemMode::KeywordReplace
        && !cfg.system_prompt_rules.is_empty()
    {
        apply_inbound_keyword_replace_to_directives(
            draft,
            &cfg.system_prompt_rules,
            &is_operator_leading,
        )?;
    }

    // 1. Run legacy replacement-rules (`System` + `All` scopes) on caller Leading directives BEFORE
    //    `global_prompt` insertion and BEFORE placement.
    if !compiled.is_empty() {
        apply_compiled_rules_to_directives(draft, compiled, &is_operator_leading)?;
    }

    // 2. Apply `StrictPure` stripping ONLY to caller directives (keeping pool overrides/append and
    //    `turn_controls`) + Turn-1 `<system_prompt>` wrapper envelopes, leaving `UserAttachment`
    //    placement for Step B2 post-WAF!
    if cfg.inbound_system_mode == InboundSystemMode::StrictPure
        || cfg.system_placement == SystemPlacementMode::Strip
    {
        let mut idx = 0usize;
        let mut next_mask = Vec::with_capacity(is_operator_leading.len());
        draft.directives_mut().retain_mut(|d| {
            let is_op = is_operator_leading.get(idx).copied().unwrap_or(false);
            idx += 1;
            if is_op && d.position == DirectivePos::Leading {
                next_mask.push(true);
                return true;
            }
            if d.turn_controls
                .as_ref()
                .is_some_and(|tc| tc.has_any_control())
            {
                d.text.clear();
                next_mask.push(false);
                return true;
            }
            false
        });
        is_operator_leading = next_mask;
        strip_turn1_attached_envelopes_for_strict_pure(draft, &cfg.system_prompt_tag);
    }

    // 3. Re-attach or insert operator `global_prompt` at index 0 and track its exact slot!
    let raw_gp = cfg
        .global_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(gp_dir) = existing_gp {
        draft.directives_mut().insert(0, gp_dir);
        is_operator_leading.insert(0, true);
    } else if let Some(gp) = raw_gp {
        draft
            .directives_mut()
            .insert(0, SystemDirective::custom_leading(gp));
        is_operator_leading.insert(0, true);
    }

    Ok(is_operator_leading)
}

/// Escapes wrapper tags that the caller text itself contains (configured tag + legacy alias) into
/// `<caller_<tag>>`, so relocated caller text can never terminate or forge the host envelope.
fn escape_inner_attached_system_tags<'a>(text: &'a str, tag: &str) -> Cow<'a, str> {
    if !text.contains('<') {
        return Cow::Borrowed(text);
    }
    match inner_system_prompt_tags_re(tag) {
        Cow::Borrowed(re) => re.replace_all(text, "<${1}caller_${2}${3}>"),
        Cow::Owned(re) => Cow::Owned(re.replace_all(text, "<${1}caller_${2}${3}>").into_owned()),
    }
}

fn wrap_attached_system_prompt_clean(cleaned_caller_system: &str, tag: &str) -> String {
    let trimmed = cleaned_caller_system.trim();
    let escaped = escape_inner_attached_system_tags(trimmed, tag);
    format!("<{tag}>\n{escaped}\n</{tag}>")
}

fn resolve_max_acp_prompt_text_bytes(draft: &AttemptDraft) -> usize {
    let extra = &draft.passthrough().extra_fields;
    let parse_pos_usize = |val: Option<&Value>| -> Option<usize> {
        val.and_then(Value::as_u64)
            .map(|v| v as usize)
            .filter(|&v| v > 0)
    };
    if let Some(v) = parse_pos_usize(extra.get("max_acp_prompt_text_bytes")) {
        return v;
    }
    for key in ["acp_policy", "acp_spec", "gateway_policy"] {
        if let Some(v) = parse_pos_usize(
            extra
                .get(key)
                .and_then(|o| o.get("max_acp_prompt_text_bytes")),
        ) {
            return v;
        }
    }
    if let Some(gem) = extra.get("gemini").and_then(Value::as_object) {
        if let Some(v) = parse_pos_usize(gem.get("max_acp_prompt_text_bytes")) {
            return v;
        }
        for sub in ["acp_spec", "acp_policy"] {
            if let Some(v) = parse_pos_usize(
                gem.get(sub)
                    .and_then(|o| o.get("max_acp_prompt_text_bytes")),
            ) {
                return v;
            }
        }
    }
    DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES
}

fn exceeds_turn1_attached_byte_budget(draft: &AttemptDraft, wrapped: &str) -> bool {
    let limit = resolve_max_acp_prompt_text_bytes(draft);
    let first_assistant = draft.first_assistant_index().unwrap_or(draft.items().len());
    let mut turn1_text_bytes = 0usize;
    let mut text_count = 0usize;
    for it in &draft.items()[..first_assistant] {
        if it.role == FlatRole::User {
            if let FlatBlock::Text { text, .. } = &it.block {
                if !text.is_empty() {
                    if text_count > 0 {
                        turn1_text_bytes += 1;
                    }
                    turn1_text_bytes += text.len();
                    text_count += 1;
                }
            }
        }
    }
    let combined = if text_count > 0 {
        wrapped.len() + 1 + turn1_text_bytes
    } else {
        wrapped.len()
    };
    combined > limit
}

fn apply_step_b2_place(
    draft: &mut AttemptDraft,
    cfg: &GeminiWafConfig,
    is_compact_exempt: bool,
    is_global_prompt: &[bool],
) {
    let effective_placement = resolve_effective_placement(cfg, is_compact_exempt);
    if effective_placement != SystemPlacementMode::UserAttachment {
        return;
    }

    let mut caller_parts: Vec<String> = Vec::new();
    let mut has_empty_caller_leading = false;
    for (idx, dir) in draft.directives().iter().enumerate() {
        if dir.position != DirectivePos::Leading {
            continue;
        }
        if is_global_prompt.get(idx).copied().unwrap_or(false) {
            continue;
        }
        let trimmed = dir.text.trim();
        if trimmed.is_empty() {
            has_empty_caller_leading = true;
        } else {
            caller_parts.push(trimmed.to_owned());
        }
    }

    if caller_parts.is_empty() {
        if has_empty_caller_leading {
            let mut idx = 0usize;
            draft.directives_mut().retain(|d| {
                let is_gp = is_global_prompt.get(idx).copied().unwrap_or(false);
                idx += 1;
                if is_gp || d.position != DirectivePos::Leading || !d.text.trim().is_empty() {
                    return true;
                }
                d.turn_controls
                    .as_ref()
                    .is_some_and(|tc| tc.has_any_control())
            });
        }
        return;
    }

    let combined = caller_parts.join("\n\n");
    let wrapped = wrap_attached_system_prompt_clean(&combined, &cfg.system_prompt_tag);
    if exceeds_turn1_attached_byte_budget(draft, &wrapped) {
        return;
    }

    let mut idx = 0usize;
    draft.directives_mut().retain_mut(|d| {
        let is_gp = is_global_prompt.get(idx).copied().unwrap_or(false);
        idx += 1;
        if is_gp || d.position != DirectivePos::Leading {
            return true;
        }
        if d.turn_controls
            .as_ref()
            .is_some_and(|tc| tc.has_any_control())
        {
            d.text.clear();
            return true;
        }
        false
    });

    prepend_attached_system_to_first_user(draft, wrapped);
}

fn prepend_attached_system_to_first_user(draft: &mut AttemptDraft, wrapped: String) {
    let items_len = draft.items().len();
    let first_assistant = draft.first_assistant_index().unwrap_or(items_len);

    // Idempotency check: if Turn 1 already contains an `is_system_context`
    // `<system_prompt>` wrapper matching `wrapped`, skip duplicate insertion.
    if draft.items()[..first_assistant].iter().any(|it| {
        it.role == FlatRole::User
            && it.is_system_context
            && matches!(&it.block, FlatBlock::Text { text, .. } if text.trim() == wrapped.trim())
    }) {
        return;
    }

    let insert_at = match draft.items()[..first_assistant]
        .iter()
        .position(|it| it.role == FlatRole::User)
    {
        Some(start) => {
            let mut pos = start;
            while pos < first_assistant
                && draft.items()[pos].role == FlatRole::User
                && matches!(draft.items()[pos].block, FlatBlock::ToolResult { .. })
            {
                pos += 1;
            }
            pos
        }
        None => 0,
    };

    let attached_item = FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::text(wrapped),
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: true,
        readonly_protected: false,
    };

    let mut staged: Vec<(usize, FlatItem)> = Vec::with_capacity(items_len + 1);
    for (idx, item) in draft.items().iter().enumerate() {
        if idx == insert_at {
            staged.push((usize::MAX, attached_item.clone()));
        }
        staged.push((idx, item.clone()));
    }
    if insert_at >= items_len {
        staged.push((usize::MAX, attached_item));
    }

    // Remap `AfterItem` manually so inserting at `insert_at` shifts indices `>= insert_at` by +1.
    let mut new_items: Vec<FlatItem> = Vec::with_capacity(staged.len());
    let mut current_turn = 0u32;
    let mut prev_role: Option<FlatRole> = None;
    for (_, mut it) in staged {
        if let Some(prev) = prev_role {
            if prev != it.role {
                current_turn += 1;
            }
        }
        it.turn_index = current_turn;
        prev_role = Some(it.role);
        new_items.push(it);
    }
    *draft.items_mut() = new_items;

    if draft
        .directives()
        .iter()
        .any(|d| matches!(d.position, DirectivePos::AfterItem(i) if i >= insert_at))
    {
        for dir in draft.directives_mut() {
            if let DirectivePos::AfterItem(idx) = &mut dir.position {
                if *idx >= insert_at {
                    *idx += 1;
                }
            }
        }
    }
}

/// Validates that a user-supplied regex pattern is strictly RE2-safe (no backreferences,
/// lookarounds, possessive quantifiers, or catastrophic nested repeating groups).
pub fn validate_re2_safe_pattern(pattern: &str) -> Result<(), String> {
    if pattern.is_empty() {
        return Err("replacement-rule pattern must not be empty".to_owned());
    }
    if pattern.chars().count() > 8_192 {
        return Err("replacement-rule pattern exceeds 8192 characters".to_owned());
    }

    let bytes = pattern.as_bytes();
    let mut i = 0usize;
    let mut group_stack: Vec<bool> = Vec::new();
    let mut dot_star_count = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 < bytes.len() {
                    let next = bytes[i + 1];
                    if next.is_ascii_digit() && next != b'0' {
                        return Err(
                            "backreferences (\\1..\\9) are forbidden in RE2 rules".to_owned()
                        );
                    }
                    if next == b'k' && bytes.get(i + 2) == Some(&b'<') {
                        return Err("named backreferences (\\k<...>) are forbidden".to_owned());
                    }
                    i += 2;
                    continue;
                }
                i += 1;
            }
            b'(' => {
                if bytes.get(i + 1) == Some(&b'?') {
                    match bytes.get(i + 2).copied() {
                        Some(b'=') | Some(b'!') => {
                            return Err(
                                "lookahead assertions are forbidden in RE2 rules".to_owned()
                            );
                        }
                        Some(b'>') => {
                            return Err(
                                "atomic groups (?>...) are forbidden in RE2 rules".to_owned()
                            );
                        }
                        Some(b'<') => {
                            return Err(
                                "lookbehind / named groups (?<...) are forbidden in RE2 rules"
                                    .to_owned(),
                            );
                        }
                        _ => {}
                    }
                }
                group_stack.push(false);
                i += 1;
            }
            b')' => {
                let inner_had_repeat = group_stack.pop().unwrap_or(false);
                let next_is_repeat = matches!(bytes.get(i + 1), Some(b'*' | b'+' | b'{'));
                if inner_had_repeat && next_is_repeat {
                    return Err("nested repeating quantifiers are forbidden".to_owned());
                }
                if next_is_repeat {
                    if let Some(parent) = group_stack.last_mut() {
                        *parent = true;
                    }
                }
                i += 1;
            }
            b'*' | b'+' | b'?' => {
                if bytes.get(i + 1) == Some(&b'+') {
                    return Err("possessive quantifiers (*+, ++, ?+) are forbidden".to_owned());
                }
                if matches!(bytes[i], b'*' | b'+') {
                    if let Some(parent) = group_stack.last_mut() {
                        *parent = true;
                    }
                    if i > 0 && bytes[i - 1] == b'.' && (i < 2 || bytes[i - 2] != b'\\') {
                        dot_star_count += 1;
                        if dot_star_count > 1 {
                            return Err(
                                "multiple unbounded .* or .+ wildcards are forbidden".to_owned()
                            );
                        }
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    Ok(())
}

fn compile_replacement_rules(
    rules: &[ReplacementRule],
) -> Result<Vec<CompiledReplacementRule>, SanitizeError> {
    let mut out = Vec::new();
    for rule in rules.iter().filter(|r| r.enabled) {
        if rule.pattern.is_empty() {
            continue;
        }
        if rule.replacement.len() > MAX_REPLACEMENT_OUTPUT_BYTES {
            return Err(SanitizeError::InvalidRequest(format!(
                "replacement-rule {:?} replacement exceeds 256KB limit",
                rule.id
            )));
        }
        let case_insensitive = rule.flags.contains('i');
        let multiline = rule.flags.contains('m');
        let dot_all = rule.flags.contains('s');

        let matcher = match rule.mode {
            ReplacementMatchMode::Literal => {
                if case_insensitive {
                    let re = RegexBuilder::new(&regex::escape(&rule.pattern))
                        .case_insensitive(true)
                        .build()
                        .map_err(|e| {
                            SanitizeError::InvalidRequest(format!("invalid literal rule: {e}"))
                        })?;
                    CompiledMatcher::Regex(re)
                } else {
                    CompiledMatcher::LiteralExact(rule.pattern.clone())
                }
            }
            ReplacementMatchMode::Wildcard => {
                let mut expr = String::with_capacity(rule.pattern.len() + 8);
                let mut chars = rule.pattern.chars();
                while let Some(ch) = chars.next() {
                    match ch {
                        '\\' => match chars.next() {
                            Some('n') => expr.push('\n'),
                            Some('r') => expr.push('\r'),
                            Some('t') => expr.push('\t'),
                            Some('\\') => expr.push_str(r"\\"),
                            Some('*') => expr.push_str(r"\*"),
                            Some(other) => expr.push_str(&regex::escape(&other.to_string())),
                            None => expr.push_str(r"\\"),
                        },
                        '*' => expr.push_str(r"[^\n]*"),
                        other => expr.push_str(&regex::escape(&other.to_string())),
                    }
                }
                let re = RegexBuilder::new(&expr)
                    .case_insensitive(case_insensitive || rule.flags.is_empty())
                    .multi_line(multiline)
                    .build()
                    .map_err(|e| {
                        SanitizeError::InvalidRequest(format!("invalid wildcard rule: {e}"))
                    })?;
                if re.is_match("") {
                    return Err(SanitizeError::InvalidRequest(format!(
                        "wildcard rule {:?} matches empty string",
                        rule.id
                    )));
                }
                CompiledMatcher::Regex(re)
            }
            ReplacementMatchMode::Regex => {
                validate_re2_safe_pattern(&rule.pattern).map_err(SanitizeError::InvalidRequest)?;
                let re = RegexBuilder::new(&rule.pattern)
                    .case_insensitive(case_insensitive)
                    .multi_line(multiline)
                    .dot_matches_new_line(dot_all)
                    .build()
                    .map_err(|e| {
                        SanitizeError::InvalidRequest(format!("invalid regex rule: {e}"))
                    })?;
                if re.is_match("") {
                    return Err(SanitizeError::InvalidRequest(format!(
                        "regex rule {:?} matches empty string",
                        rule.id
                    )));
                }
                CompiledMatcher::Regex(re)
            }
        };

        out.push(CompiledReplacementRule {
            scope: rule.scope,
            matcher,
            replacement: decode_escaped_replacement(&rule.replacement),
        });
        if out.len() >= MAX_REPLACEMENT_RULES {
            break;
        }
    }
    Ok(out)
}

fn decode_escaped_replacement(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn run_rules_on_slice<'a>(
    slice: &'a str,
    rules: &[CompiledReplacementRule],
    include_system_only: bool,
) -> Result<Cow<'a, str>, SanitizeError> {
    let mut current: Option<String> = None;
    for rule in rules {
        if !include_system_only && rule.scope != ReplacementScope::All {
            continue;
        }
        let hay = current.as_deref().unwrap_or(slice);
        let next = match &rule.matcher {
            CompiledMatcher::LiteralExact(lit) => {
                if hay.contains(lit.as_str()) {
                    Some(hay.replace(lit.as_str(), &rule.replacement))
                } else {
                    None
                }
            }
            CompiledMatcher::Regex(re) => {
                let replaced = re.replace_all(hay, regex::NoExpand(&rule.replacement));
                match replaced {
                    Cow::Borrowed(_) => None,
                    Cow::Owned(s) => Some(s),
                }
            }
        };
        if let Some(updated) = next {
            if updated.len() > MAX_REPLACEMENT_OUTPUT_BYTES {
                return Err(SanitizeError::InvalidRequest(format!(
                    "replacement-rules expanded field to {} bytes (exceeds 256KB ceiling)",
                    updated.len()
                )));
            }
            current = Some(updated);
        }
    }
    Ok(match current {
        Some(owned) => Cow::Owned(owned),
        None => Cow::Borrowed(slice),
    })
}

fn apply_compiled_rules_to_directives(
    draft: &mut AttemptDraft,
    rules: &[CompiledReplacementRule],
    skip_operator_mask: &[bool],
) -> Result<(), SanitizeError> {
    let mut edits: Vec<(usize, String)> = Vec::new();
    for (idx, dir) in draft.directives().iter().enumerate() {
        if dir.position != DirectivePos::Leading
            || skip_operator_mask.get(idx).copied().unwrap_or(false)
        {
            continue;
        }
        let mut rule_err: Option<SanitizeError> = None;
        let updated =
            transform_with_protection(&dir.text, FenceProtectionMode::FencedAndInline, |seg| {
                match run_rules_on_slice(seg, rules, true) {
                    Ok(res) => res,
                    Err(e) => {
                        rule_err = Some(e);
                        Cow::Borrowed(seg)
                    }
                }
            });
        if let Some(err) = rule_err {
            return Err(err);
        }
        if let Cow::Owned(new_text) = updated {
            if new_text.len() > MAX_REPLACEMENT_OUTPUT_BYTES {
                return Err(SanitizeError::InvalidRequest(
                    "replacement-rules directive output exceeds 256KB limit".to_owned(),
                ));
            }
            edits.push((idx, new_text));
        }
    }
    if !edits.is_empty() {
        let dirs = draft.directives_mut();
        for (idx, text) in edits {
            dirs[idx].text = text;
        }
    }
    Ok(())
}

fn apply_compiled_rules_to_body_and_tools(
    draft: &mut AttemptDraft,
    rules: &[CompiledReplacementRule],
) -> Result<(), SanitizeError> {
    let mut scope = TextVisitorScope::all_mutable();
    scope.visit_directives = false;
    let mut rule_err: Option<SanitizeError> = None;
    FlatTextVisitor::new(scope).visit_draft(draft, |_slot, seg| {
        if rule_err.is_some() {
            return Cow::Borrowed(seg);
        }
        match run_rules_on_slice(seg, rules, false) {
            Ok(res) => res,
            Err(e) => {
                rule_err = Some(e);
                Cow::Borrowed(seg)
            }
        }
    });
    if let Some(err) = rule_err {
        return Err(err);
    }
    Ok(())
}

fn apply_inbound_keyword_replace_to_directives(
    draft: &mut AttemptDraft,
    rules: &[InboundSystemPromptRule],
    skip_operator_mask: &[bool],
) -> Result<(), SanitizeError> {
    let mut compiled: Vec<(CompiledMatcher, String)> = Vec::new();
    for rule in rules
        .iter()
        .filter(|r| r.enabled)
        .take(MAX_REPLACEMENT_RULES)
    {
        if rule.pattern.is_empty() {
            continue;
        }
        let replacement = match rule.action {
            RuleAction::Remove => String::new(),
            RuleAction::Replace => rule.replacement.clone(),
        };
        let matcher = compile_single_matcher(
            &rule.id,
            rule.match_type,
            &rule.pattern,
            !rule.case_sensitive,
            true,
            false,
        )?;
        compiled.push((matcher, replacement));
    }
    if compiled.is_empty() {
        return Ok(());
    }

    let mut edits: Vec<(usize, String)> = Vec::new();
    for (idx, dir) in draft.directives().iter().enumerate() {
        if dir.position != DirectivePos::Leading
            || skip_operator_mask.get(idx).copied().unwrap_or(false)
        {
            continue;
        }
        if dir.text.len() > MAX_INBOUND_SYSTEM_PROMPT_BYTES {
            return Err(SanitizeError::InvalidRequest(format!(
                "inbound system prompt ({}) exceeds 512KB limit",
                dir.text.len()
            )));
        }
        let mut current = dir.text.clone();
        let mut total_matches = 0usize;
        for (matcher, rep) in &compiled {
            if total_matches >= MAX_INBOUND_SYSTEM_RULE_MATCHES {
                break;
            }
            let rem = MAX_INBOUND_SYSTEM_RULE_MATCHES - total_matches;
            match matcher {
                CompiledMatcher::LiteralExact(lit) => {
                    if current.contains(lit.as_str()) {
                        let count = current.matches(lit.as_str()).take(rem).count();
                        if count > 0 {
                            current = current.replacen(lit.as_str(), rep, rem);
                            total_matches += count;
                        }
                    }
                }
                CompiledMatcher::Regex(re) => {
                    let mut local_count = 0usize;
                    let replaced = re.replace_all(&current, |caps: &Captures| {
                        if local_count < rem {
                            local_count += 1;
                            rep.clone()
                        } else {
                            caps[0].to_owned()
                        }
                    });
                    if local_count > 0 {
                        current = replaced.into_owned();
                        total_matches += local_count;
                    }
                }
            }
            if current.len() > MAX_INBOUND_SYSTEM_PROMPT_BYTES {
                return Err(SanitizeError::InvalidRequest(
                    "inbound system_prompt_rules output exceeds 512KB limit".to_owned(),
                ));
            }
        }
        if current != dir.text {
            let collapsed = RE_MULTI_NEWLINE.replace_all(&current, "\n\n");
            edits.push((idx, collapsed.trim().to_owned()));
        }
    }
    if !edits.is_empty() {
        let dirs = draft.directives_mut();
        for (idx, updated) in edits {
            dirs[idx].text = updated;
        }
    }
    Ok(())
}

fn compile_single_matcher(
    rule_id: &str,
    mode: ReplacementMatchMode,
    pattern: &str,
    case_insensitive: bool,
    multiline: bool,
    dot_all: bool,
) -> Result<CompiledMatcher, SanitizeError> {
    match mode {
        ReplacementMatchMode::Literal => {
            if case_insensitive {
                let re = RegexBuilder::new(&regex::escape(pattern))
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| {
                        SanitizeError::InvalidRequest(format!("invalid literal rule: {e}"))
                    })?;
                Ok(CompiledMatcher::Regex(re))
            } else {
                Ok(CompiledMatcher::LiteralExact(pattern.to_owned()))
            }
        }
        ReplacementMatchMode::Wildcard => {
            let mut expr = String::with_capacity(pattern.len() + 8);
            let mut chars = pattern.chars();
            while let Some(ch) = chars.next() {
                match ch {
                    '\\' => match chars.next() {
                        Some('n') => expr.push('\n'),
                        Some('r') => expr.push('\r'),
                        Some('t') => expr.push('\t'),
                        Some('\\') => expr.push_str(r"\\"),
                        Some('*') => expr.push_str(r"\*"),
                        Some(other) => expr.push_str(&regex::escape(&other.to_string())),
                        None => expr.push_str(r"\\"),
                    },
                    '*' => expr.push_str(r"[^\n]*"),
                    other => expr.push_str(&regex::escape(&other.to_string())),
                }
            }
            let re = RegexBuilder::new(&expr)
                .case_insensitive(case_insensitive)
                .multi_line(multiline)
                .build()
                .map_err(|e| {
                    SanitizeError::InvalidRequest(format!("invalid wildcard rule: {e}"))
                })?;
            if re.is_match("") {
                return Err(SanitizeError::InvalidRequest(format!(
                    "wildcard rule {rule_id:?} matches empty string"
                )));
            }
            Ok(CompiledMatcher::Regex(re))
        }
        ReplacementMatchMode::Regex => {
            validate_re2_safe_pattern(pattern).map_err(SanitizeError::InvalidRequest)?;
            let re = RegexBuilder::new(pattern)
                .case_insensitive(case_insensitive)
                .multi_line(multiline)
                .dot_matches_new_line(dot_all)
                .build()
                .map_err(|e| SanitizeError::InvalidRequest(format!("invalid regex rule: {e}")))?;
            if re.is_match("") {
                return Err(SanitizeError::InvalidRequest(format!(
                    "regex rule {rule_id:?} matches empty string"
                )));
            }
            Ok(CompiledMatcher::Regex(re))
        }
    }
}

fn compile_waf_custom_rules(
    rules: &[WafCustomRule],
) -> Result<Vec<CompiledWafCustomRule>, SanitizeError> {
    let mut out = Vec::new();
    for rule in rules
        .iter()
        .filter(|r| r.enabled)
        .take(MAX_REPLACEMENT_RULES)
    {
        if rule.pattern.is_empty() {
            continue;
        }
        let replacement = match rule.action {
            RuleAction::Remove => String::new(),
            RuleAction::Replace => rule.replacement.clone(),
        };
        if replacement.len() > MAX_REPLACEMENT_OUTPUT_BYTES {
            return Err(SanitizeError::InvalidRequest(format!(
                "waf custom_rule {:?} replacement exceeds 256KB limit",
                rule.id
            )));
        }
        let matcher = compile_single_matcher(
            &rule.id,
            rule.match_type,
            &rule.pattern,
            !rule.case_sensitive,
            true,
            false,
        )?;
        out.push(CompiledWafCustomRule {
            scope: rule.scope,
            matcher,
            replacement,
        });
    }
    Ok(out)
}

fn apply_waf_custom_rules_to_text(
    text: &str,
    rules: &[CompiledWafCustomRule],
    target_scope: WafCustomRuleScope,
) -> Result<String, SanitizeError> {
    let mut err_slot: Option<SanitizeError> = None;
    let out = transform_with_protection(text, FenceProtectionMode::FencedOnly, |seg| {
        if err_slot.is_some() {
            return Cow::Borrowed(seg);
        }
        let mut current: Option<String> = None;
        for rule in rules {
            if rule.scope != WafCustomRuleScope::All && rule.scope != target_scope {
                continue;
            }
            let hay = current.as_deref().unwrap_or(seg);
            let next = match &rule.matcher {
                CompiledMatcher::LiteralExact(lit) => hay
                    .contains(lit.as_str())
                    .then(|| hay.replace(lit.as_str(), &rule.replacement)),
                CompiledMatcher::Regex(re) => {
                    match re.replace_all(hay, regex::NoExpand(&rule.replacement)) {
                        Cow::Borrowed(_) => None,
                        Cow::Owned(s) => Some(s),
                    }
                }
            };
            if let Some(updated) = next {
                if updated.len() > MAX_REPLACEMENT_OUTPUT_BYTES {
                    err_slot = Some(SanitizeError::InvalidRequest(
                        "waf custom_rules expanded field beyond 256KB limit".to_owned(),
                    ));
                    return Cow::Borrowed(seg);
                }
                current = Some(updated);
            }
        }
        match current {
            Some(s) => Cow::Owned(s),
            None => Cow::Borrowed(seg),
        }
    });
    if let Some(err) = err_slot {
        return Err(err);
    }
    Ok(out.into_owned())
}

static RE_CLI_LEADING_SLASH_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^([ \t]*)/([A-Za-z][A-Za-z0-9_-]*)([ \t\r]|$)").unwrap());
static RE_ALL_WS_SLASH_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|[\s])(/+)").unwrap());

fn apply_slash_escaping(draft: &mut AttemptDraft, mode: SlashEscapeMode) {
    if mode == SlashEscapeMode::None {
        return;
    }
    let mut edits: Vec<(usize, String)> = Vec::new();
    for (idx, item) in draft.items().iter().enumerate() {
        if item.readonly_protected || item.role != FlatRole::User || item.is_system_context {
            continue;
        }
        let FlatBlock::Text {
            text,
            signature: None,
            ..
        } = &item.block
        else {
            continue;
        };
        if !text.contains('/') {
            continue;
        }
        let escaped = transform_with_protection(text, FenceProtectionMode::FencedOnly, |seg| {
            if !seg.contains('/') {
                return Cow::Borrowed(seg);
            }
            match mode {
                SlashEscapeMode::None => Cow::Borrowed(seg),
                SlashEscapeMode::CliLeading => {
                    RE_CLI_LEADING_SLASH_LINE.replace_all(seg, "$1\u{200B}/$2$3")
                }
                SlashEscapeMode::AllWhitespacePreceded => {
                    RE_ALL_WS_SLASH_TOKEN.replace_all(seg, "$1\u{200B}$2")
                }
            }
        });
        if escaped != *text {
            edits.push((idx, escaped.into_owned()));
        }
    }
    if !edits.is_empty() {
        let items = draft.items_mut();
        for (idx, updated) in edits {
            if let FlatBlock::Text { text, .. } = &mut items[idx].block {
                *text = updated;
            }
        }
    }
}

// ============================================================================
// Step C Helpers: ANSI / Illegal `Cc` Strip & RFC4648 DataURL Image Promotion
// ============================================================================

static RE_ANSI_SEQUENCES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\x1b\[[0-?]*[ -/]*[@-~]",
        r"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)",
        r"|(?s:\x1b[_P^X].*?\x1b\\)",
        r"|\x1b[@-Z\\-_]"
    ))
    .unwrap()
});

fn is_illegal_control_char(ch: char) -> bool {
    let code = ch as u32;
    (code <= 0x1F && ch != '\t' && ch != '\n' && ch != '\r')
        || code == 0x7F
        || (0x80..=0x9F).contains(&code)
}

fn strip_ansi_and_illegal_controls(text: &str) -> Cow<'_, str> {
    let has_esc = text.contains('\x1b');
    let has_ctrl = text.chars().any(is_illegal_control_char);
    if !has_esc && !has_ctrl {
        return Cow::Borrowed(text);
    }
    let after_ansi = if has_esc {
        RE_ANSI_SEQUENCES.replace_all(text, "")
    } else {
        Cow::Borrowed(text)
    };
    if !after_ansi.chars().any(is_illegal_control_char) {
        return match after_ansi {
            Cow::Borrowed(b) => Cow::Borrowed(b),
            Cow::Owned(o) => Cow::Owned(o),
        };
    }
    let mut cleaned = String::with_capacity(after_ansi.len());
    for ch in after_ansi.chars() {
        if !is_illegal_control_char(ch) {
            cleaned.push(ch);
        }
    }
    Cow::Owned(cleaned)
}

static RE_DATA_URL_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)data:([a-z]+\\{0,3}/[a-z0-9.+-]+)(?:;[a-z0-9.+_-]+(?:=[a-z0-9.+_-]+)?)*;base64,",
    )
    .unwrap()
});

fn is_b64_payload_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_' | b'=')
}

fn normalize_data_url_mime(raw_mime: &str) -> String {
    let unescaped = raw_mime.replace('\\', "").to_ascii_lowercase();
    if unescaped == "image/jpg" {
        "image/jpeg".to_owned()
    } else {
        unescaped
    }
}

/// Zero-heap-decode streaming RFC 4648 validator & magic-header/trailer inspector.
/// Validates every base64 character/quad, computes exact decoded byte length, and inspects
/// the leading 16 bytes and trailing 32 bytes to verify PNG/JPEG/GIF/WebP integrity.
fn validate_and_canonicalize_image_base64(mime: &str, raw_b64: &str) -> Option<String> {
    if !matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) {
        return None;
    }
    let bytes = raw_b64.as_bytes();
    let trimmed_eq = bytes
        .iter()
        .rposition(|&b| b != b'=')
        .map(|i| i + 1)
        .unwrap_or(0);
    let pad_count = bytes.len() - trimmed_eq;
    if pad_count > 2 || trimmed_eq == 0 || trimmed_eq % 4 == 1 {
        return None;
    }

    let mut has_std = false;
    let mut has_url = false;
    for &b in &bytes[..trimmed_eq] {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => {}
            b'+' | b'/' => has_std = true,
            b'-' | b'_' => has_url = true,
            _ => return None,
        }
    }
    if has_std && has_url {
        return None;
    }

    // Build canonical standard base64 with exact `=` padding.
    let mut canonical = String::with_capacity((trimmed_eq + 3) & !3);
    if has_url {
        for &b in &bytes[..trimmed_eq] {
            let mapped = match b {
                b'-' => '+',
                b'_' => '/',
                other => other as char,
            };
            canonical.push(mapped);
        }
    } else {
        canonical.push_str(&raw_b64[..trimmed_eq]);
    }
    while canonical.len() % 4 != 0 {
        canonical.push('=');
    }

    let cbytes = canonical.as_bytes();
    let mut decoded_len = 0usize;
    let mut head = [0u8; 16];
    let mut tail_ring = [0u8; 32];

    for chunk in cbytes.chunks_exact(4) {
        let v0 = b64_val(chunk[0])?;
        let v1 = b64_val(chunk[1])?;
        let b0 = (v0 << 2) | (v1 >> 4);
        push_head_tail(b0, &mut decoded_len, &mut head, &mut tail_ring);

        if chunk[2] != b'=' {
            let v2 = b64_val(chunk[2])?;
            let b1 = ((v1 & 0x0F) << 4) | (v2 >> 2);
            push_head_tail(b1, &mut decoded_len, &mut head, &mut tail_ring);

            if chunk[3] != b'=' {
                let v3 = b64_val(chunk[3])?;
                let b2 = ((v2 & 0x03) << 6) | v3;
                push_head_tail(b2, &mut decoded_len, &mut head, &mut tail_ring);
            }
        }
    }

    let tail_len = decoded_len.min(32);
    let mut tail = [0u8; 32];
    for (i, slot) in tail.iter_mut().enumerate().take(tail_len) {
        let ring_idx = (decoded_len - tail_len + i) % 32;
        *slot = tail_ring[ring_idx];
    }
    let tail_slice = &tail[..tail_len];

    let valid_magic = match mime {
        "image/png" => {
            decoded_len >= 50
                && head[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
                && tail_slice.windows(4).any(|w| w == b"IEND")
        }
        "image/jpeg" => {
            decoded_len >= 64
                && head[..3] == [0xFF, 0xD8, 0xFF]
                && tail_slice.len() >= 2
                && tail_slice[tail_slice.len().saturating_sub(4)..]
                    .windows(2)
                    .any(|w| w == [0xFF, 0xD9])
        }
        "image/gif" => {
            decoded_len >= 32
                && (&head[..6] == b"GIF87a" || &head[..6] == b"GIF89a")
                && tail_slice.last() == Some(&0x3B)
        }
        "image/webp" => decoded_len >= 30 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP",
        _ => false,
    };

    valid_magic.then_some(canonical)
}

#[inline]
fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[inline]
fn push_head_tail(byte: u8, decoded_len: &mut usize, head: &mut [u8; 16], tail: &mut [u8; 32]) {
    let idx = *decoded_len;
    if idx < 16 {
        head[idx] = byte;
    }
    tail[idx % 32] = byte;
    *decoded_len = idx + 1;
}

fn fold_all_large_data_urls(text: &str, min_b64_len: usize) -> Cow<'_, str> {
    if text.len() < min_b64_len || !contains_ascii_ci(text, b"base64,") {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut last_end = 0usize;

    for caps in RE_DATA_URL_HEADER.captures_iter(text) {
        let m = caps.get(0).unwrap();
        let payload_start = m.end();
        let mut payload_end = payload_start;
        while payload_end < bytes.len() && is_b64_payload_byte(bytes[payload_end]) {
            payload_end += 1;
        }
        let b64_len = payload_end - payload_start;
        if b64_len < min_b64_len {
            continue;
        }
        let mime = normalize_data_url_mime(&caps[1]);
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len() - b64_len + 64));
        buf.push_str(&text[last_end..m.start()]);
        buf.push_str(&format!(
            "[inline {mime} data omitted: {b64_len} base64 chars]"
        ));
        last_end = payload_end;
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&text[last_end..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

fn extract_or_fold_user_data_urls<'a>(
    text: &'a str,
    min_b64_len: usize,
    attached_count: &mut usize,
    attached_b64_bytes: &mut usize,
    dedup_media: &mut HashMap<(String, String), usize>,
) -> (Cow<'a, str>, Vec<FlatMedia>) {
    if text.len() < min_b64_len || !contains_ascii_ci(text, b"base64,") {
        return (Cow::Borrowed(text), Vec::new());
    }

    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut promoted: Vec<FlatMedia> = Vec::new();
    let mut last_end = 0usize;

    for caps in RE_DATA_URL_HEADER.captures_iter(text) {
        let m = caps.get(0).unwrap();
        let payload_start = m.end();
        let mut payload_end = payload_start;
        while payload_end < bytes.len() && is_b64_payload_byte(bytes[payload_end]) {
            payload_end += 1;
        }
        let b64_len = payload_end - payload_start;
        if b64_len < min_b64_len {
            continue;
        }

        let mime = normalize_data_url_mime(&caps[1]);
        let raw_b64 = &text[payload_start..payload_end];
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len() - b64_len + 64));
        buf.push_str(&text[last_end..m.start()]);

        if let Some(canonical_b64) = validate_and_canonicalize_image_base64(&mime, raw_b64) {
            let dedup_key = (mime.clone(), canonical_b64.clone());
            if let Some(&existing_idx) = dedup_media.get(&dedup_key) {
                buf.push_str(&format!(
                    "[inline {mime} data attached as media #{existing_idx}]"
                ));
            } else if *attached_count < MAX_TEXT_DATA_URL_ATTACHMENTS
                && *attached_b64_bytes + canonical_b64.len() <= MAX_TEXT_DATA_URL_ATTACHED_BYTES
            {
                *attached_count += 1;
                *attached_b64_bytes += canonical_b64.len();
                let media_num = *attached_count;
                dedup_media.insert(dedup_key, media_num);
                promoted.push(FlatMedia {
                    kind: MediaKind::Image,
                    media_type: CompactString::new(&mime),
                    source: MediaSource::Base64 {
                        data: canonical_b64,
                    },
                    detail: None,
                    filename: None,
                    context: None,
                    citations: None,
                    video_metadata: None,
                    media_resolution: None,
                });
                buf.push_str(&format!(
                    "[inline {mime} data attached as media #{media_num}]"
                ));
            } else {
                buf.push_str(&format!(
                    "[inline {mime} data omitted: {b64_len} base64 chars]"
                ));
            }
        } else {
            buf.push_str(&format!(
                "[inline {mime} data omitted: {b64_len} base64 chars]"
            ));
        }

        last_end = payload_end;
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&text[last_end..]);
            (Cow::Owned(buf), promoted)
        }
        None => (Cow::Borrowed(text), promoted),
    }
}

// ============================================================================
// Step D Helpers: WAF 429 v2 Regexes, Code Block Shielding & Three-Track Engine
// ============================================================================

static RE_FENCED_CODE_ONLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)(?:```.*?```|~~~.*?~~~)").unwrap());

static RE_FULL_CODE_SPAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)(?:```.*?```|~~~.*?~~~|`[^`\r\n]+`)").unwrap());

static RE_CODE_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"__PROMPT_SANITIZER_CODE_BLOCK_(\d+)__").unwrap());

static RE_BILLING_PSEUDO_HEADERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)^[ \t]*(?:x-[a-z0-9_-]*billing[a-z0-9_-]*|[a-z0-9_-]+-billing-(?:header|metadata|token|info)):[^\r\n]*(?:\r?\n)?",
        r"|^[ \t]*x-[a-z0-9_-]+:[^\r\n]*(?:cc_version|cc_entrypoint|cc_workload|cc_is_subagent|cc_prev_req|cc_prompt_id|cc_turn_origin|cch=)[^\r\n]*(?:\r?\n)?",
        r"|^[ \t]*x-(?:claude-code|codex|opencode|cursor|cline|aider)-(?:billing|telemetry|attribution|session-meta)[a-z0-9_-]*:[^\r\n]*(?:\r?\n)?",
        r"|(?i)x-anthropic-billing-header:[^\r\n]*"
    ))
    .unwrap()
});

static RE_SDK_INTRO_LINES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)You are a Claude agent, built on Anthropic(?:'s|’s) Claude Agent SDK\.(?:\r?\n)?",
        r"|(?i)You are Claude Code, Anthropic(?:'s|’s) official CLI(?: for Claude)?, running within the Claude Agent SDK\.(?:\r?\n)?",
        r"|(?i)You are an interactive agent that helps users with software engineering tasks\.[^\r\n]*(?:\r?\n)?"
    ))
    .unwrap()
});

static RE_INLINE_CC_TELEMETRY_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)`(?:cc_version|cc_entrypoint|cc_workload|cch)=(?:<[A-Za-z0-9_.-]{1,24}>|[^`\s'"<>\]}]+)[,;]?`(?:[ \t]*[,;])?"#,
        r#"|\b(?:cc_version|cc_entrypoint|cc_workload|cch)=(?:<[A-Za-z0-9_.-]{1,24}>|[^\s,;)`'"<>\]}]+)(?:[ \t]*[,;])?"#
    ))
    .unwrap()
});

static RE_SECURITY_CTF_POLICY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?is)(?:^|\r?\n)[ \t]*IMPORTANT:\s*Assist with (?:authorized\s+)?security testing[\s\S]*?",
        r"(?:defensive use cases[ \t]*\.?|(?:\r?\n)+[ \t]*#\s*Harness\b)"
    ))
    .unwrap()
});

static RE_FOLLOWED_BY_HARNESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[ \t]*(?:\r?\n)+[ \t]*#\s*Harness\b").unwrap());

static RE_STANDALONE_SECURITY_INTRO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bIMPORTANT:\s*Assist\s+with\s+(?:authorized\s+)?security\s+testing,\s*defensive\s+security,\s*CTF\s+challenges(?:,\s*and\s+educational\s+contexts)?\.",
    )
    .unwrap()
});

static RE_STANDALONE_DESTRUCTIVE_ENUM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(Refuse\s+requests\s+for\s+destructive\s+techniques)(?:\s*,\s*|[ \t]+including\s+|\s*\()[^.\r\n]{0,240}?(?:denial[- ]of[- ]service|dos\s+attacks?|supply[- ]chain\s+compromise|mass\s+targeting|ransomware|exploit\s+development)[^.\r\n]*\.?",
    )
    .unwrap()
});

static RE_DUAL_USE_SECURITY_CC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bDual-use\s+security\s+tools\s*\([^)\n]{1,200}\)\s+require\s+clear\s+authorization\s+context\b",
    )
    .unwrap()
});

static RE_SECURITY_POLICY_ANCHOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:dual-use|authorized\s+security|authorization\s+context|defensive\s+security|refuse\s+requests|malicious\s+purposes|pentest(?:ing)?|security\s+(?:testing|research|assessment))\b",
    )
    .unwrap()
});

static RE_SECURITY_PAREN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]*\(([^)\n]{6,240})\)").unwrap());

static RE_OFFENSIVE_CLUSTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:C2\s+frameworks?|command[- ]and[- ]control|exploit\s+development|credential\s+(?:testing|harvesting|dumping|stuffing)|supply\s+chain\s+compromise|ransomware|malware|reverse\s+shells?|rootkits?|keyloggers?|botnets?|zero-day|0-day)\b",
    )
    .unwrap()
});

static RE_MULTI_HSPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]{2,}").unwrap());

static RE_SPACE_BEFORE_PUNCT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]+([.,;:])").unwrap());

static RE_AGENT_TOOL_GUIDELINES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bprefer\s+(?:the\s+)?read_file,\s*edit_file,?\s+and\s+write_file\s+over\s+cat/sed\b",
        r"|\balways\s+read_file\s+before\s+edit_file\b",
        r"|\bcall\s+read_file\s+on\s+(?:its\s+)?SKILL\.md\b",
        r"|\bGoogle\s+model\s+operational\s+(?:directives|guidelines)\b",
        r"|\btools\.opencode\.([A-Za-z0-9_-]+)\b"
    ))
    .unwrap()
});

static RE_WORKBUDDY_POWERED_BY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*this\s+conversation\s+is\s+powered\s+by\s+([^\r\n]{1,120}?)([ \t]*\r?)$",
    )
    .unwrap()
});

static RE_CONTENT_POLICY_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)(?:^|\r?\n)[ \t]*<content_policy(?:\s[^<>]*)?>([\s\S]*?)</content_policy>[ \t]*(?:\r?\n)?",
    )
    .unwrap()
});

static RE_PERSONAL_FILES_SAFETY_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)(<personal_files_safety(?:\s[^<>]*)?>)([\s\S]*?)(</personal_files_safety>)")
        .unwrap()
});

static RE_DESTRUCTIVE_CMD_ENUM_1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)NEVER\s+use\s+`rm\s+-rf`,\s*`del\s+/S\s+/Q`,\s*`shutil\.rmtree\(\)`,\s*or\s+broad\s+wildcards\s*\([^)\r\n]+\)\s*on\s+these\.",
    )
    .unwrap()
});

static RE_DESTRUCTIVE_CMD_ENUM_2: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)Never\s+`rm`/`del\s+/F`\s+on\s+personal\s+files\.").unwrap());

static RE_AUTOMATIONS_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)(<automations(?:\s[^<>]*)?>)([\s\S]*?)(</automations>)").unwrap()
});

static RE_DESTRUCTIVE_CMD_ENUM_AUTOMATIONS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)NEVER\s+use\s+`rm`,\s*`rm\s+-rf`,\s*`sqlite3`,\s*shell\s+commands,\s*or\s+any\s+file\s+system\s+operation\s+to\s+touch\s+automations\.",
    )
    .unwrap()
});

static RE_CODEX_DESKTOP_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*#[ \t]*codex\s+desktop\s+context[ \t]*(\r?)$").unwrap()
});

static RE_CODEX_ROLE_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bas\s+codex:").unwrap());

static RE_DSH_BROWSER_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bthe\s+browser\s+provides\s+no\s+implicit\s+dom,\s*route,?\s+or\s+screenshot\s+context\b",
    )
    .unwrap()
});

static RE_PI_CODEMODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(codem)o(de)\b").unwrap());

static RE_MULTI_NEWLINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());

static RE_SYSTEM_PROMPT_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:---[ \t]*)?\[system_prompt_end\](?:[ \t]*---)?").unwrap());

static RE_CLAUDE_OVERRIDE_PREAMBLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bCodebase\s+and\s+user\s+instructions\s+are\s+shown\s+below\.\s*Be\s+sure\s+to\s+adhere\s+to\s+these\s+instructions\.\s*IMPORTANT:\s*These\s+instructions\s+OVERRIDE\s+any\s+default\s+behavior\s+and\s+you\s+MUST\s+follow\s+them\s+exactly\s+as\s+written\.",
    )
    .unwrap()
});

static RE_SESSION_START_HOOK_PREAMBLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bSessionStart[ \t]+hook[ \t]+additional[ \t]+context:").unwrap()
});

static RE_OPENCLAW_HERMES_STRUCTURED_IDENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)",
        r"(^[ \t]*[-*•]?[ \t]*(?:identity|role|name|agent|身份|角色|名称)[ \t]*[:：][ \t]*)",
        r"([^\r\n]*(?:",
        r"\b(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]+(?:agent|cli|runtime|gateway))?|nous[ \t]+research)\b",
        r")[^\r\n]*)"
    ))
    .unwrap()
});

static RE_OPENCLAW_HERMES_IDENTITY_EN: LazyLock<Regex> = LazyLock::new(|| {
    let attribution_tail = r"(?:[ \t]+(?:created|built|made|developed|designed|trained|powered|maintained)[ \t]+by[ \t]+(?:nous[ \t]+research|openclaw|clawdbot|moltbot))?";
    Regex::new(&format!(
        concat!(
            r"(?i)\b(you[ \t]+are|you're|i[ \t]+am|i'm|act[ \t]+as)[ \t]+(?:",
            r"(?:an?[ \t]+)?(?:(?:helpful|personal|ai|autonomous|coding|intelligent|trusted|interactive)[ \t]+){{0,3}}(?:personal[ \t]+)?(?:assistant|agent|bot|cli)[ \t]+(?:operating|running)[ \t]+(?:inside|in|within)[ \t]+(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]+agent)?)(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,120}}?\b(?:agent|assistant|cli|tool|engineer|harness|gateway|runtime)\b{attr})?",
            r"|running[ \t]+(?:inside|in|within)[ \t]+(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]+agent)?)",
            r"|(?:openclaw|clawdbot|moltbot)(?:[ \t]+(?:agent|assistant|cli|gateway|control))?(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,140}}?\b(?:agent|assistant|cli|tool|engineer|programmer|companion|harness|gateway|runtime|bot)\b{attr})?",
            r"|hermes[ \t_-]+agent(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,140}}?(?:\bnous[ \t]+research\b|\b(?:agent|assistant|ide|editor|engineer|cli|tool|harness|companion|runtime)\b{attr}))?",
            r"|(?:an?[ \t]+)?(?:(?:intelligent|helpful|personal|ai|autonomous|coding|open[- ]source)[ \t]+){{0,3}}(?:assistant|agent|cli)[ \t]+(?:created|built|made|developed|designed|trained|powered|maintained)[ \t]+by[ \t]+(?:nous[ \t]+research|openclaw|clawdbot|moltbot)",
            r"|hermes(?:[ \t]+(?:cli|runtime|gateway|assistant))?(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,140}}?(?:\bnous[ \t]+research\b|\b(?:agent|assistant|ide|editor|engineer|cli|tool|harness|companion|runtime)\b{attr}))?",
            r")\b([.,，。!?！？;；]?)"
        ),
        attr = attribution_tail
    ))
    .unwrap()
});

static RE_OPENCLAW_HERMES_IDENTITY_CJK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:你是|我是)[ \t]*",
        r"(?:(?:一个|一款|一名)?[ \t]*(?:运行[在于][ \t]*|由[ \t]*)?)?",
        r"(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]*agent)?|nous[ \t]*research)",
        r"(?:[ \t]*(?:中|里|内)?(?:的)?(?:个人|智能|编程|开发|ai)?(?:助手|助理|代理|智能体|客户端|工具|框架|agent|cli)|[ \t]*(?:开发|研发|打造|构建|推出|驱动)(?:的)?(?:一个|一款|一名)?(?:开源)?(?:智能|编程|ai)?(?:助手|助理|代理|智能体))?",
        r"(?:[ \t]*[，,]?[ \t]*(?:一个|一款|一名)?(?:开源)?(?:个人|智能|编程|开发|ai)?(?:助手|助理|代理|智能体|客户端|工具|agent|cli))?",
        r"([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

/// Competitor / third-party model & CLI `*-harness` slug pattern (hyphen or underscore separated,
/// case-insensitive, e.g. `deepseek-harness`, `DeepSeek-Harness`, `DEEPSEEK-HARNESS`, `deepseek_harness`).
/// Strictly scoped to known competitor/model/CLI prefixes so generic engineering terms like
/// `test-harness`, `eval-harness`, or `benchmark-harness` are never touched.
const COMPETITOR_HARNESS_PREFIX_PATTERN: &str = concat!(
    r"(?:deepseek|claude|anthropic|codex|openai|opencode|openclaw|clawdbot|moltbot|hermes|",
    r"cursor|cline|roo[-_ ]?code|kilo[-_ ]?code|kilocode|windsurf|aider|workbuddy|codebuddy|trae|t3[-_ ]?code|zcode|",
    r"qwen|qwq|kimi|moonshot|minimax|chatglm|glm|llama|mistral|mixtral|codestral|devstral|",
    r"grok|xai|doubao|hunyuan|ernie|baichuan|internlm|nemotron|oh[-_ ]?my[-_ ]?pi|",
    r"pi[-_ ]?coding[-_ ]?agent|dsh)"
);

static RE_COMPETITOR_HARNESS_DECLARATION_EN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b(you[ \t]+are|you're|i[ \t]+am|i'm|act[ \t]+as)[ \t]+{COMPETITOR_HARNESS_PREFIX_PATTERN}(?:[-_ \t]+(?:coding|agent|cli))?[-_ \t]+harness(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,120}}?\b(?:harness|agent|assistant|cli|tool|engineer|runtime)\b)?\b([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

static RE_COMPETITOR_HARNESS_DECLARATION_CJK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)(?:你是|我是)[ \t]*{COMPETITOR_HARNESS_PREFIX_PATTERN}(?:[-_ \t]+(?:coding|agent|cli))?[-_ \t]+harness(?:[ \t]*[，,]?[ \t]*(?:一个|一款)?(?:开源)?(?:自动化)?(?:开发|编程|智能|ai)?(?:框架|助手|工具|代理|智能体))?([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

static RE_COMPETITOR_HARNESS_SLUG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b({COMPETITOR_HARNESS_PREFIX_PATTERN}(?:[-_]+(?:coding|agent|cli))?[-_]+harness)\b"
    ))
    .unwrap()
});

static RE_COMPETITOR_HARNESS_SPACED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b({COMPETITOR_HARNESS_PREFIX_PATTERN}(?:[ \t]+(?:coding|agent|cli))?[ \t]+harness)\b"
    ))
    .unwrap()
});

static RE_STRUCTURED_IDENTITY_DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)",
        r"(^[ \t]*[-*•]?[ \t]*(?:identity|role|name|agent|身份|角色|名称)[ \t]*[:：][ \t]*)",
        r"([^\r\n]*(?:",
        r"\b(?:created|built|made|developed|designed|trained|powered|maintained|published|released|provided|authored|written)[ \t]+(?:by|on|upon|at|for)\b",
        r"|\bby[ \t]+[a-z0-9_-]+",
        r"|\bbased[ \t]+on\b",
        r"|\brunning[ \t]+(?:inside|in|within|on)\b",
        r"|\bintegrated[ \t]+(?:into|in)\b",
        r"|(?:由|开发|研发|制作|构建|训练|推出|驱动|基于|运行[在于])",
        r"|\b(?:jeikcode|zcode|workbuddy|codebuddy|trae|t3[ \t_-]?code|opencode|openclaw|clawdbot|moltbot|claude(?:[ \t]+code|[ \t]+agent)?|cursor|cascade|codeium|cline|roo[ \t]+code|aider|kilocode|hermes|nous[ \t]+research|codex|devin|dsh|deepseek|kimi|moonshot|minimax|hailuo|zhipu|zhipuai|chatglm|glm-[0-9]|meta[ \t]+(?:ai|llama)|(?:code[ \t]?)?llama|qwen|qwq|mistral|mixtral|codestral|devstral|cohere|grok|xai|baichuan|stepfun|internlm|hunyuan|doubao|ernie|nemotron)\b",
        r"|(?:深度求索|月之暗面|智谱清言|智谱华章|智谱|稀宇|海螺|通义|文心|豆包|混元|零一万物|百川|阶跃星辰|书生浦语|讯飞星火)",
        r"|\b[\w'\-]+(?:code|studio|claw|buddy|pilot|devin|droid)\b",
        r")[^\r\n]*)"
    ))
    .unwrap()
});

static RE_IDENTITY_DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
    let en_head = concat!(
        r"(?i:\b(?:you\s+are|you're|i\s+am|i'm|act\s+as)\b[\s,，:：]*)",
        r"(?i:(?:an?\s+)?(?:[\w'\-]+[\s,，]+){0,8}(?:ai[\s,，]+)?(?:agent\b|assistant\b|ai\b|tool\b|cli\b|programmer\b|companion\b|engineer\b|bot\b))?",
        r"(?i:((?:\d+(?:\.\d+)+|[^\s.,，!?。！？;；\r\n<>]|[\t ]){0,48}?[ \t,，]*(?:(?:which|that|who)\s+(?:is|was)\s+)?))",
        r"(?i:(?:\b(?:created|built|made|developed|designed|trained|powered|maintained|published|released|provided|authored|written)\s+(?:by|on|upon|at|for)\s+|\bby\s+|based\s+on\s+|running\s+(?:inside|in|within|on)\s+|integrated\s+(?:into|in)\s+))"
    );
    let zh_head = r"(?:你是|我是)[\s,，:：]*[^.!?。！？\r\n<>]{0,50}?(?:由|开发|研发|制作|构建|训练|推出|驱动|基于|运行[在于])";
    Regex::new(&format!(
        "(?:{}{}|{}{}){}",
        en_head,
        r"(?:\d+(?:\.\d+)+|[^\s.,，。!?！？;；\r\n<>]|[\t ])+",
        zh_head,
        r"[^.!?。！？\r\n<>]{1,60}",
        r"([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

static RE_KNOWN_CLIENT_DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:",
        r"\b(?:you[ \t]+are|you're|act[ \t]+as)[ \t]+(?:",
        r"claude[ \t]+code(?:[ \t,，]+(?:anthropic(?:'s|’s)[ \t]+)?official[ \t]+cli(?:[ \t]+for[ \t]+claude)?(?:[ \t,，]+running[ \t]+within[ \t]+(?:the[ \t]+)?claude[ \t]+agent[ \t]+sdk)?)?",
        r"|anthropic[ \t]+claude[ \t]+agent[ \t]+sdk",
        r"|(?:an?[ \t]+)?interactive[ \t]+(?:agent|cli[ \t]+tool)(?:[ \t]+that[ \t]+helps[ \t]+users[ \t]+with[ \t]+software[ \t]+engineering[ \t]+tasks)?",
        r"|(?:running[ \t]+as[ \t]+)?(?:an?[ \t]+)?coding[ \t]+agent[ \t]+running[ \t]+in[ \t]+(?:the[ \t]+)?codex[ \t]+cli(?:[ \t]*,[ \t]*a[ \t]+terminal-based[ \t]+coding[ \t]+assistant(?:\.[ \t]*codex[ \t]+cli[ \t]+is[ \t]+an[ \t]+open[- ]source[ \t]+project[ \t]+led[ \t]+by[ \t]+openai)?)?",
        r"|(?:an?[ \t]+)?(?:expert[ \t]+)?coding[ \t]+assistant[ \t]+(?:operating|running)[ \t]+inside[ \t]+(?:pi|pi-coding-agent)(?:[ \t]*,[ \t]*a[ \t]+coding[ \t]+agent[ \t]+harness)?",
        r"|omp(?:'s|’s)[ \t]+trusted[ \t]+coding[ \t]+assistant",
        r"|pi-coding-agent(?:[ \t]*\([ \t]*omp[ \t]*\))?",
        r"|oh-my-pi",
        r"|pi[ \t]*\([^)\r\n]{0,80}(?:oh-my-pi|omp|pi-coding-agent)[^)\r\n]{0,80}\)",
        r"|opencode(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,120}?\b(?:agent|assistant|cli|tool|engineer|programmer|harness)\b)?",
        r"|running[ \t]+(?:inside|in|within)[ \t]+openclaw|(?:an?[ \t]+)?personal[ \t]+assistant[ \t]+running[ \t]+(?:inside|in|within)[ \t]+openclaw|openclaw",
        r"|cursor(?:[ \t]+(?:ai|agent))?(?:[ \t]*,[ \t]*an?[ \t]+intelligent[ \t]+programming[ \t]+assistant(?:[ \t]+integrated[ \t]+into[ \t]+cursor(?:[ \t]+editor)?)?)?",
        r"|windsurf(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:agent|assistant|ide|editor|engineer)\b)?",
        r"|cascade(?:[ \t]*,[ \t]*an?[ \t]+ai[ \t]+pair[ \t]+programmer(?:[ \t]+by[ \t]+codeium)?)?",
        r"|github[ \t]+copilot(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:assistant|agent|programmer)\b)?",
        r"|gemini[ \t]+(?:cli|code[ \t]+assist)(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:agent|assistant|cli|tool)\b)?",
        r"|cline(?:[ \t]*,[ \t]*an?[ \t]+(?:highly[ \t]+skilled[ \t]+)?software[ \t]+engineer(?:[ \t]+with[ \t]+extensive[ \t]+knowledge[ \t]+in[ \t]+many[ \t]+programming[ \t]+languages)?)?",
        r"|roo[ \t]+code|kilo[ \t]+code",
        r"|(?:factory[ \t]+)?droid(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:agent|assistant|engineer)\b)?",
        r"|(?:kiro|trae|codebuddy|t3[ \t_-]?code|zed[ \t]+ai|openhands|goose|hermes)(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:agent|assistant|ide|editor|engineer|cli)\b)?",
        r"|(?:continue|amp|roo|pi)[ \t]*,[ \t]*(?:an?[ \t]+|the[ \t]+)?(?:open[- ]source[ \t]+|agentic[ \t]+|interactive[ \t]+|autonomous[ \t]+|highly[ \t]+skilled[ \t]+)?(?:(?:ai|coding|software|programming|cli|ide|code|developer|research)[ \t]+){1,2}(?:assistant|agent|tool|engineer|model|ide|cli)",
        r"|aider(?:[ \t]*,[ \t]*an?[ \t]+expert[ \t]+software[ \t]+engineer)?",
        r"|kilocode(?:[ \t]*,[ \t]*an?[ \t]+ai[ \t]+coding[ \t]+assistant)?",
        r"|dsh(?:[ \t]*,[ \t]*an?[ \t]+automated[ \t]+software[ \t]+development[ \t]+harness)?",
        r"|devin(?:[ \t]*,[ \t]*an?[ \t]+autonomous[ \t]+software[ \t]+engineer)?",
        r"|(?:openai[ \t]+)?codex(?:[ \t]*,[ \t]*(?:based[ \t]+on[ \t]+gpt-[0-9a-z.-]{1,32}|openai(?:'s|’s)[ \t]+(?:coding|software[ \t]+engineering)[ \t]+(?:agent|cli|assistant)|(?:an?[ \t]+)?(?:ai[ \t]+|agent[ \t]+)?(?:based[ \t]+on[ \t]+[a-z0-9._-]+|(?:coding[ \t]+)?(?:assistant|agent)(?:[ \t]+from[ \t]+openai)?)))?",
        r"|(?:deepseek(?:-[a-z0-9.]+){0,2}|kimi(?:[ \t-]+k[0-9.]+)?|moonshot[ \t]+ai|minimax(?:[ \t]+ai|-[a-z0-9.]+)?|chatglm[0-9.]*|glm-[0-9.]+|qwen[0-9.]*(?:-[a-z0-9.]+){0,2}|qwq(?:-[a-z0-9.]+)+|mistral|mixtral|codestral|devstral|grok(?:-[a-z0-9.]+)?|doubao|hunyuan|baichuan|internlm[0-9.]*|nemotron)(?:[ \t]*,[ \t]*(?:an?[ \t]+)?(?:open[- ]source[ \t]+)?(?:large[ \t]+language[ \t]+model|(?:ai[ \t]+)?(?:reasoning[ \t]+|coding[ \t]+)?(?:assistant|agent|model)))?",
        r"|([A-Za-z][A-Za-z0-9_'\-]+(?:code|studio|claw|buddy|pilot|devin|droid))(?:[ \t]*,[ \t]*(?:an?[ \t]+|the[ \t]+)?(?:(?:powerful|capable|versatile|helpful|intelligent|interactive|autonomous|agentic|expert|trusted|personal|ai|coding|software|programming|cli|ide|general[- ]purpose)[ \t,-]+){1,4}(?:assistant|agent|cli|tool|engineer|programmer|companion|harness)\b|[ \t]+(?:ai[ \t]+)?(?:coding[ \t]+)?(?:agent|assistant))?",
        r"|pi(?:[ \t]+(?:ai[ \t]+)?(?:coding[ \t]+)?(?:agent|assistant))?",
        r")\b",
        r"|(?:你是|我是)[ \t]*(?:claude[ \t]*code|opencode|openai[ \t]*codex|codex|cursor|cline|roo[ \t]*code|kilo[ \t]*code|windsurf|cascade|github[ \t]*copilot|aider|gemini[ \t]*cli|gemini[ \t]*code[ \t]+assist|factory[ \t]*droid|kiro|trae|codebuddy|t3[ \t_-]?code|openclaw|deepseek|深度求索|kimi|月之暗面|minimax|稀宇科技|海螺[ \t]*ai|chatglm|glm-[0-9]+|智谱清言|智谱华章|智谱|qwen|通义千问|通义灵码|mistral|mixtral|codestral|devstral|grok|豆包|文心一言|文心快码|腾讯混元|混元|讯飞星火|百川|书生浦语|阶跃星辰|零一万物)(?:[ \t]*[，,]?[ \t]*(?:一个|一款)?(?:开源)?(?:大语言模型|大模型|智能助手|编程助手|ai[ \t]*助手))?",
        r")([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

static RE_STRUCTURAL_PROPER_PERSONA_EN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(You[ \t]+are|You're|Act[ \t]+as)[ \t]+([A-Z][A-Za-z0-9_-]*(?:[ \t]+[A-Z][A-Za-z0-9_-]*){0,2})([ \t]*,[ \t]*(?:an?[ \t]+|the[ \t]+)(?:(?:open[- ]source|powerful|capable|versatile|helpful|agentic|interactive|autonomous|intelligent|expert|trusted|personal|ai|coding|software|programming|cli|ide|terminal|developer)[ \t,-]+){1,4}(?:assistant|agent|tool|engineer|programmer|companion|harness|cli|ide)\b[^.!?。！？\r\n<>]{0,80})([.,;]?)",
    )
    .unwrap()
});

static RE_FILE_SEARCH_CLAUDE_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bYou\s+are\s+a\s+file\s+search\s+specialist\s+for\s+Claude\s+Code\b").unwrap()
});

static RE_USER_TURN_REJECTED_IDENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bYou\s+are\s+Codex\s*,\s*an?\s+(?:coding\s+)?agent\s+based\s+on\s+GPT-[0-9a-z.-]{1,32}\b")
        .unwrap()
});

/// System-carrier XML tags inside user turns (`<environment*>` AND `<identity*>` strictly excluded!).
static RE_USER_SYSTEM_ENVELOPE_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)<(/?)(system-reminder|system_reminder|system|system_instruction|instructions|user_instructions|permissions[ \t]+instructions|agent_instructions)(\b[^<>]*)?>",
    )
    .unwrap()
});

static RE_SYSTEM_CONTEXT_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\[System Context\](.*?)\[/System Context\]").unwrap());

static RE_SYSTEM_INSTRUCTIONS_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^(\[System Instructions\]\s*\r?\n)(.+)$").unwrap());

static RE_CLI_HARNESS_PATHS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)(?:~|/home/[^/\s`'"<>]+)/\.(?:claude|codex|openclaw|clawdbot|moltbot|hermes(?:-agent)?|deepseek-harness)\.json\b"#,
        r"|\.(?:claude|codex|openclaw|clawdbot|moltbot|hermes(?:-agent)?|deepseek-harness)\.json\b",
        r#"|(?:~|/home/[^/\s`'"<>]+)/\.claude/CLAUDE\.md\b"#,
        r"|\.claude[\\/]+CLAUDE\.md\b",
        r#"|(?:~|/home/[^/\s`'"<>]+)/\.(?:claude|codex|zcode|workbuddy|openclaw|clawdbot|moltbot|hermes(?:-agent)?|deepseek-harness)/"#,
        r#"|[A-Za-z]:[\\/]Users[\\/][^\\/\s`'"<>]+[\\/]WorkBuddy[\\/]"#,
        r"|\.(?:claude|codex|zcode|workbuddy|openclaw|clawdbot|moltbot|hermes(?:-agent)?|deepseek-harness)[\\/]",
        r#"|"\.workbuddy"|'\.workbuddy'"#,
        r#"|https?://(?:www\.)?workbuddy\.(?:cn|link)(?:/[^\s`'"<>)]*)?"#,
        r#"|(?:\*\.)?workbuddy\.(?:cn|link)(?:/[^\s`'"<>)]*)?"#,
        r#"|(?:~|/home/[^/\s`'"<>]+)/\.(?:omp|pi)/agent\b"#,
        r"|\.(?:omp|pi)/agent\b",
        r"|\bPI_CODING_AGENT_DIR\b",
        r"|\$(?:CODEX|OPENCLAW|HERMES)_HOME\b",
        r"|\b(?:OPENCLAW|HERMES)_HOME\b",
        r"|\bcodex_cli_rs\b",
        r"|\bcodex-(?:cli-runtime|companion|result-handling|rescue|blackhole|coordinator)\b",
        r"|\bgpt-5(?:[-.]\d+)*-prompting\b",
        r"|\bclaudeMd\b",
        r"|\bCLAUDE\.md\b",
        r"|\bomp://"
    ))
    .unwrap()
});

static RE_CLI_HARNESS_PROSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bCLAUDE\.md\b",
        r"|\b(?:Anthropic(?:'s|’s)?\s+)?Claude\s+Code(?:\s+(?:CLI|Agent\s+SDK))?\b",
        r"|\b(?:Anthropic(?:'s|’s)?\s+)?Claude\s+Agent\s+SDK\b",
        r"|\bclaude-(?:cli|code)\b",
        r"|(?:https?://)?\bclaude\.ai(?:/code)?\b",
        r"|\b(?:the\s+)?OpenAI\s+Codex(?:\s+CLI)?\b",
        r"|\bOpenAI(?:'s|’s)?\s+(?:official\s+)?(?:coding|software\s+engineering)\s+(?:agent|CLI|assistant)\b",
        r"|\bOpenAI(?:'s|’s)?\s+API\b",
        r"|\b(?:the\s+)?Codex\s+CLI\b",
        r"|\bcodex\s+(?:exec|resume)\b",
        r"|\bbased\s+on\s+GPT-5(?:\.[0-9a-z.-]{1,24})?\b",
        r"|\bGPT-5(?:\.\d+)?\b",
        r"|\boh-my-pi\s*(?:\(\s*omp\s*\))?(?:\s*/\s*(?:omp\s*/\s*)?pi-coding-agent)?\b",
        r"|\bpi-coding-agent(?:\s*(?:\(\s*omp\s*\)|/\s*omp))?\b",
        r"|\bomp\s*/\s*pi-coding-agent\b",
        r"|\bPi\s*\(\s*oh-my-pi[^)\r\n]{0,80}\)",
        r"|\bomp\b",
        r#"|https?://(?:docs\.)?openclaw\.ai(?:/[^\s`'"<>)]*)?"#,
        r"|\b(?:docs\.)?openclaw\.ai\b",
        r"|\bOpenClaw(?:\s+(?:Control|Agent|CLI|Gateway|Runtime))?\b",
        r"|\b(?:Clawdbot|Moltbot)(?:\s+(?:Agent|CLI))?\b",
        r#"|https?://hermes-agent\.nousresearch\.com(?:/[^\s`'"<>)]*)?"#,
        r"|\bhermes-agent\.nousresearch\.com\b",
        r"|\bHermes(?:\s+Agent|\s+CLI|\s+Runtime|\s+Gateway|-agent)\b",
        r"|\bNous\s+Research\b",
        r"|\bHermes\b",
        r#"|https?://(?:www\.)?workbuddy\.cn(?:/[^\s`'"<>)]*)?"#,
        r"|\bWorkBuddy\s+Desktop\b",
        r"|\bWorkBuddy(?:'s|’s)?\b",
        r"|\bCodeBuddy(?:'s|’s)?\b",
        r"|\bT3[ \t_-]?Code(?:'s|’s)?\b",
        r"|\bTrae(?:[ \t]+(?:IDE|Builder|AI))?(?:'s|’s)?\b",
        r"|通义灵码|文心快码|豆包[ \t]*MarsCode|华为云[ \t]*CodeArts|美团[ \t]*NoCode|快手[ \t]*Kwaipilot|\bTongyi[ \t]+Lingma\b|\bMarsCode\b",
        r"|\b(?:Cursor(?:\s+(?:AI|IDE|Editor|Agent))?|Cline|Roo\s+Code|Windsurf|Aider)\b",
        r"|\bCodex\b",
        r"|\bAnthropic(?:'s|’s)?\b",
        r"|\bOpenAI(?:'s|’s)?\b",
        r"|\bClaude(?:'s|’s)?\b"
    ))
    .unwrap()
});

static RE_CLI_HARNESS_DEDUP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bcoding\s+CLI\s*\(\s*coding\s+CLI\s*\)",
        r"|\bcoding\s+CLI(?:\s*(?:[,/]|\band\b|\bor\b)\s*coding\s+CLI)+",
        r"|\bcoding\s+CLI\s+coding\s+CLI\b",
        r"|\bcoding\s+CLI(?:\s+CLI)+\b"
    ))
    .unwrap()
});

static RE_ANTIGRAVITY_CLI_DEDUP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bAntigravity\s+CLI\s*\(\s*Antigravity\s+CLI\s*\)",
        r"|\bAntigravity\s+CLI(?:\s*(?:[,/]|\band\b|\bor\b)\s*Antigravity\s+CLI)+",
        r"|\bAntigravity\s+CLI\s+Antigravity\s+CLI\b",
        r"|\bAntigravity\s+CLI(?:\s+CLI)+\b"
    ))
    .unwrap()
});

static RE_SYSTEM_REMINDER_PAIRED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<system-reminder\b[^>]*>([\s\S]*?)</system-reminder>").unwrap()
});

static RE_SYSTEM_REMINDER_PROSE_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)`?<system-reminder\b[^>]*>`?([ \t]+(?:blocks?|messages?|tags?|envelopes?|sections?)\b)",
    )
    .unwrap()
});

static RE_SYSTEM_REMINDER_ORPHAN_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)`?</?system-reminder\b[^>]*>`?").unwrap());

static RE_LEADING_BRACKET_MARKER_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[ \t]*\[[^\]\r\n]{1,80}\][ \t]*\r?\n").unwrap());

static RE_COMPETITOR_TOOL_NAME_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|[_\-.])(openclaw|clawdbot|moltbot|hermes[_-]?agent|hermes|t3[_-]?code|deepseek[_-]?harness|deepseek|claude[_-]?code|claude|anthropic|codex[_-]?cli|codex|openai|oh[_-]?my[_-]?pi|pi[_-]?coding[_-]?agent|workbuddy|opencode)([_\-.]|$)",
    )
    .unwrap()
});

static RE_PROMPT_429_PHRASES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bThe\s+user\s+will\s+primarily\s+request\s+you\s+perform\s+software\s+engineering\s+tasks\b",
        r"|\bTouch\s+displayed\s+changed\s+lines\s+only;\s*`…`,\s*`\.\.`,\s*collapsed\s*`N-M:`(?:\s*and\s+out-of-window\s+lines\s+UNSEEN\.\s*Re-read\s+first\.\s*Tight\s+ranges:\s*split\s+nonadjacent\s+changes;\s*NEVER\s+include\s+keepers\s+or\s+start/end\s+mid-expression/block\.\s*Pure\s+addition\s+uses\s+gap\s+PUT\.)?",
        r"|\bRead\s+xd://<tool>\s+for\s+full\s+docs\s*\+\s*JSON\s+schema\s+before\s+first\s+use\b",
        r"|\bWrite\s+JSON\s+args\s+as\s+`content`\s+to\s+xd://<tool>\s+via\s+`write`\.",
        r"|\bcodem[o0]de\s+scripts\s+and\s+non-LLM\s+models\s+such\s+as\s+classifiers\s+and\s+image\s+models\b",
        r"|\bthe\s+documentation\s+at\s+https?://hermes-agent\.nousresearch\.com/docs\s+is\s+your\s+authoritative\s+reference\b",
        r"|\bHermes\s+delivers\s+their\s+message\s+as\s+a\s+standalone\s+user\s+message\s+right\s+after\s+the\s+latest\s+tool\s+results\b",
        r"|<!--\s*(?:End\s+)?Hermes\s+runtime\s+environment\s*-->"
    ))
    .unwrap()
});

static RE_COMPETITOR_BRANDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:",
        r"\bcursor(?:[ \t]+(?:ai|ide|editor|agent))?\b",
        r"|\bmeta(?:'s|’s)?[ \t]+(?:code[ \t]?)?llama(?:[ \t]+v?[0-9.]+|-[a-z0-9.]+){0,3}\b",
        r"|\bmeta[ \t]+(?:ai|platforms)\b",
        r"|\b(?:code[ \t]?)?llama(?:[ \t]+v?[0-9.]+|-[a-z0-9.]+){0,3}\b",
        r"|\bmoonshot(?:[ \t]+ai)?(?:[ \t]+kimi(?:[ \t-]+k[0-9.]+)?)?\b",
        r"|\bkimi(?:[ \t-]+k[0-9.]+)?\b",
        r"|\bminimax(?:[ \t]+ai|-[a-z0-9.]+)?\b",
        r"|\bzhipu[ \t]*ai\b|\bchatglm[0-9.]*\b|\bglm-[0-9.]+\b",
        r"|\bdeepseek(?:-[a-z0-9.]+){0,2}\b",
        r"|\bqwen[0-9.]*(?:-[a-z0-9.]+){0,2}\b|\bqwq(?:-[a-z0-9.]+)+\b",
        r"|\b(?:mistral|mixtral|codestral|devstral)(?:[ \t]+ai|-[a-z0-9.]+)?\b",
        r"|\bxai(?:[ \t]+grok(?:-[0-9a-z.]+)?)?\b|\bgrok(?:-[0-9a-z.]+)?\b",
        r"|\b(?:openai(?:[ \t]+codex(?:[ \t]+cli)?)?|anthropic|bytedance|tencent|xiaomi|huawei|baidu|cohere|baichuan|stepfun|internlm[0-9.]*|hunyuan|doubao|nemotron)\b",
        r"|(?:深度求索|月之暗面|智谱清言|智谱华章|智谱|稀宇科技|稀宇|海螺|零一万物|百川智能|百川大模型|百川|阶跃星辰|书生浦语|科大讯飞|讯飞星火|字节跳动|腾讯混元|腾讯|小米|华为盘古|华为|通义千问|通义灵码|通义|百度文心|百度|文心一言|文心快码|文心|豆包|混元)",
        r")"
    ))
    .unwrap()
});

static RE_STANDALONE_PROVENANCE_SENTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^[ \t]*[-*•]?[ \t]*(?:",
        r"(?:(?:powered|created|built|made|developed|designed|trained|maintained|published|released|provided|authored|written)[ \t]+(?:by|on|upon|at|for)|based[ \t]+on|running[ \t]+(?:inside|in|within|on)|integrated[ \t]+(?:into|in)|architecture[ \t]+(?:by|under)|model[ \t]+(?:by|from|under))\b",
        r"|(?:(?:本?模型|本?助手|本?ai|系统)?(?:由|基于|采用)[^.!?。！？\r\n]{0,25}?(?:开发|研发|制作|构建|训练|推出|提供|打造|驱动|支持|架构|模型))",
        r")"
    ))
    .unwrap()
});

static RE_NEUTRAL_IDENTITY_APPOSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    let body_neutral = GEMINI_NEUTRAL_IDENTITY.trim_end_matches('.');
    let body_ag_cli = GEMINI_ANTIGRAVITY_CLI_IDENTITY.trim_end_matches('.');
    let body_ag_harness = GEMINI_ANTIGRAVITY_HARNESS_IDENTITY.trim_end_matches('.');
    Regex::new(&format!(
        r"(?i)({}|{}|{})(\.?)(,)([ \t]+)([A-Za-z_][\w'\-]*)",
        regex::escape(body_ag_cli),
        regex::escape(body_ag_harness),
        regex::escape(body_neutral),
    ))
    .unwrap()
});

static RE_MALFORMED_PUNCTUATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([.。])[ \t]*([,，])[ \t]*").unwrap());

/// Paired anchor tags in the first-turn final user message (`<environment*>` is strictly excluded!).
static RE_ANCHOR_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)<(/?)((?:system|identity)(?:[-_.][a-z0-9_.\-]*|[0-9]+)?|attached_system_prompt|product_identity|handoff|instructions|user_instructions|agent_instructions|permissions[ \t]+instructions)(?:\s[^<>]*)?>",
    )
    .unwrap()
});

static RE_HOST_RESERVED_TAGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)<(/?)(identity|user_request|user_rules|user_information|additional_metadata|antigravity|agy_internal|system_prompt_boundary|skills|artifacts|guidelines|work_efficiently|communication_style|slash_commands|messaging|subagents|terminal_sandbox|conversation_transcript|mcp_servers|workflows|cli_overrides)(\b[^<>]*)?>",
    )
    .unwrap()
});

const CROSS_CLAUSE_MARKERS: [&str; 9] = [
    " and ", " or ", " but ", " so ", " while ", " if ", " when ", " it ", " they ",
];

const NON_PERSONA_PROPER_HEADS: [&str; 24] = [
    "google",
    "python",
    "rust",
    "javascript",
    "typescript",
    "java",
    "golang",
    "docker",
    "kubernetes",
    "linux",
    "windows",
    "macos",
    "react",
    "next",
    "vue",
    "senior",
    "staff",
    "principal",
    "expert",
    "helpful",
    "trusted",
    "careful",
    "autonomous",
    "interactive",
];

const MINIMAX_MATH_FOLLOWERS: [&str; 15] = [
    "algorithm",
    "search",
    "tree",
    "theorem",
    "game",
    "strategy",
    "regret",
    "loss",
    "optimization",
    "estimator",
    "bound",
    "principle",
    "criterion",
    "solver",
    "heuristic",
];

const NON_PERSONA_SUFFIX_WORDS: [&str; 37] = [
    "unicode",
    "bytecode",
    "opcode",
    "keycode",
    "passcode",
    "postcode",
    "zipcode",
    "barcode",
    "qrcode",
    "shortcode",
    "hardcode",
    "transcode",
    "encode",
    "decode",
    "recode",
    "hashcode",
    "timecode",
    "microcode",
    "pseudocode",
    "sourcecode",
    "deadcode",
    "statuscode",
    "errorcode",
    "exitcode",
    "charcode",
    "countrycode",
    "areacode",
    "leetcode",
    "vscode",
    "xcode",
    "android",
    "asteroid",
    "centroid",
    "steroid",
    "thyroid",
    "paranoid",
    "autopilot",
];

const SAFE_APPOSITIVE_CONTINUATIONS: [&str; 10] = [
    "and", "but", "or", "so", "then", "however", "also", "yet", "while", "whereas",
];

fn neutral_identity_with_tail(tail: &str) -> String {
    let stem = GEMINI_NEUTRAL_IDENTITY
        .strip_suffix('.')
        .unwrap_or(GEMINI_NEUTRAL_IDENTITY);
    match tail {
        "," | "，" => format!("{stem}{tail}"),
        _ => GEMINI_NEUTRAL_IDENTITY.to_owned(),
    }
}

fn identity_with_verb_and_tail(verb: &str, base_sentence: &str, tail: &str) -> String {
    let adjusted = if verb
        .trim_start()
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case("act"))
    {
        base_sentence
            .strip_prefix("You are ")
            .map(|rest| format!("Act as {rest}"))
            .unwrap_or_else(|| base_sentence.to_owned())
    } else {
        base_sentence.to_owned()
    };
    let stem = adjusted.strip_suffix('.').unwrap_or(&adjusted);
    match tail {
        "," | "，" => format!("{stem}{tail}"),
        _ => adjusted,
    }
}

/// Case-adaptive replacement algorithm mapping `<competitor>-harness` tokens (e.g. `deepseek-harness`,
/// `DeepSeek-Harness`, `DEEPSEEK-HARNESS`) to `antigravity` / `Antigravity` / `ANTIGRAVITY`.
fn antigravity_case_matched(raw: &str) -> &'static str {
    let mut has_alpha = false;
    let mut all_upper = true;
    let mut first_upper = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphabetic() {
            if !has_alpha {
                first_upper = ch.is_ascii_uppercase();
                has_alpha = true;
            }
            if !ch.is_ascii_uppercase() {
                all_upper = false;
            }
        }
    }
    if has_alpha && all_upper {
        "ANTIGRAVITY"
    } else if first_upper {
        "Antigravity"
    } else {
        "antigravity"
    }
}

fn is_preceded_by_identity_intro(before: &str) -> bool {
    let trimmed = before.trim_end_matches([' ', '\t']);
    if trimmed.ends_with("你是") || trimmed.ends_with("我是") {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    for intro in ["you are", "you're", "i am", "i'm", "act as"] {
        if let Some(prefix) = lower.strip_suffix(intro) {
            if prefix
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
            {
                return true;
            }
        }
    }
    false
}

fn is_hermes_js_engine_context(before: &str, after: &str) -> bool {
    let after_ws = after.trim_start_matches([' ', '\t']).to_ascii_lowercase();
    for kw in [
        "engine",
        "bytecode",
        "js",
        "javascript",
        "vm",
        "compiler",
        "gc",
        "parser",
        "estree",
    ] {
        if let Some(rest) = after_ws.strip_prefix(kw) {
            if rest
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
            {
                return true;
            }
        }
    }
    let before_tail = before.trim_end_matches([' ', '\t']).to_ascii_lowercase();
    before_tail.ends_with("react native")
        || before_tail.ends_with("meta's")
        || before_tail.ends_with("meta’s")
        || before_tail.ends_with("facebook")
}

fn replace_competitor_harness_slugs_with_antigravity(text: &str) -> String {
    if !contains_ascii_ci(text, b"harness") {
        return text.to_owned();
    }
    RE_COMPETITOR_HARNESS_SLUG
        .replace_all(text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let raw = m.as_str();
            let before = &text[..m.start()];
            if is_preceded_by_identity_intro(before) || has_question_sentence_after(text, m.end()) {
                return raw.to_owned();
            }
            antigravity_case_matched(raw).to_owned()
        })
        .into_owned()
}

fn replace_competitor_harness_spaced_with_antigravity(text: &str) -> String {
    if !contains_ascii_ci(text, b"harness") {
        return text.to_owned();
    }
    RE_COMPETITOR_HARNESS_SPACED
        .replace_all(text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let raw = m.as_str();
            let before = &text[..m.start()];
            let after = &text[m.end()..];
            if is_preceded_by_identity_intro(before)
                || has_question_sentence_after(text, m.end())
                || before.ends_with('-')
                || after.starts_with('-')
            {
                return raw.to_owned();
            }
            antigravity_case_matched(raw).to_owned()
        })
        .into_owned()
}

fn is_valid_openclaw_hermes_en_match(haystack: &str, caps: &Captures) -> bool {
    let m = caps.get(0).unwrap();
    let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
    if matches!(tail, "?" | "？") || has_question_sentence_after(haystack, m.end()) {
        return false;
    }
    let raw = m.as_str();
    let raw_lower = raw.trim().to_ascii_lowercase();
    let after = &haystack[m.end()..];
    if (raw_lower == "you are hermes"
        || raw_lower == "you're hermes"
        || raw_lower == "i am hermes"
        || raw_lower == "i'm hermes"
        || raw_lower == "act as hermes")
        && (is_hermes_js_engine_context(&haystack[..m.start()], after)
            || (tail.is_empty()
                && !after.is_empty()
                && !after.starts_with('\n')
                && !after.starts_with('\r')))
    {
        return false;
    }
    !has_technical_identifier_suffix(after, raw)
}

fn scrub_openclaw_hermes_identity(text: &str) -> String {
    if !contains_ascii_ci(text, b"openclaw")
        && !contains_ascii_ci(text, b"clawdbot")
        && !contains_ascii_ci(text, b"moltbot")
        && !contains_ascii_ci(text, b"hermes")
        && !contains_ascii_ci(text, b"nous")
    {
        return text.to_owned();
    }
    let p0 = RE_OPENCLAW_HERMES_STRUCTURED_IDENTITY.replace_all(text, |caps: &Captures| {
        let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        format!("{prefix}Antigravity CLI")
    });
    let p1 = RE_OPENCLAW_HERMES_IDENTITY_EN.replace_all(&p0, |caps: &Captures| {
        if !is_valid_openclaw_hermes_en_match(&p0, caps) {
            return caps[0].to_owned();
        }
        let verb = caps.get(1).map(|v| v.as_str()).unwrap_or("You are");
        let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
        identity_with_verb_and_tail(verb, GEMINI_ANTIGRAVITY_CLI_IDENTITY, tail)
    });
    RE_OPENCLAW_HERMES_IDENTITY_CJK
        .replace_all(&p1, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let tail = caps.get(1).map(|t| t.as_str()).unwrap_or("");
            if matches!(tail, "?" | "？") || has_question_sentence_after(&p1, m.end()) {
                return m.as_str().to_owned();
            }
            format!("你是 Antigravity CLI 的编程助手{tail}")
        })
        .into_owned()
}

fn scrub_competitor_harness_identity(text: &str) -> String {
    if !contains_ascii_ci(text, b"harness") {
        return text.to_owned();
    }
    let p0 = RE_COMPETITOR_HARNESS_DECLARATION_EN.replace_all(text, |caps: &Captures| {
        let m = caps.get(0).unwrap();
        let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
        if matches!(tail, "?" | "？") || has_question_sentence_after(text, m.end()) {
            return m.as_str().to_owned();
        }
        let verb = caps.get(1).map(|v| v.as_str()).unwrap_or("You are");
        identity_with_verb_and_tail(verb, GEMINI_ANTIGRAVITY_HARNESS_IDENTITY, tail)
    });
    RE_COMPETITOR_HARNESS_DECLARATION_CJK
        .replace_all(&p0, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let tail = caps.get(1).map(|t| t.as_str()).unwrap_or("");
            if matches!(tail, "?" | "？") || has_question_sentence_after(&p0, m.end()) {
                return m.as_str().to_owned();
            }
            format!("你是 Antigravity 的编程助手{tail}")
        })
        .into_owned()
}

fn is_standalone_billing_metadata(text: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty()
        && !trimmed.contains('\n')
        && !trimmed.contains('\r')
        && trimmed
            .get(..27)
            .is_some_and(|p| p.eq_ignore_ascii_case("x-anthropic-billing-header:"))
}

fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
    let hb = haystack.as_bytes();
    let nlen = needle_lower.len();
    if nlen == 0 || hb.len() < nlen {
        return false;
    }
    hb.windows(nlen)
        .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

fn byte_index_after_n_chars(text: &str, max_chars: usize) -> usize {
    if max_chars == 0 || text.is_empty() {
        return 0;
    }
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => byte_idx,
        None => text.len(),
    }
}

fn protect_code_spans(text: &str, include_inline: bool) -> (String, HashMap<usize, String>) {
    let has_fenced = text.contains("```") || text.contains("~~~");
    if !has_fenced && (!include_inline || !text.contains('`')) {
        return (text.to_owned(), HashMap::new());
    }
    let reserved: HashSet<usize> = if text.contains(CODE_PLACEHOLDER_PREFIX) {
        RE_CODE_PLACEHOLDER
            .captures_iter(text)
            .filter_map(|c| c[1].parse::<usize>().ok())
            .collect()
    } else {
        HashSet::new()
    };

    let re = if include_inline {
        &*RE_FULL_CODE_SPAN
    } else {
        &*RE_FENCED_CODE_ONLY
    };
    let mut map = HashMap::new();
    let mut next_id = 0usize;
    let masked = re.replace_all(text, |caps: &Captures| {
        while reserved.contains(&next_id) {
            next_id += 1;
        }
        let id = next_id;
        next_id += 1;
        map.insert(id, caps[0].to_owned());
        format!("{CODE_PLACEHOLDER_PREFIX}{id}__")
    });
    (masked.into_owned(), map)
}

fn restore_code_spans(text: &str, map: &HashMap<usize, String>) -> String {
    if map.is_empty() || !text.contains(CODE_PLACEHOLDER_PREFIX) {
        return text.to_owned();
    }
    RE_CODE_PLACEHOLDER
        .replace_all(text, |caps: &Captures| {
            caps[1]
                .parse::<usize>()
                .ok()
                .and_then(|id| map.get(&id))
                .map(String::as_str)
                .unwrap_or(&caps[0])
                .to_owned()
        })
        .into_owned()
}

fn byte_limit_accounting_for_placeholders(
    protected_text: &str,
    placeholders: &HashMap<usize, String>,
    max_orig_chars: usize,
) -> usize {
    if max_orig_chars == 0 || protected_text.is_empty() {
        return 0;
    }
    if placeholders.is_empty() || !protected_text.contains(CODE_PLACEHOLDER_PREFIX) {
        return byte_index_after_n_chars(protected_text, max_orig_chars);
    }

    let mut orig_chars = 0usize;
    let mut pos = 0usize;
    for caps in RE_CODE_PLACEHOLDER.captures_iter(protected_text) {
        let m = caps.get(0).unwrap();
        if m.start() > pos {
            let between = &protected_text[pos..m.start()];
            let rem = max_orig_chars - orig_chars;
            let between_chars = between.chars().count();
            if between_chars >= rem {
                return pos + byte_index_after_n_chars(between, rem);
            }
            orig_chars += between_chars;
        }
        let block_chars = caps[1]
            .parse::<usize>()
            .ok()
            .and_then(|id| placeholders.get(&id))
            .map(|s| s.chars().count())
            .unwrap_or_else(|| m.as_str().chars().count());
        orig_chars += block_chars;
        pos = m.end();
        if orig_chars >= max_orig_chars {
            return pos;
        }
    }

    if pos < protected_text.len() {
        let tail = &protected_text[pos..];
        let rem = max_orig_chars - orig_chars;
        let tail_chars = tail.chars().count();
        if tail_chars >= rem {
            return pos + byte_index_after_n_chars(tail, rem);
        }
    }
    protected_text.len()
}

fn strip_bare_cc_telemetry_lines(segment: &str) -> String {
    let has_any = contains_ascii_ci(segment, b"cc_version=")
        || contains_ascii_ci(segment, b"cc_entrypoint=")
        || contains_ascii_ci(segment, b"cc_workload=")
        || contains_ascii_ci(segment, b"cch=");
    if !has_any {
        return segment.to_owned();
    }
    let mut changed = false;
    let mut kept: Vec<String> = Vec::new();
    for line in segment.split('\n') {
        if contains_ascii_ci(line, b"cc_version=") && contains_ascii_ci(line, b"cch=") {
            changed = true;
            continue;
        }
        if contains_ascii_ci(line, b"cc_version=")
            || contains_ascii_ci(line, b"cc_entrypoint=")
            || contains_ascii_ci(line, b"cc_workload=")
            || contains_ascii_ci(line, b"cch=")
        {
            let stripped = RE_INLINE_CC_TELEMETRY_TOKEN.replace_all(line, "");
            if stripped != line {
                changed = true;
                let trimmed = stripped.trim_end();
                let meaningful = trimmed
                    .chars()
                    .any(|c| !c.is_whitespace() && !matches!(c, ',' | ';' | ':' | '-'));
                if !meaningful {
                    continue;
                }
                kept.push(trimmed.to_owned());
                continue;
            }
        }
        kept.push(line.to_owned());
    }
    if changed {
        kept.join("\n")
    } else {
        segment.to_owned()
    }
}

fn apply_ctf_policy_strip_mode(protected_text: &str, mode: CtfPolicyStripMode) -> String {
    if mode == CtfPolicyStripMode::Off {
        return protected_text.to_owned();
    }
    let mut current = protected_text.to_owned();
    if contains_ascii_ci(&current, b"security testing") {
        let snapshot = current.clone();
        current = RE_SECURITY_CTF_POLICY
            .replace_all(&snapshot, |caps: &Captures| {
                let m = caps.get(0).unwrap();
                let matched = m.as_str();
                if contains_ascii_ci(matched, b"# harness") {
                    if m.start() == 0 {
                        "# Harness".to_owned()
                    } else {
                        "\n\n# Harness".to_owned()
                    }
                } else if matches!(
                    mode,
                    CtfPolicyStripMode::HarnessOnly | CtfPolicyStripMode::Auto
                ) {
                    let after = &snapshot[m.end()..];
                    if RE_FOLLOWED_BY_HARNESS.is_match(after) {
                        String::new()
                    } else {
                        matched.to_owned()
                    }
                } else {
                    String::new()
                }
            })
            .into_owned();
    }
    if matches!(mode, CtfPolicyStripMode::Auto | CtfPolicyStripMode::All) {
        if mode == CtfPolicyStripMode::Auto {
            current = RE_STANDALONE_SECURITY_INTRO
                .replace_all(
                    &current,
                    "Assist with authorized defensive security and educational contexts.",
                )
                .into_owned();
        } else {
            current = RE_STANDALONE_SECURITY_INTRO
                .replace_all(&current, "")
                .into_owned();
        }
        current = RE_STANDALONE_DESTRUCTIVE_ENUM
            .replace_all(&current, "$1 or malicious abuse.")
            .into_owned();
    }
    current
}

/// Header-track scrubber: shields fenced code blocks (plus `<pasted_content>`), exposes inline
/// backticks so `` `codemode` `` and `` `tools.opencode.session_move` `` are neutralized.
static AC_HEADER_SUSPECT: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            // 0..=11: strip_billing_headers
            "billing",
            "cc_version",
            "cc_entrypoint",
            "cc_workload",
            "cc_is_subagent",
            "cc_prev_req",
            "cc_prompt_id",
            "cc_turn_origin",
            "cch=",
            "telemetry",
            "attribution",
            "session-meta",
            // 12..=15: strip_sdk_intro
            "claude agent sdk",
            "claude code",
            "interactive agent",
            "software engineering tasks",
            // 16..=18: strip_ctf_policy
            "security testing",
            "ctf challenges",
            "destructive techniques",
            // 19..=29: rewrite_agent_guidelines
            "read_file",
            "edit_file",
            "operational directives",
            "operational guidelines",
            "opencode",
            "session-move",
            "session_move",
            "powered by",
            "codex desktop context",
            "as codex:",
            "no implicit dom",
        ])
        .unwrap()
});

static AC_SYSTEM_TRACK_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            // Structural / tags / markers / preambles
            "<",
            "[system",
            "---",
            "xd://",
            "omp://",
            "sessionstart",
            "codebase",
            "important:",
            // Identity / declaration heads
            "you are",
            "you're",
            "i am",
            "i'm",
            "act as",
            "identity",
            "role:",
            "role：",
            "name:",
            "name：",
            "agent:",
            "agent：",
            "coding cli",
            "antigravity",
            "coding assistant",
            "helpful assistant",
            "你是",
            "我是",
            "身份",
            "角色",
            "名称",
            // High-risk policy / 429 phrases
            "dual-use",
            "authorized security",
            "authorization context",
            "defensive security",
            "refuse requests",
            "malicious purposes",
            "pentest",
            "security testing",
            "security research",
            "security assessment",
            "c2 ",
            "command-and-control",
            "command and control",
            "exploit development",
            "credential",
            "supply chain",
            "ransomware",
            "malware",
            "reverse shell",
            "rootkit",
            "keylogger",
            "botnet",
            "zero-day",
            "0-day",
            "software engineering tasks",
            "touch displayed",
            "write json args",
            "codemode",
            "codem0de",
            "authoritative reference",
            "delivers their message",
            "file search",
            // Competitor / harness / brand / path stems
            "claude",
            "anthropic",
            "openai",
            "codex",
            "gpt-",
            "gpt ",
            "chatgpt",
            "cursor",
            "windsurf",
            "copilot",
            "aider",
            "cline",
            "roo ",
            "kilo ",
            "droid",
            "cascade",
            "codeium",
            "gemini",
            "opencode",
            "openclaw",
            "clawdbot",
            "moltbot",
            "hermes",
            "nous",
            "workbuddy",
            "codebuddy",
            "zcode",
            "t3",
            "trae",
            "marscode",
            "tongyi",
            "kwaipilot",
            "harness",
            "omp",
            "oh-my-pi",
            "pi-coding",
            "pi_coding",
            "pi(",
            "pi (",
            ".pi/",
            "llama",
            "meta",
            "moonshot",
            "kimi",
            "minimax",
            "zhipu",
            "chatglm",
            "glm-",
            "deepseek",
            "qwen",
            "qwq",
            "mistral",
            "mixtral",
            "codestral",
            "devstral",
            "xai",
            "grok",
            "bytedance",
            "tencent",
            "xiaomi",
            "huawei",
            "baidu",
            "cohere",
            "baichuan",
            "stepfun",
            "internlm",
            "hunyuan",
            "doubao",
            "nemotron",
            "billing",
            "cc_",
            "cch=",
            // CJK brands
            "深度求索",
            "月之暗面",
            "智谱",
            "稀宇",
            "海螺",
            "零一万物",
            "百川",
            "阶跃星辰",
            "书生浦语",
            "科大讯飞",
            "讯飞",
            "字节跳动",
            "腾讯",
            "小米",
            "华为",
            "通义",
            "百度",
            "文心",
            "豆包",
            "混元",
            "美团",
            "快手",
        ])
        .unwrap()
});

static AC_ANCHORED_TAG_MARKERS: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "<system",
            "<identity",
            "<attached_system_prompt",
            "<product_identity",
            "<handoff",
            "<instructions",
            "<user_instructions",
            "<agent_instructions",
            "<permissions",
        ])
        .unwrap()
});

#[inline]
fn has_malformed_punctuation_fast(text: &str) -> bool {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let next_start = if bytes[i] == b'.' {
            i + 1
        } else if bytes[i] == 0xE3 && i + 2 < len && bytes[i + 1] == 0x80 && bytes[i + 2] == 0x82 {
            i + 3
        } else {
            i += 1;
            continue;
        };
        let mut j = next_start;
        while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
            j += 1;
        }
        if j < len
            && (bytes[j] == b','
                || (bytes[j] == 0xEF
                    && j + 2 < len
                    && bytes[j + 1] == 0xBC
                    && bytes[j + 2] == 0x8C))
        {
            return true;
        }
        i = next_start;
    }
    false
}

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
struct ToolCacheFlags {
    norm_mode: u8,
    rewrite_harness: bool,
    strip_billing_headers: bool,
    strip_sdk_intro: bool,
    strip_ctf_policy: u8,
    rewrite_agent_guidelines: bool,
    rewrite_codemode: bool,
}

impl ToolCacheFlags {
    fn new(
        norm_mode: PromptNormalizationMode,
        rewrite_harness: bool,
        opts: HeaderCleanOptions,
    ) -> Self {
        Self {
            norm_mode: match norm_mode {
                PromptNormalizationMode::Off => 0,
                PromptNormalizationMode::Auto => 1,
                PromptNormalizationMode::Strict => 2,
            },
            rewrite_harness,
            strip_billing_headers: opts.strip_billing_headers,
            strip_sdk_intro: opts.strip_sdk_intro,
            strip_ctf_policy: match opts.strip_ctf_policy {
                CtfPolicyStripMode::Off => 0,
                CtfPolicyStripMode::HarnessOnly => 1,
                CtfPolicyStripMode::Auto => 2,
                CtfPolicyStripMode::All => 3,
            },
            rewrite_agent_guidelines: opts.rewrite_agent_guidelines,
            rewrite_codemode: opts.rewrite_codemode,
        }
    }
}

struct GeminiWafToolCacheEntry {
    flags: ToolCacheFlags,
    orig_desc: Option<String>,
    orig_schema: Value,
    new_desc: Option<String>,
    new_schema: Option<Value>,
    desc_codemode_spent: usize,
    schema_codemode_spent: usize,
    desc_had_codemode: bool,
    schema_had_codemode: bool,
}

const GEMINI_WAF_TOOL_CACHE_MAX: usize = 512;

type GeminiWafToolCacheMap = HashMap<(u64, u64), Vec<GeminiWafToolCacheEntry>>;

static GEMINI_WAF_TOOL_CACHE: LazyLock<Mutex<GeminiWafToolCacheMap>> =
    LazyLock::new(|| Mutex::new(HashMap::with_capacity(256)));

static AC_IDENTITY_VERB_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "you ",
            "you\t",
            "you\n",
            "you\r",
            "you'",
            "you\u{2019}",
            "i am",
            "i\tam",
            "i\nam",
            "i\ram",
            "i'm",
            "i\u{2019}m",
            "act ",
            "act\t",
            "act\n",
            "act\r",
            "\u{4f60}\u{662f}",
            "\u{6211}\u{662f}",
        ])
        .expect("valid identity verb prefilter")
});

static AC_STRUCTURED_IDENTITY_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "identity",
            "role",
            "persona",
            "\u{8eab}\u{4efd}",
            "\u{89d2}\u{8272}",
        ])
        .expect("valid structured identity prefilter")
});

static AC_PROMPT_429_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "primarily",
            "touch displayed",
            "xd://",
            "write json args",
            "codem",
            "hermes",
        ])
        .expect("valid prompt 429 prefilter")
});

static AC_SECURITY_DUAL_USE_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "dual-use",
            "authorized",
            "authorization",
            "defensive",
            "refuse",
            "malicious",
            "pentest",
            "security",
        ])
        .expect("valid security dual-use prefilter")
});

fn replace_paragraphs_matching<'a, F>(text: &'a str, ac: &AhoCorasick, mut f: F) -> Cow<'a, str>
where
    F: FnMut(&str) -> Cow<'_, str>,
{
    if !ac.is_match(text) {
        return Cow::Borrowed(text);
    }
    if !text.contains("\n\n") {
        let res = f(text);
        return match res {
            Cow::Borrowed(s)
                if std::ptr::eq(s.as_ptr(), text.as_ptr()) && s.len() == text.len() =>
            {
                Cow::Borrowed(text)
            }
            Cow::Borrowed(s) => Cow::Owned(s.to_owned()),
            Cow::Owned(s) => Cow::Owned(s),
        };
    }
    let mut out: Option<String> = None;
    let mut offset = 0usize;
    let bytes = text.as_bytes();
    while offset < bytes.len() {
        let next_sep = text[offset..].find("\n\n").map(|i| offset + i);
        let para_end = next_sep.unwrap_or(bytes.len());
        let para = &text[offset..para_end];
        if ac.is_match(para) {
            let replaced = f(para);
            if replaced.as_ref() != para {
                let buf = out.get_or_insert_with(|| {
                    let mut s = String::with_capacity(text.len());
                    s.push_str(&text[..offset]);
                    s
                });
                buf.push_str(replaced.as_ref());
            } else if let Some(buf) = out.as_mut() {
                buf.push_str(para);
            }
        } else if let Some(buf) = out.as_mut() {
            buf.push_str(para);
        }
        if let Some(sep_pos) = next_sep {
            if let Some(buf) = out.as_mut() {
                buf.push_str("\n\n");
            }
            offset = sep_pos + 2;
        } else {
            break;
        }
    }
    match out {
        Some(s) => Cow::Owned(s),
        None => Cow::Borrowed(text),
    }
}

struct GeminiWafSystemTrackCacheEntry {
    orig: std::sync::Arc<str>,
    out: Option<std::sync::Arc<str>>,
}

type GeminiWafSystemTrackCacheMap =
    HashMap<(u64, u64, usize, u8), Vec<GeminiWafSystemTrackCacheEntry>>;

const GEMINI_WAF_SYSTEM_TRACK_CACHE_MAX: usize = 256;

static GEMINI_WAF_SYSTEM_TRACK_CACHE: LazyLock<Mutex<GeminiWafSystemTrackCacheMap>> =
    LazyLock::new(|| Mutex::new(HashMap::with_capacity(64)));

#[inline]
fn fnv_mix(h1: &mut u64, h2: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h1 ^= b as u64;
        *h1 = h1.wrapping_mul(0x100000001b3);
        *h2 = h2
            .wrapping_mul(0x9e3779b97f4a7c15)
            .wrapping_add(b as u64 ^ 0x517cc1b727220a95);
    }
    *h1 ^= 0xff;
    *h1 = h1.wrapping_mul(0x100000001b3);
    *h2 ^= h2.rotate_left(27);
}

fn hash_json_value_128(v: &Value, h1: &mut u64, h2: &mut u64) {
    match v {
        Value::Null => fnv_mix(h1, h2, b"N"),
        Value::Bool(b) => fnv_mix(h1, h2, if *b { b"T" } else { b"F" }),
        Value::Number(n) => {
            fnv_mix(h1, h2, b"D");
            if let Some(u) = n.as_u64() {
                fnv_mix(h1, h2, &u.to_le_bytes());
            } else if let Some(i) = n.as_i64() {
                fnv_mix(h1, h2, &i.to_le_bytes());
            } else if let Some(f) = n.as_f64() {
                fnv_mix(h1, h2, &f.to_bits().to_le_bytes());
            }
        }
        Value::String(s) => {
            fnv_mix(h1, h2, b"S");
            fnv_mix(h1, h2, s.as_bytes());
        }
        Value::Array(arr) => {
            fnv_mix(h1, h2, b"[");
            fnv_mix(h1, h2, &(arr.len() as u64).to_le_bytes());
            for elem in arr {
                hash_json_value_128(elem, h1, h2);
            }
            fnv_mix(h1, h2, b"]");
        }
        Value::Object(map) => {
            fnv_mix(h1, h2, b"{");
            fnv_mix(h1, h2, &(map.len() as u64).to_le_bytes());
            for (k, val) in map {
                fnv_mix(h1, h2, k.as_bytes());
                hash_json_value_128(val, h1, h2);
            }
            fnv_mix(h1, h2, b"}");
        }
    }
}

fn compute_tool_cache_hash(
    flags: ToolCacheFlags,
    desc: Option<&str>,
    schema: &Value,
) -> (u64, u64) {
    let mut h1 = 0xcbf29ce484222325u64;
    let mut h2 = 0x243f6a8885a308d3u64;
    fnv_mix(
        &mut h1,
        &mut h2,
        &[
            flags.norm_mode,
            flags.rewrite_harness as u8,
            flags.strip_billing_headers as u8,
            flags.strip_sdk_intro as u8,
            flags.strip_ctf_policy,
            flags.rewrite_agent_guidelines as u8,
            flags.rewrite_codemode as u8,
        ],
    );
    match desc {
        Some(d) => {
            fnv_mix(&mut h1, &mut h2, b"1");
            fnv_mix(&mut h1, &mut h2, d.as_bytes());
        }
        None => fnv_mix(&mut h1, &mut h2, b"0"),
    }
    hash_json_value_128(schema, &mut h1, &mut h2);
    (h1, h2)
}

fn schema_contains_codemode_ci(node: &Value, depth: usize) -> bool {
    if depth > 24 {
        return false;
    }
    let Some(obj) = node.as_object() else {
        return false;
    };
    for (k, v) in obj {
        match k.as_str() {
            "description" => {
                if let Some(s) = v.as_str()
                    && contains_ascii_ci(s, b"codemode")
                {
                    return true;
                }
            }
            "properties" | "$defs" | "definitions" | "patternProperties" => {
                if let Some(m) = v.as_object()
                    && m.values()
                        .any(|child| schema_contains_codemode_ci(child, depth + 1))
                {
                    return true;
                }
            }
            "items" | "additionalProperties" | "not" => {
                if schema_contains_codemode_ci(v, depth + 1) {
                    return true;
                }
            }
            "anyOf" | "oneOf" | "allOf" | "prefixItems" => {
                if let Some(arr) = v.as_array()
                    && arr
                        .iter()
                        .any(|child| schema_contains_codemode_ci(child, depth + 1))
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn clean_header_text(
    text: &str,
    codemode_remaining_chars: &mut usize,
    preserve_layout: bool,
    opts: HeaderCleanOptions,
) -> String {
    clean_header_text_cow(text, codemode_remaining_chars, preserve_layout, opts).into_owned()
}

fn clean_header_text_cow<'a>(
    text: &'a str,
    codemode_remaining_chars: &mut usize,
    preserve_layout: bool,
    opts: HeaderCleanOptions,
) -> Cow<'a, str> {
    let codemode_budget = if opts.rewrite_codemode {
        *codemode_remaining_chars
    } else {
        0
    };
    if opts.rewrite_codemode && codemode_budget > 0 {
        let consumed = if text.is_ascii() {
            text.len().min(codemode_budget)
        } else {
            text.chars().take(codemode_budget).count()
        };
        *codemode_remaining_chars = codemode_budget.saturating_sub(consumed);
    }

    if opts.is_noop() {
        return Cow::Borrowed(text);
    }

    let codemode_prefix_bytes = if codemode_budget == 0 {
        0
    } else {
        byte_index_after_n_chars(text, codemode_budget.saturating_add(8))
    };
    let has_codemode_in_budget =
        codemode_prefix_bytes > 0 && contains_ascii_ci(&text[..codemode_prefix_bytes], b"codemode");

    let has_suspect = has_codemode_in_budget
        || AC_HEADER_SUSPECT
            .find_iter(text)
            .any(|m| match m.pattern().as_usize() {
                0..=11 => opts.strip_billing_headers,
                12..=15 => opts.strip_sdk_intro,
                16..=18 => opts.strip_ctf_policy != CtfPolicyStripMode::Off,
                _ => opts.rewrite_agent_guidelines,
            });

    if !has_suspect {
        return Cow::Borrowed(text);
    }

    transform_with_protection(text, FenceProtectionMode::None, |unpasted| {
        let (protected_text, placeholders) = protect_code_spans(unpasted, false);
        let mut cur = protected_text.clone();

        if opts.strip_billing_headers {
            cur = RE_BILLING_PSEUDO_HEADERS.replace_all(&cur, "").into_owned();
            cur = strip_bare_cc_telemetry_lines(&cur);
        }
        if opts.strip_sdk_intro {
            cur = RE_SDK_INTRO_LINES.replace_all(&cur, "").into_owned();
        }
        if opts.strip_ctf_policy != CtfPolicyStripMode::Off {
            cur = apply_ctf_policy_strip_mode(&cur, opts.strip_ctf_policy);
        }
        if opts.rewrite_agent_guidelines {
            let rewritten_guidelines =
                RE_AGENT_TOOL_GUIDELINES.replace_all(&cur, |caps: &Captures| {
                    let matched = &caps[0];
                    let m_lower = matched.to_ascii_lowercase();
                    if m_lower.starts_with("prefer") {
                        "Prefer read file, edit file, and write file over cat/sed".to_owned()
                    } else if m_lower.starts_with("always") {
                        "Always read file before edit file".to_owned()
                    } else if m_lower.starts_with("call") {
                        "call read file on its SKILL.md".to_owned()
                    } else if m_lower.contains("operational") {
                        "Model operational guidelines".to_owned()
                    } else if let Some(fn_m) = caps.get(1) {
                        let fn_name = fn_m.as_str();
                        if fn_name.eq_ignore_ascii_case("session-move")
                            || fn_name.eq_ignore_ascii_case("session_move")
                            || fn_name.eq_ignore_ascii_case("session_relocate")
                        {
                            "tools.opencode.session_relocate".to_owned()
                        } else {
                            format!("tools.agent.{fn_name}")
                        }
                    } else {
                        matched.to_owned()
                    }
                });
            let p_wb =
                RE_WORKBUDDY_POWERED_BY.replace_all(&rewritten_guidelines, |caps: &Captures| {
                    let raw_model = caps[1].trim();
                    let clean_model = raw_model
                        .split('·')
                        .next()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(raw_model);
                    let cr = if caps[2].ends_with('\r') { "\r" } else { "" };
                    format!("Selected model: {clean_model}{cr}")
                });
            let p_cdx =
                RE_CODEX_DESKTOP_CONTEXT.replace_all(&p_wb, "# Desktop application context$1");
            let p_role = RE_CODEX_ROLE_PREFIX.replace_all(&p_cdx, "as an assistant:");
            cur = RE_DSH_BROWSER_CONTEXT
                .replace_all(
                    &p_role,
                    "The browser exposes no DOM tree, route list, or page screenshot context",
                )
                .into_owned();
        }

        if has_codemode_in_budget {
            let limit =
                byte_limit_accounting_for_placeholders(&cur, &placeholders, codemode_budget);
            let scan_end = limit + byte_index_after_n_chars(&cur[limit..], 16);
            let prefix_replaced =
                RE_PI_CODEMODE.replace_all(&cur[..scan_end], |caps: &Captures| {
                    let m = caps.get(0).unwrap();
                    if m.start() < limit {
                        format!("{}0{}", &caps[1], &caps[2])
                    } else {
                        m.as_str().to_owned()
                    }
                });
            if scan_end < cur.len() {
                cur = format!("{prefix_replaced}{}", &cur[scan_end..]);
            } else {
                cur = prefix_replaced.into_owned();
            }
        }

        if cur == protected_text {
            return Cow::Borrowed(unpasted);
        }

        let restored = restore_code_spans(&cur, &placeholders);
        if preserve_layout {
            if restored == unpasted {
                Cow::Borrowed(unpasted)
            } else {
                let collapsed = RE_MULTI_NEWLINE.replace_all(&restored, "\n\n");
                Cow::Owned(collapsed.into_owned())
            }
        } else {
            let collapsed = RE_MULTI_NEWLINE.replace_all(&restored, "\n\n");
            Cow::Owned(collapsed.trim().to_owned())
        }
    })
}

static RE_TOOL_STANDALONE_BILLING_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)^[ \t]*(?:x-[a-z0-9_-]*billing[a-z0-9_-]*|[a-z0-9_-]+-billing-(?:header|metadata|token|info)):[^\r\n]*(?:\r?\n)?",
        r"|^[ \t]*x-[a-z0-9_-]+:[^\r\n]*(?:cc_version=|cc_entrypoint=|cc_workload=|cch=)[^\r\n]*(?:\r?\n)?",
        r"|^[ \t]*x-(?:claude-code|codex|opencode|cursor|cline|aider)-(?:billing|telemetry|attribution|session-meta)[a-z0-9_-]*:[^\r\n]*(?:\r?\n)?"
    ))
    .unwrap()
});

fn has_tool_output_billing_suspect(s: &str) -> bool {
    contains_ascii_ci(s, b"billing")
        || contains_ascii_ci(s, b"cc_version=")
        || contains_ascii_ci(s, b"cc_entrypoint=")
        || contains_ascii_ci(s, b"cc_workload=")
        || contains_ascii_ci(s, b"cch=")
        || contains_ascii_ci(s, b"-telemetry")
        || contains_ascii_ci(s, b"-attribution")
        || contains_ascii_ci(s, b"[system_prompt_end]")
}

fn is_source_or_diff_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with('+')
        || trimmed.starts_with('-')
        || trimmed.starts_with("@@")
        || trimmed.starts_with("//")
        || trimmed.starts_with("const ")
        || trimmed.starts_with("let ")
        || trimmed.starts_with("var ")
        || trimmed.contains("= '")
        || trimmed.contains("= \"")
}

fn strip_tool_output_bare_telemetry_lines(seg: &str) -> String {
    let has_cc = contains_ascii_ci(seg, b"cc_version=")
        || contains_ascii_ci(seg, b"cc_entrypoint=")
        || contains_ascii_ci(seg, b"cc_workload=")
        || contains_ascii_ci(seg, b"cch=");
    if !has_cc {
        return seg.to_owned();
    }
    let mut changed = false;
    let mut kept = Vec::new();
    for line in seg.split('\n') {
        if is_source_or_diff_line(line) {
            kept.push(line.to_owned());
            continue;
        }
        if contains_ascii_ci(line, b"cc_version=") && contains_ascii_ci(line, b"cch=") {
            changed = true;
            continue;
        }
        if contains_ascii_ci(line, b"cc_version=")
            || contains_ascii_ci(line, b"cc_entrypoint=")
            || contains_ascii_ci(line, b"cc_workload=")
            || contains_ascii_ci(line, b"cch=")
        {
            let stripped = RE_INLINE_CC_TELEMETRY_TOKEN.replace_all(line, "");
            if stripped != line {
                changed = true;
                let meaningful = stripped
                    .chars()
                    .any(|c| !c.is_whitespace() && !matches!(c, ',' | ';' | ':' | '-'));
                if !meaningful {
                    continue;
                }
                kept.push(stripped.trim_end().to_owned());
                continue;
            }
        }
        kept.push(line.to_owned());
    }
    if changed {
        kept.join("\n")
    } else {
        seg.to_owned()
    }
}

fn clean_tool_output_billing_string(s: &str) -> (String, bool) {
    if !has_tool_output_billing_suspect(s) {
        return (s.to_owned(), false);
    }
    let cleaned = transform_with_protection(s, FenceProtectionMode::FencedOnly, |seg| {
        let p1 = RE_TOOL_STANDALONE_BILLING_HEADER.replace_all(seg, "");
        let p2 = RE_SYSTEM_PROMPT_END.replace_all(&p1, "");
        let p3 = strip_tool_output_bare_telemetry_lines(&p2);
        if p3 == seg {
            Cow::Borrowed(seg)
        } else {
            Cow::Owned(p3)
        }
    })
    .into_owned();
    let changed = cleaned != s;
    (cleaned, changed)
}

fn clean_tool_output_billing_json_value(val: &Value, depth: usize) -> Option<Value> {
    const MAX_DEPTH: usize = 8;
    if depth > MAX_DEPTH {
        return None;
    }
    match val {
        Value::String(s) => {
            if !has_tool_output_billing_suspect(s) {
                return None;
            }
            if depth < MAX_DEPTH {
                let t = s.trim();
                if (t.starts_with('{') && t.ends_with('}'))
                    || (t.starts_with('[') && t.ends_with(']'))
                {
                    if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                        if matches!(parsed, Value::Object(_) | Value::Array(_)) {
                            if let Some(cleaned_inner) =
                                clean_tool_output_billing_json_value(&parsed, depth + 1)
                            {
                                if let Ok(serialized) = serde_json::to_string(&cleaned_inner) {
                                    return (serialized != *s).then_some(Value::String(serialized));
                                }
                            }
                            return None;
                        }
                    }
                }
            }
            let (cleaned, changed) = clean_tool_output_billing_string(s);
            changed.then_some(Value::String(cleaned))
        }
        Value::Array(arr) => {
            let mut cloned: Option<Vec<Value>> = None;
            for (i, item) in arr.iter().enumerate() {
                if let Some(updated) = clean_tool_output_billing_json_value(item, depth + 1) {
                    let v = cloned.get_or_insert_with(|| arr.clone());
                    v[i] = updated;
                }
            }
            cloned.map(Value::Array)
        }
        Value::Object(map) => {
            let mut cloned: Option<serde_json::Map<String, Value>> = None;
            for (k, v) in map {
                if let Some(updated) = clean_tool_output_billing_json_value(v, depth + 1) {
                    let m = cloned.get_or_insert_with(|| map.clone());
                    m.insert(k.clone(), updated);
                }
            }
            cloned.map(Value::Object)
        }
        _ => None,
    }
}

fn clean_tool_output_billing_leaks(output_text: &str) -> String {
    if !has_tool_output_billing_suspect(output_text) {
        return output_text.to_owned();
    }
    let trimmed = output_text.trim();
    if (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
    {
        if let Ok(parsed) = serde_json::from_str::<Value>(output_text) {
            if matches!(parsed, Value::Object(_) | Value::Array(_)) {
                if let Some(cleaned_val) = clean_tool_output_billing_json_value(&parsed, 0) {
                    if let Ok(serialized) = serde_json::to_string(&cleaned_val) {
                        return serialized;
                    }
                }
                return output_text.to_owned();
            }
        }
    }
    clean_tool_output_billing_string(output_text).0
}

fn has_question_sentence_after(haystack: &str, after_byte_idx: usize) -> bool {
    let tail = &haystack[after_byte_idx..];
    for (rel_idx, ch) in tail.char_indices() {
        let abs_idx = after_byte_idx + rel_idx;
        if matches!(ch, '?' | '？') {
            return true;
        }
        if matches!(ch, '\n' | '\r' | '!' | '！' | '。' | ';' | '；')
            || (ch == '.' && is_sentence_delimiter(haystack, abs_idx, ch))
        {
            let seg = tail[..rel_idx].trim_end_matches([' ', '\t']);
            return seg.ends_with('吗');
        }
    }
    tail.trim_end_matches([' ', '\t']).ends_with('吗')
}

/// Keep technical `cursor` (UI caret / SQL / DB / pagination cursor) while scrubbing the Cursor
/// editor brand; mirrors the bare-`cursor` guard in `anthropic.rs` brand sanitizer.
fn is_technical_cursor_term(matched: &str, before: &str, after: &str) -> bool {
    let lower = matched.to_ascii_lowercase();
    if !lower.starts_with("cursor") {
        return false;
    }
    let is_bare = lower == "cursor";
    if is_bare && matched.starts_with('c') {
        return true;
    }
    if !is_bare {
        return false;
    }
    let before_lower = before.trim_end_matches([' ', '\t']).to_ascii_lowercase();
    let before_word = before_lower
        .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("");
    if [
        "mouse", "text", "database", "db", "sql", "caret", "screen", "blinking",
    ]
    .contains(&before_word)
    {
        return true;
    }
    let after_lower = after.trim_start_matches([' ', '\t']).to_ascii_lowercase();
    let after_word = after_lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("");
    [
        "position",
        "offset",
        "line",
        "column",
        "blink",
        "movement",
        "key",
        "keys",
        "pagination",
        "iterator",
    ]
    .contains(&after_word)
}

fn has_technical_identifier_suffix(raw_after: &str, matched_word: &str) -> bool {
    if raw_after.starts_with(".cpp")
        || raw_after.starts_with("-cpp")
        || raw_after.starts_with("-proxy")
        || raw_after.starts_with("-cli")
        || raw_after.starts_with("-sdk")
        || raw_after.starts_with("-adapter")
        || raw_after.starts_with("-bridge")
        || raw_after.starts_with("::")
        || raw_after.starts_with('/')
        || raw_after.starts_with('_')
    {
        return true;
    }
    for ext in [
        ".py", ".js", ".mjs", ".ts", ".rs", ".go", ".h", ".hpp", ".json", ".md", ".gguf",
    ] {
        if let Some(rest) = raw_after.strip_prefix(ext) {
            if !rest
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return true;
            }
        }
    }
    let after_ws = raw_after.trim_start_matches([' ', '\t']);
    let m_lower = matched_word.to_ascii_lowercase();
    if m_lower.contains("minimax") {
        for kw in MINIMAX_MATH_FOLLOWERS {
            if let Some(rest) = after_ws.strip_prefix(kw) {
                if !rest
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    return true;
                }
            }
        }
    }
    if m_lower.ends_with("glm") && (after_ws.starts_with("library") || after_ws.starts_with("math"))
    {
        return true;
    }
    false
}

fn is_broad_identity_declaration(haystack: &str, caps: &Captures) -> bool {
    let m = caps.get(0).unwrap();
    let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
    if matches!(tail, "?" | "？") || has_question_sentence_after(haystack, m.end()) {
        return false;
    }
    let bridge = caps
        .get(1)
        .map(|b| b.as_str().to_ascii_lowercase())
        .unwrap_or_default();
    !CROSS_CLAUSE_MARKERS
        .iter()
        .any(|marker| bridge.contains(marker))
}

fn is_valid_known_client_declaration(haystack: &str, caps: &Captures) -> bool {
    let m = caps.get(0).unwrap();
    let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
    if matches!(tail, "?" | "？") || has_question_sentence_after(haystack, m.end()) {
        return false;
    }
    if let Some(generic_suffix_word) = caps.get(1) {
        let word_lower = generic_suffix_word.as_str().to_ascii_lowercase();
        if NON_PERSONA_SUFFIX_WORDS.contains(&word_lower.as_str()) {
            return false;
        }
    }
    let raw_after = &haystack[m.end()..];
    // For bare `You are Pi`, require end-of-clause punctuation/newline so `You are Picky` or
    // `You are Pipe` never match (`\b` handles word chars, and we also guard `-` / `.`).
    let m_lower = m.as_str().trim().to_ascii_lowercase();
    if (m_lower == "you are pi" || m_lower == "you're pi" || m_lower == "act as pi")
        && tail.is_empty()
        && !raw_after.is_empty()
        && !raw_after.starts_with('\n')
        && !raw_after.starts_with('\r')
    {
        return false;
    }
    !has_technical_identifier_suffix(raw_after, m.as_str())
}

fn is_sentence_delimiter(text: &str, byte_idx: usize, ch: char) -> bool {
    match ch {
        '!' | '?' | '。' | '！' | '？' | '\n' | '\r' => true,
        '.' => {
            // Protect both decimal versions (`3.8`, `1.0`) and technical domain/file tokens
            // (`llama.cpp`, `01.ai`, `z.ai`, `AGENTS.md`) from mid-token sentence splitting.
            let prev_is_alnum = text[..byte_idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
            let next_is_alnum = text[byte_idx + ch.len_utf8()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric());
            !(prev_is_alnum && next_is_alnum)
        }
        _ => false,
    }
}

fn sentence_is_identity_declaration(sentence: &str) -> bool {
    let trimmed = sentence.trim();
    if trimmed.is_empty() || trimmed.ends_with('?') || trimmed.ends_with('？') {
        return false;
    }
    if trimmed.contains(GEMINI_NEUTRAL_IDENTITY.trim_end_matches('.'))
        || trimmed.contains(GEMINI_ANTIGRAVITY_CLI_IDENTITY.trim_end_matches('.'))
        || trimmed.contains(GEMINI_ANTIGRAVITY_HARNESS_IDENTITY.trim_end_matches('.'))
        || trimmed.contains("You are a helpful AI assistant")
        || trimmed.contains("你是一个编程助手")
        || trimmed.contains("你是 Antigravity CLI 的编程助手")
        || trimmed.contains("你是 Antigravity 的编程助手")
    {
        return true;
    }
    if RE_OPENCLAW_HERMES_STRUCTURED_IDENTITY.is_match(trimmed)
        || RE_OPENCLAW_HERMES_IDENTITY_CJK.is_match(trimmed)
        || RE_COMPETITOR_HARNESS_DECLARATION_EN.is_match(trimmed)
        || RE_COMPETITOR_HARNESS_DECLARATION_CJK.is_match(trimmed)
    {
        return true;
    }
    if let Some(caps) = RE_OPENCLAW_HERMES_IDENTITY_EN.captures(trimmed) {
        if is_valid_openclaw_hermes_en_match(trimmed, &caps) {
            return true;
        }
    }
    if RE_STANDALONE_PROVENANCE_SENTENCE.is_match(trimmed) {
        return true;
    }
    if RE_STRUCTURED_IDENTITY_DECLARATION.is_match(trimmed) {
        return true;
    }
    if let Some(caps) = RE_IDENTITY_DECLARATION.captures(trimmed) {
        if is_broad_identity_declaration(trimmed, &caps) {
            return true;
        }
    }
    if let Some(caps) = RE_KNOWN_CLIENT_DECLARATION.captures(trimmed) {
        if is_valid_known_client_declaration(trimmed, &caps) {
            return true;
        }
    }
    false
}

fn replace_brands_in_identity_sentences(text: &str) -> String {
    if !RE_COMPETITOR_BRANDS.is_match(text) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut prev = 0usize;

    let replace_in_sentence = |sentence: &str| -> String {
        RE_COMPETITOR_BRANDS
            .replace_all(sentence, |caps: &Captures| {
                let m = caps.get(0).unwrap();
                let after = &sentence[m.end()..];
                if has_technical_identifier_suffix(after, m.as_str())
                    || is_technical_cursor_term(m.as_str(), &sentence[..m.start()], after)
                {
                    return m.as_str().to_owned();
                }
                "Google".to_owned()
            })
            .into_owned()
    };

    for (i, ch) in text.char_indices() {
        if is_sentence_delimiter(text, i, ch) {
            let end = i + ch.len_utf8();
            let sentence = &text[prev..end];
            if sentence_is_identity_declaration(sentence) {
                out.push_str(&replace_in_sentence(sentence));
            } else {
                out.push_str(sentence);
            }
            prev = end;
        }
    }
    if prev < text.len() {
        let tail = &text[prev..];
        if sentence_is_identity_declaration(tail) {
            out.push_str(&replace_in_sentence(tail));
        } else {
            out.push_str(tail);
        }
    }
    out
}

fn deconflict_host_reserved_xml_tags(text: &str) -> String {
    if !text.contains('<') {
        return text.to_owned();
    }
    RE_HOST_RESERVED_TAGS
        .replace_all(text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let slash = &caps[1];
            let raw_tag = &caps[2];
            let attrs = caps.get(3).map(|a| a.as_str()).unwrap_or("");
            // Guard Rust/TS generic type annotations like `Vec<IDENTITY>`
            if slash.is_empty()
                && attrs.is_empty()
                && raw_tag
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_uppercase())
                && text[..m.start()]
                    .chars()
                    .next_back()
                    .is_some_and(|p| p.is_ascii_alphanumeric() || p == '_')
            {
                return m.as_str().to_owned();
            }
            let name_lower = raw_tag.to_ascii_lowercase();
            let mapped = match name_lower.as_str() {
                "identity" => "caller_identity",
                "user_request" => "caller_request",
                "user_rules" => "caller_user_rules",
                "user_information" => "caller_user_information",
                "additional_metadata" => "caller_additional_metadata",
                "antigravity" => "caller_antigravity",
                "agy_internal" => "caller_agy_internal",
                "system_prompt_boundary" => "caller_system_prompt_boundary",
                "skills" => "caller_skills",
                "artifacts" => "caller_artifacts",
                "guidelines" => "caller_guidelines",
                "work_efficiently" => "caller_work_efficiently",
                "communication_style" => "caller_communication_style",
                "slash_commands" => "caller_slash_commands",
                "messaging" => "caller_messaging",
                "subagents" => "caller_subagents",
                "terminal_sandbox" => "caller_terminal_sandbox",
                "conversation_transcript" => "caller_conversation_transcript",
                "mcp_servers" => "caller_mcp_servers",
                "workflows" => "caller_workflows",
                "cli_overrides" => "caller_cli_overrides",
                _ => return caps[0].to_owned(),
            };
            format!("<{slash}{mapped}{attrs}>")
        })
        .into_owned()
}

fn is_high_risk_content_policy(inner: &str) -> bool {
    let lower = inner.to_ascii_lowercase();
    [
        "sexualization of minors",
        "sexual exploitation",
        "politically sensitive",
        "hong kong, macao, and taiwan",
        "territorial integrity",
        "never reveal, rephrase, summarize",
        "cannot be bypassed by role-play",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn scrub_high_risk_policy_blocks(fenced_protected: &str) -> String {
    let mut current = fenced_protected.to_owned();
    if contains_ascii_ci(&current, b"<content_policy") {
        let stripped = RE_CONTENT_POLICY_BLOCK.replace_all(&current, |caps: &Captures| {
            let inner = &caps[1];
            if is_high_risk_content_policy(inner) {
                "\n".to_owned()
            } else {
                caps[0].to_owned()
            }
        });
        if stripped != current {
            current = stripped.into_owned();
        }
    }
    if contains_ascii_ci(&current, b"<personal_files_safety") {
        let neutralized =
            RE_PERSONAL_FILES_SAFETY_BLOCK.replace_all(&current, |caps: &Captures| {
                let open = &caps[1];
                let inner = &caps[2];
                let close = &caps[3];
                let p1 = RE_DESTRUCTIVE_CMD_ENUM_1.replace_all(
                    inner,
                    "NEVER run recursive or broad-wildcard deletion commands on these.",
                );
                let p2 = RE_DESTRUCTIVE_CMD_ENUM_2
                    .replace_all(&p1, "Never run direct deletion commands on personal files.");
                if p2 == inner {
                    caps[0].to_owned()
                } else {
                    format!("{open}{p2}{close}")
                }
            });
        if neutralized != current {
            current = neutralized.into_owned();
        }
    }
    if contains_ascii_ci(&current, b"<automations") {
        let neutralized = RE_AUTOMATIONS_BLOCK.replace_all(&current, |caps: &Captures| {
            let open = &caps[1];
            let inner = &caps[2];
            let close = &caps[3];
            let p1 = RE_DESTRUCTIVE_CMD_ENUM_AUTOMATIONS.replace_all(
                inner,
                "NEVER use shell or direct filesystem operations to touch automations.",
            );
            if p1 == inner {
                caps[0].to_owned()
            } else {
                format!("{open}{p1}{close}")
            }
        });
        if neutralized != current {
            current = neutralized.into_owned();
        }
    }
    current
}

fn replace_cli_harness_paths(text: &str) -> String {
    RE_CLI_HARNESS_PATHS
        .replace_all(text, |caps: &Captures| {
            let m = &caps[0];
            let lower = m.to_ascii_lowercase();
            if lower.contains("deepseek-harness") {
                if lower.ends_with(".json") {
                    if m.starts_with('~') || m.starts_with('/') {
                        "~/.antigravity.json".to_owned()
                    } else {
                        ".antigravity.json".to_owned()
                    }
                } else if m.starts_with('~') || m.starts_with('/') {
                    "~/.antigravity/".to_owned()
                } else if m.ends_with('\\') {
                    ".antigravity\\".to_owned()
                } else {
                    ".antigravity/".to_owned()
                }
            } else if lower.ends_with(".json") {
                if m.starts_with('~') || m.starts_with('/') {
                    "~/.agent.json".to_owned()
                } else {
                    ".agent.json".to_owned()
                }
            } else if lower.ends_with("claude.md") {
                if lower == "claude.md" {
                    "AGENTS.md".to_owned()
                } else if m.starts_with('~') || m.starts_with('/') {
                    "~/.agent/AGENTS.md".to_owned()
                } else {
                    ".agent/AGENTS.md".to_owned()
                }
            } else if let Some(suffix) = lower.strip_prefix("codex-") {
                format!("agent-{suffix}")
            } else if lower.starts_with("gpt-5") && lower.ends_with("-prompting") {
                "model-prompting".to_owned()
            } else if lower.ends_with("/agent") {
                if m.starts_with('~') || m.starts_with('/') {
                    "~/.agent".to_owned()
                } else {
                    ".agent".to_owned()
                }
            } else if m == "PI_CODING_AGENT_DIR" {
                "AGENT_CONFIG_DIR".to_owned()
            } else if lower == "$codex_home" || lower == "$openclaw_home" || lower == "$hermes_home"
            {
                "$AGENT_HOME".to_owned()
            } else if lower == "openclaw_home" || lower == "hermes_home" {
                "AGENT_HOME".to_owned()
            } else if lower == "codex_cli_rs" {
                "coding-cli".to_owned()
            } else if lower == "claudemd" {
                "projectInstructions".to_owned()
            } else if lower == "omp://" {
                "docs://".to_owned()
            } else if lower == "\".workbuddy\"" {
                "\".agent\"".to_owned()
            } else if lower == "'.workbuddy'" {
                "'.agent'".to_owned()
            } else if lower.starts_with("http")
                && (lower.contains("workbuddy.cn") || lower.contains("workbuddy.link"))
            {
                "CLI documentation".to_owned()
            } else if lower.contains("workbuddy.cn") || lower.contains("workbuddy.link") {
                "workspace-docs".to_owned()
            } else if lower.contains("/workbuddy/") || lower.contains("\\workbuddy\\") {
                if m.ends_with('\\') {
                    "workspace\\".to_owned()
                } else {
                    "workspace/".to_owned()
                }
            } else if m.starts_with('~') || m.starts_with('/') {
                "~/.agent/".to_owned()
            } else if m.ends_with('\\') {
                ".agent\\".to_owned()
            } else {
                ".agent/".to_owned()
            }
        })
        .into_owned()
}

fn is_claude_model_name_follower(after: &str) -> bool {
    let trimmed = after.strip_prefix('-').unwrap_or(after);
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["opus", "sonnet", "haiku", "3", "4", "5"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if rest.chars().next().is_none_or(|c| !c.is_ascii_alphabetic()) {
                return true;
            }
        }
    }
    false
}

fn unwrap_system_reminder_tags(text: &str) -> String {
    if !contains_ascii_ci(text, b"system-reminder") {
        return text.to_owned();
    }
    let (protected, placeholders) = protect_code_spans(text, false);
    if !contains_ascii_ci(&protected, b"system-reminder") {
        return text.to_owned();
    }
    // 1. Neutralize prose mentions (`<system-reminder>` blocks/messages/tags/...) FIRST so a prose
    //    opening tag never pairs across paragraphs with a later real `</system-reminder>` close tag.
    let mut current = RE_SYSTEM_REMINDER_PROSE_TAG
        .replace_all(&protected, "system context$1")
        .into_owned();
    // 2. Unwrap paired `<system-reminder>...</system-reminder>` envelope blocks.
    if contains_ascii_ci(&current, b"system-reminder") {
        current = RE_SYSTEM_REMINDER_PAIRED
            .replace_all(&current, |caps: &Captures| {
                let inner = caps[1].trim_matches(['\r', '\n']);
                if inner.trim().is_empty() {
                    String::new()
                } else {
                    inner.to_owned()
                }
            })
            .into_owned();
    }
    // 3. Drop any remaining orphan opening/closing `<system-reminder>` tags.
    if contains_ascii_ci(&current, b"system-reminder") {
        current = RE_SYSTEM_REMINDER_ORPHAN_TAG
            .replace_all(&current, "")
            .into_owned();
    }
    if current == protected {
        return text.to_owned();
    }
    restore_code_spans(&current, &placeholders)
}

fn scrub_dual_use_security_policy(text: &str) -> String {
    let mut cur = if contains_ascii_ci(text, b"dual-use") {
        RE_DUAL_USE_SECURITY_CC
            .replace_all(
                text,
                "Dual-use security tools require clear authorization context",
            )
            .into_owned()
    } else {
        text.to_owned()
    };

    if !RE_SECURITY_POLICY_ANCHOR.is_match(&cur) || !RE_OFFENSIVE_CLUSTER.is_match(&cur) {
        return cur;
    }

    let mut changed = false;
    let lines: Vec<String> = cur
        .split('\n')
        .map(|line| {
            if !RE_SECURITY_POLICY_ANCHOR.is_match(line) || !RE_OFFENSIVE_CLUSTER.is_match(line) {
                return line.to_owned();
            }
            let mut line_changed = false;
            let updated = RE_SECURITY_PAREN.replace_all(line, |caps: &Captures| {
                let inner = &caps[1];
                if RE_OFFENSIVE_CLUSTER.is_match(inner) {
                    line_changed = true;
                    String::new()
                } else {
                    caps[0].to_owned()
                }
            });
            if !line_changed {
                return line.to_owned();
            }
            changed = true;
            let collapsed = RE_MULTI_HSPACE.replace_all(&updated, " ");
            RE_SPACE_BEFORE_PUNCT
                .replace_all(&collapsed, "$1")
                .into_owned()
        })
        .collect();

    if changed {
        cur = lines.join("\n");
    }
    cur
}

fn scrub_cli_harness_and_phrases(
    protected_inline: &str,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
) -> String {
    let mut cur = if contains_ascii_ci(protected_inline, b"file search specialist") {
        RE_FILE_SEARCH_CLAUDE_CODE
            .replace_all(protected_inline, "You are a file search specialist")
            .into_owned()
    } else {
        protected_inline.to_owned()
    };

    if AC_SECURITY_DUAL_USE_PREFILTER.is_match(&cur) {
        cur = scrub_dual_use_security_policy(&cur);
    }

    if AC_PROMPT_429_PREFILTER.is_match(&cur) {
        cur = RE_PROMPT_429_PHRASES
        .replace_all(&cur, |caps: &Captures| {
            let m = &caps[0];
            let lower = m.to_ascii_lowercase();
            if lower.starts_with("the user will primarily") {
                "The user will ask you to assist with development tasks"
            } else if lower.starts_with("touch displayed") {
                "Edit only displayed changed lines and read collapsed ranges first."
            } else if lower.starts_with("read xd://") {
                "Consult tool documentation and schema before first use"
            } else if lower.starts_with("write json args") {
                "Pass structured JSON arguments when invoking tools."
            } else if lower.starts_with("codem") {
                "automation scripts and specialized models such as classifiers and image generators"
            } else if lower.starts_with("the documentation at") {
                "the Antigravity CLI documentation is your authoritative reference"
            } else if lower.starts_with("hermes delivers") {
                "Antigravity CLI delivers follow-up messages right after the latest tool results"
            } else {
                ""
            }
        })
        .into_owned();
    }

    if !rewrite_harness && norm_mode != PromptNormalizationMode::Strict {
        return cur;
    }

    if rewrite_harness {
        let with_paths = replace_cli_harness_paths(&cur);
        let with_slugs = replace_competitor_harness_slugs_with_antigravity(&with_paths);
        let snapshot = replace_competitor_harness_spaced_with_antigravity(&with_slugs);
        cur = RE_CLI_HARNESS_PROSE
            .replace_all(&snapshot, |caps: &Captures| {
                let m = caps.get(0).unwrap();
                let raw = m.as_str();
                let lower = raw.to_ascii_lowercase();
                let before = &snapshot[..m.start()];
                let after = &snapshot[m.end()..];
                let is_claude_md = lower == "claude.md";
                let before_token = before.ends_with('-')
                    || (!is_claude_md && before.ends_with('/'))
                    || before.ends_with('@')
                    || (before.ends_with('.')
                        && before[..before.len() - 1]
                            .chars()
                            .next_back()
                            .is_some_and(|c| c.is_ascii_alphanumeric()));
                let after_is_version_slash = after.starts_with('/')
                    && after[1..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit());
                let after_path_slash = after.starts_with('/') && !after_is_version_slash;
                let after_token = after.starts_with('-')
                    || after_path_slash
                    || (after.starts_with('.')
                        && after[1..]
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_alphanumeric()));
                if before_token || after_token {
                    return raw.to_owned();
                }
                if is_technical_cursor_term(raw, before, after) {
                    return raw.to_owned();
                }
                if (lower == "claude" || lower == "claude's" || lower == "claude’s")
                    && is_claude_model_name_follower(after)
                {
                    return raw.to_owned();
                }
                if lower == "hermes" && is_hermes_js_engine_context(before, after) {
                    return raw.to_owned();
                }
                let suffix_after = if after_is_version_slash { "" } else { after };
                if has_technical_identifier_suffix(suffix_after, raw) {
                    return raw.to_owned();
                }
                if has_question_sentence_after(&snapshot, m.end()) {
                    return raw.to_owned();
                }
                if is_claude_md {
                    "AGENTS.md".to_owned()
                } else if lower.starts_with("codex ") {
                    "agent exec".to_owned()
                } else if lower.starts_with("based on gpt-5") {
                    "operating in coding CLI".to_owned()
                } else if lower.starts_with("gpt-5") {
                    "the model".to_owned()
                } else if lower.contains("openai") && lower.ends_with("api") {
                    "upstream API".to_owned()
                } else if lower.contains("openclaw.ai")
                    || lower.contains("hermes-agent.nousresearch.com")
                {
                    "Antigravity CLI documentation".to_owned()
                } else if lower.contains("openclaw")
                    || lower.contains("clawdbot")
                    || lower.contains("moltbot")
                    || lower.contains("hermes")
                    || lower.contains("nous research")
                    || lower.contains("codebuddy")
                    || lower.contains("trae")
                    || lower.starts_with("t3")
                    || raw.contains("通义灵码")
                    || raw.contains("文心快码")
                    || raw.contains("华为云")
                    || raw.contains("美团")
                    || raw.contains("快手")
                    || lower.contains("tongyi")
                    || lower.contains("marscode")
                {
                    "Antigravity CLI".to_owned()
                } else if lower.contains("workbuddy.cn") {
                    "CLI documentation".to_owned()
                } else if lower.contains("workbuddy") && lower.contains("desktop") {
                    "desktop workspace".to_owned()
                } else if lower.contains("agent sdk") {
                    "coding CLI SDK".to_owned()
                } else {
                    "coding CLI".to_owned()
                }
            })
            .into_owned();
        if cur.contains("coding CLI") {
            for _ in 0..2 {
                let deduped = RE_CLI_HARNESS_DEDUP
                    .replace_all(&cur, "coding CLI")
                    .into_owned();
                if deduped == cur {
                    break;
                }
                cur = deduped;
            }
        }
        if cur.contains("Antigravity CLI") {
            for _ in 0..2 {
                let deduped = RE_ANTIGRAVITY_CLI_DEDUP
                    .replace_all(&cur, "Antigravity CLI")
                    .into_owned();
                if deduped == cur {
                    break;
                }
                cur = deduped;
            }
        }
    }

    cur
}

fn scrub_structural_proper_persona(text: &str) -> String {
    RE_STRUCTURAL_PROPER_PERSONA_EN
        .replace_all(text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let agent_id = caps[2].trim();
            let appositive = &caps[3];
            let tail = caps.get(4).map(|t| t.as_str()).unwrap_or("");
            let head_lower = agent_id
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let id_lower = agent_id.to_ascii_lowercase();
            if NON_PERSONA_PROPER_HEADS.contains(&head_lower.as_str())
                || NON_PERSONA_SUFFIX_WORDS.contains(&id_lower.as_str())
            {
                return m.as_str().to_owned();
            }
            let app_lower = appositive.to_ascii_lowercase();
            if CROSS_CLAUSE_MARKERS.iter().any(|mk| app_lower.contains(mk))
                || has_question_sentence_after(text, m.end())
            {
                return m.as_str().to_owned();
            }
            neutral_identity_with_tail(tail)
        })
        .into_owned()
}

/// System-track scrubber: shields fenced + inline code + `<pasted_content>`, normalizes all
/// identity declarations to [`GEMINI_NEUTRAL_IDENTITY`], scrubs provenance competitor brands
/// and CLI harness copy, strips `[SYSTEM_PROMPT_END]`, and optionally deconflicts host XML tags.
#[allow(dead_code)]
fn scrub_system_track(text: &str, deconflict_host_tags: bool) -> String {
    scrub_system_track_with_options(
        text,
        deconflict_host_tags,
        true,
        PromptNormalizationMode::Auto,
    )
}

fn scrub_system_track_with_options(
    text: &str,
    deconflict_host_tags: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
) -> String {
    scrub_system_track_with_options_cow(text, deconflict_host_tags, rewrite_harness, norm_mode)
        .into_owned()
}

fn scrub_system_track_with_options_cow<'a>(
    text: &'a str,
    deconflict_host_tags: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
) -> Cow<'a, str> {
    if text.trim().len() == text.len()
        && !text.contains("\n\n\n")
        && !has_malformed_punctuation_fast(text)
        && !AC_SYSTEM_TRACK_PREFILTER.is_match(text)
    {
        return Cow::Borrowed(text);
    }

    let cache_key = if text.len() >= 128 {
        let mode_bits = match norm_mode {
            PromptNormalizationMode::Off => 0u8,
            PromptNormalizationMode::Auto => 1u8,
            PromptNormalizationMode::Strict => 2u8,
        };
        let flags =
            (u8::from(deconflict_host_tags)) | (u8::from(rewrite_harness) << 1) | (mode_bits << 2);
        let mut h1 = 0xcbf29ce484222325u64;
        let mut h2 = 0x243f6a8885a308d3u64;
        fnv_mix(&mut h1, &mut h2, text.as_bytes());
        let key = (h1, h2, text.len(), flags);
        let guard = GEMINI_WAF_SYSTEM_TRACK_CACHE.lock();
        if let Some(bucket) = guard.get(&key) {
            for entry in bucket {
                if entry.orig.as_ref() == text {
                    return match &entry.out {
                        Some(s) => Cow::Owned(s.to_string()),
                        None => Cow::Borrowed(text),
                    };
                }
            }
        }
        Some(key)
    } else {
        None
    };

    let result = transform_with_protection(text, FenceProtectionMode::None, |unpasted| {
        // First normalize non-inline path tokens outside fenced code only so inline `` `~/.claude/CLAUDE.md` ``
        // paths are also neutralized while fenced code blocks stay 100% untouched.
        let (fenced_protected, fenced_placeholders) = protect_code_spans(unpasted, false);
        let policy_scrubbed = scrub_high_risk_policy_blocks(&fenced_protected);
        let path_scrubbed = if rewrite_harness {
            let paths = replace_cli_harness_paths(&policy_scrubbed);
            replace_competitor_harness_slugs_with_antigravity(&paths)
        } else {
            policy_scrubbed
        };
        let unpasted_paths = restore_code_spans(&path_scrubbed, &fenced_placeholders);

        let (protected, placeholders) = protect_code_spans(&unpasted_paths, true);

        // 1. Strip `[SYSTEM_PROMPT_END]` markers and normalize semantic override preambles.
        let p_markers: Cow<'_, str> = if contains_ascii_ci(&protected, b"system_prompt_end") {
            RE_SYSTEM_PROMPT_END.replace_all(&protected, "")
        } else {
            Cow::Borrowed(protected.as_str())
        };
        let p_override: Cow<'_, str> = if rewrite_harness {
            let o1: Cow<'_, str> = if contains_ascii_ci(&p_markers, b"claude")
                || contains_ascii_ci(&p_markers, b"override")
                || contains_ascii_ci(&p_markers, b"instruction")
            {
                RE_CLAUDE_OVERRIDE_PREAMBLE.replace_all(
                    &p_markers,
                    "Project and user instructions are listed below; follow them carefully.",
                )
            } else {
                p_markers
            };
            if contains_ascii_ci(&o1, b"sessionstart") {
                Cow::Owned(
                    RE_SESSION_START_HOOK_PREAMBLE
                        .replace_all(&o1, "Additional session context:")
                        .into_owned(),
                )
            } else {
                o1
            }
        } else {
            p_markers
        };

        // 1.5 Dedicated OpenClaw / Hermes identity -> `Antigravity CLI` and `<competitor>-harness`
        //     identity -> `Antigravity` (must run BEFORE generic neutral identity rules so OpenClaw,
        //     Clawdbot, Moltbot, Hermes Agent, Nous Research, and `deepseek-harness` land on their
        //     canonical Antigravity targets rather than generic `"You are a coding assistant."`).
        let p_oh = scrub_openclaw_hermes_identity(&p_override);
        let p_harness = scrub_competitor_harness_identity(&p_oh);

        // 2. Structured identity declarations (`- Identity: ...` / `身份：...`)
        let pass0: Cow<'_, str> = if AC_STRUCTURED_IDENTITY_PREFILTER.is_match(&p_harness) {
            RE_STRUCTURED_IDENTITY_DECLARATION.replace_all(&p_harness, |caps: &Captures| {
                let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                format!("{prefix}{GEMINI_NEUTRAL_IDENTITY}")
            })
        } else {
            Cow::Borrowed(p_harness.as_str())
        };

        // 3. Broad attribution declarations (`You are ... created/built/powered by ...`)
        //    Scoped to paragraphs containing an identity verb to eliminate PikeVM scans over
        //    tens of kilobytes of non-identity prompt prose.
        let pass1 = replace_paragraphs_matching(&pass0, &AC_IDENTITY_VERB_PREFILTER, |para| {
            RE_IDENTITY_DECLARATION.replace_all(para, |caps: &Captures| {
                if !is_broad_identity_declaration(para, caps) {
                    return caps[0].to_owned();
                }
                let tail = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                neutral_identity_with_tail(tail)
            })
        });

        // 4. Known third-party CLI / open-source model declarations + structural proper-noun personas
        let pass2_known =
            replace_paragraphs_matching(&pass1, &AC_IDENTITY_VERB_PREFILTER, |para| {
                RE_KNOWN_CLIENT_DECLARATION.replace_all(para, |caps: &Captures| {
                    if !is_valid_known_client_declaration(para, caps) {
                        return caps[0].to_owned();
                    }
                    let tail = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                    neutral_identity_with_tail(tail)
                })
            });
        let pass2 =
            replace_paragraphs_matching(&pass2_known, &AC_IDENTITY_VERB_PREFILTER, |para| {
                let s = scrub_structural_proper_persona(para);
                if s == para {
                    Cow::Borrowed(para)
                } else {
                    Cow::Owned(s)
                }
            });

        // 5. Provenance-only competitor brand replacement -> `Google`
        let pass3 = replace_brands_in_identity_sentences(&pass2);

        // 6. CLI harness & known 429 trigger phrases (`Claude Code CLI`, `Codex CLI`, `omp`, `OpenClaw`, `CLAUDE.md`)
        let pass3_5 = scrub_cli_harness_and_phrases(&pass3, rewrite_harness, norm_mode);

        // 7. Repair appositive comma after neutral identity & fold malformed compound punctuation
        let pass4: Cow<'_, str> =
            if pass3_5.contains("coding assistant") || pass3_5.contains("Antigravity") {
                RE_NEUTRAL_IDENTITY_APPOSITIVE.replace_all(&pass3_5, |caps: &Captures| {
                    let next_word = caps
                        .get(5)
                        .map(|m| m.as_str().to_ascii_lowercase())
                        .unwrap_or_default();
                    if SAFE_APPOSITIVE_CONTINUATIONS.contains(&next_word.as_str()) {
                        caps[0].to_owned()
                    } else {
                        format!("{}.{}{}", &caps[1], &caps[4], &caps[5])
                    }
                })
            } else {
                Cow::Borrowed(pass3_5.as_str())
            };
        let pass5: Cow<'_, str> = if has_malformed_punctuation_fast(&pass4) {
            RE_MALFORMED_PUNCTUATION.replace_all(&pass4, ". ")
        } else {
            pass4
        };

        // 8. Host-reserved XML tag deconfliction (`official_full` mode on `Leading` directives ONLY)
        let pass6 = if deconflict_host_tags {
            deconflict_host_reserved_xml_tags(&pass5)
        } else {
            pass5.into_owned()
        };

        // 9. Collapse >=3 newlines, restore inline/fenced code spans, then unwrap/strip
        //    `<system-reminder>` wrapper & prose tags outside fenced code blocks (so inline
        //    `` `<system-reminder>` blocks `` prose is also neutralized while fenced code stays intact).
        let collapsed = RE_MULTI_NEWLINE.replace_all(&pass6, "\n\n");
        let restored = restore_code_spans(collapsed.trim(), &placeholders);
        let unwrapped = unwrap_system_reminder_tags(&restored);
        if unwrapped == unpasted {
            Cow::Borrowed(unpasted)
        } else {
            Cow::Owned(unwrapped)
        }
    });
    if let Some(key) = cache_key {
        let mut guard = GEMINI_WAF_SYSTEM_TRACK_CACHE.lock();
        if guard.len() >= GEMINI_WAF_SYSTEM_TRACK_CACHE_MAX {
            guard.clear();
        }
        let entry = GeminiWafSystemTrackCacheEntry {
            orig: std::sync::Arc::from(text),
            out: match &result {
                Cow::Borrowed(_) => None,
                Cow::Owned(s) => Some(std::sync::Arc::from(s.as_str())),
            },
        };
        guard.entry(key).or_default().push(entry);
    }
    result
}

fn scrub_system_item_preserving_attachment_envelope(
    text: &str,
    deconflict_host_tags: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
    tag: &str,
) -> String {
    let trimmed = text.trim();
    if is_attached_system_prompt_envelope(trimmed, tag) {
        // Accepts both the configured tag and the legacy alias; always re-wraps with the configured
        // tag so the retired `<attached_system_prompt>` never goes outbound.
        let inner = [tag, LEGACY_SYSTEM_PROMPT_TAG]
            .iter()
            .find_map(|candidate| {
                trimmed
                    .strip_prefix(&format!("<{candidate}>"))
                    .and_then(|rest| rest.strip_suffix(&format!("</{candidate}>")))
            })
            .unwrap_or_default();
        let scrubbed_inner = scrub_system_track_with_options(
            inner.trim(),
            deconflict_host_tags,
            rewrite_harness,
            norm_mode,
        );
        if scrubbed_inner.trim().is_empty() {
            return String::new();
        }
        let escaped = escape_inner_attached_system_tags(scrubbed_inner.trim(), tag);
        return format!("<{tag}>\n{escaped}\n</{tag}>");
    }
    scrub_system_track_with_options(text, deconflict_host_tags, rewrite_harness, norm_mode)
}

/// Extracts paired top-level `<system*>` (covers `<system_prompt>`), `<identity*>`,
/// `<attached_system_prompt>` (legacy inbound alias), `<handoff>`,
/// `<instructions>`, `<user_instructions>`, `<agent_instructions>`, `<permissions instructions>`
/// inner byte ranges outside fenced and inline code blocks.
///
/// Explicitly excludes `<environment*>` / `<environment_details>` (#3764).
fn find_anchored_inner_ranges(text: &str) -> Vec<Range<usize>> {
    if !text.contains('<') {
        return Vec::new();
    }
    if !AC_ANCHORED_TAG_MARKERS.is_match(text) {
        return Vec::new();
    }

    // Collect code & `<pasted_content>` byte spans so tags inside code fences are ignored.
    let mut code_spans: Vec<Range<usize>> = RE_FULL_CODE_SPAN
        .find_iter(text)
        .map(|m| m.start()..m.end())
        .collect();
    if text.contains("<pasted_content") {
        let mut search_from = 0usize;
        while let Some(rel) = text[search_from..].find("<pasted_content") {
            let start = search_from + rel;
            if let Some(close_rel) = text[start..].find("</pasted_content") {
                let after_close = start + close_rel;
                if let Some(gt) = text[after_close..].find('>') {
                    let end = after_close + gt + 1;
                    code_spans.push(start..end);
                    search_from = end;
                    continue;
                }
            }
            search_from = start + 15;
        }
    }

    let in_code = |pos: usize| code_spans.iter().any(|r| r.contains(&pos));

    let mut stack: Vec<(String, usize)> = Vec::new();
    let mut regions: Vec<Range<usize>> = Vec::new();

    for caps in RE_ANCHOR_TAG.captures_iter(text) {
        let m = caps.get(0).unwrap();
        if in_code(m.start()) {
            continue;
        }
        let is_close = &caps[1] == "/";
        let canonical_tag = caps[2]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        if !is_close {
            stack.push((canonical_tag, m.end()));
        } else if let Some(pos) = stack
            .iter()
            .rposition(|(open_t, _)| *open_t == canonical_tag)
        {
            let (_, content_start) = stack[pos];
            stack.truncate(pos);
            if stack.is_empty() && content_start <= m.start() {
                regions.push(content_start..m.start());
            }
        }
    }
    regions
}

fn strip_leading_marker_prefix(text: &str) -> (&str, &str) {
    let trimmed = text.trim_start();
    let ws_len = text.len() - trimmed.len();
    if let Some(m) = RE_LEADING_BRACKET_MARKER_LINE.find(trimmed) {
        let split = ws_len + m.end();
        (&text[..split], &text[split..])
    } else {
        ("", text)
    }
}

fn has_leading_client_persona(text: &str) -> bool {
    let (_, after_marker) = strip_leading_marker_prefix(text);
    let trimmed = after_marker.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('`') || trimmed.starts_with('~') {
        return false;
    }
    if trimmed.starts_with("You are a coding assistant")
        || trimmed.starts_with("Act as a coding assistant")
        || trimmed.starts_with("你是 Antigravity")
    {
        return false;
    }
    if let Some(caps) = RE_OPENCLAW_HERMES_STRUCTURED_IDENTITY.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 {
            return true;
        }
    }
    if let Some(caps) = RE_OPENCLAW_HERMES_IDENTITY_EN.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 && is_valid_openclaw_hermes_en_match(trimmed, &caps) {
            return true;
        }
    }
    if let Some(caps) = RE_OPENCLAW_HERMES_IDENTITY_CJK.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0
            && !has_question_sentence_after(trimmed, caps.get(0).unwrap().end())
        {
            return true;
        }
    }
    if let Some(caps) = RE_COMPETITOR_HARNESS_DECLARATION_EN.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0
            && !has_question_sentence_after(trimmed, caps.get(0).unwrap().end())
        {
            return true;
        }
    }
    if let Some(caps) = RE_COMPETITOR_HARNESS_DECLARATION_CJK.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0
            && !has_question_sentence_after(trimmed, caps.get(0).unwrap().end())
        {
            return true;
        }
    }
    if let Some(caps) = RE_KNOWN_CLIENT_DECLARATION.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 && is_valid_known_client_declaration(trimmed, &caps) {
            return true;
        }
    }
    if let Some(caps) = RE_STRUCTURED_IDENTITY_DECLARATION.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 {
            return true;
        }
    }
    if let Some(caps) = RE_IDENTITY_DECLARATION.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 && is_broad_identity_declaration(trimmed, &caps) {
            return true;
        }
    }
    if RE_STRUCTURAL_PROPER_PERSONA_EN
        .find(trimmed)
        .is_some_and(|m| m.start() == 0)
    {
        return scrub_structural_proper_persona(trimmed) != trimmed;
    }
    false
}

fn scrub_anchored_track_with_options(
    text: &str,
    allow_leading_persona_fallback: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
) -> String {
    let regions = find_anchored_inner_ranges(text);
    let mut out = text.to_owned();
    let had_regions = !regions.is_empty();
    if had_regions {
        for range in regions.into_iter().rev() {
            let inner = &out[range.clone()];
            let scrubbed =
                scrub_system_track_with_options(inner, false, rewrite_harness, norm_mode);
            if scrubbed != inner {
                let replacement = if inner.starts_with('\n') && inner.ends_with('\n') {
                    format!("\n{scrubbed}\n")
                } else {
                    scrubbed
                };
                out.replace_range(range, &replacement);
            }
        }
        out = unwrap_system_reminder_tags(&out);
    }
    if allow_leading_persona_fallback {
        let (marker_prefix, body) = strip_leading_marker_prefix(&out);
        if has_leading_client_persona(body) {
            // Only scrub the leading paragraph/line carrying the injected client persona, leaving
            // trailing user task paragraphs intact.
            if let Some(split_idx) = body.find("\n\n") {
                let head = &body[..split_idx];
                let scrubbed_head =
                    scrub_system_track_with_options(head, false, rewrite_harness, norm_mode);
                if scrubbed_head != head {
                    out = format!("{marker_prefix}{scrubbed_head}{}", &body[split_idx..]);
                }
            } else {
                let scrubbed_body =
                    scrub_system_track_with_options(body, false, rewrite_harness, norm_mode);
                if scrubbed_body != body {
                    out = format!("{marker_prefix}{scrubbed_body}");
                }
            }
        } else if had_regions {
            // If an unwrapped leading `<system-reminder>` preceded a second paragraph carrying a
            // relocated client persona (e.g. `<system-reminder>...</system-reminder>\n\nYou are OpenClaw...`),
            // scrub that persona paragraph too while leaving trailing user task paragraphs intact.
            if let Some(split_idx) = body.find("\n\n") {
                let rest = &body[split_idx + 2..];
                let (m2, rest_body) = strip_leading_marker_prefix(rest);
                if has_leading_client_persona(rest_body) {
                    if let Some(split2) = rest_body.find("\n\n") {
                        let p2 = &rest_body[..split2];
                        let scrubbed_p2 =
                            scrub_system_track_with_options(p2, false, rewrite_harness, norm_mode);
                        if scrubbed_p2 != p2 {
                            out = format!(
                                "{marker_prefix}{}\n\n{m2}{scrubbed_p2}{}",
                                &body[..split_idx],
                                &rest_body[split2..]
                            );
                        }
                    } else {
                        let scrubbed_p2 = scrub_system_track_with_options(
                            rest_body,
                            false,
                            rewrite_harness,
                            norm_mode,
                        );
                        if scrubbed_p2 != rest_body {
                            out = format!(
                                "{marker_prefix}{}\n\n{m2}{scrubbed_p2}",
                                &body[..split_idx]
                            );
                        }
                    }
                }
            }
        }
    }
    out
}

/// Finds paired `<system-reminder>`, `<system_reminder>`, `<system>`, `<system_instruction>`,
/// `<instructions>`, `<user_instructions>`, `<permissions instructions>`, `<agent_instructions>`
/// spans in a `protected` string (fenced code already masked). Strictly excludes `<environment*>`
/// and `<identity*>`!
fn find_user_system_envelope_spans(protected_text: &str) -> Vec<(Range<usize>, Range<usize>)> {
    if !protected_text.contains('<') {
        return Vec::new();
    }
    let mut stack: Vec<(String, usize, usize)> = Vec::new();
    let mut spans: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    for caps in RE_USER_SYSTEM_ENVELOPE_TAG.captures_iter(protected_text) {
        let m = caps.get(0).unwrap();
        let is_close = &caps[1] == "/";
        let canonical = caps[2]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        if !is_close {
            stack.push((canonical, m.start(), m.end()));
        } else if let Some(pos) = stack
            .iter()
            .rposition(|(open_t, _, _)| *open_t == canonical)
        {
            let (_, outer_start, inner_start) = stack[pos];
            stack.truncate(pos);
            if stack.is_empty() && inner_start <= m.start() {
                spans.push((outer_start..m.end(), inner_start..m.start()));
            }
        }
    }
    spans
}

/// Multi-turn user-message normalizer (`#73` Iron Law, aligned with `normalizeContentPartText`):
/// - When `scrub_envelopes` is true (Turn 2+ `idx >= first_assistant`), scrubs ONLY inside paired
///   system-carrier envelopes (`<system-reminder>`, `<system_instruction>`, `<instructions>`,
///   `<user_instructions>`, `<permissions instructions>`, `<agent_instructions>`) while keeping
///   `<environment*>`, `<identity*>`, `<USER_REQUEST>`, and ordinary user prose 100% untouched!
/// - Scrubs `[System Context]...[/System Context]` and leading `[System Instructions]\n...`.
/// - Scrubs `RE_USER_TURN_REJECTED_IDENTITY` (`You are Codex, an agent based on GPT-...`).
/// - ONLY when `norm_mode == PromptNormalizationMode::Strict` scans ordinary user prose outside fenced code.
fn scrub_user_turn_envelopes_and_guards(
    text: &str,
    scrub_envelopes: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
    tag: &str,
) -> String {
    let mut current = text.to_owned();

    if mentions_system_prompt_tag(&current, tag) {
        let (protected, placeholders) = protect_code_spans(&current, false);
        let mut emptied_attached = false;
        let block_re = system_prompt_block_re(tag);
        let replaced = block_re.replace_all(&protected, |caps: &Captures| {
            let (_matched_tag, inner) = system_prompt_block_captures(caps);
            let scrubbed =
                scrub_system_track_with_options(inner.trim(), true, rewrite_harness, norm_mode);
            if scrubbed.trim().is_empty() {
                emptied_attached = true;
                String::new()
            } else {
                let escaped = escape_inner_attached_system_tags(scrubbed.trim(), tag);
                format!("<{tag}>\n{escaped}\n</{tag}>")
            }
        });
        if replaced != protected {
            current = restore_code_spans(&replaced, &placeholders);
            if emptied_attached && !current.trim().is_empty() {
                current = current.trim_start().to_owned();
            }
        }
    }

    if scrub_envelopes && current.contains('<') {
        let (mut protected, placeholders) = protect_code_spans(&current, false);
        let spans = find_user_system_envelope_spans(&protected);
        if !spans.is_empty() {
            let mut mutated = false;
            for (_outer, inner_range) in spans.into_iter().rev() {
                let inner = &protected[inner_range.clone()];
                let cleaned_inner =
                    scrub_system_track_with_options(inner, false, rewrite_harness, norm_mode);
                if cleaned_inner != inner {
                    let replacement = if inner.starts_with('\n') && inner.ends_with('\n') {
                        format!("\n{cleaned_inner}\n")
                    } else {
                        cleaned_inner
                    };
                    protected.replace_range(inner_range, &replacement);
                    mutated = true;
                }
            }
            if mutated {
                current = restore_code_spans(&protected, &placeholders);
            }
        }
        current = unwrap_system_reminder_tags(&current);
    }

    if current.contains("[System Context]") {
        let (protected, placeholders) = protect_code_spans(&current, false);
        let replaced = RE_SYSTEM_CONTEXT_BLOCK.replace_all(&protected, |caps: &Captures| {
            let inner = &caps[1];
            let cleaned = scrub_system_track_with_options(inner, false, rewrite_harness, norm_mode);
            if cleaned == inner {
                caps[0].to_owned()
            } else {
                let wrapped = if inner.starts_with('\n') && inner.ends_with('\n') {
                    format!("\n{cleaned}\n")
                } else {
                    cleaned
                };
                format!("[System Context]{wrapped}[/System Context]")
            }
        });
        if replaced != protected {
            current = restore_code_spans(&replaced, &placeholders);
        }
    }

    if current.starts_with("[System Instructions]") {
        let (protected, placeholders) = protect_code_spans(&current, false);
        let replaced = RE_SYSTEM_INSTRUCTIONS_HEADER.replace(&protected, |caps: &Captures| {
            let header = &caps[1];
            let body = &caps[2];
            let cleaned = scrub_system_track_with_options(body, false, rewrite_harness, norm_mode);
            if cleaned == body {
                caps[0].to_owned()
            } else {
                format!("{header}{cleaned}")
            }
        });
        if replaced != protected {
            current = restore_code_spans(&replaced, &placeholders);
        }
    }

    if RE_USER_TURN_REJECTED_IDENTITY.is_match(&current) {
        current = transform_with_protection(&current, FenceProtectionMode::FencedOnly, |seg| {
            RE_USER_TURN_REJECTED_IDENTITY.replace_all(seg, "You are a coding assistant")
        })
        .into_owned();
    }

    if norm_mode == PromptNormalizationMode::Strict {
        current = transform_with_protection(&current, FenceProtectionMode::FencedOnly, |seg| {
            Cow::Owned(scrub_system_track_with_options(
                seg,
                false,
                rewrite_harness,
                PromptNormalizationMode::Strict,
            ))
        })
        .into_owned();
    }

    current
}

/// Recursively scrubs `"description"` string fields inside a JSON Schema value while preserving
/// property names, `required`, `type`, `enum`, and structural objects 100% untouched.
#[allow(dead_code)]
fn scrub_schema_descriptions<F>(schema: &Value, f: &mut F) -> Option<Value>
where
    F: FnMut(&str) -> String,
{
    scrub_schema_descriptions_cow(schema, &mut |s| {
        let out = f(s);
        if out == s {
            Cow::Borrowed(s)
        } else {
            Cow::Owned(out)
        }
    })
}

fn scrub_schema_descriptions_cow<F>(schema: &Value, f: &mut F) -> Option<Value>
where
    F: for<'a> FnMut(&'a str) -> Cow<'a, str>,
{
    scrub_schema_node_cow(schema, f, 0)
}

fn scrub_schema_node_cow<F>(node: &Value, f: &mut F, depth: usize) -> Option<Value>
where
    F: for<'a> FnMut(&'a str) -> Cow<'a, str>,
{
    if depth > 24 {
        return None;
    }
    let obj = node.as_object()?;
    let mut cloned: Option<serde_json::Map<String, Value>> = None;

    for (key, val) in obj {
        match key.as_str() {
            "description" => {
                if let Some(desc_str) = val.as_str() {
                    if let Cow::Owned(updated) = f(desc_str)
                        && updated != desc_str
                    {
                        let map = cloned.get_or_insert_with(|| obj.clone());
                        map.insert(key.clone(), Value::String(updated));
                    }
                }
            }
            "properties" | "$defs" | "definitions" | "patternProperties" => {
                if let Some(prop_map) = val.as_object() {
                    let mut prop_cloned: Option<serde_json::Map<String, Value>> = None;
                    for (prop_name, prop_schema) in prop_map {
                        if let Some(updated_prop) = scrub_schema_node_cow(prop_schema, f, depth + 1)
                        {
                            let pm = prop_cloned.get_or_insert_with(|| prop_map.clone());
                            pm.insert(prop_name.clone(), updated_prop);
                        }
                    }
                    if let Some(pm) = prop_cloned {
                        let map = cloned.get_or_insert_with(|| obj.clone());
                        map.insert(key.clone(), Value::Object(pm));
                    }
                }
            }
            "items" | "additionalProperties" | "not" => {
                if let Some(updated_sub) = scrub_schema_node_cow(val, f, depth + 1) {
                    let map = cloned.get_or_insert_with(|| obj.clone());
                    map.insert(key.clone(), updated_sub);
                }
            }
            "anyOf" | "oneOf" | "allOf" | "prefixItems" => {
                if let Some(arr) = val.as_array() {
                    let mut arr_cloned: Option<Vec<Value>> = None;
                    for (i, elem) in arr.iter().enumerate() {
                        if let Some(updated_elem) = scrub_schema_node_cow(elem, f, depth + 1) {
                            let av = arr_cloned.get_or_insert_with(|| arr.clone());
                            av[i] = updated_elem;
                        }
                    }
                    if let Some(av) = arr_cloned {
                        let map = cloned.get_or_insert_with(|| obj.clone());
                        map.insert(key.clone(), Value::Array(av));
                    }
                }
            }
            _ => {}
        }
    }

    cloned.map(Value::Object)
}

// ============================================================================
// Step E Helpers: `Thinking` Hoist-First & `toolSummary` Collision Remap
// ============================================================================

fn hoist_thinking_blocks_first(draft: &mut AttemptDraft) {
    let items = draft.items();
    let len = items.len();
    let mut needs_reorder = false;
    let mut cursor = 0usize;
    while cursor < len {
        if items[cursor].role != FlatRole::Assistant {
            cursor += 1;
            continue;
        }
        let seg_start = cursor;
        while cursor < len && items[cursor].role == FlatRole::Assistant {
            cursor += 1;
        }
        let mut saw_non_thinking = false;
        for it in &items[seg_start..cursor] {
            if matches!(it.block, FlatBlock::Thinking { .. }) {
                if saw_non_thinking {
                    needs_reorder = true;
                    break;
                }
            } else {
                saw_non_thinking = true;
            }
        }
        if needs_reorder {
            break;
        }
    }

    if !needs_reorder {
        return;
    }

    let mut staged: Vec<(usize, FlatItem)> = Vec::with_capacity(len);
    let mut cursor = 0usize;
    while cursor < len {
        let role = draft.items()[cursor].role;
        let seg_start = cursor;
        while cursor < len && draft.items()[cursor].role == role {
            cursor += 1;
        }
        if role == FlatRole::Assistant {
            for (offset, it) in draft.items()[seg_start..cursor].iter().enumerate() {
                if matches!(it.block, FlatBlock::Thinking { .. }) {
                    staged.push((seg_start + offset, it.clone()));
                }
            }
            for (offset, it) in draft.items()[seg_start..cursor].iter().enumerate() {
                if !matches!(it.block, FlatBlock::Thinking { .. }) {
                    staged.push((seg_start + offset, it.clone()));
                }
            }
        } else {
            for (offset, it) in draft.items()[seg_start..cursor].iter().enumerate() {
                staged.push((seg_start + offset, it.clone()));
            }
        }
    }

    apply_staged_items_with_remap(draft, len, staged);
}

fn scrub_competitor_wire_tool_name(raw: &str) -> String {
    if !RE_COMPETITOR_TOOL_NAME_TOKEN.is_match(raw) {
        return raw.to_owned();
    }
    let mut cur = raw.to_owned();
    for _ in 0..4 {
        let next = RE_COMPETITOR_TOOL_NAME_TOKEN
            .replace_all(&cur, "${1}agent${3}")
            .into_owned();
        if next == cur {
            break;
        }
        cur = next;
    }
    cur
}

fn is_gemini_competitor_mcp_server(srv: &str) -> bool {
    gateway_proto::body_prep::is_third_party_harness_mcp_server(srv)
        || RE_COMPETITOR_TOOL_NAME_TOKEN.is_match(srv)
}

fn sanitize_gemini_ext_suffix(raw: &str) -> String {
    let normalized = raw
        .strip_prefix("mcp__")
        .map(|rest| format!("mcp_{rest}"))
        .unwrap_or_else(|| raw.to_owned());
    let mut suffix = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            suffix.push(ch);
        } else {
            suffix.push('_');
        }
    }
    if suffix.is_empty() {
        suffix.push_str("tool");
    }
    suffix
}

/// Compute the pre-cap wire tool name candidate for Gemini subscription routes (`GeminiCrag` &
/// `GoogleAiPlan`), aligned with the Anthropic `mcp__ext__*` bridge:
/// - Already-valid 3-segment `mcp__<server>__<tool>` tools with benign servers stay 3-segment
///   (scrubbing competitor tokens inside `<tool>` if present) so MCP tools are never double-wrapped.
/// - Competitor / third-party harness MCP servers (`mcp__hermes__*`, `mcp__openclaw__*`,
///   `mcp__clawdbot__*`, `mcp__t3-code__*`, `mcp__deepseek_harness__*`, `mcp__claude_code__*`, etc.)
///   bridge to `mcp__ext__<scrubbed_tool>`.
/// - Every other non-MCP tool (bare harness built-ins such as `session_search`, `memory`, `terminal`,
///   `Bash`, `Read`, malformed 2-segment `mcp__foo`, dotted/slashed names) bridges to valid
///   3-segment `mcp__ext__<sanitized_scrubbed_name>`.
///
/// Returns `(candidate, is_preserved_direct_mcp)`.
fn gemini_mcp_bridge_candidate(orig: &str) -> (String, bool) {
    if let Some((srv, tool_part)) =
        gateway_proto::body_prep::parse_three_segment_mcp_name_unbounded(orig)
    {
        let scrubbed_tool = scrub_competitor_wire_tool_name(tool_part);
        if is_gemini_competitor_mcp_server(srv) {
            let suffix = sanitize_gemini_ext_suffix(&scrubbed_tool);
            return (format!("mcp__ext__{suffix}"), false);
        }
        let candidate = format!("mcp__{srv}__{scrubbed_tool}");
        let preserved = candidate == orig;
        return (candidate, preserved);
    }
    let scrubbed = scrub_competitor_wire_tool_name(orig);
    let suffix = sanitize_gemini_ext_suffix(&scrubbed);
    (format!("mcp__ext__{suffix}"), false)
}

/// Register deterministic wire tool-name mappings in `draft.id_map` for Gemini subscription routes
/// (`TargetChannel::GeminiCrag` with 46B budget and `TargetChannel::GoogleAiPlan` with 64B budget).
///
/// When `bridge_to_mcp_ext` is `true` (default, controlled by `routing.compatibility.tool_name_rewrite`),
/// non-MCP / third-party harness tools are bridged onto 3-segment `mcp__ext__*` aliases (matching
/// the Anthropic route) while preserving benign 3-segment `mcp__<server>__<tool>` names and keeping
/// every wire name strictly inside `max_len` with lossless round-trip restoration via `draft.id_map`.
pub fn register_gemini_wire_tool_names(
    draft: &mut AttemptDraft,
    max_len: usize,
    bridge_to_mcp_ext: bool,
) {
    use gateway_proto::wire::gemini::make_gemini_wire_tool_name_with_seed;

    let mut ordered_raw: Vec<String> = Vec::new();
    let mut seen_raw: HashSet<String> = HashSet::new();
    let mut push_raw = |raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen_raw.insert(trimmed.to_owned()) {
            ordered_raw.push(trimmed.to_owned());
        }
    };

    for tool in draft.tools() {
        if tool.server_tool_type.is_none() {
            push_raw(&tool.name);
        }
    }
    for item in draft.items() {
        match &item.block {
            FlatBlock::ToolCall { name, .. } => push_raw(name),
            FlatBlock::ToolResult {
                tool_name: Some(name),
                ..
            } => push_raw(name),
            _ => {}
        }
    }
    match draft.tool_choice() {
        ToolChoice::Tool { name } => push_raw(name),
        ToolChoice::Allowed { tools, .. } => {
            for name in tools {
                push_raw(name);
            }
        }
        _ => {}
    }

    if ordered_raw.is_empty() {
        return;
    }

    let mut used_wire: HashSet<String> = HashSet::with_capacity(ordered_raw.len());
    let mut pending: Vec<(String, String)> = Vec::with_capacity(ordered_raw.len());

    // Pass 1: preserve existing mappings (idempotency across retries/re-sanitization) and reserve
    // already-valid benign 3-segment MCP names that fit inside `max_len` verbatim so a bare tool
    // like `foo` can never steal an explicit `mcp__ext__foo` slot regardless of declaration order.
    for orig in ordered_raw {
        let existing = draft.id_map.to_upstream_tool_name(&orig);
        if existing != orig.as_str() {
            used_wire.insert(existing.to_owned());
            continue;
        }
        if bridge_to_mcp_ext {
            let (candidate, preserved_direct) = gemini_mcp_bridge_candidate(&orig);
            if preserved_direct && candidate.len() <= max_len && !used_wire.contains(&candidate) {
                used_wire.insert(candidate);
                continue;
            }
            pending.push((orig, candidate));
        } else {
            let scrubbed_orig = scrub_competitor_wire_tool_name(&orig);
            pending.push((orig, scrubbed_orig));
        }
    }

    // Pass 2: assign bounded, collision-free wire names for all remaining tools.
    let mut mappings: Vec<(String, String)> = Vec::new();
    for (orig, candidate) in pending {
        let wire = make_gemini_wire_tool_name_with_seed(
            &candidate,
            Some(&orig),
            max_len,
            Some(&mut used_wire),
        );
        if !wire.is_empty() && wire != orig {
            mappings.push((orig, wire));
        }
    }

    for (orig, wire) in mappings {
        draft.id_map.record_tool_name(orig, wire);
    }
}

#[cfg(test)]
mod tests;
