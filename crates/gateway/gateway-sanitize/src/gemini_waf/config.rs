//! Configuration types, policy constants, and `routing.json` parsers for Gemini WAF v2.

use super::agy_strip::{extract_acp_admission_flag, extract_acp_custom_agent_flag};
use serde::{Deserialize, Serialize};
use serde_json::Value;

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

pub(super) const CODE_PLACEHOLDER_PREFIX: &str = "__PROMPT_SANITIZER_CODE_BLOCK_";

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

/// Static/default configuration for [`super::GeminiWafPreSanitizer`].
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct HeaderCleanOptions {
    pub(super) strip_billing_headers: bool,
    pub(super) strip_sdk_intro: bool,
    pub(super) strip_ctf_policy: CtfPolicyStripMode,
    pub(super) rewrite_agent_guidelines: bool,
    pub(super) rewrite_codemode: bool,
}

impl HeaderCleanOptions {
    pub(super) fn from_config(cfg: &GeminiWafConfig) -> Self {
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

    pub(super) fn is_noop(&self) -> bool {
        !self.strip_billing_headers
            && !self.strip_sdk_intro
            && self.strip_ctf_policy == CtfPolicyStripMode::Off
            && !self.rewrite_agent_guidelines
            && !self.rewrite_codemode
    }
}
