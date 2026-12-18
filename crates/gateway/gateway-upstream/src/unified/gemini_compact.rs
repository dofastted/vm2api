//! Leaf helpers for CRAGGemini `/compact` overflow detection and UTF-8-safe draft trimming.

use gateway_ir::{AttemptDraft, DirectivePos, FlatBlock, FlatItem};
use gateway_proto::wire::error_localize::is_context_length_exceeded_message;

pub(super) fn is_gemini_compact_overflow_retryable(err_text: &str) -> bool {
    if is_context_length_exceeded_message(err_text) {
        return true;
    }
    let lower = err_text.to_ascii_lowercase();
    lower.contains("reduce the size of the prompt or conversation history")
        || lower.contains("exceeds acp oom safety limit")
        || lower.contains("exceeds acp single-part limit")
}

fn compact_floor_utf8(s: &str, idx: usize) -> usize {
    let mut end = idx.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn compact_ceil_utf8(s: &str, idx: usize) -> usize {
    let mut start = idx.min(s.len());
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    start
}

fn compact_truncate_utf8_keep_head_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes == 0 {
        return String::new();
    }
    let worst_marker = format!(
        "\n[... omitted {} bytes during gateway compaction retry ...]\n",
        text.len()
    );
    if max_bytes <= worst_marker.len() {
        return text[..compact_floor_utf8(text, max_bytes)].to_owned();
    }
    let budget = max_bytes - worst_marker.len();
    let head_budget = (budget * 2) / 5;
    let tail_budget = budget - head_budget;
    let head_end = compact_floor_utf8(text, head_budget);
    let tail_start = compact_ceil_utf8(text, text.len().saturating_sub(tail_budget)).max(head_end);
    let omitted = tail_start.saturating_sub(head_end);
    let marker = format!("\n[... omitted {omitted} bytes during gateway compaction retry ...]\n");
    let mut out = String::with_capacity(head_end + marker.len() + (text.len() - tail_start));
    out.push_str(&text[..head_end]);
    out.push_str(&marker);
    out.push_str(&text[tail_start..]);
    out
}

pub(super) fn measure_flat_draft_text_bytes(draft: &AttemptDraft) -> usize {
    let mut total = 0usize;
    for dir in draft.directives() {
        total += dir.text.len();
    }
    for item in draft.items() {
        match &item.block {
            FlatBlock::Text { text, .. } => total += text.len(),
            FlatBlock::ToolResult { output_text, .. } => total += output_text.len(),
            FlatBlock::ToolCall { args_json, .. } => total += args_json.len(),
            _ => {}
        }
    }
    total
}

/// Progressively shrink a `/compact` `AttemptDraft` before retrying on the same CRAGGemini slot
/// after an upstream 400/413 context-overflow error. Preserves the opening user goal (item 0) and
/// trailing compact instruction while dropping older middle history and truncating oversized texts
/// on valid UTF-8 boundaries. Returns `true` iff total draft text bytes strictly decreased.
pub(super) fn trim_compact_flat_draft(draft: &mut AttemptDraft, pass: u8) -> bool {
    let before = measure_flat_draft_text_bytes(draft);
    let (sys_cap, keep_tail_items, per_item_cap) = match pass {
        1 => (4_096usize, 8usize, 24_000usize),
        _ => (2_048usize, 4usize, 8_000usize),
    };

    // 1. Shed non-leading mid-turn reminders & cap leading system directives
    {
        let dirs = draft.directives_mut();
        dirs.retain(|d| matches!(d.position, DirectivePos::Leading));
        for d in dirs.iter_mut() {
            if d.text.len() > sys_cap {
                d.text = compact_truncate_utf8_keep_head_tail(&d.text, sys_cap);
            }
        }
        if pass >= 2 && dirs.len() > 1 {
            dirs.truncate(1);
        }
    }

    // 2. Drop older middle items (keeping opening item 0 + trailing `keep_tail_items`),
    //    inserting a compact omission marker so the summarizer knows middle turns were elided.
    {
        let items = draft.items_mut();
        let min_keep = 1 + keep_tail_items;
        if items.len() > min_keep {
            let tail_start = items.len() - keep_tail_items;
            let dropped = tail_start.saturating_sub(1);
            let mut next = Vec::with_capacity(min_keep + 1);
            next.push(items[0].clone());
            next.push(FlatItem::user_text(
                items[0].turn_index.saturating_add(1),
                format!(
                    "[... {dropped} older middle conversation items omitted during compaction retry ...]"
                ),
            ));
            next.extend_from_slice(&items[tail_start..]);
            *items = next;
        }
        // 3. Truncate oversized individual item texts / tool outputs on valid UTF-8 boundaries
        for item in items.iter_mut() {
            match &mut item.block {
                FlatBlock::Text { text, .. } if text.len() > per_item_cap => {
                    *text = compact_truncate_utf8_keep_head_tail(text, per_item_cap);
                }
                FlatBlock::ToolResult { output_text, .. } if output_text.len() > per_item_cap => {
                    *output_text = compact_truncate_utf8_keep_head_tail(output_text, per_item_cap);
                }
                FlatBlock::ToolCall { args_json, .. } if args_json.len() > per_item_cap => {
                    *args_json = "{}".to_owned();
                }
                _ => {}
            }
        }
    }

    let after = measure_flat_draft_text_bytes(draft);
    after < before
}
