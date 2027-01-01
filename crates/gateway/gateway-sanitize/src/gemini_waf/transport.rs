use super::agy_strip::apply_staged_items_with_remap;
use super::config::{DataUrlMode, MAX_TEXT_DATA_URL_ATTACHED_BYTES, MAX_TEXT_DATA_URL_ATTACHMENTS};
use super::waf_v2::{contains_ascii_ci, scrub_schema_descriptions};
use compact_str::CompactString;
use gateway_ir::{AttemptDraft, FlatBlock, FlatItem, FlatMedia, FlatRole, MediaKind, MediaSource};
use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

pub(super) fn apply_transport_hygiene_and_data_urls_with_mode(
    draft: &mut AttemptDraft,
    min_b64_len: usize,
    data_url_mode: DataUrlMode,
) {
    let mut dir_edits: Vec<(usize, String)> = Vec::new();
    for (idx, dir) in draft.directives().iter().enumerate() {
        let cleaned = strip_ansi_and_illegal_controls(&dir.text);
        let folded = match data_url_mode {
            DataUrlMode::Keep => cleaned,
            DataUrlMode::Attach | DataUrlMode::Omit => {
                Cow::Owned(fold_all_large_data_urls(&cleaned, min_b64_len).into_owned())
            }
        };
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
                ..
            } => {
                let hygienic = strip_ansi_and_illegal_controls(text);
                if data_url_mode == DataUrlMode::Keep {
                    if hygienic != *text {
                        any_item_changed = true;
                        let mut updated_item = item.clone();
                        updated_item.block = FlatBlock::text(hygienic.into_owned());
                        staged_items.push((old_idx, updated_item));
                    } else {
                        staged_items.push((old_idx, item.clone()));
                    }
                } else if item.role == FlatRole::User && data_url_mode == DataUrlMode::Attach {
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
                let folded = match data_url_mode {
                    DataUrlMode::Keep => hygienic,
                    DataUrlMode::Attach | DataUrlMode::Omit => {
                        Cow::Owned(fold_all_large_data_urls(&hygienic, min_b64_len).into_owned())
                    }
                };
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

pub(super) fn strip_ansi_and_illegal_controls(text: &str) -> Cow<'_, str> {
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

fn validate_and_canonicalize_image_base64(mime: &str, raw_b64: &str) -> Option<String> {
    if !matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/heic" | "image/heif"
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
        "image/heic" | "image/heif" => {
            decoded_len >= 12
                && &head[4..8] == b"ftyp"
                && matches!(
                    &head[8..12],
                    b"heic"
                        | b"heix"
                        | b"hevc"
                        | b"hevx"
                        | b"mif1"
                        | b"msf1"
                        | b"heif"
                        | b"heim"
                        | b"heis"
                        | b"hevm"
                        | b"hevs"
                )
        }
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

pub(super) fn fold_all_large_data_urls(text: &str, min_b64_len: usize) -> Cow<'_, str> {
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
                    context: None,
                    citations: None,
                    video_metadata: None,
                    media_resolution: None,
                    media_options: None,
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

#[cfg(test)]
mod heic_magic_tests {
    use super::validate_and_canonicalize_image_base64;

    #[test]
    fn validates_heic_and_heif_ftyp_magic_and_rejects_spoofed_bytes() {
        // Minimal valid ISO BMFF `ftyp` headers (`heic` and `mif1`).
        let heic_b64 = "AAAAGGZ0eXBoZWljAAAAAAAAAAAA"; // \x00\x00\x00\x18ftypheic\x00...
        let heif_b64 = "AAAAGGZ0eXBtaWYxAAAAAAAAAAAA"; // \x00\x00\x00\x18ftypmif1\x00...
        let bogus_b64 = "bm90LWEtaGVpYy1maWxlLWF0LWFsbA=="; // "not-a-heic-file-at-all"

        assert!(validate_and_canonicalize_image_base64("image/heic", heic_b64).is_some());
        assert!(validate_and_canonicalize_image_base64("image/heif", heif_b64).is_some());
        assert!(validate_and_canonicalize_image_base64("image/heic", bogus_b64).is_none());
        assert!(validate_and_canonicalize_image_base64("image/heif", bogus_b64).is_none());
    }
}
