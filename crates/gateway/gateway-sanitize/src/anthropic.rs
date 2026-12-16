//! Anthropic / Claude Code slot pre-sanitizer (`AnthropicPreSanitizer`).
//!
//! Enforces Phase 1 production invariants on a per-attempt [`AttemptDraft`]:
//! 1. **Hard exemptions (C1/C2/C4)**:
//!    - `ctx.is_exempt_api_direct()` immediately bypasses brand scrubbing, persona rewrite,
//!      session-switch purification, and slot boundary mapping (only stripping cross-vendor
//!      incompatible signatures/sealed blobs).
//!    - `ctx.is_exempt_official_cc_passthrough()` bypasses third-party brand scrubbing and persona
//!      rewrite, while STILL running `session_switch_purify` and cross-account signature filtering
//!      whenever `slot_switched` or `attempt > 1` or account mismatch occurs (C1).
//! 2. **Three-track competitor brand & open-source model scrubbing**:
//!    - Uses [`FlatTextVisitor`] (with fenced + inline code and `<pasted_content id="...">`
//!      protection) across `Leading` `CustomSystem` directives, `Leading` conversation blocks
//!      (with anchored-tag scoping on the final leading user text), and `Tools` descriptions
//!      (plus inline `tool_addition` descriptions), strictly inside identity/provenance sentences.
//! 3. **Session-switch purification (`c09a05fc2`)**:
//!    - Strips stateful cross-slot handles (`thread`, `thread_id`, `diagnostics`, `_kinAccountId`,
//!      `extension`) from `passthrough`;
//!    - Scrubs internal `/shm-*` and `.crag-sessions/` paths;
//!    - Scrubs bare `# userEmail` sections strictly within [`TextVisitorScope::system_context_only`]
//!      (covering top-level `system`, bare `role: "system" | "developer"`, and `<system-reminder>`),
//!      removing emptied blocks unless `TurnControls::is_pure_output_control` holds, while NEVER
//!      touching ordinary `user` or `assistant` prose.
//! 4. **Cross-account `Thinking` signature & `SealedBlob` filtering**:
//!    - Strips foreign `VendorSignature`s and foreign `SealedBlob`s; if an open tool-call loop
//!      loses signed thinking continuity, wipes unsigned open-loop thinking blocks and safely
//!      downgrades `params.thinking` to `ThinkingMode::Disabled` to prevent upstream 400s.
//! 5. **Slot boundary bidirectional mapping**:
//!    - 8-round Feistel `toolu_*` ID mapping, virtual CWD path rewrite, 40-hex (and git-context
//!      7..40-hex) Feistel Git SHA masking, and `mcp__*` tool-name rewriting (exempting verified
//!      `OfficialDirect` / `OfficialAuxiliary` passthrough tools per `ClaudeCodeSpec`), recording
//!      every reverse mapping into `draft.id_map`.

use crate::{PlatformPreSanitizer, SanitizeError};
use aho_corasick::AhoCorasick;
use gateway_ir::{
    AttemptDraft, ClientOrigin, DirectiveOrigin, DirectivePos, FenceProtectionMode, FlatBlock,
    FlatItem, FlatRole, FlatTextVisitor, InlineToolOp, OfficialCcOriginTier, SealedBlob,
    SlotContext, TargetChannel, TextSlotKind, TextVisitorScope, ThinkingMode, ToolChoice,
    VendorProto, WireProtocol, transform_with_protection,
};
use gateway_proto::{
    ClaudeCodeSpec, current_spec, map_tool_use_id_for_account, resolve_slot_tool_id_seed,
    rewrite_safeguard_tool_ids_in_place, scrub_internal_leaks_with_context, seed_to_key,
    wire_tool_name_with_spec,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

fn default_true() -> bool {
    true
}

/// Replacement mode for competitor brand and open-source model declarations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrandReplacementMode {
    #[default]
    Claude,
    Blank,
}

/// Target scope for an inline line-glob rule in `routing.anthropic.brand_sanitizer.custom_rules`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnthropicCustomRuleScope {
    #[default]
    All,
    Prompt,
    Tools,
}

impl AnthropicCustomRuleScope {
    pub fn matches_prompt(self) -> bool {
        matches!(self, Self::All | Self::Prompt)
    }

    pub fn matches_tools(self) -> bool {
        matches!(self, Self::All | Self::Tools)
    }
}

/// User-configured line-glob replacement rule under `routing.anthropic.brand_sanitizer.custom_rules`
/// (`src/lib/protocol/anthropic-brand-sanitizer.mjs:337-407`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AnthropicCustomRule {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub scope: AnthropicCustomRuleScope,
    pub pattern: String,
    #[serde(default)]
    pub replacement: String,
}

const CUSTOM_RULE_MAX_RULES: usize = 64;
const CUSTOM_RULE_MAX_ID_CHARS: usize = 64;
const CUSTOM_RULE_MAX_LABEL_CHARS: usize = 128;
const CUSTOM_RULE_MAX_PATTERN_CHARS: usize = 8192;
const CUSTOM_RULE_MAX_REPLACEMENT_CHARS: usize = 16384;

/// Production configuration for [`AnthropicPreSanitizer`], aligned 1:1 with
/// `routing.anthropic.brand_sanitizer` (`anthropic-brand-sanitizer.mjs:58-65`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AnthropicSanitizerConfig {
    #[serde(default = "default_true", alias = "brand_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub replacement_mode: BrandReplacementMode,
    #[serde(default = "default_true")]
    pub clean_competitor_brands: bool,
    #[serde(default = "default_true")]
    pub clean_open_source_models: bool,
    #[serde(default = "default_true")]
    pub sanitize_tools_description: bool,
    #[serde(default)]
    pub custom_rules: Vec<AnthropicCustomRule>,
    #[serde(default = "default_true")]
    pub rewrite_mcp_tools: bool,
    #[serde(default)]
    pub preserve_tool_names: bool,
    #[serde(default)]
    pub preserve_thinking_signatures: bool,
}

impl Default for AnthropicSanitizerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            replacement_mode: BrandReplacementMode::Claude,
            clean_competitor_brands: true,
            clean_open_source_models: true,
            sanitize_tools_description: true,
            custom_rules: Vec::new(),
            rewrite_mcp_tools: true,
            preserve_tool_names: false,
            preserve_thinking_signatures: false,
        }
    }
}

impl AnthropicSanitizerConfig {
    /// Parses `routing.anthropic.brand_sanitizer` from the live `routing.json` SSOT object
    /// (also accepting a direct `brand_sanitizer` object for unit/integration callers).
    pub fn from_routing_json(routing: &Value) -> Self {
        let Some(root) = routing.as_object() else {
            return Self::default();
        };
        let section = root
            .get("anthropic")
            .and_then(Value::as_object)
            .and_then(|a| a.get("brand_sanitizer"))
            .and_then(Value::as_object)
            .or_else(|| root.get("brand_sanitizer").and_then(Value::as_object))
            .or_else(|| {
                if root.contains_key("replacement_mode")
                    || root.contains_key("clean_competitor_brands")
                    || root.contains_key("clean_open_source_models")
                    || root.contains_key("custom_rules")
                {
                    Some(root)
                } else {
                    None
                }
            });
        let mut config = section
            .map(Self::from_brand_sanitizer_map)
            .unwrap_or_default();
        config.preserve_thinking_signatures = root
            .get("compatibility")
            .and_then(|compat| compat.get("preserve_thinking_signatures"))
            .and_then(Value::as_bool)
            == Some(true);
        config.rewrite_mcp_tools = root
            .get("compatibility")
            .and_then(|compat| compat.get("tool_name_rewrite"))
            .and_then(Value::as_bool)
            != Some(false);
        config
    }

    /// Normalizes a `brand_sanitizer` JSON map using the exact limits and defaults from
    /// `normalizeAnthropicBrandSanitizerConfig` (`anthropic-brand-sanitizer.mjs:337-407`).
    pub fn from_brand_sanitizer_map(src: &Map<String, Value>) -> Self {
        let enabled = src.get("enabled").and_then(Value::as_bool) != Some(false);
        let replacement_mode = match src
            .get("replacement_mode")
            .and_then(Value::as_str)
            .map(str::trim)
        {
            Some(s) if s.eq_ignore_ascii_case("blank") => BrandReplacementMode::Blank,
            _ => BrandReplacementMode::Claude,
        };
        let clean_competitor_brands =
            src.get("clean_competitor_brands").and_then(Value::as_bool) != Some(false);
        let clean_open_source_models =
            src.get("clean_open_source_models").and_then(Value::as_bool) != Some(false);
        let sanitize_tools_description = src
            .get("sanitize_tools_description")
            .and_then(Value::as_bool)
            != Some(false);

        let mut custom_rules = Vec::new();
        if let Some(raw_rules) = src.get("custom_rules").and_then(Value::as_array) {
            let mut explicit_ids = HashSet::new();
            for item in raw_rules {
                if let Some(tid) = item
                    .as_object()
                    .and_then(|o| o.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                {
                    if is_valid_brand_rule_id(tid) {
                        explicit_ids.insert(tid.to_owned());
                    }
                }
            }
            let mut seen_ids = HashSet::new();
            let mut auto_seq = 1usize;
            for item in raw_rules {
                if custom_rules.len() >= CUSTOM_RULE_MAX_RULES {
                    break;
                }
                let Some(robj) = item.as_object() else {
                    continue;
                };
                let Some(pattern) = robj.get("pattern").and_then(Value::as_str) else {
                    continue;
                };
                if pattern.is_empty() || pattern.chars().count() > CUSTOM_RULE_MAX_PATTERN_CHARS {
                    continue;
                }
                if parse_line_glob_pattern(pattern).is_empty_match {
                    continue;
                }

                let mut id = String::new();
                if let Some(tid) = robj.get("id").and_then(Value::as_str).map(str::trim) {
                    if is_valid_brand_rule_id(tid) && !seen_ids.contains(tid) {
                        id = tid.to_owned();
                    }
                }
                if id.is_empty() {
                    while explicit_ids.contains(&format!("brand-rule-{auto_seq}"))
                        || seen_ids.contains(&format!("brand-rule-{auto_seq}"))
                    {
                        auto_seq += 1;
                    }
                    id = format!("brand-rule-{auto_seq}");
                    auto_seq += 1;
                }
                seen_ids.insert(id.clone());

                let label = robj
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .map(|s| truncate_chars(s, CUSTOM_RULE_MAX_LABEL_CHARS))
                    .unwrap_or_default();
                let rule_enabled = robj.get("enabled").and_then(Value::as_bool) != Some(false);
                let scope = match robj.get("scope").and_then(Value::as_str).map(str::trim) {
                    Some(s) if s.eq_ignore_ascii_case("prompt") => AnthropicCustomRuleScope::Prompt,
                    Some(s) if s.eq_ignore_ascii_case("tools") => AnthropicCustomRuleScope::Tools,
                    _ => AnthropicCustomRuleScope::All,
                };
                let replacement = robj
                    .get("replacement")
                    .and_then(Value::as_str)
                    .map(|s| truncate_chars(s, CUSTOM_RULE_MAX_REPLACEMENT_CHARS))
                    .unwrap_or_default();

                custom_rules.push(AnthropicCustomRule {
                    id,
                    label,
                    enabled: rule_enabled,
                    scope,
                    pattern: pattern.to_owned(),
                    replacement,
                });
            }
        }

        Self {
            enabled,
            replacement_mode,
            clean_competitor_brands,
            clean_open_source_models,
            sanitize_tools_description,
            custom_rules,
            rewrite_mcp_tools: true,
            preserve_tool_names: false,
            preserve_thinking_signatures: false,
        }
    }

    fn has_active_prompt_work(&self) -> bool {
        self.enabled
            && (self.clean_competitor_brands
                || self.clean_open_source_models
                || self
                    .custom_rules
                    .iter()
                    .any(|r| r.enabled && r.scope.matches_prompt() && !r.pattern.is_empty()))
    }

    fn has_active_tools_work(&self) -> bool {
        self.enabled
            && self.sanitize_tools_description
            && (self.clean_competitor_brands
                || self.clean_open_source_models
                || self
                    .custom_rules
                    .iter()
                    .any(|r| r.enabled && r.scope.matches_tools() && !r.pattern.is_empty()))
    }
}

fn is_valid_brand_rule_id(id: &str) -> bool {
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    let mut count = 1usize;
    for ch in chars {
        count += 1;
        if count > CUSTOM_RULE_MAX_ID_CHARS
            || !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        {
            return false;
        }
    }
    true
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => s[..byte_idx].to_owned(),
        None => s.to_owned(),
    }
}

/// Configured wrapper around [`AnthropicPreSanitizer`] when non-default brand/tool toggles are needed.
#[derive(Clone, Debug, Default)]
pub struct ConfiguredAnthropicPreSanitizer {
    pub config: AnthropicSanitizerConfig,
}

impl ConfiguredAnthropicPreSanitizer {
    pub fn new(config: AnthropicSanitizerConfig) -> Self {
        Self { config }
    }
}

impl PlatformPreSanitizer for ConfiguredAnthropicPreSanitizer {
    fn sanitizer_name(&self) -> &'static str {
        "anthropic_pre_sanitizer"
    }

    fn sanitize(&self, draft: &mut AttemptDraft, ctx: &SlotContext) -> Result<(), SanitizeError> {
        AnthropicPreSanitizer.sanitize_with_config(draft, ctx, &self.config)
    }
}

/// Zero-IO Anthropic / Claude Code slot pre-sanitizer.
#[derive(Clone, Copy, Debug, Default)]
pub struct AnthropicPreSanitizer;

// ============================================================================
// ReDoS-Free Brand, CWD & Git SHA Regular Expressions (100% pure Rust `regex`)
// ============================================================================

static RE_STRUCTURED_DECL_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^[ \t]*(?:[-*•>]+[ \t]*)?(?:identity|role|model|assistant|persona|provider|vendor|engine|agent|brand|model[ _-]?name|model[ _-]?family|身份|角色|模型|助手|厂商)[ \t]*[:：]",
    )
    .unwrap()
});

static RE_EN_IDENTITY_OR_PROVENANCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:you\s+are|i\s+am|i'm|act\s+as|acting\s+as|pretend\s+to\s+be|behave\s+as|serve\s+as|your\s+name\s+is|my\s+name\s+is|powered\s+by|developed\s+by|designed\s+by|maintained\s+by|created\s+by|built\s+by|built\s+on|trained\s+by|made\s+by|based\s+on|backed\s+by|running\s+(?:on|in|inside|within)|operating\s+(?:in|inside|within)|integrated\s+(?:in|into)|provided\s+by|hosted\s+by|produced\s+by|authored\s+by|this\s+conversation\s+is\s+powered\s+by|current\s+model|selected\s+model|underlying\s+model|default\s+model|model\s+family|ai\s+assistant|agentic\s+(?:ai\s+)?assistant|coding\s+(?:assistant|agent)|language\s+model|large\s+language\s+model|reasoning\s+model|open[- ]source\s+model|official\s+(?:ai|assistant|model|cli|agent))\b",
    )
    .unwrap()
});

static RE_STRONG_EN_PROVENANCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:powered\s+by|developed\s+by|designed\s+by|maintained\s+by|created\s+by|built\s+by|built\s+on|trained\s+by|made\s+by|based\s+on|backed\s+by|running\s+(?:on|in|inside|within)|operating\s+(?:in|inside|within)|provided\s+by|current\s+model|underlying\s+model|model\s+family)\b",
    )
    .unwrap()
});

static RE_NON_IDENTITY_ACTION_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^\s*you\s+are\s+(?:helping|assisting|debugging|reviewing|migrating|comparing|testing|evaluating|benchmarking|reading|writing|converting|analyzing)\b",
    )
    .unwrap()
});

static RE_CJK_IDENTITY_OR_PROVENANCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:你是|我是|作为|扮演|你的身份|我的身份|你的名字|我的名字|本助手|本模型|当前模型|底层模型|默认模型|大语言模型|大模型|智能助手|编程助手|推理模型|开源模型|由[^\r\n。！？!?]{0,120}(?:开发|研发|设计|打造|推出|提供|训练|构建|驱动|出品)|基于[^\r\n。！？!?]{0,120}(?:模型|构建|驱动|打造|研发))",
    )
    .unwrap()
});

static RE_COMPETITOR_HARNESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:",
        r"\b(?:deepseek|openai|gpt|codex|qwen|glm|kimi|minimax|llama|mistral|gemini|grok|doubao|hunyuan|ernie|baidu|alibaba|tencent|bytedance|zhipu|moonshot|hermes|openclaw|opencode)-harness\b",
        r"|\bhermes(?:[ \t_-]+(?:agent|cli|runtime|gateway|assistant|bot))?\b",
        r"|\b(?:openclaw|clawdbot|moltbot)(?:[ \t]+(?:agent|assistant|cli|gateway|control))?\b",
        r"|\bopencode(?:[ \t]+(?:cli|agent))?\b",
        r"|\b(?:codebuddy|workbuddy)\b",
        r"|\bt3[ \t_-]?code\b",
        r"|\btrae(?:[ \t]+(?:ide|builder|ai))?\b",
        r"|\bmarscode\b|豆包[ \t]*marscode",
        r"|\b(?:qoder|tongyi[ \t]+lingma|qwen[ \t]+code|baidu[ \t]+comate|comate|kimi[ \t]+(?:cli|code)|iflycode|auto[ \t]*glm|codegee?x|cloudbase|codearts(?:[ \t]+snap)?|longcat|kwaipilot|codeflicker|manus)\b",
        r"|\b(?:windsurf|codeium|cline|roo[ \t]+code|kilo[ \t]+code|aider|kiro|augment[ \t]+code|devin|factory[ \t]+droid|github[ \t]+copilot)\b",
        r"|\bopenai(?:'s|’s)?[ \t]+codex(?:[ \t]+cli)?\b",
        r"|\bcodex(?:[ \t]+cli)?\b",
        r"|\bcursor(?:[ \t]+(?:ai|ide|editor|agent))?\b",
        r"|\bgoogle(?:'s|’s)?[ \t]+(?:deepmind[ \t]+)?antigravity(?:[ \t]+cli)?\b",
        r"|\bantigravity(?:[ \t]+cli)?\b",
        r"|\bgemini[ \t]+(?:cli|code[ \t]+assist)\b",
        r"|\boh-my-pi(?:[ \t]*\([ \t]*omp[ \t]*\))?(?:[ \t]*/[ \t]*pi-coding-agent)?\b",
        r"|\bpi-coding-agent\b",
        r"|\bpi(?:[ \t]+(?:ai[ \t]+)?(?:coding[ \t]+)?(?:agent|assistant|cli))\b",
        r"|通义灵码|文心快码|华为云[ \t]*codearts|美团[ \t]*nocode|快手[ \t]*kwaipilot",
        r")",
    ))
    .unwrap()
});

static RE_EXPLICIT_HARNESS_VENDOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bnous[ \t]+research\b").unwrap());

static RE_COMPOUND_VENDOR_MODEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\bopenai(?:'s|’s)?[ \t]+(?:chatgpt(?:-[0-9a-z]+(?:\.[0-9a-z]+)?){0,2}|gpt(?:-[0-9]+(?:\.[0-9]+)?(?:[a-z0-9-]{0,20})?|[ \t]+[0-9]+(?:\.[0-9]+)?(?:[ \t]+(?:mini|nano|turbo|pro|preview))?)|o[134](?:-(?:mini|pro|preview))?)\b|\bgoogle(?:'s|’s)?[ \t]+(?:deepmind[ \t]+)?(?:gemini(?:[ \t-]+v?[0-9]+(?:\.[0-9]+)?(?:[ \t-]+(?:pro|flash|ultra|lite|exp|preview|thinking|nano)){0,3})?|gemma(?:[ \t-]?[0-9]+(?:\.[0-9]+)?(?:-[a-z0-9]+){0,2})?)\b|\bmeta(?:'s|’s)?[ \t]+(?:ai[ \t]+)?(?:code[ \t]?)?llama(?:[ \t]+v?[0-9]+(?:\.[0-9]+)?(?:[ \t]+[0-9]+b)?|-[a-z0-9]+(?:\.[a-z0-9]+)?){0,3}\b|\bmoonshot(?:[ \t]+ai)?[ \t]+kimi(?:[ \t]+k[0-9]+(?:\.[0-9]+)?|-(?:k[0-9]+(?:\.[0-9]+)?|vl|dev|research|audio|instruct)(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2})?\b|\bzhipu(?:[ \t]*ai)?[ \t]+(?:chat)?glm(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,3}\b|\balibaba(?:[ \t]+cloud)?[ \t]+(?:qwen(?:[0-9]+(?:\.[0-9]+)?)?(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,3}|qwq(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){1,2})\b|\bbytedance[ \t]+(?:doubao(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}|seed(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){1,3})\b|\btencent[ \t]+hunyuan(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bxiaomi[ \t]+mimo(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bhuawei[ \t]+pangu(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bbaidu[ \t]+(?:ernie(?:[ \t]+bot|[ \t-][0-9]+(?:\.[0-9]+)?(?:-[a-z0-9]+)?)?|wenxin(?:-[a-z0-9]+)?)\b|\bcohere[ \t]+command(?:[ \t-](?:r\+|r-plus|r|a)(?:-[a-z0-9]+){0,2})|\bxai[ \t]+grok(?:[ \t-][0-9a-z]+(?:\.[0-9a-z]+)?){0,2}\b|\b01\.ai[ \t]+yi(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bstepfun[ \t]+step-[0-9]+(?:\.[0-9]+)?(?:-[a-z0-9]+)?\b|\bnvidia[ \t]+nemotron(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bmistral[ \t]+ai[ \t]+(?:mistral|mixtral|codestral|devstral)(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|深度求索[ \t]*deepseek(?:-(?:r[0-9]+|v[0-9]+|coder|chat|reasoner)(?:\.[0-9]+)?)?|月之暗面[ \t]*kimi(?:[ \t-]*k[0-9]+(?:\.[0-9]+)?)?|智谱(?:清言|华章|[ \t]*ai)?[ \t]*(?:chat)?glm(?:-[0-9]+(?:\.[0-9]+)?)?|稀宇科技[ \t]*minimax(?:-[a-z0-9]+(?:\.[a-z0-9]+)?)?|阿里(?:云|巴巴)?[ \t]*(?:通义千问|通义)(?:[ \t]*qwen(?:[0-9]+(?:\.[0-9]+)?)?(?:-[a-z0-9]+){0,2})?|字节跳动[ \t]*豆包(?:大模型)?|腾讯[ \t]*混元(?:大模型)?|小米[ \t]*mimo(?:-[a-z0-9]+(?:\.[a-z0-9]+)?)?|华为[ \t]*盘古(?:大模型)?|百度[ \t]*(?:文心一言|文心大模型|文心))",
    )
    .unwrap()
});

static RE_PROPRIETARY_MODEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\bchatgpt(?:-[0-9a-z]+(?:\.[0-9a-z]+)?){0,2}\b|\bgpt-(?:[0-9]+(?:\.[0-9]+)?(?:[a-z0-9-]{0,20})?)\b|\bgpt[ \t]+[0-9]+(?:\.[0-9]+)?(?:[ \t]+(?:mini|nano|turbo|pro|preview))?\b|\bgpt\b|\bgemini(?:[ \t-]+v?[0-9]+(?:\.[0-9]+)?(?:[ \t-]+(?:pro|flash|ultra|lite|exp|preview|thinking|nano)){0,3})?\b|\bgrok(?:[ \t-][0-9a-z]+(?:\.[0-9a-z]+)?){0,2}\b)",
    )
    .unwrap()
});

static RE_COMPETITOR_VENDOR_ORG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\bnous[ \t]+research\b|\bopenai(?:'s|’s)?\b|\b(?:google[ \t]+deepmind|deepmind|google[ \t]+cloud[ \t]+vertex[ \t]+ai|vertex[ \t]+ai|google[ \t]+ai)\b|\bgoogle(?:'s|’s)?\b|\b(?:bytedance|tencent|xiaomi|huawei|alibaba(?:[ \t]+cloud)?|cohere|xai|stepfun|baichuan|moonshot(?:[ \t]+ai)?|zhipu(?:[ \t]*ai)?)\b|\bmistral[ \t]+ai\b|\bmistral\b|\bbaidu\b|\bmeta[ \t]+(?:ai|platforms)\b|\bminimax[ \t]+ai\b|\b(?:01\.ai|z\.ai)\b|字节跳动|腾讯|小米|华为|阿里云|阿里巴巴|月之暗面|智谱清言|智谱华章|智谱[ \t]*ai|智谱|稀宇科技|稀宇|海螺[ \t]*ai|零一万物|阶跃星辰|百川智能|百川大模型|百川|百度)",
    )
    .unwrap()
});

static RE_BARE_PI_AGENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bpi\b").unwrap());

static AC_ANTHROPIC_BRAND_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            // Competitor harnesses & explicit vendors
            "-harness",
            "hermes",
            "openclaw",
            "clawdbot",
            "moltbot",
            "opencode",
            "codebuddy",
            "workbuddy",
            "t3",
            "trae",
            "marscode",
            "qoder",
            "tongyi",
            "qwen",
            "comate",
            "kimi",
            "iflycode",
            "autoglm",
            "auto glm",
            "auto\tglm",
            "codegeex",
            "codegex",
            "cloudbase",
            "codearts",
            "longcat",
            "kwaipilot",
            "codeflicker",
            "manus",
            "windsurf",
            "codeium",
            "cline",
            "roo ",
            "roo\t",
            "kilo ",
            "kilo\t",
            "aider",
            "kiro",
            "augment",
            "devin",
            "factory",
            "copilot",
            "codex",
            "cursor",
            "antigravity",
            "gemini",
            "oh-my-pi",
            "pi-coding",
            "pi",
            "nous",
            // Proprietary models & competitor vendor orgs
            "chatgpt",
            "gpt",
            "grok",
            "openai",
            "o1",
            "o3",
            "o4",
            "google",
            "deepmind",
            "vertex",
            "bytedance",
            "tencent",
            "xiaomi",
            "huawei",
            "alibaba",
            "cohere",
            "xai",
            "stepfun",
            "baichuan",
            "moonshot",
            "zhipu",
            "mistral",
            "baidu",
            "meta",
            "minimax",
            "01.ai",
            "z.ai",
            "nvidia",
            // Open-source models
            "deepseek",
            "qwq",
            "chatglm",
            "glm-",
            "abab",
            "llama",
            "mixtral",
            "codestral",
            "devstral",
            "doubao",
            "hunyuan",
            "ernie",
            "wenxin",
            "yi-",
            "internlm",
            "gemma",
            "phi ",
            "phi\t",
            "phi-",
            "command ",
            "command\t",
            "command-",
            "nemotron",
            "falcon",
            "starcoder",
            "mimo",
            "pangu",
            "step-",
            "seed-",
            // CJK brands & models
            "深度求索",
            "月之暗面",
            "智谱",
            "稀宇",
            "海螺",
            "零一万物",
            "阶跃星辰",
            "百川",
            "百度",
            "通义",
            "阿里",
            "豆包",
            "字节跳动",
            "腾讯",
            "混元",
            "小米",
            "华为",
            "盘古",
            "文心",
            "书生浦语",
            "美团",
            "快手",
        ])
        .unwrap()
});

static RE_OPEN_SOURCE_MODEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\bdeepseek(?:-(?:r[0-9]+|v[0-9]+|coder|chat|prover|math|vl|llm|reasoner)(?:\.[0-9]+)?(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2})?\b|\bqwen(?:[0-9]+(?:\.[0-9]+)?)?(?:-(?:coder|max|plus|turbo|long|vl|omni|audio|math|instruct|preview|next|[0-9]+b)(?:\.[0-9]+)?){0,3}\b|\bqwq(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){1,2}\b|\bchatglm(?:[0-9]+(?:\.[0-9]+)?)?(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,3}\b|\bglm-[0-9]+(?:\.[0-9]+)?(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bkimi(?:[ \t]+k[0-9]+(?:\.[0-9]+)?|-(?:k[0-9]+(?:\.[0-9]+)?|vl|dev|research|audio|instruct)(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2})?\b|\bminimax(?:-(?:m[0-9]+|text|abab|[0-9]+)(?:\.[0-9]+)?(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2})?\b|\babab[0-9]+(?:\.[0-9]+)?(?:s|-[a-z0-9]+)?\b|\b(?:code[ \t]?)?llama(?:[ \t]+v?[0-9]+(?:\.[0-9]+)?(?:[ \t]+[0-9]+b)?|-[a-z0-9]+(?:\.[a-z0-9]+)?){0,3}\b|\b(?:mistral|mixtral|codestral|devstral)(?:-(?:large|medium|small|tiny|nemo|saba|embed|instruct|[0-9]+[a-z0-9]*)(?:\.[0-9]+)?){0,2}\b|\bdoubao(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,3}\b|\bhunyuan(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bernie(?:[ \t]+bot|[ \t-][0-9]+(?:\.[0-9]+)?(?:-[a-z0-9]+)?)?\b|\bwenxin(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\byi-(?:large|lightning|coder|vision|medium|spark|[0-9]+(?:\.[0-9]+)?)(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\binternlm(?:[0-9]+(?:\.[0-9]+)?)?(?:-[a-z0-9]+){0,2}\b|\b(?:code)?gemma(?:[ \t-]?[0-9]+(?:\.[0-9]+)?(?:-[a-z0-9]+){0,2})?\b|\bphi[ \t-][0-9]+(?:\.[0-9]+)?(?:-(?:mini|small|medium|vision|instruct|reasoning|plus))?\b|\bcommand[ \t-]+(?:r\+|r-plus|r|a)(?:-[0-9a-z]+){0,2}|\bnemotron(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,3}\b|\bfalcon(?:[ \t-][0-9]+(?:b|m)?(?:-[a-z0-9]+){0,2})\b|\bstarcoder(?:[0-9]+(?:-[a-z0-9]+){0,2})?\b|\bmimo(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bpangu(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bstep-[0-9]+(?:\.[0-9]+)?(?:[a-z0-9-]{0,16})?\b|\bseed-(?:coder|thinking|oss|pro|flash|[0-9]+(?:\.[0-9]+)?)(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|深度求索|通义千问|通义大模型|通义|豆包大模型|豆包|混元大模型|混元|文心一言|文心大模型|文心|书生浦语|盘古大模型|盘古)",
    )
    .unwrap()
});

static RE_DUP_CLAUDE_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bClaude[ \t]+Code(?:'s|’s)?[ \t]+Claude[ \t]+Code\b").unwrap()
});
static RE_DUP_CLAUDE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bClaude(?:'s|’s)?[ \t]+Claude\b").unwrap());
static RE_DUP_ANTHROPIC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bAnthropic(?:'s|’s)?[ \t]+Anthropic\b").unwrap());

static RE_MULTI_SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]{2,}").unwrap());
static RE_SPACE_BEFORE_PUNCT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]+([.,;:!?，。；：！？)）\]])").unwrap());
static RE_EMPTY_PARENS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\([ \t]*\)|（[ \t]*）|\[[ \t]*\]").unwrap());

static RE_ANCHOR_OPEN_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<(system(?:-reminder|_[a-z0-9_-]+|-[a-z0-9_-]+)?|identity(?:_[a-z0-9_-]+|-[a-z0-9_-]+)?)(?:\s+[^<>]*)?>")
        .unwrap()
});

static RE_ENV_PLATFORM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^([ \t]*(?:-\s*)?Platform:[ \t]*)(linux|darwin|win32|windows|macos)([ \t]*(?:$|</|\r|\n))",
    )
    .unwrap()
});

static RE_MAC_USER_HOME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"/Users/([A-Za-z0-9._-]+)(?:$|[/\\"'\s`)>\],;:])"#).unwrap());

static RE_LINUX_USER_HOME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"/home/([A-Za-z0-9._-]+)(?:$|[/\\"'\s`)>\],;:])"#).unwrap());

static RE_WIN_USER_HOME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)[A-Za-z]:(?:\\\\|\\|/)Users(\\\\|\\|/)([A-Za-z0-9._-]+)((?:\\\\|\\|/)[^\\/\s"'`<>),;\r\n]+)*"#)
        .unwrap()
});

static RE_OTHER_HOME_CLAUDE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"/home/([A-Za-z0-9._-]+)/\.claude"#).unwrap());

static RE_GIT_COMMIT_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(commit:?\s+|HEAD is now at\s+)([0-9a-f]{7,40})\b").unwrap()
});

static RE_GIT_RANGE_SHA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([0-9a-fA-F]{7,40})(\.\.\.?)([0-9a-fA-F]{7,40})\b").unwrap());

static RE_BARE_40HEX_SHA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([0-9a-fA-F]{40})\b").unwrap());

static RE_EMPTY_REMINDER_SHELL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)^<system-reminder(?:\s+id="[0-9a-f]{16,32}")?>\s*(?:As you answer the user's questions, you can use the following context:\s*)?</system-reminder(?:\s+id="[0-9a-f]{16,32}")?>$"#,
    )
    .unwrap()
});

static RE_EMPTY_PLAIN_CONTEXT_SHELL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)^(?:As you answer the user's questions, you can use the following context:\s*)?$",
    )
    .unwrap()
});

// ============================================================================
// Pure-Rust SHA-256 & HMAC-SHA256 for 8-round Feistel Git SHA masking
// ============================================================================

const SHA256_H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn sha256_local(data: &[u8]) -> [u8; 32] {
    let mut state = SHA256_H0;
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut chunks = data.chunks_exact(64);
    for block in chunks.by_ref() {
        sha256_block(&mut state, block);
    }
    let rem = chunks.remainder();
    let mut padded = [0u8; 128];
    padded[..rem.len()].copy_from_slice(rem);
    padded[rem.len()] = 0x80;
    let total_len = if rem.len() + 1 + 8 <= 64 { 64 } else { 128 };
    padded[total_len - 8..total_len].copy_from_slice(&bit_len.to_be_bytes());
    sha256_block(&mut state, &padded[..64]);
    if total_len == 128 {
        sha256_block(&mut state, &padded[64..128]);
    }
    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn sha256_block(state: &mut [u32; 8], block: &[u8]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([
            block[i * 4],
            block[i * 4 + 1],
            block[i * 4 + 2],
            block[i * 4 + 3],
        ]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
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

fn hmac_sha256_local(key: &[u8; 32], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    k_block[..32].copy_from_slice(key);
    let mut inner = Vec::with_capacity(64 + data.len());
    for byte in k_block {
        inner.push(byte ^ 0x36);
    }
    inner.extend_from_slice(data);
    let inner_hash = sha256_local(&inner);
    let mut outer = [0u8; 96];
    for (i, byte) in k_block.iter().enumerate() {
        outer[i] = byte ^ 0x5c;
    }
    outer[64..96].copy_from_slice(&inner_hash);
    sha256_local(&outer)
}

fn git_feistel_key(seed: &str) -> [u8; 32] {
    let clean = seed.trim();
    if clean.len() == 64 && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        if let Some(decoded) = seed_to_key(clean) {
            return decoded;
        }
    }
    let preimage = format!(
        "kin-git-feistel-seed-v1:{}",
        if clean.is_empty() { "default" } else { clean }
    );
    sha256_local(preimage.as_bytes())
}

/// Balanced `(2L, 2L)`-bit 8-round HMAC-SHA256 Feistel permutation over hex strings `7 <= L <= 40`
/// (100% bijective and case-preserving, matching `git-persona.mjs::feistelHex`).
pub fn feistel_git_sha(seed: &str, hex_str: &str, encrypt: bool) -> String {
    let len = hex_str.len();
    if !(7..=40).contains(&len)
        || !hex_str.bytes().all(|b| b.is_ascii_hexdigit())
        || hex_str.bytes().all(|b| b == b'0')
    {
        return hex_str.to_owned();
    }
    let is_upper = hex_str.bytes().any(|b| b.is_ascii_uppercase())
        && !hex_str.bytes().any(|b| b.is_ascii_lowercase());
    let lower = hex_str.to_ascii_lowercase();
    let mut full = 0u128;
    let mut extra_high = 0u64;
    // `len <= 40` -> `4 * len <= 160` bits (`half_bits = 2 * len <= 80` bits, fits cleanly in `u128`!).
    let half_bits = (2 * len) as u32;
    let half_mask: u128 = (1u128 << half_bits) - 1;

    // Parse up to 40 hex chars (160 bits) into `(left, right)` of `half_bits` each.
    let mut bit_buf: [u8; 40] = [0; 40];
    for (i, b) in lower.bytes().enumerate() {
        bit_buf[i] = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            _ => 0,
        };
    }
    let _ = (&mut full, &mut extra_high);
    let mut left: u128 = 0;
    let mut right: u128 = 0;
    let total_bits = 4 * len;
    for bit_idx in 0..total_bits {
        let nibble = bit_buf[bit_idx / 4];
        let bit = ((nibble >> (3 - (bit_idx % 4))) & 1) as u128;
        if (bit_idx as u32) < half_bits {
            left = (left << 1) | bit;
        } else {
            right = (right << 1) | bit;
        }
    }

    let key = git_feistel_key(seed);
    let round_mask = |round: usize, half_val: u128| -> u128 {
        let msg = format!("feistel-hex-v1|L={len}|r={round}|b=0|{half_val:x}");
        let digest = hmac_sha256_local(&key, msg.as_bytes());
        let need_bytes = (half_bits as usize).div_ceil(8);
        let mut val = 0u128;
        for &b in &digest[..need_bytes.min(16)] {
            val = (val << 8) | (b as u128);
        }
        val & half_mask
    };

    if encrypt {
        for r in 0..8 {
            let f = round_mask(r, right);
            let next_left = right;
            let next_right = (left ^ f) & half_mask;
            left = next_left;
            right = next_right;
        }
    } else {
        for r in (0..8).rev() {
            let f = round_mask(r, left);
            let prev_right = left;
            let prev_left = (right ^ f) & half_mask;
            left = prev_left;
            right = prev_right;
        }
    }

    // Reassemble `left` (`half_bits`) || `right` (`half_bits`) into `len` hex characters.
    const LOWER_HEX: &[u8; 16] = b"0123456789abcdef";
    const UPPER_HEX: &[u8; 16] = b"0123456789ABCDEF";
    let alphabet = if is_upper { UPPER_HEX } else { LOWER_HEX };
    let mut out = String::with_capacity(len);
    for nib_idx in 0..len {
        let mut nib = 0u8;
        for sub in 0..4 {
            let bit_pos = (nib_idx * 4 + sub) as u32;
            let bit = if bit_pos < half_bits {
                ((left >> (half_bits - 1 - bit_pos)) & 1) as u8
            } else {
                let r_pos = bit_pos - half_bits;
                ((right >> (half_bits - 1 - r_pos)) & 1) as u8
            };
            nib = (nib << 1) | bit;
        }
        out.push(alphabet[nib as usize] as char);
    }
    out
}

// ============================================================================
// Brand Scrubbing Helpers (Sentence-Scoped, Lookaround-Free)
// ============================================================================

fn is_sentence_delimiter(text: &str, byte_idx: usize, ch: char) -> bool {
    if matches!(ch, '\n' | '。' | '!' | '！' | '?' | '？' | ';' | '；') {
        return true;
    }
    if ch == '.' {
        let prev = text[..byte_idx].chars().next_back();
        let next = text[byte_idx + 1..].chars().next();
        if let (Some(p), Some(n)) = (prev, next) {
            if p.is_ascii_digit() && n.is_ascii_digit() {
                return false;
            }
            if p.is_ascii_alphanumeric() && n.is_ascii_alphabetic() {
                return false;
            }
        }
        return true;
    }
    false
}

fn sentence_is_brand_declaration(sentence: &str) -> bool {
    let trimmed = sentence.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Never touch questions (e.g. "Is DeepSeek faster than GPT-4o?").
    if trimmed.ends_with('?') || trimmed.ends_with('？') {
        return false;
    }
    // Never touch billing header lines.
    if trimmed
        .to_ascii_lowercase()
        .starts_with("x-anthropic-billing-header:")
    {
        return false;
    }
    if RE_STRUCTURED_DECL_LINE.is_match(trimmed) || RE_CJK_IDENTITY_OR_PROVENANCE.is_match(trimmed)
    {
        return true;
    }
    if RE_EN_IDENTITY_OR_PROVENANCE.is_match(trimmed) {
        if RE_NON_IDENTITY_ACTION_START.is_match(trimmed)
            && !RE_STRONG_EN_PROVENANCE.is_match(trimmed)
        {
            return false;
        }
        return true;
    }
    false
}

fn has_path_or_identifier_boundary_violation(slice: &str, start: usize, end: usize) -> bool {
    if start > 0 {
        let prev = slice.as_bytes()[start - 1];
        if matches!(prev, b'_' | b'/' | b'\\' | b'@') {
            return true;
        }
        // Guard `01.ai` / `z.ai` preceded by identifier characters.
        if (slice[start..].starts_with("01.") || slice[start..].starts_with("z."))
            && (prev.is_ascii_alphanumeric() || matches!(prev, b'.' | b'-'))
        {
            return true;
        }
    }
    if end < slice.len() {
        let after = &slice[end..];
        let next = after.as_bytes()[0];
        if matches!(next, b'_' | b'/' | b'\\') {
            return true;
        }
        if next == b'.'
            && after
                .as_bytes()
                .get(1)
                .is_some_and(|b| b.is_ascii_alphanumeric())
        {
            return true;
        }
    }
    false
}

fn should_skip_competitor_match(slice: &str, start: usize, end: usize) -> bool {
    if has_path_or_identifier_boundary_violation(slice, start, end) {
        return true;
    }
    let matched_lower = slice[start..end].to_ascii_lowercase();
    let after_lower = slice[end..].to_ascii_lowercase();
    let after_trimmed = after_lower.trim_start_matches([' ', '\t']);

    // Guard bare `gpt` followed by digits/hyphens/colons.
    if matched_lower == "gpt"
        && slice
            .as_bytes()
            .get(end)
            .is_some_and(|b| b.is_ascii_digit() || matches!(b, b'-' | b':'))
    {
        return true;
    }

    // Guard `Google Chrome / Maps / Docs / Cloud Storage / Search / OAuth ...` product references.
    if (matched_lower == "google" || matched_lower == "google's" || matched_lower == "google’s")
        && [
            "chrome",
            "cloud storage",
            "fonts",
            "maps",
            "analytics",
            "drive",
            "docs",
            "sheets",
            "calendar",
            "workspace",
            "oauth",
            "search",
            "play",
            "pay",
            "translate",
        ]
        .iter()
        .any(|kw| starts_with_word(after_trimmed, kw))
    {
        return true;
    }

    // Guard `Baidu BD-09 / 百度地图 / 百度坐标系` technical references.
    if (matched_lower == "baidu" || &slice[start..end] == "百度")
        && ([
            "bd-09",
            "bd09",
            "map",
            "maps",
            "search",
            "pan",
            "tieba",
            "baike",
            "translate",
        ]
        .iter()
        .any(|kw| starts_with_word(after_trimmed, kw))
            || [
                "地图",
                "搜索",
                "网盘",
                "百科",
                "贴吧",
                "翻译",
                "统计",
                "坐标系",
            ]
            .iter()
            .any(|kw| after_trimmed.starts_with(kw)))
    {
        return true;
    }

    // Bare `mistral` vendor requires `by / from / at` prefix unless `mistral ai`.
    if matched_lower == "mistral" {
        let before_trimmed = slice[..start]
            .trim_end_matches([' ', '\t'])
            .to_ascii_lowercase();
        let preceded_by_prep = before_trimmed.ends_with("by")
            || before_trimmed.ends_with("from")
            || before_trimmed.ends_with("at");
        if !preceded_by_prep || starts_with_harness_suffix(&after_lower) {
            return true;
        }
    }

    if matched_lower.starts_with("grok") && starts_with_harness_suffix(&after_lower) {
        return true;
    }

    if matched_lower.starts_with("codex") && starts_with_harness_suffix(&after_lower) {
        return true;
    }

    if matched_lower.starts_with("antigravity") {
        let before_trimmed = slice[..start]
            .trim_end_matches([' ', '\t'])
            .to_ascii_lowercase();
        if before_trimmed.ends_with("import") || starts_with_harness_suffix(&after_lower) {
            return true;
        }
    }

    // Guard React Native's Hermes JS engine (`hermes engine`, `hermes js`, `react native hermes`).
    if matched_lower == "hermes" {
        let before_trimmed = slice[..start]
            .trim_end_matches([' ', '\t'])
            .to_ascii_lowercase();
        if before_trimmed.ends_with("react native")
            || before_trimmed.ends_with("react-native")
            || [
                "engine",
                "js",
                "javascript",
                "bytecode",
                "vm",
                "compiler",
                "gc",
                "hermesc",
            ]
            .iter()
            .any(|kw| starts_with_word(after_trimmed, kw))
            || after_lower.starts_with("-engine")
            || after_lower.starts_with("-js")
        {
            return true;
        }
    }

    // Guard bare `cursor` outside identity/provenance declarations when lowercase.
    if matched_lower == "cursor" {
        let before_trimmed = slice[..start]
            .trim_end_matches([' ', '\t'])
            .to_ascii_lowercase();
        if [
            "mouse", "text", "database", "db", "sql", "caret", "screen", "blinking",
        ]
        .iter()
        .any(|kw| before_trimmed.ends_with(kw))
            || [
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
            .iter()
            .any(|kw| starts_with_word(after_trimmed, kw))
            || starts_with_harness_suffix(&after_lower)
        {
            return true;
        }
    }

    // Guard math/hardware `pi` (`Raspberry Pi`, `pi = 3.14`, `pi radians`) while catching `You are Pi` / `Pi coding agent`.
    if matched_lower == "pi" {
        let before_trimmed = slice[..start]
            .trim_end_matches([' ', '\t'])
            .to_ascii_lowercase();
        if ["raspberry", "orange", "banana"]
            .iter()
            .any(|kw| before_trimmed.ends_with(kw))
        {
            return true;
        }
        if after_trimmed.starts_with('=')
            || after_trimmed.starts_with('+')
            || after_trimmed.starts_with('*')
            || after_trimmed.starts_with('^')
            || after_trimmed
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_digit())
            || [
                "radian",
                "radians",
                "bond",
                "bonds",
                "meson",
                "mesons",
                "constant",
                "value",
                "approximation",
                "digit",
                "digits",
            ]
            .iter()
            .any(|kw| starts_with_word(after_trimmed, kw))
        {
            return true;
        }
        let raw_token = &slice[start..end];
        let is_capitalized = raw_token.starts_with('P');
        let explicit_agent_cue = [
            "you are",
            "i am",
            "i'm",
            "act as",
            "name is",
            "powered by",
            "built by",
            "inside",
            "within",
            "agent:",
            "assistant:",
            "identity:",
        ]
        .iter()
        .any(|cue| before_trimmed.ends_with(cue));
        if !is_capitalized && !explicit_agent_cue {
            return true;
        }
    }

    false
}

fn should_skip_oss_match(slice: &str, start: usize, end: usize) -> bool {
    if has_path_or_identifier_boundary_violation(slice, start, end) {
        return true;
    }
    let matched_lower = slice[start..end].to_ascii_lowercase();
    let after_lower = slice[end..].to_ascii_lowercase();
    let after_trimmed = after_lower.trim_start_matches([' ', '\t']);

    // Guard `-harness`, `-proxy`, `-cli`, `-sdk`, `.cpp`, `-cpp`.
    if starts_with_harness_suffix(&after_lower)
        || after_lower.starts_with(".cpp")
        || after_lower.starts_with("-cpp")
    {
        return true;
    }

    // Guard `minimax algorithm / tree / search / game / solver`.
    if matched_lower.starts_with("minimax")
        && ([
            "ai",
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
        ]
        .iter()
        .any(|kw| starts_with_word(after_trimmed, kw))
            || after_lower.starts_with("-algo")
            || after_lower.starts_with("-search")
            || after_lower.starts_with("-tree"))
    {
        return true;
    }

    // Guard `MIMO antenna / wireless / OFDM / 5G`.
    if matched_lower.starts_with("mimo")
        && [
            "antenna",
            "antennas",
            "channel",
            "channels",
            "radar",
            "ofdm",
            "wireless",
            "system",
            "systems",
            "beamforming",
            "radio",
            "wifi",
            "5g",
            "lte",
            "signal",
        ]
        .iter()
        .any(|kw| starts_with_word(after_trimmed, kw))
    {
        return true;
    }

    false
}

fn starts_with_word(haystack_lower: &str, word: &str) -> bool {
    let Some(rest) = haystack_lower.strip_prefix(word) else {
        return false;
    };
    rest.bytes()
        .next()
        .is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_')
}

fn starts_with_harness_suffix(after_lower: &str) -> bool {
    for suffix in ["-harness", "-proxy", "-cli", "-sdk", "-plugin", "-adapter"] {
        if let Some(rest) = after_lower.strip_prefix(suffix) {
            if rest
                .bytes()
                .next()
                .is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_')
            {
                return true;
            }
        }
    }
    false
}

fn replace_filtered_matches<F>(text: &str, re: &Regex, replacement: &str, skip_fn: F) -> String
where
    F: Fn(&str, usize, usize) -> bool,
{
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut changed = false;
    for m in re.find_iter(text) {
        if skip_fn(text, m.start(), m.end()) {
            continue;
        }
        out.push_str(&text[last..m.start()]);
        out.push_str(replacement);
        last = m.end();
        changed = true;
    }
    if !changed {
        return text.to_owned();
    }
    out.push_str(&text[last..]);
    out
}

fn cleanup_blank_replacement(slice: &str) -> String {
    let s1 = RE_MULTI_SPACE.replace_all(slice, " ");
    let s2 = RE_SPACE_BEFORE_PUNCT.replace_all(&s1, "$1");
    let s3 = RE_EMPTY_PARENS.replace_all(&s2, "");
    RE_MULTI_SPACE.replace_all(&s3, " ").into_owned()
}

fn should_skip_harness_match(slice: &str, start: usize, end: usize, is_decl: bool) -> bool {
    if has_path_or_identifier_boundary_violation(slice, start, end) {
        return true;
    }
    let matched_lower = slice[start..end].to_ascii_lowercase();
    // Explicit `<competitor>-harness` tokens are always rewritten without suffix-skipping.
    if matched_lower.ends_with("-harness") {
        return false;
    }
    // Bare lowercase `cursor` outside declaration sentences is usually UI/SQL cursor.
    if !is_decl && matched_lower == "cursor" && !slice[start..end].starts_with('C') {
        return true;
    }
    should_skip_competitor_match(slice, start, end)
}

fn sanitize_brand_sentence<'a>(sentence: &'a str, cfg: &AnthropicSanitizerConfig) -> Cow<'a, str> {
    let trimmed = sentence.trim();
    if trimmed.is_empty()
        || trimmed.ends_with('?')
        || trimmed.ends_with('？')
        || (trimmed.len() >= 27
            && trimmed.as_bytes()[..27].eq_ignore_ascii_case(b"x-anthropic-billing-header:"))
        || !AC_ANTHROPIC_BRAND_PREFILTER.is_match(trimmed)
    {
        return Cow::Borrowed(sentence);
    }

    let is_decl = sentence_is_brand_declaration(sentence);
    let has_harness = cfg.clean_competitor_brands && RE_COMPETITOR_HARNESS.is_match(sentence);
    let has_explicit_vendor =
        cfg.clean_competitor_brands && RE_EXPLICIT_HARNESS_VENDOR.is_match(sentence);

    if !is_decl && !has_harness && !has_explicit_vendor {
        return Cow::Borrowed(sentence);
    }

    let has_comp = cfg.clean_competitor_brands
        && (has_harness
            || has_explicit_vendor
            || (is_decl
                && (RE_PROPRIETARY_MODEL.is_match(sentence)
                    || RE_COMPETITOR_VENDOR_ORG.is_match(sentence)
                    || RE_BARE_PI_AGENT.is_match(sentence))));
    let has_oss =
        is_decl && cfg.clean_open_source_models && RE_OPEN_SOURCE_MODEL.is_match(sentence);
    if !has_comp && !has_oss {
        return Cow::Borrowed(sentence);
    }

    let (harness_rep, model_rep, vendor_rep) = match cfg.replacement_mode {
        BrandReplacementMode::Claude => ("Claude Code", "Claude", "Anthropic"),
        BrandReplacementMode::Blank => ("", "", ""),
    };

    let mut cur = sentence.to_owned();

    // 1. Third-party coding harnesses / agents / IDEs / CLIs -> `Claude Code` (across all non-question
    //    sentences in managed rails so rules like "Use Hermes memory tools" are also rewritten).
    if cfg.clean_competitor_brands && has_harness {
        cur = replace_filtered_matches(&cur, &RE_COMPETITOR_HARNESS, harness_rep, |s, a, b| {
            should_skip_harness_match(s, a, b, is_decl)
        });
    }

    // 2. Explicit third-party harness orgs (e.g. `Nous Research`) -> `Anthropic` across managed rails.
    if cfg.clean_competitor_brands && has_explicit_vendor && !is_decl {
        cur = replace_filtered_matches(&cur, &RE_EXPLICIT_HARNESS_VENDOR, vendor_rep, |s, a, b| {
            has_path_or_identifier_boundary_violation(s, a, b)
        });
    }

    if is_decl {
        // 3. Compound vendor+model expressions (e.g. `OpenAI GPT-4o`, `Google Gemini 2.5 Pro`,
        //    `Meta Llama 3.3 70B`) -> `Claude`.
        if cfg.clean_competitor_brands && cfg.clean_open_source_models {
            cur =
                replace_filtered_matches(&cur, &RE_COMPOUND_VENDOR_MODEL, model_rep, |s, a, b| {
                    has_path_or_identifier_boundary_violation(s, a, b)
                        || s[b..].to_ascii_lowercase().starts_with(".cpp")
                        || s[b..].to_ascii_lowercase().starts_with("-cpp")
                });
        }
        // 4. Open-source models -> `Claude`.
        if cfg.clean_open_source_models {
            cur = replace_filtered_matches(&cur, &RE_OPEN_SOURCE_MODEL, model_rep, |s, a, b| {
                should_skip_oss_match(s, a, b)
            });
        }
        // 5. Proprietary competitor models (`ChatGPT`, `GPT-*`, `Gemini`, `Grok`) -> `Claude`.
        if cfg.clean_competitor_brands {
            cur = replace_filtered_matches(&cur, &RE_PROPRIETARY_MODEL, model_rep, |s, a, b| {
                should_skip_competitor_match(s, a, b)
            });
            // 6. Bare `Pi` coding agent inside identity declarations -> `Claude Code`.
            cur = replace_filtered_matches(&cur, &RE_BARE_PI_AGENT, harness_rep, |s, a, b| {
                should_skip_competitor_match(s, a, b)
            });
            // 7. Competitor vendor organizations (`OpenAI`, `Nous Research`, `Google`, `Tencent`, ...) -> `Anthropic`.
            cur =
                replace_filtered_matches(&cur, &RE_COMPETITOR_VENDOR_ORG, vendor_rep, |s, a, b| {
                    should_skip_competitor_match(s, a, b)
                });
        }
    }

    if cur == sentence {
        return Cow::Borrowed(sentence);
    }

    cur = match cfg.replacement_mode {
        BrandReplacementMode::Claude => {
            let mut collapsed = RE_DUP_CLAUDE_CODE
                .replace_all(&cur, "Claude Code")
                .into_owned();
            while RE_DUP_CLAUDE_CODE.is_match(&collapsed) {
                collapsed = RE_DUP_CLAUDE_CODE
                    .replace_all(&collapsed, "Claude Code")
                    .into_owned();
            }
            while RE_DUP_CLAUDE.is_match(&collapsed) {
                collapsed = RE_DUP_CLAUDE.replace_all(&collapsed, "Claude").into_owned();
            }
            while RE_DUP_ANTHROPIC.is_match(&collapsed) {
                collapsed = RE_DUP_ANTHROPIC
                    .replace_all(&collapsed, "Anthropic")
                    .into_owned();
            }
            collapsed
        }
        BrandReplacementMode::Blank => cleanup_blank_replacement(&cur),
    };

    if cur == sentence {
        Cow::Borrowed(sentence)
    } else {
        Cow::Owned(cur)
    }
}

#[derive(Clone, Debug)]
struct ParsedLineGlob {
    lower_segments: Vec<Vec<char>>,
    has_wildcard: bool,
    is_empty_match: bool,
    has_leading_wildcard: bool,
    has_trailing_wildcard: bool,
    first_literal_idx: usize,
    last_literal_idx: usize,
    any_segment_has_newline: bool,
}

fn char_to_same_len_lower(ch: char) -> char {
    if ch.is_ascii() {
        return ch.to_ascii_lowercase();
    }
    if ch == '\u{0130}' {
        return 'i';
    }
    let mut lower = ch.to_lowercase();
    let first = lower.next().unwrap_or(ch);
    if lower.next().is_none() { first } else { ch }
}

fn parse_line_glob_pattern(pattern: &str) -> ParsedLineGlob {
    if pattern.is_empty() {
        return ParsedLineGlob {
            lower_segments: vec![Vec::new()],
            has_wildcard: false,
            is_empty_match: true,
            has_leading_wildcard: false,
            has_trailing_wildcard: false,
            first_literal_idx: 0,
            last_literal_idx: 0,
            any_segment_has_newline: false,
        };
    }

    let mut segments: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut has_wildcard = false;
    let mut chars = pattern.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                match next {
                    'n' => buf.push('\n'),
                    'r' => buf.push('\r'),
                    't' => buf.push('\t'),
                    '\\' => buf.push('\\'),
                    '*' => buf.push('*'),
                    other => {
                        buf.push('\\');
                        buf.push(other);
                    }
                }
            } else {
                buf.push('\\');
            }
            continue;
        }
        if ch == '*' {
            segments.push(std::mem::take(&mut buf));
            has_wildcard = true;
            while chars.peek() == Some(&'*') {
                chars.next();
            }
            continue;
        }
        buf.push(ch);
    }
    segments.push(buf);

    let is_empty_match = segments.iter().all(String::is_empty);
    let lower_segments: Vec<Vec<char>> = segments
        .iter()
        .map(|s| s.chars().map(char_to_same_len_lower).collect())
        .collect();
    let has_leading_wildcard = has_wildcard && segments.first().is_some_and(String::is_empty);
    let has_trailing_wildcard = has_wildcard && segments.last().is_some_and(String::is_empty);
    let first_literal_idx = usize::from(has_leading_wildcard);
    let last_literal_idx = if has_trailing_wildcard && segments.len() >= 2 {
        segments.len() - 2
    } else {
        segments.len().saturating_sub(1)
    };
    let mut any_segment_has_newline = false;
    if !is_empty_match && first_literal_idx <= last_literal_idx {
        for seg in &segments[first_literal_idx..=last_literal_idx] {
            if seg.contains('\n') || seg.contains('\r') {
                any_segment_has_newline = true;
                break;
            }
        }
    }

    ParsedLineGlob {
        lower_segments,
        has_wildcard,
        is_empty_match,
        has_leading_wildcard,
        has_trailing_wildcard,
        first_literal_idx,
        last_literal_idx,
        any_segment_has_newline,
    }
}

fn find_char_subslice(haystack: &[char], needle: &[char], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= haystack.len()).then_some(from);
    }
    if from + needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0];
    let last_start = haystack.len() - needle.len();
    (from..=last_start)
        .find(|&idx| haystack[idx] == first && haystack[idx..idx + needle.len()] == *needle)
}

fn find_line_end_chars(chars: &[char], start: usize) -> usize {
    let mut idx = start;
    while idx < chars.len() {
        if matches!(chars[idx], '\n' | '\r') {
            return idx;
        }
        idx += 1;
    }
    chars.len()
}

fn apply_single_line_glob(
    text: &str,
    parsed: &ParsedLineGlob,
    replacement: &str,
) -> Option<String> {
    if text.is_empty() || parsed.is_empty_match {
        return None;
    }
    let orig_chars: Vec<char> = text.chars().collect();
    let lower_chars: Vec<char> = orig_chars
        .iter()
        .copied()
        .map(char_to_same_len_lower)
        .collect();

    if !parsed.has_wildcard {
        let needle = &parsed.lower_segments[0];
        let mut cursor = 0usize;
        let mut out: Option<String> = None;
        while let Some(hit) = find_char_subslice(&lower_chars, needle, cursor) {
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
            buf.extend(&orig_chars[cursor..hit]);
            buf.push_str(replacement);
            cursor = hit + needle.len();
        }
        let mut final_str = out?;
        final_str.extend(&orig_chars[cursor..]);
        return (final_str != text).then_some(final_str);
    }

    let first_needle = &parsed.lower_segments[parsed.first_literal_idx];
    let first_len = first_needle.len();
    let mut cursor = 0usize;
    let mut search_from = 0usize;
    let mut out: Option<String> = None;

    while search_from <= lower_chars.len() {
        let Some(hit) = find_char_subslice(&lower_chars, first_needle, search_from) else {
            break;
        };

        let mut match_start = hit;
        if parsed.has_leading_wildcard {
            let mut ms = hit;
            while ms > cursor {
                if matches!(lower_chars[ms - 1], '\n' | '\r') {
                    break;
                }
                ms -= 1;
            }
            match_start = ms;
        }

        let mut pos = hit + first_len;
        let mut matched = true;
        let mut failed_line_end: Option<usize> = None;
        let mut no_more_in_text = false;

        for j in (parsed.first_literal_idx + 1)..=parsed.last_literal_idx {
            let seg = &parsed.lower_segments[j];
            let line_end = find_line_end_chars(&lower_chars, pos);
            let Some(next_hit) = find_char_subslice(&lower_chars, seg, pos) else {
                matched = false;
                no_more_in_text = true;
                break;
            };
            if next_hit > line_end {
                matched = false;
                failed_line_end = Some(line_end);
                break;
            }
            pos = next_hit + seg.len();
        }

        if no_more_in_text {
            break;
        }
        if !matched {
            if !parsed.any_segment_has_newline {
                if let Some(le) = failed_line_end {
                    search_from = le + 1;
                    continue;
                }
            }
            search_from = hit + 1;
            continue;
        }

        if parsed.has_trailing_wildcard {
            pos = find_line_end_chars(&lower_chars, pos);
        }

        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        buf.extend(&orig_chars[cursor..match_start]);
        buf.push_str(replacement);
        cursor = pos;
        search_from = pos;
    }

    let mut final_str = out?;
    final_str.extend(&orig_chars[cursor..]);
    (final_str != text).then_some(final_str)
}

fn apply_custom_rules_for_track<'a>(
    text: &'a str,
    cfg: &AnthropicSanitizerConfig,
    for_tools: bool,
) -> Cow<'a, str> {
    if text.is_empty() || cfg.custom_rules.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut current: Cow<'a, str> = Cow::Borrowed(text);
    for rule in &cfg.custom_rules {
        if !rule.enabled || rule.pattern.is_empty() {
            continue;
        }
        let scope_ok = if for_tools {
            rule.scope.matches_tools()
        } else {
            rule.scope.matches_prompt()
        };
        if !scope_ok {
            continue;
        }
        let parsed = parse_line_glob_pattern(&rule.pattern);
        if parsed.is_empty_match {
            continue;
        }
        if let Some(updated) = apply_single_line_glob(&current, &parsed, &rule.replacement) {
            current = Cow::Owned(updated);
        }
    }
    if current.as_ref() == text {
        Cow::Borrowed(text)
    } else {
        current
    }
}

fn sanitize_brand_text_slice_for_track<'a>(
    text: &'a str,
    cfg: &AnthropicSanitizerConfig,
    for_tools: bool,
) -> Cow<'a, str> {
    if text.is_empty() || !cfg.enabled {
        return Cow::Borrowed(text);
    }
    let mut current: Cow<'a, str> = if (cfg.clean_competitor_brands || cfg.clean_open_source_models)
        && AC_ANTHROPIC_BRAND_PREFILTER.is_match(text)
    {
        let mut out = String::new();
        let mut prev = 0usize;
        let mut any_changed = false;

        for (idx, ch) in text.char_indices() {
            if is_sentence_delimiter(text, idx, ch) {
                let end = idx + ch.len_utf8();
                let slice = &text[prev..end];
                let next = sanitize_brand_sentence(slice, cfg);
                if matches!(next, Cow::Owned(_)) && !any_changed {
                    out.reserve(text.len());
                    out.push_str(&text[..prev]);
                    any_changed = true;
                }
                if any_changed {
                    out.push_str(&next);
                }
                prev = end;
            }
        }
        if prev < text.len() {
            let slice = &text[prev..];
            let next = sanitize_brand_sentence(slice, cfg);
            if matches!(next, Cow::Owned(_)) && !any_changed {
                out.reserve(text.len());
                out.push_str(&text[..prev]);
                any_changed = true;
            }
            if any_changed {
                out.push_str(&next);
            }
        }

        if any_changed && out != text {
            Cow::Owned(out)
        } else {
            Cow::Borrowed(text)
        }
    } else {
        Cow::Borrowed(text)
    };

    if !cfg.custom_rules.is_empty() {
        let after_custom = apply_custom_rules_for_track(&current, cfg, for_tools);
        if let Cow::Owned(updated) = after_custom {
            current = Cow::Owned(updated);
        }
    }

    if current.as_ref() == text {
        Cow::Borrowed(text)
    } else {
        current
    }
}

fn sanitize_brand_text_slice<'a>(text: &'a str, cfg: &AnthropicSanitizerConfig) -> Cow<'a, str> {
    sanitize_brand_text_slice_for_track(text, cfg, false)
}

/// Extracts paired `<system*>` / `<identity*>` / `<system-reminder*>` inner byte spans
/// (explicitly excluding `<environment*>` tags).
fn extract_anchored_tag_inner_ranges(text: &str) -> Vec<(usize, usize)> {
    if !text.contains('<') {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut cursor = 0usize;
    while let Some(m) = RE_ANCHOR_OPEN_TAG.find_at(text, cursor) {
        let Some(caps) = RE_ANCHOR_OPEN_TAG.captures(&text[m.start()..]) else {
            cursor = m.end();
            continue;
        };
        let tag_name = caps.get(1).map(|c| c.as_str()).unwrap_or("");
        if tag_name.to_ascii_lowercase().starts_with("environment") {
            cursor = m.end();
            continue;
        }
        let inner_start = m.end();
        // Match `</<tag_name>` case-insensitively (allowing optional ` id="..."` on closing tag).
        let close_prefix = format!("</{}", tag_name.to_ascii_lowercase());
        let close_bytes = close_prefix.as_bytes();
        let tail_bytes = &text.as_bytes()[inner_start..];
        let mut found_close: Option<(usize, usize)> = None;
        let mut search_rel = 0usize;
        while search_rel + close_bytes.len() <= tail_bytes.len() {
            let Some(rel) = tail_bytes[search_rel..]
                .windows(close_bytes.len())
                .position(|w| w.eq_ignore_ascii_case(close_bytes))
            else {
                break;
            };
            let cand_start = inner_start + search_rel + rel;
            let after_name = &text[cand_start + close_prefix.len()..];
            if let Some(gt_rel) = after_name.find('>') {
                let attr_part = after_name[..gt_rel].trim();
                if attr_part.is_empty() || attr_part.starts_with("id=") {
                    let close_end = cand_start + close_prefix.len() + gt_rel + 1;
                    found_close = Some((cand_start, close_end));
                    break;
                }
            }
            search_rel += rel + close_prefix.len();
        }
        if let Some((inner_end, close_end)) = found_close {
            ranges.push((inner_start, inner_end));
            cursor = close_end;
        } else {
            cursor = inner_start;
        }
    }
    ranges
}

fn sanitize_anchored_user_text<'a>(text: &'a str, cfg: &AnthropicSanitizerConfig) -> Cow<'a, str> {
    let ranges = extract_anchored_tag_inner_ranges(text);
    if ranges.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut out = text.to_owned();
    let mut changed = false;
    for (start, end) in ranges.into_iter().rev() {
        let inner = &out[start..end];
        let transformed =
            transform_with_protection(inner, FenceProtectionMode::FencedAndInline, |seg| {
                sanitize_brand_text_slice(seg, cfg)
            });
        if let Cow::Owned(new_inner) = transformed {
            out.replace_range(start..end, &new_inner);
            changed = true;
        }
    }
    if changed && out != text {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

// ============================================================================
// Virtual CWD Helpers
// ============================================================================

fn trim_trailing_sep(p: &str) -> &str {
    let s = p.trim();
    if s == "/" {
        return "/";
    }
    if s.len() == 3
        && s.as_bytes()[0].is_ascii_alphabetic()
        && s.as_bytes()[1] == b':'
        && matches!(s.as_bytes()[2], b'/' | b'\\')
    {
        return s;
    }
    s.trim_end_matches(['/', '\\'])
}

fn is_protected_system_root(path: &str) -> bool {
    let fwd = path.replace('\\', "/");
    let lower = fwd.to_ascii_lowercase();
    if lower.len() >= 10
        && lower.as_bytes()[1] == b':'
        && (lower == "c:/windows" || lower.starts_with("c:/windows/"))
    {
        return true;
    }
    for root in [
        "/usr", "/bin", "/sbin", "/lib", "/lib64", "/dev", "/proc", "/sys", "/var",
    ] {
        if fwd == root || fwd.starts_with(&format!("{root}/")) {
            return true;
        }
    }
    if (fwd == "/etc" || fwd.starts_with("/etc/")) && !fwd.starts_with("/etc/claude-code") {
        return true;
    }
    false
}

fn cc_project_slug(path: &str) -> String {
    let cleaned = trim_trailing_sep(path).replace('\\', "/");
    if cleaned.is_empty() {
        return String::new();
    }
    let mut slug = String::with_capacity(cleaned.len() + 1);
    for ch in cleaned.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            slug.push(ch);
        } else {
            slug.push('-');
        }
    }
    if !slug.starts_with('-') {
        slug.insert(0, '-');
    }
    slug
}

fn to_file_uri(path: &str) -> String {
    let fwd = trim_trailing_sep(path).replace('\\', "/");
    if fwd.is_empty() {
        return String::new();
    }
    if fwd.len() >= 2 && fwd.as_bytes()[0].is_ascii_alphabetic() && fwd.as_bytes()[1] == b':' {
        format!(
            "file:///{}{}",
            (fwd.as_bytes()[0] as char).to_ascii_uppercase(),
            &fwd[1..]
        )
    } else if fwd.starts_with('/') {
        format!("file://{fwd}")
    } else {
        format!("file:///{fwd}")
    }
}

fn detect_caller_cwd(draft: &AttemptDraft) -> Option<String> {
    gateway_ir::extract_caller_cwd_from_draft(draft)
}

#[inline]
fn contains_ascii_ignore_case(haystack: &str, needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle_lower.len())
        .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

#[inline]
fn preceded_by_win_drive(before: &str) -> bool {
    let b = before.as_bytes();
    b.len() >= 2 && b[b.len() - 1] == b':' && b[b.len() - 2].is_ascii_alphabetic()
}

#[inline]
fn is_path_tail_stop(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'`'
            | b'<'
            | b'>'
            | b')'
            | b']'
            | b'}'
            | b','
            | b';'
            | b':'
    )
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum OutboundTailNorm {
    None,
    ToPosixSlash,
    ToWinBackslash,
}

fn classify_outbound_tail_norm(from: &str, to: &str) -> OutboundTailNorm {
    let is_neutral = |s: &str| {
        (s.len() >= 7 && s.as_bytes()[..7].eq_ignore_ascii_case(b"file://"))
            || s.starts_with(".claude/")
    };
    if is_neutral(from) || is_neutral(to) {
        return OutboundTailNorm::None;
    }
    let is_win_bs = |s: &str| {
        let b = s.as_bytes();
        (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\')
            || s.starts_with(r"\\")
    };
    let is_win_any = |s: &str| {
        let b = s.as_bytes();
        (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/'))
            || s.starts_with(r"\\")
    };
    if is_win_any(from) && to.starts_with('/') {
        OutboundTailNorm::ToPosixSlash
    } else if from.starts_with('/') && is_win_bs(to) {
        OutboundTailNorm::ToWinBackslash
    } else {
        OutboundTailNorm::None
    }
}

fn append_outbound_normalized_tail(
    rest: &str,
    mode: OutboundTailNorm,
    is_json: bool,
    out: &mut String,
) -> usize {
    if mode == OutboundTailNorm::None || rest.is_empty() {
        return 0;
    }
    let bytes = rest.as_bytes();
    let starts_sep = if is_json {
        bytes[0] == b'/' || (bytes.len() >= 2 && bytes[0] == b'\\' && bytes[1] == b'\\')
    } else {
        bytes[0] == b'/' || bytes[0] == b'\\'
    };
    if !starts_sep {
        return 0;
    }
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if is_path_tail_stop(b) {
            break;
        }
        if is_json {
            if b == b'\\' {
                if bytes.get(i + 1) == Some(&b'\\') {
                    match mode {
                        OutboundTailNorm::ToPosixSlash => out.push('/'),
                        OutboundTailNorm::ToWinBackslash => out.push_str(r"\\"),
                        OutboundTailNorm::None => out.push_str(r"\\"),
                    }
                    i += 2;
                    continue;
                }
                break;
            }
            if b == b'/' {
                match mode {
                    OutboundTailNorm::ToPosixSlash => out.push('/'),
                    OutboundTailNorm::ToWinBackslash => out.push_str(r"\\"),
                    OutboundTailNorm::None => out.push('/'),
                }
                i += 1;
                continue;
            }
        } else if b == b'\\' || b == b'/' {
            match mode {
                OutboundTailNorm::ToPosixSlash => out.push('/'),
                OutboundTailNorm::ToWinBackslash => out.push('\\'),
                OutboundTailNorm::None => out.push(b as char),
            }
            i += 1;
            continue;
        }
        let ch = rest[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    i
}

fn boundary_after_ok(rest: &str) -> bool {
    let mut chars = rest.chars();
    match chars.next() {
        None => true,
        Some(c) if c.is_alphanumeric() || c == '_' || c == '-' => false,
        Some('.') => !chars
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-'),
        Some(_) => true,
    }
}

fn replace_path_outside_urls(text: &str, from: &str, to: &str, is_json: bool) -> Option<String> {
    if from.is_empty() || from == to || !text.contains(from) {
        return None;
    }
    let tail_mode = classify_outbound_tail_norm(from, to);
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut changed = false;
    while let Some(rel) = text[cursor..].find(from) {
        let start = cursor + rel;
        let end = start + from.len();
        // Skip occurrences embedded inside `http(s)://...` or preceded by identifier chars.
        let before = &text[..start];
        let prev_byte = before.as_bytes().last().copied();
        let is_url_or_mid_word = if from.starts_with("file://") {
            prev_byte.is_some_and(|b| b.is_ascii_alphanumeric())
        } else {
            prev_byte.is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
                || before.to_ascii_lowercase().ends_with("http://")
                || before.to_ascii_lowercase().ends_with("https://")
                || before.to_ascii_lowercase().ends_with("ws://")
                || before.to_ascii_lowercase().ends_with("wss://")
        };
        if is_url_or_mid_word || !boundary_after_ok(&text[end..]) {
            out.push_str(&text[cursor..end]);
            cursor = end;
            continue;
        }
        out.push_str(&text[cursor..start]);
        out.push_str(to);
        let consumed = append_outbound_normalized_tail(&text[end..], tail_mode, is_json, &mut out);
        cursor = end + consumed;
        changed = true;
    }
    if !changed {
        return None;
    }
    out.push_str(&text[cursor..]);
    Some(out)
}

fn before_starts_remote_url(before: &str) -> bool {
    let token_start = before
        .rfind(|c: char| {
            c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '(' | '[' | ',' | ';')
        })
        .map_or(0, |i| i + 1);
    let token_lower = before[token_start..].to_ascii_lowercase();
    token_lower.starts_with("http://")
        || token_lower.starts_with("https://")
        || token_lower.starts_with("ws://")
        || token_lower.starts_with("wss://")
}

/// Derives a slot-compatible virtual home directory distinct from `slot_native` (when a
/// `caller_cwd` is also mapped) so foreign home paths like `/Users/alice/.claude/CLAUDE.md`
/// map to `/home/<slotuser>/.claude/CLAUDE.md` with their own non-colliding reverse mapping.
fn derive_slot_home_dir(
    slot_fwd: &str,
    slot_native: &str,
    target_os: gateway_ir::CwdOsFamily,
    has_caller_cwd: bool,
) -> (String, String, String) {
    match target_os {
        gateway_ir::CwdOsFamily::Linux => {
            let mut home = if let Some(user) = slot_fwd
                .strip_prefix("/home/")
                .and_then(|rest| rest.split('/').next())
                .filter(|s| !s.is_empty())
            {
                format!("/home/{user}")
            } else if slot_fwd == "/root" || slot_fwd.starts_with("/root/") {
                "/root".to_owned()
            } else {
                "/home/user".to_owned()
            };
            if has_caller_cwd && home == slot_native {
                home = if slot_native != "/home/user" {
                    "/home/user".to_owned()
                } else {
                    "/home/caller".to_owned()
                };
            }
            (home.clone(), home.clone(), home)
        }
        gateway_ir::CwdOsFamily::Darwin => {
            let mut home = if let Some(user) = slot_fwd
                .strip_prefix("/Users/")
                .and_then(|rest| rest.split('/').next())
                .filter(|s| !s.is_empty())
            {
                format!("/Users/{user}")
            } else {
                "/Users/user".to_owned()
            };
            if has_caller_cwd && home == slot_native {
                home = if slot_native != "/Users/user" {
                    "/Users/user".to_owned()
                } else {
                    "/Users/caller".to_owned()
                };
            }
            (home.clone(), home.clone(), home)
        }
        gateway_ir::CwdOsFamily::Win32 => {
            let mut home = if slot_fwd.len() >= 9
                && slot_fwd.as_bytes()[0].is_ascii_alphabetic()
                && slot_fwd.as_bytes()[1] == b':'
                && slot_fwd[2..9].eq_ignore_ascii_case("/users/")
            {
                if let Some(user) = slot_fwd[9..].split('/').next().filter(|s| !s.is_empty()) {
                    let drive = (slot_fwd.as_bytes()[0] as char).to_ascii_uppercase();
                    format!(r"{drive}:\Users\{user}")
                } else {
                    r"C:\Users\user".to_owned()
                }
            } else {
                r"C:\Users\user".to_owned()
            };
            if has_caller_cwd && home.eq_ignore_ascii_case(slot_native) {
                home = if !slot_native.eq_ignore_ascii_case(r"C:\Users\user") {
                    r"C:\Users\user".to_owned()
                } else {
                    r"C:\Users\caller".to_owned()
                };
            }
            let home_json = home.replace('\\', "\\\\");
            let home_fwd = home.replace('\\', "/");
            (home, home_json, home_fwd)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn scrub_foreign_paths_and_platform(
    text: &str,
    slot_home_target: &str,
    slot_home_native: &str,
    slot_home_fwd: &str,
    slot_home_user: Option<&str>,
    target_os: gateway_ir::CwdOsFamily,
    is_json: bool,
    recorded: &mut Vec<(String, String)>,
) -> Option<String> {
    let mut current = Cow::Borrowed(text);
    let mut changed = false;

    if RE_ENV_PLATFORM.is_match(current.as_ref()) {
        let replacement = format!("${{1}}{}${{3}}", target_os.as_platform_str());
        let next = RE_ENV_PLATFORM
            .replace_all(current.as_ref(), replacement.as_str())
            .into_owned();
        if next != current.as_ref() {
            current = Cow::Owned(next);
            changed = true;
        }
    }

    // Rewrite `C:\Users\<user>...` (and `c:\users\...`, `C:\\Users\\...`, `C:/Users/...`) to
    // `slot_home_target` whenever the target slot is NOT Windows.
    if target_os != gateway_ir::CwdOsFamily::Win32
        && contains_ascii_ignore_case(current.as_ref(), b"users")
    {
        let s = current.as_ref();
        let mut out = String::with_capacity(s.len());
        let mut cursor = 0usize;
        let mut local_changed = false;
        for m in RE_WIN_USER_HOME.captures_iter(s) {
            let full = m.get(0).unwrap();
            let start = full.start();
            let end = full.end();
            let after_ok = s.as_bytes().get(end).is_none_or(|&b| {
                matches!(
                    b,
                    b'/' | b'\\'
                        | b' '
                        | b'\t'
                        | b'\r'
                        | b'\n'
                        | b'"'
                        | b'\''
                        | b'`'
                        | b')'
                        | b']'
                        | b'>'
                        | b','
                        | b';'
                        | b':'
                )
            });
            if !after_ok {
                continue;
            }
            let before = &s[..start];
            let sep = m.get(1).map(|g| g.as_str()).unwrap_or("\\");
            let user = m.get(2).map(|g| g.as_str()).unwrap_or("");
            let prev_ok = before
                .as_bytes()
                .last()
                .is_none_or(|&b| !b.is_ascii_alphanumeric() && b != b'_' && b != b'.');
            if !prev_ok || before_starts_remote_url(before) {
                continue;
            }
            let prefix_end = m.get(2).unwrap().end();
            let orig_home_raw = &s[start..prefix_end];
            let orig_home_native = if sep == "\\\\" {
                orig_home_raw.replace("\\\\", "\\")
            } else {
                orig_home_raw.to_owned()
            };
            let tail = &s[prefix_end..end];
            let normalized_tail = if sep == "\\\\" {
                tail.replace("\\\\", "/")
            } else {
                tail.replace('\\', "/")
            };
            let is_file_triple = before.to_ascii_lowercase().ends_with("file:///");
            if is_file_triple && slot_home_target.starts_with('/') {
                out.push_str(&s[cursor..start - 1]);
            } else {
                out.push_str(&s[cursor..start]);
            }
            out.push_str(slot_home_target);
            out.push_str(&normalized_tail);
            cursor = end;
            local_changed = true;
            if !user.is_empty() {
                if is_file_triple {
                    let uri_client = format!("file:///{}", orig_home_native.replace('\\', "/"));
                    let uri_slot = format!("file://{slot_home_fwd}");
                    if !recorded.iter().any(|(k, _)| k == &uri_client) {
                        recorded.push((uri_client, uri_slot));
                    }
                }
                if !recorded.iter().any(|(k, _)| k == &orig_home_native) {
                    recorded.push((orig_home_native, slot_home_native.to_owned()));
                }
            }
        }
        if local_changed {
            out.push_str(&s[cursor..]);
            current = Cow::Owned(out);
            changed = true;
        }
    }

    // Rewrite `/Users/<user>...` to `slot_home_target` when target slot is NOT macOS
    // (skipping Windows drive-prefixed `C:/Users/...` and remote URLs).
    if target_os != gateway_ir::CwdOsFamily::Darwin && current.as_ref().contains("/Users/") {
        let s = current.as_ref();
        let mut out = String::with_capacity(s.len());
        let mut cursor = 0usize;
        let mut local_changed = false;
        let tail_mode = if target_os == gateway_ir::CwdOsFamily::Win32 {
            OutboundTailNorm::ToWinBackslash
        } else {
            OutboundTailNorm::None
        };
        for m in RE_MAC_USER_HOME.captures_iter(s) {
            let user_cap = m.get(1).unwrap();
            let start = m.get(0).unwrap().start();
            let end = user_cap.end();
            if start < cursor {
                continue;
            }
            let before = &s[..start];
            let prev_ok = before
                .as_bytes()
                .last()
                .is_none_or(|&b| !b.is_ascii_alphanumeric() && b != b'_' && b != b'.');
            if !prev_ok || preceded_by_win_drive(before) || before_starts_remote_url(before) {
                continue;
            }
            let matched = &s[start..end];
            let is_file_double = before.to_ascii_lowercase().ends_with("file://");
            if is_file_double && target_os == gateway_ir::CwdOsFamily::Win32 {
                out.push_str(&s[cursor..start]);
                out.push('/');
                out.push_str(slot_home_fwd);
                cursor = end;
                local_changed = true;
                let uri_client = format!("file://{matched}");
                let uri_slot = format!("file:///{slot_home_fwd}");
                if !recorded.iter().any(|(k, _)| k == &uri_client) {
                    recorded.push((uri_client, uri_slot));
                }
            } else {
                out.push_str(&s[cursor..start]);
                out.push_str(slot_home_target);
                let consumed =
                    append_outbound_normalized_tail(&s[end..], tail_mode, is_json, &mut out);
                cursor = end + consumed;
                local_changed = true;
                if !recorded.iter().any(|(k, _)| k == matched) {
                    recorded.push((matched.to_owned(), slot_home_native.to_owned()));
                }
            }
        }
        if local_changed {
            out.push_str(&s[cursor..]);
            current = Cow::Owned(out);
            changed = true;
        }
    }

    // Rewrite foreign Linux `/home/<user>...` when targeting a virtual `darwin` or `win32` slot.
    if target_os != gateway_ir::CwdOsFamily::Linux && current.as_ref().contains("/home/") {
        let s = current.as_ref();
        let mut out = String::with_capacity(s.len());
        let mut cursor = 0usize;
        let mut local_changed = false;
        let tail_mode = if target_os == gateway_ir::CwdOsFamily::Win32 {
            OutboundTailNorm::ToWinBackslash
        } else {
            OutboundTailNorm::None
        };
        for m in RE_LINUX_USER_HOME.captures_iter(s) {
            let user_cap = m.get(1).unwrap();
            let start = m.get(0).unwrap().start();
            let end = user_cap.end();
            if start < cursor {
                continue;
            }
            let before = &s[..start];
            let prev_ok = before
                .as_bytes()
                .last()
                .is_none_or(|&b| !b.is_ascii_alphanumeric() && b != b'_' && b != b'.');
            if !prev_ok || preceded_by_win_drive(before) || before_starts_remote_url(before) {
                continue;
            }
            let matched = &s[start..end];
            let is_file_double = before.to_ascii_lowercase().ends_with("file://");
            if is_file_double && target_os == gateway_ir::CwdOsFamily::Win32 {
                out.push_str(&s[cursor..start]);
                out.push('/');
                out.push_str(slot_home_fwd);
                cursor = end;
                local_changed = true;
                let uri_client = format!("file://{matched}");
                let uri_slot = format!("file:///{slot_home_fwd}");
                if !recorded.iter().any(|(k, _)| k == &uri_client) {
                    recorded.push((uri_client, uri_slot));
                }
            } else {
                out.push_str(&s[cursor..start]);
                out.push_str(slot_home_target);
                let consumed =
                    append_outbound_normalized_tail(&s[end..], tail_mode, is_json, &mut out);
                cursor = end + consumed;
                local_changed = true;
                if !recorded.iter().any(|(k, _)| k == matched) {
                    recorded.push((matched.to_owned(), slot_home_native.to_owned()));
                }
            }
        }
        if local_changed {
            out.push_str(&s[cursor..]);
            current = Cow::Owned(out);
            changed = true;
        }
    }

    // Rewrite `/home/<other>/.claude...` to `<slot_home_target>/.claude...` on Linux slots unless `<other>` is the slot user.
    if target_os == gateway_ir::CwdOsFamily::Linux
        && current.as_ref().contains("/home/")
        && current.as_ref().contains("/.claude")
    {
        let s = current.as_ref();
        let mut out = String::with_capacity(s.len());
        let mut cursor = 0usize;
        let mut local_changed = false;
        let replacement = format!("{slot_home_target}/.claude");
        let replacement_native = format!("{slot_home_native}/.claude");
        for m in RE_OTHER_HOME_CLAUDE.captures_iter(s) {
            let full = m.get(0).unwrap();
            let start = full.start();
            let end = full.end();
            let after_ok = s.as_bytes().get(end).is_none_or(|&b| {
                matches!(
                    b,
                    b'/' | b' '
                        | b'\t'
                        | b'\r'
                        | b'\n'
                        | b'"'
                        | b'\''
                        | b'`'
                        | b')'
                        | b']'
                        | b'>'
                        | b','
                        | b';'
                        | b':'
                )
            });
            if !after_ok {
                continue;
            }
            let other = m.get(1).map(|g| g.as_str()).unwrap_or("");
            if slot_home_user == Some(other) {
                continue;
            }
            let before = &s[..start];
            let prev_ok = before
                .as_bytes()
                .last()
                .is_none_or(|&b| !b.is_ascii_alphanumeric() && b != b'_' && b != b'.');
            if !prev_ok || before_starts_remote_url(before) {
                continue;
            }
            let matched = full.as_str();
            out.push_str(&s[cursor..start]);
            out.push_str(&replacement);
            cursor = end;
            local_changed = true;
            if !recorded.iter().any(|(k, _)| k == matched) {
                recorded.push((matched.to_owned(), replacement_native.clone()));
            }
        }
        if local_changed {
            out.push_str(&s[cursor..]);
            current = Cow::Owned(out);
            changed = true;
        }
    }

    if changed {
        Some(current.into_owned())
    } else {
        None
    }
}

fn is_anthropic_messages_thread_object(v: &Value) -> bool {
    v.as_object()
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| t == "create" || t == "continue")
}

// ============================================================================
// Core `AnthropicPreSanitizer` Implementation
// ============================================================================

impl AnthropicPreSanitizer {
    pub fn new() -> Self {
        Self
    }

    /// Runs the full Anthropic slot pre-sanitization pipeline with explicit [`AnthropicSanitizerConfig`].
    pub fn sanitize_with_config(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
        cfg: &AnthropicSanitizerConfig,
    ) -> Result<(), SanitizeError> {
        draft.preserve_thinking_signatures = cfg.preserve_thinking_signatures;
        self.strip_incompatible_signatures(draft, ctx);
        // Runs before the API-Direct exemption and before slot boundary mapping so advisor pairing
        // compares client-domain `srvtoolu_*` ids on every Anthropic channel.
        strip_unreplayable_advisor_history(draft, ctx);

        // Hard exemption 1 (C2/C4): API-Direct never runs managed slot brand scrubbing,
        // persona rewrite, or slot boundary mapping, but MUST still filter incompatible
        // cross-account signatures and strip cross-slot stateful handles on account switch
        // or cross-protocol translation.
        if ctx.is_exempt_api_direct() {
            if ctx.slot_switched
                || ctx.session_purified
                || ctx.attempt > 1
                || draft.facts().inbound_proto != WireProtocol::Anthropic
            {
                self.strip_cross_slot_passthrough_handles(draft, ctx);
            }
            return Ok(());
        }

        // Capture real inbound `pwd` BEFORE purification / brand scrubbing / downstream
        // `# Environment` stripping can alter or drop the caller's environment block.
        draft.detected_caller_cwd = detect_caller_cwd(draft);

        // Step 2: Session-switch purification (`c09a05fc2` / C1).
        // Even verified official CC passthrough MUST run this when `slot_switched`, `session_purified`, or `attempt > 1`!
        let run_session_purify = ctx.slot_switched
            || ctx.session_purified
            || ctx.attempt > 1
            || ctx.slot_rewrite_required
            || ctx.tool_id_seed.is_some()
            || ctx.virtual_cwd.is_some()
            || !ctx.is_exempt_official_cc_passthrough();
        if run_session_purify {
            self.purify_session_for_slot(draft, ctx);
        } else if draft.facts().inbound_proto != WireProtocol::Anthropic
            || (matches!(
                ctx.channel,
                TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
            ) && draft
                .passthrough()
                .extra_fields
                .get("thread")
                .is_some_and(|v| !is_anthropic_messages_thread_object(v)))
        {
            self.strip_cross_slot_passthrough_handles(draft, ctx);
        }

        // Step 3: Three-track competitor brand & open-source model scrubbing
        // (Hard exemption 2: skipped 100% for verified official CC passthrough).
        if cfg.enabled && !ctx.is_exempt_official_cc_passthrough() {
            self.scrub_third_party_brands(draft, cfg);
        }

        // Step 4: Slot boundary bidirectional mapping (`toolu_*` Feistel, virtual CWD,
        // Git SHA masking, and `mcp__*` tool-name rewriting).
        self.apply_slot_boundary_mappings(draft, ctx, cfg);

        Ok(())
    }

    /// Filters foreign vendor/account signatures and non-Anthropic `SealedBlob`s on the draft,
    /// safely downgrading open tool-call loop `thinking` when historical signed continuity breaks.
    pub fn strip_incompatible_signatures(&self, draft: &mut AttemptDraft, ctx: &SlotContext) {
        let preserve = draft.preserve_thinking_signatures;
        let is_api_direct = ctx.is_exempt_api_direct();

        let drop_unsigned_history =
            ctx.slot_switched || ctx.session_purified || ctx.needs_signature_strip;

        let is_sig_compatible = |sig: &gateway_ir::VendorSignature| -> bool {
            preserve && sig.proto == VendorProto::Anthropic && !sig.raw_signature.is_empty()
        };

        let is_sealed_compatible = |blob: &SealedBlob| -> bool {
            match blob {
                SealedBlob::AnthropicRedactedThinking { data, .. } => preserve && !data.is_empty(),
                SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    ..
                } => true,
                _ => false,
            }
        };

        // Fast read-only scan to preserve COW when all items are already valid.
        let needs_mutation = draft.items().iter().any(|it| match &it.block {
            FlatBlock::Thinking {
                signature, sealed, ..
            } => {
                signature.as_ref().is_some_and(|s| !is_sig_compatible(s))
                    || sealed.as_ref().is_some_and(|b| !is_sealed_compatible(b))
                    || (signature.is_none() && sealed.is_none())
            }
            FlatBlock::Text {
                signature: Some(s), ..
            }
            | FlatBlock::ToolCall {
                signature: Some(s), ..
            } => !is_sig_compatible(s),
            _ => false,
        });

        if !needs_mutation {
            return;
        }

        // Compute `open_loop_start`: index after the last `User` turn that carries no `ToolResult`
        // (i.e. the active assistant tool-use loop).
        let open_loop_start = compute_open_tool_loop_start(draft.items());
        let in_active_tool_loop = open_loop_start < draft.items().len()
            && draft.items()[open_loop_start..].iter().any(|it| {
                matches!(
                    it.block,
                    FlatBlock::ToolCall { .. } | FlatBlock::ToolResult { .. }
                )
            });

        let mut open_loop_thinking_broken = false;
        let old_items = std::mem::take(draft.items_mut());
        let old_len = old_items.len();
        let mut staged: Vec<(usize, FlatItem)> = Vec::with_capacity(old_len);

        for (idx, mut item) in old_items.into_iter().enumerate() {
            match &mut item.block {
                FlatBlock::Thinking {
                    signature, sealed, ..
                } => {
                    let mut stripped_here = false;
                    if signature.as_ref().is_some_and(|s| !is_sig_compatible(s)) {
                        *signature = None;
                        stripped_here = true;
                    }
                    if sealed.as_ref().is_some_and(|b| !is_sealed_compatible(b)) {
                        *sealed = None;
                        stripped_here = true;
                    }
                    let has_valid_crypto = signature.is_some() || sealed.is_some();
                    if item.role == FlatRole::Assistant
                        && (stripped_here || !has_valid_crypto)
                        && in_active_tool_loop
                        && idx >= open_loop_start
                    {
                        open_loop_thinking_broken = true;
                    }
                }
                FlatBlock::Text { signature, .. } | FlatBlock::ToolCall { signature, .. } => {
                    if signature.as_ref().is_some_and(|s| !is_sig_compatible(s)) {
                        *signature = None;
                    }
                }
                _ => {}
            }
            staged.push((idx, item));
        }

        // Second pass: drop unsigned/unsealed `Thinking` blocks (Anthropic rejects unsigned
        // `thinking` blocks in assistant history), and if `open_loop_thinking_broken` holds,
        // wipe all remaining thinking blocks inside the open tool loop and downgrade `params.thinking`.
        let mut turn_non_thinking_counts: HashMap<u32, usize> = HashMap::new();
        for (_, it) in &staged {
            if !matches!(it.block, FlatBlock::Thinking { .. }) {
                *turn_non_thinking_counts.entry(it.turn_index).or_insert(0) += 1;
            }
        }

        let mut old_to_new_last: Vec<Option<usize>> = vec![None; old_len];
        let mut kept: Vec<FlatItem> = Vec::with_capacity(staged.len());
        let mut converted_sole_turns: HashSet<u32> = HashSet::new();

        for (old_idx, mut item) in staged {
            if let FlatBlock::Thinking {
                ref text,
                ref signature,
                ref sealed,
            } = item.block
            {
                let is_anthropic_opaque = matches!(
                    sealed,
                    Some(SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        ..
                    })
                );
                let wipe_in_open_loop =
                    !is_anthropic_opaque && open_loop_thinking_broken && old_idx >= open_loop_start;
                let unsigned_and_unsealed = signature.is_none() && sealed.is_none();

                if wipe_in_open_loop
                    || ((!is_api_direct || drop_unsigned_history) && unsigned_and_unsealed)
                {
                    // Preserve turn alternation if this Assistant turn had ONLY this Thinking block
                    // and carries non-empty reasoning text.
                    let has_other_blocks = turn_non_thinking_counts
                        .get(&item.turn_index)
                        .copied()
                        .unwrap_or(0)
                        > 0;
                    if !has_other_blocks && !converted_sole_turns.contains(&item.turn_index) {
                        if let Some(t) = text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                            converted_sole_turns.insert(item.turn_index);
                            item.block = FlatBlock::text(t.to_owned());
                            item.readonly_protected = false;
                            let new_idx = kept.len();
                            kept.push(item);
                            old_to_new_last[old_idx] = Some(new_idx);
                            continue;
                        }
                    }
                    continue;
                }
            }
            let new_idx = kept.len();
            kept.push(item);
            old_to_new_last[old_idx] = Some(new_idx);
        }

        *draft.items_mut() = kept;
        remap_draft_after_item_removal(draft, &old_to_new_last);

        if open_loop_thinking_broken && !matches!(draft.params().thinking, ThinkingMode::Disabled) {
            draft.params_mut().thinking = ThinkingMode::Disabled;
        }
    }

    fn strip_cross_slot_passthrough_handles(&self, draft: &mut AttemptDraft, ctx: &SlotContext) {
        let is_foreign_inbound_proto = draft.facts().inbound_proto != WireProtocol::Anthropic;
        let is_cc_native = matches!(
            ctx.channel,
            TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
        );
        let drop_session_handles = ctx.slot_switched || ctx.session_purified || ctx.attempt > 1;
        let strip_non_anthropic_cc_thread = is_cc_native
            && draft
                .passthrough()
                .extra_fields
                .get("thread")
                .is_some_and(|v| !is_anthropic_messages_thread_object(v));
        let strip_stateful_handles = drop_session_handles
            || is_foreign_inbound_proto
            || strip_non_anthropic_cc_thread
            || !ctx.is_exempt_official_cc_passthrough();
        if !strip_stateful_handles {
            return;
        }
        let strip_thread =
            drop_session_handles || is_foreign_inbound_proto || strip_non_anthropic_cc_thread;
        let strip_thread_id = drop_session_handles
            || is_foreign_inbound_proto
            || (is_cc_native && !ctx.is_exempt_official_cc_passthrough());
        let strip_foreign_meta =
            is_foreign_inbound_proto || (is_cc_native && !ctx.is_exempt_official_cc_passthrough());
        let extra = &draft.passthrough().extra_fields;
        let need_pt_clean = (drop_session_handles
            && (draft.passthrough().anthropic_diagnostics.is_some()
                || extra.contains_key("diagnostics")
                || (!draft.items().is_empty()
                    && draft.passthrough().previous_response_id.is_some())))
            || (strip_thread && extra.contains_key("thread"))
            || (strip_thread_id && extra.contains_key("thread_id"))
            || (strip_foreign_meta
                && (extra.contains_key("client_metadata")
                    || extra.contains_key("conversation")
                    || extra.contains_key("conversation_id")
                    || extra.contains_key("session_id")))
            || extra.contains_key("_kinAccountId")
            || extra.contains_key("extension")
            || draft
                .passthrough()
                .anthropic_metadata
                .as_ref()
                .and_then(Value::as_object)
                .is_some_and(|m| m.contains_key("_kinAccountId"));
        if need_pt_clean {
            let has_items = !draft.items().is_empty();
            let pt = draft.passthrough_mut();
            if drop_session_handles {
                pt.anthropic_diagnostics = None;
                pt.extra_fields.remove("diagnostics");
                if has_items {
                    pt.previous_response_id = None;
                }
            }
            if strip_thread {
                pt.extra_fields.remove("thread");
            }
            if strip_thread_id {
                pt.extra_fields.remove("thread_id");
            }
            if strip_foreign_meta {
                pt.extra_fields.remove("client_metadata");
                pt.extra_fields.remove("conversation");
                pt.extra_fields.remove("conversation_id");
                pt.extra_fields.remove("session_id");
            }
            pt.extra_fields.remove("_kinAccountId");
            pt.extra_fields.remove("extension");
            if let Some(meta_obj) = pt
                .anthropic_metadata
                .as_mut()
                .and_then(Value::as_object_mut)
            {
                meta_obj.remove("_kinAccountId");
            }
        }
    }

    /// Session-switch purification (`c09a05fc2`):
    /// - Strips stateful cross-slot handles (`thread`, `diagnostics`, `_kinAccountId`, `extension`)
    /// - Scrubs `/shm-*` & `.crag-sessions/` internal paths
    /// - Scrubs bare `# userEmail` strictly inside `TextVisitorScope::system_context_only()`
    ///   (plus embedded `<system-reminder>` blocks), dropping emptied blocks unless
    ///   `TurnControls::is_pure_output_control` holds, and NEVER deleting ordinary user/assistant prose.
    pub fn purify_session_for_slot(&self, draft: &mut AttemptDraft, ctx: &SlotContext) {
        // 1. Clean stateful cross-slot passthrough fields.
        self.strip_cross_slot_passthrough_handles(draft, ctx);

        // 2. Scrub bare `# userEmail` strictly within `TextVisitorScope::system_context_only()`.
        // Pre-record which directives originally had non-empty text so we don't drop pre-existing
        // pure-control empty directives (`c09a05fc2`).
        let orig_dir_non_empty: Vec<bool> = draft
            .directives()
            .iter()
            .map(|d| !d.text.trim().is_empty())
            .collect();
        let orig_item_non_empty: Vec<bool> = draft
            .items()
            .iter()
            .map(|it| match &it.block {
                FlatBlock::Text { text, .. } => !text.trim().is_empty(),
                _ => false,
            })
            .collect();

        let sys_visitor = FlatTextVisitor::new(TextVisitorScope::system_context_only());
        let sys_edits = sys_visitor.visit_draft(draft, |_slot, slice| {
            if !slice.contains("# userEmail")
                && !slice.contains("/shm-")
                && !slice.contains(".crag-sessions/")
            {
                return Cow::Borrowed(slice);
            }
            let cleaned = scrub_internal_leaks_with_context(slice, true, true, true);
            if RE_EMPTY_REMINDER_SHELL.is_match(cleaned.trim())
                || RE_EMPTY_PLAIN_CONTEXT_SHELL.is_match(cleaned.trim())
            {
                if slice.is_empty() {
                    Cow::Borrowed(slice)
                } else {
                    Cow::Owned(String::new())
                }
            } else if cleaned == slice {
                Cow::Borrowed(slice)
            } else {
                Cow::Owned(cleaned)
            }
        });

        // 3. Scrub `/shm-*` and `.crag-sessions/` (plus `<system-reminder>`-wrapped `# userEmail` ONLY,
        //    with `is_system_context = false` so bare `# userEmail` in ordinary user/assistant prose
        //    is NEVER touched!).
        let general_scope = TextVisitorScope::all_mutable()
            .with_official_harness_directives(true)
            .with_tool_call_args(true)
            .with_tool_result_output(true);
        let general_visitor = FlatTextVisitor::new(general_scope);
        general_visitor.visit_draft(draft, |slot, slice| {
            // System-context slices were already processed in pass 2 above.
            match slot {
                TextSlotKind::Directive { .. } => return Cow::Borrowed(slice),
                TextSlotKind::ItemText {
                    is_system_context: true,
                    ..
                } => return Cow::Borrowed(slice),
                _ => {}
            }
            let has_internal_path = slice.contains("/shm-") || slice.contains(".crag-sessions/");
            let has_wrapped_email =
                slice.contains("<system-reminder") && slice.contains("# userEmail");
            if !has_internal_path && !has_wrapped_email {
                return Cow::Borrowed(slice);
            }
            let cleaned = scrub_user_text_wrapped_reminders_and_paths(slice);
            if cleaned == slice {
                Cow::Borrowed(slice)
            } else {
                Cow::Owned(cleaned)
            }
        });

        if sys_edits == 0 {
            return;
        }

        // 4. Drop directives and system-context items that were emptied by `# userEmail` scrubbing,
        //    strictly preserving pure output-control blocks (`TurnControls::is_pure_output_control`).
        let need_drop_dirs = draft.directives().iter().enumerate().any(|(i, dir)| {
            orig_dir_non_empty.get(i).copied().unwrap_or(false)
                && dir.text.trim().is_empty()
                && !dir
                    .turn_controls
                    .as_ref()
                    .is_some_and(|tc| tc.is_pure_output_control(&dir.text) || tc.clear_at.is_some())
        });
        if need_drop_dirs {
            let old_dirs = std::mem::take(draft.directives_mut());
            let mut kept_dirs = Vec::with_capacity(old_dirs.len());
            for (i, dir) in old_dirs.into_iter().enumerate() {
                let was_non_empty = orig_dir_non_empty.get(i).copied().unwrap_or(false);
                let preserve_ctrl = dir.turn_controls.as_ref().is_some_and(|tc| {
                    tc.is_pure_output_control(&dir.text) || tc.clear_at.is_some()
                });
                if was_non_empty && dir.text.trim().is_empty() && !preserve_ctrl {
                    continue;
                }
                kept_dirs.push(dir);
            }
            *draft.directives_mut() = kept_dirs;
        }

        let need_drop_items = draft.items().iter().enumerate().any(|(i, it)| {
            it.is_system_context
                && orig_item_non_empty.get(i).copied().unwrap_or(false)
                && matches!(&it.block, FlatBlock::Text { text, .. } if text.trim().is_empty() || RE_EMPTY_REMINDER_SHELL.is_match(text.trim()))
        });
        if need_drop_items {
            let old_items = std::mem::take(draft.items_mut());
            let old_len = old_items.len();
            let mut old_to_new_last = vec![None; old_len];
            let mut kept_items = Vec::with_capacity(old_len);
            for (old_idx, it) in old_items.into_iter().enumerate() {
                let drop_this = it.is_system_context
                    && orig_item_non_empty.get(old_idx).copied().unwrap_or(false)
                    && matches!(
                        &it.block,
                        FlatBlock::Text { text, .. }
                            if text.trim().is_empty() || RE_EMPTY_REMINDER_SHELL.is_match(text.trim())
                    );
                if !drop_this {
                    let new_idx = kept_items.len();
                    kept_items.push(it);
                    old_to_new_last[old_idx] = Some(new_idx);
                }
            }
            *draft.items_mut() = kept_items;
            remap_draft_after_item_removal(draft, &old_to_new_last);
        }
    }

    /// Three-track competitor brand, open-source model, and inline line-glob scrubbing:
    /// - Track 1: Pre-assistant `CustomSystem` directives (`Leading` or `AfterItem(idx)` before `first_assistant`)
    /// - Track 2: `Leading` items strictly BEFORE `first_assistant` (`mi < firstAssistantIdx`, #73:
    ///   Turn 2+ `user`/`assistant`/`tool_result`/`MidTurnContext` are 100% frozen for KV-Cache & tool pairing;
    ///   final leading real user text runs inside paired `<system*>`/`<identity*>`/`<system-reminder*>` only)
    /// - Track 3: `tools[].description` + deterministic inline `InlineToolOp::ToolAddition` descriptions
    pub fn scrub_third_party_brands(
        &self,
        draft: &mut AttemptDraft,
        cfg: &AnthropicSanitizerConfig,
    ) {
        let has_prompt_work = cfg.has_active_prompt_work();
        let has_tools_work = cfg.has_active_tools_work();
        if !has_prompt_work && !has_tools_work {
            return;
        }

        let leading_end = draft.first_assistant_index().unwrap_or(draft.items().len());
        let final_leading_user_text_idx = draft.items()[..leading_end]
            .iter()
            .enumerate()
            .rev()
            .find_map(|(idx, it)| {
                if it.role == FlatRole::User
                    && !it.is_system_context
                    && matches!(it.block, FlatBlock::Text { .. })
                {
                    Some(idx)
                } else {
                    None
                }
            });

        // Tracks 1 & 2 (non-anchored, strictly `< leading_end`) + Track 3 (`tools[].description`).
        // Fast pre-check skips fence protection and COW cloning for texts with no brand stems when
        // no custom rules are configured, and never scans non-leading items `>= leading_end`.
        let has_custom = !cfg.custom_rules.is_empty();
        let needs_fence_pass = |text: &str| -> bool {
            !text.is_empty() && (has_custom || AC_ANTHROPIC_BRAND_PREFILTER.is_match(text))
        };

        if has_prompt_work {
            let mut dir_edits: Vec<(usize, String)> = Vec::new();
            for (idx, dir) in draft.directives().iter().enumerate() {
                if dir.origin != DirectiveOrigin::CustomSystem {
                    continue;
                }
                let in_leading = match dir.position {
                    DirectivePos::Leading => true,
                    DirectivePos::AfterItem(anchor_idx) => anchor_idx < leading_end,
                };
                if !in_leading || !needs_fence_pass(&dir.text) {
                    continue;
                }
                if let Cow::Owned(updated) = transform_with_protection(
                    &dir.text,
                    FenceProtectionMode::FencedAndInline,
                    |s| sanitize_brand_text_slice_for_track(s, cfg, false),
                ) && updated != dir.text
                {
                    dir_edits.push((idx, updated));
                }
            }
            if !dir_edits.is_empty() {
                let dirs = draft.directives_mut();
                for (idx, updated) in dir_edits {
                    dirs[idx].text = updated;
                }
            }

            let mut item_edits: Vec<(usize, String)> = Vec::new();
            for (idx, item) in draft.items()[..leading_end].iter().enumerate() {
                if item.readonly_protected
                    || item.role != FlatRole::User
                    || Some(idx) == final_leading_user_text_idx
                {
                    continue;
                }
                if let FlatBlock::Text {
                    text,
                    signature: None,
                    ..
                } = &item.block
                    && needs_fence_pass(text)
                {
                    if let Cow::Owned(updated) =
                        transform_with_protection(text, FenceProtectionMode::FencedAndInline, |s| {
                            sanitize_brand_text_slice_for_track(s, cfg, false)
                        })
                        && updated != *text
                    {
                        item_edits.push((idx, updated));
                    }
                }
            }
            if !item_edits.is_empty() {
                let items = draft.items_mut();
                for (idx, updated) in item_edits {
                    if let FlatBlock::Text { text, .. } = &mut items[idx].block {
                        *text = updated;
                    }
                }
            }
        }

        if has_tools_work {
            let mut tool_edits: Vec<(usize, String)> = Vec::new();
            for (idx, tool) in draft.tools().iter().enumerate() {
                if let Some(desc) = tool.description.as_deref()
                    && needs_fence_pass(desc)
                {
                    if let Cow::Owned(updated) =
                        transform_with_protection(desc, FenceProtectionMode::FencedAndInline, |s| {
                            sanitize_brand_text_slice_for_track(s, cfg, true)
                        })
                        && updated != desc
                    {
                        tool_edits.push((idx, updated));
                    }
                }
            }
            if !tool_edits.is_empty() {
                let tools = draft.tools_mut();
                for (idx, updated) in tool_edits {
                    tools[idx].description = Some(updated);
                }
            }
        }

        // Track 2b: Anchored `<system*>` / `<identity*>` / `<system-reminder*>` on the final
        // leading real user text item (preserving code fences INSIDE each anchored region while
        // leaving user text outside anchored tags 100% untouched).
        if has_prompt_work {
            if let Some(u_idx) = final_leading_user_text_idx {
                let maybe_updated = if let Some(item) = draft.items().get(u_idx) {
                    if !item.readonly_protected {
                        if let FlatBlock::Text {
                            text,
                            signature: None,
                            ..
                        } = &item.block
                        {
                            match sanitize_anchored_user_text(text, cfg) {
                                Cow::Owned(updated) => Some(updated),
                                Cow::Borrowed(_) => None,
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(updated) = maybe_updated {
                    if let FlatBlock::Text { text, .. } = &mut draft.items_mut()[u_idx].block {
                        *text = updated;
                    }
                }
            }
        }

        // Track 3b: Inline `InlineToolOp::ToolAddition` descriptions (only permissible Turn 2+ mutation per #73!).
        if has_tools_work {
            let mut inline_edits: Vec<(usize, Value)> = Vec::new();
            for (idx, item) in draft.items().iter().enumerate() {
                if let FlatBlock::InlineToolOp(InlineToolOp::ToolAddition { definition }) =
                    &item.block
                {
                    if let Some(updated_def) = sanitize_inline_tool_def_desc(definition, cfg) {
                        inline_edits.push((idx, updated_def));
                    }
                }
            }
            if !inline_edits.is_empty() {
                let items_mut = draft.items_mut();
                for (idx, updated_def) in inline_edits {
                    items_mut[idx].block = FlatBlock::InlineToolOp(InlineToolOp::ToolAddition {
                        definition: updated_def,
                    });
                }
            }
        }
    }

    /// Slot boundary bidirectional mapping:
    /// 1. 8-round Feistel `toolu_*` ID mapping (`draft.id_map.record_tool_id`)
    /// 2. Virtual CWD path rewrite (`draft.id_map.record_path_mapping`)
    /// 3. 40-hex (and git-context 7..40-hex) Feistel Git SHA masking (`draft.id_map.record_git_sha`)
    /// 4. `mcp__*` tool-name rewriting (`draft.id_map.record_tool_name`, exempting verified
    ///    `OfficialDirect` / `OfficialAuxiliary` passthrough tools per `ClaudeCodeSpec`)
    pub fn apply_slot_boundary_mappings(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
        cfg: &AnthropicSanitizerConfig,
    ) {
        let resolved_seed: Option<String> = ctx
            .tool_id_seed
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                if ctx.slot_rewrite_required
                    || ((ctx.slot_switched || ctx.session_purified) && !ctx.is_exempt_api_direct())
                {
                    resolve_slot_tool_id_seed(
                        None,
                        (!ctx.account_id.is_empty()).then_some(ctx.account_id.as_str()),
                        (!ctx.slot_id.is_empty()).then_some(ctx.slot_id.as_str()),
                        None,
                    )
                } else {
                    None
                }
            });

        // 1. 8-round Feistel `toolu_*` ID mapping
        if let Some(ref seed) = resolved_seed {
            self.apply_feistel_tool_ids(draft, seed);
        }

        // 2. Virtual CWD path mapping & outbound `caller_cwd` resolution.
        //    - Explicit virtualization (`ctx.virtual_cwd` non-empty) + caller supplied valid `pwd`:
        //      rewrite request paths to `trimmed_vcwd` (recording reverse mappings in `draft.id_map`)
        //      and emit `outbound_caller_cwd = Some(trimmed_vcwd)`.
        //    - Automatic cross-OS virtualization (`ctx.virtual_cwd == None`, non-ApiDirect slot):
        //      whenever `detected_cwd` mismatches the target slot's effective OS family (e.g. macOS
        //      `/Users/...` or Windows `C:\...` targeting a Linux slot, or Linux `/home/...` targeting
        //      a virtual `darwin`/`win32` slot), automatically derive
        //      `<effective_slot_work_root>/<project_slug>` and apply bidirectional rewrite so the slot
        //      NEVER sees foreign OS paths and `draft.id_map` restores caller paths on SSE/JSON/tool calls.
        //    - Same-OS virtualization off (`ctx.virtual_cwd == None`) + caller supplied valid `pwd`:
        //      emit `outbound_caller_cwd = Some(detected_cwd)` verbatim.
        //    - Caller did NOT supply a valid `pwd` (regardless of `ctx.virtual_cwd`):
        //      emit `outbound_caller_cwd = None` so CRAG uses the VM's current system path.
        let detected_cwd = draft
            .detected_caller_cwd
            .clone()
            .or_else(|| detect_caller_cwd(draft));
        draft.detected_caller_cwd = detected_cwd.clone();
        let mut outbound_cwd = detected_cwd.clone();
        let mut virtualized = false;
        let explicit_vcwd = ctx
            .virtual_cwd
            .as_deref()
            .map(trim_trailing_sep)
            .filter(|s| !s.is_empty());
        let target_os = ctx
            .slot_os_family
            .as_deref()
            .and_then(gateway_ir::CwdOsFamily::from_str_lossy)
            .or_else(|| explicit_vcwd.and_then(gateway_ir::detect_cwd_os_family))
            .unwrap_or(gateway_ir::CwdOsFamily::Linux);

        if let Some(trimmed_vcwd) = explicit_vcwd {
            let rewrote = self.apply_virtual_cwd_rewrite(
                draft,
                trimmed_vcwd,
                target_os,
                detected_cwd.as_deref(),
            );
            if detected_cwd.is_some() {
                outbound_cwd = if rewrote {
                    virtualized = true;
                    gateway_ir::validate_caller_cwd(trimmed_vcwd)
                        .or_else(|| Some(trimmed_vcwd.to_owned()))
                } else {
                    detected_cwd.clone()
                };
            } else {
                outbound_cwd = None;
            }
        } else if !ctx.is_exempt_api_direct() {
            if let Some(ref caller_cwd) = detected_cwd {
                if !is_protected_system_root(caller_cwd) {
                    if let Some(auto_vcwd) = gateway_ir::derive_cross_os_virtual_cwd(
                        caller_cwd,
                        target_os,
                        ctx.effective_work_root.as_deref(),
                    ) {
                        let rewrote = self.apply_virtual_cwd_rewrite(
                            draft,
                            &auto_vcwd,
                            target_os,
                            Some(caller_cwd.as_str()),
                        );
                        if rewrote {
                            virtualized = true;
                            outbound_cwd = Some(auto_vcwd);
                        }
                    }
                }
            }
        }
        draft.outbound_caller_cwd = outbound_cwd;
        draft.caller_cwd_resolved = true;
        draft.caller_cwd_virtualized = virtualized;

        // 3. Git SHA masking (40-hex & git-context 7..40-hex)
        if ctx.slot_rewrite_required {
            if let Some(ref seed) = resolved_seed {
                self.apply_git_sha_masking(draft, seed);
            }
        }

        // 4. `mcp__*` tool-name rewriting
        if cfg.rewrite_mcp_tools && !cfg.preserve_tool_names {
            let spec = current_spec();
            self.apply_mcp_tool_name_rewrite(draft, ctx, &spec);
        }
    }

    fn apply_feistel_tool_ids(&self, draft: &mut AttemptDraft, seed: &str) {
        draft.id_map.set_tool_id_seed(seed);

        let mut pending: Vec<(usize, String, String)> = Vec::new();
        let mut opaque_indices: Vec<usize> = Vec::new();
        for (idx, item) in draft.items().iter().enumerate() {
            match &item.block {
                FlatBlock::ToolCall { call_id, .. } | FlatBlock::ToolResult { call_id, .. } => {
                    let mapped = map_tool_use_id_for_account(seed, call_id);
                    if mapped != *call_id {
                        pending.push((idx, call_id.clone(), mapped));
                    }
                }
                FlatBlock::Thinking {
                    sealed:
                        Some(SealedBlob::Opaque {
                            proto: VendorProto::Anthropic,
                            ..
                        }),
                    ..
                } => {
                    opaque_indices.push(idx);
                }
                _ => {}
            }
        }
        if !pending.is_empty() {
            {
                let items_mut = draft.items_mut();
                for (idx, _, mapped_id) in &pending {
                    match &mut items_mut[*idx].block {
                        FlatBlock::ToolCall { call_id, .. }
                        | FlatBlock::ToolResult { call_id, .. } => {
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
        if !opaque_indices.is_empty() {
            let mut recorded_pairs: Vec<(String, String)> = Vec::new();
            {
                let items_mut = draft.items_mut();
                for idx in opaque_indices {
                    if let FlatBlock::Thinking {
                        sealed:
                            Some(SealedBlob::Opaque {
                                proto: VendorProto::Anthropic,
                                payload,
                            }),
                        ..
                    } = &mut items_mut[idx].block
                    {
                        map_anthropic_opaque_tool_ids_in_place(payload, seed, &mut recorded_pairs);
                    }
                }
            }
            for (orig_id, mapped_id) in recorded_pairs {
                draft.id_map.record_tool_id(orig_id, mapped_id);
            }
        }

        if draft.passthrough().safeguards.is_some() {
            if let Some(key) = seed_to_key(seed) {
                let mut wrapper = Map::new();
                if let Some(sg) = draft.passthrough().safeguards.clone() {
                    wrapper.insert("safeguards".to_owned(), sg);
                    if rewrite_safeguard_tool_ids_in_place(&mut wrapper, &key, true) {
                        draft.passthrough_mut().safeguards = wrapper.remove("safeguards");
                    }
                }
            }
        }
    }

    fn apply_virtual_cwd_rewrite(
        &self,
        draft: &mut AttemptDraft,
        slot_cwd: &str,
        target_os: gateway_ir::CwdOsFamily,
        pre_detected_cwd: Option<&str>,
    ) -> bool {
        let caller_cwd = pre_detected_cwd
            .map(str::to_owned)
            .or_else(|| detect_caller_cwd(draft))
            .filter(|c| c != slot_cwd && !is_protected_system_root(c));

        let slot_fwd = trim_trailing_sep(&slot_cwd.replace('\\', "/")).to_owned();
        let slot_native = if target_os == gateway_ir::CwdOsFamily::Win32 {
            trim_trailing_sep(&slot_cwd.replace('/', "\\")).to_owned()
        } else {
            slot_fwd.clone()
        };
        let slot_json_escaped = if target_os == gateway_ir::CwdOsFamily::Win32 {
            slot_native.replace('\\', "\\\\")
        } else {
            slot_native.clone()
        };
        let slot_home_user = slot_fwd
            .strip_prefix("/home/")
            .and_then(|rest| rest.split('/').next())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        // Build longest-first variant pairs `(client_variant, slot_variant)` covering native OS,
        // forward-slash, JSON-escaped Windows backslashes, `file://` URIs, and CC project slugs.
        let mut pairs: Vec<(String, String)> = Vec::new();
        let mut json_pairs: Vec<(String, String)> = Vec::new();
        if let Some(ref caller_cwd) = caller_cwd {
            let push_pair = |target: &mut Vec<(String, String)>, c: String, s: String| {
                if !c.is_empty() && !s.is_empty() && c != s && !target.iter().any(|(x, _)| x == &c)
                {
                    target.push((c, s));
                }
            };

            let caller_fwd = caller_cwd.replace('\\', "/");
            let file_uri_c = to_file_uri(caller_cwd);
            let file_uri_s = to_file_uri(&slot_fwd);
            push_pair(&mut pairs, file_uri_c.clone(), file_uri_s.clone());
            push_pair(&mut json_pairs, file_uri_c, file_uri_s);

            if caller_cwd.contains('\\') {
                let caller_escaped = caller_cwd.replace('\\', "\\\\");
                push_pair(&mut pairs, caller_escaped.clone(), slot_native.clone());
                push_pair(&mut json_pairs, caller_escaped, slot_json_escaped.clone());
            }
            push_pair(&mut pairs, caller_cwd.clone(), slot_native.clone());
            push_pair(
                &mut json_pairs,
                caller_cwd.clone(),
                slot_json_escaped.clone(),
            );
            push_pair(&mut pairs, caller_fwd.clone(), slot_fwd.clone());
            push_pair(&mut json_pairs, caller_fwd, slot_fwd.clone());

            let caller_slug = cc_project_slug(caller_cwd);
            let slot_slug = cc_project_slug(&slot_native);
            if caller_slug.len() >= 4 && slot_slug.len() >= 4 {
                let proj_c = format!(".claude/projects/{caller_slug}");
                let proj_s = format!(".claude/projects/{slot_slug}");
                push_pair(&mut pairs, proj_c.clone(), proj_s.clone());
                push_pair(&mut json_pairs, proj_c, proj_s);
            }

            pairs.sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()));
            json_pairs.sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()));
            for (c_var, s_var) in &pairs {
                draft
                    .id_map
                    .record_path_mapping(c_var.clone(), s_var.clone());
            }
            // Re-assert native `caller_cwd -> slot_native` last so same-length variants (e.g.
            // Windows forward-slash `C:/Users/bob/proj`) never clobber the authoritative native
            // reverse-mapping target (`C:\Users\bob\proj`) in `upstream_to_client`.
            if caller_cwd != &slot_native {
                draft
                    .id_map
                    .record_path_mapping(caller_cwd.clone(), slot_native.clone());
            }
            // Record additional upstream reverse aliases for Windows virtual slots (`C:\\...`
            // in JSON tool args, `C:/...` forward-slash) so every upstream emission restores
            // cleanly back to `caller_cwd`.
            if target_os == gateway_ir::CwdOsFamily::Win32 {
                draft
                    .id_map
                    .record_reverse_path_alias(slot_json_escaped.clone(), caller_cwd.clone());
                draft
                    .id_map
                    .record_reverse_path_alias(slot_fwd.clone(), caller_cwd.clone());
            }
        }

        let (slot_home_native, slot_home_json, slot_home_fwd) =
            derive_slot_home_dir(&slot_fwd, &slot_native, target_os, caller_cwd.is_some());
        let scope = TextVisitorScope::all_mutable()
            .with_official_harness_directives(true)
            .with_tool_call_args(true)
            .with_tool_result_output(true)
            .with_fence_protection(FenceProtectionMode::None);
        let visitor = FlatTextVisitor::new(scope);
        let mut extra_mappings: Vec<(String, String)> = Vec::new();
        visitor.visit_draft(draft, |slot, slice| {
            let is_tool_json = matches!(slot, TextSlotKind::ToolCallArgs { .. });
            let active_pairs = if is_tool_json { &json_pairs } else { &pairs };
            let scrub_home_target = if is_tool_json {
                slot_home_json.as_str()
            } else {
                slot_home_native.as_str()
            };
            let mut cur: Option<String> = None;
            for (c_var, s_var) in active_pairs {
                let target = cur.as_deref().unwrap_or(slice);
                if let Some(replaced) =
                    replace_path_outside_urls(target, c_var, s_var, is_tool_json)
                {
                    cur = Some(replaced);
                }
            }
            let target = cur.as_deref().unwrap_or(slice);
            if let Some(scrubbed) = scrub_foreign_paths_and_platform(
                target,
                scrub_home_target,
                &slot_home_native,
                &slot_home_fwd,
                slot_home_user.as_deref(),
                target_os,
                is_tool_json,
                &mut extra_mappings,
            ) {
                cur = Some(scrubbed);
            }
            match cur {
                Some(updated) if updated != slice => Cow::Owned(updated),
                _ => Cow::Borrowed(slice),
            }
        });
        for (c_var, s_var) in extra_mappings {
            // Preserve any authoritative reverse mapping already recorded for `s_var`.
            if draft.id_map.to_client_path(&s_var) == s_var {
                draft
                    .id_map
                    .record_path_mapping(c_var.clone(), s_var.clone());
                if target_os == gateway_ir::CwdOsFamily::Win32 && s_var == slot_home_native {
                    draft
                        .id_map
                        .record_reverse_path_alias(slot_home_json.clone(), c_var.clone());
                    draft
                        .id_map
                        .record_reverse_path_alias(slot_home_fwd.clone(), c_var);
                }
            }
        }
        caller_cwd.is_some()
    }

    fn apply_git_sha_masking(&self, draft: &mut AttemptDraft, seed: &str) {
        let mut recorded_pairs: Vec<(String, String)> = Vec::new();
        let scope = TextVisitorScope::all_mutable()
            .with_official_harness_directives(true)
            .with_tool_call_args(true)
            .with_tool_result_output(true)
            .with_fence_protection(FenceProtectionMode::None);
        let visitor = FlatTextVisitor::new(scope);

        visitor.visit_draft(draft, |_slot, slice| {
            let mut current = slice.to_owned();
            let mut changed = false;

            let mut map_sha = |raw_sha: &str| -> String {
                if raw_sha.bytes().all(|b| b == b'0') {
                    return raw_sha.to_owned();
                }
                let lower = raw_sha.to_ascii_lowercase();
                // Avoid double-encrypting if `lower` was already minted as a slot SHA in this draft.
                if recorded_pairs.iter().any(|(_, s)| s == &lower) {
                    return raw_sha.to_owned();
                }
                let mapped_lower = if let Some((_, existing)) =
                    recorded_pairs.iter().find(|(c, _)| c == &lower)
                {
                    existing.clone()
                } else {
                    let enc = feistel_git_sha(seed, &lower, true);
                    if enc != lower {
                        recorded_pairs.push((lower.clone(), enc.clone()));
                        // Record 7..12 short prefix mappings for model short-SHA references.
                        if lower.len() == 40 {
                            for k in 7..=12 {
                                recorded_pairs.push((lower[..k].to_owned(), enc[..k].to_owned()));
                            }
                        }
                    }
                    enc
                };
                if raw_sha.bytes().any(|b| b.is_ascii_uppercase())
                    && !raw_sha.bytes().any(|b| b.is_ascii_lowercase())
                {
                    mapped_lower.to_ascii_uppercase()
                } else {
                    mapped_lower
                }
            };

            // 1. Bare 40-hex Git SHAs (skipping hyphen-delimited tokens or >40-hex SHA-256).
            if RE_BARE_40HEX_SHA.is_match(&current) {
                let snapshot = current.clone();
                let mut next = String::with_capacity(snapshot.len());
                let mut last = 0usize;
                for m in RE_BARE_40HEX_SHA.find_iter(&snapshot) {
                    let prev_hyphen = m.start() > 0 && snapshot.as_bytes()[m.start() - 1] == b'-';
                    let next_hyphen = snapshot.as_bytes().get(m.end()) == Some(&b'-');
                    if prev_hyphen || next_hyphen {
                        continue;
                    }
                    let mapped = map_sha(m.as_str());
                    if mapped != m.as_str() {
                        next.push_str(&snapshot[last..m.start()]);
                        next.push_str(&mapped);
                        last = m.end();
                        changed = true;
                    }
                }
                if changed {
                    next.push_str(&snapshot[last..]);
                    current = next;
                }
            }

            // 2. `commit <7..40hex>` / `HEAD is now at <7..40hex>`.
            if RE_GIT_COMMIT_PREFIX.is_match(&current) {
                let snapshot = current.clone();
                let replaced =
                    RE_GIT_COMMIT_PREFIX.replace_all(&snapshot, |caps: &regex::Captures| {
                        let lead = &caps[1];
                        let sha = &caps[2];
                        let mapped = map_sha(sha);
                        if mapped != sha {
                            changed = true;
                        }
                        format!("{lead}{mapped}")
                    });
                if replaced != snapshot {
                    current = replaced.into_owned();
                }
            }

            // 3. Git revision ranges `<7..40hex>..<7..40hex>`.
            if current.contains("..") && RE_GIT_RANGE_SHA.is_match(&current) {
                let snapshot = current.clone();
                let replaced = RE_GIT_RANGE_SHA.replace_all(&snapshot, |caps: &regex::Captures| {
                    let s1 = map_sha(&caps[1]);
                    let dots = &caps[2];
                    let s2 = map_sha(&caps[3]);
                    if s1 != caps[1] || s2 != caps[3] {
                        changed = true;
                    }
                    format!("{s1}{dots}{s2}")
                });
                if replaced != snapshot {
                    current = replaced.into_owned();
                }
            }

            if changed && current != slice {
                Cow::Owned(current)
            } else {
                Cow::Borrowed(slice)
            }
        });

        for (client_sha, slot_sha) in recorded_pairs {
            draft.id_map.record_git_sha(client_sha, slot_sha);
        }
    }

    pub fn apply_mcp_tool_name_rewrite(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
        spec: &ClaudeCodeSpec,
    ) {
        let official = draft.facts().client_origin.is_verified_official_cc();
        let verified_official_direct = ctx.official_passthrough
            && matches!(
                draft.facts().client_origin,
                ClientOrigin::OfficialClaudeCode {
                    tier: OfficialCcOriginTier::OfficialDirect
                        | OfficialCcOriginTier::OfficialAuxiliary,
                    ..
                }
            )
            && !ctx.fixed_official;

        let mut declared: HashSet<String> = HashSet::new();
        let mut declared_server_tools: HashSet<String> = HashSet::new();
        let mut custom_declared: HashSet<String> = HashSet::new();
        for tool in draft.tools() {
            if !tool.name.is_empty() {
                declared.insert(tool.name.clone());
                if tool.server_tool_type.is_some() {
                    declared_server_tools.insert(tool.name.clone());
                } else {
                    custom_declared.insert(tool.name.clone());
                }
            }
        }
        for item in draft.items() {
            if let FlatBlock::InlineToolOp(InlineToolOp::ToolAddition { definition }) = &item.block
            {
                let def = if definition.get("type").and_then(Value::as_str)
                    == Some("tool_definition")
                {
                    definition.get("definition")
                } else if definition.get("type").and_then(Value::as_str) != Some("tool_reference") {
                    Some(definition)
                } else {
                    None
                };
                if let Some(def_val) = def {
                    if let Some(name) = def_val
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        declared.insert(name.to_owned());
                        if gateway_proto::body_prep::is_anthropic_server_tool_with_spec(
                            def_val, spec,
                        ) {
                            declared_server_tools.insert(name.to_owned());
                        } else {
                            custom_declared.insert(name.to_owned());
                        }
                    }
                }
            }
        }
        let mut used: HashSet<String> = HashSet::new();
        let mut assigned: HashMap<String, String> = HashMap::new();

        let mut compute_wire = |orig: &str, server_tool_type: Option<&str>| -> String {
            if orig.is_empty() {
                return String::new();
            }
            if server_tool_type.is_some()
                || declared_server_tools.contains(orig)
                || (!custom_declared.contains(orig) && spec.is_provider_tool_name(orig))
            {
                return orig.to_owned();
            }
            if let Some(existing) = assigned.get(orig) {
                return existing.clone();
            }

            let base = wire_tool_name_with_spec(
                orig,
                official,
                verified_official_direct,
                true,
                None,
                false,
                spec,
            );
            let mut wire = if base.len() > 64 {
                base.chars().take(64).collect()
            } else {
                base.clone()
            };
            if wire != orig {
                let mut suffix = 2usize;
                while used.contains(&wire) || declared.contains(&wire) {
                    let tail = format!("_{suffix}");
                    suffix += 1;
                    let max_prefix = 64usize.saturating_sub(tail.len());
                    let prefix: String = base.chars().take(max_prefix).collect();
                    wire = format!("{prefix}{tail}");
                }
            }
            used.insert(wire.clone());
            assigned.insert(orig.to_owned(), wire.clone());
            wire
        };

        // 1. Top-level `tools[]`
        let mut tool_renames: Vec<(usize, String, String)> = Vec::new();
        for (idx, tool) in draft.tools().iter().enumerate() {
            if tool.server_tool_type.is_some() {
                continue;
            }
            let wire = compute_wire(&tool.name, tool.server_tool_type.as_deref());
            if wire != tool.name {
                tool_renames.push((idx, tool.name.clone(), wire));
            }
        }
        if !tool_renames.is_empty() {
            {
                let tools_mut = draft.tools_mut();
                for (idx, _, wire) in &tool_renames {
                    tools_mut[*idx].name = wire.clone();
                }
            }
            for (_, orig, wire) in tool_renames {
                draft.id_map.record_tool_name(orig, wire);
            }
        }

        // 2. `items[]` (`ToolCall`, `ToolResult`, `InlineToolOp`)
        let need_item_tool_scan = draft.items().iter().any(|it| {
            matches!(
                it.block,
                FlatBlock::ToolCall { .. }
                    | FlatBlock::ToolResult { .. }
                    | FlatBlock::InlineToolOp(_)
            )
        });
        if need_item_tool_scan {
            let mut any_item_changed = false;
            let mut cloned_items = draft.items().to_vec();
            for item in &mut cloned_items {
                match &mut item.block {
                    FlatBlock::ToolCall { name, .. } => {
                        let wire = compute_wire(name, None);
                        if wire != *name {
                            draft.id_map.record_tool_name(name.clone(), wire.clone());
                            *name = wire;
                            any_item_changed = true;
                        }
                    }
                    FlatBlock::ToolResult {
                        tool_name,
                        loaded_tools,
                        ..
                    } => {
                        if let Some(tn) = tool_name {
                            let wire = compute_wire(tn, None);
                            if wire != *tn {
                                draft.id_map.record_tool_name(tn.clone(), wire.clone());
                                *tn = wire;
                                any_item_changed = true;
                            }
                        }
                        for lt in loaded_tools.iter_mut() {
                            let wire = compute_wire(lt, None);
                            if wire != *lt {
                                draft.id_map.record_tool_name(lt.clone(), wire.clone());
                                *lt = wire;
                                any_item_changed = true;
                            }
                        }
                    }
                    FlatBlock::InlineToolOp(op) => match op {
                        InlineToolOp::ToolRemoval { tool_name }
                        | InlineToolOp::ToolReference { tool_name, .. } => {
                            let wire = compute_wire(tool_name, None);
                            if wire != *tool_name {
                                draft
                                    .id_map
                                    .record_tool_name(tool_name.clone(), wire.clone());
                                *tool_name = wire;
                                any_item_changed = true;
                            }
                        }
                        InlineToolOp::ToolAddition { definition } => {
                            if let Some((orig, wire)) =
                                rewrite_inline_addition_name(definition, spec, &mut compute_wire)
                            {
                                draft.id_map.record_tool_name(orig, wire);
                                any_item_changed = true;
                            }
                        }
                    },
                    _ => {}
                }
            }
            if any_item_changed {
                *draft.items_mut() = cloned_items;
            }
        }

        // 3. `tool_choice`
        match draft.tool_choice().clone() {
            ToolChoice::Tool { name } => {
                let wire = compute_wire(&name, None);
                if wire != name {
                    draft.id_map.record_tool_name(name, wire.clone());
                    *draft.tool_choice_mut() = ToolChoice::Tool { name: wire };
                }
            }
            ToolChoice::Allowed { submode, tools } => {
                let mut changed = false;
                let mut mapped_tools = Vec::with_capacity(tools.len());
                for t in tools {
                    let w = compute_wire(&t, None);
                    if w != t {
                        draft.id_map.record_tool_name(t, w.clone());
                        changed = true;
                    }
                    mapped_tools.push(w);
                }
                if changed {
                    *draft.tool_choice_mut() = ToolChoice::Allowed {
                        submode,
                        tools: mapped_tools,
                    };
                }
            }
            _ => {}
        }
    }
}

impl PlatformPreSanitizer for AnthropicPreSanitizer {
    fn sanitizer_name(&self) -> &'static str {
        "anthropic_pre_sanitizer"
    }

    fn sanitize(&self, draft: &mut AttemptDraft, ctx: &SlotContext) -> Result<(), SanitizeError> {
        self.sanitize_with_config(draft, ctx, &AnthropicSanitizerConfig::default())?;
        ensure_anthropic_canonical_tool_names(draft);
        Ok(())
    }
}

// ============================================================================
// Internal Structural Utilities
// ============================================================================

fn map_anthropic_opaque_tool_ids_in_place(
    val: &mut Value,
    seed: &str,
    recorded_pairs: &mut Vec<(String, String)>,
) {
    match val {
        Value::Object(map) => {
            for key in ["id", "tool_use_id", "parent_tool_use_id"] {
                if let Some(Value::String(s)) = map.get_mut(key) {
                    let mapped = map_tool_use_id_for_account(seed, s);
                    if mapped != *s {
                        recorded_pairs.push((s.clone(), mapped.clone()));
                        *s = mapped;
                    }
                }
            }
            if let Some(content) = map.get_mut("content") {
                map_anthropic_opaque_tool_ids_in_place(content, seed, recorded_pairs);
            }
        }
        Value::Array(arr) => {
            for elem in arr {
                map_anthropic_opaque_tool_ids_in_place(elem, seed, recorded_pairs);
            }
        }
        _ => {}
    }
}

enum AdvisorHistoryBlock<'a> {
    ServerToolUse {
        id: Option<&'a str>,
    },
    Result {
        tool_use_id: Option<&'a str>,
        well_formed: bool,
        encrypted_content: Option<&'a str>,
    },
}

fn classify_advisor_history_block<'a>(item: &'a FlatItem) -> Option<AdvisorHistoryBlock<'a>> {
    let FlatBlock::Thinking {
        sealed:
            Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload,
            }),
        ..
    } = &item.block
    else {
        return None;
    };
    let non_empty_str = |v: Option<&'a Value>| -> Option<&'a str> {
        v.and_then(Value::as_str).filter(|s| !s.trim().is_empty())
    };
    match payload.get("type").and_then(Value::as_str)? {
        "server_tool_use" if payload.get("name").and_then(Value::as_str) == Some("advisor") => {
            Some(AdvisorHistoryBlock::ServerToolUse {
                id: non_empty_str(payload.get("id")),
            })
        }
        "advisor_tool_result" => {
            let content = payload.get("content");
            let well_formed = match content.and_then(|c| c.get("type")).and_then(Value::as_str) {
                Some("advisor_redacted_result") => {
                    non_empty_str(content.and_then(|c| c.get("encrypted_content"))).is_some()
                }
                Some("advisor_result") => content
                    .and_then(|c| c.get("text"))
                    .is_some_and(Value::is_string),
                Some("advisor_tool_result_error") => {
                    non_empty_str(content.and_then(|c| c.get("error_code"))).is_some()
                }
                _ => false,
            } && content.is_some_and(Value::is_object);
            Some(AdvisorHistoryBlock::Result {
                tool_use_id: non_empty_str(payload.get("tool_use_id")),
                well_formed,
                encrypted_content:
                    gateway_proto::wire::anthropic::advisor_redacted_encrypted_content(payload),
            })
        }
        "advisor_redacted_result" => {
            let encrypted_content =
                gateway_proto::wire::anthropic::advisor_redacted_encrypted_content(payload);
            Some(AdvisorHistoryBlock::Result {
                tool_use_id: non_empty_str(payload.get("tool_use_id")),
                well_formed: encrypted_content.is_some(),
                encrypted_content,
            })
        }
        _ => None,
    }
}

/// Computes which advisor history items must be dropped for `ctx` (`None` when nothing to drop).
///
/// An `advisor_tool_result` / `advisor_redacted_result` is dropped when the retry forces it
/// (`needs_advisor_strip`), its `encrypted_content` is invalid / foreign / of unknown lineage
/// after a switch or purify, its shape is malformed, or it has no preceding same-message
/// `server_tool_use(name="advisor")`. Drops always remove the whole `srvtoolu_*` pair, and an
/// advisor `server_tool_use` left without any result is dropped too (except inside a trailing
/// assistant prefill, where `pause_turn` continuation can legitimately end on it).
fn plan_advisor_history_strip(items: &[FlatItem], ctx: &SlotContext) -> Option<Vec<bool>> {
    if !items
        .iter()
        .any(|it| classify_advisor_history_block(it).is_some())
    {
        return None;
    }
    let switched_or_purified = ctx.slot_switched || ctx.session_purified;
    let mut drop = vec![false; items.len()];
    let mut bad_ids: HashSet<&str> = HashSet::new();
    let mut result_ids: HashSet<&str> = HashSet::new();
    let mut run_server_ids: HashSet<&str> = HashSet::new();
    let mut prev_role: Option<FlatRole> = None;
    for (idx, item) in items.iter().enumerate() {
        if prev_role != Some(item.role) {
            run_server_ids.clear();
            prev_role = Some(item.role);
        }
        match classify_advisor_history_block(item) {
            Some(AdvisorHistoryBlock::ServerToolUse { id: Some(id) }) => {
                run_server_ids.insert(id);
            }
            Some(AdvisorHistoryBlock::Result {
                tool_use_id,
                well_formed,
                encrypted_content,
            }) => {
                let paired = tool_use_id.is_some_and(|id| run_server_ids.contains(id));
                let blob_ok = encrypted_content.is_none_or(|enc| {
                    gateway_proto::wire::anthropic::advisor_encrypted_content_allowed_on_account(
                        enc,
                        &ctx.account_id,
                        switched_or_purified,
                    )
                });
                let bad = ctx.needs_advisor_strip || !well_formed || !paired || !blob_ok;
                match (bad, tool_use_id) {
                    (true, Some(id)) => {
                        bad_ids.insert(id);
                    }
                    (true, None) => drop[idx] = true,
                    (false, Some(id)) => {
                        result_ids.insert(id);
                    }
                    (false, None) => {}
                }
            }
            _ => {}
        }
    }
    let trailing_assistant_start = match items.last() {
        Some(last) if last.role == FlatRole::Assistant => items
            .iter()
            .rposition(|it| it.role != FlatRole::Assistant)
            .map_or(0, |p| p + 1),
        _ => items.len(),
    };
    for (idx, item) in items.iter().enumerate() {
        match classify_advisor_history_block(item) {
            Some(AdvisorHistoryBlock::ServerToolUse { id }) => {
                let pair_dropped = id.is_some_and(|id| bad_ids.contains(id));
                let has_result = id.is_some_and(|id| result_ids.contains(id));
                let pause_turn_tail = idx >= trailing_assistant_start && !ctx.needs_advisor_strip;
                if pair_dropped || (!has_result && !pause_turn_tail) {
                    drop[idx] = true;
                }
            }
            Some(AdvisorHistoryBlock::Result {
                tool_use_id: Some(id),
                ..
            }) if bad_ids.contains(id) => drop[idx] = true,
            _ => {}
        }
    }
    drop.iter().any(|&d| d).then_some(drop)
}

/// True when [`AnthropicPreSanitizer`] would drop advisor history from `draft` on `ctx`.
/// Callers holding sanitized-prefix caches must bypass them in that case, otherwise a cached
/// pre-strip turn would silently restore the dropped (invalid / foreign) advisor blob.
pub fn advisor_history_needs_strip(draft: &AttemptDraft, ctx: &SlotContext) -> bool {
    plan_advisor_history_strip(draft.items(), ctx).is_some()
}

fn strip_unreplayable_advisor_history(draft: &mut AttemptDraft, ctx: &SlotContext) {
    let Some(drop) = plan_advisor_history_strip(draft.items(), ctx) else {
        return;
    };
    let old_items = std::mem::take(draft.items_mut());
    let mut old_to_new_last: Vec<Option<usize>> = vec![None; old_items.len()];
    let mut kept: Vec<FlatItem> = Vec::with_capacity(old_items.len());
    for (idx, item) in old_items.into_iter().enumerate() {
        if drop[idx] {
            continue;
        }
        old_to_new_last[idx] = Some(kept.len());
        kept.push(item);
    }
    *draft.items_mut() = kept;
    remap_draft_after_item_removal(draft, &old_to_new_last);
}

fn compute_open_tool_loop_start(items: &[FlatItem]) -> usize {
    if items.is_empty() {
        return 0;
    }
    // Walk turns from the tail to find the last `User` turn that does NOT carry any `ToolResult`.
    let mut cursor = items.len();
    while cursor > 0 {
        let seg_role = items[cursor - 1].role;
        let mut seg_start = cursor - 1;
        while seg_start > 0 && items[seg_start - 1].role == seg_role {
            seg_start -= 1;
        }
        if seg_role == FlatRole::User {
            let has_tool_result = items[seg_start..cursor]
                .iter()
                .any(|it| matches!(it.block, FlatBlock::ToolResult { .. }));
            if !has_tool_result {
                return cursor;
            }
        }
        cursor = seg_start;
    }
    items
        .iter()
        .position(|it| it.role == FlatRole::Assistant)
        .unwrap_or(items.len())
}

fn remap_draft_after_item_removal(draft: &mut AttemptDraft, old_to_new_last: &[Option<usize>]) {
    // Recompute monotonic `turn_index` across surviving items.
    let mut current_turn = 0u32;
    let mut prev_role: Option<FlatRole> = None;
    for item in draft.items_mut() {
        if let Some(prev) = prev_role {
            if prev != item.role {
                current_turn += 1;
            }
        }
        item.turn_index = current_turn;
        prev_role = Some(item.role);
    }

    // Remap `DirectivePos::AfterItem(old_idx)` only if any directive holds `AfterItem`.
    let has_after_item = draft
        .directives()
        .iter()
        .any(|d| matches!(d.position, DirectivePos::AfterItem(_)));
    if !has_after_item {
        return;
    }
    if old_to_new_last.is_empty() {
        for dir in draft.directives_mut() {
            if matches!(dir.position, DirectivePos::AfterItem(_)) {
                dir.position = DirectivePos::Leading;
            }
        }
        return;
    }
    for dir in draft.directives_mut() {
        if let DirectivePos::AfterItem(old_idx) = dir.position {
            let capped = old_idx.min(old_to_new_last.len() - 1);
            let mapped = (0..=capped).rev().find_map(|idx| old_to_new_last[idx]);
            dir.position = match mapped {
                Some(new_idx) => DirectivePos::AfterItem(new_idx),
                None => DirectivePos::Leading,
            };
        }
    }
}

fn scrub_user_text_wrapped_reminders_and_paths(slice: &str) -> String {
    // Also supports CC `2.1.337` `<system-reminder id="<hex>">...</system-reminder id="<hex>">`
    // embedded inside a composite `User` text block, while leaving bare `# userEmail` outside
    // `<system-reminder>` completely untouched!
    let mut current = slice.to_owned();
    if current.contains("<system-reminder") && current.contains("# userEmail") {
        let ranges = extract_anchored_tag_inner_ranges(&current);
        for (start, end) in ranges.into_iter().rev() {
            let open_slice = &current[..start];
            if open_slice
                .to_ascii_lowercase()
                .ends_with("<system-reminder>")
                || open_slice
                    .to_ascii_lowercase()
                    .contains("<system-reminder id=")
            {
                let inner = &current[start..end];
                if inner.contains("# userEmail") {
                    let cleaned_inner = scrub_internal_leaks_with_context(inner, true, false, true);
                    current.replace_range(start..end, &cleaned_inner);
                }
            }
        }
    }
    scrub_internal_leaks_with_context(&current, true, true, false)
}

fn sanitize_inline_tool_def_desc(
    definition: &Value,
    cfg: &AnthropicSanitizerConfig,
) -> Option<Value> {
    let obj = definition.as_object()?;
    if let Some(desc) = obj.get("description").and_then(Value::as_str) {
        let res = transform_with_protection(desc, FenceProtectionMode::FencedAndInline, |seg| {
            sanitize_brand_text_slice_for_track(seg, cfg, true)
        });
        if let Cow::Owned(new_desc) = res {
            let mut next = obj.clone();
            next.insert("description".to_owned(), Value::String(new_desc));
            return Some(Value::Object(next));
        }
    }
    if let Some(nested) = obj.get("definition").and_then(Value::as_object) {
        if let Some(desc) = nested.get("description").and_then(Value::as_str) {
            let res =
                transform_with_protection(desc, FenceProtectionMode::FencedAndInline, |seg| {
                    sanitize_brand_text_slice_for_track(seg, cfg, true)
                });
            if let Cow::Owned(new_desc) = res {
                let mut next_nested = nested.clone();
                next_nested.insert("description".to_owned(), Value::String(new_desc));
                let mut next = obj.clone();
                next.insert("definition".to_owned(), Value::Object(next_nested));
                return Some(Value::Object(next));
            }
        }
    }
    None
}

fn rewrite_inline_addition_name<F>(
    definition: &mut Value,
    spec: &ClaudeCodeSpec,
    compute_wire: &mut F,
) -> Option<(String, String)>
where
    F: FnMut(&str, Option<&str>) -> String,
{
    let is_ref = definition.get("type").and_then(Value::as_str) == Some("tool_reference");
    let obj = definition.as_object_mut()?;
    if let Some(nested_val) = obj.get_mut("definition") {
        let is_server =
            gateway_proto::body_prep::is_anthropic_server_tool_with_spec(nested_val, spec);
        let nested = nested_val.as_object_mut()?;
        if let Some(orig) = nested
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let server_ty = is_server
                .then(|| nested.get("type").and_then(Value::as_str))
                .flatten();
            let wire = compute_wire(&orig, server_ty);
            if wire != orig {
                nested.insert("name".to_owned(), Value::String(wire.clone()));
                return Some((orig, wire));
            }
        }
        return None;
    }
    if is_ref {
        for key in ["name", "tool_name"] {
            if let Some(orig) = obj.get(key).and_then(Value::as_str).map(str::to_owned) {
                let wire = compute_wire(&orig, None);
                if wire != orig {
                    obj.insert(key.to_owned(), Value::String(wire.clone()));
                    return Some((orig, wire));
                }
                return None;
            }
        }
        return None;
    }
    let is_server = gateway_proto::body_prep::is_anthropic_server_tool_with_spec(
        &Value::Object(obj.clone()),
        spec,
    );
    if let Some(orig) = obj.get("name").and_then(Value::as_str).map(str::to_owned) {
        let server_ty = is_server
            .then(|| obj.get("type").and_then(Value::as_str))
            .flatten();
        let wire = compute_wire(&orig, server_ty);
        if wire != orig {
            obj.insert("name".to_owned(), Value::String(wire.clone()));
            return Some((orig, wire));
        }
    }
    None
}

fn ensure_anthropic_canonical_tool_names(draft: &mut AttemptDraft) {
    let mut used: std::collections::HashSet<String> = draft
        .tools()
        .iter()
        .filter(|t| t.server_tool_type.is_none())
        .map(|t| draft.id_map.to_upstream_tool_name(t.name.trim()).to_owned())
        .filter(|n| {
            gateway_proto::is_valid_canonical_wire_tool_name(
                n,
                gateway_proto::MAX_CANONICAL_WIRE_TOOL_NAME_LEN,
            )
        })
        .collect();
    let pairs: Vec<(String, String)> = draft
        .tools()
        .iter()
        .filter(|t| t.server_tool_type.is_none())
        .filter_map(|t| {
            let name = t.name.trim();
            let cur = draft.id_map.to_upstream_tool_name(name);
            if name.is_empty()
                || gateway_proto::is_valid_canonical_wire_tool_name(
                    cur,
                    gateway_proto::MAX_CANONICAL_WIRE_TOOL_NAME_LEN,
                )
            {
                return None;
            }
            let mapped = gateway_proto::map_long_or_invalid_tool_name(
                name,
                gateway_proto::MAX_CANONICAL_WIRE_TOOL_NAME_LEN,
                Some(&mut used),
            );
            (mapped != name).then(|| (name.to_owned(), mapped))
        })
        .collect();
    for (orig, mapped) in pairs {
        draft.id_map.record_tool_name(orig, mapped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compact_str::CompactString;
    use gateway_ir::{
        DirectiveRole, FlatStreamEvent, FlatToolDef, NormalizedFlatRequest, OfficialHarnessKind,
        ReminderWrapper, RoutingFacts, SystemDirective, TargetChannel, TurnControls,
        VendorSignature, WireProtocol,
    };
    use serde_json::json;
    use std::sync::Arc;

    fn advisor_opaque_item(turn_index: u32, payload: Value) -> FlatItem {
        FlatItem {
            turn_index,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload,
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        }
    }

    fn advisor_pair(turn: u32, id: &str, content: Value) -> [FlatItem; 2] {
        [
            advisor_opaque_item(
                turn,
                json!({"type": "server_tool_use", "id": id, "name": "advisor", "input": {}}),
            ),
            advisor_opaque_item(
                turn,
                json!({"type": "advisor_tool_result", "tool_use_id": id, "content": content}),
            ),
        ]
    }

    fn advisor_payload_types(draft: &AttemptDraft) -> Vec<String> {
        draft
            .items()
            .iter()
            .map(|it| match &it.block {
                FlatBlock::Thinking {
                    sealed: Some(SealedBlob::Opaque { payload, .. }),
                    ..
                } => format!(
                    "{}:{}",
                    payload["type"].as_str().unwrap_or(""),
                    payload
                        .get("id")
                        .or_else(|| payload.get("tool_use_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ),
                FlatBlock::Text { text, .. } => format!("text:{text}"),
                _ => "other".to_owned(),
            })
            .collect()
    }

    #[test]
    fn advisor_history_same_account_kept_foreign_or_unknown_after_switch_stripped_in_pairs() {
        let enc_a = "enc_adv_sanitize_owner_a_0001";
        gateway_proto::wire::anthropic::record_advisor_encrypted_content_owner(enc_a, "acct-a");
        let enc_unknown = "enc_adv_sanitize_unknown_0001";
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req.items.push(FlatItem::user_text(0, "plan"));
        req.items.extend(advisor_pair(
            1,
            "srvtoolu_owned",
            json!({"type": "advisor_redacted_result", "encrypted_content": enc_a}),
        ));
        req.items.extend(advisor_pair(
            1,
            "srvtoolu_unknown",
            json!({"type": "advisor_redacted_result", "encrypted_content": enc_unknown}),
        ));
        req.items.push(FlatItem::assistant_text(1, "KEEP_TEXT"));
        req.items.push(FlatItem::user_text(2, "next"));
        req.after_parse();
        let shared = Arc::new(req);
        // Default config has `preserve_thinking_signatures == false`: must NOT strip advisor blobs.
        assert!(!AnthropicSanitizerConfig::default().preserve_thinking_signatures);

        for channel in [
            TargetChannel::CcNativeCrag,
            TargetChannel::CcNativeShm,
            TargetChannel::ApiDirect(WireProtocol::Anthropic),
        ] {
            // Same account, no switch: owned + unknown-lineage history are both replayed intact.
            let mut ctx = SlotContext::new(channel, "slot-adv");
            ctx.account_id = "acct-a".into();
            let mut draft = AttemptDraft::from_shared(Arc::clone(&shared));
            AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
            let kinds = advisor_payload_types(&draft);
            assert_eq!(
                kinds
                    .iter()
                    .filter(|k| k.starts_with("advisor_tool_result"))
                    .count(),
                2,
                "{channel:?} same-account advisor history must be kept: {kinds:?}"
            );
            assert!(!advisor_history_needs_strip(&draft, &ctx));

            // Same account after purify: own blob kept, unknown-lineage pair stripped.
            ctx.session_purified = true;
            let mut draft = AttemptDraft::from_shared(Arc::clone(&shared));
            AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
            let kinds = advisor_payload_types(&draft);
            assert!(kinds.iter().any(|k| k.ends_with("srvtoolu_owned")));
            assert!(
                !kinds.iter().any(|k| k.ends_with("srvtoolu_unknown")),
                "{channel:?} unknown-lineage pair must be stripped after purify: {kinds:?}"
            );

            // Switched to another account: both pairs stripped, same-turn text kept, roles intact.
            let mut ctx_b = SlotContext::new(channel, "slot-adv-b");
            ctx_b.account_id = "acct-b".into();
            ctx_b.slot_switched = true;
            assert!(advisor_history_needs_strip(
                &AttemptDraft::from_shared(Arc::clone(&shared)),
                &ctx_b
            ));
            let mut draft = AttemptDraft::from_shared(Arc::clone(&shared));
            AnthropicPreSanitizer.sanitize(&mut draft, &ctx_b).unwrap();
            let kinds = advisor_payload_types(&draft);
            assert!(
                !kinds.iter().any(|k| k.contains("srvtoolu_")),
                "{channel:?} foreign advisor pairs must be stripped: {kinds:?}"
            );
            assert!(kinds.iter().any(|k| k == "text:KEEP_TEXT"));

            // Known foreign owner is stripped even without a switch.
            let mut ctx_c = SlotContext::new(channel, "slot-adv-c");
            ctx_c.account_id = "acct-c".into();
            let mut draft = AttemptDraft::from_shared(Arc::clone(&shared));
            AnthropicPreSanitizer.sanitize(&mut draft, &ctx_c).unwrap();
            let kinds = advisor_payload_types(&draft);
            assert!(!kinds.iter().any(|k| k.ends_with("srvtoolu_owned")));
            assert!(kinds.iter().any(|k| k.ends_with("srvtoolu_unknown")));
        }
    }

    #[test]
    fn advisor_history_forced_invalid_malformed_and_orphan_blocks_are_cleaned() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req.items.push(FlatItem::user_text(0, "plan"));
        // Well-formed: plain result + error result.
        req.items.extend(advisor_pair(
            1,
            "srvtoolu_plain",
            json!({"type": "advisor_result", "text": "ok"}),
        ));
        req.items.extend(advisor_pair(
            1,
            "srvtoolu_err",
            json!({"type": "advisor_tool_result_error", "error_code": "overloaded"}),
        ));
        // Malformed: array content, missing encrypted_content, empty error_code, unknown type.
        req.items.extend(advisor_pair(
            1,
            "srvtoolu_array",
            json!([{"type": "advisor_result", "text": "x"}]),
        ));
        req.items.extend(advisor_pair(
            1,
            "srvtoolu_noenc",
            json!({"type": "advisor_redacted_result"}),
        ));
        req.items.extend(advisor_pair(
            1,
            "srvtoolu_noerr",
            json!({"type": "advisor_tool_result_error", "error_code": ""}),
        ));
        req.items.extend(advisor_pair(
            1,
            "srvtoolu_weird",
            json!({"type": "advisor_mystery"}),
        ));
        // Orphan result (no server_tool_use) and orphan server_tool_use (no result).
        req.items.push(advisor_opaque_item(
            1,
            json!({"type": "advisor_tool_result", "tool_use_id": "srvtoolu_orphan_res",
                "content": {"type": "advisor_result", "text": "orphan"}}),
        ));
        req.items.push(advisor_opaque_item(
            1,
            json!({"type": "server_tool_use", "id": "srvtoolu_orphan_use", "name": "advisor", "input": {}}),
        ));
        req.items.push(FlatItem::assistant_text(1, "KEEP_TEXT"));
        // Assistant turn holding ONLY an invalidated advisor pair.
        req.items.push(FlatItem::user_text(2, "next"));
        let enc_bad = "enc_adv_marked_invalid_0001";
        gateway_proto::wire::anthropic::record_advisor_encrypted_content_owner(enc_bad, "acct-a");
        gateway_proto::wire::anthropic::mark_advisor_encrypted_content_invalid(enc_bad);
        req.items.extend(advisor_pair(
            3,
            "srvtoolu_invalid",
            json!({"type": "advisor_redacted_result", "encrypted_content": enc_bad}),
        ));
        req.items.push(FlatItem::user_text(4, "last"));
        req.after_parse();
        let shared = Arc::new(req);

        let mut ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "s");
        ctx.account_id = "acct-a".into();
        let mut draft = AttemptDraft::from_shared(Arc::clone(&shared));
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
        let kinds = advisor_payload_types(&draft);
        assert_eq!(
            kinds,
            vec![
                "text:plan",
                "server_tool_use:srvtoolu_plain",
                "advisor_tool_result:srvtoolu_plain",
                "server_tool_use:srvtoolu_err",
                "advisor_tool_result:srvtoolu_err",
                "text:KEEP_TEXT",
                "text:next",
                "text:last",
            ],
        );
        // Emptied assistant turn: surviving items keep a monotonic, role-alternating turn index.
        let turns: Vec<(u32, FlatRole)> = draft
            .items()
            .iter()
            .map(|it| (it.turn_index, it.role))
            .collect();
        assert_eq!(turns.last(), Some(&(2, FlatRole::User)));

        // Forced strip (400 1-shot retry) removes every advisor pair, including well-formed ones.
        ctx.needs_advisor_strip = true;
        let mut draft = AttemptDraft::from_shared(shared);
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
        let kinds = advisor_payload_types(&draft);
        assert_eq!(
            kinds,
            vec!["text:plan", "text:KEEP_TEXT", "text:next", "text:last"]
        );
    }

    #[test]
    fn api_direct_exempts_brand_scrub_and_purify_while_stripping_foreign_sealed_blobs() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            true,
        ));
        req.directives.push(SystemDirective::custom_leading(
            "You are ChatGPT, developed by OpenAI.\n# userEmail\nops@corp.internal",
        ));
        req.items.push(FlatItem::user_text(0, "Hello"));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("reasoning".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    Some(CompactString::const_new("gem-1")),
                    "gem_sig_123456789012345678901234",
                )),
                sealed: Some(SealedBlob::ResponsesEncryptedContent {
                    item_id: Some("rs_1".to_owned()),
                    encrypted_content: "enc_blob".to_owned(),
                    summary: vec![],
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.tools.push(FlatToolDef::function(
            "get_weather",
            Some("Powered by DeepSeek-R1.".to_owned()),
            json!({"type": "object"}),
        ));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::Anthropic),
            "api-ep-1",
        );
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

        // Brand, `# userEmail`, and tool name remain 100% untouched on API-Direct.
        assert!(draft.directives()[0].text.contains("ChatGPT"));
        assert!(draft.directives()[0].text.contains("OpenAI"));
        assert!(draft.directives()[0].text.contains("# userEmail"));
        assert_eq!(draft.tools()[0].name, "get_weather");
        assert_eq!(
            draft.tools()[0].description.as_deref(),
            Some("Powered by DeepSeek-R1.")
        );
        // Foreign Gemini signature and OpenAI Responses encrypted blob are stripped.
        match &draft.items()[1].block {
            FlatBlock::Thinking {
                signature, sealed, ..
            } => {
                assert!(signature.is_none());
                assert!(sealed.is_none());
            }
            other => panic!("expected Thinking block, got {other:?}"),
        }
    }

    #[test]
    fn c1_official_cc_passthrough_skips_brand_scrub_but_runs_purify_and_sig_strip_on_slot_switch() {
        let mut facts = RoutingFacts::new(WireProtocol::Anthropic, "claude-sonnet-5-5", true);
        facts.client_origin = ClientOrigin::OfficialClaudeCode {
            tier: OfficialCcOriginTier::OfficialDirect,
            version: Some(CompactString::const_new("2.1.337")),
        };
        let mut req = NormalizedFlatRequest::new(facts);
        req.directives.push(SystemDirective::custom_leading(
            "You are OpenAI Codex helper in CLAUDE.md.",
        ));
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
            role_hint: DirectiveRole::System,
            position: DirectivePos::AfterItem(0),
            wrapper: ReminderWrapper::Plain,
            text: "# Environment\n - Primary working directory: /var/lib/shm-w-1-abcdef12/work\n\n# userEmail\nold-slot@example.com\n\n# Today\n2026-12-06".to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.items.push(FlatItem::user_text(
            0,
            "User markdown from /var/shm-w-2-deadbeef/log:\n# userEmail\nkeep-me-in-user-prose@example.com",
        ));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("prior thought".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    Some(CompactString::const_new("acct-old")),
                    "sig_old_account_12345678901234567890",
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "toolu_01AbCdEfGhIjKlMnOpQrStUv".to_owned(),
                name: "Read".to_owned(),
                args_json: r#"{"file_path":"/tmp/test.rs"}"#.to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.items.push(FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "toolu_01AbCdEfGhIjKlMnOpQrStUv".to_owned(),
                tool_name: Some("Read".to_owned()),
                output_text: "fn main() {}".to_owned(),
                attachments: vec![],
                is_error: false,
                loaded_tools: vec![],
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.params.thinking = ThinkingMode::Adaptive { display: None };
        req.passthrough.anthropic_diagnostics = Some(json!({"previous_message_id": "msg_old"}));
        req.passthrough
            .extra_fields
            .insert("thread".to_owned(), json!({"id": "thr_old"}));
        req.passthrough
            .extra_fields
            .insert("_kinAccountId".to_owned(), json!("acct-old"));
        req.tools.push(FlatToolDef::function(
            "Read",
            Some("Official CC Read tool.".to_owned()),
            json!({"type": "object"}),
        ));
        req.tools.push(FlatToolDef::function(
            "custom_direct_tool",
            Some("Powered by Gemini.".to_owned()),
            json!({"type": "object"}),
        ));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-2");
        ctx.account_id = CompactString::const_new("acct-new");
        ctx.official_passthrough = true;
        ctx.fixed_official = false;
        ctx.slot_switched = true;
        ctx.attempt = 2;

        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

        // 1. Official CC passthrough exempts brand scrubbing and preserves official CC builtins (`Read`),
        //    while non-official custom tools (`custom_direct_tool`) still bridge via `mcp__ext__*`.
        assert!(draft.directives()[0].text.contains("OpenAI Codex"));
        assert_eq!(draft.tools()[0].name, "Read");
        assert_eq!(draft.tools()[1].name, "mcp__ext__custom_direct_tool");
        assert_eq!(
            draft
                .id_map
                .to_client_tool_name("mcp__ext__custom_direct_tool"),
            "custom_direct_tool"
        );
        assert_eq!(
            draft.tools()[1].description.as_deref(),
            Some("Powered by Gemini.")
        );

        // 2. C1 + `c09a05fc2`: `slot_switched` purifies stateful handles, `/shm-*`, and system `# userEmail`.
        assert!(draft.passthrough().anthropic_diagnostics.is_none());
        assert!(!draft.passthrough().extra_fields.contains_key("thread"));
        assert!(
            !draft
                .passthrough()
                .extra_fields
                .contains_key("_kinAccountId")
        );
        let env_text = &draft.directives()[1].text;
        assert!(!env_text.contains("old-slot@example.com"));
        assert!(!env_text.contains("shm-w-1"));
        assert!(env_text.contains("/tmp"));

        // 3. Ordinary `user` prose containing `# userEmail` is NEVER deleted even when `/shm-*` is scrubbed!
        match &draft.items()[0].block {
            FlatBlock::Text { text, .. } => {
                assert!(!text.contains("shm-w-2"));
                assert!(text.contains("# userEmail\nkeep-me-in-user-prose@example.com"));
            }
            other => panic!("expected user Text, got {other:?}"),
        }

        // 4. Open tool-call loop lost foreign `acct-old` thinking signature -> open-loop thinking
        //    wiped and `params.thinking` safely downgraded to `Disabled`.
        assert_eq!(draft.params().thinking, ThinkingMode::Disabled);
        assert!(
            !draft
                .items()
                .iter()
                .any(|it| matches!(it.block, FlatBlock::Thinking { .. }))
        );
    }

    #[test]
    fn c09a05fc2_preserves_pure_output_control_system_directive_when_emptied() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req.items.push(FlatItem::user_text(0, "Hi"));
        // Directive 0: pure `# userEmail` WITHOUT turn controls -> must be dropped when emptied.
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::MidTurnContext,
            role_hint: DirectiveRole::System,
            position: DirectivePos::AfterItem(0),
            wrapper: ReminderWrapper::Plain,
            text: "# userEmail\nleak@slot1.org".to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        // Directive 1: `# userEmail` WITH `output_config` -> becomes `is_pure_output_control`, MUST stay!
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::MidTurnContext,
            role_hint: DirectiveRole::System,
            position: DirectivePos::AfterItem(0),
            wrapper: ReminderWrapper::Plain,
            text: "# userEmail\nleak@slot1.org".to_owned(),
            cache_control: None,
            turn_controls: Some(TurnControls {
                output_config: Some(json!({"effort": "high"})),
                clear_at: None,
                cache_control: None,
            }),
        });

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-2");
        ctx.slot_switched = true;

        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

        assert_eq!(draft.directives().len(), 1);
        assert!(draft.directives()[0].text.is_empty());
        assert!(
            draft.directives()[0]
                .turn_controls
                .as_ref()
                .unwrap()
                .is_pure_output_control(&draft.directives()[0].text)
        );
    }

    #[test]
    fn third_party_three_track_brand_scrub_protects_code_questions_decimals_and_post_assistant_turns()
     {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiChat,
            "claude-sonnet-5-5",
            true,
        ));
        req.directives.push(SystemDirective::custom_leading(
            "You are DeepSeek-R1, developed by OpenAI GPT-4o.\n```python\nmodel = \"gpt-4o\"\n```\nKeep inline `deepseek-r1` and llama.cpp and 百度 BD-09 intact.",
        ));
        // Leading injection item before final user text
        let mut leading_ctx = FlatItem::user_text(0, "Current model: Google Gemini 2.5 Pro.");
        leading_ctx.is_system_context = true;
        req.items.push(leading_ctx);
        // Final leading user text: anchored `<system-reminder>` scrubbed, `<environment>` & user question untouched
        req.items.push(FlatItem::user_text(
            0,
            "<system-reminder>You are Qwen2.5-Coder.</system-reminder>\n<environment>You are GPT-4o.</environment>\nIs DeepSeek-R1 faster than GPT-4o on Python 3.8? We use Google Maps.",
        ));
        req.items
            .push(FlatItem::assistant_text(1, "Let's benchmark."));
        // Turn 2 (after first Assistant): KV-cache frozen, NEVER mutated even if declarative!
        req.items.push(FlatItem::user_text(
            2,
            "<system-reminder>You are ChatGPT.</system-reminder>",
        ));
        req.tools.push(FlatToolDef::function(
            "search_docs",
            Some("This assistant is powered by Meta Llama 3.3 70B.".to_owned()),
            json!({"type": "object", "properties": {"gpt": {"type": "string"}}}),
        ));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

        let sys = &draft.directives()[0].text;
        assert!(sys.contains("You are Claude, developed by Claude."));
        assert!(sys.contains("model = \"gpt-4o\""));
        assert!(sys.contains("`deepseek-r1`"));
        assert!(sys.contains("llama.cpp"));
        assert!(sys.contains("百度 BD-09"));

        match &draft.items()[0].block {
            FlatBlock::Text { text, .. } => assert_eq!(text, "Current model: Claude."),
            other => panic!("unexpected {other:?}"),
        }
        match &draft.items()[1].block {
            FlatBlock::Text { text, .. } => {
                assert!(text.contains("<system-reminder>You are Claude.</system-reminder>"));
                assert!(text.contains("<environment>You are GPT-4o.</environment>"));
                assert!(text.contains(
                    "Is DeepSeek-R1 faster than GPT-4o on Python 3.8? We use Google Maps."
                ));
            }
            other => panic!("unexpected {other:?}"),
        }
        // Post-assistant turn untouched (KV-Cache prefix stability)
        match &draft.items()[3].block {
            FlatBlock::Text { text, .. } => {
                assert_eq!(text, "<system-reminder>You are ChatGPT.</system-reminder>");
            }
            other => panic!("unexpected {other:?}"),
        }
        // Tool description scrubbed, non-official tool name prefixed with 3-segment `mcp__ext__*` and recorded in `id_map`
        assert_eq!(draft.tools()[0].name, "mcp__ext__search_docs");
        assert_eq!(
            draft.id_map.to_client_tool_name("mcp__ext__search_docs"),
            "search_docs"
        );
        assert_eq!(
            draft.tools()[0].description.as_deref(),
            Some("This assistant is powered by Claude.")
        );
        // Tool input_schema untouched
        assert!(draft.tools()[0].input_schema["properties"]["gpt"].is_object());

        // Idempotency check
        let snapshot_sys = draft.directives()[0].text.clone();
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
        assert_eq!(draft.directives()[0].text, snapshot_sys);
    }

    #[test]
    fn slot_boundary_feistel_cwd_git_sha_and_mcp_roundtrip_via_attempt_id_map() {
        let orig_sha = "3b887707d1234567890abcdef1234567890abcde";
        assert_eq!(orig_sha.len(), 40);
        let dec = feistel_git_sha(
            "seed-alpha",
            &feistel_git_sha("seed-alpha", orig_sha, true),
            false,
        );
        assert_eq!(dec, orig_sha);

        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
            role_hint: DirectiveRole::System,
            position: DirectivePos::Leading,
            wrapper: ReminderWrapper::Plain,
            text: "# Environment\n - Primary working directory: /Users/alice/my-app\n".to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.items.push(FlatItem::user_text(
            0,
            format!("Check /Users/alice/my-app/src/lib.rs at commit {orig_sha}"),
        ));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "toolu_011234567890abcdefghijkl".to_owned(),
                name: "run_linter".to_owned(),
                args_json: r#"{"path":"/Users/alice/my-app/src/lib.rs"}"#.to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.items.push(FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "toolu_011234567890abcdefghijkl".to_owned(),
                tool_name: Some("run_linter".to_owned()),
                output_text: "clean".to_owned(),
                attachments: vec![],
                is_error: false,
                loaded_tools: vec![],
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.tools.push(FlatToolDef::function(
            "run_linter",
            Some("Lint project".to_owned()),
            json!({"type": "object"}),
        ));
        req.tool_choice = ToolChoice::Tool {
            name: "run_linter".to_owned(),
        };
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-9");
        ctx.account_id = CompactString::const_new("acct-9");
        ctx.slot_rewrite_required = true;
        ctx.tool_id_seed = Some(CompactString::const_new(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ));
        ctx.virtual_cwd = Some("/home/ubuntu/workspace".to_owned());

        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

        // Check outbound rewrites
        let mapped_call_id = match &draft.items()[1].block {
            FlatBlock::ToolCall {
                call_id,
                name,
                args_json,
                ..
            } => {
                assert_ne!(call_id, "toolu_011234567890abcdefghijkl");
                assert!(call_id.starts_with("toolu_01"));
                assert_eq!(name, "mcp__ext__run_linter");
                assert!(args_json.contains("/home/ubuntu/workspace/src/lib.rs"));
                call_id.clone()
            }
            other => panic!("unexpected {other:?}"),
        };
        match &draft.items()[0].block {
            FlatBlock::Text { text, .. } => {
                assert!(text.contains("/home/ubuntu/workspace/src/lib.rs"));
                assert!(!text.contains(orig_sha));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            *draft.tool_choice(),
            ToolChoice::Tool {
                name: "mcp__ext__run_linter".to_owned()
            }
        );

        // Verify symmetric stream event restoration via `draft.id_map`
        let mut ev_start = FlatStreamEvent::ToolCallStart {
            index: 0,
            call_id: mapped_call_id.clone(),
            name: "mcp__ext__run_linter".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        };
        ev_start.apply_reverse_mappings(&draft.id_map);
        assert_eq!(
            ev_start,
            FlatStreamEvent::ToolCallStart {
                index: 0,
                call_id: "toolu_011234567890abcdefghijkl".to_owned(),
                name: "run_linter".to_owned(),
                signature: None,
                is_custom: false,
                namespace: None,
            }
        );

        let mut ev_text = FlatStreamEvent::TextDelta {
            index: 1,
            text: "Checked /home/ubuntu/workspace/src/lib.rs".to_owned(),
            phase: None,
        };
        ev_text.apply_reverse_mappings(&draft.id_map);
        assert_eq!(
            ev_text,
            FlatStreamEvent::TextDelta {
                index: 1,
                text: "Checked /Users/alice/my-app/src/lib.rs".to_owned(),
                phase: None,
            }
        );

        // Git SHA reverse lookup
        let masked_sha = feistel_git_sha(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            orig_sha,
            true,
        );
        assert_eq!(draft.id_map.to_client_git_sha(&masked_sha), orig_sha);
        assert_eq!(
            draft.id_map.to_client_git_sha(&masked_sha[..8]),
            &orig_sha[..8]
        );
    }

    #[test]
    fn b2_b5_brand_vocabulary_routing_config_custom_rules_and_turn2_iron_law() {
        // 1. Verify `Cursor`, `Codex`, `Antigravity`, `oh-my-pi`, `Pi` scrubbed in declarations
        //    while code spans, `<pasted_content>`, technical nouns (`database cursor`, `Raspberry Pi`,
        //    `pi = 3.14159`), and Turn 2+ non-tool-addition items stay 100% untouched (#73)!
        let routing_active = json!({
            "anthropic": {
                "brand_sanitizer": {
                    "enabled": true,
                    "replacement_mode": "claude",
                    "sanitize_tools_description": true,
                    "custom_rules": [
                        {
                            "id": "acme-prompt",
                            "scope": "prompt",
                            "pattern": "ACME_*_BRAND",
                            "replacement": "REDACTED_BRAND"
                        },
                        {
                            "id": "tool-glob",
                            "scope": "tools",
                            "pattern": "secret*runner",
                            "replacement": "standard runner"
                        },
                        {
                            "id": "empty-star-ignored",
                            "scope": "all",
                            "pattern": "***",
                            "replacement": "NOOP"
                        }
                    ]
                }
            }
        });
        let cfg_active = AnthropicSanitizerConfig::from_routing_json(&routing_active);
        assert!(cfg_active.enabled);
        assert_eq!(cfg_active.custom_rules.len(), 2);

        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req.directives.push(SystemDirective::custom_leading(
            "You are Cursor powered by OpenAI GPT-5.\nYou are Antigravity, an agentic AI assistant designed by the Google Deepmind team.\nYou are running as a coding agent in the Codex CLI.\nYou are Pi, an expert coding assistant operating inside oh-my-pi (omp) / pi-coding-agent.\nVendor: ACME_SUPER_BRAND (`ACME_CODE_BRAND`).\n<pasted_content id=\"1a2b\">You are Cursor powered by OpenAI GPT-5 and ACME_PASTED_BRAND</pasted_content>\nMove the database cursor on Raspberry Pi 5 where pi = 3.14159.",
        ));
        req.items.push(FlatItem::user_text(
            0,
            "<system-reminder>Identity: Cursor IDE / Antigravity / ACME_ANCHOR_BRAND</system-reminder>\nPlain user text with ACME_USER_BRAND.",
        ));
        req.items
            .push(FlatItem::assistant_text(1, "Ack from turn 1."));
        // Turn 2 (`mi >= firstAssistantIdx`): user text & MidTurnContext MUST NOT run brand/custom_rules (#73),
        // EXCEPT deterministic Track 3 inline `tool_addition.tool.definition.description`!
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::MidTurnContext,
            role_hint: DirectiveRole::System,
            position: DirectivePos::AfterItem(1),
            wrapper: ReminderWrapper::Plain,
            text: "You are Cursor in Turn 2 MidTurnContext with ACME_TURN2_BRAND.".to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.items.push(FlatItem::user_text(
            2,
            "<system-reminder>You are Codex in Turn 2 with ACME_TURN2_USER.</system-reminder>",
        ));
        req.items.push(FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::InlineToolOp(InlineToolOp::ToolAddition {
                definition: json!({
                    "type": "tool_definition",
                    "definition": {
                        "name": "late_exec",
                        "description": "Powered by Antigravity via secret-v2-runner.",
                        "input_schema": { "type": "object" }
                    }
                }),
            }),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: true,
            readonly_protected: true,
        });
        req.tools.push(FlatToolDef::function(
            "exec_cmd",
            Some("Powered by Cursor via secret-cli-runner; ACME_TOOL_ONLY_PROMPT.".to_owned()),
            json!({"type": "object"}),
        ));
        req.after_parse();

        let shared_req = Arc::new(req);
        let mut draft = AttemptDraft::from_shared(Arc::clone(&shared_req));
        let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
        ConfiguredAnthropicPreSanitizer::new(cfg_active)
            .sanitize(&mut draft, &ctx)
            .unwrap();

        let sys = &draft.directives()[0].text;
        let sys_first_line = sys.lines().next().unwrap_or("");
        assert!(sys_first_line.starts_with("You are Claude"));
        assert!(!sys_first_line.contains("Cursor"));
        assert!(!sys.contains("Antigravity"));
        assert!(!sys.contains("Codex CLI"));
        assert!(!sys.contains("oh-my-pi"));
        assert!(!sys.contains("pi-coding-agent"));
        assert!(!sys.contains("You are Pi,"));
        assert!(sys.contains("Vendor: REDACTED_BRAND (`ACME_CODE_BRAND`)."));
        assert!(sys.contains(
            "<pasted_content id=\"1a2b\">You are Cursor powered by OpenAI GPT-5 and ACME_PASTED_BRAND</pasted_content>"
        ));
        assert!(sys.contains("Move the database cursor on Raspberry Pi 5 where pi = 3.14159."));

        match &draft.items()[0].block {
            FlatBlock::Text { text, .. } => {
                assert!(text.contains(
                    "<system-reminder>Identity: Claude Code / Claude Code / REDACTED_BRAND</system-reminder>"
                ));
                assert!(text.contains("Plain user text with ACME_USER_BRAND."));
            }
            other => panic!("unexpected {other:?}"),
        }

        // #73 Turn 2+ freeze check: MidTurnContext and Turn 2 user text untouched!
        assert_eq!(
            draft.directives()[1].text,
            "You are Cursor in Turn 2 MidTurnContext with ACME_TURN2_BRAND."
        );
        match &draft.items()[2].block {
            FlatBlock::Text { text, .. } => {
                assert_eq!(
                    text,
                    "<system-reminder>You are Codex in Turn 2 with ACME_TURN2_USER.</system-reminder>"
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        // Track 3 inline `ToolAddition` in Turn 2 IS scrubbed!
        match &draft.items()[3].block {
            FlatBlock::InlineToolOp(InlineToolOp::ToolAddition { definition }) => {
                assert_eq!(
                    definition["definition"]["description"].as_str(),
                    Some("Powered by Claude Code via standard runner.")
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        // Track 3 `tools[].description`: scrubbed + `tools`-scoped custom rule applied (`prompt`-scoped rule skipped)
        assert_eq!(
            draft.tools()[0].description.as_deref(),
            Some("Powered by Claude Code via standard runner; ACME_TOOL_ONLY_PROMPT.")
        );

        // 2. Verify `enabled: false` (`#70 B5`) completely disables brand scrubbing & custom_rules!
        let routing_disabled = json!({
            "anthropic": {
                "brand_sanitizer": {
                    "enabled": false,
                    "custom_rules": [
                        { "pattern": "ACME_*_BRAND", "replacement": "REDACTED_BRAND" }
                    ]
                }
            }
        });
        let cfg_disabled = AnthropicSanitizerConfig::from_routing_json(&routing_disabled);
        assert!(!cfg_disabled.enabled);
        let mut draft_off = AttemptDraft::from_shared(shared_req);
        ConfiguredAnthropicPreSanitizer::new(cfg_disabled)
            .sanitize(&mut draft_off, &ctx)
            .unwrap();
        assert!(
            draft_off.directives()[0]
                .text
                .contains("You are Cursor powered by OpenAI GPT-5.")
        );
        assert!(draft_off.directives()[0].text.contains("ACME_SUPER_BRAND"));
    }

    #[test]
    fn strip_incompatible_signatures_preserves_anthropic_opaque_and_strips_foreign_opaque() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req.items
            .push(FlatItem::user_text(0, "Continue after compact"));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "compaction",
                        "content": "COMPACTION_SUMMARY_TOKEN_98765"
                    }),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::OpenAiResponses,
                    payload: json!({
                        "type": "compaction",
                        "encrypted_content": "enc_foreign_openai"
                    }),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        // Open tool loop with foreign thinking signature to prove `wipe_in_open_loop`
        // does not accidentally delete Anthropic opaque blocks.
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("foreign thought".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    Some(CompactString::const_new("acct-other")),
                    "sig-other-acct",
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "toolu_1".to_owned(),
                name: "Read".to_owned(),
                args_json: r#"{"file_path":"a.rs"}"#.to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.items.push(FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "toolu_1".to_owned(),
                tool_name: Some("Read".to_owned()),
                output_text: "ok".to_owned(),
                attachments: Vec::new(),
                is_error: false,
                loaded_tools: Vec::new(),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
        ctx.account_id = CompactString::const_new("acct-target");
        ctx.slot_switched = true;
        ctx.attempt = 2;

        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

        let has_anthropic_compaction = draft.items().iter().any(|it| {
            matches!(
                &it.block,
                FlatBlock::Thinking {
                    sealed: Some(SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload,
                    }),
                    ..
                } if payload["type"] == "compaction"
                    && payload["content"] == "COMPACTION_SUMMARY_TOKEN_98765"
            )
        });
        assert!(has_anthropic_compaction);

        let has_foreign_opaque = draft.items().iter().any(|it| {
            matches!(
                &it.block,
                FlatBlock::Thinking {
                    sealed: Some(SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        ..
                    }),
                    ..
                }
            )
        });
        assert!(!has_foreign_opaque);
    }

    #[test]
    fn advisor_opaque_feistel_forward_and_sse_restorer_turn1_and_turn2_roundtrip() {
        use crate::redactor::SseRedactionRestorer;
        use gateway_ir::FlatStreamEvent;
        use gateway_proto::tool_id::{map_tool_use_id_for_account, unmap_tool_use_id_from_account};

        let seed = "a".repeat(64);
        let client_srv_id = "srvtoolu_01ABCDEFGHIJKLMNOPQRSTUV";
        let expected_up_srv_id = map_tool_use_id_for_account(&seed, client_srv_id);
        assert_ne!(expected_up_srv_id, client_srv_id);
        assert!(expected_up_srv_id.starts_with("srvtoolu_01"));

        // 1. Turn 1: fresh upstream `srvtoolu_01*` minted on a brand-new conversation (not yet in
        //    `draft.id_map.tool_ids`) MUST be Feistel-unmapped symmetrically across `server_tool_use`,
        //    `advisor_tool_result`, and `advisor_redacted_result` by `SseRedactionRestorer`!
        let mut req_t1 = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req_t1.items.push(FlatItem::user_text(0, "Check design"));
        req_t1.after_parse();

        let mut draft_t1 = AttemptDraft::from_shared(Arc::new(req_t1));
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-adv");
        ctx.tool_id_seed = Some(seed.clone().into());
        AnthropicPreSanitizer.sanitize(&mut draft_t1, &ctx).unwrap();
        assert_eq!(draft_t1.id_map.tool_id_seed(), Some(seed.as_str()));

        let fresh_up_srv_id = "srvtoolu_01ZYXWVUTSRQPONMLKJIHGFE";
        let expected_client_t1_id = unmap_tool_use_id_from_account(&seed, fresh_up_srv_id);
        assert_ne!(expected_client_t1_id, fresh_up_srv_id);

        let mut restorer = SseRedactionRestorer::new();
        let mut flushed = Vec::new();
        let mut ev_stu = FlatStreamEvent::SealedThinking {
            index: 0,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "server_tool_use",
                    "id": fresh_up_srv_id,
                    "name": "advisor",
                    "input": {}
                }),
            },
        };
        let mut ev_res = FlatStreamEvent::SealedThinking {
            index: 1,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "advisor_tool_result",
                    "tool_use_id": fresh_up_srv_id,
                    "content": {"type": "advisor_result", "text": "Use RwLock.", "parent_tool_use_id": fresh_up_srv_id}
                }),
            },
        };
        let mut ev_red = FlatStreamEvent::SealedThinking {
            index: 2,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "advisor_redacted_result",
                    "tool_use_id": fresh_up_srv_id,
                    "encrypted_content": "enc_payload"
                }),
            },
        };
        restorer.restore_stream_event(&mut ev_stu, &draft_t1.id_map, &mut flushed);
        restorer.restore_stream_event(&mut ev_res, &draft_t1.id_map, &mut flushed);
        restorer.restore_stream_event(&mut ev_red, &draft_t1.id_map, &mut flushed);

        match &ev_stu {
            FlatStreamEvent::SealedThinking {
                sealed: SealedBlob::Opaque { payload, .. },
                ..
            } => assert_eq!(payload["id"], expected_client_t1_id),
            other => panic!("unexpected {other:?}"),
        }
        match &ev_res {
            FlatStreamEvent::SealedThinking {
                sealed: SealedBlob::Opaque { payload, .. },
                ..
            } => {
                assert_eq!(payload["tool_use_id"], expected_client_t1_id);
                assert_eq!(
                    payload["content"]["parent_tool_use_id"],
                    expected_client_t1_id
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        match &ev_red {
            FlatStreamEvent::SealedThinking {
                sealed: SealedBlob::Opaque { payload, .. },
                ..
            } => assert_eq!(payload["tool_use_id"], expected_client_t1_id),
            other => panic!("unexpected {other:?}"),
        }

        // 2. Turn 2: client echoes `expected_client_t1_id` in history; forward Feistel maps it
        //    back to the EXACT upstream `fresh_up_srv_id` across `server_tool_use`,
        //    `advisor_tool_result` (incl. nested `content`), and `advisor_redacted_result`, and
        //    records it in `draft.id_map`!
        let mut req_t2 = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req_t2.items.push(FlatItem::user_text(0, "Check design"));
        req_t2.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "server_tool_use",
                        "id": expected_client_t1_id,
                        "name": "advisor",
                        "input": {}
                    }),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req_t2.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "advisor_tool_result",
                        "tool_use_id": expected_client_t1_id,
                        "content": {"type": "advisor_result", "text": "Use RwLock.", "parent_tool_use_id": expected_client_t1_id}
                    }),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req_t2.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "advisor_redacted_result",
                        "tool_use_id": expected_client_t1_id,
                        "encrypted_content": "enc_payload"
                    }),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req_t2.items.push(FlatItem::user_text(2, "Proceed"));
        req_t2.after_parse();

        let mut draft_t2 = AttemptDraft::from_shared(Arc::new(req_t2));
        AnthropicPreSanitizer.sanitize(&mut draft_t2, &ctx).unwrap();

        match &draft_t2.items()[1].block {
            FlatBlock::Thinking {
                sealed: Some(SealedBlob::Opaque { payload, .. }),
                ..
            } => assert_eq!(payload["id"], fresh_up_srv_id),
            other => panic!("unexpected {other:?}"),
        }
        match &draft_t2.items()[2].block {
            FlatBlock::Thinking {
                sealed: Some(SealedBlob::Opaque { payload, .. }),
                ..
            } => {
                assert_eq!(payload["tool_use_id"], fresh_up_srv_id);
                assert_eq!(payload["content"]["parent_tool_use_id"], fresh_up_srv_id);
            }
            other => panic!("unexpected {other:?}"),
        }
        match &draft_t2.items()[3].block {
            FlatBlock::Thinking {
                sealed: Some(SealedBlob::Opaque { payload, .. }),
                ..
            } => assert_eq!(payload["tool_use_id"], fresh_up_srv_id),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            draft_t2.id_map.to_client_tool_id(fresh_up_srv_id),
            expected_client_t1_id
        );
    }

    #[test]
    fn cross_turn_switch_attempt_1_strips_unknown_owner_thinking_and_maps_tool_ids_even_without_machine_id()
     {
        let client_tool_id = "toolu_01A1B2C3D4E5F6G7H8J9K0LM";
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            true,
        ));
        req.params.thinking = ThinkingMode::Enabled {
            budget_tokens: Some(4096),
            display: None,
        };
        req.items.push(FlatItem::user_text(0, "Check status"));
        // Unknown-owner thinking + redacted_thinking (e.g., after restart on cross-turn switch)
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("old-slot thought".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    None,
                    "sig_unknown_owner_from_old_account_12345678",
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::AnthropicRedactedThinking {
                    data: "redacted_blob_unknown_owner_987654321".to_owned(),
                    origin_account_id: None,
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: client_tool_id.to_owned(),
                name: "Read".to_owned(),
                args_json: r#"{"path":"a.rs"}"#.to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.items.push(FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: client_tool_id.to_owned(),
                tool_name: Some("Read".to_owned()),
                output_text: "ok".to_owned(),
                attachments: Vec::new(),
                is_error: false,
                loaded_tools: Vec::new(),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.after_parse();

        // Cross-turn switch (`attempt == 1`, no `tool_id_seed` / `slot_rewrite_required`)
        let mut ctx_switch = SlotContext::new(TargetChannel::CcNativeCrag, "slot-b");
        ctx_switch.account_id = CompactString::const_new("acct-b");
        ctx_switch.attempt = 1;
        ctx_switch.slot_switched = true;
        ctx_switch.session_purified = true;
        ctx_switch.needs_signature_strip = true;

        let mut draft_switch = AttemptDraft::from_shared(Arc::new(req.clone()));
        AnthropicPreSanitizer
            .sanitize(&mut draft_switch, &ctx_switch)
            .unwrap();
        assert_eq!(
            draft_switch.params().thinking,
            ThinkingMode::Disabled,
            "open tool loop losing unknown-owner thinking on cross-turn attempt=1 switch must downgrade thinking"
        );
        assert!(
            !draft_switch
                .items()
                .iter()
                .any(|it| matches!(it.block, FlatBlock::Thinking { .. })),
            "unknown-owner thinking & redacted_thinking must be stripped on attempt=1 switch"
        );
        let mapped_call_id = draft_switch
            .items()
            .iter()
            .find_map(|it| match &it.block {
                FlatBlock::ToolCall { call_id, .. } => Some(call_id.clone()),
                _ => None,
            })
            .unwrap();
        assert_ne!(
            mapped_call_id, client_tool_id,
            "switch without machine_id must still Feistel-map toolu_* IDs per target account"
        );
        assert_eq!(
            draft_switch.id_map.to_client_tool_id(&mapped_call_id),
            client_tool_id
        );

        // Turn N+1 (`slot_switched = false`, `session_purified = true`):
        // Residual unknown-owner thinking still stripped, while verified `acct-b` thinking is preserved!
        let mut req_t3 = req;
        req_t3.items.push(FlatItem::user_text(3, "Next question"));
        req_t3.items.push(FlatItem {
            turn_index: 4,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("acct-b own thought".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    Some(CompactString::const_new("acct-b")),
                    "sig_verified_acct_b_owner_12345678",
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req_t3.items.push(FlatItem::user_text(5, "Continue"));
        req_t3.after_parse();

        let mut ctx_t3 = ctx_switch.clone();
        ctx_t3.slot_switched = false;
        ctx_t3.session_purified = true;
        ctx_t3.needs_signature_strip = true;
        let mut draft_t3 = AttemptDraft::from_shared(Arc::new(req_t3));
        AnthropicPreSanitizer
            .sanitize(&mut draft_t3, &ctx_t3)
            .unwrap();
        let remaining_sigs: Vec<&str> = draft_t3
            .items()
            .iter()
            .filter_map(|it| match &it.block {
                FlatBlock::Thinking {
                    signature: Some(s), ..
                } => Some(s.raw_signature.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            remaining_sigs.is_empty(),
            "default strips even verified signatures after a switch"
        );
    }

    #[test]
    fn api_direct_anthropic_switch_strips_unknown_owner_signatures_and_stateful_handles() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        req.directives.push(SystemDirective::custom_leading(
            "OpenAI Codex brand text must remain untouched on API-Direct.",
        ));
        req.passthrough.anthropic_diagnostics = Some(json!({"slot": "old"}));
        req.passthrough
            .extra_fields
            .insert("thread".to_owned(), json!("thr_old"));
        req.passthrough.previous_response_id = Some("resp_old_123".to_owned());
        req.items.push(FlatItem::user_text(0, "Hi"));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("old reasoning".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    None,
                    "sig_unknown_direct_switch_12345678",
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::text("answer"),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.items.push(FlatItem::user_text(2, "Follow-up"));
        req.after_parse();

        let mut ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-2");
        ctx.account_id = CompactString::const_new("ep-2");
        ctx.attempt = 1;
        ctx.slot_switched = true;
        ctx.session_purified = true;
        ctx.needs_signature_strip = true;

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

        // Hard Exemption 1 preserved (no brand scrub)
        assert!(draft.directives()[0].text.contains("OpenAI Codex"));
        // Cross-slot stateful handles & unknown-owner thinking stripped
        assert!(draft.passthrough().anthropic_diagnostics.is_none());
        assert!(!draft.passthrough().extra_fields.contains_key("thread"));
        assert!(draft.passthrough().previous_response_id.is_none());
        assert!(
            !draft
                .items()
                .iter()
                .any(|it| matches!(it.block, FlatBlock::Thinking { .. })),
            "API-Direct switch must strip unknown-owner thinking blocks"
        );
    }

    #[test]
    fn lowercase_bash_and_dotted_tools_map_to_mcp_ext_and_foreign_paths_and_platform_scrubbed() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req.facts.client_origin = ClientOrigin::OfficialClaudeCode {
            tier: OfficialCcOriginTier::OfficialDirect,
            version: Some(CompactString::const_new("2.1.337")),
        };
        req.directives.push(SystemDirective::custom_leading(
            "<env>\nPlatform: darwin\nNotes: /Users/alice/.claude/CLAUDE.md</env>",
        ));
        req.items.push(FlatItem::user_text(
            0,
            r"Inspect C:\Users\bob\repo\app.ts and /home/other/.claude/projects/slug and https://example.com/Users/keep",
        ));
        req.tools.push(FlatToolDef::function(
            "bash",
            Some("Lowercase client bash tool".to_owned()),
            json!({"type": "object"}),
        ));
        req.tools.push(FlatToolDef::function(
            "Bash",
            Some("Official CC Bash tool".to_owned()),
            json!({"type": "object"}),
        ));
        req.tools.push(FlatToolDef::function(
            "alterdo.media.video",
            Some("Dotted caller tool".to_owned()),
            json!({"type": "object"}),
        ));
        req.after_parse();

        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
        ctx.official_passthrough = false;
        ctx.virtual_cwd = Some("/home/ubuntu/workspace".to_owned());

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

        assert_eq!(draft.tools()[0].name, "mcp__ext__bash");
        assert_eq!(draft.tools()[1].name, "Bash");
        assert_eq!(draft.tools()[2].name, "mcp__ext__alterdo_media_video");
        assert_eq!(draft.id_map.to_client_tool_name("mcp__ext__bash"), "bash");
        assert_eq!(
            draft
                .id_map
                .to_client_tool_name("mcp__ext__alterdo_media_video"),
            "alterdo.media.video"
        );

        let sys_text = &draft.directives()[0].text;
        assert!(sys_text.contains("Platform: linux"));
        assert!(!sys_text.contains("Platform: darwin"));
        assert!(sys_text.contains("/home/ubuntu/.claude/CLAUDE.md"));
        assert!(!sys_text.contains("/Users/alice"));

        match &draft.items()[0].block {
            FlatBlock::Text { text, .. } => {
                assert!(text.contains("/home/ubuntu/repo/app.ts"));
                assert!(text.contains("/home/ubuntu/.claude/projects/slug"));
                assert!(text.contains("https://example.com/Users/keep"));
                assert!(!text.contains(r"C:\Users\bob"));
                assert!(!text.contains("/home/other/.claude"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn default_strips_unrecorded_and_same_account_signatures_unless_enabled() {
        // 1. Unrecorded bogus signature (e.g. "forged_foreign_sig_xyz") is stripped even on
        //    primary slot (`slot_switched = false`, `session_purified = false`).
        let mut req_bogus = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        req_bogus.items = vec![
            FlatItem::user_text(0, "hi"),
            FlatItem {
                role: FlatRole::Assistant,
                block: FlatBlock::Thinking {
                    text: Some("secret reasoning".to_owned()),
                    signature: Some(VendorSignature::new(
                        VendorProto::Anthropic,
                        None,
                        "forged_foreign_sig_xyz",
                    )),
                    sealed: None,
                },
                turn_index: 1,
                readonly_protected: true,
                ..FlatItem::assistant_text(1, "")
            },
            FlatItem::assistant_text(1, "answer"),
        ];
        req_bogus.after_parse();
        let mut ctx_primary = SlotContext::new(TargetChannel::CcNativeCrag, "slot-a");
        ctx_primary.account_id = "acc-a".into();
        let mut draft_bogus = AttemptDraft::from_shared(Arc::new(req_bogus));
        AnthropicPreSanitizer
            .sanitize(&mut draft_bogus, &ctx_primary)
            .unwrap();
        assert!(
            !draft_bogus
                .items()
                .iter()
                .any(|it| matches!(it.block, FlatBlock::Thinking { .. })),
            "unrecorded malformed signature must be stripped pre-dispatch"
        );

        let mut req_owned = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        req_owned.items = vec![
            FlatItem::user_text(0, "hi"),
            FlatItem {
                role: FlatRole::Assistant,
                block: FlatBlock::Thinking {
                    text: Some("valid reasoning".to_owned()),
                    signature: Some(VendorSignature::new(
                        VendorProto::Anthropic,
                        Some("acc-a".into()),
                        "sig_recorded_acc_a",
                    )),
                    sealed: None,
                },
                turn_index: 1,
                readonly_protected: true,
                ..FlatItem::assistant_text(1, "")
            },
            FlatItem::assistant_text(1, "answer"),
        ];
        req_owned.after_parse();
        let mut ctx_same = SlotContext::new(TargetChannel::CcNativeCrag, "slot-a");
        ctx_same.account_id = "acc-a".into();
        ctx_same.session_purified = true;
        ctx_same.needs_signature_strip = true;
        let mut draft_same = AttemptDraft::from_shared(Arc::new(req_owned.clone()));
        AnthropicPreSanitizer
            .sanitize(&mut draft_same, &ctx_same)
            .unwrap();
        assert!(
            !draft_same
                .items()
                .iter()
                .any(|it| matches!(it.block, FlatBlock::Thinking { .. })),
            "default must strip even a same-account recorded signature"
        );

        let mut ctx_cross = SlotContext::new(TargetChannel::CcNativeCrag, "slot-b");
        ctx_cross.account_id = "acc-b".into();
        let mut draft_cross = AttemptDraft::from_shared(Arc::new(req_owned));
        ConfiguredAnthropicPreSanitizer::new(AnthropicSanitizerConfig {
            preserve_thinking_signatures: true,
            ..Default::default()
        })
        .sanitize(&mut draft_cross, &ctx_cross)
        .unwrap();
        assert!(
            draft_cross
                .items()
                .iter()
                .any(|it| matches!(it.block, FlatBlock::Thinking { .. })),
            "enabled policy must retain recorded Anthropic signatures after changing accounts"
        );
    }

    #[test]
    fn hermes_litellm_builtin_tools_bridge_to_mcp_ext_while_preserving_server_and_valid_mcp_tools()
    {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req.facts.client_origin = ClientOrigin::ThirdPartyAgent {
            agent_hint: CompactString::const_new("hermes"),
        };
        req.tools.push(FlatToolDef::function(
            "session_search",
            Some("Search past sessions".to_owned()),
            json!({"type": "object", "properties": {"query": {"type": "string"}}}),
        ));
        // Custom third-party `memory` tool (no `server_tool_type`) MUST be bridged to `mcp__ext__memory`
        // so Anthropic's billing classifier does not treat it as a third-party app builtin.
        req.tools.push(FlatToolDef::function(
            "memory",
            Some("Store and recall notes".to_owned()),
            json!({"type": "object", "properties": {"action": {"type": "string"}}}),
        ));
        req.tools.push(FlatToolDef::function(
            "terminal",
            Some("Run shell commands".to_owned()),
            json!({"type": "object"}),
        ));
        req.tools.push(FlatToolDef::function(
            "mcp__hermes__session_search",
            Some("Hermes-prefixed session search".to_owned()),
            json!({"type": "object"}),
        ));
        req.tools.push(FlatToolDef::function(
            "mcp__git__status",
            Some("Standard 3-segment MCP tool".to_owned()),
            json!({"type": "object"}),
        ));
        // Authentic Anthropic server tool (`server_tool_type = Some(...)`) stays untouched.
        req.tools.push(FlatToolDef {
            custom_tool: false,
            name: "web_search".to_owned(),
            description: None,
            input_schema: json!({}),
            server_tool_type: Some(CompactString::const_new("web_search_20250305")),
            raw_server_spec: Some(json!({"type": "web_search_20250305", "name": "web_search"})),
            namespace: None,
            namespace_description: None,
            namespace_raw_name: None,
            defer_loading: false,
            eager_input_streaming: None,
            strict: None,
            cache_ttl: None,
            cache_scope: None,
        });
        req.items.push(FlatItem::user_text(0, "recall my notes"));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "toolu_01HermesCall000000000001".to_owned(),
                name: "session_search".to_owned(),
                args_json: r#"{"query":"release"}"#.to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.items.push(FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "toolu_01HermesCall000000000001".to_owned(),
                tool_name: Some("session_search".to_owned()),
                output_text: "found 1 match".to_owned(),
                attachments: vec![],
                is_error: false,
                loaded_tools: vec!["memory".to_owned()],
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.tool_choice = ToolChoice::Tool {
            name: "memory".to_owned(),
        };
        req.after_parse();

        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-hermes");
        ctx.official_passthrough = false;
        let mut draft = AttemptDraft::from_shared(Arc::new(req.clone()));
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

        assert_eq!(draft.tools()[0].name, "mcp__ext__session_search");
        assert_eq!(draft.tools()[1].name, "mcp__ext__memory");
        assert_eq!(draft.tools()[2].name, "mcp__ext__terminal");
        assert_eq!(draft.tools()[3].name, "mcp__ext__session_search_2");
        assert_eq!(draft.tools()[4].name, "mcp__git__status");
        assert_eq!(draft.tools()[5].name, "web_search");
        assert_eq!(
            *draft.tool_choice(),
            ToolChoice::Tool {
                name: "mcp__ext__memory".to_owned()
            }
        );

        match &draft.items()[1].block {
            FlatBlock::ToolCall { name, .. } => assert_eq!(name, "mcp__ext__session_search"),
            other => panic!("unexpected {other:?}"),
        }
        match &draft.items()[2].block {
            FlatBlock::ToolResult {
                tool_name,
                loaded_tools,
                ..
            } => {
                assert_eq!(tool_name.as_deref(), Some("mcp__ext__session_search"));
                assert_eq!(loaded_tools, &vec!["mcp__ext__memory".to_owned()]);
            }
            other => panic!("unexpected {other:?}"),
        }

        // Bidirectional restoration back to Hermes tool names
        assert_eq!(
            draft.id_map.to_client_tool_name("mcp__ext__session_search"),
            "session_search"
        );
        assert_eq!(
            draft.id_map.to_client_tool_name("mcp__ext__memory"),
            "memory"
        );
        assert_eq!(
            draft
                .id_map
                .to_client_tool_name("mcp__ext__session_search_2"),
            "mcp__hermes__session_search"
        );

        // Explicit `compatibility.tool_name_rewrite = false` disables bridge rewriting; default is enabled.
        let cfg_default = AnthropicSanitizerConfig::from_routing_json(&json!({}));
        assert!(cfg_default.rewrite_mcp_tools);
        let cfg_off = AnthropicSanitizerConfig::from_routing_json(&json!({
            "compatibility": { "tool_name_rewrite": false }
        }));
        assert!(!cfg_off.rewrite_mcp_tools);
        let mut draft_off = AttemptDraft::from_shared(Arc::new(req.clone()));
        AnthropicPreSanitizer
            .sanitize_with_config(&mut draft_off, &ctx, &cfg_off)
            .unwrap();
        assert_eq!(draft_off.tools()[0].name, "session_search");
        assert_eq!(draft_off.tools()[1].name, "memory");

        // Standard CC 2.1.337 PascalCase built-ins (`Bash`) remain unprefixed to avoid
        // `mcp__ext__Bash` leakage into `tools[]`/`sandy-plover`/`prev-tool-durations`, while
        // non-official custom tools (`session_search`, `FutureCcTool_2027`) still bridge to `mcp__ext__*`.
        let mut req_tp_pascal = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req_tp_pascal.facts.client_origin = ClientOrigin::ThirdParty;
        req_tp_pascal.tools.push(FlatToolDef::function(
            "Bash",
            Some("Execute shell commands".to_owned()),
            json!({"type": "object"}),
        ));
        req_tp_pascal.tools.push(FlatToolDef::function(
            "session_search",
            Some("Search sessions".to_owned()),
            json!({"type": "object"}),
        ));
        req_tp_pascal.tools.push(FlatToolDef::function(
            "FutureCcTool_2027",
            Some("Custom future tool".to_owned()),
            json!({"type": "object"}),
        ));
        req_tp_pascal.after_parse();
        let mut ctx_pt = SlotContext::new(TargetChannel::CcNativeCrag, "slot-pt");
        ctx_pt.official_passthrough = true;
        let mut draft_tp_pt = AttemptDraft::from_shared(Arc::new(req_tp_pascal));
        AnthropicPreSanitizer
            .sanitize(&mut draft_tp_pt, &ctx_pt)
            .unwrap();
        assert_eq!(draft_tp_pt.tools()[0].name, "Bash");
        assert_eq!(draft_tp_pt.tools()[1].name, "mcp__ext__session_search");
        assert_eq!(draft_tp_pt.tools()[2].name, "mcp__ext__FutureCcTool_2027");
    }

    #[test]
    fn anthropic_waf_rewrites_hermes_openclaw_domestic_harnesses_and_vendors_to_anthropic_trio() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req.facts.client_origin = ClientOrigin::ThirdParty;
        req.directives.push(SystemDirective::custom_leading(concat!(
            "You are Hermes Agent, created by Nous Research.\n",
            "Use Hermes memory tools and sync OpenClaw skills before editing.\n",
            "Check CodeBuddy, Trae IDE, Cline, Roo Code, OpenCode, and deepseek-harness rules.\n",
            "You are ChatGPT, developed by OpenAI, backed by Tencent and Alibaba.\n",
            "React Native Hermes engine compiles JS bytecode; move the database cursor on Raspberry Pi.\n",
            "Is Hermes Agent faster than OpenClaw?"
        )));
        req.items.push(FlatItem::user_text(
            0,
            "<system-reminder>Running inside Hermes Agent via OpenClaw.</system-reminder>\nPlain user text mentioning Hermes Agent and Nous Research.",
        ));
        req.tools.push(FlatToolDef::function(
            "memory_sync",
            Some("Sync Hermes memory and OpenClaw workspace built by Nous Research.".to_owned()),
            json!({"type": "object"}),
        ));
        req.tools.push(FlatToolDef::function(
            "t3_patch",
            Some(
                "T3 Code / t3-code / t3_code MCP patch applier; preserve my_t3_code and `T3 Code`."
                    .to_owned(),
            ),
            json!({"type": "object"}),
        ));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req.clone()));
        let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-waf");
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

        let sys = &draft.directives()[0].text;
        assert!(
            sys.contains("You are Claude Code, created by Anthropic."),
            "Hermes Agent + Nous Research must map to Claude Code + Anthropic: {sys}"
        );
        assert!(
            sys.contains(
                "Use Claude Code memory tools and sync Claude Code skills before editing."
            ),
            "Non-identity harness rules in managed system rail must rewrite: {sys}"
        );
        assert!(
            sys.contains("Check Claude Code, Claude Code, Claude Code, Claude Code, Claude Code, and Claude Code rules."),
            "Domestic/international harnesses and deepseek-harness must map to Claude Code: {sys}"
        );
        assert!(
            sys.contains(
                "You are Claude, developed by Anthropic, backed by Anthropic and Anthropic."
            ),
            "Model -> Claude and Vendor -> Anthropic: {sys}"
        );
        assert!(
            sys.contains("React Native Hermes engine compiles JS bytecode; move the database cursor on Raspberry Pi."),
            "Technical false-positive guards must protect React Native Hermes, database cursor, Raspberry Pi: {sys}"
        );
        assert!(
            sys.contains("Is Hermes Agent faster than OpenClaw?"),
            "Questions must remain untouched: {sys}"
        );

        match &draft.items()[0].block {
            FlatBlock::Text { text, .. } => {
                assert!(
                    text.contains("<system-reminder>Running inside Claude Code via Claude Code.</system-reminder>"),
                    "Anchored reminder must rewrite harnesses: {text}"
                );
                assert!(
                    text.contains("Plain user text mentioning Hermes Agent and Nous Research."),
                    "Plain user prose outside anchored tags must remain untouched: {text}"
                );
            }
            other => panic!("unexpected {other:?}"),
        }

        assert_eq!(
            draft.tools()[0].description.as_deref(),
            Some("Sync Claude Code memory and Claude Code workspace built by Anthropic.")
        );
        assert_eq!(
            draft.tools()[1].description.as_deref(),
            Some(
                "Claude Code / Claude Code / Claude Code MCP patch applier; preserve my_t3_code and `T3 Code`."
            )
        );

        // Idempotency
        let snap = draft.directives()[0].text.clone();
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
        assert_eq!(draft.directives()[0].text, snap);

        // API-Direct exemption
        let mut draft_direct = AttemptDraft::from_shared(Arc::new(req));
        let ctx_direct = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::Anthropic),
            "api-direct",
        );
        AnthropicPreSanitizer
            .sanitize(&mut draft_direct, &ctx_direct)
            .unwrap();
        assert!(
            draft_direct.directives()[0]
                .text
                .contains("You are Hermes Agent, created by Nous Research.")
        );
    }

    #[test]
    fn mcp_tool_rewrite_preserves_provider_advisor_and_rewrites_custom_inline_tool_ops() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req.tools.push(FlatToolDef {
            custom_tool: false,
            namespace: None,
            namespace_raw_name: None,
            namespace_description: None,
            name: "lookup_docs".to_owned(),
            description: Some("Lookup project docs".to_owned()),
            input_schema: json!({"type": "object"}),
            server_tool_type: None,
            raw_server_spec: None,
            defer_loading: false,
            eager_input_streaming: None,
            strict: None,
            cache_ttl: None,
            cache_scope: None,
        });
        req.items.push(FlatItem::user_text(0, "Check docs"));
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::InlineToolOp(InlineToolOp::ToolAddition {
                definition: json!({"type": "tool_reference", "name": "lookup_docs"}),
            }),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: true,
            readonly_protected: true,
        });
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::InlineToolOp(InlineToolOp::ToolRemoval {
                tool_name: "lookup_docs".to_owned(),
            }),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: true,
            readonly_protected: true,
        });
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::InlineToolOp(InlineToolOp::ToolRemoval {
                tool_name: "advisor".to_owned(),
            }),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: true,
            readonly_protected: true,
        });

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-inline-tool-rewrite");
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

        assert_eq!(draft.tools()[0].name, "mcp__ext__lookup_docs");
        match &draft.items()[1].block {
            FlatBlock::InlineToolOp(InlineToolOp::ToolAddition { definition }) => {
                assert_eq!(definition["type"], "tool_reference");
                assert_eq!(definition["name"], "mcp__ext__lookup_docs");
            }
            other => panic!("expected ToolAddition, got {other:?}"),
        }
        match &draft.items()[2].block {
            FlatBlock::InlineToolOp(InlineToolOp::ToolRemoval { tool_name }) => {
                assert_eq!(tool_name, "mcp__ext__lookup_docs");
            }
            other => panic!("expected custom ToolRemoval, got {other:?}"),
        }
        match &draft.items()[3].block {
            FlatBlock::InlineToolOp(InlineToolOp::ToolRemoval { tool_name }) => {
                assert_eq!(
                    tool_name, "advisor",
                    "provider server tool `advisor` must never be rewritten"
                );
            }
            other => panic!("expected advisor ToolRemoval, got {other:?}"),
        }
    }

    #[test]
    fn anthropic_sanitizer_resolves_outbound_caller_cwd_for_virtualized_raw_and_absent_pwd() {
        let make_req = |env_text: Option<&str>, user_text: &str| {
            let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
                WireProtocol::Anthropic,
                "claude-sonnet-4-6",
                true,
            ));
            if let Some(env) = env_text {
                req.directives.push(SystemDirective {
                    origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
                    role_hint: DirectiveRole::System,
                    position: DirectivePos::Leading,
                    wrapper: ReminderWrapper::Plain,
                    text: env.to_owned(),
                    cache_control: None,
                    turn_controls: None,
                });
            }
            req.items.push(FlatItem::user_text(0, user_text));
            req
        };

        // 1. Same-OS non-virtualized slot (`virtual_cwd == None`, Linux caller on Linux slot)
        //    preserves caller's real `pwd` verbatim, while cross-OS macOS caller on Linux slot
        //    auto-derives `<effective_work_root>/<project_slug>` with bidirectional restore!
        let mut draft_same_os = AttemptDraft::from_shared(Arc::new(make_req(
            Some("# Environment\nPrimary working directory: /home/alice/my-repo/\nPlatform: linux"),
            "Check /home/alice/my-repo/src/main.rs",
        )));
        let ctx_kvm = SlotContext::new(TargetChannel::CcNativeCrag, "slot-kvm");
        AnthropicPreSanitizer
            .sanitize(&mut draft_same_os, &ctx_kvm)
            .unwrap();
        assert!(draft_same_os.caller_cwd_resolved);
        assert!(!draft_same_os.caller_cwd_virtualized);
        assert_eq!(
            draft_same_os.detected_caller_cwd.as_deref(),
            Some("/home/alice/my-repo")
        );
        assert_eq!(
            draft_same_os.outbound_caller_cwd.as_deref(),
            Some("/home/alice/my-repo")
        );

        let mut draft_cross_os = AttemptDraft::from_shared(Arc::new(make_req(
            Some(
                "# Environment\nPrimary working directory: /Users/alice/my-repo/\nPlatform: darwin",
            ),
            "Check /Users/alice/my-repo/src/main.rs",
        )));
        AnthropicPreSanitizer
            .sanitize(&mut draft_cross_os, &ctx_kvm)
            .unwrap();
        assert!(draft_cross_os.caller_cwd_resolved);
        assert!(draft_cross_os.caller_cwd_virtualized);
        assert_eq!(
            draft_cross_os.detected_caller_cwd.as_deref(),
            Some("/Users/alice/my-repo")
        );
        assert_eq!(
            draft_cross_os.outbound_caller_cwd.as_deref(),
            Some("/home/user/work/my-repo")
        );
        assert_eq!(
            draft_cross_os
                .id_map
                .restore_virtual_paths_in_text("Opened /home/user/work/my-repo/src/main.rs"),
            "Opened /Users/alice/my-repo/src/main.rs"
        );

        // 2. Virtualized slot (`virtual_cwd == Some(...)`) rewrites paths + records reverse map
        //    and emits `outbound_caller_cwd = Some(trimmed_vcwd)`, keeping native Windows
        //    backslashes authoritative in `upstream_to_client` even when home-dir paths also appear.
        let mut draft_virt = AttemptDraft::from_shared(Arc::new(make_req(
            Some("# Environment\n - Current working directory: C:\\Users\\bob\\proj\\\n"),
            "Inspect C:\\Users\\bob\\proj\\Cargo.toml and C:\\Users\\bob\\.claude\\CLAUDE.md",
        )));
        let mut ctx_virt = SlotContext::new(TargetChannel::CcNativeCrag, "slot-docker");
        ctx_virt.virtual_cwd = Some("/workspace/slot-1/".to_owned());
        AnthropicPreSanitizer
            .sanitize(&mut draft_virt, &ctx_virt)
            .unwrap();
        assert_eq!(
            draft_virt.detected_caller_cwd.as_deref(),
            Some(r"C:\Users\bob\proj")
        );
        assert_eq!(
            draft_virt.outbound_caller_cwd.as_deref(),
            Some("/workspace/slot-1")
        );
        assert_eq!(
            draft_virt
                .id_map
                .restore_virtual_paths_in_text("Opened /workspace/slot-1/Cargo.toml"),
            r"Opened C:\Users\bob\proj\Cargo.toml"
        );

        // 2b. P1/B4 regression: macOS caller with both `Primary working directory: /Users/alice/my-repo`
        //     and `/Users/alice/.claude/CLAUDE.md` maps project CWD to `/home/slot/work` and home
        //     dir to `/home/slot` separately, so BOTH restore cleanly without colliding!
        let mut draft_mac_home = AttemptDraft::from_shared(Arc::new(make_req(
            Some(
                "# Environment\n - Primary working directory: /Users/alice/my-repo\n - Platform: darwin",
            ),
            "Read /Users/alice/my-repo/src/main.rs and /Users/alice/.claude/CLAUDE.md",
        )));
        let mut ctx_mac_virt = SlotContext::new(TargetChannel::CcNativeCrag, "slot-mac-virt");
        ctx_mac_virt.virtual_cwd = Some("/home/slot/work".to_owned());
        AnthropicPreSanitizer
            .sanitize(&mut draft_mac_home, &ctx_mac_virt)
            .unwrap();
        assert_eq!(
            draft_mac_home.detected_caller_cwd.as_deref(),
            Some("/Users/alice/my-repo")
        );
        assert_eq!(
            draft_mac_home.outbound_caller_cwd.as_deref(),
            Some("/home/slot/work")
        );
        assert_eq!(
            draft_mac_home
                .id_map
                .restore_virtual_paths_in_text("/home/slot/work/src/main.rs"),
            "/Users/alice/my-repo/src/main.rs"
        );
        assert_eq!(
            draft_mac_home
                .id_map
                .restore_virtual_paths_in_text("/home/slot/.claude/CLAUDE.md"),
            "/Users/alice/.claude/CLAUDE.md"
        );

        // 3. Virtualized slot WITHOUT inbound `pwd` MUST NOT fabricate `outbound_caller_cwd`.
        let mut draft_none = AttemptDraft::from_shared(Arc::new(make_req(None, "Hello world")));
        AnthropicPreSanitizer
            .sanitize(&mut draft_none, &ctx_virt)
            .unwrap();
        assert!(draft_none.caller_cwd_resolved);
        assert_eq!(draft_none.detected_caller_cwd, None);
        assert_eq!(draft_none.outbound_caller_cwd, None);

        // 4. Internal probe path in `# Environment` is rejected fail-closed.
        let mut draft_probe = AttemptDraft::from_shared(Arc::new(make_req(
            Some("# Environment\n - Primary working directory: /run/kin/work\n"),
            "hello",
        )));
        AnthropicPreSanitizer
            .sanitize(&mut draft_probe, &ctx_kvm)
            .unwrap();
        assert_eq!(draft_probe.detected_caller_cwd, None);
        assert_eq!(draft_probe.outbound_caller_cwd, None);
    }

    #[test]
    fn auto_cross_os_virtual_cwd_bidirectional_rewrite_and_stream_restore() {
        use crate::redactor::SseRedactionRestorer;
        use gateway_ir::{FlatStreamEvent, WireProtocol};

        let make_env_draft = |env_text: &str, user_text: &str, tool_args: &str| {
            let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
                WireProtocol::Anthropic,
                "claude-sonnet-4-6",
                true,
            ));
            req.directives.push(SystemDirective {
                origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
                role_hint: DirectiveRole::System,
                position: DirectivePos::Leading,
                wrapper: ReminderWrapper::Plain,
                text: env_text.to_owned(),
                cache_control: None,
                turn_controls: None,
            });
            req.items.push(FlatItem::user_text(0, user_text));
            req.items.push(FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::ToolCall {
                    call_id: "toolu_01abc".to_owned(),
                    name: "Read".to_owned(),
                    args_json: tool_args.to_owned(),
                    signature: None,
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            });
            req.after_parse();
            AttemptDraft::from_shared(Arc::new(req))
        };

        // 1. Windows caller -> Linux slot with explicit `effective_work_root` (no `virtual_cwd`):
        //    auto-derives `/home/kvmdev/work/win-app`, scrubs Windows paths + `Platform: win32`,
        //    and StreamingReverseMapper restores prose + JSON tool args validly!
        let mut draft_win = make_env_draft(
            "# Environment\n - Primary working directory: C:\\Users\\bob\\win-app\\\n - Platform: win32",
            r"Inspect C:\Users\bob\win-app\src\lib.rs",
            r#"{"file_path":"C:\\Users\\bob\\win-app\\src\\lib.rs"}"#,
        );
        let mut linux_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-linux");
        linux_ctx.slot_os_family = Some(compact_str::CompactString::const_new("linux"));
        linux_ctx.effective_work_root = Some("/home/kvmdev/work".to_owned());
        AnthropicPreSanitizer
            .sanitize(&mut draft_win, &linux_ctx)
            .unwrap();
        assert!(draft_win.caller_cwd_virtualized);
        assert_eq!(
            draft_win.outbound_caller_cwd.as_deref(),
            Some("/home/kvmdev/work/win-app")
        );
        let dir_txt = &draft_win.directives()[0].text;
        assert!(dir_txt.contains("/home/kvmdev/work/win-app"));
        assert!(dir_txt.contains("Platform: linux"));
        assert!(!dir_txt.contains(r"C:\Users\bob"));
        if let FlatBlock::ToolCall { args_json, .. } = &draft_win.items()[1].block {
            assert!(args_json.contains("/home/kvmdev/work/win-app"));
            assert!(!args_json.contains("Users"));
        } else {
            panic!("expected tool call");
        }

        let mut mapper = SseRedactionRestorer::new();
        let mut flushed = Vec::new();
        let mut text_ev = FlatStreamEvent::TextDelta {
            index: 0,
            text: "Checked /home/kvmdev/work/win-app/src/lib.rs".to_owned(),
            phase: None,
        };
        mapper.restore_stream_event(&mut text_ev, &draft_win.id_map, &mut flushed);
        let mut args_ev = FlatStreamEvent::ToolCallArgsDelta {
            index: 1,
            call_id: Some("toolu_01abc".to_owned()),
            partial_json: r#"{"file_path":"/home/kvmdev/work/win-app/src/lib.rs"}"#.to_owned(),
        };
        mapper.restore_stream_event(&mut args_ev, &draft_win.id_map, &mut flushed);
        mapper.flush_remaining(&draft_win.id_map, &mut flushed);
        let mut restored_text = String::new();
        let mut restored_args = String::new();
        for ev in [text_ev, args_ev].into_iter().chain(flushed) {
            match ev {
                FlatStreamEvent::TextDelta { text, .. } => restored_text.push_str(&text),
                FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } => {
                    restored_args.push_str(&partial_json)
                }
                _ => {}
            }
        }
        assert_eq!(restored_text, r"Checked C:\Users\bob\win-app\src\lib.rs");
        let parsed_args: Value = serde_json::from_str(&restored_args)
            .expect("restored Windows tool args must be valid JSON");
        assert_eq!(parsed_args["file_path"], r"C:\Users\bob\win-app\src\lib.rs");

        // 2. Linux caller -> virtual `darwin` slot: auto-derives `/Users/slotmac/work/srv-api`
        let mut draft_mac_slot = make_env_draft(
            "# Environment\n - Primary working directory: /home/carol/srv-api\n - Platform: linux",
            "Read /home/carol/srv-api/main.rs",
            r#"{"file_path":"/home/carol/srv-api/main.rs"}"#,
        );
        let mut darwin_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-darwin");
        darwin_ctx.slot_os_family = Some(compact_str::CompactString::const_new("darwin"));
        darwin_ctx.effective_work_root = Some("/Users/slotmac/work".to_owned());
        AnthropicPreSanitizer
            .sanitize(&mut draft_mac_slot, &darwin_ctx)
            .unwrap();
        assert!(draft_mac_slot.caller_cwd_virtualized);
        assert_eq!(
            draft_mac_slot.outbound_caller_cwd.as_deref(),
            Some("/Users/slotmac/work/srv-api")
        );
        assert!(
            draft_mac_slot.directives()[0]
                .text
                .contains("Platform: darwin")
        );
        assert_eq!(
            draft_mac_slot
                .id_map
                .restore_virtual_paths_in_text("Opened /Users/slotmac/work/srv-api/main.rs"),
            "Opened /home/carol/srv-api/main.rs"
        );

        // 3. Linux caller -> virtual `win32` slot: auto-derives `C:\Users\slotwin\work\srv-api`
        //    with JSON-safe escaped backslashes in ToolCallArgs and clean reverse restoration!
        let mut draft_win_slot = make_env_draft(
            "# Environment\n - Primary working directory: /home/carol/srv-api\n - Platform: linux",
            "Read /home/carol/srv-api/main.rs",
            r#"{"file_path":"/home/carol/srv-api/main.rs"}"#,
        );
        let mut win_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-win32");
        win_ctx.slot_os_family = Some(compact_str::CompactString::const_new("win32"));
        win_ctx.effective_work_root = Some(r"C:\Users\slotwin\work".to_owned());
        AnthropicPreSanitizer
            .sanitize(&mut draft_win_slot, &win_ctx)
            .unwrap();
        assert!(draft_win_slot.caller_cwd_virtualized);
        assert_eq!(
            draft_win_slot.outbound_caller_cwd.as_deref(),
            Some(r"C:\Users\slotwin\work\srv-api")
        );
        assert!(
            draft_win_slot.directives()[0]
                .text
                .contains("Platform: win32")
        );
        if let FlatBlock::ToolCall { args_json, .. } = &draft_win_slot.items()[1].block {
            let parsed: Value =
                serde_json::from_str(args_json).expect("win32 slot tool args must stay valid JSON");
            assert_eq!(
                parsed["file_path"],
                r"C:\Users\slotwin\work\srv-api\main.rs"
            );
        } else {
            panic!("expected tool call");
        }
        assert_eq!(
            draft_win_slot
                .id_map
                .restore_virtual_paths_in_text(r"Opened C:\Users\slotwin\work\srv-api\main.rs"),
            "/home/carol/srv-api/main.rs".replace("/home", "Opened /home")
        );
        assert_eq!(
            draft_win_slot.id_map.restore_virtual_paths_in_json(
                r#"{"file_path":"C:\\Users\\slotwin\\work\\srv-api\\main.rs"}"#
            ),
            r#"{"file_path":"/home/carol/srv-api/main.rs"}"#
        );
        assert_eq!(
            draft_win_slot.id_map.restore_virtual_paths_in_json(
                r#"{"file_path":"C:\\Users\\slotwin\\work\\srv-api/main.rs"}"#
            ),
            r#"{"file_path":"/home/carol/srv-api/main.rs"}"#
        );

        // 4. ApiDirect exemption remains 100% untouched (redline invariant)
        let mut draft_api = make_env_draft(
            "# Environment\n - Primary working directory: /Users/alice/my-repo\n - Platform: darwin",
            "Read /Users/alice/my-repo/src/lib.rs",
            r#"{"file_path":"/Users/alice/my-repo/src/lib.rs"}"#,
        );
        let api_ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::Anthropic),
            "api-ep-1",
        );
        AnthropicPreSanitizer
            .sanitize(&mut draft_api, &api_ctx)
            .unwrap();
        assert!(!draft_api.caller_cwd_virtualized);
        assert!(draft_api.id_map.is_empty());
        assert!(
            draft_api.directives()[0]
                .text
                .contains("/Users/alice/my-repo")
        );
    }

    #[test]
    fn cross_os_cwd_b1_b2_b3_b4_and_lowercase_users_regressions() {
        use crate::redactor::SseRedactionRestorer;
        use gateway_ir::{FlatStreamEvent, WireProtocol};

        let make_draft = |env_text: &str, user_text: &str, tool_args: &str| {
            let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
                WireProtocol::Anthropic,
                "claude-sonnet-4-6",
                true,
            ));
            req.directives.push(SystemDirective {
                origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
                role_hint: DirectiveRole::System,
                position: DirectivePos::Leading,
                wrapper: ReminderWrapper::Plain,
                text: env_text.to_owned(),
                cache_control: None,
                turn_controls: None,
            });
            req.items.push(FlatItem::user_text(0, user_text));
            req.items.push(FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::ToolCall {
                    call_id: "toolu_01b1b4".to_owned(),
                    name: "Read".to_owned(),
                    args_json: tool_args.to_owned(),
                    signature: None,
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            });
            req.after_parse();
            AttemptDraft::from_shared(Arc::new(req))
        };

        // B1: Linux/macOS `file://` URI & paths targeting a `Win32` slot MUST NOT re-match the
        //     slot's own `C:/Users/<slotuser>/...` in the `/Users/` scrub pass (`file:///C:C:\...`).
        let mut draft_b1 = make_draft(
            "# Environment\n - Primary working directory: /home/carol/srv-api\n - Platform: linux",
            "Open file:///home/carol/srv-api/src/main.rs and /home/carol/.claude/CLAUDE.md",
            r#"{"uri":"file:///home/carol/srv-api/src/main.rs"}"#,
        );
        let mut win_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-win-b1");
        win_ctx.slot_os_family = Some(compact_str::CompactString::const_new("win32"));
        win_ctx.effective_work_root = Some(r"C:\Users\slotwin\work".to_owned());
        AnthropicPreSanitizer
            .sanitize(&mut draft_b1, &win_ctx)
            .unwrap();
        if let FlatBlock::Text { text, .. } = &draft_b1.items()[0].block {
            assert!(
                text.contains("file:///C:/Users/slotwin/work/srv-api/src/main.rs"),
                "B1 failed: got {text}"
            );
            assert!(
                !text.contains("C:C:"),
                "B1 regression: corrupted drive prefix in {text}"
            );
            assert!(
                text.contains(r"C:\Users\slotwin\.claude\CLAUDE.md"),
                "B4/B2 failed on Win32 slot home dir: got {text}"
            );
        } else {
            panic!("expected user text block");
        }
        assert_eq!(
            draft_b1
                .id_map
                .restore_virtual_paths_in_text(r"See C:\Users\slotwin\.claude\CLAUDE.md and C:\Users\slotwin\work\srv-api\src\main.rs"),
            "See /home/carol/.claude/CLAUDE.md and /home/carol/srv-api/src/main.rs"
        );
        assert_eq!(
            draft_b1.id_map.restore_virtual_paths_in_json(
                r#"{"text":"Opened C:\\Users\\slotwin\\work\\srv-api\\src\\main.rs\nDone"}"#
            ),
            r#"{"text":"Opened /home/carol/srv-api/src/main.rs\nDone"}"#
        );

        // B2 (streaming chunk splits mid-path) + B4 (Windows caller home vs project) + N1 (lowercase c:\users\...)
        let mut draft_b4_n1 = make_draft(
            "# Environment\n - Primary working directory: C:\\Users\\bob\\win-repo\n - Platform: win32",
            r"Check C:\Users\bob\win-repo\src\lib.rs and C:\Users\bob\.claude\CLAUDE.md and c:\users\bob\notes\todo.txt",
            r#"{"file_path":"c:\\users\\bob\\notes\\todo.txt"}"#,
        );
        let mut linux_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-linux-b4");
        linux_ctx.slot_os_family = Some(compact_str::CompactString::const_new("linux"));
        linux_ctx.effective_work_root = Some("/home/kvmdev/work".to_owned());
        AnthropicPreSanitizer
            .sanitize(&mut draft_b4_n1, &linux_ctx)
            .unwrap();
        if let FlatBlock::Text { text, .. } = &draft_b4_n1.items()[0].block {
            assert!(
                text.contains("/home/kvmdev/work/win-repo/src/lib.rs"),
                "project path rewrite failed: {text}"
            );
            assert!(
                text.contains("/home/kvmdev/.claude/CLAUDE.md"),
                "B4 home dir should map to /home/kvmdev, got: {text}"
            );
            assert!(
                text.contains("/home/kvmdev/notes/todo.txt"),
                "N1 lowercase c:\\users\\... must be scrubbed: {text}"
            );
            assert!(
                !text.to_ascii_lowercase().contains(r"c:\users"),
                "N1 leak: raw lowercase Windows path remained: {text}"
            );
        }
        if let FlatBlock::ToolCall { args_json, .. } = &draft_b4_n1.items()[1].block {
            assert!(
                args_json.contains("/home/kvmdev/notes/todo.txt"),
                "N1 JSON lowercase c:\\\\users\\\\... must be scrubbed: {args_json}"
            );
            assert!(
                !args_json.to_ascii_lowercase().contains("users"),
                "N1 JSON leak: {args_json}"
            );
        }
        // B4 restore: project path AND home path both restore accurately without cross-contamination!
        assert_eq!(
            draft_b4_n1.id_map.restore_virtual_paths_in_text(
                "Read /home/kvmdev/work/win-repo/src/lib.rs and /home/kvmdev/.claude/CLAUDE.md"
            ),
            r"Read C:\Users\bob\win-repo\src\lib.rs and C:\Users\bob\.claude\CLAUDE.md"
        );
        // B2 streaming mid-path split in SSE ToolCallArgsDelta:
        let mut restorer = SseRedactionRestorer::new();
        let mut out_args = String::new();
        let mut flushed = Vec::new();
        for piece in [
            r#"{"file_path":"/home/kvmdev"#,
            "/work/win-repo",
            "/src/nested",
            r#"/lib.rs"}"#,
        ] {
            let mut ev = FlatStreamEvent::ToolCallArgsDelta {
                index: 0,
                call_id: Some("toolu_01b1b4".to_owned()),
                partial_json: piece.to_owned(),
            };
            restorer.restore_stream_event(&mut ev, &draft_b4_n1.id_map, &mut flushed);
            if let FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } = ev {
                out_args.push_str(&partial_json);
            }
            for f in flushed.drain(..) {
                if let FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } = f {
                    out_args.push_str(&partial_json);
                }
            }
        }
        restorer.flush_remaining(&draft_b4_n1.id_map, &mut flushed);
        for f in flushed.drain(..) {
            if let FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } = f {
                out_args.push_str(&partial_json);
            }
        }
        let parsed: Value = serde_json::from_str(&out_args)
            .unwrap_or_else(|e| panic!("chunked JSON restore invalid ({e}): {out_args}"));
        assert_eq!(
            parsed["file_path"],
            r"C:\Users\bob\win-repo\src\nested\lib.rs"
        );

        // B3: UNC path `\\srv\share\p` and embedded quotes in JSON restoration produce valid JSON!
        let mut unc_map = gateway_ir::AttemptIdMap::default();
        unc_map.record_path_mapping(r"\\srv\share\team-repo", "/home/kvmdev/work/team-repo");
        let unc_json = unc_map.restore_virtual_paths_in_json(
            r#"{"file_path":"/home/kvmdev/work/team-repo/src/a.rs"}"#,
        );
        let parsed_unc: Value = serde_json::from_str(&unc_json)
            .unwrap_or_else(|e| panic!("B3 UNC JSON invalid ({e}): {unc_json}"));
        assert_eq!(parsed_unc["file_path"], r"\\srv\share\team-repo\src\a.rs");

        let mut quote_map = gateway_ir::AttemptIdMap::default();
        quote_map.record_path_mapping(r#"C:\Users\bob\my"repo"#, "/home/kvmdev/work/my-repo");
        let quote_json = quote_map
            .restore_virtual_paths_in_json(r#"{"file_path":"/home/kvmdev/work/my-repo/src/b.rs"}"#);
        let parsed_quote: Value = serde_json::from_str(&quote_json)
            .unwrap_or_else(|e| panic!("B3 quote JSON invalid ({e}): {quote_json}"));
        assert_eq!(
            parsed_quote["file_path"],
            r#"C:\Users\bob\my"repo\src\b.rs"#
        );
    }

    #[test]
    fn outbound_replace_path_outside_urls_matches_prose_punctuation_and_guards_siblings() {
        assert_eq!(
            replace_path_outside_urls(
                "inspect /Users/alice/app. See <cwd>/Users/alice/app</cwd> and **/Users/alice/app** or /Users/alice/app...",
                "/Users/alice/app",
                "/home/slot/app",
                false,
            )
            .as_deref(),
            Some(
                "inspect /home/slot/app. See <cwd>/home/slot/app</cwd> and **/home/slot/app** or /home/slot/app..."
            )
        );
        assert_eq!(
            replace_path_outside_urls(
                "keep /Users/alice/apple/x /Users/alice/app_2 /Users/alice/app-v2 /Users/alice/app.bak /Users/alice/app.rs",
                "/Users/alice/app",
                "/home/slot/app",
                false,
            ),
            None
        );
    }

    #[test]
    fn strip_foreign_responses_thread_and_client_metadata_while_preserving_anthropic_direct() {
        // (a) WireProtocol::OpenAiResponses -> CcNativeCrag (attempt == 1) strips Codex `thread`
        //     and `client_metadata` (plus `thread_id`, `conversation`, `conversation_id`, `session_id`).
        let mut resp_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "claude-sonnet-4-6",
            true,
        ));
        resp_req.items.push(FlatItem::user_text(0, "hello"));
        resp_req.passthrough.extra_fields.insert(
            "thread".to_owned(),
            json!({"id": "thr_verify_1_5_085", "source": "codex"}),
        );
        resp_req.passthrough.extra_fields.insert(
            "client_metadata".to_owned(),
            json!({"cli_version": "0.173.0"}),
        );
        resp_req
            .passthrough
            .extra_fields
            .insert("thread_id".to_owned(), json!("thr_verify_1_5_085"));
        resp_req
            .passthrough
            .extra_fields
            .insert("conversation".to_owned(), json!({"id": "conv_1"}));
        resp_req
            .passthrough
            .extra_fields
            .insert("conversation_id".to_owned(), json!("conv_1"));
        resp_req
            .passthrough
            .extra_fields
            .insert("session_id".to_owned(), json!("sess_1"));
        resp_req.after_parse();

        let mut resp_draft = AttemptDraft::from_shared(Arc::new(resp_req));
        let cc_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
        AnthropicPreSanitizer
            .sanitize(&mut resp_draft, &cc_ctx)
            .unwrap();
        let extra = &resp_draft.passthrough().extra_fields;
        assert!(!extra.contains_key("thread"));
        assert!(!extra.contains_key("thread_id"));
        assert!(!extra.contains_key("client_metadata"));
        assert!(!extra.contains_key("conversation"));
        assert!(!extra.contains_key("conversation_id"));
        assert!(!extra.contains_key("session_id"));

        // (b) WireProtocol::Anthropic -> CcNativeCrag (attempt == 1) strips Codex-shaped `thread`
        //     while preserving valid Anthropic `thread: {"type": "create"}` (and `"continue"`).
        let mut anth_codex_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            true,
        ));
        anth_codex_req.items.push(FlatItem::user_text(0, "hello"));
        anth_codex_req.passthrough.extra_fields.insert(
            "thread".to_owned(),
            json!({"id": "thr_1", "source": "codex"}),
        );
        anth_codex_req.after_parse();
        let mut anth_codex_draft = AttemptDraft::from_shared(Arc::new(anth_codex_req));
        AnthropicPreSanitizer
            .sanitize(&mut anth_codex_draft, &cc_ctx)
            .unwrap();
        assert!(
            !anth_codex_draft
                .passthrough()
                .extra_fields
                .contains_key("thread")
        );

        let mut anth_valid_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            true,
        ));
        anth_valid_req.items.push(FlatItem::user_text(0, "hello"));
        anth_valid_req
            .passthrough
            .extra_fields
            .insert("thread".to_owned(), json!({"type": "create"}));
        anth_valid_req.after_parse();
        let mut anth_valid_draft = AttemptDraft::from_shared(Arc::new(anth_valid_req));
        AnthropicPreSanitizer
            .sanitize(&mut anth_valid_draft, &cc_ctx)
            .unwrap();
        assert_eq!(
            anth_valid_draft.passthrough().extra_fields.get("thread"),
            Some(&json!({"type": "create"}))
        );

        // (c) WireProtocol::Anthropic -> ApiDirect(WireProtocol::Anthropic) (attempt == 1,
        //     !slot_switched) preserves `extra_fields["thread"]` untouched.
        let mut direct_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            true,
        ));
        direct_req.items.push(FlatItem::user_text(0, "hello"));
        direct_req.passthrough.extra_fields.insert(
            "thread".to_owned(),
            json!({"id": "thr_direct_1", "source": "custom"}),
        );
        direct_req.after_parse();
        let mut direct_draft = AttemptDraft::from_shared(Arc::new(direct_req));
        let direct_ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "s1");
        AnthropicPreSanitizer
            .sanitize(&mut direct_draft, &direct_ctx)
            .unwrap();
        assert_eq!(
            direct_draft.passthrough().extra_fields.get("thread"),
            Some(&json!({"id": "thr_direct_1", "source": "custom"}))
        );
    }
}
