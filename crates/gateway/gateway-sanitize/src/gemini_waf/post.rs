use super::agy_strip::{apply_staged_items_with_remap, retain_items_with_remap};
use super::config::GeminiWafConfig;
use super::waf_v2::RE_COMPETITOR_TOOL_NAME_TOKEN;
use gateway_ir::{
    AttemptDraft, FlatBlock, FlatItem, FlatRole, SealedBlob, SlotContext, ToolChoice, VendorProto,
};
use serde_json::Value;
use std::collections::HashSet;

pub(super) fn apply_post_processing_with_config(
    draft: &mut AttemptDraft,
    cfg: &GeminiWafConfig,
    max_wire_tool_len: usize,
) {
    if draft.directives().iter().any(|d| {
        d.text.trim().is_empty()
            && d.turn_controls
                .as_ref()
                .is_none_or(|tc| !tc.has_any_control())
    }) {
        draft.retain_directives_mut(|d| {
            !d.text.trim().is_empty()
                || d.turn_controls
                    .as_ref()
                    .is_some_and(|tc| tc.has_any_control())
        });
    }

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

    hoist_thinking_blocks_first(draft);

    // Do not rename `toolSummary` outbound; CRAGGemini strips/recovers it natively.
    register_gemini_wire_tool_names(draft, max_wire_tool_len, cfg.tool_name_rewrite);
}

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

    // Reserve existing and valid 3-segment MCP names first so bare tools cannot steal explicit `mcp__ext__*` slots.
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

pub(super) fn strip_gemini_thought_signatures(draft: &mut AttemptDraft) {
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

pub(super) fn purify_gemini_session_for_slot(draft: &mut AttemptDraft, ctx: &SlotContext) {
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
