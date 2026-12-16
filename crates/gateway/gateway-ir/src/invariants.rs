//! `NormalizedFlatRequest::after_parse(&mut self)` — enforces the 5 canonical IR invariants:
//!
//! 1. **KV-Cache prefix boundary**: strictly splits `Leading` vs `MidTurnContext` directives at
//!    the first `Assistant` item so mid-turn system/developer messages never hoist to the head.
//! 2. **Strong `ToolCall` / `ToolResult` pairing**: drops nameless calls, coerces `ToolResult`
//!    role to `User` (fixing Gemini `functionResponse` under `model`), fills missing IDs via
//!    per-`tool_name` FIFO (with global FIFO fallback), repairs orphan `ToolCall`s with synthetic
//!    `ToolResult`s and downgrades orphan `ToolResult`s to `Text`, and merges consecutive same-role
//!    segments into monotonic `turn_index` values.
//! 3. **Explicit trailing-turn semantics**: sets `semantics.last_is_turn` for OpenAI Chat/Responses
//!    vs Anthropic continuation prefill.
//! 4. **Illegal attribute & placeholder scrub**: removes Cherry Studio `"[undefined]"` placeholders
//!    (outside code fences and `<pasted_content>`) and strips `cache_control.scope == "global"`
//!    from all non-top-level-official blocks (`#3084`).
//! 5. **Read-only asset isolation**: marks `Media`, `SealedBlob`, `VendorSignature`, `InlineToolOp`,
//!    and `<pasted_content id="xxxx">` blocks as protected and syncs `RoutingFacts` flags.

use crate::model::{
    DirectiveOrigin, DirectivePos, FlatBlock, FlatItem, FlatMedia, FlatRole, NormalizedFlatRequest,
    OfficialHarnessKind,
};
use crate::protection::{FenceProtectionMode, transform_with_protection};
use std::borrow::Cow;
use std::collections::HashSet;

const UNDEFINED_PLACEHOLDER: &str = "[undefined]";
const SYNTHETIC_TOOL_RESULT_TEXT: &str = "[tool_result unavailable]";

impl NormalizedFlatRequest {
    /// Canonical post-parse normalization pass establishing all 5 `gateway-ir` invariants.
    /// Idempotent: calling `after_parse()` multiple times produces an identical IR state.
    pub fn after_parse(&mut self) {
        self.enforce_tool_pairing_and_turns();
        self.scrub_undefined_placeholders();
        self.enforce_directive_leading_vs_mid_turn_split();
        self.strip_illegal_global_cache_scope();
        self.enforce_protocol_semantics();
        self.lock_readonly_assets_and_sync_facts();
    }

    /// Invariant 2: Strong `ToolCall` / `ToolResult` pairing, role coercion, FIFO missing-ID
    /// backfill, orphan repair, split-call turn merging, and `AfterItem(idx)` index remapping.
    fn enforce_tool_pairing_and_turns(&mut self) {
        let has_any_tool_block = self.items.iter().any(|it| {
            matches!(
                it.block,
                FlatBlock::ToolCall { .. } | FlatBlock::ToolResult { .. }
            )
        });
        if !has_any_tool_block {
            self.recompute_turn_indices();
            return;
        }
        let old_items = std::mem::take(&mut self.items);
        let old_len = old_items.len();

        // Step 2a: Per-item role coercion, nameless call filtering, and empty `args_json` repair.
        let mut dropped_nameless_ids: HashSet<String> = HashSet::new();
        let mut staged: Vec<(usize, FlatItem)> = Vec::with_capacity(old_len);

        for (old_idx, mut item) in old_items.into_iter().enumerate() {
            match &mut item.block {
                FlatBlock::ToolCall {
                    call_id,
                    name,
                    args_json,
                    ..
                } => {
                    if name.trim().is_empty() {
                        if !call_id.trim().is_empty() {
                            dropped_nameless_ids.insert(call_id.clone());
                        }
                        continue;
                    }
                    item.role = FlatRole::Assistant;
                    if args_json.trim().is_empty() {
                        *args_json = "{}".to_owned();
                    }
                }
                FlatBlock::ToolResult { .. } => {
                    // Gemini `functionResponse` or mis-tagged tool outputs always belong to `User`.
                    item.role = FlatRole::User;
                }
                _ => {}
            }
            staged.push((old_idx, item));
        }

        // Step 2b: Pair Assistant `ToolCall` runs with the immediately following `User` run.
        let mut used_ids: HashSet<String> = staged
            .iter()
            .filter_map(|(_, it)| match &it.block {
                FlatBlock::ToolCall { call_id, .. } if !call_id.trim().is_empty() => {
                    Some(call_id.clone())
                }
                _ => None,
            })
            .collect();
        let mut auto_seq = 1usize;
        let mut next_auto_id = |used: &mut HashSet<String>| -> String {
            loop {
                let candidate = format!("call_auto_{auto_seq}");
                auto_seq += 1;
                if used.insert(candidate.clone()) {
                    return candidate;
                }
            }
        };

        // Maps each original index `old_idx` to the last emitted index in `repaired`.
        let mut old_to_new_last: Vec<Option<usize>> = vec![None; old_len];
        let mut repaired: Vec<FlatItem> = Vec::with_capacity(staged.len());

        // Active unconsumed tool calls from the immediately preceding `Assistant` segment:
        // `(call_id, tool_name, consumed)`.
        let mut pending_calls: Vec<(String, String, bool)> = Vec::new();
        let mut last_assistant_old_idx: Option<usize> = None;

        let mut cursor = 0usize;
        while cursor < staged.len() {
            let seg_role = staged[cursor].1.role;
            let seg_start = cursor;
            while cursor < staged.len() && staged[cursor].1.role == seg_role {
                cursor += 1;
            }
            let segment = &mut staged[seg_start..cursor];

            match seg_role {
                FlatRole::Assistant => {
                    // If a previous Assistant segment still had unclosed calls (e.g. empty User gap),
                    // flush synthetic results before starting another Assistant segment.
                    flush_unpaired_calls(
                        &mut pending_calls,
                        &mut repaired,
                        last_assistant_old_idx,
                        &mut old_to_new_last,
                    );

                    for (old_idx, item) in segment.iter_mut() {
                        if let FlatBlock::ToolCall { call_id, name, .. } = &mut item.block {
                            if call_id.trim().is_empty() {
                                *call_id = next_auto_id(&mut used_ids);
                            } else {
                                used_ids.insert(call_id.clone());
                            }
                            pending_calls.push((call_id.clone(), name.clone(), false));
                        }
                        let new_idx = repaired.len();
                        repaired.push(item.clone());
                        old_to_new_last[*old_idx] = Some(new_idx);
                        last_assistant_old_idx = Some(*old_idx);
                    }
                }
                FlatRole::User => {
                    // Partition into paired ToolResults (kept at the front of the User turn so
                    // Anthropic/OpenAI tool_result ordering is always valid) and regular User items,
                    // while converting orphan ToolResults to safe Text (+ Media attachments).
                    let mut paired_results: Vec<(usize, FlatItem)> = Vec::new();
                    let mut regular_items: Vec<(usize, FlatItem)> = Vec::new();

                    for (old_idx, item) in segment.iter_mut() {
                        let is_tool_result = matches!(item.block, FlatBlock::ToolResult { .. });
                        if !is_tool_result {
                            regular_items.push((*old_idx, item.clone()));
                            continue;
                        }

                        let FlatBlock::ToolResult {
                            ref mut call_id,
                            ref mut tool_name,
                            ref output_text,
                            ref attachments,
                            ..
                        } = item.block
                        else {
                            unreachable!()
                        };

                        if !call_id.trim().is_empty()
                            && dropped_nameless_ids.contains(call_id.as_str())
                        {
                            continue;
                        }

                        let matched_idx = if call_id.trim().is_empty() {
                            // Prefer FIFO match by `tool_name`, falling back to global FIFO.
                            let by_name = tool_name.as_deref().and_then(|tname| {
                                pending_calls
                                    .iter()
                                    .position(|(_, cname, used)| !*used && cname == tname)
                            });
                            by_name.or_else(|| pending_calls.iter().position(|(_, _, used)| !*used))
                        } else {
                            pending_calls
                                .iter()
                                .position(|(cid, _, used)| !*used && cid == call_id.as_str())
                        };

                        if let Some(pidx) = matched_idx {
                            let (ref cid, ref cname, ref mut consumed) = pending_calls[pidx];
                            *consumed = true;
                            if call_id.trim().is_empty() {
                                *call_id = cid.clone();
                            }
                            if tool_name.is_none() {
                                *tool_name = Some(cname.clone());
                            }
                            paired_results.push((*old_idx, item.clone()));
                        } else {
                            // Orphan `ToolResult`: downgrade to plain `Text` (+ preserved `Media`)
                            // so no downstream platform rejects an unpaired `tool_result`.
                            let label = tool_name
                                .as_deref()
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    (!call_id.trim().is_empty()).then_some(call_id.as_str())
                                })
                                .unwrap_or("tool");
                            let downgraded_text = if output_text.is_empty() {
                                format!("[tool_result ({label})]")
                            } else {
                                format!("[tool_result ({label})]: {output_text}")
                            };
                            let extra_media: Vec<FlatMedia> = attachments.clone();
                            let mut text_item = item.clone();
                            text_item.block = FlatBlock::text(downgraded_text);
                            regular_items.push((*old_idx, text_item));
                            for media in extra_media {
                                regular_items.push((
                                    *old_idx,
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
                        }
                    }

                    // Emit paired ToolResults first, then synthesize any missing ToolResults for
                    // still-unpaired calls from the preceding Assistant turn, then regular User items.
                    for (old_idx, pitem) in paired_results {
                        let new_idx = repaired.len();
                        repaired.push(pitem);
                        old_to_new_last[old_idx] = Some(new_idx);
                    }
                    flush_unpaired_calls(
                        &mut pending_calls,
                        &mut repaired,
                        last_assistant_old_idx,
                        &mut old_to_new_last,
                    );
                    for (old_idx, ritem) in regular_items {
                        let new_idx = repaired.len();
                        repaired.push(ritem);
                        old_to_new_last[old_idx] = Some(new_idx);
                    }
                }
            }
        }

        // If the entire conversation ended with an Assistant turn carrying unpaired ToolCalls,
        // synthesize closing ToolResults so the history is 100% tool-pair closed.
        flush_unpaired_calls(
            &mut pending_calls,
            &mut repaired,
            last_assistant_old_idx,
            &mut old_to_new_last,
        );

        self.items = repaired;
        self.remap_directive_positions(&old_to_new_last);
        self.recompute_turn_indices();
    }

    /// Invariant 4: Scrub Cherry Studio `"[undefined]"` placeholders (respecting code fences and
    /// `<pasted_content>`) and strip `cache_control.scope == "global"` on all blocks except
    /// leading `OfficialHarness(TopSystemBoilerplate)` (`#3084`).
    fn scrub_undefined_placeholders(&mut self) {
        let any_undefined = self
            .directives
            .iter()
            .any(|d| d.text.contains(UNDEFINED_PLACEHOLDER))
            || self.items.iter().any(|it| {
                !it.readonly_protected
                    && !it.block.has_readonly_asset()
                    && match &it.block {
                        FlatBlock::Text {
                            text,
                            signature: None,
                            ..
                        } => text.contains(UNDEFINED_PLACEHOLDER),
                        FlatBlock::ToolResult { output_text, .. } => {
                            output_text.contains(UNDEFINED_PLACEHOLDER)
                        }
                        _ => false,
                    }
            })
            || self.tools.iter().any(|t| {
                t.description
                    .as_deref()
                    .is_some_and(|d| d.contains(UNDEFINED_PLACEHOLDER))
            });
        if !any_undefined {
            return;
        }

        // 1. Directives: clean `"[undefined]"` placeholders.
        for dir in &mut self.directives {
            dir.text = scrub_undefined_protected(&dir.text).into_owned();
        }

        // 2. Items: clean `"[undefined]"` and drop pure-`"[undefined]"` text blocks, remapping `AfterItem`.
        let old_len = self.items.len();
        let mut old_to_new_last: Vec<Option<usize>> = vec![None; old_len];
        let mut kept: Vec<FlatItem> = Vec::with_capacity(old_len);

        for (old_idx, mut item) in std::mem::take(&mut self.items).into_iter().enumerate() {
            let mut drop_empty_dirty = false;
            if !item.readonly_protected && !item.block.has_readonly_asset() {
                match &mut item.block {
                    FlatBlock::Text {
                        text, signature, ..
                    } if signature.is_none() => {
                        let had_undefined = text.contains(UNDEFINED_PLACEHOLDER);
                        if had_undefined {
                            let cleaned = scrub_undefined_protected(text);
                            if cleaned.trim().is_empty() && !text.trim().is_empty() {
                                drop_empty_dirty = true;
                            } else if let Cow::Owned(updated) = cleaned {
                                *text = updated;
                            }
                        }
                    }
                    FlatBlock::ToolResult { output_text, .. } => {
                        if let Cow::Owned(updated) = scrub_undefined_protected(output_text) {
                            *output_text = updated;
                        }
                    }
                    _ => {}
                }
            }

            if !drop_empty_dirty {
                let new_idx = kept.len();
                kept.push(item);
                old_to_new_last[old_idx] = Some(new_idx);
            }
        }

        self.items = kept;
        self.remap_directive_positions(&old_to_new_last);
        self.recompute_turn_indices();

        // 3. Tools: clean `description`.
        for tool in &mut self.tools {
            if let Some(desc) = &mut tool.description {
                if let Cow::Owned(updated) = scrub_undefined_protected(desc) {
                    *desc = updated;
                }
            }
        }
    }

    /// Enforce `#3084`: strip `cache_control.scope == "global"` on all blocks except leading
    /// `OfficialHarness(TopSystemBoilerplate)` AFTER placeholder drops and directive position
    /// normalization have settled final `DirectivePos` and `DirectiveOrigin`.
    fn strip_illegal_global_cache_scope(&mut self) {
        for dir in &mut self.directives {
            let allow_global_scope = dir.position == DirectivePos::Leading
                && dir.origin
                    == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate);
            if !allow_global_scope {
                if let Some(cc) = &mut dir.cache_control {
                    cc.strip_global_scope();
                }
                if let Some(tc) = &mut dir.turn_controls {
                    if let Some(cc) = &mut tc.cache_control {
                        cc.strip_global_scope();
                    }
                }
            }
        }

        for item in &mut self.items {
            if item
                .cache_scope
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("global"))
            {
                item.cache_scope = None;
            }
        }

        for tool in &mut self.tools {
            if tool
                .cache_scope
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("global"))
            {
                tool.cache_scope = None;
            }
        }
    }

    /// Invariant 1: Split `Leading` vs `MidTurnContext` directives strictly around the first
    /// `Assistant` item so post-assistant instructions never mutate the cached prefix.
    fn enforce_directive_leading_vs_mid_turn_split(&mut self) {
        let first_assistant = self.first_assistant_index();
        let items_len = self.items.len();

        for dir in &mut self.directives {
            // Clamp any out-of-range `AfterItem(idx)` to the last valid item (or `Leading` if empty).
            if let DirectivePos::AfterItem(idx) = dir.position {
                if items_len == 0 {
                    dir.position = DirectivePos::Leading;
                } else if idx >= items_len {
                    dir.position = DirectivePos::AfterItem(items_len - 1);
                }
            }

            let is_official = matches!(dir.origin, DirectiveOrigin::OfficialHarness(_));

            match (dir.position, first_assistant) {
                // Placed at or after the first `Assistant` item -> MUST be `MidTurnContext`.
                (DirectivePos::AfterItem(idx), Some(first_asst)) if idx >= first_asst => {
                    if !is_official {
                        dir.origin = DirectiveOrigin::MidTurnContext;
                    }
                    // Also re-check `#3084`: mid-turn directives can never hold `"global"` scope.
                    if let Some(cc) = &mut dir.cache_control {
                        cc.strip_global_scope();
                    }
                    if let Some(tc) = &mut dir.turn_controls {
                        if let Some(cc) = &mut tc.cache_control {
                            cc.strip_global_scope();
                        }
                    }
                }
                // Placed before the first `Assistant` (or no `Assistant` exists yet):
                // non-official directives without explicit turn controls normalize to `Leading` + `CustomSystem`.
                (DirectivePos::AfterItem(_), _) => {
                    if !is_official {
                        let has_turn_ctrl = dir
                            .turn_controls
                            .as_ref()
                            .is_some_and(|tc| tc.has_any_control());
                        if !has_turn_ctrl {
                            dir.position = DirectivePos::Leading;
                        }
                        if dir.origin == DirectiveOrigin::MidTurnContext {
                            dir.origin = DirectiveOrigin::CustomSystem;
                        }
                    }
                }
                (DirectivePos::Leading, _) => {
                    if dir.origin == DirectiveOrigin::MidTurnContext {
                        dir.origin = DirectiveOrigin::CustomSystem;
                    }
                }
            }
        }
    }

    /// Invariant 3: Populate protocol-level trailing-turn and client-cache semantics.
    fn enforce_protocol_semantics(&mut self) {
        self.semantics.last_is_turn = self
            .facts
            .inbound_proto
            .trailing_assistant_is_completed_turn();

        let dir_cache = self.directives.iter().any(|d| d.cache_ttl().is_some());
        let item_cache = self.items.iter().any(|i| i.cache_ttl.is_some());
        let tool_cache = self.tools.iter().any(|t| t.cache_ttl.is_some());
        let root_cache = self
            .passthrough
            .extra_fields
            .get("cache_control")
            .is_some_and(serde_json::Value::is_object);
        self.semantics.has_client_cache_marks = self.semantics.has_client_cache_marks
            || dir_cache
            || item_cache
            || tool_cache
            || root_cache;
    }

    /// Invariant 5: Lock `readonly_protected` on non-text / signed / sealed / `<pasted_content>`
    /// items and synchronize `RoutingFacts` summary flags.
    fn lock_readonly_assets_and_sync_facts(&mut self) {
        let mut has_media = false;
        let mut has_remote_images = false;
        let mut has_tool_items = false;
        let mut has_sealed = false;

        for item in &mut self.items {
            if item.block.has_readonly_asset() {
                item.readonly_protected = true;
            }
            match &item.block {
                FlatBlock::Media(m) => {
                    has_media = true;
                    if m.kind == crate::model::MediaKind::Image && m.source.is_remote_http_url() {
                        has_remote_images = true;
                    }
                }
                FlatBlock::Thinking { sealed, .. } => {
                    if sealed.is_some() {
                        has_sealed = true;
                    }
                }
                FlatBlock::ToolCall { .. } => {
                    has_tool_items = true;
                }
                FlatBlock::ToolResult { attachments, .. } => {
                    has_tool_items = true;
                    if !attachments.is_empty() {
                        has_media = true;
                        if attachments.iter().any(|m| {
                            m.kind == crate::model::MediaKind::Image
                                && m.source.is_remote_http_url()
                        }) {
                            has_remote_images = true;
                        }
                    }
                }
                FlatBlock::Text { .. } | FlatBlock::InlineToolOp(_) => {}
            }
        }

        self.facts.has_media = self.facts.has_media || has_media;
        self.facts.has_remote_images = self.facts.has_remote_images || has_remote_images;
        self.facts.has_tools = self.facts.has_tools || !self.tools.is_empty() || has_tool_items;
        self.facts.has_sealed_context = self.facts.has_sealed_context || has_sealed;
    }

    fn recompute_turn_indices(&mut self) {
        let mut current_turn = 0u32;
        let mut prev_role: Option<FlatRole> = None;
        for item in &mut self.items {
            if let Some(prev) = prev_role {
                if prev != item.role {
                    current_turn += 1;
                }
            }
            item.turn_index = current_turn;
            prev_role = Some(item.role);
        }
    }

    fn remap_directive_positions(&mut self, old_to_new_last: &[Option<usize>]) {
        if old_to_new_last.is_empty() {
            for dir in &mut self.directives {
                if matches!(dir.position, DirectivePos::AfterItem(_)) {
                    dir.position = DirectivePos::Leading;
                }
            }
            return;
        }
        for dir in &mut self.directives {
            if let DirectivePos::AfterItem(old_idx) = dir.position {
                let capped = old_idx.min(old_to_new_last.len() - 1);
                // Walk backwards from `capped` to find the nearest surviving predecessor item.
                let mapped = (0..=capped).rev().find_map(|idx| old_to_new_last[idx]);
                dir.position = match mapped {
                    Some(new_idx) => DirectivePos::AfterItem(new_idx),
                    None => DirectivePos::Leading,
                };
            }
        }
    }
}

fn flush_unpaired_calls(
    pending_calls: &mut Vec<(String, String, bool)>,
    repaired: &mut Vec<FlatItem>,
    anchor_old_idx: Option<usize>,
    old_to_new_last: &mut [Option<usize>],
) {
    if pending_calls.is_empty() {
        return;
    }
    for (cid, cname, consumed) in pending_calls.drain(..) {
        if !consumed {
            let new_idx = repaired.len();
            repaired.push(FlatItem {
                turn_index: 0,
                role: FlatRole::User,
                block: FlatBlock::ToolResult {
                    call_id: cid,
                    tool_name: Some(cname),
                    output_text: SYNTHETIC_TOOL_RESULT_TEXT.to_owned(),
                    attachments: Vec::new(),
                    is_error: true,
                    loaded_tools: Vec::new(),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            });
            if let Some(old_i) = anchor_old_idx {
                if old_i < old_to_new_last.len() {
                    old_to_new_last[old_i] = Some(new_idx);
                }
            }
        }
    }
}

fn scrub_undefined_protected(text: &str) -> Cow<'_, str> {
    if !text.contains(UNDEFINED_PLACEHOLDER) {
        return Cow::Borrowed(text);
    }
    transform_with_protection(text, FenceProtectionMode::FencedAndInline, |segment| {
        if segment.contains(UNDEFINED_PLACEHOLDER) {
            Cow::Owned(segment.replace(UNDEFINED_PLACEHOLDER, ""))
        } else {
            Cow::Borrowed(segment)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        CacheControlMark, DirectiveRole, ReminderWrapper, SystemDirective, TurnControls,
    };
    use compact_str::CompactString;

    #[test]
    fn after_parse_preserves_global_scope_when_leading_placeholder_drops_and_strips_mid_turn_turn_controls_global()
     {
        let mut req = NormalizedFlatRequest {
            items: vec![
                FlatItem {
                    turn_index: 0,
                    role: FlatRole::User,
                    block: FlatBlock::Text {
                        text: " [undefined] ".to_owned(),
                        signature: None,
                        phase: None,
                    },
                    block_boundary: true,
                    cache_ttl: None,
                    cache_scope: Some(CompactString::const_new("global")),
                    is_system_context: false,
                    readonly_protected: false,
                },
                FlatItem {
                    turn_index: 1,
                    role: FlatRole::User,
                    block: FlatBlock::Text {
                        text: "Hello".to_owned(),
                        signature: None,
                        phase: None,
                    },
                    block_boundary: true,
                    cache_ttl: None,
                    cache_scope: None,
                    is_system_context: false,
                    readonly_protected: false,
                },
                FlatItem {
                    turn_index: 2,
                    role: FlatRole::Assistant,
                    block: FlatBlock::Text {
                        text: "Hi there".to_owned(),
                        signature: None,
                        phase: None,
                    },
                    block_boundary: true,
                    cache_ttl: None,
                    cache_scope: None,
                    is_system_context: false,
                    readonly_protected: false,
                },
            ],
            directives: vec![
                SystemDirective {
                    origin: DirectiveOrigin::OfficialHarness(
                        OfficialHarnessKind::TopSystemBoilerplate,
                    ),
                    role_hint: DirectiveRole::System,
                    position: DirectivePos::AfterItem(0),
                    wrapper: ReminderWrapper::Plain,
                    text: "You are Claude Code, Anthropic's official CLI for Claude.".to_owned(),
                    cache_control: Some(CacheControlMark::global_one_hour()),
                    turn_controls: None,
                },
                SystemDirective {
                    origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
                    role_hint: DirectiveRole::System,
                    position: DirectivePos::AfterItem(2),
                    wrapper: ReminderWrapper::Plain,
                    text: "# Environment".to_owned(),
                    cache_control: None,
                    turn_controls: Some(TurnControls {
                        output_config: None,
                        clear_at: None,
                        cache_control: Some(CacheControlMark::global_one_hour()),
                    }),
                },
            ],
            ..NormalizedFlatRequest::default()
        };

        req.after_parse();

        // Pure `"[undefined]"` item 0 was dropped, remapping `AfterItem(0)` -> `Leading`,
        // so the official `TopSystemBoilerplate` directive retains `scope: "global"`.
        assert_eq!(req.directives[0].position, DirectivePos::Leading);
        assert_eq!(
            req.directives[0]
                .cache_control
                .as_ref()
                .and_then(|c| c.scope.as_deref()),
            Some("global")
        );

        // Mid-turn directive's `turn_controls.cache_control` must have `"global"` stripped (#3084),
        // while preserving its `1h` TTL.
        let mid_tc_cc = req.directives[1]
            .turn_controls
            .as_ref()
            .and_then(|tc| tc.cache_control.as_ref())
            .expect("turn_controls.cache_control preserved");
        assert_eq!(mid_tc_cc.scope, None);
        assert_eq!(mid_tc_cc.ttl, Some(crate::model::CacheTtl::OneHour));
    }
}
