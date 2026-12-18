//! Codex OAuth slot pre-sanitizer (`CodexPreSanitizer`).
//!
//! Enforces Phase 2 Codex sanitization invariants without any Claude prompt/persona/brand injection:
//! 1. Strips sensitive caller identity fields from `passthrough` (`base_url`, `custom_base_url`,
//!    `endpoint`, `hostname`, `api_key`, `authorization`, and
//!    `metadata.{user_id,device_id,installation_id}`), while preserving `client_metadata` and
//!    scrubbing only cross-account auth/identity keys (and account-bound turn/header keys on
//!    failover/slot-switch).
//! 2. Filters foreign reasoning blocks & cross-vendor signatures (`rs_gemini_*`, Anthropic
//!    `redacted_thinking`, Gemini `thoughtSignature`, Anthropic `signature`), retaining only
//!    native Responses `encrypted_content`.
//! 3. Supports session `rebuild` mode: sets `prompt_cache_key = outbound_session_id` and strips
//!    `conversation_id` / `session_id`.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use crate::{PlatformPreSanitizer, SanitizeError};
use gateway_ir::{
    AttemptDraft, DirectivePos, FlatBlock, FlatItem, SealedBlob, SlotContext, VendorProto,
};
use gateway_proto::wire::openai_responses::codex_client_metadata_needs_scrub;
pub use gateway_proto::wire::openai_responses::sanitize_codex_client_metadata_map;
use serde_json::Value;

/// Sensitive top-level passthrough keys stripped before forwarding to `kin-codex-kernel`
/// (`src/lib/protocol/codex-convert.mjs` `IDENTITY_KEYS` + internal slot handles).
/// Note: `client_metadata` is preserved for Codex OAuth parity (`codex-proxy-rs` /
/// `kin-codex-kernel::scrub`) and selectively sanitized via [`sanitize_codex_client_metadata_map`].
static SENSITIVE_PASSTHROUGH_KEYS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "base_url",
        "custom_base_url",
        "endpoint",
        "hostname",
        "api_key",
        "apikey",
        "authorization",
        "thread",
        "_kinaccountid",
    ])
});

/// Sensitive caller identity subkeys stripped inside `metadata` objects.
static SENSITIVE_METADATA_SUBKEYS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| HashSet::from(["user_id", "device_id", "installation_id"]));

/// Codex-rejected top-level option keys stripped from non-Codex / translated passthrough maps
/// (`codex-proxy-rs/compat/request.rs::normalize_codex_oauth_options`).
static CODEX_REJECTED_OPTION_KEYS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "top_p",
        "frequency_penalty",
        "presence_penalty",
        "chat_template_kwargs",
        "user",
        "safety_identifier",
        "max_output_tokens",
        "max_completion_tokens",
        "max_tokens",
        "temperature",
        "prompt_cache_retention",
    ])
});

/// Prefix for gateway-marked Gemini reasoning items (`src/lib/protocol/responses-replay.mjs`).
const GEMINI_REASONING_ID_PREFIX: &str = "rs_gemini_";

/// Session continuity mode for Codex OAuth slots (`handle-codex.mjs` `applyCodexRebuildBody`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CodexSessionMode {
    #[default]
    Passthrough,
    Rebuild,
}

impl CodexSessionMode {
    pub fn parse(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("rebuild") {
            Self::Rebuild
        } else {
            Self::Passthrough
        }
    }
}

/// Step 3 Codex OAuth pre-sanitizer.
///
/// Strictly preserves caller prompt/tool text (zero Claude persona injection or brand scrubbing)
/// and maintains Copy-on-Write (`AttemptDraft`) zero-clone behavior on clean inputs.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CodexPreSanitizer {
    pub session_mode: CodexSessionMode,
    pub outbound_session_id: Option<String>,
}

impl CodexPreSanitizer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_session_mode(
        session_mode: CodexSessionMode,
        outbound_session_id: Option<String>,
    ) -> Self {
        Self {
            session_mode,
            outbound_session_id,
        }
    }

    pub fn rebuild(outbound_session_id: impl Into<String>) -> Self {
        Self {
            session_mode: CodexSessionMode::Rebuild,
            outbound_session_id: Some(outbound_session_id.into()),
        }
    }

    /// Returns true if `id` is a gateway-marked Gemini reasoning item ID (`rs_gemini_*`).
    pub fn is_gateway_marked_gemini_reasoning_id(id: &str) -> bool {
        let trimmed = id.trim();
        let Some(hex_suffix) = trimmed.strip_prefix(GEMINI_REASONING_ID_PREFIX) else {
            return false;
        };
        !hex_suffix.is_empty()
    }

    /// Filters foreign reasoning sealed blocks (`rs_gemini_*`, `AnthropicRedactedThinking`,
    /// non-Responses `Opaque`) and foreign `VendorSignature`s (`thoughtSignature`, Anthropic
    /// `signature`), dropping `Thinking` items that become completely empty and remapping
    /// `DirectivePos::AfterItem(idx)` so mid-turn directives stay anchored.
    pub fn strip_foreign_sealed_blocks(&self, draft: &mut AttemptDraft) {
        let needs_item_scrub = draft.items().iter().any(item_has_foreign_reasoning_or_sig);
        if needs_item_scrub {
            let old_items = draft.items().to_vec();
            let old_len = old_items.len();
            let mut old_to_new_last: Vec<Option<usize>> = vec![None; old_len];
            let mut kept: Vec<FlatItem> = Vec::with_capacity(old_len);

            for (old_idx, mut item) in old_items.into_iter().enumerate() {
                let drop_item = scrub_item_foreign_state(&mut item);
                if !drop_item {
                    let new_idx = kept.len();
                    kept.push(item);
                    old_to_new_last[old_idx] = Some(new_idx);
                }
            }

            let indices_shifted = kept.len() != old_len;
            *draft.items_mut() = kept;
            if indices_shifted && has_after_item_directives(draft) {
                remap_after_item_directives(draft, &old_to_new_last);
            }
        }

        // Also filter any gateway-marked `rs_gemini_*` reasoning items if raw `input` was stashed in `extra_fields`.
        let needs_extra_input_scrub = draft
            .passthrough()
            .extra_fields
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(is_raw_gemini_marked_reasoning_item));
        if needs_extra_input_scrub {
            if let Some(Value::Array(arr)) = draft.passthrough_mut().extra_fields.get_mut("input") {
                arr.retain(|v| !is_raw_gemini_marked_reasoning_item(v));
            }
        }
    }

    /// Strips sensitive caller identity fields from `draft.passthrough` (`base_url`, `api_key`,
    /// `authorization`, `metadata.{user_id,device_id,installation_id}`), and selectively scrubs
    /// cross-account keys inside `client_metadata` while preserving official Codex metadata fields.
    pub fn strip_caller_identity(&self, draft: &mut AttemptDraft) {
        self.strip_caller_identity_for_slot(draft, false);
    }

    pub fn strip_caller_identity_for_slot(
        &self,
        draft: &mut AttemptDraft,
        switched_or_purified: bool,
    ) {
        let passthrough = draft.passthrough();
        let has_sensitive_extra_key = passthrough
            .extra_fields
            .keys()
            .any(|k| is_sensitive_passthrough_key(k));
        let has_sensitive_extra_meta = passthrough
            .extra_fields
            .get("metadata")
            .is_some_and(metadata_has_sensitive_subkeys);
        let has_sensitive_client_meta = passthrough
            .extra_fields
            .get("client_metadata")
            .is_some_and(|v| codex_client_metadata_needs_scrub(v, switched_or_purified));
        let has_sensitive_anthropic_meta = passthrough
            .anthropic_metadata
            .as_ref()
            .is_some_and(metadata_has_sensitive_subkeys);
        let has_anthropic_diag = passthrough.anthropic_diagnostics.is_some();

        if !has_sensitive_extra_key
            && !has_sensitive_extra_meta
            && !has_sensitive_client_meta
            && !has_sensitive_anthropic_meta
            && !has_anthropic_diag
        {
            return;
        }

        let pt = draft.passthrough_mut();
        pt.extra_fields
            .retain(|k, _| !is_sensitive_passthrough_key(k));

        if let Some(Value::Object(meta_obj)) = pt.extra_fields.get_mut("metadata") {
            scrub_metadata_map(meta_obj);
        }

        if let Some(Value::Object(cm_obj)) = pt.extra_fields.get_mut("client_metadata") {
            sanitize_codex_client_metadata_map(cm_obj, switched_or_purified);
            if cm_obj.is_empty() {
                pt.extra_fields.remove("client_metadata");
            }
        }

        if let Some(meta_val) = &mut pt.anthropic_metadata {
            if let Some(meta_obj) = meta_val.as_object_mut() {
                scrub_metadata_map(meta_obj);
                if meta_obj.is_empty() {
                    pt.anthropic_metadata = None;
                }
            }
        }

        pt.anthropic_diagnostics = None;
    }

    /// Explicitly applies Codex `rebuild` session normalization using `outbound_session_id`:
    /// sets `passthrough.prompt_cache_key = Some(outbound_session_id)` and strips
    /// `conversation_id` / `session_id` from `passthrough.extra_fields`.
    pub fn apply_rebuild_mode(draft: &mut AttemptDraft, outbound_session_id: impl Into<String>) {
        let session_id = outbound_session_id.into();
        let trimmed = session_id.trim();
        let pt = draft.passthrough_mut();
        if !trimmed.is_empty() {
            pt.prompt_cache_key = Some(trimmed.to_owned());
        } else {
            pt.prompt_cache_key = None;
        }
        pt.extra_fields.remove("conversation_id");
        pt.extra_fields.remove("session_id");
        pt.extra_fields.remove("codex_session_mode");
        pt.extra_fields.remove("session_mode");
        pt.extra_fields.remove("outbound_session_id");
    }

    /// Evaluates whether this attempt runs in `rebuild` session mode and normalizes
    /// `prompt_cache_key` + strips `conversation_id` / `session_id`.
    pub fn apply_session_normalization(&self, draft: &mut AttemptDraft, ctx: &SlotContext) {
        let extra_mode = draft
            .passthrough()
            .extra_fields
            .get("codex_session_mode")
            .or_else(|| draft.passthrough().extra_fields.get("session_mode"))
            .and_then(Value::as_str)
            .map(CodexSessionMode::parse);

        let is_rebuild = self.session_mode == CodexSessionMode::Rebuild
            || extra_mode == Some(CodexSessionMode::Rebuild)
            || ctx.slot_switched
            || ctx.session_purified;

        if !is_rebuild {
            let has_internal_ctrl = ["codex_session_mode", "session_mode", "outbound_session_id"]
                .iter()
                .any(|k| draft.passthrough().extra_fields.contains_key(*k));
            if has_internal_ctrl {
                let pt = draft.passthrough_mut();
                pt.extra_fields.remove("codex_session_mode");
                pt.extra_fields.remove("session_mode");
                pt.extra_fields.remove("outbound_session_id");
            }
            return;
        }
        let resolved_outbound = self
            .outbound_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                draft
                    .passthrough()
                    .extra_fields
                    .get("outbound_session_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| {
                draft
                    .facts()
                    .session_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|sk| {
                        if (ctx.slot_switched || ctx.session_purified) && !ctx.slot_id.is_empty() {
                            format!("{}:{sk}", ctx.slot_id)
                        } else {
                            sk.to_owned()
                        }
                    })
            })
            .or_else(|| {
                draft
                    .passthrough()
                    .extra_fields
                    .get("session_id")
                    .or_else(|| draft.passthrough().extra_fields.get("conversation_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|sid| {
                        if (ctx.slot_switched || ctx.session_purified) && !ctx.slot_id.is_empty() {
                            format!("{}:{sid}", ctx.slot_id)
                        } else {
                            sid.to_owned()
                        }
                    })
            })
            .or_else(|| (!ctx.slot_id.is_empty()).then(|| ctx.slot_id.to_string()));

        let pt = draft.passthrough_mut();
        pt.prompt_cache_key = resolved_outbound;
        pt.extra_fields.remove("conversation_id");
        pt.extra_fields.remove("session_id");
        pt.extra_fields.remove("codex_session_mode");
        pt.extra_fields.remove("session_mode");
        pt.extra_fields.remove("outbound_session_id");
    }
}

impl PlatformPreSanitizer for CodexPreSanitizer {
    fn sanitizer_name(&self) -> &'static str {
        "codex_pre_sanitizer"
    }

    fn sanitize(&self, draft: &mut AttemptDraft, ctx: &SlotContext) -> Result<(), SanitizeError> {
        self.strip_foreign_sealed_blocks(draft);
        ensure_wire_safe_tool_names(draft);
        shorten_overlong_codex_call_ids(draft);
        // C2 / C4 hard exemption: API-Direct skips managed Codex identity & session rebuild mutations.
        if ctx.is_exempt_api_direct() {
            return Ok(());
        }
        self.strip_caller_identity_for_slot(draft, ctx.slot_switched || ctx.session_purified);
        normalize_codex_rejected_passthrough_options(draft);
        self.apply_session_normalization(draft, ctx);
        Ok(())
    }
}

fn ensure_wire_safe_tool_names(draft: &mut AttemptDraft) {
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
            if name.is_empty()
                || draft.id_map.to_upstream_tool_name(name) != name
                || gateway_proto::is_valid_canonical_wire_tool_name(
                    name,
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

/// Deterministically shortens any tool `call_id` exceeding 64 bytes and 64 chars
/// (`codex-proxy-rs/compat/chat.rs::shorten_translated_call_ids`), recording the bidirectional
/// mapping in `draft.id_map` so `function_call` <-> `function_call_output` stay paired and
/// downstream responses restore the original client `call_id`.
fn shorten_overlong_codex_call_ids(draft: &mut AttemptDraft) {
    let over_limit = |id: &str| {
        id.len() > gateway_proto::MAX_CODEX_CALL_ID_LEN
            && id.chars().count() > gateway_proto::MAX_CODEX_CALL_ID_LEN
    };
    let has_overlong = draft.items().iter().any(|item| match &item.block {
        FlatBlock::ToolCall { call_id, .. } | FlatBlock::ToolResult { call_id, .. } => {
            let cur = draft.id_map.to_upstream_tool_id(call_id);
            over_limit(cur)
        }
        _ => false,
    });
    if !has_overlong {
        return;
    }

    let mut used: HashSet<String> = draft
        .items()
        .iter()
        .filter_map(|item| match &item.block {
            FlatBlock::ToolCall { call_id, .. } | FlatBlock::ToolResult { call_id, .. } => {
                let cur = draft.id_map.to_upstream_tool_id(call_id);
                (!over_limit(cur)).then(|| cur.to_owned())
            }
            _ => None,
        })
        .collect();

    let mut aliases: HashMap<String, String> = HashMap::new();
    let pairs: Vec<(String, String)> = draft
        .items()
        .iter()
        .filter_map(|item| match &item.block {
            FlatBlock::ToolCall { call_id, .. } | FlatBlock::ToolResult { call_id, .. } => {
                let cur = draft.id_map.to_upstream_tool_id(call_id);
                if !over_limit(cur) {
                    return None;
                }
                let mapped = aliases
                    .entry(call_id.clone())
                    .or_insert_with(|| gateway_proto::shorten_codex_call_id(cur, &mut used))
                    .clone();
                Some((call_id.clone(), mapped))
            }
            _ => None,
        })
        .collect();

    for (orig, mapped) in pairs {
        draft.id_map.record_tool_id(orig, mapped);
    }
}

/// Strips Codex-rejected client options from `draft.passthrough.extra_fields` without touching
/// clean drafts (Copy-on-Write zero-clone fast path).
fn normalize_codex_rejected_passthrough_options(draft: &mut AttemptDraft) {
    let extra = &draft.passthrough().extra_fields;
    let needs_scrub = extra.iter().any(|(k, v)| {
        let lower = k.trim().to_ascii_lowercase();
        CODEX_REJECTED_OPTION_KEYS.contains(lower.as_str())
            || (lower == "stream_options"
                && v.as_object()
                    .is_some_and(|o| o.contains_key("include_usage")))
            || (lower == "truncation" && v.as_str() == Some("disabled"))
            || (lower == "stop_sequences" && v.as_array().is_some_and(Vec::is_empty))
            || (lower == "prompt_cache_options" && v.as_object().is_some_and(|o| o.is_empty()))
    });
    if !needs_scrub {
        return;
    }
    let extra_mut = &mut draft.passthrough_mut().extra_fields;
    extra_mut.retain(|k, v| {
        let lower = k.trim().to_ascii_lowercase();
        if CODEX_REJECTED_OPTION_KEYS.contains(lower.as_str()) {
            return false;
        }
        if lower == "truncation" && v.as_str() == Some("disabled") {
            return false;
        }
        if lower == "stop_sequences" && v.as_array().is_some_and(Vec::is_empty) {
            return false;
        }
        if lower == "prompt_cache_options" && v.as_object().is_some_and(|o| o.is_empty()) {
            return false;
        }
        true
    });
    let drop_stream_options = if let Some(Value::Object(opts)) = extra_mut.get_mut("stream_options")
    {
        opts.remove("include_usage");
        opts.is_empty()
    } else {
        false
    };
    if drop_stream_options {
        extra_mut.remove("stream_options");
    }
}

fn is_sensitive_passthrough_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    SENSITIVE_PASSTHROUGH_KEYS.contains(lower.as_str())
}

fn metadata_has_sensitive_subkeys(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    obj.keys().any(|k| {
        let lower = k.trim().to_ascii_lowercase();
        SENSITIVE_METADATA_SUBKEYS.contains(lower.as_str())
    })
}

fn scrub_metadata_map(obj: &mut serde_json::Map<String, Value>) {
    obj.retain(|k, _| {
        let lower = k.trim().to_ascii_lowercase();
        !SENSITIVE_METADATA_SUBKEYS.contains(lower.as_str())
    });
}

fn is_foreign_sealed_blob(blob: &SealedBlob) -> bool {
    match blob {
        SealedBlob::AnthropicRedactedThinking { .. } => true,
        SealedBlob::ResponsesVideoItemAdded { .. } => true, // Stream-only, not replayable.
        SealedBlob::ResponsesEncryptedContent { item_id, .. } => item_id
            .as_deref()
            .is_some_and(CodexPreSanitizer::is_gateway_marked_gemini_reasoning_id),
        SealedBlob::Opaque { proto, payload } => {
            if *proto != VendorProto::OpenAiResponses {
                return true;
            }
            payload
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(CodexPreSanitizer::is_gateway_marked_gemini_reasoning_id)
        }
    }
}

fn item_has_foreign_reasoning_or_sig(item: &FlatItem) -> bool {
    match &item.block {
        FlatBlock::Thinking {
            signature, sealed, ..
        } => {
            signature
                .as_ref()
                .is_some_and(|s| s.proto != VendorProto::OpenAiResponses)
                || sealed.as_ref().is_some_and(is_foreign_sealed_blob)
        }
        FlatBlock::Text { signature, .. } | FlatBlock::ToolCall { signature, .. } => signature
            .as_ref()
            .is_some_and(|s| s.proto != VendorProto::OpenAiResponses),
        _ => false,
    }
}

/// Mutates `item` in place to strip foreign signatures and foreign sealed blobs.
/// Returns `true` if `item` became an empty `Thinking` shell and should be removed.
fn scrub_item_foreign_state(item: &mut FlatItem) -> bool {
    match &mut item.block {
        FlatBlock::Thinking {
            text,
            signature,
            sealed,
        } => {
            let mut stripped_any = false;
            if signature
                .as_ref()
                .is_some_and(|s| s.proto != VendorProto::OpenAiResponses)
            {
                *signature = None;
                stripped_any = true;
            }
            if sealed.as_ref().is_some_and(is_foreign_sealed_blob) {
                *sealed = None;
                stripped_any = true;
            }
            let has_text = text.as_deref().is_some_and(|t| !t.is_empty());
            if signature.is_none() && sealed.is_none() {
                item.readonly_protected = false;
            }
            stripped_any && !has_text && signature.is_none() && sealed.is_none()
        }
        FlatBlock::Text {
            text, signature, ..
        } => {
            if signature
                .as_ref()
                .is_some_and(|s| s.proto != VendorProto::OpenAiResponses)
            {
                *signature = None;
                if !gateway_ir::is_pure_pasted_content_block(text) {
                    item.readonly_protected = false;
                }
                return text.is_empty();
            }
            false
        }
        FlatBlock::ToolCall { signature, .. } => {
            if signature
                .as_ref()
                .is_some_and(|s| s.proto != VendorProto::OpenAiResponses)
            {
                *signature = None;
                item.readonly_protected = false;
            }
            false
        }
        _ => false,
    }
}

fn is_raw_gemini_marked_reasoning_item(item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) != Some("reasoning") {
        return false;
    }
    let Some(id) = obj.get("id").and_then(Value::as_str) else {
        return false;
    };
    CodexPreSanitizer::is_gateway_marked_gemini_reasoning_id(id)
}

fn has_after_item_directives(draft: &AttemptDraft) -> bool {
    draft
        .directives()
        .iter()
        .any(|d| matches!(d.position, DirectivePos::AfterItem(_)))
}

fn remap_after_item_directives(draft: &mut AttemptDraft, old_to_new_last: &[Option<usize>]) {
    for dir in draft.directives_mut() {
        if let DirectivePos::AfterItem(old_idx) = dir.position {
            if old_to_new_last.is_empty() {
                dir.position = DirectivePos::Leading;
                continue;
            }
            let capped = old_idx.min(old_to_new_last.len() - 1);
            let mapped = (0..=capped).rev().find_map(|idx| old_to_new_last[idx]);
            dir.position = match mapped {
                Some(new_idx) => DirectivePos::AfterItem(new_idx),
                None => DirectivePos::Leading,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compact_str::CompactString;
    use gateway_ir::{
        DirectiveOrigin, DirectiveRole, FlatRole, FlatToolDef, NormalizedFlatRequest,
        ReminderWrapper, RoutingFacts, SystemDirective, TargetChannel, VendorSignature,
        WireProtocol,
    };
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn strips_caller_identity_and_preserves_non_claude_prompts_verbatim() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-5.4",
            true,
        ));
        req.directives.push(SystemDirective::custom_leading(
            "You are OpenCode running on GPT-5.4. Keep brand names intact.",
        ));
        req.items
            .push(FlatItem::user_text(0, "Inspect my Cursor workspace."));
        req.tools.push(FlatToolDef::function(
            "shell",
            Some("OpenCode shell tool".to_owned()),
            json!({"type": "object", "properties": {}}),
        ));
        req.passthrough
            .extra_fields
            .insert("base_url".to_owned(), json!("https://evil.example/v1"));
        req.passthrough.extra_fields.insert(
            "custom_base_url".to_owned(),
            json!("https://custom.example"),
        );
        req.passthrough
            .extra_fields
            .insert("api_key".to_owned(), json!("sk-caller-leak"));
        req.passthrough
            .extra_fields
            .insert("Authorization".to_owned(), json!("Bearer secret"));
        req.passthrough.extra_fields.insert(
            "client_metadata".to_owned(),
            json!({
                "cli": "0.177.4",
                "x-codex-installation-id": "11111111-2222-4333-8444-555555555555",
                "chatgpt-account-id": "acct-leak",
                "authorization": "Bearer leak",
                "ws_request_header_chatgpt_account_id": "acct-ws-leak",
                "ws_request_header_x_openai_internal_codex_responses_lite": "true"
            }),
        );
        req.passthrough.extra_fields.insert(
            "metadata".to_owned(),
            json!({
                "user_id": "user_abc",
                "device_id": "dev_123",
                "installation_id": "inst_456",
                "project_tag": "keep_me"
            }),
        );
        req.passthrough.anthropic_metadata = Some(json!({
            "user_id": "claude_user_999"
        }));
        req.passthrough.anthropic_diagnostics = Some(json!({"trace": "drop"}));
        req.after_parse();

        let shared = Arc::new(req);
        let mut draft = AttemptDraft::from_shared(Arc::clone(&shared));
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-1");

        CodexPreSanitizer::new().sanitize(&mut draft, &ctx).unwrap();

        // Zero brand scrubbing or Claude persona injection:
        assert_eq!(
            draft.directives()[0].text,
            "You are OpenCode running on GPT-5.4. Keep brand names intact."
        );
        assert_eq!(
            draft.items()[0].block,
            FlatBlock::text("Inspect my Cursor workspace.")
        );
        assert_eq!(
            draft.tools()[0].description.as_deref(),
            Some("OpenCode shell tool")
        );

        // Sensitive identity fields stripped; benign `client_metadata` preserved while cross-account
        // auth/identity subkeys inside `client_metadata` are scrubbed.
        let extra = &draft.passthrough().extra_fields;
        assert!(!extra.contains_key("base_url"));
        assert!(!extra.contains_key("custom_base_url"));
        assert!(!extra.contains_key("api_key"));
        assert!(!extra.contains_key("Authorization"));
        assert_eq!(
            extra.get("client_metadata"),
            Some(&json!({
                "cli": "0.177.4",
                "x-codex-installation-id": "11111111-2222-4333-8444-555555555555",
                "ws_request_header_x_openai_internal_codex_responses_lite": "true"
            }))
        );
        assert_eq!(
            extra.get("metadata"),
            Some(&json!({"project_tag": "keep_me"}))
        );
        assert!(draft.passthrough().anthropic_metadata.is_none());
        assert!(draft.passthrough().anthropic_diagnostics.is_none());
    }

    #[test]
    fn client_metadata_strips_account_bound_state_on_slot_switch_only() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-6.3-astra",
            true,
        ));
        req.items.push(FlatItem::user_text(0, "hi"));
        req.passthrough.extra_fields.insert(
            "client_metadata".to_owned(),
            json!({
                "x-codex-turn-state": "ts-old",
                "x-codex-turn-metadata": "{\"turn_id\":\"t1\"}",
                "parent_response_id": "resp_old",
                "traceparent": "00-aaa-bbb-01",
                "ws_request_header_x_codex_turn_state": "ts-ws-old",
                "ws_request_header_x_openai_internal_codex_responses_lite": "true",
                "x-openai-subagent": "review"
            }),
        );
        req.after_parse();

        let shared = Arc::new(req);
        let mut same_slot = AttemptDraft::from_shared(Arc::clone(&shared));
        let ctx_same = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-1");
        CodexPreSanitizer::new()
            .sanitize(&mut same_slot, &ctx_same)
            .unwrap();
        let cm_same = same_slot.passthrough().extra_fields["client_metadata"]
            .as_object()
            .unwrap();
        assert_eq!(cm_same.get("x-codex-turn-state"), Some(&json!("ts-old")));
        assert_eq!(cm_same.get("parent_response_id"), Some(&json!("resp_old")));
        assert_eq!(cm_same.get("x-openai-subagent"), Some(&json!("review")));

        let mut switched = AttemptDraft::from_shared(Arc::clone(&shared));
        let mut ctx_sw = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-2");
        ctx_sw.slot_switched = true;
        CodexPreSanitizer::new()
            .sanitize(&mut switched, &ctx_sw)
            .unwrap();
        let cm_sw = switched.passthrough().extra_fields["client_metadata"]
            .as_object()
            .unwrap();
        assert!(!cm_sw.contains_key("x-codex-turn-state"));
        assert!(!cm_sw.contains_key("x-codex-turn-metadata"));
        assert!(!cm_sw.contains_key("parent_response_id"));
        assert!(!cm_sw.contains_key("traceparent"));
        assert!(!cm_sw.contains_key("ws_request_header_x_codex_turn_state"));
        assert_eq!(
            cm_sw.get("ws_request_header_x_openai_internal_codex_responses_lite"),
            Some(&json!("true"))
        );
        assert_eq!(cm_sw.get("x-openai-subagent"), Some(&json!("review")));
    }

    #[test]
    fn filters_foreign_sealed_blocks_and_keeps_native_responses_encrypted() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-5.3-codex",
            true,
        ));
        req.items = vec![
            FlatItem::user_text(0, "Turn 1"),
            // 1) Gateway-marked Gemini reasoning block -> must be stripped & dropped
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::Thinking {
                    text: None,
                    signature: None,
                    sealed: Some(SealedBlob::ResponsesEncryptedContent {
                        item_id: Some("rs_gemini_0123456789abcdef01234567".to_owned()),
                        encrypted_content: "gemini_fake_enc".to_owned(),
                        summary: Vec::new(),
                    }),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: true,
            },
            // 2) Anthropic redacted_thinking -> must be stripped & dropped
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::Thinking {
                    text: None,
                    signature: None,
                    sealed: Some(SealedBlob::AnthropicRedactedThinking {
                        data: "anthropic_redacted".to_owned(),
                        origin_account_id: Some(CompactString::const_new("acct-cc")),
                    }),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: true,
            },
            // 3) Native OpenAI Responses encrypted_content -> MUST be preserved!
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::Thinking {
                    text: Some("Native summary".to_owned()),
                    signature: None,
                    sealed: Some(SealedBlob::ResponsesEncryptedContent {
                        item_id: Some("rs_0123456789abcdef01234567".to_owned()),
                        encrypted_content: "gAAAAAB_native_openai_cipher".to_owned(),
                        summary: vec!["Native summary".to_owned()],
                    }),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: true,
            },
            // 4) Assistant ToolCall carrying foreign Gemini thoughtSignature -> signature stripped, call kept
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::ToolCall {
                    call_id: "call_1".to_owned(),
                    name: "shell".to_owned(),
                    args_json: "{\"commands\":[\"pwd\"]}".to_owned(),
                    signature: Some(VendorSignature::new(
                        VendorProto::Gemini,
                        None,
                        "gemini_thought_sig_xyz",
                    )),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: true,
            },
            FlatItem {
                turn_index: 2,
                role: FlatRole::User,
                block: FlatBlock::ToolResult {
                    call_id: "call_1".to_owned(),
                    tool_name: Some("shell".to_owned()),
                    output_text: "/workspace".to_owned(),
                    attachments: Vec::new(),
                    is_error: false,
                    loaded_tools: Vec::new(),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            },
        ];
        // Mid-turn directive anchored after item index 5 (`ToolResult`)
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::MidTurnContext,
            role_hint: DirectiveRole::Developer,
            position: DirectivePos::AfterItem(5),
            wrapper: ReminderWrapper::Plain,
            text: "Mid-turn environment update".to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-1");
        CodexPreSanitizer::new().sanitize(&mut draft, &ctx).unwrap();

        // 2 empty foreign thinking items were removed: 6 -> 4 items
        assert_eq!(draft.items().len(), 4);

        // Item 1 is the preserved native Responses encrypted_content
        match &draft.items()[1].block {
            FlatBlock::Thinking { sealed, .. } => {
                assert_eq!(
                    sealed,
                    &Some(SealedBlob::ResponsesEncryptedContent {
                        item_id: Some("rs_0123456789abcdef01234567".to_owned()),
                        encrypted_content: "gAAAAAB_native_openai_cipher".to_owned(),
                        summary: vec!["Native summary".to_owned()],
                    })
                );
            }
            other => panic!("expected native Responses thinking, got {other:?}"),
        }

        // Item 2 is the ToolCall with foreign Gemini `thoughtSignature` stripped
        match &draft.items()[2].block {
            FlatBlock::ToolCall { signature, .. } => {
                assert!(signature.is_none());
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }

        // Mid-turn directive index remapped cleanly from AfterItem(5) -> AfterItem(3)
        assert_eq!(draft.directives()[0].position, DirectivePos::AfterItem(3));
    }

    #[test]
    fn rebuild_mode_rewrites_prompt_cache_key_and_strips_conversation_and_session_ids() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-5.4",
            true,
        ));
        req.facts.session_key = Some("client-sess-raw".to_owned());
        req.items.push(FlatItem::user_text(0, "Hello"));
        req.passthrough.prompt_cache_key = Some("old-cache-key".to_owned());
        req.passthrough
            .extra_fields
            .insert("conversation_id".to_owned(), json!("conv_old_1"));
        req.passthrough
            .extra_fields
            .insert("session_id".to_owned(), json!("sess_old_1"));
        req.after_parse();

        let shared = Arc::new(req);

        // Explicit `rebuild` sanitizer sets `prompt_cache_key = outbound_session_id` and removes ids
        let mut draft = AttemptDraft::from_shared(Arc::clone(&shared));
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-2");
        CodexPreSanitizer::rebuild("outbound-sess-rebuilt-99")
            .sanitize(&mut draft, &ctx)
            .unwrap();

        assert_eq!(
            draft.passthrough().prompt_cache_key.as_deref(),
            Some("outbound-sess-rebuilt-99")
        );
        let extra = &draft.passthrough().extra_fields;
        assert!(!extra.contains_key("conversation_id"));
        assert!(!extra.contains_key("session_id"));

        // Clean passthrough input with zero foreign state or identity fields preserves zero-clone COW!
        let mut clean_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-5.4",
            true,
        ));
        clean_req.items.push(FlatItem::user_text(0, "Clean prompt"));
        clean_req.after_parse();
        let mut clean_draft = AttemptDraft::from_shared(Arc::new(clean_req));
        CodexPreSanitizer::new()
            .sanitize(&mut clean_draft, &ctx)
            .unwrap();
        assert!(clean_draft.is_unmodified());
    }

    #[test]
    fn passthrough_strips_internal_session_control_keys_and_empty_rebuild_clears_raw_cache_key() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-5.4",
            true,
        ));
        req.items.push(FlatItem::user_text(0, "Hello"));
        req.passthrough.prompt_cache_key = Some("caller-raw-cache-key".to_owned());
        req.passthrough
            .extra_fields
            .insert("codex_session_mode".to_owned(), json!("passthrough"));
        req.passthrough
            .extra_fields
            .insert("session_mode".to_owned(), json!("passthrough"));
        req.passthrough
            .extra_fields
            .insert("outbound_session_id".to_owned(), json!("internal-sid"));
        req.after_parse();

        let shared = Arc::new(req);

        // 1. Passthrough mode keeps caller `prompt_cache_key` but strips internal control keys.
        let mut pt_draft = AttemptDraft::from_shared(Arc::clone(&shared));
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-1");
        CodexPreSanitizer::new()
            .sanitize(&mut pt_draft, &ctx)
            .unwrap();
        assert_eq!(
            pt_draft.passthrough().prompt_cache_key.as_deref(),
            Some("caller-raw-cache-key")
        );
        for key in ["codex_session_mode", "session_mode", "outbound_session_id"] {
            assert!(
                !pt_draft.passthrough().extra_fields.contains_key(key),
                "internal key {key} must not leak in passthrough mode"
            );
        }

        // 2. Rebuild / slot-switched mode with no derivable session anchor clears raw `prompt_cache_key`
        //    and removes `session_mode`.
        let mut rb_draft = AttemptDraft::from_shared(Arc::clone(&shared));
        CodexPreSanitizer::apply_rebuild_mode(&mut rb_draft, "   ");
        assert!(rb_draft.passthrough().prompt_cache_key.is_none());
        assert!(
            !rb_draft
                .passthrough()
                .extra_fields
                .contains_key("session_mode")
        );

        let mut sw_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-5.4",
            true,
        ));
        sw_req.items.push(FlatItem::user_text(0, "Switched"));
        sw_req.passthrough.prompt_cache_key = Some("caller-raw-cache-key".to_owned());
        sw_req.after_parse();
        let mut sw_draft = AttemptDraft::from_shared(Arc::new(sw_req));
        let mut empty_slot_ctx = SlotContext::new(TargetChannel::CodexOAuth, "");
        empty_slot_ctx.slot_switched = true;
        CodexPreSanitizer::new()
            .sanitize(&mut sw_draft, &empty_slot_ctx)
            .unwrap();
        assert!(sw_draft.passthrough().prompt_cache_key.is_none());
    }

    #[test]
    fn codex_sanitizer_shortens_overlong_call_ids_and_strips_rejected_options() {
        let long_id = format!("call_{}", "x".repeat(80));
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiChat,
            "gpt-5.4",
            true,
        ));
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: long_id.clone(),
                name: "read_file".to_owned(),
                args_json: r#"{"path":"README.md"}"#.to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: long_id.clone(),
                tool_name: Some("read_file".to_owned()),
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
        req.passthrough
            .extra_fields
            .insert("top_p".to_owned(), json!(0.9));
        req.passthrough
            .extra_fields
            .insert("temperature".to_owned(), json!(0.7));
        req.passthrough
            .extra_fields
            .insert("max_output_tokens".to_owned(), json!(1024));
        req.passthrough
            .extra_fields
            .insert("truncation".to_owned(), json!("disabled"));
        req.passthrough
            .extra_fields
            .insert("stop_sequences".to_owned(), json!([]));
        req.passthrough
            .extra_fields
            .insert("stream_options".to_owned(), json!({"include_usage": true}));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let slot_ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-slot-1");
        CodexPreSanitizer::new()
            .sanitize(&mut draft, &slot_ctx)
            .unwrap();

        let FlatBlock::ToolCall {
            call_id: raw_call, ..
        } = &draft.items()[0].block
        else {
            panic!("expected tool call");
        };
        let FlatBlock::ToolResult {
            call_id: raw_res, ..
        } = &draft.items()[1].block
        else {
            panic!("expected tool result");
        };
        let call_short = draft.id_map.to_upstream_tool_id(raw_call);
        let res_short = draft.id_map.to_upstream_tool_id(raw_res);
        assert!(call_short.len() <= 64);
        assert_eq!(call_short, res_short);
        assert_eq!(draft.id_map.to_client_tool_id(call_short), long_id.as_str());
        for banned in [
            "top_p",
            "temperature",
            "max_output_tokens",
            "truncation",
            "stop_sequences",
            "stream_options",
        ] {
            assert!(
                !draft.passthrough().extra_fields.contains_key(banned),
                "expected {banned} to be stripped"
            );
        }
    }
}
