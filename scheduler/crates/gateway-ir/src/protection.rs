//! Single-pass, non-recursive code-fence and `<pasted_content id="...">` span protector.
//!
//! Shared SSOT engine backing both `NormalizedFlatRequest::after_parse` (Invariant 4 & 5)
//! and `FlatTextVisitor` so code blocks and pasted user blobs are never corrupted or
//! recursively expanded.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

const PLACEHOLDER_PREFIX: &str = "__GWIR_PROT_";
const PLACEHOLDER_SUFFIX: &str = "__";

/// Controls which Markdown code constructs are shielded during text transformation.
/// Note: `<pasted_content id="...">...</pasted_content>` is **always** shielded regardless of mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum FenceProtectionMode {
    /// Shield only `<pasted_content id="...">` blocks.
    None,
    /// Shield triple-or-longer fenced code blocks (```` ```...``` ````) + `<pasted_content>`.
    FencedOnly,
    /// Shield both fenced code blocks and single-line inline backticks (`` `...` ``) + `<pasted_content>`.
    #[default]
    FencedAndInline,
}

#[derive(Debug)]
pub struct ProtectedText {
    pub masked: String,
    placeholders: HashMap<usize, String>,
}

impl ProtectedText {
    pub fn has_placeholders(&self) -> bool {
        !self.placeholders.is_empty()
    }

    /// Single-pass linear restoration. Never rescans restored span contents, preventing
    /// recursive expansion bombs even when code blocks contain placeholder-like literals.
    pub fn restore(&self, transformed: &str) -> String {
        if self.placeholders.is_empty() {
            return transformed.to_owned();
        }
        let mut out = String::with_capacity(transformed.len());
        let mut cursor = 0usize;
        while let Some(rel) = transformed[cursor..].find(PLACEHOLDER_PREFIX) {
            let marker_start = cursor + rel;
            out.push_str(&transformed[cursor..marker_start]);
            let num_start = marker_start + PLACEHOLDER_PREFIX.len();
            let rest = &transformed[num_start..];
            let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digit_len > 0 && rest[digit_len..].starts_with(PLACEHOLDER_SUFFIX) {
                let marker_end = num_start + digit_len + PLACEHOLDER_SUFFIX.len();
                if let Ok(idx) = rest[..digit_len].parse::<usize>() {
                    if let Some(original) = self.placeholders.get(&idx) {
                        out.push_str(original);
                        cursor = marker_end;
                        continue;
                    }
                }
            }
            // Literal collision or untouched pre-existing text: emit prefix and advance safely.
            out.push_str(PLACEHOLDER_PREFIX);
            cursor = num_start;
        }
        out.push_str(&transformed[cursor..]);
        out
    }
}

/// Applies `transform` to `text` while shielding `<pasted_content id="...">` and code fences
/// according to `mode`. Returns `Cow::Borrowed(text)` with zero allocation on the restore path
/// if `transform` produces no changes.
pub fn transform_with_protection<F>(
    text: &str,
    mode: FenceProtectionMode,
    mut transform: F,
) -> Cow<'_, str>
where
    F: FnMut(&str) -> Cow<'_, str>,
{
    if text.is_empty() {
        return Cow::Borrowed(text);
    }

    let needs_scan = (mode != FenceProtectionMode::None && text.contains('`'))
        || text.contains("<pasted_content");

    if !needs_scan {
        let out = transform(text);
        return if out.as_ref() == text {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(out.into_owned())
        };
    }

    let protected = shield_protected_spans(text, mode);
    if !protected.has_placeholders() {
        let out = transform(text);
        return if out.as_ref() == text {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(out.into_owned())
        };
    }

    let transformed = transform(&protected.masked);
    if transformed.as_ref() == protected.masked {
        return Cow::Borrowed(text);
    }
    let restored = protected.restore(&transformed);
    if restored == text {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(restored)
    }
}

/// Single-pass scanner extracting protected byte ranges without regex backtracking.
pub fn shield_protected_spans(text: &str, mode: FenceProtectionMode) -> ProtectedText {
    let spans = find_protected_byte_ranges(text, mode);
    if spans.is_empty() {
        return ProtectedText {
            masked: text.to_owned(),
            placeholders: HashMap::new(),
        };
    }

    let reserved = collect_existing_placeholder_ids(text);
    let mut placeholders = HashMap::with_capacity(spans.len());
    let mut masked = String::with_capacity(text.len());
    let mut last_end = 0usize;
    let mut next_id = 0usize;

    for (start, end) in spans {
        masked.push_str(&text[last_end..start]);
        while reserved.contains(&next_id) {
            next_id += 1;
        }
        let id = next_id;
        next_id += 1;
        placeholders.insert(id, text[start..end].to_owned());
        masked.push_str(PLACEHOLDER_PREFIX);
        masked.push_str(&id.to_string());
        masked.push_str(PLACEHOLDER_SUFFIX);
        last_end = end;
    }
    masked.push_str(&text[last_end..]);

    ProtectedText {
        masked,
        placeholders,
    }
}

fn collect_existing_placeholder_ids(text: &str) -> HashSet<usize> {
    let mut set = HashSet::new();
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find(PLACEHOLDER_PREFIX) {
        let num_start = cursor + rel + PLACEHOLDER_PREFIX.len();
        let rest = &text[num_start..];
        let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digit_len > 0 && rest[digit_len..].starts_with(PLACEHOLDER_SUFFIX) {
            if let Ok(id) = rest[..digit_len].parse::<usize>() {
                set.insert(id);
            }
            cursor = num_start + digit_len + PLACEHOLDER_SUFFIX.len();
        } else {
            cursor = num_start;
        }
    }
    set
}

fn find_protected_byte_ranges(text: &str, mode: FenceProtectionMode) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut ranges = Vec::new();
    let mut i = 0usize;

    while i < len {
        // 1. Always protect paired `<pasted_content id="<hex>">...</pasted_content...>`.
        if bytes[i] == b'<' && text[i..].starts_with("<pasted_content") {
            if let Some(end) = match_pasted_content_span(text, i) {
                ranges.push((i, end));
                i = end;
                continue;
            }
        }

        // 2. Protect fenced or inline backtick code spans according to `mode`.
        if mode != FenceProtectionMode::None && bytes[i] == b'`' {
            let mut tick_count = 0usize;
            while i + tick_count < len && bytes[i + tick_count] == b'`' {
                tick_count += 1;
            }
            if tick_count >= 3 {
                let line_end = find_line_content_end(bytes, i + tick_count);
                if bytes[i + tick_count..line_end].contains(&b'`') {
                    // CommonMark backtick fence info strings cannot contain backticks;
                    // pair same-line multi-backtick code spans (e.g. ```` ```code``` ````).
                    if let Some(end) = find_closing_inline_ticks(bytes, i + tick_count, tick_count)
                    {
                        ranges.push((i, end));
                        i = end;
                        continue;
                    }
                    i += tick_count;
                    continue;
                }
                let next_line = skip_line_break(bytes, line_end);
                if let Some(end) = find_closing_fence(bytes, next_line, tick_count) {
                    ranges.push((i, end));
                    i = end;
                    continue;
                }
                if is_fence_line_start(bytes, i) {
                    ranges.push((i, len));
                    i = len;
                    continue;
                }
                i += tick_count;
                continue;
            } else if mode == FenceProtectionMode::FencedAndInline {
                // Inline code span: must close with an exact `tick_count` run on the SAME line.
                if let Some(end) = find_closing_inline_ticks(bytes, i + tick_count, tick_count) {
                    ranges.push((i, end));
                    i = end;
                    continue;
                }
                i += tick_count;
                continue;
            } else {
                i += tick_count;
                continue;
            }
        }

        i += 1;
    }

    ranges
}

fn is_fence_line_start(bytes: &[u8], idx: usize) -> bool {
    let mut p = idx;
    while p > 0 {
        match bytes[p - 1] {
            b'\n' => return true,
            b' ' | b'\t' => p -= 1,
            _ => return false,
        }
    }
    true
}

fn find_line_content_end(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && bytes[pos] != b'\n' && bytes[pos] != b'\r' {
        pos += 1;
    }
    pos
}

fn skip_line_break(bytes: &[u8], pos: usize) -> usize {
    if pos < bytes.len() && bytes[pos] == b'\r' {
        if pos + 1 < bytes.len() && bytes[pos + 1] == b'\n' {
            pos + 2
        } else {
            pos + 1
        }
    } else if pos < bytes.len() && bytes[pos] == b'\n' {
        pos + 1
    } else {
        pos
    }
}

fn find_closing_fence(bytes: &[u8], mut line_start: usize, min_ticks: usize) -> Option<usize> {
    let len = bytes.len();
    while line_start < len {
        let line_end = find_line_content_end(bytes, line_start);
        let mut p = line_start;
        while p < line_end && matches!(bytes[p], b' ' | b'\t') {
            p += 1;
        }
        let mut run = 0usize;
        while p + run < line_end && bytes[p + run] == b'`' {
            run += 1;
        }
        if run >= min_ticks
            && bytes[p + run..line_end]
                .iter()
                .all(|b| matches!(b, b' ' | b'\t'))
        {
            return Some(p + run);
        }
        line_start = skip_line_break(bytes, line_end);
    }
    None
}

fn find_closing_inline_ticks(bytes: &[u8], mut pos: usize, exact_ticks: usize) -> Option<usize> {
    let len = bytes.len();
    let content_start = pos;
    while pos < len {
        match bytes[pos] {
            b'\n' | b'\r' => return None,
            b'`' => {
                let mut run = 0usize;
                while pos + run < len && bytes[pos + run] == b'`' {
                    run += 1;
                }
                if run == exact_ticks && pos > content_start {
                    return Some(pos + run);
                }
                pos += run;
            }
            _ => pos += 1,
        }
    }
    None
}

fn parse_pasted_open_tag(s: &str) -> Option<(usize, &str)> {
    let after_tag = s.strip_prefix("<pasted_content")?;
    let ws_trimmed = after_tag.trim_start_matches([' ', '\t']);
    if ws_trimmed.len() == after_tag.len() {
        return None;
    }
    let after_id_attr = ws_trimmed.strip_prefix("id=\"")?;
    let hex_len = after_id_attr
        .bytes()
        .take_while(|b| b.is_ascii_hexdigit())
        .count();
    if !(4..=32).contains(&hex_len) {
        return None;
    }
    let hex_id = &after_id_attr[..hex_len];
    let after_quote = after_id_attr[hex_len..]
        .strip_prefix('"')?
        .trim_start_matches([' ', '\t']);
    let rest = after_quote.strip_prefix('>')?;
    Some((s.len() - rest.len(), hex_id))
}

fn parse_pasted_close_tag(s: &str) -> Option<(usize, Option<&str>)> {
    let after_tag = s.strip_prefix("</pasted_content")?;
    let ws_trimmed = after_tag.trim_start_matches([' ', '\t']);
    if let Some(rest) = ws_trimmed.strip_prefix('>') {
        return Some((s.len() - rest.len(), None));
    }
    if ws_trimmed.len() == after_tag.len() {
        return None;
    }
    let after_id_attr = ws_trimmed.strip_prefix("id=\"")?;
    let hex_len = after_id_attr
        .bytes()
        .take_while(|b| b.is_ascii_hexdigit())
        .count();
    if !(4..=32).contains(&hex_len) {
        return None;
    }
    let hex_id = &after_id_attr[..hex_len];
    let after_quote = after_id_attr[hex_len..]
        .strip_prefix('"')?
        .trim_start_matches([' ', '\t']);
    let rest = after_quote.strip_prefix('>')?;
    Some((s.len() - rest.len(), Some(hex_id)))
}

fn match_pasted_content_span(text: &str, start: usize) -> Option<usize> {
    let (open_len, outer_id) = parse_pasted_open_tag(&text[start..])?;
    let body = &text[start + open_len..];
    let mut stack: Vec<&str> = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = body[cursor..].find('<') {
        let idx = cursor + rel;
        let tail = &body[idx..];
        if let Some((nested_open_len, inner_id)) = parse_pasted_open_tag(tail) {
            stack.push(inner_id);
            cursor = idx + nested_open_len;
            continue;
        }
        if let Some((close_len, close_id)) = parse_pasted_close_tag(tail) {
            match close_id {
                Some(cid) => {
                    if stack
                        .last()
                        .is_some_and(|top| top.eq_ignore_ascii_case(cid))
                    {
                        stack.pop();
                        cursor = idx + close_len;
                        continue;
                    }
                    if cid.eq_ignore_ascii_case(outer_id) {
                        return Some(start + open_len + idx + close_len);
                    }
                    if let Some(pos) = stack.iter().rposition(|s| s.eq_ignore_ascii_case(cid)) {
                        stack.truncate(pos);
                    }
                    cursor = idx + close_len;
                    continue;
                }
                None => {
                    if !stack.is_empty() {
                        stack.pop();
                        cursor = idx + close_len;
                        continue;
                    }
                    return Some(start + open_len + idx + close_len);
                }
            }
        }
        cursor = idx + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_fence_ignores_midline_triple_backticks_and_transforms_after_close() {
        let src = "Before Claude\n```rust\nlet a = \"```Claude\";\nlet b = \"```\";\n// Claude inside fence\n```\nAfter Claude";
        let out = transform_with_protection(src, FenceProtectionMode::FencedAndInline, |seg| {
            Cow::Owned(seg.replace("Claude", "Assistant"))
        });
        assert_eq!(
            out.as_ref(),
            "Before Assistant\n```rust\nlet a = \"```Claude\";\nlet b = \"```\";\n// Claude inside fence\n```\nAfter Assistant"
        );
    }

    #[test]
    fn inline_triple_backtick_span_and_stray_midline_backticks_do_not_swallow_following_lines() {
        let src = "Inline ```Claude``` vs Claude\nNote: write ``` at line start\nTail Claude";
        let out = transform_with_protection(src, FenceProtectionMode::FencedAndInline, |seg| {
            Cow::Owned(seg.replace("Claude", "Assistant"))
        });
        assert_eq!(
            out.as_ref(),
            "Inline ```Claude``` vs Assistant\nNote: write ``` at line start\nTail Assistant"
        );
    }

    #[test]
    fn pasted_content_handles_case_insensitive_hex_ids_and_nested_bare_close() {
        let src = "Head Claude <pasted_content id=\"ABCD1234\">keep Claude <pasted_content id=\"ef01\">inner Claude</pasted_content> still pasted Claude</pasted_content id=\"abcd1234\"> Tail Claude";
        let out = transform_with_protection(src, FenceProtectionMode::None, |seg| {
            Cow::Owned(seg.replace("Claude", "Assistant"))
        });
        assert_eq!(
            out.as_ref(),
            "Head Assistant <pasted_content id=\"ABCD1234\">keep Claude <pasted_content id=\"ef01\">inner Claude</pasted_content> still pasted Claude</pasted_content id=\"abcd1234\"> Tail Assistant"
        );

        let bare_outer = "Head Claude <pasted_content id=\"A1B2\">first Claude <pasted_content id=\"c3d4\">nested Claude</pasted_content> second Claude</pasted_content> Tail Claude";
        let out_bare = transform_with_protection(bare_outer, FenceProtectionMode::None, |seg| {
            Cow::Owned(seg.replace("Claude", "Assistant"))
        });
        assert_eq!(
            out_bare.as_ref(),
            "Head Assistant <pasted_content id=\"A1B2\">first Claude <pasted_content id=\"c3d4\">nested Claude</pasted_content> second Claude</pasted_content> Tail Assistant"
        );
    }
}
