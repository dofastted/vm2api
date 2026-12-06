//! Gemini / CRAGGemini WAF v2 pre-sanitizer (`GeminiWafPreSanitizer`).
//!
//! Strictly enforces the C5 locked 5-step execution pipeline on per-attempt [`AttemptDraft`]:
//! - **Hard Exemption**: `ctx.is_exempt_api_direct()` immediately returns `Ok(())` without cloning
//!   or mutating any section of `AttemptDraft`.
//! - **Step A (`agy_cli` detection & strip)**: strips Antigravity CLI official `<identity>` host
//!   headers and exempts `contents` System-track identity rewrites.
//! - **Step B (Inbound system placement + `replacement-rules` + `global_prompt`)**: executes
//!   **before** WAF v2 so `SystemPlacementMode::UserAttachment` (`<attached_system_prompt>`) lands
//!   inside `leading_boundary` and receives full System-track WAF v2 scrubbing.
//! - **Step C (Transport hygiene & DataURL image promotion)**: strips ANSI escapes and illegal
//!   `Cc` control chars; promotes validated `>= 8192B` `data:image/*;base64,...` inline URLs in
//!   `User` text items into `FlatBlock::Media` (up to 16 images / 15 MiB) and folds over-limit or
//!   non-user data URLs into safe text placeholders.
//! - **Step D (WAF 429 v2 three-track + Tools scrubbing)**: freezes KV-Cache prefix boundary at
//!   `first_assistant`, applies `Header` / `System` / `Anchored` + `Tools` tracks with fenced and
//!   inline code-block protection, normalizes identities to [`GEMINI_NEUTRAL_IDENTITY`], scrubs
//!   competitor brands strictly within provenance sentences, deconflicts host-reserved XML tags in
//!   `official_full` mode, and explicitly excludes `<environment*>` from `Anchored` tag scrubbing.
//! - **Step E (Post-processing)**: prunes empty non-thinking text blocks with `AfterItem` index
//!   remapping, hoists `Thinking` blocks first within each `Assistant` turn without touching
//!   signed/thinking bytes, and resolves agy bridge `toolSummary` parameter collisions in
//!   `draft.id_map`.

use crate::{PlatformPreSanitizer, SanitizeError};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, DirectiveOrigin, DirectivePos, FenceProtectionMode, FlatBlock, FlatItem,
    FlatMedia, FlatRole, FlatTextVisitor, MediaKind, MediaSource, OfficialHarnessKind, SlotContext,
    SystemDirective, TextVisitorScope, transform_with_protection,
};
use regex::{Captures, Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

/// Production-verified neutral identity target (#14 / #18: never leaks official Antigravity text).
pub const GEMINI_NEUTRAL_IDENTITY: &str = "You are a coding assistant.";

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

const CODE_PLACEHOLDER_PREFIX: &str = "__PROMPT_SANITIZER_CODE_BLOCK_";

/// Inbound system prompt placement policy (Step B, executed before WAF v2).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemPlacementMode {
    /// Keep leading directives in `systemInstruction` (`directives`).
    #[default]
    System,
    /// Relocate caller leading directives into `<attached_system_prompt>` on the first `User` turn.
    UserAttachment,
    /// Strip caller leading directives completely (retaining optional `global_prompt`).
    Strip,
}

/// Optional slash-command escaping policy for user prompts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlashEscapeMode {
    #[default]
    None,
    /// Escape leading `/command` at prompt start (`\/command`).
    CliLeading,
    /// Escape any whitespace-preceded `/command` token (`\/command`).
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
/// Can also be overridden per-request via `draft.passthrough().extra_fields["gemini_inbound_policy"]`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GeminiWafConfig {
    #[serde(default)]
    pub system_placement: SystemPlacementMode,
    #[serde(default)]
    pub global_prompt: Option<String>,
    #[serde(default)]
    pub escape_slashes: SlashEscapeMode,
    #[serde(default)]
    pub replacement_rules: Vec<ReplacementRule>,
    #[serde(default = "default_min_data_url_bytes")]
    pub min_data_url_bytes: usize,
}

const fn default_min_data_url_bytes() -> usize {
    DEFAULT_TEXT_DATA_URL_MIN_BYTES
}

impl Default for GeminiWafConfig {
    fn default() -> Self {
        Self {
            system_placement: SystemPlacementMode::System,
            global_prompt: None,
            escape_slashes: SlashEscapeMode::None,
            replacement_rules: Vec::new(),
            min_data_url_bytes: DEFAULT_TEXT_DATA_URL_MIN_BYTES,
        }
    }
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PartScope {
    System,
    Anchored,
    Content,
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
    /// `draft.passthrough().extra_fields["gemini_inbound_policy"]`.
    fn resolve_effective_config(&self, draft: &AttemptDraft) -> GeminiWafConfig {
        let Some(policy_val) = draft
            .passthrough()
            .extra_fields
            .get("gemini_inbound_policy")
        else {
            return self.config.clone();
        };
        let Some(obj) = policy_val.as_object() else {
            return self.config.clone();
        };
        let mut cfg = self.config.clone();
        if let Some(sp) = obj.get("system_placement").and_then(Value::as_str) {
            cfg.system_placement = match sp.trim().to_ascii_lowercase().as_str() {
                "user_attachment" | "userattachment" | "attach" => {
                    SystemPlacementMode::UserAttachment
                }
                "strip" | "drop" | "none" => SystemPlacementMode::Strip,
                _ => SystemPlacementMode::System,
            };
        }
        if let Some(gp) = obj.get("global_prompt").and_then(Value::as_str) {
            let trimmed = gp.trim();
            cfg.global_prompt = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        if let Some(es) = obj.get("escape_slashes") {
            cfg.escape_slashes = match es {
                Value::Bool(true) => SlashEscapeMode::CliLeading,
                Value::Bool(false) => SlashEscapeMode::None,
                Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "all" | "all_whitespace_preceded" => SlashEscapeMode::AllWhitespacePreceded,
                    "cli" | "cli_leading" | "true" => SlashEscapeMode::CliLeading,
                    _ => SlashEscapeMode::None,
                },
                _ => cfg.escape_slashes,
            };
        }
        if let Some(rules_val) = obj.get("replacement_rules") {
            if let Ok(parsed_rules) =
                serde_json::from_value::<Vec<ReplacementRule>>(rules_val.clone())
            {
                cfg.replacement_rules = parsed_rules;
            }
        }
        if let Some(min_b) = obj.get("min_data_url_bytes").and_then(Value::as_u64) {
            if min_b >= 128 {
                cfg.min_data_url_bytes = min_b as usize;
            }
        }
        cfg
    }

    /// Step A (C5): Detect `agy_cli` origin or Antigravity `<identity>` leading anchor, strip
    /// official host prompt blocks, and return whether `contents` System-track WAF is exempted.
    pub fn apply_agy_cli_strip(&self, draft: &mut AttemptDraft) -> bool {
        let origin_is_agy = draft.facts().client_origin.is_agy_cli();
        let dir_has_agy = draft.directives().iter().any(|d| {
            d.position == DirectivePos::Leading
                && (d.origin
                    == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::AgyCliIdentity)
                    || is_agy_cli_system_text(&d.text))
        });
        let first_asst = draft.first_assistant_index().unwrap_or(draft.items().len());
        let item_has_agy = draft.items()[..first_asst].iter().any(|it| {
            it.role == FlatRole::User
                && it.is_system_context
                && matches!(&it.block, FlatBlock::Text { text, .. } if is_agy_cli_system_text(text))
        });

        let is_agy = origin_is_agy || dir_has_agy || item_has_agy;
        if !is_agy {
            return false;
        }

        if draft
            .directives()
            .iter()
            .any(|d| d.position == DirectivePos::Leading)
        {
            draft
                .directives_mut()
                .retain(|d| d.position != DirectivePos::Leading);
        }

        if item_has_agy {
            retain_items_with_remap(draft, |idx, it| {
                if idx < first_asst
                    && it.role == FlatRole::User
                    && it.is_system_context
                    && matches!(&it.block, FlatBlock::Text { text, .. } if is_agy_cli_system_text(text))
                {
                    return false;
                }
                true
            });
        }

        true
    }

    /// Step B.1 (C5): Apply `system`-scoped and `all`-scoped `replacement-rules` + inbound system
    /// placement (`System` | `UserAttachment` `<attached_system_prompt>` | `Strip`) + `global_prompt`
    /// BEFORE WAF v2.
    pub fn apply_inbound_system_placement(
        &self,
        draft: &mut AttemptDraft,
        _ctx: &SlotContext,
    ) -> Result<(), SanitizeError> {
        let cfg = self.resolve_effective_config(draft);
        self.apply_step_b_with_config(draft, &cfg)
    }

    /// Step B.2 (C5): Standalone entry point for custom `replacement-rules` (kept for direct unit tests).
    pub fn apply_replacement_rules(
        &self,
        draft: &mut AttemptDraft,
        _ctx: &SlotContext,
    ) -> Result<(), SanitizeError> {
        let cfg = self.resolve_effective_config(draft);
        let compiled = compile_replacement_rules(&cfg.replacement_rules)?;
        apply_compiled_rules_to_directives(draft, &compiled)?;
        apply_compiled_rules_to_body_and_tools(draft, &compiled)
    }

    fn apply_step_b_with_config(
        &self,
        draft: &mut AttemptDraft,
        cfg: &GeminiWafConfig,
    ) -> Result<(), SanitizeError> {
        let compiled = compile_replacement_rules(&cfg.replacement_rules)?;

        // 1. Run replacement-rules (`System` + `All` scopes) on Leading directives BEFORE placement
        //    so relocated `<attached_system_prompt>` carries the rule-rewritten text.
        if !compiled.is_empty() {
            apply_compiled_rules_to_directives(draft, &compiled)?;
        }

        let global_prompt = cfg
            .global_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        // 2. Apply SystemPlacementMode (`System` | `UserAttachment` | `Strip`).
        match cfg.system_placement {
            SystemPlacementMode::Strip => {
                let had_leading = draft
                    .directives()
                    .iter()
                    .any(|d| d.position == DirectivePos::Leading);
                if had_leading || global_prompt.is_some() {
                    let dirs = draft.directives_mut();
                    dirs.retain(|d| d.position != DirectivePos::Leading);
                    if let Some(gp) = global_prompt {
                        dirs.insert(0, SystemDirective::custom_leading(gp));
                    }
                }
            }
            SystemPlacementMode::UserAttachment => {
                let mut caller_parts: Vec<String> = Vec::new();
                for dir in draft.directives() {
                    if dir.position != DirectivePos::Leading {
                        continue;
                    }
                    let trimmed = dir.text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let stripped_gp = if let Some(gp) = global_prompt {
                        trimmed.strip_prefix(gp).map(str::trim).unwrap_or(trimmed)
                    } else {
                        trimmed
                    };
                    if !stripped_gp.is_empty() {
                        caller_parts.push(stripped_gp.to_owned());
                    }
                }

                let had_leading = draft
                    .directives()
                    .iter()
                    .any(|d| d.position == DirectivePos::Leading);
                if had_leading || global_prompt.is_some() {
                    let dirs = draft.directives_mut();
                    dirs.retain(|d| d.position != DirectivePos::Leading);
                    if let Some(gp) = global_prompt {
                        dirs.insert(0, SystemDirective::custom_leading(gp));
                    }
                }

                if !caller_parts.is_empty() {
                    let combined = caller_parts.join("\n\n");
                    let wrapped = wrap_attached_system_prompt_idempotent(&combined);
                    prepend_attached_system_to_first_user(draft, wrapped);
                }
            }
            SystemPlacementMode::System => {
                if let Some(gp) = global_prompt {
                    let already_prefixed = draft
                        .directives()
                        .iter()
                        .find(|d| d.position == DirectivePos::Leading && !d.text.trim().is_empty())
                        .is_some_and(|d| d.text.trim().starts_with(gp));
                    if !already_prefixed {
                        draft
                            .directives_mut()
                            .insert(0, SystemDirective::custom_leading(gp));
                    }
                }
            }
        }

        // 3. Apply `All`-scoped replacement-rules to conversation items and tool descriptions.
        if compiled.iter().any(|r| r.scope == ReplacementScope::All) {
            apply_compiled_rules_to_body_and_tools(draft, &compiled)?;
        }

        // 4. Optional slash-command escaping on mutable user text items.
        if cfg.escape_slashes != SlashEscapeMode::None {
            apply_slash_escaping(draft, cfg.escape_slashes);
        }

        Ok(())
    }

    /// Step C (C5): Strip ANSI escapes & illegal `Cc` control chars, and promote validated
    /// `>= 8192B` `data:image/*;base64,...` inline URLs in `User` text items to `FlatBlock::Media`.
    pub fn apply_transport_hygiene_and_data_urls(
        &self,
        draft: &mut AttemptDraft,
        min_b64_len: usize,
    ) {
        // 1. ANSI & control-char hygiene on directives
        let mut dir_edits: Vec<(usize, String)> = Vec::new();
        for (idx, dir) in draft.directives().iter().enumerate() {
            let cleaned = strip_ansi_and_illegal_controls(&dir.text);
            let folded = fold_all_large_data_urls(&cleaned, min_b64_len);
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
                } => {
                    let hygienic = strip_ansi_and_illegal_controls(text);
                    if item.role == FlatRole::User {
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
                    let folded = fold_all_large_data_urls(&hygienic, min_b64_len);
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
        self.apply_waf_v2_internal(draft, ctx, false);
    }

    fn apply_waf_v2_internal(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
        skip_contents_system_waf: bool,
    ) {
        // Step D.0: Physically drop standalone single-line `x-anthropic-billing-header:` blocks
        // BEFORE locking track indices so part indices never drift mid-pass.
        if draft
            .directives()
            .iter()
            .any(|d| is_standalone_billing_metadata(&d.text))
        {
            draft
                .directives_mut()
                .retain(|d| !is_standalone_billing_metadata(&d.text));
        }
        if draft.items().iter().any(|it| {
            !it.readonly_protected
                && matches!(&it.block, FlatBlock::Text { text, signature: None } if is_standalone_billing_metadata(text))
        }) {
            retain_items_with_remap(draft, |_idx, it| {
                if !it.readonly_protected {
                    if let FlatBlock::Text {
                        text,
                        signature: None,
                    } = &it.block
                    {
                        return !is_standalone_billing_metadata(text);
                    }
                }
                true
            });
        }

        let mut prompt_codemode_budget = PI_CODEMODE_SCAN_MAX_CHARS;
        let deconflict_host_tags = !matches!(
            ctx.persona_preset.as_deref(),
            Some("zero" | "0" | "replace" | "zero-inject")
        );

        // Step D.1: Directives — System Track
        let mut dir_updates: Vec<(usize, String)> = Vec::new();
        for (idx, dir) in draft.directives().iter().enumerate() {
            let header_cleaned = clean_header_text(&dir.text, &mut prompt_codemode_budget, false);
            let sys_cleaned = scrub_system_track(
                &header_cleaned,
                deconflict_host_tags && dir.position == DirectivePos::Leading,
            );
            if sys_cleaned != dir.text {
                dir_updates.push((idx, sys_cleaned));
            }
        }
        if !dir_updates.is_empty() {
            let dirs = draft.directives_mut();
            for (idx, updated) in dir_updates {
                dirs[idx].text = updated;
            }
        }
        dedupe_leading_neutral_identity_directives(draft);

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
        let has_leading_directives = draft
            .directives()
            .iter()
            .any(|d| d.position == DirectivePos::Leading && !d.text.trim().is_empty());

        let mut item_updates: Vec<(usize, String)> = Vec::new();
        for (idx, item) in draft.items().iter().enumerate() {
            if item.readonly_protected {
                continue;
            }
            match &item.block {
                FlatBlock::Thinking { .. } | FlatBlock::Media(_) | FlatBlock::InlineToolOp(_) => {}
                FlatBlock::ToolCall { .. } => {}
                FlatBlock::ToolResult { output_text, .. } => {
                    let cleaned = clean_tool_output_billing_leaks(output_text);
                    if cleaned != *output_text {
                        item_updates.push((idx, cleaned));
                    }
                }
                FlatBlock::Text {
                    text,
                    signature: None,
                } => {
                    let scope = if item.role != FlatRole::User
                        || idx >= first_assistant
                        || skip_contents_system_waf
                    {
                        PartScope::Content
                    } else {
                        match cur_text_idx {
                            Some(cur) if idx < cur => PartScope::System,
                            Some(cur) if idx == cur => PartScope::Anchored,
                            _ => PartScope::Content,
                        }
                    };

                    let preserve_layout = scope != PartScope::System;
                    let header_cleaned =
                        clean_header_text(text, &mut prompt_codemode_budget, preserve_layout);
                    let final_text = match scope {
                        PartScope::System => scrub_system_item_preserving_attachment_envelope(
                            &header_cleaned,
                            deconflict_host_tags && item.is_system_context,
                        ),
                        PartScope::Anchored => scrub_anchored_track(
                            &header_cleaned,
                            !has_leading_directives && !skip_contents_system_waf,
                        ),
                        PartScope::Content => header_cleaned,
                    };
                    if final_text != *text {
                        item_updates.push((idx, final_text));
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

        // Step D.3: Tools Track — independent 20K `codemode` budget; never mutates `name` or schema keys/types.
        let mut tools_codemode_budget = PI_CODEMODE_SCAN_MAX_CHARS;
        let mut tool_updates: Vec<(usize, Option<String>, Option<Value>)> = Vec::new();
        for (t_idx, tool) in draft.tools().iter().enumerate() {
            let new_desc = tool.description.as_deref().and_then(|desc| {
                let cleaned = clean_header_text(desc, &mut tools_codemode_budget, false);
                (cleaned != desc).then_some(cleaned)
            });
            let new_schema = scrub_schema_descriptions(&tool.input_schema, &mut |desc| {
                clean_header_text(desc, &mut tools_codemode_budget, false)
            });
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

    /// Step E (C5): Prune empty non-thinking text blocks, hoist `Thinking` blocks first per
    /// `Assistant` turn, and resolve agy bridge `toolSummary` parameter collisions in `draft.id_map`.
    pub fn apply_post_processing(&self, draft: &mut AttemptDraft) {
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
                && matches!(&it.block, FlatBlock::Text { text, signature: None } if text.trim().is_empty())
        }) {
            retain_items_with_remap(draft, |_idx, it| {
                if !it.readonly_protected {
                    if let FlatBlock::Text {
                        text,
                        signature: None,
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

        // 4. Resolve agy bridge `toolSummary` root parameter collisions (#1915).
        remap_tool_summary_collisions(draft);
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

        let cfg = self.resolve_effective_config(draft);

        // Step A (C5): `agy_cli` detection & strip
        let skip_contents_system_waf = self.apply_agy_cli_strip(draft);

        // Step B (C5): Inbound system placement (`<attached_system_prompt>`) + `replacement-rules`
        //              + `global_prompt` — MUST execute before WAF v2!
        if !skip_contents_system_waf {
            self.apply_step_b_with_config(draft, &cfg)?;
        } else if !cfg.replacement_rules.is_empty() {
            let compiled = compile_replacement_rules(&cfg.replacement_rules)?;
            if compiled.iter().any(|r| r.scope == ReplacementScope::All) {
                apply_compiled_rules_to_body_and_tools(draft, &compiled)?;
            }
        }

        // Step C (C5): Transport hygiene (ANSI / illegal Cc strip) & `>= 8192B` DataURL image promotion
        self.apply_transport_hygiene_and_data_urls(draft, cfg.min_data_url_bytes);

        // Step D (C5): Three-track WAF 429 v2 sanitization (`Header` / `System` / `Anchored` + `Tools`)
        self.apply_waf_v2_internal(draft, ctx, skip_contents_system_waf);

        // Step E (C5): Empty block pruning, `Thinking` hoist-first, & `toolSummary` collision avoidance
        self.apply_post_processing(draft);

        Ok(())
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
// Step B Helpers: `<attached_system_prompt>`, RE2 `replacement-rules`, Slash Escape
// ============================================================================

fn wrap_attached_system_prompt_idempotent(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.starts_with("<attached_system_prompt>")
        && trimmed.ends_with("</attached_system_prompt>")
    {
        return trimmed.to_owned();
    }
    format!("<attached_system_prompt>\n{trimmed}\n</attached_system_prompt>")
}

fn prepend_attached_system_to_first_user(draft: &mut AttemptDraft, wrapped: String) {
    let items_len = draft.items().len();
    let first_assistant = draft.first_assistant_index().unwrap_or(items_len);

    // Idempotency check: if the first user item before `first_assistant` already equals `wrapped`, skip.
    if let Some(existing) = draft.items()[..first_assistant]
        .iter()
        .find(|it| it.role == FlatRole::User)
    {
        if let FlatBlock::Text { text, .. } = &existing.block {
            if text.trim() == wrapped.trim() {
                return;
            }
        }
    }

    let insert_at = draft.items()[..first_assistant]
        .iter()
        .position(|it| it.role == FlatRole::User)
        .unwrap_or(0);

    let mut staged: Vec<(usize, FlatItem)> = Vec::with_capacity(items_len + 1);
    for (idx, item) in draft.items().iter().enumerate() {
        if idx == insert_at {
            staged.push((
                usize::MAX,
                FlatItem {
                    turn_index: item.turn_index,
                    role: FlatRole::User,
                    block: FlatBlock::text(wrapped.clone()),
                    block_boundary: true,
                    cache_ttl: None,
                    cache_scope: None,
                    is_system_context: true,
                    readonly_protected: false,
                },
            ));
        }
        staged.push((idx, item.clone()));
    }
    if items_len == 0 {
        staged.push((
            usize::MAX,
            FlatItem {
                turn_index: 0,
                role: FlatRole::User,
                block: FlatBlock::text(wrapped),
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: true,
                readonly_protected: false,
            },
        ));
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
) -> Result<(), SanitizeError> {
    let mut edits: Vec<(usize, String)> = Vec::new();
    for (idx, dir) in draft.directives().iter().enumerate() {
        if dir.position != DirectivePos::Leading {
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

static RE_CLI_LEADING_SLASH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\s*)/([A-Za-z][A-Za-z0-9_-]*)\b").unwrap());
static RE_ALL_WS_SLASH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|[\s(\[{])/([A-Za-z][A-Za-z0-9_-]*)\b").unwrap());

fn apply_slash_escaping(draft: &mut AttemptDraft, mode: SlashEscapeMode) {
    let mut scope = TextVisitorScope::all_mutable();
    scope.visit_directives = false;
    scope.visit_tools = false;
    scope.visit_tool_result_output = false;
    FlatTextVisitor::new(scope).visit_draft(draft, |slot, seg| {
        let is_user_item = matches!(
            slot,
            gateway_ir::TextSlotKind::ItemText {
                role: FlatRole::User,
                is_system_context: false,
                ..
            }
        );
        if !is_user_item || !seg.contains('/') {
            return Cow::Borrowed(seg);
        }
        match mode {
            SlashEscapeMode::None => Cow::Borrowed(seg),
            SlashEscapeMode::CliLeading => RE_CLI_LEADING_SLASH
                .replace(seg, r"$1\/$2")
                .into_owned()
                .into(),
            SlashEscapeMode::AllWhitespacePreceded => RE_ALL_WS_SLASH
                .replace_all(seg, r"$1\/$2")
                .into_owned()
                .into(),
        }
    });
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

static RE_WAF_TRIGGER_HEADERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)^[ \t]*(?:x-[a-z0-9_-]*billing[a-z0-9_-]*|[a-z0-9_-]+-billing-(?:header|metadata|token|info)):[^\r\n]*(?:\r?\n)?",
        r"|^[ \t]*x-[a-z0-9_-]+:[^\r\n]*(?:cc_version|cc_entrypoint|cc_workload|cc_is_subagent|cc_prev_req|cc_prompt_id|cc_turn_origin|cch=)[^\r\n]*(?:\r?\n)?",
        r"|^[ \t]*x-(?:claude-code|codex|opencode|cursor|cline|aider)-(?:billing|telemetry|attribution|session-meta)[a-z0-9_-]*:[^\r\n]*(?:\r?\n)?",
        r"|(?i)x-anthropic-billing-header:[^\r\n]*",
        r"|(?i)You are a Claude agent, built on Anthropic(?:'s|’s) Claude Agent SDK\.(?:\r?\n)?",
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

static RE_STANDALONE_SECURITY_INTRO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bIMPORTANT:\s*Assist\s+with\s+(?:authorized\s+)?security\s+testing,\s*defensive\s+security,\s*CTF\s+challenges(?:,\s*and\s+educational\s+contexts)?\.",
    )
    .unwrap()
});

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
        r"(?im)^[ \t]*this\s+conversation\s+is\s+powered\s+by\s+([A-Za-z0-9_.:/-]+)[ \t]*(\r?)$",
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
        r"|\b(?:jeikcode|zcode|workbuddy|opencode|openclaw|claude(?:[ \t]+code|[ \t]+agent)?|cursor|cascade|codeium|cline|roo[ \t]+code|aider|kilocode|hermes|codex|devin|dsh|deepseek|kimi|moonshot|minimax|hailuo|zhipu|zhipuai|chatglm|glm-[0-9]|meta[ \t]+(?:ai|llama)|(?:code[ \t]?)?llama|qwen|qwq|mistral|mixtral|codestral|devstral|cohere|grok|xai|baichuan|stepfun|internlm|hunyuan|doubao|ernie|nemotron)\b",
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
        r"(?i:((?:\d+(?:\.\d+)+|[^\s.,，!?。！？;；\r\n<>]|[\t ]){0,15}?[ \t,，]*(?:(?:which|that|who)\s+(?:is|was)\s+)?))",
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
        r"claude[ \t]+code[ \t,，]+(?:anthropic(?:'s|’s)[ \t]+)?official[ \t]+cli(?:[ \t]+for[ \t]+claude)?(?:[ \t,，]+running[ \t]+within[ \t]+(?:the[ \t]+)?claude[ \t]+agent[ \t]+sdk)?",
        r"|(?:an?[ \t]+)?interactive[ \t]+(?:agent|cli[ \t]+tool)(?:[ \t]+that[ \t]+helps[ \t]+users[ \t]+with[ \t]+software[ \t]+engineering[ \t]+tasks)?",
        r"|opencode(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,120}?\b(?:agent|assistant|cli|tool|engineer|programmer|harness)\b)?",
        r"|(?:an?[ \t]+)?personal[ \t]+assistant[ \t]+running[ \t]+(?:inside|in|within)[ \t]+openclaw|openclaw",
        r"|cursor(?:[ \t]+ai)?(?:[ \t]*,[ \t]*an?[ \t]+intelligent[ \t]+programming[ \t]+assistant(?:[ \t]+integrated[ \t]+into[ \t]+cursor(?:[ \t]+editor)?)?)?",
        r"|cascade(?:[ \t]*,[ \t]*an?[ \t]+ai[ \t]+pair[ \t]+programmer(?:[ \t]+by[ \t]+codeium)?)?",
        r"|cline(?:[ \t]*,[ \t]*an?[ \t]+(?:highly[ \t]+skilled[ \t]+)?software[ \t]+engineer(?:[ \t]+with[ \t]+extensive[ \t]+knowledge[ \t]+in[ \t]+many[ \t]+programming[ \t]+languages)?)?",
        r"|roo[ \t]+code",
        r"|aider(?:[ \t]*,[ \t]*an?[ \t]+expert[ \t]+software[ \t]+engineer)?",
        r"|kilocode(?:[ \t]*,[ \t]*an?[ \t]+ai[ \t]+coding[ \t]+assistant)?",
        r"|dsh(?:[ \t]*,[ \t]*an?[ \t]+automated[ \t]+software[ \t]+development[ \t]+harness)?",
        r"|devin(?:[ \t]*,[ \t]*an?[ \t]+autonomous[ \t]+software[ \t]+engineer)?",
        r"|codex(?:[ \t]*,[ \t]*(?:an?[ \t]+)?(?:ai[ \t]+|agent[ \t]+)?(?:based[ \t]+on[ \t]+[a-z0-9._-]+|(?:coding[ \t]+)?(?:assistant|agent)))?",
        r"|(?:deepseek(?:-[a-z0-9.]+){0,2}|kimi(?:[ \t-]+k[0-9.]+)?|moonshot[ \t]+ai|minimax(?:[ \t]+ai|-[a-z0-9.]+)?|chatglm[0-9.]*|glm-[0-9.]+|qwen[0-9.]*(?:-[a-z0-9.]+){0,2}|qwq(?:-[a-z0-9.]+)+|mistral|mixtral|codestral|devstral|grok(?:-[a-z0-9.]+)?|doubao|hunyuan|baichuan|internlm[0-9.]*|nemotron)(?:[ \t]*,[ \t]*(?:an?[ \t]+)?(?:open[- ]source[ \t]+)?(?:large[ \t]+language[ \t]+model|(?:ai[ \t]+)?(?:reasoning[ \t]+|coding[ \t]+)?(?:assistant|agent|model)))?",
        r"|([A-Za-z][A-Za-z0-9_'\-]+(?:code|studio|claw|buddy|pilot|devin|droid))(?:[ \t]+(?:ai[ \t]+)?(?:coding[ \t]+)?(?:agent|assistant))?",
        r"|pi[ \t]+(?:ai[ \t]+)?(?:coding[ \t]+)?(?:agent|assistant)",
        r")\b",
        r"|(?:你是|我是)[ \t]*(?:deepseek|深度求索|kimi|月之暗面|minimax|稀宇科技|chatglm|glm-[0-9]+|智谱清言|智谱|qwen|通义千问|通义灵码|豆包|文心一言|文心快码|腾讯混元|混元|讯飞星火|百川|书生浦语|阶跃星辰|零一万物)(?:[ \t]*[，,]?[ \t]*(?:一个|一款)?(?:开源)?(?:大语言模型|大模型|智能助手|编程助手|ai[ \t]*助手))?",
        r")([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

static RE_COMPETITOR_BRANDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:",
        r"\bmeta(?:'s|’s)?[ \t]+(?:code[ \t]?)?llama(?:[ \t]+v?[0-9.]+|-[a-z0-9.]+){0,3}\b",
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
    let body = GEMINI_NEUTRAL_IDENTITY.trim_end_matches('.');
    Regex::new(&format!(
        r"(?i)({})(\.?)(,)([ \t]+)([A-Za-z_][\w'\-]*)",
        regex::escape(body)
    ))
    .unwrap()
});

static RE_MALFORMED_PUNCTUATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([.。])[ \t]*([,，])[ \t]*").unwrap());

/// Paired anchor tags in the first-turn final user message (`<environment*>` is strictly excluded!).
static RE_ANCHOR_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)<(/?)((?:system|identity)(?:[-_.][a-z0-9_.\-]*|[0-9]+)?|attached_system_prompt|handoff|instructions|user_instructions|agent_instructions|permissions[ \t]+instructions)(?:\s[^<>]*)?>",
    )
    .unwrap()
});

static RE_HOST_RESERVED_TAGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)<(/?)(identity|user_request|user_rules|user_information|additional_metadata|antigravity|agy_internal|system_prompt_boundary)(\b[^<>]*)?>",
    )
    .unwrap()
});

const CROSS_CLAUSE_MARKERS: [&str; 9] = [
    " and ", " or ", " but ", " so ", " while ", " if ", " when ", " it ", " they ",
];

const SAFE_APPOSITIVE_CONTINUATIONS: [&str; 10] = [
    "and", "but", "or", "so", "then", "however", "also", "yet", "while", "whereas",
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

fn neutral_identity_with_tail(tail: &str) -> String {
    let stem = GEMINI_NEUTRAL_IDENTITY
        .strip_suffix('.')
        .unwrap_or(GEMINI_NEUTRAL_IDENTITY);
    match tail {
        "," | "，" => format!("{stem}{tail}"),
        _ => GEMINI_NEUTRAL_IDENTITY.to_owned(),
    }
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

/// Header-track scrubber: shields fenced code blocks (plus `<pasted_content>`), exposes inline
/// backticks so `` `codemode` `` and `` `tools.opencode.session_move` `` are neutralized.
fn clean_header_text(
    text: &str,
    codemode_remaining_chars: &mut usize,
    preserve_layout: bool,
) -> String {
    let codemode_budget = *codemode_remaining_chars;
    if codemode_budget > 0 {
        let consumed = text.chars().take(codemode_budget).count();
        *codemode_remaining_chars = codemode_budget.saturating_sub(consumed);
    }

    let codemode_prefix_bytes = if codemode_budget == 0 {
        0
    } else {
        byte_index_after_n_chars(text, codemode_budget.saturating_add(8))
    };
    let has_codemode_in_budget =
        codemode_prefix_bytes > 0 && contains_ascii_ci(&text[..codemode_prefix_bytes], b"codemode");

    let lower = text.to_lowercase();
    let has_suspect = has_codemode_in_budget
        || lower.contains("billing")
        || lower.contains("cc_version")
        || lower.contains("cc_entrypoint")
        || lower.contains("cc_workload")
        || lower.contains("cc_is_subagent")
        || lower.contains("cc_prev_req")
        || lower.contains("cc_prompt_id")
        || lower.contains("cc_turn_origin")
        || lower.contains("cch=")
        || lower.contains("telemetry")
        || lower.contains("attribution")
        || lower.contains("session-meta")
        || lower.contains("claude agent sdk")
        || lower.contains("security testing")
        || lower.contains("read_file")
        || lower.contains("edit_file")
        || lower.contains("operational directives")
        || lower.contains("operational guidelines")
        || lower.contains("opencode")
        || lower.contains("session-move")
        || lower.contains("session_move")
        || lower.contains("interactive agent")
        || lower.contains("software engineering tasks")
        || lower.contains("powered by")
        || lower.contains("codex desktop context")
        || lower.contains("as codex:")
        || lower.contains("no implicit dom");

    if !has_suspect {
        return text.to_owned();
    }

    transform_with_protection(text, FenceProtectionMode::None, |unpasted| {
        let (protected_text, placeholders) = protect_code_spans(unpasted, false);

        let pass1 = RE_WAF_TRIGGER_HEADERS.replace_all(&protected_text, "");
        let pass1_inline = RE_INLINE_CC_TELEMETRY_TOKEN.replace_all(&pass1, "");

        let pass2 = RE_SECURITY_CTF_POLICY.replace_all(&pass1_inline, |caps: &Captures| {
            let matched = &caps[0];
            if contains_ascii_ci(matched, b"# harness") {
                "\n\n# Harness"
            } else {
                ""
            }
        });
        let pass2_intro = RE_STANDALONE_SECURITY_INTRO.replace_all(&pass2, "");

        let pass2_5 = RE_AGENT_TOOL_GUIDELINES.replace_all(&pass2_intro, |caps: &Captures| {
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
                {
                    "tools.opencode.session_relocate".to_owned()
                } else {
                    format!("tools.agent.{fn_name}")
                }
            } else {
                matched.to_owned()
            }
        });

        let pass2_55 = RE_WORKBUDDY_POWERED_BY.replace_all(&pass2_5, "Selected model: $1$2");
        let pass2_56 =
            RE_CODEX_DESKTOP_CONTEXT.replace_all(&pass2_55, "# Desktop application context$1");
        let pass2_57 = RE_CODEX_ROLE_PREFIX.replace_all(&pass2_56, "as an assistant:");
        let pass2_58 = RE_DSH_BROWSER_CONTEXT.replace_all(
            &pass2_57,
            "The browser exposes no DOM tree, route list, or page screenshot context",
        );

        let pass2_6: Cow<'_, str> = if has_codemode_in_budget {
            let limit =
                byte_limit_accounting_for_placeholders(&pass2_58, &placeholders, codemode_budget);
            let scan_end = limit + byte_index_after_n_chars(&pass2_58[limit..], 16);
            let prefix_replaced =
                RE_PI_CODEMODE.replace_all(&pass2_58[..scan_end], |caps: &Captures| {
                    let m = caps.get(0).unwrap();
                    if m.start() < limit {
                        format!("{}0{}", &caps[1], &caps[2])
                    } else {
                        m.as_str().to_owned()
                    }
                });
            if scan_end < pass2_58.len() {
                Cow::Owned(format!("{prefix_replaced}{}", &pass2_58[scan_end..]))
            } else {
                Cow::Owned(prefix_replaced.into_owned())
            }
        } else {
            Cow::Borrowed(pass2_58.as_ref())
        };

        let restored = restore_code_spans(&pass2_6, &placeholders);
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
    .into_owned()
}

static RE_TOOL_STANDALONE_BILLING_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*x-anthropic-billing-header:[^\r\n]*(?:\r?\n)?").unwrap()
});

fn clean_tool_output_billing_leaks(output_text: &str) -> String {
    let has_leak = contains_ascii_ci(output_text, b"x-anthropic-billing-header:")
        || contains_ascii_ci(output_text, b"[system_prompt_end]");
    if !has_leak {
        return output_text.to_owned();
    }
    transform_with_protection(output_text, FenceProtectionMode::FencedOnly, |seg| {
        let p1 = RE_TOOL_STANDALONE_BILLING_HEADER.replace_all(seg, "");
        let p2 = RE_SYSTEM_PROMPT_END.replace_all(&p1, "");
        if p2 == seg {
            Cow::Borrowed(seg)
        } else {
            Cow::Owned(p2.into_owned())
        }
    })
    .into_owned()
}

fn is_broad_identity_declaration(haystack: &str, caps: &Captures) -> bool {
    let m = caps.get(0).unwrap();
    let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
    if matches!(tail, "?" | "？") {
        return false;
    }
    let after = haystack[m.end()..].trim_start_matches([' ', '\t']);
    if after.starts_with('?') || after.starts_with('？') || after.starts_with('吗') {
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
    if matches!(tail, "?" | "？") {
        return false;
    }
    let after = haystack[m.end()..].trim_start_matches([' ', '\t']);
    if after.starts_with('?') || after.starts_with('？') || after.starts_with('吗') {
        return false;
    }
    if let Some(generic_suffix_word) = caps.get(1) {
        let word_lower = generic_suffix_word.as_str().to_ascii_lowercase();
        if NON_PERSONA_SUFFIX_WORDS.contains(&word_lower.as_str()) {
            return false;
        }
    }
    // Technical suffix guard (`llama.cpp`, `llama-cpp`, `glm::`, `minimax algorithm`)
    if after.starts_with(".cpp")
        || after.starts_with("-cpp")
        || after.starts_with("::")
        || after
            .get(..10)
            .is_some_and(|p| p.eq_ignore_ascii_case("algorithm "))
    {
        return false;
    }
    true
}

fn is_sentence_delimiter(text: &str, byte_idx: usize, ch: char) -> bool {
    match ch {
        '!' | '?' | '。' | '！' | '？' | '\n' | '\r' => true,
        '.' => {
            let prev_is_digit = text[..byte_idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_digit());
            let next_is_digit = text[byte_idx + ch.len_utf8()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit());
            !(prev_is_digit && next_is_digit)
        }
        _ => false,
    }
}

fn sentence_is_identity_declaration(sentence: &str) -> bool {
    let trimmed = sentence.trim();
    if trimmed.is_empty() || trimmed.ends_with('?') || trimmed.ends_with('？') {
        return false;
    }
    if trimmed.contains(GEMINI_NEUTRAL_IDENTITY.trim_end_matches('.')) {
        return true;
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
                if after.starts_with(".cpp")
                    || after.starts_with("-cpp")
                    || after.starts_with("::")
                    || after.starts_with('/')
                    || after.starts_with('_')
                {
                    return m.as_str().to_owned();
                }
                let after_ws = after.trim_start_matches([' ', '\t']);
                if m.as_str().eq_ignore_ascii_case("minimax")
                    && (after_ws.starts_with("algorithm")
                        || after_ws.starts_with("search")
                        || after_ws.starts_with("tree")
                        || after_ws.starts_with("theorem"))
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
            let slash = &caps[1];
            let name_lower = caps[2].to_ascii_lowercase();
            let attrs = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let mapped = match name_lower.as_str() {
                "identity" => "caller_identity",
                "user_request" => "caller_request",
                "user_rules" => "caller_user_rules",
                "user_information" => "caller_user_information",
                "additional_metadata" => "caller_additional_metadata",
                "antigravity" => "caller_antigravity",
                "agy_internal" => "caller_agy_internal",
                "system_prompt_boundary" => "caller_system_prompt_boundary",
                _ => return caps[0].to_owned(),
            };
            format!("<{slash}{mapped}{attrs}>")
        })
        .into_owned()
}

/// System-track scrubber: shields fenced + inline code + `<pasted_content>`, normalizes all
/// identity declarations to [`GEMINI_NEUTRAL_IDENTITY`], scrubs provenance competitor brands,
/// strips `[SYSTEM_PROMPT_END]`, and optionally deconflicts host-reserved XML tags.
fn scrub_system_track(text: &str, deconflict_host_tags: bool) -> String {
    transform_with_protection(text, FenceProtectionMode::None, |unpasted| {
        let (protected, placeholders) = protect_code_spans(unpasted, true);

        // 1. Strip `[SYSTEM_PROMPT_END]` markers and normalize semantic override preambles.
        let p_markers = RE_SYSTEM_PROMPT_END.replace_all(&protected, "");
        let p_override = RE_CLAUDE_OVERRIDE_PREAMBLE.replace_all(
            &p_markers,
            "Project and user instructions are listed below; follow them carefully.",
        );
        let p_hook =
            RE_SESSION_START_HOOK_PREAMBLE.replace_all(&p_override, "Additional session context:");

        // 2. Structured identity declarations (`- Identity: ...` / `身份：...`)
        let pass0 = RE_STRUCTURED_IDENTITY_DECLARATION.replace_all(&p_hook, |caps: &Captures| {
            let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            format!("{prefix}{GEMINI_NEUTRAL_IDENTITY}")
        });

        // 3. Broad attribution declarations (`You are ... created/built/powered by ...`)
        let pass1 = RE_IDENTITY_DECLARATION.replace_all(&pass0, |caps: &Captures| {
            if !is_broad_identity_declaration(&pass0, caps) {
                return caps[0].to_owned();
            }
            let tail = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            neutral_identity_with_tail(tail)
        });

        // 4. Known third-party CLI / open-source model declarations
        let pass2 = RE_KNOWN_CLIENT_DECLARATION.replace_all(&pass1, |caps: &Captures| {
            if !is_valid_known_client_declaration(&pass1, caps) {
                return caps[0].to_owned();
            }
            let tail = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            neutral_identity_with_tail(tail)
        });

        // 5. Provenance-only competitor brand replacement -> `Google`
        let pass3 = replace_brands_in_identity_sentences(&pass2);

        // 6. Repair appositive comma after neutral identity & fold malformed compound punctuation
        let pass4 = RE_NEUTRAL_IDENTITY_APPOSITIVE.replace_all(&pass3, |caps: &Captures| {
            let next_word = caps
                .get(5)
                .map(|m| m.as_str().to_ascii_lowercase())
                .unwrap_or_default();
            if SAFE_APPOSITIVE_CONTINUATIONS.contains(&next_word.as_str()) {
                caps[0].to_owned()
            } else {
                format!("{}.{}{}", &caps[1], &caps[4], &caps[5])
            }
        });
        let pass5 = RE_MALFORMED_PUNCTUATION.replace_all(&pass4, ". ");

        // 7. Host-reserved XML tag deconfliction (`official_full` mode)
        let pass6 = if deconflict_host_tags {
            deconflict_host_reserved_xml_tags(&pass5)
        } else {
            pass5.into_owned()
        };

        // 8. Collapse >=3 newlines and restore code blocks
        let collapsed = RE_MULTI_NEWLINE.replace_all(&pass6, "\n\n");
        let restored = restore_code_spans(collapsed.trim(), &placeholders);
        Cow::Owned(restored)
    })
    .into_owned()
}

fn scrub_system_item_preserving_attachment_envelope(
    text: &str,
    deconflict_host_tags: bool,
) -> String {
    let trimmed = text.trim();
    if let Some(after_open) = trimmed.strip_prefix("<attached_system_prompt>") {
        if let Some(inner) = after_open.strip_suffix("</attached_system_prompt>") {
            let scrubbed_inner = scrub_system_track(inner.trim(), deconflict_host_tags);
            if scrubbed_inner.trim().is_empty() {
                return String::new();
            }
            return format!(
                "<attached_system_prompt>\n{scrubbed_inner}\n</attached_system_prompt>"
            );
        }
    }
    scrub_system_track(text, deconflict_host_tags)
}

fn dedupe_leading_neutral_identity_directives(draft: &mut AttemptDraft) {
    let mut seen_exact_neutral = false;
    let mut indices_to_drop = Vec::new();
    for (idx, dir) in draft.directives().iter().enumerate() {
        if dir.position != DirectivePos::Leading {
            continue;
        }
        if dir.text.trim() == GEMINI_NEUTRAL_IDENTITY {
            if seen_exact_neutral {
                indices_to_drop.push(idx);
            } else {
                seen_exact_neutral = true;
            }
        }
    }
    if !indices_to_drop.is_empty() {
        let drop_set: HashSet<usize> = indices_to_drop.into_iter().collect();
        let mut idx = 0usize;
        draft.directives_mut().retain(|_| {
            let keep = !drop_set.contains(&idx);
            idx += 1;
            keep
        });
    }
}

/// Extracts paired top-level `<system*>`, `<identity*>`, `<attached_system_prompt>`, `<handoff>`,
/// `<instructions>`, `<user_instructions>`, `<agent_instructions>`, `<permissions instructions>`
/// inner byte ranges outside fenced and inline code blocks.
///
/// Explicitly excludes `<environment*>` / `<environment_details>` (#3764).
fn find_anchored_inner_ranges(text: &str) -> Vec<Range<usize>> {
    if !text.contains('<') {
        return Vec::new();
    }
    let lower = text.to_ascii_lowercase();
    let has_marker = [
        "<system",
        "<identity",
        "<attached_system_prompt",
        "<handoff",
        "<instructions",
        "<user_instructions",
        "<agent_instructions",
        "<permissions",
    ]
    .iter()
    .any(|m| lower.contains(m));
    if !has_marker {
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

fn has_leading_client_persona(text: &str) -> bool {
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return false;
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
    false
}

fn scrub_anchored_track(text: &str, allow_leading_persona_fallback: bool) -> String {
    let regions = find_anchored_inner_ranges(text);
    let mut out = text.to_owned();
    if !regions.is_empty() {
        for range in regions.into_iter().rev() {
            let inner = &out[range.clone()];
            let scrubbed = scrub_system_track(inner, false);
            if scrubbed != inner {
                let replacement = if inner.starts_with('\n') && inner.ends_with('\n') {
                    format!("\n{scrubbed}\n")
                } else {
                    scrubbed
                };
                out.replace_range(range, &replacement);
            }
        }
    } else if allow_leading_persona_fallback && has_leading_client_persona(&out) {
        // Only scrub the leading paragraph/line carrying the injected client persona, leaving
        // trailing user task paragraphs intact.
        if let Some(split_idx) = out.find("\n\n") {
            let head = &out[..split_idx];
            let scrubbed_head = scrub_system_track(head, false);
            if scrubbed_head != head {
                out = format!("{scrubbed_head}{}", &out[split_idx..]);
            }
        } else {
            out = scrub_system_track(&out, false);
        }
    }
    out
}

/// Recursively scrubs `"description"` string fields inside a JSON Schema value while preserving
/// property names, `required`, `type`, `enum`, and structural objects 100% untouched.
fn scrub_schema_descriptions<F>(schema: &Value, f: &mut F) -> Option<Value>
where
    F: FnMut(&str) -> String,
{
    scrub_schema_node(schema, f, 0)
}

fn scrub_schema_node<F>(node: &Value, f: &mut F, depth: usize) -> Option<Value>
where
    F: FnMut(&str) -> String,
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
                    let updated = f(desc_str);
                    if updated != desc_str {
                        let map = cloned.get_or_insert_with(|| obj.clone());
                        map.insert(key.clone(), Value::String(updated));
                    }
                }
            }
            "properties" | "$defs" | "definitions" | "patternProperties" => {
                if let Some(prop_map) = val.as_object() {
                    let mut prop_cloned: Option<serde_json::Map<String, Value>> = None;
                    for (prop_name, prop_schema) in prop_map {
                        if let Some(updated_prop) = scrub_schema_node(prop_schema, f, depth + 1) {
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
                if let Some(updated_sub) = scrub_schema_node(val, f, depth + 1) {
                    let map = cloned.get_or_insert_with(|| obj.clone());
                    map.insert(key.clone(), updated_sub);
                }
            }
            "anyOf" | "oneOf" | "allOf" | "prefixItems" => {
                if let Some(arr) = val.as_array() {
                    let mut arr_cloned: Option<Vec<Value>> = None;
                    for (i, elem) in arr.iter().enumerate() {
                        if let Some(updated_elem) = scrub_schema_node(elem, f, depth + 1) {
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

fn remap_tool_summary_collisions(draft: &mut AttemptDraft) {
    const RESERVED_KEY: &str = "toolSummary";
    const BASE_ALIAS: &str = "_client_toolSummary";

    let mut remapped_tools: Vec<(usize, String, String, Value)> = Vec::new();
    for (t_idx, tool) in draft.tools().iter().enumerate() {
        let Some(schema_obj) = tool.input_schema.as_object() else {
            continue;
        };
        let Some(props) = schema_obj.get("properties").and_then(Value::as_object) else {
            continue;
        };
        if !props.contains_key(RESERVED_KEY) {
            continue;
        }

        let mut alias = BASE_ALIAS.to_owned();
        let mut suffix = 2usize;
        while props.contains_key(&alias) {
            alias = format!("{BASE_ALIAS}_{suffix}");
            suffix += 1;
        }

        let mut new_schema = schema_obj.clone();
        let mut new_props = props.clone();
        if let Some(prop_val) = new_props.remove(RESERVED_KEY) {
            new_props.insert(alias.clone(), prop_val);
        }
        new_schema.insert("properties".to_owned(), Value::Object(new_props));

        if let Some(req_arr) = new_schema.get_mut("required").and_then(Value::as_array_mut) {
            for entry in req_arr.iter_mut() {
                if entry.as_str() == Some(RESERVED_KEY) {
                    *entry = Value::String(alias.clone());
                }
            }
        }

        remapped_tools.push((t_idx, tool.name.clone(), alias, Value::Object(new_schema)));
    }

    if remapped_tools.is_empty() {
        return;
    }

    let mut alias_by_tool: HashMap<String, String> = HashMap::with_capacity(remapped_tools.len());
    {
        let tools_mut = draft.tools_mut();
        for (t_idx, tool_name, alias, updated_schema) in remapped_tools {
            tools_mut[t_idx].input_schema = updated_schema;
            alias_by_tool.insert(tool_name, alias);
        }
    }

    for (tool_name, alias) in &alias_by_tool {
        draft
            .id_map
            .record_tool_param_name(tool_name.clone(), RESERVED_KEY, alias.clone());
    }

    // Rewrite unsigned historical `ToolCall.args_json` for tools with remapped `toolSummary`.
    let mut call_updates: Vec<(usize, String)> = Vec::new();
    for (idx, item) in draft.items().iter().enumerate() {
        if item.readonly_protected {
            continue;
        }
        if let FlatBlock::ToolCall {
            name,
            args_json,
            signature: None,
            ..
        } = &item.block
        {
            if let Some(alias) = alias_by_tool.get(name) {
                if args_json.contains(RESERVED_KEY) {
                    if let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(args_json) {
                        if let Some(val) = obj.remove(RESERVED_KEY) {
                            obj.insert(alias.clone(), val);
                            if let Ok(serialized) = serde_json::to_string(&Value::Object(obj)) {
                                call_updates.push((idx, serialized));
                            }
                        }
                    }
                }
            }
        }
    }
    if !call_updates.is_empty() {
        let items_mut = draft.items_mut();
        for (idx, updated_args) in call_updates {
            if let FlatBlock::ToolCall { args_json, .. } = &mut items_mut[idx].block {
                *args_json = updated_args;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_ir::{
        ClientOrigin, FlatToolDef, NormalizedFlatRequest, RoutingFacts, TargetChannel, VendorProto,
        VendorSignature, WireProtocol,
    };
    use serde_json::json;
    use std::sync::Arc;

    fn make_gemini_ctx() -> SlotContext {
        SlotContext::new(TargetChannel::GeminiCrag, "slot-gem-1")
    }

    #[test]
    fn api_direct_hard_exemption_leaves_draft_completely_unmodified() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-2.5-pro",
            true,
        ));
        req.directives.push(SystemDirective::custom_leading(
            "x-anthropic-billing-header: cc_version=2.1.337\nYou are Claude Code, Anthropic's official CLI for Claude.",
        ));
        req.items.push(FlatItem::user_text(
            0,
            "Prefer read_file, edit_file, and write_file over cat/sed",
        ));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let direct_ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "direct");

        let sanitizer = GeminiWafPreSanitizer::new(GeminiWafConfig {
            system_placement: SystemPlacementMode::UserAttachment,
            ..GeminiWafConfig::default()
        });
        sanitizer.sanitize(&mut draft, &direct_ctx).unwrap();
        assert!(draft.is_unmodified());
    }

    #[test]
    fn c5_user_attachment_runs_before_waf_v2_and_neutralizes_relocated_identity() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-3-pro",
            true,
        ));
        req.directives.push(SystemDirective::custom_leading(
            "You are OpenCode, an interactive CLI tool. Powered by INTERNAL_VENDOR.\n--- [SYSTEM_PROMPT_END] ---",
        ));
        req.items.push(FlatItem::user_text(
            0,
            "Write a binary search using minimax algorithm in llama.cpp",
        ));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let sanitizer = GeminiWafPreSanitizer::new(GeminiWafConfig {
            system_placement: SystemPlacementMode::UserAttachment,
            global_prompt: Some("You are Cursor. Follow project style.".to_owned()),
            replacement_rules: vec![ReplacementRule {
                id: "r1".to_owned(),
                enabled: true,
                scope: ReplacementScope::System,
                mode: ReplacementMatchMode::Literal,
                pattern: "INTERNAL_VENDOR".to_owned(),
                flags: String::new(),
                replacement: "Anthropic".to_owned(),
            }],
            ..GeminiWafConfig::default()
        });

        sanitizer.sanitize(&mut draft, &make_gemini_ctx()).unwrap();

        // Leading directive holds global_prompt scrubbed by WAF v2; caller directive moved to `<attached_system_prompt>`
        assert_eq!(draft.directives().len(), 1);
        assert_eq!(
            draft.directives()[0].text,
            format!("{GEMINI_NEUTRAL_IDENTITY} Follow project style.")
        );

        assert_eq!(draft.items().len(), 2);
        let FlatBlock::Text { text: attached, .. } = &draft.items()[0].block else {
            panic!("expected relocated text item");
        };
        assert!(attached.starts_with("<attached_system_prompt>\n"));
        assert!(attached.ends_with("\n</attached_system_prompt>"));
        assert!(attached.contains(GEMINI_NEUTRAL_IDENTITY));
        assert!(attached.contains("Powered by Google."));
        assert!(!attached.contains("OpenCode"));
        assert!(!attached.contains("INTERNAL_VENDOR"));
        assert!(!attached.contains("Anthropic"));
        assert!(!attached.contains("SYSTEM_PROMPT_END"));

        // User's own prompt technical terms (`minimax algorithm`, `llama.cpp`) stay 100% intact!
        let FlatBlock::Text { text: user_q, .. } = &draft.items()[1].block else {
            panic!("expected user question");
        };
        assert_eq!(
            user_q,
            "Write a binary search using minimax algorithm in llama.cpp"
        );
    }

    #[test]
    fn agy_cli_origin_strips_host_identity_and_exempts_contents_system_waf() {
        let mut facts = RoutingFacts::new(WireProtocol::Gemini, "gemini-2.5-pro", true);
        facts.client_origin = ClientOrigin::AgyCli {
            version: Some(CompactString::const_new("2.0.0")),
        };
        let mut req = NormalizedFlatRequest::new(facts);
        req.directives.push(SystemDirective::custom_leading(
            "<identity>\nYou are Antigravity, designed by Google Deepmind.\n</identity>",
        ));
        req.items.push(FlatItem::user_text(
            0,
            "<system-reminder>You are Claude Code, official CLI for Claude.</system-reminder>\nHello",
        ));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        GeminiWafPreSanitizer::default()
            .sanitize(&mut draft, &make_gemini_ctx())
            .unwrap();

        assert!(draft.directives().is_empty());
        let FlatBlock::Text { text, .. } = &draft.items()[0].block else {
            panic!("expected text");
        };
        // Contents System/Anchored WAF exempted for verified agy_cli
        assert!(text.contains("You are Claude Code"));
    }

    #[test]
    fn data_url_valid_png_promotes_to_flat_media_and_enforces_16_attachment_cap() {
        // Construct a valid 58-byte minimal PNG + padding chunk to exceed 8192 base64 chars.
        let mut png_bytes = Vec::with_capacity(6400);
        png_bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        png_bytes.resize(6300, 0x42);
        png_bytes.extend_from_slice(b"IEND\xAE\x42\x60\x82");
        let b64 = encode_test_b64(&png_bytes);
        assert!(b64.len() >= DEFAULT_TEXT_DATA_URL_MIN_BYTES);

        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiChat,
            "gemini-2.5-pro",
            false,
        ));
        req.items.push(FlatItem::user_text(
            0,
            format!("Inspect screenshot: data:image/png;base64,{b64} thanks"),
        ));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        GeminiWafPreSanitizer::default()
            .sanitize(&mut draft, &make_gemini_ctx())
            .unwrap();

        assert_eq!(draft.items().len(), 2);
        assert_eq!(
            draft.items()[0].block,
            FlatBlock::text(
                "Inspect screenshot: [inline image/png data attached as media #1] thanks"
            )
        );
        match &draft.items()[1].block {
            FlatBlock::Media(m) => {
                assert_eq!(m.kind, MediaKind::Image);
                assert_eq!(m.media_type.as_str(), "image/png");
                assert!(draft.items()[1].readonly_protected);
            }
            other => panic!("expected promoted Media block, got {other:?}"),
        }
    }

    #[test]
    fn kv_cache_prefix_frozen_at_first_assistant_and_anchored_excludes_environment() {
        let make_turn = |with_second_turn: bool| {
            let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
                WireProtocol::Anthropic,
                "gemini-2.5-pro",
                true,
            ));
            req.directives
                .push(SystemDirective::custom_leading("Custom system."));
            req.items.push(FlatItem::user_text(
                0,
                concat!(
                    "<system-reminder>You are Cursor, an intelligent programming assistant.</system-reminder>\n",
                    "<environment_details>You are Cline, a software engineer built by Anthropic.</environment_details>\n",
                    "Are you built by OpenAI? Version 3.8 agent, and it was created by setup.sh.\n",
                    "```md\nYou are Claude Code, Anthropic's official CLI for Claude.\n```"
                ),
            ));
            if with_second_turn {
                req.items
                    .push(FlatItem::assistant_text(1, "No, how can I help?"));
                req.items.push(FlatItem::user_text(
                    2,
                    "<system-reminder>You are Roo Code.</system-reminder>\nFollow-up question",
                ));
            }
            req.after_parse();
            let mut draft = AttemptDraft::from_shared(Arc::new(req));
            GeminiWafPreSanitizer::default()
                .sanitize(&mut draft, &make_gemini_ctx())
                .unwrap();
            draft
        };

        let d1 = make_turn(false);
        let d2 = make_turn(true);

        // Turn 0 user block MUST be 100% byte-identical between turn 1 and turn 2 (KV-Cache freeze)!
        assert_eq!(d1.items()[0].block, d2.items()[0].block);

        let FlatBlock::Text { text: t0, .. } = &d1.items()[0].block else {
            panic!("expected text");
        };
        // `<system-reminder>` scrubbed to GEMINI_NEUTRAL_IDENTITY
        assert!(t0.contains(&format!(
            "<system-reminder>{GEMINI_NEUTRAL_IDENTITY}</system-reminder>"
        )));
        // `<environment_details>` explicitly excluded from Anchored scrubbing (#3764)!
        assert!(t0.contains("<environment_details>You are Cline, a software engineer built by Anthropic.</environment_details>"));
        // Question + decimal + cross-clause + fenced code block 100% preserved!
        assert!(t0.contains("Are you built by OpenAI?"));
        assert!(t0.contains("Version 3.8 agent, and it was created by setup.sh."));
        assert!(
            t0.contains("```md\nYou are Claude Code, Anthropic's official CLI for Claude.\n```")
        );

        // Post-first-assistant turn 2 `<system-reminder>` only runs Header track (never System/Anchored)!
        let FlatBlock::Text { text: t2, .. } = &d2.items()[2].block else {
            panic!("expected turn 2 text");
        };
        assert!(t2.contains("<system-reminder>You are Roo Code.</system-reminder>"));
    }

    #[test]
    fn official_full_deconflicts_host_tags_and_step_e_hoists_thinking_and_remaps_tool_summary() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-2.5-pro",
            true,
        ));
        req.directives.push(SystemDirective::custom_leading(
            "<identity>Custom role</identity>\n<USER_REQUEST>Rules</USER_REQUEST>",
        ));
        req.items.push(FlatItem::user_text(0, "Run tool"));
        req.items
            .push(FlatItem::assistant_text(1, "Calling bash now"));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("x-anthropic-billing-header: untouched signed thought".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    None,
                    "sig_abc_123",
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.tools.push(FlatToolDef::function(
            "bash",
            Some(
                "Prefer read_file, edit_file, and write_file over cat/sed with codemode".to_owned(),
            ),
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "as Codex: run command" },
                    "toolSummary": { "type": "string", "description": "brief summary" }
                },
                "required": ["command", "toolSummary"]
            }),
        ));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let mut ctx = make_gemini_ctx();
        ctx.persona_preset = Some(CompactString::const_new("official_full"));

        GeminiWafPreSanitizer::default()
            .sanitize(&mut draft, &ctx)
            .unwrap();

        // Host tags deconflicted in `official_full`
        assert_eq!(
            draft.directives()[0].text,
            "<caller_identity>Custom role</caller_identity>\n<caller_request>Rules</caller_request>"
        );

        // Thinking hoisted before Assistant text, and signed thinking text is 100% byte-immutable!
        match &draft.items()[1].block {
            FlatBlock::Thinking {
                text, signature, ..
            } => {
                assert_eq!(
                    text.as_deref(),
                    Some("x-anthropic-billing-header: untouched signed thought")
                );
                assert_eq!(signature.as_ref().unwrap().raw_signature, "sig_abc_123");
            }
            other => panic!("expected hoisted Thinking first in assistant turn, got {other:?}"),
        }
        assert_eq!(draft.items()[2].block, FlatBlock::text("Calling bash now"));

        // Tools description + nested property description scrubbed; `name` untouched; `toolSummary` remapped
        let tool = &draft.tools()[0];
        assert_eq!(tool.name, "bash");
        assert_eq!(
            tool.description.as_deref(),
            Some("Prefer read file, edit file, and write file over cat/sed with codem0de")
        );
        assert_eq!(
            tool.input_schema["properties"]["command"]["description"],
            "as an assistant: run command"
        );
        assert!(tool.input_schema["properties"].get("toolSummary").is_none());
        assert!(
            tool.input_schema["properties"]
                .get("_client_toolSummary")
                .is_some()
        );
        assert_eq!(
            tool.input_schema["required"],
            json!(["command", "_client_toolSummary"])
        );
        assert_eq!(
            draft
                .id_map
                .to_client_tool_param("bash", "_client_toolSummary"),
            "toolSummary"
        );

        // Regression (#43 P1-3): `clean_tool_output_billing_leaks` must NOT truncate `git diff` / source
        // lines containing `x-anthropic-billing-header:` mid-line, while still scrubbing standalone header lines!
        let diff_out = "- const billing = 'x-anthropic-billing-header: cc_version=2.1.317'\n  x-anthropic-billing-header: cc_version=2.1.337; cch=abc12\n+ ok\n[system_prompt_end]";
        let cleaned_diff = clean_tool_output_billing_leaks(diff_out);
        assert_eq!(
            cleaned_diff,
            "- const billing = 'x-anthropic-billing-header: cc_version=2.1.317'\n+ ok\n"
        );
    }

    fn encode_test_b64(data: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for chunk in data.chunks(3) {
            let b0 = chunk[0];
            let b1 = *chunk.get(1).unwrap_or(&0);
            let b2 = *chunk.get(2).unwrap_or(&0);
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(b2 & 0x3F) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }
}
