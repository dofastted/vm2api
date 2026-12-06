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
                // Fenced code block: scan until a closing run of at least `tick_count` backticks
                // (or end-of-text for unclosed trailing fenced blocks).
                let end = find_closing_fence(bytes, i + tick_count, tick_count);
                ranges.push((i, end));
                i = end;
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

fn find_closing_fence(bytes: &[u8], mut pos: usize, min_ticks: usize) -> usize {
    let len = bytes.len();
    while pos < len {
        if bytes[pos] == b'`' {
            let mut run = 0usize;
            while pos + run < len && bytes[pos + run] == b'`' {
                run += 1;
            }
            if run >= min_ticks {
                return pos + run;
            }
            pos += run;
        } else {
            pos += 1;
        }
    }
    len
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

fn match_pasted_content_span(text: &str, start: usize) -> Option<usize> {
    let rest = &text[start..];
    let after_tag = rest.strip_prefix("<pasted_content")?;
    // Require whitespace + `id="<4..32 hex>"` + `>`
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
    let after_hex = &after_id_attr[hex_len..];
    let after_quote = after_hex.strip_prefix('"')?.trim_start_matches([' ', '\t']);
    let body_and_beyond = after_quote.strip_prefix('>')?;
    let open_len = rest.len() - body_and_beyond.len();

    let paired_close = format!("</pasted_content id=\"{hex_id}\">");
    if let Some(rel_close) = body_and_beyond.find(&paired_close) {
        return Some(start + open_len + rel_close + paired_close.len());
    }
    let bare_close = "</pasted_content>";
    if let Some(rel_close) = body_and_beyond.find(bare_close) {
        return Some(start + open_len + rel_close + bare_close.len());
    }
    None
}
