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
mod line_glob;
use self::line_glob::{apply_single_line_glob, parse_line_glob_pattern};
use aho_corasick::AhoCorasick;
use gateway_ir::{
    AttemptDraft, BrandSessionState, ClientOrigin, DirectiveOrigin, DirectivePos,
    FenceProtectionMode, FlatBlock, FlatItem, FlatRole, FlatTextVisitor, InlineToolOp,
    OfficialCcOriginTier, SealedBlob, SlotContext, TargetChannel, TextSlotKind, TextVisitorScope,
    ThinkingMode, ToolChoice, VendorProto, WireProtocol, transform_with_protection,
};
use gateway_proto::{
    ClaudeCodeSpec, current_spec, map_tool_use_id_for_account, resolve_slot_tool_id_seed,
    rewrite_safeguard_tool_ids_in_place, scrub_internal_leaks_with_context, seed_to_key,
    wire_tool_name_with_spec,
};
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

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
pub const THINKING_SIGNATURE_POOL_MAX_ENTRIES: usize = 2048;
pub const THINKING_SIGNATURE_POOL_MAX_CHARS: usize = 32_768;
pub const THINKING_SIGNATURE_POOL_MAX_ACCOUNT_IDS: usize = 512;
pub const THINKING_SIGNATURE_POOL_MAX_ACCOUNT_ID_CHARS: usize = 128;

pub fn is_valid_thinking_signature_entry(sig: &str) -> bool {
    !sig.is_empty()
        && sig.chars().count() <= THINKING_SIGNATURE_POOL_MAX_CHARS
        && !sig.bytes().any(|b| b <= 0x1f || b == 0x7f)
        && !sig.chars().any(char::is_whitespace)
}

pub fn is_valid_thinking_signature_account_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= THINKING_SIGNATURE_POOL_MAX_ACCOUNT_ID_CHARS
        && !id.bytes().any(|b| b <= 0x1f || b == 0x7f)
        && !id.chars().any(char::is_whitespace)
}

fn normalize_thinking_signature_entries(
    raw: impl IntoIterator<Item = impl AsRef<str>>,
) -> Arc<[String]> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in raw {
        if out.len() >= THINKING_SIGNATURE_POOL_MAX_ENTRIES {
            break;
        }
        let trimmed = entry.as_ref().trim();
        if !is_valid_thinking_signature_entry(trimmed) {
            continue;
        }
        if seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
        }
    }
    Arc::from(out)
}

fn normalize_thinking_signature_account_ids(
    raw: impl IntoIterator<Item = impl AsRef<str>>,
) -> Arc<[String]> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in raw {
        if out.len() >= THINKING_SIGNATURE_POOL_MAX_ACCOUNT_IDS {
            break;
        }
        let trimmed = entry.as_ref().trim();
        if !is_valid_thinking_signature_account_id(trimmed) {
            continue;
        }
        if seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
        }
    }
    Arc::from(out)
}

/// Replacement strategy for [`AnthropicThinkingSignaturePool`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingSignaturePoolMode {
    /// Replace every non-empty inbound Anthropic `thinking.signature` unconditionally.
    #[default]
    Always,
    /// Preserve genuine signatures issued by the target account (and unverified signatures on
    /// normal unswitched turns); proactively replace only foreign-account or switched-session
    /// signatures, relying on same-slot 400 pool re-sign fallback for unrecorded external resumes.
    Compat,
}

impl ThinkingSignaturePoolMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Compat => "compat",
        }
    }

    pub fn from_str_opt(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("compat") => Self::Compat,
            _ => Self::Always,
        }
    }

    pub fn is_default(&self) -> bool {
        *self == Self::Always
    }
}

/// Optional Anthropic thinking-signature replacement pool (`routing.anthropic.thinking_signature_pool`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AnthropicThinkingSignaturePool {
    pub enabled: bool,
    pub mode: ThinkingSignaturePoolMode,
    /// When true, restrict pool replacement to zero-injection slots (`ctx.persona_preset == Some("zero")`).
    pub zero_inject_only: bool,
    pub signatures: Arc<[String]>,
    /// Optional allowlist of VM/slot IDs or Anthropic account IDs. Empty applies to all matching accounts.
    pub account_ids: Arc<[String]>,
}

impl AnthropicThinkingSignaturePool {
    pub fn new(enabled: bool, signatures: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        Self {
            enabled,
            mode: ThinkingSignaturePoolMode::Always,
            zero_inject_only: false,
            signatures: normalize_thinking_signature_entries(signatures),
            account_ids: Arc::from([]),
        }
    }

    pub fn with_mode(mut self, mode: ThinkingSignaturePoolMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_zero_inject_only(mut self, zero_inject_only: bool) -> Self {
        self.zero_inject_only = zero_inject_only;
        self
    }

    pub fn with_account_ids(
        mut self,
        account_ids: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Self {
        self.account_ids = normalize_thinking_signature_account_ids(account_ids);
        self
    }

    pub fn from_map(src: &Map<String, Value>) -> Self {
        let enabled = src.get("enabled").and_then(Value::as_bool) == Some(true);
        let mode = ThinkingSignaturePoolMode::from_str_opt(src.get("mode").and_then(Value::as_str));
        let zero_inject_only = src.get("zero_inject_only").and_then(Value::as_bool) == Some(true);
        let signatures = src
            .get("signatures")
            .and_then(Value::as_array)
            .map(|items| {
                normalize_thinking_signature_entries(items.iter().filter_map(Value::as_str))
            })
            .unwrap_or_default();
        let account_ids = src
            .get("account_ids")
            .and_then(Value::as_array)
            .map(|items| {
                normalize_thinking_signature_account_ids(items.iter().filter_map(Value::as_str))
            })
            .unwrap_or_default();
        Self {
            enabled,
            mode,
            zero_inject_only,
            signatures,
            account_ids,
        }
    }

    pub fn is_active(&self) -> bool {
        self.enabled && !self.signatures.is_empty()
    }

    pub fn is_active_for_slot(&self, ctx: &SlotContext) -> bool {
        if self.signatures.is_empty() {
            return false;
        }
        match ctx.thinking_signature_replace_override {
            Some(true) => true,
            Some(false) => false,
            None => {
                if !self.enabled {
                    return false;
                }
                if self.zero_inject_only && ctx.persona_preset.as_deref() != Some("zero") {
                    return false;
                }
                if self.account_ids.is_empty() {
                    return true;
                }
                self.account_ids.iter().any(|allowed| {
                    (!ctx.slot_id.is_empty() && allowed.as_str() == ctx.slot_id.as_str())
                        || (!ctx.account_id.is_empty()
                            && allowed.as_str() == ctx.account_id.as_str())
                })
            }
        }
    }

    /// Determines whether an individual Anthropic `thinking.signature` block should be replaced
    /// from the pool on `ctx`.
    pub fn should_replace_signature(
        &self,
        sig: &gateway_ir::VendorSignature,
        ctx: &SlotContext,
    ) -> bool {
        if sig.proto != VendorProto::Anthropic || sig.raw_signature.is_empty() {
            return false;
        }
        match self.mode {
            ThinkingSignaturePoolMode::Always => true,
            ThinkingSignaturePoolMode::Compat => {
                let target = ctx.account_id.as_str();
                let resolved_owner = sig
                    .origin_account_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(compact_str::CompactString::from)
                    .or_else(|| {
                        gateway_proto::wire::anthropic::lookup_anthropic_signature_owner(
                            &sig.raw_signature,
                        )
                    });
                match resolved_owner.as_deref() {
                    Some(gateway_proto::wire::anthropic::FOREIGN_ANTHROPIC_SIG_OWNER) => true,
                    Some(owner) if !target.is_empty() => owner != target,
                    _ => ctx.slot_switched || ctx.session_purified,
                }
            }
        }
    }
}

impl Serialize for AnthropicThinkingSignaturePool {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Helper<'a> {
            enabled: bool,
            #[serde(skip_serializing_if = "ThinkingSignaturePoolMode::is_default")]
            mode: ThinkingSignaturePoolMode,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            zero_inject_only: bool,
            signatures: &'a [String],
            account_ids: &'a [String],
        }
        Helper {
            enabled: self.enabled,
            mode: self.mode,
            zero_inject_only: self.zero_inject_only,
            signatures: &self.signatures,
            account_ids: &self.account_ids,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AnthropicThinkingSignaturePool {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Helper {
            #[serde(default)]
            enabled: bool,
            #[serde(default)]
            mode: ThinkingSignaturePoolMode,
            #[serde(default)]
            zero_inject_only: bool,
            #[serde(default)]
            signatures: Vec<String>,
            #[serde(default)]
            account_ids: Vec<String>,
        }
        let helper = Helper::deserialize(deserializer)?;
        Ok(Self::new(helper.enabled, helper.signatures)
            .with_mode(helper.mode)
            .with_zero_inject_only(helper.zero_inject_only)
            .with_account_ids(helper.account_ids))
    }
}

/// Production configuration for [`AnthropicPreSanitizer`], aligned 1:1 with
/// `routing.anthropic.brand_sanitizer` (`anthropic-brand-sanitizer.mjs:58-65`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThinkingSignaturePolicy {
    /// Preserve all non-empty Anthropic thinking signatures and `redacted_thinking`.
    PreserveAll,
    /// Post-switch purified follow-up turn: strip prior-slot/unknown-owner signatures while
    /// preserving signatures verified as belonging to the current target account.
    PreserveTargetAccountOnly,
    /// Strip all thinking signatures and `redacted_thinking`.
    StripAll,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AnthropicSanitizerConfig {
    /// Master opt-in switch for third-party brand/model scrubbing (`routing.anthropic.brand_sanitizer.enabled`).
    /// Strictly defaults to `false` so brand scrubbing never activates unless explicitly enabled.
    #[serde(default, alias = "brand_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub replacement_mode: BrandReplacementMode,
    #[serde(default = "default_true")]
    pub clean_competitor_brands: bool,
    #[serde(default = "default_true")]
    pub clean_open_source_models: bool,
    #[serde(default = "default_true")]
    pub sanitize_tools_description: bool,
    /// Opt-in switch for WAF-style third-party coding agent system-header scrubbing & official
    /// Claude Code replacement (`routing.anthropic.third_party_system_prompt_scrub` /
    /// `routing.anthropic.brand_sanitizer.scrub_third_party_agent_headers`). Strictly defaults to
    /// `false` and only activates when BOTH the model is an Anthropic/Claude model AND the target
    /// slot is an Anthropic managed slot (`CcNativeCrag` / `CcNativeShm`).
    #[serde(default)]
    pub scrub_third_party_agent_headers: bool,
    #[serde(default)]
    pub custom_rules: Vec<AnthropicCustomRule>,
    #[serde(default = "default_true")]
    pub rewrite_mcp_tools: bool,
    #[serde(default)]
    pub preserve_tool_names: bool,
    #[serde(default)]
    pub preserve_thinking_signatures: bool,
    #[serde(default)]
    pub preserve_thinking_signatures_on_switch: bool,
    #[serde(default)]
    pub thinking_signature_pool: AnthropicThinkingSignaturePool,
}

impl Default for AnthropicSanitizerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            replacement_mode: BrandReplacementMode::Claude,
            clean_competitor_brands: true,
            clean_open_source_models: true,
            sanitize_tools_description: true,
            scrub_third_party_agent_headers: false,
            custom_rules: Vec::new(),
            rewrite_mcp_tools: true,
            preserve_tool_names: false,
            preserve_thinking_signatures: false,
            preserve_thinking_signatures_on_switch: false,
            thinking_signature_pool: AnthropicThinkingSignaturePool::default(),
        }
    }
}

/// True iff `ctx` targets a managed Anthropic Claude slot (`CcNativeCrag` or `CcNativeShm`).
/// Non-Anthropic slots (`CodexOAuth`, `GeminiCrag`, `GoogleAiPlan`) and API-Direct endpoints
/// NEVER run third-party brand or system-prompt scrubbing.
#[inline]
pub fn is_anthropic_managed_slot(ctx: &SlotContext) -> bool {
    matches!(
        ctx.channel,
        TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
    )
}

/// True iff the draft unambiguously selects an Anthropic / Claude model (never `gpt-*`, `codex*`,
/// `o1`/`o3`/`o4`, `gemini-*`, `ag-*`, `anti-claude-*`, or non-Anthropic vendor prefixes, even
/// when sent on `/v1/messages`).
#[inline]
pub fn draft_targets_anthropic_model(draft: &AttemptDraft) -> bool {
    let effective = draft.effective_model().trim();
    if !gateway_proto::is_anthropic_claude_model(effective) {
        return false;
    }
    let requested = draft.facts().requested_model.trim();
    requested.is_empty() || gateway_proto::is_anthropic_claude_model(requested)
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
        config.preserve_thinking_signatures_on_switch = root
            .get("compatibility")
            .and_then(|compat| compat.get("preserve_thinking_signatures_on_switch"))
            .and_then(Value::as_bool)
            == Some(true);
        config.rewrite_mcp_tools = root
            .get("compatibility")
            .and_then(|compat| compat.get("tool_name_rewrite"))
            .and_then(Value::as_bool)
            != Some(false);
        config.thinking_signature_pool = root
            .get("anthropic")
            .and_then(Value::as_object)
            .and_then(|a| a.get("thinking_signature_pool"))
            .and_then(Value::as_object)
            .or_else(|| {
                root.get("thinking_signature_pool")
                    .and_then(Value::as_object)
            })
            .map(AnthropicThinkingSignaturePool::from_map)
            .unwrap_or_default();
        if let Some(explicit_tp_scrub) = root
            .get("anthropic")
            .and_then(Value::as_object)
            .and_then(|a| a.get("third_party_system_prompt_scrub"))
            .and_then(Value::as_bool)
            .or_else(|| {
                root.get("third_party_system_prompt_scrub")
                    .and_then(Value::as_bool)
            })
        {
            config.scrub_third_party_agent_headers = explicit_tp_scrub;
        }
        config
    }

    pub fn is_thinking_signature_replace_active(&self) -> bool {
        self.thinking_signature_pool.is_active()
    }

    /// True when inbound Anthropic thinking signatures should be replaced from the pool on `ctx`.
    /// Respects explicit forced-strip retries (`ctx.needs_signature_strip` on non-switch/non-purified
    /// turns) so direct callers setting `needs_signature_strip = true` never re-inject pool entries.
    pub fn should_replace_thinking_signatures(&self, ctx: &SlotContext) -> bool {
        self.thinking_signature_pool.is_active_for_slot(ctx)
            && !(ctx.needs_signature_strip && !ctx.slot_switched && !ctx.session_purified)
    }

    /// Compact policy projection for sanitizer prefix cache digests (avoids serializing a large
    /// thinking-signature pool on every request; signatures are always re-randomized per request).
    pub fn prefix_cache_policy_value(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "replacement_mode": self.replacement_mode,
            "clean_competitor_brands": self.clean_competitor_brands,
            "clean_open_source_models": self.clean_open_source_models,
            "sanitize_tools_description": self.sanitize_tools_description,
            "scrub_third_party_agent_headers": self.scrub_third_party_agent_headers,
            "custom_rules": self.custom_rules,
            "rewrite_mcp_tools": self.rewrite_mcp_tools,
            "preserve_tool_names": self.preserve_tool_names,
            "preserve_thinking_signatures": self.preserve_thinking_signatures,
            "preserve_thinking_signatures_on_switch": self.preserve_thinking_signatures_on_switch,
            "thinking_signature_replace_active": self.is_thinking_signature_replace_active(),
            "thinking_signature_pool_mode": self.thinking_signature_pool.mode.as_str(),
            "thinking_signature_zero_inject_only": self.thinking_signature_pool.zero_inject_only,
        })
    }

    /// Resolves the effective Anthropic thinking-signature policy for this attempt:
    /// - Switch turn (`ctx.slot_switched`): Stage 2 (`preserve_thinking_signatures_on_switch`).
    /// - Post-switch purified follow-up (`!ctx.slot_switched && ctx.session_purified`):
    ///   `PreserveAll` when Stage 2 is enabled; `PreserveTargetAccountOnly` when Stage 2 is off
    ///   and Stage 1 is on (stripping residual prior-slot/unknown signatures while keeping
    ///   signatures verified as issued by `ctx.account_id`); `StripAll` when both are off.
    /// - Forced non-switch strip (`ctx.needs_signature_strip`): `StripAll`.
    /// - Normal turn: Stage 1 (`preserve_thinking_signatures`).
    pub fn thinking_signature_policy(&self, ctx: &SlotContext) -> ThinkingSignaturePolicy {
        if ctx.slot_switched {
            if self.preserve_thinking_signatures_on_switch {
                ThinkingSignaturePolicy::PreserveAll
            } else {
                ThinkingSignaturePolicy::StripAll
            }
        } else if ctx.session_purified {
            if self.preserve_thinking_signatures_on_switch {
                ThinkingSignaturePolicy::PreserveAll
            } else if self.preserve_thinking_signatures {
                ThinkingSignaturePolicy::PreserveTargetAccountOnly
            } else {
                ThinkingSignaturePolicy::StripAll
            }
        } else if ctx.needs_signature_strip {
            ThinkingSignaturePolicy::StripAll
        } else if self.preserve_thinking_signatures {
            ThinkingSignaturePolicy::PreserveAll
        } else {
            ThinkingSignaturePolicy::StripAll
        }
    }

    /// Normalizes a `brand_sanitizer` JSON map (`enabled` and `scrub_third_party_agent_headers`
    /// both strictly default to `false` unless explicitly opted in).
    pub fn from_brand_sanitizer_map(src: &Map<String, Value>) -> Self {
        let enabled = src.get("enabled").and_then(Value::as_bool) == Some(true);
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
        let scrub_third_party_agent_headers = src
            .get("scrub_third_party_agent_headers")
            .and_then(Value::as_bool)
            .unwrap_or(enabled);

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
            scrub_third_party_agent_headers,
            custom_rules,
            rewrite_mcp_tools: true,
            preserve_tool_names: false,
            preserve_thinking_signatures: false,
            preserve_thinking_signatures_on_switch: false,
            thinking_signature_pool: AnthropicThinkingSignaturePool::default(),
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

/// Chinese domestic coding harnesses / shells ONLY (non-domestic tools such as Codex, Gemini,
/// OpenCode, Cursor, Windsurf, Antigravity, Alma, Copilot, etc. are intentionally excluded).
static RE_COMPETITOR_HARNESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:",
        r"\b(?:deepseek|qwen|glm|kimi|minimax|doubao|hunyuan|ernie|baidu|alibaba|tencent|bytedance|zhipu|moonshot)-harness\b",
        r"|\b(?:codebuddy|workbuddy)(?:[ \t_-]+(?:code|cli|agent|ide))?\b",
        r"|\btrae(?:[ \t]+(?:ide|builder|ai))?\b",
        r"|\bmarscode\b|豆包[ \t]*marscode",
        r"|\b(?:qoder|tongyi[ \t]+lingma|qwen[ \t]+code|baidu[ \t]+comate|comate|kimi[ \t]+(?:cli|code)|iflycode|auto[ \t]*glm|codegee?x|cloudbase|codearts(?:[ \t]+snap)?|longcat|kwaipilot|codeflicker|manus|coze)\b",
        r"|扣子|通义灵码|文心快码|华为云[ \t]*codearts|美团[ \t]*nocode|快手[ \t]*kwaipilot",
        r")",
    ))
    .unwrap()
});

static RE_THIRD_PARTY_WRAPPER_TAGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<runtime_info>\s*In\s+case\s+you['’]re\s+asked:\s*you\s+are\s+running\s+in\s+T3\s+Code\b.*?</runtime_info>").unwrap()
});

static RE_CODEBUDDY_BG_TAGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</?codebuddy_background_info>").unwrap());

static RE_THIRD_PARTY_SECTION_HEADINGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*#{1,6}[ \t]*(?:Codex[ \t]+desktop[ \t]+context|OpenClaw[ \t]+Control|T3[ \t]+Code[ \t]+orchestration)\b[^\r\n]*$",
    )
    .unwrap()
});

static RE_THIRD_PARTY_HARNESS_REFS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)(?:"#,
        r#"@tencent-ai/codebuddy-code"#,
        r#"|(?:https?://)?cnb\.cool/codebuddy/codebuddy-code(?:/[^\s)\]`"']*)?"#,
        r#"|(?:https?://)?docs\.openclaw\.ai(?:/[^\s)\]`"']*)?"#,
        r#"|openclaw\.inbound_meta\.[a-z0-9._-]+"#,
        r#")"#,
    ))
    .unwrap()
});

static RE_SILLYTAVERN_BRACKET_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^[ \t]*\[SillyTavern([^\r\n\]]*)\]").unwrap());

/// Chinese domestic AI vendors / labs ONLY.
static RE_EXPLICIT_HARNESS_VENDOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\bbytedance\b|\bmoonshot(?:[ \t]+ai)?\b|\bzhipu(?:[ \t]*ai)?\b|\bstepfun\b|\bbaichuan\b|\bminimax[ \t]+ai\b|\biflytek\b|\b(?:01\.ai|z\.ai)\b|\bbaidu\b|字节跳动|月之暗面|智谱清言|智谱华章|智谱[ \t]*ai|智谱|稀宇科技|稀宇|海螺[ \t]*ai|零一万物|阶跃星辰|百川智能|百川大模型|百川|科大讯飞|百度)",
    )
    .unwrap()
});

/// Compound Chinese domestic vendor + model expressions.
static RE_COMPOUND_VENDOR_MODEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\bmoonshot(?:[ \t]+ai)?[ \t]+kimi(?:[ \t]+k[0-9]+(?:\.[0-9]+)?|-(?:k[0-9]+(?:\.[0-9]+)?|vl|dev|research|audio|instruct)(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2})?\b|\bzhipu(?:[ \t]*ai)?[ \t]+(?:chat)?glm(?:-?[a-z0-9]+(?:\.[a-z0-9]+)?){0,3}\b|\balibaba(?:[ \t]+cloud)?[ \t]+(?:qwen(?:[0-9]+(?:\.[0-9]+)?)?(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,3}|qwq(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){1,2})\b|\bbytedance[ \t]+(?:doubao(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}|seed(?:[ \t-]?[a-z0-9]+(?:\.[a-z0-9]+)?){1,3})\b|\btencent[ \t]+(?:hunyuan(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}|yuanbao)\b|\bxiaomi[ \t]+mimo(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bhuawei[ \t]+pangu(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bbaidu[ \t]+(?:ernie(?:[ \t]+bot|[ \t-][0-9]+(?:\.[0-9]+)?(?:-[a-z0-9]+)?)?|wenxin(?:-[a-z0-9]+)?|qianfan)\b|\biflytek[ \t]+spark(?:desk)?(?:-[a-z0-9]+)?\b|\b01\.ai[ \t]+yi(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bstepfun[ \t]+step-[0-9]+(?:\.[0-9]+)?(?:-[a-z0-9]+)?\b|深度求索[ \t]*deepseek(?:-(?:r[0-9]+|v[0-9]+|coder|chat|reasoner)(?:\.[0-9]+)?)?|月之暗面[ \t]*kimi(?:[ \t-]*k[0-9]+(?:\.[0-9]+)?)?|智谱(?:清言|华章|[ \t]*ai)?[ \t]*(?:chat)?glm(?:-?[0-9]+(?:\.[0-9]+)?)?|稀宇科技[ \t]*minimax(?:-[a-z0-9]+(?:\.[a-z0-9]+)?)?|阿里(?:云|巴巴)?[ \t]*(?:通义千问|通义|千问)(?:[ \t]*qwen(?:[0-9]+(?:\.[0-9]+)?)?(?:-[a-z0-9]+){0,2})?|字节(?:跳动)?[ \t]*(?:豆包(?:大模型)?|seed(?:-[a-z0-9]+)?)|腾讯[ \t]*(?:混元(?:大模型)?|元宝)|小米[ \t]*mimo(?:-[a-z0-9]+(?:\.[a-z0-9]+)?)?|华为[ \t]*盘古(?:大模型)?|百度[ \t]*(?:文心一言|文心大模型|文心|千帆)|科大讯飞[ \t]*星火(?:大模型)?)",
    )
    .unwrap()
});

/// Chinese domestic proprietary models / platforms ONLY.
static RE_PROPRIETARY_MODEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\byuanbao\b|\bqianfan\b|\bsparkdesk\b|腾讯元宝|元宝|千帆|讯飞星火|星火大模型)",
    )
    .unwrap()
});

/// Chinese domestic vendor organizations ONLY (declaration-scoped for short/general company names).
static RE_COMPETITOR_VENDOR_ORG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\b(?:bytedance|tencent|xiaomi|huawei|alibaba(?:[ \t]+cloud)?|stepfun|baichuan|moonshot(?:[ \t]+ai)?|zhipu(?:[ \t]*ai)?|iflytek)\b|\bbaidu\b|\bminimax[ \t]+ai\b|\b(?:01\.ai|z\.ai)\b|字节跳动|字节|腾讯|小米|华为|阿里云|阿里巴巴|月之暗面|智谱清言|智谱华章|智谱[ \t]*ai|智谱|稀宇科技|稀宇|海螺[ \t]*ai|零一万物|阶跃星辰|百川智能|百川大模型|百川|科大讯飞|百度|星火)",
    )
    .unwrap()
});

static AC_ANTHROPIC_BRAND_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            // Chinese domestic coding shells / harnesses
            "-harness",
            "codebuddy",
            "workbuddy",
            "trae",
            "marscode",
            "qoder",
            "tongyi",
            "qwen",
            "comate",
            "kimi",
            "iflycode",
            "iflytek",
            "sparkdesk",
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
            "coze",
            // Chinese domestic vendors & proprietary platforms
            "bytedance",
            "tencent",
            "xiaomi",
            "huawei",
            "alibaba",
            "stepfun",
            "baichuan",
            "moonshot",
            "zhipu",
            "baidu",
            "minimax",
            "01.ai",
            "z.ai",
            "yuanbao",
            "qianfan",
            // Chinese domestic open-source / flagship models
            "deepseek",
            "qwq",
            "chatglm",
            "glm-",
            "glm4",
            "glm5",
            "glm3",
            "abab",
            "doubao",
            "hunyuan",
            "ernie",
            "wenxin",
            "yi-",
            "internlm",
            "mimo",
            "pangu",
            "step-",
            "seed-",
            "seed1",
            "seed2",
            // CJK Chinese domestic brands & models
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
            "千问",
            "千帆",
            "元宝",
            "讯飞",
            "星火",
            "扣子",
            "阿里",
            "豆包",
            "字节",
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

/// Chinese domestic open-source & flagship models ONLY.
static RE_OPEN_SOURCE_MODEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\bdeepseek(?:-(?:r[0-9]+|v[0-9]+|coder|chat|prover|math|vl|llm|reasoner)(?:\.[0-9]+)?(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2})?\b|\bqwen(?:[0-9]+(?:\.[0-9]+)?)?(?:-(?:coder|max|plus|turbo|long|vl|omni|audio|math|instruct|preview|next|[0-9]+b)(?:\.[0-9]+)?){0,3}\b|\bqwq(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){1,2}\b|\bchatglm(?:[0-9]+(?:\.[0-9]+)?)?(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,3}\b|\bglm-?[0-9]+(?:\.[0-9]+)?(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bkimi(?:[ \t]+k?[0-9]+(?:\.[0-9]+)?|-(?:k[0-9]+(?:\.[0-9]+)?|vl|dev|research|audio|instruct)(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2})?\b|\bminimax(?:-(?:m[0-9]+|text|abab|[0-9]+)(?:\.[0-9]+)?(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2})?\b|\babab[0-9]+(?:\.[0-9]+)?(?:s|-[a-z0-9]+)?\b|\bdoubao(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,3}\b|\bhunyuan(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bernie(?:[ \t]+bot|[ \t-][0-9]+(?:\.[0-9]+)?(?:-[a-z0-9]+)?)?\b|\bwenxin(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\byi-(?:large|lightning|coder|vision|medium|spark|[0-9]+(?:\.[0-9]+)?)(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\binternlm(?:[0-9]+(?:\.[0-9]+)?)?(?:-[a-z0-9]+){0,2}\b|\bmimo(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bpangu(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|\bstep-[0-9]+(?:\.[0-9]+)?(?:[a-z0-9-]{0,16})?\b|\bseed-?(?:coder|thinking|oss|pro|flash|[0-9]+(?:\.[0-9]+)?)(?:-[a-z0-9]+(?:\.[a-z0-9]+)?){0,2}\b|深度求索|通义千问|通义大模型|通义|千问|豆包大模型|豆包|混元大模型|混元|文心一言|文心大模型|文心|书生浦语|盘古大模型|盘古)",
    )
    .unwrap()
});

static RE_NATIVE_CLAUDE_CODE_PHRASE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bclaude[ \t]+code\b").unwrap());
static RE_EXISTING_CLAUDE_CODE_PROFILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bClaude Code Profile-[0-9]+\b").unwrap());

const MAX_BRAND_ALIASES_PER_SESSION: usize = 256;

/// Session-scoped reversible brand mapper.
///
/// Maps every third-party brand/model/harness to a deterministic unique
/// `"Claude Code Profile-<N>"` alias. The native `"Claude Code"` phrase is never an alias, so a
/// model-generated native phrase cannot be restored to a domestic brand.
struct BrandSessionMapper {
    state: std::cell::RefCell<BrandSessionState>,
    inbound_reserved_aliases: HashSet<String>,
    overflowed: Cell<bool>,
}

impl BrandSessionMapper {
    fn new(draft: &AttemptDraft) -> Self {
        let seeded = draft.brand_seed.is_some();
        let mut state = draft.brand_seed.as_deref().cloned().unwrap_or_default();
        let mut inbound_reserved_aliases = HashSet::new();
        let mut saw_native_claude_code = draft.facts().client_origin.is_verified_official_cc();

        let mut scan_str = |s: &str| {
            if !seeded && !saw_native_claude_code && RE_NATIVE_CLAUDE_CODE_PHRASE.is_match(s) {
                saw_native_claude_code = true;
            }
            if s.contains("Claude Code Profile-") {
                for m in RE_EXISTING_CLAUDE_CODE_PROFILE.find_iter(s) {
                    inbound_reserved_aliases.insert(m.as_str().to_owned());
                }
            }
        };

        for dir in draft.directives() {
            scan_str(&dir.text);
        }
        let leading_end = draft.first_assistant_index().unwrap_or(draft.items().len());
        for item in draft.items()[..leading_end].iter() {
            if item.role != FlatRole::User || item.turn_index > 0 {
                continue;
            }
            let FlatBlock::Text { text, .. } = &item.block else {
                continue;
            };
            if item.is_system_context {
                scan_str(text);
            } else {
                for (start, end) in extract_anchored_tag_inner_ranges(text) {
                    scan_str(&text[start..end]);
                }
            }
        }
        for tool in draft.tools() {
            if let Some(desc) = tool.description.as_deref() {
                scan_str(desc);
            }
        }

        if !seeded && saw_native_claude_code {
            state.claude_code_reserved = true;
        }
        let overflowed = state.pairs.len() > MAX_BRAND_ALIASES_PER_SESSION;
        normalize_brand_state(&mut state, &inbound_reserved_aliases);

        Self {
            state: std::cell::RefCell::new(state),
            inbound_reserved_aliases,
            overflowed: Cell::new(overflowed),
        }
    }

    fn map_brand(&self, raw_brand: &str) -> Option<String> {
        if raw_brand.is_empty() {
            return Some(String::new());
        }
        let mut state = self.state.borrow_mut();
        if let Some((_, existing)) = state.pairs.iter().find(|(orig, _)| orig == raw_brand) {
            return Some(existing.clone());
        }
        if state.pairs.len() >= MAX_BRAND_ALIASES_PER_SESSION {
            self.overflowed.set(true);
            return None;
        }
        let mut next_idx = state.next_profile_index.max(1);
        let alias = loop {
            let cand = format!("Claude Code Profile-{next_idx}");
            next_idx += 1;
            if !state.pairs.iter().any(|(_, a)| a == &cand)
                && !self.inbound_reserved_aliases.contains(&cand)
            {
                state.next_profile_index = next_idx;
                break cand;
            }
        };
        state.pairs.push((raw_brand.to_owned(), alias.clone()));
        Some(alias)
    }

    fn is_overflowed(&self) -> bool {
        self.overflowed.get()
    }

    fn commit(self, draft: &mut AttemptDraft) {
        let state = self.state.into_inner();
        for (orig, alias) in &state.pairs {
            draft.id_map.record_brand_alias(orig.clone(), alias.clone());
        }
        draft.brand_result = Some(state);
    }
}

fn normalize_brand_state(
    state: &mut BrandSessionState,
    inbound_reserved_aliases: &HashSet<String>,
) {
    let mut used_aliases: HashSet<String> = state
        .pairs
        .iter()
        .filter(|(_, alias)| alias != "Claude Code")
        .map(|(_, alias)| alias.clone())
        .collect();
    let mut next_profile_index = state.next_profile_index.max(1);
    for (_, alias) in &mut state.pairs {
        if alias != "Claude Code" {
            if let Some(index) = profile_alias_index(alias) {
                next_profile_index = next_profile_index.max(index.saturating_add(1));
            }
            continue;
        }
        let mut index = 1usize;
        let replacement = loop {
            let candidate = format!("Claude Code Profile-{index}");
            if !used_aliases.contains(&candidate) && !inbound_reserved_aliases.contains(&candidate)
            {
                break candidate;
            }
            index = index.saturating_add(1);
        };
        next_profile_index = next_profile_index.max(index.saturating_add(1));
        used_aliases.insert(replacement.clone());
        *alias = replacement;
    }
    state.next_profile_index = next_profile_index;
}

fn profile_alias_index(alias: &str) -> Option<usize> {
    alias
        .strip_prefix("Claude Code Profile-")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|index| *index > 0)
}

static RE_DUP_CLAUDE_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bClaude[ \t]+Code(?:'s|’s)?[ \t]+(?:Claude[ \t]+)?Code\b").unwrap()
});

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
    LazyLock::new(|| Regex::new(r#"(?i)/Users/([A-Za-z0-9._-]+)(?:$|[/\\"'\s`)>\],;:])"#).unwrap());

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

fn replace_filtered_matches<F>(
    mapper: Option<&BrandSessionMapper>,
    text: &str,
    re: &Regex,
    replacement: &str,
    skip_fn: F,
) -> String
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
        if let Some(mapper) = mapper {
            if let Some(alias) = mapper.map_brand(m.as_str()) {
                out.push_str(&alias);
            } else {
                out.push_str(m.as_str());
            }
        } else {
            out.push_str(replacement);
        }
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
    let raw = &slice[start..end];
    let matched_lower = raw.to_ascii_lowercase();
    let after_lower = slice[end..].to_ascii_lowercase();
    let after_trimmed = after_lower.trim_start_matches([' ', '\t']);
    // Explicit `<competitor>-harness` tokens are always rewritten without suffix-skipping.
    if matched_lower.ends_with("-harness") {
        return false;
    }
    // Guard `alma mater` and bare lowercase `alma` unless in declaration or compound form.
    if matched_lower == "alma" {
        if starts_with_word(after_trimmed, "mater") {
            return true;
        }
        if !is_decl && !raw.starts_with('A') {
            return true;
        }
    }
    // Guard bare lowercase `magpie` (bird) outside declarations.
    if matched_lower == "magpie" && !is_decl && !raw.starts_with('M') {
        return true;
    }
    // Guard aviation `copilot` when lowercase.
    if matched_lower == "copilot" {
        let before_trimmed = slice[..start]
            .trim_end_matches([' ', '\t'])
            .to_ascii_lowercase();
        if ["aircraft", "airline", "flight", "plane", "cockpit"]
            .iter()
            .any(|kw| before_trimmed.ends_with(kw))
        {
            return true;
        }
    }
    // Bare lowercase `cursor` outside declaration sentences is usually UI/SQL cursor.
    if !is_decl && matched_lower == "cursor" && !raw.starts_with('C') {
        return true;
    }
    should_skip_competitor_match(slice, start, end)
}

fn detect_third_party_agent_header_in_text(text: &str) -> Option<&'static str> {
    if text.trim().is_empty() {
        return None;
    }
    let mut detected: Option<&'static str> = None;
    let _ = transform_with_protection(text, FenceProtectionMode::FencedAndInline, |segment| {
        if detected.is_none() {
            detected =
                gateway_proto::inbound::text_matches_third_party_agent_system_header(segment);
        }
        Cow::Borrowed(segment)
    });
    detected
}

fn is_workspace_doc_reminder_inner(text: &str) -> bool {
    let trimmed = text.trim_start();
    let mut head_end = trimmed.len().min(320);
    while head_end > 0 && !trimmed.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let head = &trimmed[..head_end];
    head.contains("Contents of ")
        && (head.contains("CLAUDE.md") || head.contains("AGENTS.md") || head.contains("MEMORY.md"))
}

/// Returns `true` for Claude Code workspace instruction reminders (`<system-reminder>Contents of
/// .../CLAUDE.md` / `AGENTS.md` / `MEMORY.md`), which contain user repository docs and must NEVER
/// be treated as third-party coding agent system headers or rewritten during 3P prompt scrubbing.
fn is_workspace_doc_reminder(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("<system-reminder") && is_workspace_doc_reminder_inner(trimmed)
}

fn scrub_third_party_agent_structural_headers<'a>(
    text: &'a str,
    mode: BrandReplacementMode,
    mapper: Option<&BrandSessionMapper>,
) -> Cow<'a, str> {
    if text.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut cur = Cow::Borrowed(text);
    if cur.contains('<') && RE_THIRD_PARTY_WRAPPER_TAGS.is_match(&cur) {
        cur = Cow::Owned(
            RE_THIRD_PARTY_WRAPPER_TAGS
                .replace_all(&cur, "")
                .into_owned(),
        );
    }
    if cur.contains('<') && RE_CODEBUDDY_BG_TAGS.is_match(&cur) {
        cur = Cow::Owned(RE_CODEBUDDY_BG_TAGS.replace_all(&cur, "").into_owned());
    }
    if RE_THIRD_PARTY_SECTION_HEADINGS.is_match(&cur) {
        let heading_rep = match mode {
            BrandReplacementMode::Claude => "# Workspace context",
            BrandReplacementMode::Blank => "",
        };
        cur = Cow::Owned(
            RE_THIRD_PARTY_SECTION_HEADINGS
                .replace_all(&cur, heading_rep)
                .into_owned(),
        );
    }
    if RE_THIRD_PARTY_HARNESS_REFS.is_match(&cur) {
        let ref_rep = match mode {
            BrandReplacementMode::Claude => "Claude Code",
            BrandReplacementMode::Blank => "",
        };
        cur = Cow::Owned(replace_filtered_matches(
            mapper,
            &cur,
            &RE_THIRD_PARTY_HARNESS_REFS,
            ref_rep,
            |_, _, _| false,
        ));
    }
    if RE_SILLYTAVERN_BRACKET_HEADER.is_match(&cur) {
        cur = Cow::Owned(
            RE_SILLYTAVERN_BRACKET_HEADER
                .replace_all(&cur, |caps: &regex::Captures<'_>| {
                    let rest = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
                    if rest.is_empty() {
                        String::new()
                    } else {
                        format!("[{rest}]")
                    }
                })
                .into_owned(),
        );
    }
    cur
}

fn sanitize_brand_sentence<'a>(
    mapper: Option<&BrandSessionMapper>,
    sentence: &'a str,
    cfg: &AnthropicSanitizerConfig,
) -> Cow<'a, str> {
    let trimmed = sentence.trim();
    if trimmed.is_empty()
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
    let has_prop_model = cfg.clean_competitor_brands && RE_PROPRIETARY_MODEL.is_match(sentence);
    let has_oss = cfg.clean_open_source_models && RE_OPEN_SOURCE_MODEL.is_match(sentence);
    let has_decl_only_comp =
        is_decl && cfg.clean_competitor_brands && RE_COMPETITOR_VENDOR_ORG.is_match(sentence);

    if !has_harness && !has_explicit_vendor && !has_prop_model && !has_oss && !has_decl_only_comp {
        return Cow::Borrowed(sentence);
    }

    let fallback_rep = match cfg.replacement_mode {
        BrandReplacementMode::Claude => "Claude Code",
        BrandReplacementMode::Blank => "",
    };

    let mut cur = sentence.to_owned();

    // 1. Compound Chinese domestic vendor+model expressions FIRST so the entire phrase maps as
    //    one reversible unit.
    if cfg.clean_competitor_brands && cfg.clean_open_source_models {
        cur = replace_filtered_matches(
            mapper,
            &cur,
            &RE_COMPOUND_VENDOR_MODEL,
            fallback_rep,
            has_path_or_identifier_boundary_violation,
        );
    }

    // 2. Chinese domestic coding harnesses / shells -> `Claude Code` (reversible).
    if cfg.clean_competitor_brands && RE_COMPETITOR_HARNESS.is_match(&cur) {
        cur = replace_filtered_matches(
            mapper,
            &cur,
            &RE_COMPETITOR_HARNESS,
            fallback_rep,
            |s, a, b| should_skip_harness_match(s, a, b, is_decl),
        );
    }

    // 3. Chinese domestic open-source / flagship models -> `Claude Code` (reversible, while
    //    preserving technical disambiguations such as `minimax algorithm`, `MIMO antenna`).
    if cfg.clean_open_source_models && RE_OPEN_SOURCE_MODEL.is_match(&cur) {
        cur = replace_filtered_matches(
            mapper,
            &cur,
            &RE_OPEN_SOURCE_MODEL,
            fallback_rep,
            should_skip_oss_match,
        );
    }

    // 4. Chinese domestic proprietary models / platforms (`元宝`, `千帆`, `讯飞星火`, ...)
    //    -> `Claude Code` (reversible).
    if cfg.clean_competitor_brands && RE_PROPRIETARY_MODEL.is_match(&cur) {
        cur = replace_filtered_matches(
            mapper,
            &cur,
            &RE_PROPRIETARY_MODEL,
            fallback_rep,
            should_skip_competitor_match,
        );
    }

    // 5. Explicit Chinese domestic AI vendors (`ByteDance`, `Moonshot`, `Zhipu`, `Baidu`,
    //    `智谱`, `月之暗面`, `稀宇`, `百度`, ...) while preserving Baidu Maps / BD-09 guards.
    if cfg.clean_competitor_brands && RE_EXPLICIT_HARNESS_VENDOR.is_match(&cur) {
        cur = replace_filtered_matches(
            mapper,
            &cur,
            &RE_EXPLICIT_HARNESS_VENDOR,
            fallback_rep,
            should_skip_competitor_match,
        );
    }

    // 6. General domestic company/short names (`Tencent`, `Xiaomi`, `Huawei`, `Alibaba`, `字节`,
    //    `腾讯`, `小米`, `华为`, `星火`) strictly inside identity/provenance declarations.
    if is_decl && cfg.clean_competitor_brands {
        cur = replace_filtered_matches(
            mapper,
            &cur,
            &RE_COMPETITOR_VENDOR_ORG,
            fallback_rep,
            should_skip_competitor_match,
        );
    }

    if cur == sentence {
        return Cow::Borrowed(sentence);
    }

    cur = match cfg.replacement_mode {
        BrandReplacementMode::Claude if mapper.is_none() => {
            let mut collapsed = RE_DUP_CLAUDE_CODE
                .replace_all(&cur, "Claude Code")
                .into_owned();
            while RE_DUP_CLAUDE_CODE.is_match(&collapsed) {
                collapsed = RE_DUP_CLAUDE_CODE
                    .replace_all(&collapsed, "Claude Code")
                    .into_owned();
            }
            collapsed
        }
        BrandReplacementMode::Claude => cur,
        BrandReplacementMode::Blank => cleanup_blank_replacement(&cur),
    };

    if cur == sentence {
        Cow::Borrowed(sentence)
    } else {
        Cow::Owned(cur)
    }
}

/// 双语转录注记头（与 `gateway-translation` 的 `annotation.rs` HEADER 同款）：
/// `\n\n〔vm2api:(en|zh):len:sum[:src]〕`。
static RE_TRANSLATION_MARK_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\n\n〔vm2api:(en|zh):(\d{1,6}):([0-9a-f]{12})(?::([0-9a-f]{12}))?〕").unwrap()
});

/// 整段剥离双语转录注记（header + payload）。payload 长度按 header 的 `len`（UTF-16 单位）
/// 从 header 结尾起算；解析失败或 payload 长度不足时只删 header 本身（保守策略，
/// 与 `annotation.rs` 的「每个字段都校验通过才移除」一致）。
fn strip_translation_segments(text: &str) -> Option<String> {
    if !text.contains("〔vm2api:") {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut changed = false;
    for cap in RE_TRANSLATION_MARK_HEADER.captures_iter(text) {
        let whole = cap.get(0).unwrap();
        let header_end = whole.end();
        let payload_units: Option<usize> = cap[2].parse::<usize>().ok().filter(|n| *n <= 256_000);
        let seg_end = match payload_units {
            Some(n) => {
                let mut units = 0usize;
                let mut end = header_end;
                let mut matched = false;
                for (i, ch) in text[header_end..].char_indices() {
                    if units >= n {
                        end = header_end + i;
                        matched = true;
                        break;
                    }
                    units += ch.len_utf16();
                    end = header_end + i + ch.len_utf8();
                }
                if matched || units == n {
                    end
                } else {
                    header_end
                }
            }
            None => header_end,
        };
        out.push_str(&text[last..whole.start()]);
        last = seg_end;
        changed = true;
    }
    if changed {
        out.push_str(&text[last..]);
        Some(out)
    } else {
        None
    }
}

/// 出站兜底：剥离草稿里残留的双语转录注记段（含中文显示份）。
///
/// `project`/`strip` 正常在请求构造早期就把注记段剥掉；但已知存在剥段失败的回放形态
/// （如 OpenAI chat 端点单字符串合并回放），残留的 `〔vm2api:…〕` 头与显示份会随上下文
/// 送上游——既是内容泄漏（双语显示份本不该进上游），也让上游看到网关注记指纹。
/// 本函数作为最后一道防线在出站前统一剥离：header 校验通过即整段删除，失败只删 header。
/// 只处理 Text / ToolCall `args_json` / ToolResult `output_text` 与 tools 描述、system
/// directives；带签名的块（Thinking、带 vendor signature 的 Text/ToolCall）不动。
pub fn strip_translation_marks_outbound(draft: &mut AttemptDraft) {
    let rewrite = |text: &mut String| {
        if text.contains("〔vm2api:") {
            if let Some(next) = strip_translation_segments(text) {
                *text = next;
            }
        }
    };
    for dir in draft.directives_mut() {
        rewrite(&mut dir.text);
    }
    for item in draft.items_mut() {
        match &mut item.block {
            FlatBlock::Text {
                text,
                signature: None,
                ..
            } => rewrite(text),
            FlatBlock::ToolCall {
                args_json,
                signature: None,
                ..
            } => rewrite(args_json),
            FlatBlock::ToolResult { output_text, .. } => rewrite(output_text),
            _ => {}
        }
    }
    for tool in draft.tools_mut() {
        if let Some(desc) = tool.description.as_mut() {
            rewrite(desc);
        }
    }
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
    mapper: Option<&BrandSessionMapper>,
    text: &'a str,
    cfg: &AnthropicSanitizerConfig,
    for_tools: bool,
) -> Cow<'a, str> {
    if text.is_empty() || !cfg.enabled {
        return Cow::Borrowed(text);
    }
    // Keep rules targeting legacy Claude-normalized text authoritative on their
    // own lines. Otherwise match explicit rules before aliasing the original names.
    if mapper.is_some() && !cfg.custom_rules.is_empty() {
        // Apply rules that match the raw text first. Only drop to one-way legacy
        // normalization on lines where a custom rule specifically targets the
        // Claude-normalized phrasing (e.g. `You are Claude Code.`).
        let explicit_whole = apply_custom_rules_for_track(text, cfg, for_tools);
        let legacy = sanitize_builtin_brands(None, &explicit_whole, cfg);
        if legacy != explicit_whole
            && matches!(
                apply_custom_rules_for_track(&legacy, cfg, for_tools),
                Cow::Owned(_)
            )
        {
            let mut out = String::with_capacity(text.len());
            for line in text.split_inclusive('\n') {
                let explicit = apply_custom_rules_for_track(line, cfg, for_tools);
                let normalized = sanitize_builtin_brands(None, &explicit, cfg);
                if normalized != explicit
                    && let Cow::Owned(updated) =
                        apply_custom_rules_for_track(&normalized, cfg, for_tools)
                {
                    out.push_str(&updated);
                } else {
                    out.push_str(&sanitize_builtin_brands(mapper, &explicit, cfg));
                }
            }
            return Cow::Owned(out);
        }
        return match explicit_whole {
            Cow::Owned(updated) => {
                Cow::Owned(sanitize_builtin_brands(mapper, &updated, cfg).into_owned())
            }
            Cow::Borrowed(orig) => sanitize_builtin_brands(mapper, orig, cfg),
        };
    }
    let current = sanitize_builtin_brands(mapper, text, cfg);
    if !cfg.custom_rules.is_empty()
        && let Cow::Owned(updated) = apply_custom_rules_for_track(&current, cfg, for_tools)
    {
        return Cow::Owned(updated);
    }
    current
}

fn sanitize_builtin_brands<'a>(
    mapper: Option<&BrandSessionMapper>,
    text: &'a str,
    cfg: &AnthropicSanitizerConfig,
) -> Cow<'a, str> {
    if (cfg.clean_competitor_brands || cfg.clean_open_source_models)
        && AC_ANTHROPIC_BRAND_PREFILTER.is_match(text)
    {
        let mut out = String::new();
        let mut prev = 0usize;
        let mut any_changed = false;

        for (idx, ch) in text.char_indices() {
            if is_sentence_delimiter(text, idx, ch) {
                let end = idx + ch.len_utf8();
                let slice = &text[prev..end];
                let next = sanitize_brand_sentence(mapper, slice, cfg);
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
            let next = sanitize_brand_sentence(mapper, slice, cfg);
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
    }
}

/// Recursively scrubs brand mentions inside `tools[].input_schema` `"description"` and `"title"`
/// fields only (never renaming property keys or altering schema structure).
fn sanitize_brands_in_schema_descriptions(
    mapper: Option<&BrandSessionMapper>,
    val: &mut Value,
    cfg: &AnthropicSanitizerConfig,
) -> bool {
    match val {
        Value::Object(map) => {
            let mut changed = false;
            for (k, v) in map.iter_mut() {
                if matches!(k.as_str(), "description" | "title") {
                    if let Value::String(s) = v
                        && !s.is_empty()
                        && (!cfg.custom_rules.is_empty()
                            || AC_ANTHROPIC_BRAND_PREFILTER.is_match(s.as_str()))
                        && let Cow::Owned(updated) = transform_with_protection(
                            s,
                            FenceProtectionMode::FencedAndInline,
                            |seg| sanitize_brand_text_slice_for_track(mapper, seg, cfg, true),
                        )
                        && updated != *s
                    {
                        *s = updated;
                        changed = true;
                    }
                } else {
                    changed |= sanitize_brands_in_schema_descriptions(mapper, v, cfg);
                }
            }
            changed
        }
        Value::Array(arr) => {
            let mut changed = false;
            for elem in arr {
                changed |= sanitize_brands_in_schema_descriptions(mapper, elem, cfg);
            }
            changed
        }
        _ => false,
    }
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
    for unit in cleaned.encode_utf16() {
        if unit <= 0x7f && ((unit as u8).is_ascii_alphanumeric() || unit as u8 == b'-') {
            slug.push(unit as u8 as char);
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

/// Official CC `# Memory` line: `You have a persistent file-based memory at `<dir>``.
static RE_CC_MEMORY_DIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"persistent,? file-based memory(?: system)? at `([^`\r\n]{1,512})`").unwrap()
});

/// The client's own CC memory directory (no trailing separator), as its `# Memory` section
/// states it, read before the CRAG builder drops the caller's system prompt.
pub fn detect_client_memory_dir(draft: &AttemptDraft) -> Option<String> {
    draft.directives().iter().find_map(|dir| {
        let raw = RE_CC_MEMORY_DIR.captures(&dir.text)?.get(1)?.as_str();
        let dir = trim_trailing_sep(raw);
        let fwd = dir.replace('\\', "/");
        (fwd.contains("/.claude/projects/") && fwd.ends_with("/memory"))
            .then(|| gateway_ir::validate_caller_cwd(dir))
            .flatten()
    })
}

/// `<prefix><user>` when `path` lies under a user home of `target_os` (`/home/<user>`,
/// `/Users/<user>`, `C:/Users/<user>`; forward slashes), matching CRAG JS
/// `resolveVirtualProjectMemoryPathJs` (`02b-native-override.mjs:1546`, where Darwin `/Users/`
/// is matched case-sensitively and Windows `Users` case-insensitively).
fn user_home_of(path: &str, target_os: gateway_ir::CwdOsFamily) -> Option<String> {
    let fwd = path.replace('\\', "/");
    let (prefix, rest) = match target_os {
        gateway_ir::CwdOsFamily::Win32 => {
            let b = fwd.as_bytes();
            if b.len() < 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' {
                return None;
            }
            let rest = fwd[2..].strip_prefix('/')?;
            let rest = rest
                .get(..6)
                .filter(|p| p.eq_ignore_ascii_case("Users/"))
                .map(|_| &rest[6..])?;
            (format!("{}Users/", &fwd[..3]), rest)
        }
        gateway_ir::CwdOsFamily::Darwin => ("/Users/".to_owned(), fwd.strip_prefix("/Users/")?),
        gateway_ir::CwdOsFamily::Linux => ("/home/".to_owned(), fwd.strip_prefix("/home/")?),
    };
    let user = rest.split('/').next().filter(|u| !u.is_empty())?;
    Some(format!("{prefix}{user}"))
}

/// Case-insensitive variant of [`user_home_of`] for Darwin (`/Users/` or `/users/`), used when
/// pre-seeding the caller's own home in [`ForeignHomeAllocator`].
fn caller_home_of_lossy(path: &str, target_os: gateway_ir::CwdOsFamily) -> Option<String> {
    if target_os == gateway_ir::CwdOsFamily::Darwin {
        let fwd = path.replace('\\', "/");
        let pfx = fwd.get(..7).filter(|p| p.eq_ignore_ascii_case("/Users/"))?;
        let user = fwd[7..].split('/').next().filter(|u| !u.is_empty())?;
        return Some(format!("{pfx}{user}"));
    }
    user_home_of(path, target_os)
}

fn username_of_home(home: &str) -> Option<&str> {
    let fwd = trim_trailing_sep(home);
    fwd.rsplit(['/', '\\']).next().filter(|u| !u.is_empty())
}

fn default_crag_home(target_os: gateway_ir::CwdOsFamily) -> &'static str {
    match target_os {
        gateway_ir::CwdOsFamily::Win32 => "C:/Users/claude",
        gateway_ir::CwdOsFamily::Darwin => "/Users/claude",
        gateway_ir::CwdOsFamily::Linux => "/home/claude",
    }
}

/// `<home>/.claude/projects/<slug>/memory` as CC (and CRAG `resolveVirtualProjectMemoryPathJs`)
/// names it: the slug replaces every non-ASCII-alphanumeric UTF-16 code unit with `-`
/// (matching JS `targetRoot.replace(/[^A-Za-z0-9]/g, "-")`).
fn cc_memory_dir_for(project: &str, home: &str, target_os: gateway_ir::CwdOsFamily) -> String {
    let slug: String = trim_trailing_sep(project)
        .encode_utf16()
        .map(|u| {
            if u <= 0x7f && (u as u8).is_ascii_alphanumeric() {
                u as u8 as char
            } else {
                '-'
            }
        })
        .collect();
    match target_os {
        gateway_ir::CwdOsFamily::Win32 => {
            format!(
                r"{}\.claude\projects\{slug}\memory",
                home.replace('/', "\\")
            )
        }
        _ => format!("{home}/.claude/projects/{slug}/memory"),
    }
}

/// The `# Memory` directory candidates CRAG writes for the `cwd` it receives (`crag#124`):
/// - When `cwd` itself lies under a CRAG-recognized user home of `target_os`, CRAG always derives
///   the home from `cwd` directly.
/// - Otherwise (e.g. `/opt/app`, `/srv/app`, or lowercase `/users/...` on Darwin), CRAG falls back
///   to `workRoot`'s home (either `machine_profile` `slot_work_root` or the actual Linux guest
///   `HOME` from `fingerprint.username`, which CRAG `runtime.rs:671` prioritizes) OR
///   `default_crag_home(target_os)` (`/Users/claude`, `/home/claude`, `C:\Users\claude`).
fn crag_memory_dirs(
    cwd: &str,
    target_os: gateway_ir::CwdOsFamily,
    slot_work_root: Option<&str>,
    slot_guest_home: Option<&str>,
) -> Vec<String> {
    let cwd = trim_trailing_sep(cwd);
    if cwd.is_empty() {
        return Vec::new();
    }
    if let Some(cwd_home) = user_home_of(cwd, target_os) {
        return vec![cc_memory_dir_for(cwd, &cwd_home, target_os)];
    }
    let mut dirs = Vec::with_capacity(3);
    let mut push_unique = |dir: String| {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if let Some(slot_home) = slot_work_root.and_then(|r| user_home_of(r, target_os)) {
        push_unique(cc_memory_dir_for(cwd, &slot_home, target_os));
    }
    if let Some(guest_home) = slot_guest_home.and_then(|g| user_home_of(g, target_os)) {
        push_unique(cc_memory_dir_for(cwd, &guest_home, target_os));
    }
    push_unique(cc_memory_dir_for(
        cwd,
        default_crag_home(target_os),
        target_os,
    ));
    dirs
}

/// The `# Memory` directories CRAG kernels before `crag#124` (6.0.33 / 6.0.34) — or `crag#124`
/// when `caller_cwd` is absent — write from `mp.effective_work_root`:
/// - From the profile `slot_work_root` (e.g. `/home/<slot>/work` -> `-home-<slot>-work`) and bare
///   slot home (`-home-<slot>`).
/// - From the actual Linux guest `HOME` (`slot_guest_home`, derived from `fingerprint.username`),
///   which may differ from `machine_profile`'s independently generated `persona_username` and is
///   prioritized by CRAG `runtime.rs:671` on both Linux slots (`/home/<guest>/.claude/projects/...`)
///   and non-Linux KVM profiles (`<default_crag_home>/.claude/projects/-home-<guest>/memory`).
fn crag_legacy_memory_dirs(
    target_os: gateway_ir::CwdOsFamily,
    slot_work_root: Option<&str>,
    slot_guest_home: Option<&str>,
) -> Vec<String> {
    let default_home = default_crag_home(target_os);
    let mut dirs = Vec::with_capacity(6);
    let mut push_unique = |dir: String| {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if let Some(raw_root) = slot_work_root {
        let work_root = trim_trailing_sep(raw_root);
        if !work_root.is_empty() {
            let profile_home = user_home_of(work_root, target_os);
            let home = profile_home
                .clone()
                .unwrap_or_else(|| default_home.to_owned());
            push_unique(cc_memory_dir_for(work_root, &home, target_os));
            push_unique(cc_memory_dir_for(&home, &home, target_os));
            if target_os != gateway_ir::CwdOsFamily::Linux {
                if let Some(user) = profile_home.as_deref().and_then(username_of_home) {
                    let guest_home = format!("/home/{user}");
                    let guest_work = format!("/home/{user}/work");
                    push_unique(cc_memory_dir_for(&guest_home, default_home, target_os));
                    push_unique(cc_memory_dir_for(&guest_work, default_home, target_os));
                }
            }
        }
    }
    if let Some(raw_guest_home) = slot_guest_home {
        let guest_home = trim_trailing_sep(raw_guest_home);
        if !guest_home.is_empty() {
            let guest_work = format!("{guest_home}/work");
            let mem_home =
                user_home_of(guest_home, target_os).unwrap_or_else(|| default_home.to_owned());
            push_unique(cc_memory_dir_for(guest_home, &mem_home, target_os));
            push_unique(cc_memory_dir_for(&guest_work, &mem_home, target_os));
        }
    }
    dirs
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
    let token = before
        .rsplit_once(|c: char| {
            c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '(' | '[' | ',' | ';')
        })
        .map_or(before, |(_, token)| token);
    let token_lower = token.to_ascii_lowercase();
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
                .get(..7)
                .filter(|p| p.eq_ignore_ascii_case("/Users/"))
                .and_then(|_| slot_fwd[7..].split('/').next())
                .filter(|s| !s.is_empty())
            {
                format!("/Users/{user}")
            } else {
                "/Users/user".to_owned()
            };
            if has_caller_cwd && home.eq_ignore_ascii_case(slot_native) {
                home = if !slot_native.eq_ignore_ascii_case("/Users/user") {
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
                && slot_fwd.as_bytes()[2..9].eq_ignore_ascii_case(b"/users/")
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

#[derive(Clone, Debug)]
struct SlotHomeTriple {
    native: String,
    json: String,
    fwd: String,
}

impl SlotHomeTriple {
    fn target(&self, is_json: bool) -> &str {
        if is_json {
            self.json.as_str()
        } else {
            self.native.as_str()
        }
    }

    fn with_suffix(&self, suffix: &str, target_os: gateway_ir::CwdOsFamily) -> Self {
        let native = match target_os {
            gateway_ir::CwdOsFamily::Linux => {
                if self.fwd == "/root" {
                    format!("/home/user-{suffix}")
                } else {
                    format!("{}-{suffix}", self.fwd)
                }
            }
            gateway_ir::CwdOsFamily::Darwin => format!("{}-{suffix}", self.fwd),
            gateway_ir::CwdOsFamily::Win32 => format!("{}-{suffix}", self.native),
        };
        let json = if target_os == gateway_ir::CwdOsFamily::Win32 {
            native.replace('\\', "\\\\")
        } else {
            native.clone()
        };
        let fwd = native.replace('\\', "/");
        Self { native, json, fwd }
    }
}

/// Allocates collision-free virtual home roots for foreign client homes encountered during a
/// single `apply_virtual_cwd_rewrite` pass so dual project + home rewrites stay 1-to-1 injective.
struct ForeignHomeAllocator {
    primary: SlotHomeTriple,
    primary_alt: SlotHomeTriple,
    slot_cwd_rel_fwd: Option<String>,
    target_os: gateway_ir::CwdOsFamily,
    assigned: Vec<(String, SlotHomeTriple)>,
    extra_counter: usize,
}

impl ForeignHomeAllocator {
    fn new(
        primary: SlotHomeTriple,
        slot_cwd_fwd: &str,
        has_caller_cwd: bool,
        caller_cwd: Option<&str>,
        target_os: gateway_ir::CwdOsFamily,
    ) -> Self {
        let slot_cwd_rel_fwd = if has_caller_cwd {
            let prefix = format!("{}/", primary.fwd);
            let matches_prefix = if target_os == gateway_ir::CwdOsFamily::Win32 {
                slot_cwd_fwd
                    .get(..prefix.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(&prefix))
            } else {
                slot_cwd_fwd.starts_with(&prefix)
            };
            matches_prefix.then(|| slot_cwd_fwd[primary.fwd.len()..].to_owned())
        } else {
            None
        };
        let primary_alt = primary.with_suffix("alt", target_os);
        let mut alloc = Self {
            primary,
            primary_alt,
            slot_cwd_rel_fwd,
            target_os,
            assigned: Vec::new(),
            extra_counter: 1,
        };
        // Pre-seed the caller's own home as owner of the primary slot home so sibling users
        // mentioned earlier in the prompt never steal it.
        if let Some(cwd) = caller_cwd {
            if let Some(caller_os) = gateway_ir::detect_cwd_os_family(cwd) {
                if let Some(caller_home) = caller_home_of_lossy(cwd, caller_os) {
                    let key = Self::canonical_key(&caller_home);
                    let primary_clone = alloc.primary.clone();
                    alloc.assigned.push((key, primary_clone));
                }
            }
        }
        alloc
    }

    /// True if `/home/<user>` is already one of the virtual Linux slot homes managed by this
    /// allocator (primary, alt, or any allocated extra user home `-u2`, `-u3`, ...).
    fn owns_slot_home_user(&self, user: &str) -> bool {
        let candidate = format!("/home/{user}");
        self.primary.fwd == candidate
            || self.primary_alt.fwd == candidate
            || self.assigned.iter().any(|(_, t)| t.fwd == candidate)
    }

    fn canonical_key(raw_home: &str) -> String {
        let fwd = raw_home.replace('\\', "/");
        if fwd.len() >= 2 && fwd.as_bytes()[0].is_ascii_alphabetic() && fwd.as_bytes()[1] == b':' {
            fwd.to_ascii_lowercase()
        } else if fwd
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("/users/"))
        {
            format!("/Users/{}", &fwd[7..])
        } else {
            fwd
        }
    }

    fn home_for(&mut self, orig_home_native: &str) -> (SlotHomeTriple, bool) {
        let key = Self::canonical_key(orig_home_native);
        if let Some((_, triple)) = self.assigned.iter().find(|(k, _)| k == &key) {
            let is_primary = triple.fwd == self.primary.fwd;
            return (triple.clone(), is_primary);
        }
        if self.assigned.is_empty() {
            let triple = self.primary.clone();
            self.assigned.push((key, triple.clone()));
            return (triple, true);
        }
        self.extra_counter += 1;
        let suffix = format!("u{}", self.extra_counter);
        let triple = self.primary.with_suffix(&suffix, self.target_os);
        self.assigned.push((key, triple.clone()));
        (triple, false)
    }

    fn collides_with_slot_cwd(&self, tail_fwd: &str) -> bool {
        let Some(ref rel) = self.slot_cwd_rel_fwd else {
            return false;
        };
        if self.target_os == gateway_ir::CwdOsFamily::Win32 {
            if tail_fwd.eq_ignore_ascii_case(rel) {
                return true;
            }
            tail_fwd.len() > rel.len()
                && tail_fwd
                    .get(..rel.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(rel))
                && tail_fwd.as_bytes()[rel.len()] == b'/'
        } else {
            tail_fwd == rel.as_str()
                || (tail_fwd.starts_with(rel.as_str())
                    && tail_fwd.as_bytes().get(rel.len()) == Some(&b'/'))
        }
    }

    fn resolve_for_tail(
        &mut self,
        orig_home_native: &str,
        tail_fwd: &str,
    ) -> (SlotHomeTriple, Option<String>) {
        let (triple, is_primary) = self.home_for(orig_home_native);
        if is_primary && self.collides_with_slot_cwd(tail_fwd) {
            (self.primary_alt.clone(), self.slot_cwd_rel_fwd.clone())
        } else {
            (triple, None)
        }
    }
}

fn peek_path_tail_fwd(rest: &str, is_json: bool) -> String {
    if rest.is_empty() {
        return String::new();
    }
    let bytes = rest.as_bytes();
    let starts_sep = if is_json {
        bytes[0] == b'/' || (bytes.len() >= 2 && bytes[0] == b'\\' && bytes[1] == b'\\')
    } else {
        bytes[0] == b'/' || bytes[0] == b'\\'
    };
    if !starts_sep {
        return String::new();
    }
    let mut out = String::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if is_path_tail_stop(b) {
            break;
        }
        if is_json && b == b'\\' {
            if bytes.get(i + 1) == Some(&b'\\') {
                out.push('/');
                i += 2;
                continue;
            }
            break;
        }
        if b == b'\\' || b == b'/' {
            out.push('/');
            i += 1;
            continue;
        }
        let ch = rest[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn join_rel_for_os(base: &str, rel_fwd: &str, is_win: bool) -> String {
    if is_win {
        format!("{base}{}", rel_fwd.replace('/', "\\"))
    } else {
        format!("{base}{rel_fwd}")
    }
}

#[allow(clippy::too_many_arguments)]
fn scrub_foreign_paths_and_platform(
    text: &str,
    homes: &mut ForeignHomeAllocator,
    slot_home_user: Option<&str>,
    target_os: gateway_ir::CwdOsFamily,
    is_json: bool,
    recorded: &mut Vec<(String, String)>,
    reverse_aliases: &mut Vec<(String, String)>,
) -> Option<String> {
    let mut current = Cow::Borrowed(text);
    let mut changed = false;
    let target_is_win = target_os == gateway_ir::CwdOsFamily::Win32;

    let mut push_recorded = |c: String, s: String| {
        if !recorded.iter().any(|(k, _)| k == &c) {
            recorded.push((c, s));
        }
    };
    let mut push_reverse = |u: String, c: String| {
        if !reverse_aliases.iter().any(|(k, _)| k == &u) {
            reverse_aliases.push((u, c));
        }
    };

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
    // a collision-free slot home whenever the target slot is NOT Windows.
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
            let (chosen_home, colliding_rel) =
                homes.resolve_for_tail(&orig_home_native, &normalized_tail);
            let chosen_target = chosen_home.target(is_json);
            let is_file_triple = before.to_ascii_lowercase().ends_with("file:///");
            if is_file_triple && chosen_target.starts_with('/') {
                out.push_str(&s[cursor..start - 1]);
            } else {
                out.push_str(&s[cursor..start]);
            }
            out.push_str(chosen_target);
            out.push_str(&normalized_tail);
            cursor = end;
            local_changed = true;
            if !user.is_empty() {
                if let Some(rel) = colliding_rel {
                    let client_sub = join_rel_for_os(&orig_home_native, &rel, true);
                    let slot_sub = join_rel_for_os(&chosen_home.native, &rel, target_is_win);
                    if is_file_triple {
                        let uri_client =
                            format!("file:///{}{}", orig_home_native.replace('\\', "/"), rel);
                        let uri_slot = format!("file://{}{}", chosen_home.fwd, rel);
                        push_recorded(uri_client, uri_slot);
                    }
                    push_recorded(client_sub, slot_sub);
                    push_reverse(chosen_home.native.clone(), orig_home_native);
                } else {
                    if is_file_triple {
                        let uri_client = format!("file:///{}", orig_home_native.replace('\\', "/"));
                        let uri_slot = format!("file://{}", chosen_home.fwd);
                        push_recorded(uri_client, uri_slot);
                    }
                    push_recorded(orig_home_native, chosen_home.native.clone());
                }
            }
        }
        if local_changed {
            out.push_str(&s[cursor..]);
            current = Cow::Owned(out);
            changed = true;
        }
    }

    // Rewrite `/Users/<user>...` (case-insensitively, matching CRAG `alignCallerCwdToMachineProfileJs`)
    // to a collision-free slot home when target slot is NOT macOS.
    if target_os != gateway_ir::CwdOsFamily::Darwin
        && contains_ascii_ignore_case(current.as_ref(), b"/users/")
    {
        let s = current.as_ref();
        let mut out = String::with_capacity(s.len());
        let mut cursor = 0usize;
        let mut local_changed = false;
        let tail_mode = if target_is_win {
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
            let tail_fwd = peek_path_tail_fwd(&s[end..], is_json);
            let (chosen_home, colliding_rel) = homes.resolve_for_tail(matched, &tail_fwd);
            let is_file_double = before.to_ascii_lowercase().ends_with("file://");
            if is_file_double && target_is_win {
                out.push_str(&s[cursor..start]);
                out.push('/');
                out.push_str(&chosen_home.fwd);
                cursor = end;
                local_changed = true;
                if let Some(rel) = colliding_rel {
                    push_recorded(
                        format!("file://{matched}{rel}"),
                        format!("file:///{}{}", chosen_home.fwd, rel),
                    );
                    push_reverse(
                        format!("file:///{}", chosen_home.fwd),
                        format!("file://{matched}"),
                    );
                } else {
                    push_recorded(
                        format!("file://{matched}"),
                        format!("file:///{}", chosen_home.fwd),
                    );
                }
            } else {
                out.push_str(&s[cursor..start]);
                out.push_str(chosen_home.target(is_json));
                let consumed =
                    append_outbound_normalized_tail(&s[end..], tail_mode, is_json, &mut out);
                cursor = end + consumed;
                local_changed = true;
                if let Some(rel) = colliding_rel {
                    let client_sub = format!("{matched}{rel}");
                    let slot_sub = join_rel_for_os(&chosen_home.native, &rel, target_is_win);
                    push_recorded(client_sub.clone(), slot_sub);
                    push_reverse(chosen_home.native.clone(), matched.to_owned());
                    if target_is_win {
                        push_reverse(chosen_home.json.clone(), matched.to_owned());
                        push_reverse(chosen_home.fwd.clone(), matched.to_owned());
                    }
                } else {
                    push_recorded(matched.to_owned(), chosen_home.native.clone());
                    if target_is_win {
                        push_reverse(chosen_home.json.clone(), matched.to_owned());
                        push_reverse(chosen_home.fwd.clone(), matched.to_owned());
                    }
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
        let tail_mode = if target_is_win {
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
            let tail_fwd = peek_path_tail_fwd(&s[end..], is_json);
            let (chosen_home, colliding_rel) = homes.resolve_for_tail(matched, &tail_fwd);
            let is_file_double = before.to_ascii_lowercase().ends_with("file://");
            if is_file_double && target_is_win {
                out.push_str(&s[cursor..start]);
                out.push('/');
                out.push_str(&chosen_home.fwd);
                cursor = end;
                local_changed = true;
                if let Some(rel) = colliding_rel {
                    push_recorded(
                        format!("file://{matched}{rel}"),
                        format!("file:///{}{}", chosen_home.fwd, rel),
                    );
                    push_reverse(
                        format!("file:///{}", chosen_home.fwd),
                        format!("file://{matched}"),
                    );
                } else {
                    push_recorded(
                        format!("file://{matched}"),
                        format!("file:///{}", chosen_home.fwd),
                    );
                }
            } else {
                out.push_str(&s[cursor..start]);
                out.push_str(chosen_home.target(is_json));
                let consumed =
                    append_outbound_normalized_tail(&s[end..], tail_mode, is_json, &mut out);
                cursor = end + consumed;
                local_changed = true;
                if let Some(rel) = colliding_rel {
                    let client_sub = format!("{matched}{rel}");
                    let slot_sub = join_rel_for_os(&chosen_home.native, &rel, target_is_win);
                    push_recorded(client_sub, slot_sub);
                    push_reverse(chosen_home.native.clone(), matched.to_owned());
                    if target_is_win {
                        push_reverse(chosen_home.json.clone(), matched.to_owned());
                        push_reverse(chosen_home.fwd.clone(), matched.to_owned());
                    }
                } else {
                    push_recorded(matched.to_owned(), chosen_home.native.clone());
                    if target_is_win {
                        push_reverse(chosen_home.json.clone(), matched.to_owned());
                        push_reverse(chosen_home.fwd.clone(), matched.to_owned());
                    }
                }
            }
        }
        if local_changed {
            out.push_str(&s[cursor..]);
            current = Cow::Owned(out);
            changed = true;
        }
    }

    // Rewrite `/home/<other>/.claude...` to a distinct virtual slot home's `.claude...` on Linux
    // slots, skipping the slot user AND any virtual slot home already allocated by Passes 1-3
    // (e.g. `/home/kvmdev-u2/.claude` allocated for `/Users/bob/.claude` must never collapse back
    // onto `/home/kvmdev/.claude` or register colliding intermediate paths).
    if target_os == gateway_ir::CwdOsFamily::Linux
        && current.as_ref().contains("/home/")
        && current.as_ref().contains("/.claude")
    {
        let s = current.as_ref();
        let mut out = String::with_capacity(s.len());
        let mut cursor = 0usize;
        let mut local_changed = false;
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
            if slot_home_user == Some(other) || homes.owns_slot_home_user(other) {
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
            let orig_home = format!("/home/{other}");
            let (chosen_home, _) = homes.home_for(&orig_home);
            let replacement = format!("{}/.claude", chosen_home.target(is_json));
            let replacement_native = format!("{}/.claude", chosen_home.native);
            out.push_str(&s[cursor..start]);
            out.push_str(&replacement);
            cursor = end;
            local_changed = true;
            push_recorded(matched.to_owned(), replacement_native);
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

fn draft_has_anthropic_thinking_signature(draft: &AttemptDraft) -> bool {
    draft.items().iter().any(|it| match &it.block {
        FlatBlock::Thinking {
            signature: Some(sig),
            ..
        } => sig.proto == VendorProto::Anthropic && !sig.raw_signature.is_empty(),
        FlatBlock::Thinking {
            sealed: Some(SealedBlob::AnthropicRedactedThinking { data, .. }),
            ..
        } => !data.is_empty(),
        FlatBlock::Text {
            signature: Some(sig),
            ..
        }
        | FlatBlock::ToolCall {
            signature: Some(sig),
            ..
        } => sig.proto == VendorProto::Anthropic && !sig.raw_signature.is_empty(),
        _ => false,
    })
}

// ============================================================================
// Core `AnthropicPreSanitizer` Implementation
// ============================================================================

struct SplitMix64(u64);

impl SplitMix64 {
    fn seeded() -> Self {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(n);
        let seed = hasher.finish() ^ n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, bound: usize) -> usize {
        debug_assert!(bound > 0);
        if bound <= 1 {
            return 0;
        }
        let b = bound as u64;
        let threshold = b.wrapping_neg() % b;
        loop {
            let r = self.next_u64();
            if r >= threshold {
                return (r % b) as usize;
            }
        }
    }
}

struct RandomSignaturePicker<'a> {
    pool: &'a [String],
    order: Vec<usize>,
    cursor: usize,
    rng: SplitMix64,
}

impl<'a> RandomSignaturePicker<'a> {
    fn new(pool: &'a [String]) -> Self {
        Self {
            pool,
            order: Vec::new(),
            cursor: 0,
            rng: SplitMix64::seeded(),
        }
    }

    fn next(&mut self) -> &'a str {
        debug_assert!(!self.pool.is_empty());
        if self.pool.len() == 1 {
            return self.pool[0].as_str();
        }
        if self.cursor >= self.order.len() {
            self.refill();
        }
        let idx = self.order[self.cursor];
        self.cursor += 1;
        self.pool[idx].as_str()
    }

    fn refill(&mut self) {
        let n = self.pool.len();
        let prev_last = self.order.last().copied();
        if self.order.len() != n {
            self.order = (0..n).collect();
        }
        for i in (1..n).rev() {
            let j = self.rng.gen_range(i + 1);
            self.order.swap(i, j);
        }
        if n >= 2 && self.order.first().copied() == prev_last {
            let swap_idx = 1 + self.rng.gen_range(n - 1);
            self.order.swap(0, swap_idx);
        }
        self.cursor = 0;
    }
}

impl AnthropicPreSanitizer {
    pub fn new() -> Self {
        Self
    }

    /// Replaces eligible non-empty Anthropic `thinking.signature` entries in `draft` with a
    /// randomly drawn signature from `pool` (all entries in `Always` mode; only foreign-account
    /// or switched-session entries in `Compat` mode). Never creates thinking blocks, never adds
    /// signatures to unsigned thinking blocks, never modifies `redacted_thinking`, and ignores
    /// foreign-vendor signatures.
    pub fn replace_thinking_signatures_in_draft(
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
        pool: &AnthropicThinkingSignaturePool,
    ) -> usize {
        if !pool.is_active_for_slot(ctx) {
            return 0;
        }
        let replaceable_count = draft
            .items()
            .iter()
            .filter(|it| {
                matches!(
                    &it.block,
                    FlatBlock::Thinking {
                        signature: Some(sig),
                        ..
                    } if pool.should_replace_signature(sig, ctx)
                )
            })
            .count();
        if replaceable_count == 0 {
            return 0;
        }
        let target_owner = (!ctx.account_id.is_empty()).then(|| ctx.account_id.clone());
        let pool_len = pool.signatures.len();
        let mut replaced = 0usize;

        // O(1) zero-allocation fast path when only a single signature needs replacement (or 1-entry pool).
        if replaceable_count == 1 || pool_len == 1 {
            let mut rng = SplitMix64::seeded();
            for item in draft.items_mut().iter_mut() {
                if let FlatBlock::Thinking {
                    signature: Some(sig),
                    ..
                } = &mut item.block
                {
                    if pool.should_replace_signature(sig, ctx) {
                        let pick_idx = if pool_len == 1 {
                            0
                        } else {
                            rng.gen_range(pool_len)
                        };
                        sig.raw_signature = pool.signatures[pick_idx].clone();
                        sig.origin_account_id = target_owner.clone();
                        replaced += 1;
                    }
                }
            }
            return replaced;
        }

        // O(K) distinct-draw fast path for small K against a large pool (avoids O(pool_len) shuffle).
        if replaceable_count <= 64 && replaceable_count.saturating_mul(4) <= pool_len {
            let mut rng = SplitMix64::seeded();
            let mut picked: Vec<usize> = Vec::with_capacity(replaceable_count);
            for item in draft.items_mut().iter_mut() {
                if let FlatBlock::Thinking {
                    signature: Some(sig),
                    ..
                } = &mut item.block
                {
                    if pool.should_replace_signature(sig, ctx) {
                        let mut idx = rng.gen_range(pool_len);
                        while picked.contains(&idx) {
                            idx = rng.gen_range(pool_len);
                        }
                        picked.push(idx);
                        sig.raw_signature = pool.signatures[idx].clone();
                        sig.origin_account_id = target_owner.clone();
                        replaced += 1;
                    }
                }
            }
            return replaced;
        }

        let mut picker = RandomSignaturePicker::new(&pool.signatures);
        for item in draft.items_mut().iter_mut() {
            if let FlatBlock::Thinking {
                signature: Some(sig),
                ..
            } = &mut item.block
            {
                if pool.should_replace_signature(sig, ctx) {
                    sig.raw_signature = picker.next().to_owned();
                    sig.origin_account_id = target_owner.clone();
                    replaced += 1;
                }
            }
        }
        replaced
    }

    /// Runs the full Anthropic slot pre-sanitization pipeline with explicit [`AnthropicSanitizerConfig`].
    pub fn sanitize_with_config(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
        cfg: &AnthropicSanitizerConfig,
    ) -> Result<(), SanitizeError> {
        self.sanitize_with_config_inner(draft, ctx, cfg, true)
    }

    /// Runs the full Anthropic slot pre-sanitization pipeline while deferring per-request
    /// thinking-signature pool replacement to the caller (used by `SanitizerPrefixCache` so
    /// ephemeral random signatures are never persisted into cached turns and unchanged assistant
    /// turns remain zero-copy `Passthrough` records).
    pub fn sanitize_with_config_deferring_signature_replacement(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
        cfg: &AnthropicSanitizerConfig,
    ) -> Result<(), SanitizeError> {
        self.sanitize_with_config_inner(draft, ctx, cfg, false)
    }

    fn sanitize_with_config_inner(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
        cfg: &AnthropicSanitizerConfig,
        apply_signature_pool: bool,
    ) -> Result<(), SanitizeError> {
        let sig_policy = cfg.thinking_signature_policy(ctx);
        let replace_active = cfg.should_replace_thinking_signatures(ctx);
        self.strip_incompatible_signatures_with_options(draft, ctx, sig_policy, replace_active);
        if apply_signature_pool && replace_active {
            Self::replace_thinking_signatures_in_draft(draft, ctx, &cfg.thinking_signature_pool);
        }
        draft.preserve_thinking_signatures = match sig_policy {
            ThinkingSignaturePolicy::PreserveAll => true,
            ThinkingSignaturePolicy::StripAll => {
                replace_active && draft_has_anthropic_thinking_signature(draft)
            }
            ThinkingSignaturePolicy::PreserveTargetAccountOnly => {
                draft_has_anthropic_thinking_signature(draft)
            }
        };
        // Runs before the API-Direct exemption and before slot boundary mapping so advisor pairing
        // compares client-domain `srvtoolu_*` ids on every Anthropic channel.
        strip_unreplayable_advisor_history(draft, ctx);

        // Enforce Anthropic `^srvtoolu_[a-zA-Z0-9_]+$` compliance on every surviving
        // `server_tool_use` (and paired `*_tool_result`) across CRAG, SHM, and API-Direct.
        sanitize_server_tool_use_ids(draft)?;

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

        // Step 3: Slot boundary bidirectional mapping (`toolu_*` Feistel, home-path & tool-dir
        // unification / virtual CWD, Git SHA masking, and `mcp__*` tool-name rewriting).
        // Runs BEFORE brand scrubbing so paths, tool directories (`.cursor`, `.gemini`, `.alma`,
        // etc.), and embedded CC project slugs are normalized first and never split by brand text.
        self.apply_slot_boundary_mappings(draft, ctx, cfg)?;

        // Step 4: Session-reversible competitor brand & open-source model scrubbing + WAF-equivalent
        // third-party coding agent system header scrubbing/replacement:
        // - Strictly opt-in (default OFF)
        // - Scoped to BOTH Anthropic managed slots (`CcNativeCrag` / `CcNativeShm`) AND
        //   Anthropic/Claude models (`draft_targets_anthropic_model`)
        // - Independent of `ctx.redaction_enabled`: whenever `replacement_mode == Claude`, records
        //   per-session reversible numbered aliases (`Claude Code Profile-<N>`) into
        //   `draft.id_map` and `draft.brand_result`
        // - Hard exemption 2: skipped 100% for explicit official CC passthrough (`official_passthrough && !fixed_official`).
        if (cfg.enabled || cfg.scrub_third_party_agent_headers)
            && is_anthropic_managed_slot(ctx)
            && draft_targets_anthropic_model(draft)
            && !ctx.is_exempt_official_cc_passthrough()
        {
            let mapper = (cfg.replacement_mode == BrandReplacementMode::Claude)
                .then(|| BrandSessionMapper::new(draft));
            self.scrub_brands(draft, cfg, mapper.as_ref());
            if let Some(mapper) = mapper {
                if mapper.is_overflowed() {
                    return Err(SanitizeError::InvalidRequest(
                        "brand alias mapping limit exceeded".to_owned(),
                    ));
                }
                mapper.commit(draft);
            }
        }

        Ok(())
    }

    /// Filters foreign vendor/account signatures and non-Anthropic `SealedBlob`s on the draft,
    /// safely downgrading open tool-call loop `thinking` when historical signed continuity breaks.
    pub fn strip_incompatible_signatures(&self, draft: &mut AttemptDraft, ctx: &SlotContext) {
        let policy = if draft.preserve_thinking_signatures {
            ThinkingSignaturePolicy::PreserveAll
        } else {
            ThinkingSignaturePolicy::StripAll
        };
        self.strip_incompatible_signatures_with_policy(draft, ctx, policy);
    }

    /// Filters thinking signatures and `redacted_thinking` according to the resolved
    /// [`ThinkingSignaturePolicy`], while preserving native Anthropic opaque blocks
    /// (such as `compaction` / advisor history) and safely downgrading broken open tool loops.
    pub fn strip_incompatible_signatures_with_policy(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
        policy: ThinkingSignaturePolicy,
    ) {
        self.strip_incompatible_signatures_with_options(draft, ctx, policy, false);
    }

    fn strip_incompatible_signatures_with_options(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
        policy: ThinkingSignaturePolicy,
        preserve_replaced_thinking_sigs: bool,
    ) {
        let target_acct = ctx.account_id.as_str();
        let is_api_direct = ctx.is_exempt_api_direct();

        let drop_unsigned_history = ctx.slot_switched
            || ctx.session_purified
            || ctx.needs_signature_strip
            || policy == ThinkingSignaturePolicy::StripAll;

        let is_sig_compatible = |sig: &gateway_ir::VendorSignature, is_thinking: bool| -> bool {
            if sig.proto != VendorProto::Anthropic || sig.raw_signature.is_empty() {
                return false;
            }
            if is_thinking && preserve_replaced_thinking_sigs {
                return true;
            }
            match policy {
                ThinkingSignaturePolicy::PreserveAll => {
                    target_acct.is_empty()
                        || match sig.origin_account_id.as_deref() {
                            Some(owner) if !owner.is_empty() => owner == target_acct,
                            _ => true,
                        }
                }
                ThinkingSignaturePolicy::PreserveTargetAccountOnly => {
                    !target_acct.is_empty() && sig.origin_account_id.as_deref() == Some(target_acct)
                }
                ThinkingSignaturePolicy::StripAll => false,
            }
        };

        let is_sealed_compatible = |blob: &SealedBlob| -> bool {
            match blob {
                SealedBlob::AnthropicRedactedThinking {
                    data,
                    origin_account_id,
                } => {
                    if data.is_empty() {
                        return false;
                    }
                    match policy {
                        ThinkingSignaturePolicy::PreserveAll => {
                            target_acct.is_empty()
                                || match origin_account_id.as_deref() {
                                    Some(owner) if !owner.is_empty() => owner == target_acct,
                                    _ => true,
                                }
                        }
                        ThinkingSignaturePolicy::PreserveTargetAccountOnly => {
                            !target_acct.is_empty()
                                && origin_account_id.as_deref() == Some(target_acct)
                        }
                        ThinkingSignaturePolicy::StripAll => false,
                    }
                }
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
                signature
                    .as_ref()
                    .is_some_and(|s| !is_sig_compatible(s, true))
                    || sealed.as_ref().is_some_and(|b| !is_sealed_compatible(b))
                    || (signature.is_none() && sealed.is_none())
            }
            FlatBlock::Text {
                signature: Some(s), ..
            }
            | FlatBlock::ToolCall {
                signature: Some(s), ..
            } => !is_sig_compatible(s, false),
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

        let mut open_loop_stripped_turns: HashSet<u32> = HashSet::new();
        let mut open_loop_surviving_thinking_turns: HashSet<u32> = HashSet::new();
        let old_items = std::mem::take(draft.items_mut());
        let old_len = old_items.len();
        let mut staged: Vec<(usize, FlatItem)> = Vec::with_capacity(old_len);

        for (idx, mut item) in old_items.into_iter().enumerate() {
            match &mut item.block {
                FlatBlock::Thinking {
                    signature, sealed, ..
                } => {
                    let mut stripped_here = false;
                    if signature
                        .as_ref()
                        .is_some_and(|s| !is_sig_compatible(s, true))
                    {
                        *signature = None;
                        stripped_here = true;
                    }
                    if sealed.as_ref().is_some_and(|b| !is_sealed_compatible(b)) {
                        *sealed = None;
                        stripped_here = true;
                    }
                    let has_valid_crypto = signature.is_some() || sealed.is_some();
                    let has_surviving_thinking_crypto = signature.is_some()
                        || matches!(sealed, Some(SealedBlob::AnthropicRedactedThinking { .. }));
                    if item.role == FlatRole::Assistant
                        && in_active_tool_loop
                        && idx >= open_loop_start
                    {
                        if has_surviving_thinking_crypto {
                            open_loop_surviving_thinking_turns.insert(item.turn_index);
                        }
                        if stripped_here || !has_valid_crypto {
                            open_loop_stripped_turns.insert(item.turn_index);
                        }
                    }
                }
                FlatBlock::Text { signature, .. } | FlatBlock::ToolCall { signature, .. } => {
                    if signature
                        .as_ref()
                        .is_some_and(|s| !is_sig_compatible(s, false))
                    {
                        *signature = None;
                    }
                }
                _ => {}
            }
            staged.push((idx, item));
        }
        let open_loop_thinking_broken = open_loop_stripped_turns
            .iter()
            .any(|turn| !open_loop_surviving_thinking_turns.contains(turn));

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
        let mapper = (cfg.replacement_mode == BrandReplacementMode::Claude)
            .then(|| BrandSessionMapper::new(draft));
        self.scrub_brands(draft, cfg, mapper.as_ref());
        if let Some(mapper) = mapper {
            mapper.commit(draft);
        }
    }

    fn scrub_brands(
        &self,
        draft: &mut AttemptDraft,
        cfg: &AnthropicSanitizerConfig,
        mapper: Option<&BrandSessionMapper>,
    ) {
        if !draft_targets_anthropic_model(draft) {
            return;
        }
        let is_verified_official_cc = draft.facts().client_origin.is_verified_official_cc();
        let has_prompt_work = cfg.has_active_prompt_work();
        let has_tools_work = cfg.has_active_tools_work();
        let has_agent_header_work = cfg.scrub_third_party_agent_headers && !is_verified_official_cc;
        if !has_prompt_work && !has_tools_work && !has_agent_header_work {
            return;
        }

        let leading_end = draft.first_assistant_index().unwrap_or(draft.items().len());

        // Fast pre-check skips fence protection and COW cloning for texts with no brand stems when
        // no custom rules are configured.
        let has_custom = !cfg.custom_rules.is_empty();
        let needs_fence_pass = |text: &str| -> bool {
            !text.is_empty() && (has_custom || AC_ANTHROPIC_BRAND_PREFILTER.is_match(text))
        };

        // Detect explicit third-party coding agent headers on Leading CustomSystem (and leading
        // system-context / structural wrapper tags in `messages[0]`, e.g. T3 Code `<runtime_info>`)
        // before scrubbing so CcNativeBuilder can upgrade `zero_inject`/`custom` pools to official
        // Claude Code without affecting normal official Claude Code or PR #5300 thinking sigs.
        let mut detected_third_party_agent: Option<&'static str> = None;
        if has_agent_header_work {
            for dir in draft.directives() {
                if dir.origin != DirectiveOrigin::CustomSystem {
                    continue;
                }
                let in_leading = match dir.position {
                    DirectivePos::Leading => true,
                    DirectivePos::AfterItem(anchor_idx) => anchor_idx < leading_end,
                };
                if !in_leading {
                    continue;
                }
                if let Some(agent) = detect_third_party_agent_header_in_text(&dir.text) {
                    detected_third_party_agent = Some(agent);
                    break;
                }
            }
            if detected_third_party_agent.is_none() {
                for item in &draft.items()[..leading_end] {
                    if item.readonly_protected || item.role != FlatRole::User {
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
                    if is_workspace_doc_reminder(text) {
                        continue;
                    }
                    let hit = if item.is_system_context {
                        detect_third_party_agent_header_in_text(text)
                    } else if text.contains('<') && RE_THIRD_PARTY_WRAPPER_TAGS.is_match(text) {
                        Some("t3_code")
                    } else if text.contains('<') && RE_CODEBUDDY_BG_TAGS.is_match(text) {
                        Some("codebuddy")
                    } else {
                        None
                    };
                    if let Some(agent) = hit {
                        detected_third_party_agent = Some(agent);
                        break;
                    }
                }
            }
        }

        // Effective config used when scrubbing an explicit third-party coding agent header even
        // when general `brand_sanitizer.enabled == false` (opt-in `third_party_system_prompt_scrub`).
        let header_scrub_cfg: Cow<'_, AnthropicSanitizerConfig> =
            if !has_prompt_work && detected_third_party_agent.is_some() {
                let mut c = cfg.clone();
                // Header-only opt-in must not reactivate disabled panel rules.
                c.custom_rules.clear();
                c.enabled = true;
                c.clean_competitor_brands = true;
                c.clean_open_source_models = true;
                Cow::Owned(c)
            } else {
                Cow::Borrowed(cfg)
            };

        // Track 1: Leading CustomSystem directives ONLY (first-request system prompt layer).
        if has_prompt_work || detected_third_party_agent.is_some() {
            let mut dir_edits: Vec<(usize, String)> = Vec::new();
            for (idx, dir) in draft.directives().iter().enumerate() {
                if dir.origin != DirectiveOrigin::CustomSystem {
                    continue;
                }
                let in_leading = match dir.position {
                    DirectivePos::Leading => true,
                    DirectivePos::AfterItem(anchor_idx) => anchor_idx < leading_end,
                };
                if !in_leading {
                    continue;
                }
                let has_structural_tag = has_agent_header_work && dir.text.contains('<');
                if !has_structural_tag && !needs_fence_pass(&dir.text) {
                    continue;
                }
                let eff_cfg = header_scrub_cfg.as_ref();
                // Operator prompts are scrubbed one-way, never exported through the client echo map.
                let dir_mapper =
                    mapper.filter(|_| !draft.gateway_injected_system_indices.contains(&idx));
                if let Cow::Owned(updated) = transform_with_protection(
                    &dir.text,
                    FenceProtectionMode::FencedAndInline,
                    |s| {
                        let structural = if has_agent_header_work {
                            scrub_third_party_agent_structural_headers(
                                s,
                                eff_cfg.replacement_mode,
                                dir_mapper,
                            )
                        } else {
                            Cow::Borrowed(s)
                        };
                        let sanitized = match sanitize_brand_text_slice_for_track(
                            dir_mapper,
                            &structural,
                            eff_cfg,
                            false,
                        ) {
                            Cow::Owned(next) => Some(next),
                            Cow::Borrowed(_) => None,
                        };
                        match sanitized {
                            Some(next) => Cow::Owned(next),
                            None => structural,
                        }
                    },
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
        }

        if let Some(agent) = detected_third_party_agent {
            let extra = &mut draft.passthrough_mut().extra_fields;
            extra.insert(
                "third_party_agent_system_scrubbed".to_owned(),
                Value::Bool(true),
            );
            extra.insert(
                "third_party_agent_detected".to_owned(),
                Value::String(agent.to_owned()),
            );
        }

        // Track 2: Leading (`< leading_end`) system-context blocks and anchored `<system*>` /
        // `<identity*>` / `<system-reminder*>` system tags on `messages[0]` ONLY. Ordinary user
        // conversation prose, Turn 2+ history, `tool_use` args, and `tool_result` outputs are
        // intentionally NOT scanned for brand replacement.
        if has_prompt_work || detected_third_party_agent.is_some() {
            let eff_cfg = header_scrub_cfg.as_ref();
            let mut item_edits: Vec<(usize, String)> = Vec::new();
            for (idx, item) in draft.items()[..leading_end].iter().enumerate() {
                if item.readonly_protected || item.role != FlatRole::User || item.turn_index > 0 {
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
                if !item.is_system_context {
                    // For non-system-context leading user blocks:
                    // 1) Scrub only inside paired `<system*>` / `<identity*>` / `<system-reminder*>`
                    //    system tags (leaving ordinary user conversation prose untouched).
                    // 2) Strip explicit structural harness wrapper tags when header scrub is on.
                    let mut cur = Cow::Borrowed(text.as_str());
                    if has_agent_header_work
                        && !is_workspace_doc_reminder(text)
                        && text.contains('<')
                        && (RE_THIRD_PARTY_WRAPPER_TAGS.is_match(text)
                            || RE_CODEBUDDY_BG_TAGS.is_match(text))
                        && let Cow::Owned(updated) = transform_with_protection(
                            text,
                            FenceProtectionMode::FencedAndInline,
                            |s| {
                                let mut c = Cow::Borrowed(s);
                                if c.contains('<') && RE_THIRD_PARTY_WRAPPER_TAGS.is_match(&c) {
                                    c = Cow::Owned(
                                        RE_THIRD_PARTY_WRAPPER_TAGS
                                            .replace_all(&c, "")
                                            .into_owned(),
                                    );
                                }
                                if c.contains('<') && RE_CODEBUDDY_BG_TAGS.is_match(&c) {
                                    c = Cow::Owned(
                                        RE_CODEBUDDY_BG_TAGS.replace_all(&c, "").into_owned(),
                                    );
                                }
                                c
                            },
                        )
                    {
                        cur = Cow::Owned(updated);
                    }
                    if has_prompt_work {
                        let ranges = extract_anchored_tag_inner_ranges(cur.as_ref());
                        if !ranges.is_empty() {
                            let mut anchored = cur.as_ref().to_owned();
                            let mut anchored_changed = false;
                            for (start, end) in ranges.into_iter().rev() {
                                let inner = &anchored[start..end];
                                if needs_fence_pass(inner)
                                    && let Cow::Owned(new_inner) = transform_with_protection(
                                        inner,
                                        FenceProtectionMode::FencedAndInline,
                                        |seg| {
                                            sanitize_brand_text_slice_for_track(
                                                mapper, seg, eff_cfg, false,
                                            )
                                        },
                                    )
                                    && new_inner != inner
                                {
                                    anchored.replace_range(start..end, &new_inner);
                                    anchored_changed = true;
                                }
                            }
                            if anchored_changed {
                                cur = Cow::Owned(anchored);
                            }
                        }
                    }
                    if cur.as_ref() != text.as_str() {
                        item_edits.push((idx, cur.into_owned()));
                    }
                    continue;
                }
                if (needs_fence_pass(text) || (has_agent_header_work && text.contains('<')))
                    && let Cow::Owned(updated) =
                        transform_with_protection(text, FenceProtectionMode::FencedAndInline, |s| {
                            let structural =
                                if has_agent_header_work && !is_workspace_doc_reminder(text) {
                                    scrub_third_party_agent_structural_headers(
                                        s,
                                        eff_cfg.replacement_mode,
                                        mapper,
                                    )
                                } else {
                                    Cow::Borrowed(s)
                                };
                            let sanitized = match sanitize_brand_text_slice_for_track(
                                mapper,
                                &structural,
                                eff_cfg,
                                false,
                            ) {
                                Cow::Owned(next) => Some(next),
                                Cow::Borrowed(_) => None,
                            };
                            match sanitized {
                                Some(next) => Cow::Owned(next),
                                None => structural,
                            }
                        })
                    && updated != *text
                {
                    item_edits.push((idx, updated));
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

        // Track 3: `tools[].description` AND `tools[].input_schema` description/title strings.
        if has_tools_work {
            let mut tool_edits: Vec<(usize, Option<String>, Option<Value>)> = Vec::new();
            for (idx, tool) in draft.tools().iter().enumerate() {
                let mut new_desc = None;
                if let Some(desc) = tool.description.as_deref()
                    && needs_fence_pass(desc)
                    && let Cow::Owned(updated) =
                        transform_with_protection(desc, FenceProtectionMode::FencedAndInline, |s| {
                            sanitize_brand_text_slice_for_track(mapper, s, cfg, true)
                        })
                    && updated != desc
                {
                    new_desc = Some(updated);
                }
                let mut new_schema = None;
                if cfg.sanitize_tools_description && tool.input_schema.is_object() {
                    let mut schema_clone = tool.input_schema.clone();
                    if sanitize_brands_in_schema_descriptions(mapper, &mut schema_clone, cfg) {
                        new_schema = Some(schema_clone);
                    }
                }
                if new_desc.is_some() || new_schema.is_some() {
                    tool_edits.push((idx, new_desc, new_schema));
                }
            }
            if !tool_edits.is_empty() {
                let tools = draft.tools_mut();
                for (idx, new_desc, new_schema) in tool_edits {
                    if let Some(desc) = new_desc {
                        tools[idx].description = Some(desc);
                    }
                    if let Some(schema) = new_schema {
                        tools[idx].input_schema = schema;
                    }
                }
            }
        }

        // Track 3b: Inline `InlineToolOp::ToolAddition` descriptions & input_schema descriptions.
        if has_tools_work {
            let mut inline_edits: Vec<(usize, Value)> = Vec::new();
            for (idx, item) in draft.items().iter().enumerate() {
                if let FlatBlock::InlineToolOp(InlineToolOp::ToolAddition { definition }) =
                    &item.block
                {
                    if let Some(updated_def) =
                        sanitize_inline_tool_def_desc(mapper, definition, cfg)
                    {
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
    ) -> Result<(), SanitizeError> {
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
        //    - Automatic cross-OS virtualization on slots with virtualized paths:
        //      whenever `detected_cwd` mismatches the target slot's effective OS family (e.g. macOS
        //      `/Users/...` or Windows `C:\...` targeting a Linux slot, or Linux `/home/...` targeting
        //      a virtual `darwin`/`win32` slot), automatically derive
        //      `<effective_slot_work_root>/<project_slug>` and apply bidirectional rewrite so the slot
        //      NEVER sees foreign OS paths and `draft.id_map` restores caller paths on SSE/JSON/tool calls.
        //    - Same-OS virtualization off (`ctx.virtual_cwd == None`) + caller supplied valid `pwd`:
        //      emit `outbound_caller_cwd = Some(detected_cwd)` verbatim.
        //    - Caller did NOT supply a valid `pwd` (regardless of `ctx.virtual_cwd`):
        //      emit `outbound_caller_cwd = None`.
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

        // CRAG keeps a same-OS caller `pwd` verbatim (#4327) and ignores the deprecated explicit
        // `virtual_cwd`. A worker reporting `caller_paths_verbatim_v1` (vm2api#4806) also keeps a
        // cross-OS `pwd` verbatim, so it is forwarded unmapped: the slot work root it would be
        // re-rooted under can be the VM's actual directory. Old/unknown workers still align a
        // cross-OS `pwd` to their machine profile themselves (`alignCallerCwdToMachineProfileJs`),
        // so for them it is virtualized here, where `draft.id_map` restores it (#4560 / #4622).
        let is_crag = ctx.channel == TargetChannel::CcNativeCrag;
        let crag_paths_verbatim = is_crag && ctx.crag_caller_paths_verbatim;
        let use_slot_paths = !is_crag;
        let client_memory_dir = if is_crag {
            draft
                .detected_client_memory_dir
                .clone()
                .or_else(|| detect_client_memory_dir(draft))
        } else {
            None
        };
        if ctx.home_path_unify && !ctx.is_exempt_api_direct() {
            let unified = crate::home_path_unify::apply_home_path_unification(draft, ctx);
            if unified.mapping_overflowed {
                return Err(SanitizeError::InvalidRequest(
                    "home-path mapping limit exceeded".to_owned(),
                ));
            }
            outbound_cwd = unified.outbound_caller_cwd;
            virtualized = unified.caller_cwd_changed;
        } else if let Some(trimmed_vcwd) = explicit_vcwd.filter(|_| use_slot_paths) {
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
        } else if !ctx.is_exempt_api_direct() && !crag_paths_verbatim {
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
        // A `caller_paths_verbatim_v1` worker writes `# Memory` (`system[3]`) as exactly the
        // forwarded client directory, whatever OS the gateway resolved for the slot, so nothing
        // needs restoring and no slot path is guessed (vm2api#4806). When `home_path_unify` is
        // active, the forwarded memory dir is also unified into the slot's 2-layer home root so
        // the worker never sees a foreign caller home and `draft.id_map` restores it cleanly.
        // Older CRAG writes its own `# Memory` directory from the cwd it receives and the slot
        // home (`crag#124`), or from the slot `effective_work_root` / KVM guest HOME / bare home
        // (6.0.33 / 6.0.34, or `crag#124` when `caller_cwd` is absent). Record reverse-only
        // aliases back to the client's memory directory whenever CRAG's path can differ.
        if crag_paths_verbatim {
            draft.outbound_client_memory_dir = if ctx.home_path_unify {
                client_memory_dir
                    .map(|mem| {
                        crate::home_path_unify::rewrite_standalone_path_for_slot(&mem, draft, ctx)
                            .ok_or_else(|| {
                                SanitizeError::InvalidRequest(
                                    "home-path mapping limit exceeded".to_owned(),
                                )
                            })
                            .map(|rewritten| {
                                gateway_ir::validate_caller_cwd(&rewritten).unwrap_or(mem)
                            })
                    })
                    .transpose()?
            } else {
                client_memory_dir
            };
        } else if let Some(client_mem) = client_memory_dir {
            let work_root = ctx.effective_work_root.as_deref();
            let guest_home = ctx.slot_guest_home.as_deref();
            let mut slot_mems: Vec<String> = Vec::with_capacity(8);
            let cwd_mems = outbound_cwd
                .as_deref()
                .map(|cwd| crag_memory_dirs(cwd, target_os, work_root, guest_home))
                .unwrap_or_default();
            for mem in &cwd_mems {
                if mem != &client_mem && !slot_mems.contains(mem) {
                    slot_mems.push(mem.clone());
                }
            }
            // Only skip legacy/workRoot fallback aliases when the slot advertises
            // `caller_cwd_memory_align_v1`, a valid `outbound_cwd` is actually forwarded, AND
            // CRAG's `cwd`-derived memory dir matches `client_mem` with no fallback candidates.
            let cwd_matches_client_mem_exact =
                outbound_cwd.is_some() && !cwd_mems.is_empty() && slot_mems.is_empty();
            let need_legacy_mem_aliases =
                !ctx.crag_memory_aligns_to_caller_cwd || !cwd_matches_client_mem_exact;
            if need_legacy_mem_aliases {
                for mem in crag_legacy_memory_dirs(target_os, work_root, guest_home) {
                    if mem != client_mem && !slot_mems.contains(&mem) {
                        slot_mems.push(mem);
                    }
                }
            }
            for alias in slot_mems {
                if target_os == gateway_ir::CwdOsFamily::Win32 {
                    let alias_json = alias.replace('\\', "\\\\");
                    let alias_fwd = alias.replace('\\', "/");
                    if alias_json != alias {
                        draft
                            .id_map
                            .record_reverse_path_alias(alias_json, client_mem.clone());
                    }
                    if alias_fwd != alias {
                        draft
                            .id_map
                            .record_reverse_path_alias(alias_fwd, client_mem.clone());
                    }
                }
                draft
                    .id_map
                    .record_reverse_path_alias(alias, client_mem.clone());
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
        Ok(())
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
        let mut home_allocator = ForeignHomeAllocator::new(
            SlotHomeTriple {
                native: slot_home_native,
                json: slot_home_json,
                fwd: slot_home_fwd,
            },
            &slot_fwd,
            caller_cwd.is_some(),
            caller_cwd.as_deref(),
            target_os,
        );
        let scope = TextVisitorScope::all_mutable()
            .with_official_harness_directives(true)
            .with_tool_call_args(true)
            .with_tool_result_output(true)
            .with_fence_protection(FenceProtectionMode::None);
        let visitor = FlatTextVisitor::new(scope);
        let mut extra_mappings: Vec<(String, String)> = Vec::new();
        let mut extra_reverse_aliases: Vec<(String, String)> = Vec::new();
        visitor.visit_draft(draft, |slot, slice| {
            let is_tool_json = matches!(slot, TextSlotKind::ToolCallArgs { .. });
            let active_pairs = if is_tool_json { &json_pairs } else { &pairs };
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
                &mut home_allocator,
                slot_home_user.as_deref(),
                target_os,
                is_tool_json,
                &mut extra_mappings,
                &mut extra_reverse_aliases,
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
                if target_os == gateway_ir::CwdOsFamily::Win32 {
                    let s_json = s_var.replace('\\', "\\\\");
                    let s_fwd = s_var.replace('\\', "/");
                    if s_json != s_var {
                        draft
                            .id_map
                            .record_reverse_path_alias(s_json, c_var.clone());
                    }
                    if s_fwd != s_var {
                        draft.id_map.record_reverse_path_alias(s_fwd, c_var);
                    }
                }
            }
        }
        for (u_var, c_var) in extra_reverse_aliases {
            draft.id_map.record_reverse_path_alias(u_var, c_var);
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

use gateway_proto::is_anthropic_server_tool_result_type;
pub use gateway_proto::{
    is_valid_anthropic_server_tool_use_id, normalize_anthropic_server_tool_use_id,
};

/// Validates and deterministically sanitizes Anthropic `server_tool_use.id` (and paired
/// `*_tool_result.tool_use_id`) so invalid proxy-rewritten IDs never trigger upstream HTTP 400s.
/// Missing or empty `server_tool_use.id` is rejected locally with [`SanitizeError::InvalidRequest`].
fn sanitize_server_tool_use_ids(draft: &mut AttemptDraft) -> Result<(), SanitizeError> {
    let mut use_rewrites: Vec<(usize, String, String)> = Vec::new();
    let mut id_remap: HashMap<String, String> = HashMap::new();
    let mut result_indices: Vec<usize> = Vec::new();

    for (idx, item) in draft.items().iter().enumerate() {
        let FlatBlock::Thinking {
            sealed:
                Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload,
                }),
            ..
        } = &item.block
        else {
            continue;
        };
        let Some(ty) = payload.get("type").and_then(Value::as_str) else {
            continue;
        };
        if ty == "server_tool_use" {
            let Some(raw_id) = payload.get("id").and_then(Value::as_str) else {
                return Err(SanitizeError::InvalidRequest(
                    "server_tool_use.id must be a non-empty string matching ^srvtoolu_[a-zA-Z0-9_]+$"
                        .to_owned(),
                ));
            };
            let Some(norm_id) = normalize_anthropic_server_tool_use_id(raw_id) else {
                return Err(SanitizeError::InvalidRequest(
                    "server_tool_use.id must be a non-empty string matching ^srvtoolu_[a-zA-Z0-9_]+$"
                        .to_owned(),
                ));
            };
            if norm_id != raw_id {
                id_remap.insert(raw_id.to_owned(), norm_id.clone());
                use_rewrites.push((idx, raw_id.to_owned(), norm_id));
            }
        } else if is_anthropic_server_tool_result_type(ty)
            && let Some(tuid) = payload.get("tool_use_id").and_then(Value::as_str)
            && !tuid.trim().is_empty()
            && !is_valid_anthropic_server_tool_use_id(tuid)
        {
            result_indices.push(idx);
        }
    }

    if use_rewrites.is_empty() && result_indices.is_empty() {
        return Ok(());
    }

    let mut recorded: Vec<(String, String)> = Vec::with_capacity(use_rewrites.len());
    {
        let items_mut = draft.items_mut();
        for (idx, raw_id, norm_id) in use_rewrites {
            if let FlatBlock::Thinking {
                sealed:
                    Some(SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload,
                    }),
                ..
            } = &mut items_mut[idx].block
                && let Some(obj) = payload.as_object_mut()
            {
                obj.insert("id".to_owned(), Value::String(norm_id.clone()));
            }
            recorded.push((raw_id, norm_id));
        }
        for idx in result_indices {
            if let FlatBlock::Thinking {
                sealed:
                    Some(SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload,
                    }),
                ..
            } = &mut items_mut[idx].block
                && let Some(obj) = payload.as_object_mut()
                && let Some(raw_tuid) = obj
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            {
                let mapped = id_remap
                    .get(&raw_tuid)
                    .cloned()
                    .or_else(|| normalize_anthropic_server_tool_use_id(&raw_tuid));
                if let Some(norm_tuid) = mapped
                    && norm_tuid != raw_tuid
                {
                    obj.insert("tool_use_id".to_owned(), Value::String(norm_tuid.clone()));
                    recorded.push((raw_tuid, norm_tuid));
                }
            }
        }
    }
    for (orig, mapped) in recorded {
        draft.id_map.record_tool_id(orig, mapped);
    }
    Ok(())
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
    mapper: Option<&BrandSessionMapper>,
    definition: &Value,
    cfg: &AnthropicSanitizerConfig,
) -> Option<Value> {
    let mut next = definition.as_object()?.clone();
    let mut changed = false;
    if let Some(desc) = next.get("description").and_then(Value::as_str) {
        let res = transform_with_protection(desc, FenceProtectionMode::FencedAndInline, |seg| {
            sanitize_brand_text_slice_for_track(mapper, seg, cfg, true)
        });
        if let Cow::Owned(new_desc) = res
            && new_desc != desc
        {
            next.insert("description".to_owned(), Value::String(new_desc));
            changed = true;
        }
    }
    if cfg.sanitize_tools_description
        && let Some(schema) = next.get_mut("input_schema")
        && sanitize_brands_in_schema_descriptions(mapper, schema, cfg)
    {
        changed = true;
    }
    if let Some(nested) = next.get_mut("definition").and_then(Value::as_object_mut) {
        if let Some(desc) = nested.get("description").and_then(Value::as_str) {
            let res =
                transform_with_protection(desc, FenceProtectionMode::FencedAndInline, |seg| {
                    sanitize_brand_text_slice_for_track(mapper, seg, cfg, true)
                });
            if let Cow::Owned(new_desc) = res
                && new_desc != desc
            {
                nested.insert("description".to_owned(), Value::String(new_desc));
                changed = true;
            }
        }
        if cfg.sanitize_tools_description
            && let Some(schema) = nested.get_mut("input_schema")
            && sanitize_brands_in_schema_descriptions(mapper, schema, cfg)
        {
            changed = true;
        }
    }
    changed.then_some(Value::Object(next))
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
mod tests;
