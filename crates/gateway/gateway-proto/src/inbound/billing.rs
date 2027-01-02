use super::candidates::candidate_first_user_texts;
use super::{
    BillingHeaderVerdict, contains_ignore_ascii_case, extract_system_block_texts,
    starts_with_ignore_ascii_case,
};
use crate::crypto_util::{Xxh64Hasher, hex_encode_lower, sha256, xxh64};
use compact_str::CompactString;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

pub const FINGERPRINT_SALT: &str = "59cf53e54c78";
pub const CCH_PLACEHOLDER: &str = "00000";
pub const CCH_XXH64_SEED: u64 = 0x4d65_9218_e32a_3268;

static BILLING_VER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bcc_version=([^;\s]*)").unwrap());
static BILLING_VER_PARSE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d+\.\d+\.\d+)(?:\.([0-9a-f]{3}))?$").unwrap());
pub(super) static BILLING_EP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bcc_entrypoint=([^;\s]*)").unwrap());
static BILLING_EP_VALID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z0-9_-]+$").unwrap());
pub(super) static BILLING_CCH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bcch=([^;\s]*)").unwrap());
pub(super) static BILLING_SUBAGENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[\s:;])cc_is_subagent=true\s*(?:;|$)").unwrap());
static HEX5_LOWER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{5}$").unwrap());

const CCH_VERIFY_CACHE_MAX: usize = 512;

type CchVerifyCacheMap = std::collections::HashMap<(u64, u64, usize, [u8; 5]), bool>;

static CCH_VERIFY_CACHE: LazyLock<Mutex<CchVerifyCacheMap>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::with_capacity(128)));

#[inline]
pub(super) fn starts_with_billing_header(text: &str) -> bool {
    starts_with_ignore_ascii_case(text, "x-anthropic-billing-header:")
}

static BILLING_HEADER_FIRST_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(\s*x-anthropic-billing-header:)([^\r\n]*)").unwrap());
static BILLING_LINE_CCH_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s*cch=[^;\s]*;?").unwrap());

pub fn compute_fingerprint_from_text_utf16(text: &str, semver: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut chars = String::with_capacity(6);
    for idx in [4usize, 7, 20] {
        if idx < units.len() {
            let decoded = String::from_utf16_lossy(&[units[idx]]);
            chars.push_str(&decoded);
        } else {
            chars.push('0');
        }
    }
    let preimage = format!("{FINGERPRINT_SALT}{chars}{semver}");
    let digest = sha256(preimage.as_bytes());
    hex_encode_lower(&digest)[..3].to_owned()
}

fn cut_json_segment(text: &str, mut start: usize, mut end: usize) -> String {
    let bytes = text.as_bytes();
    if end < bytes.len() && bytes[end] == b',' {
        end += 1;
    } else if start > 0 && bytes[start - 1] == b',' {
        start -= 1;
    }
    let mut out = String::with_capacity(text.len() - (end - start));
    out.push_str(&text[..start]);
    out.push_str(&text[end..]);
    out
}

fn clear_model_values(text: &str) -> String {
    let needle = "\"model\":\"";
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let bytes = text.as_bytes();
    while let Some(rel) = text[i..].find(needle) {
        let j = i + rel;
        let mut k = j + needle.len();
        while k < bytes.len() {
            if bytes[k] == b'\\' && k + 1 < bytes.len() {
                k += 2;
                continue;
            }
            if bytes[k] == b'"' {
                break;
            }
            k += 1;
        }
        out.push_str(&text[i..j + needle.len()]);
        i = k;
    }
    out.push_str(&text[i..]);
    out
}

fn strip_fallbacks(text: &str) -> String {
    let key = "\"fallbacks\":[";
    let Some(j) = text.find(key) else {
        return text.to_owned();
    };
    let bytes = text.as_bytes();
    let mut i = j + key.len() - 1;
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    while i < bytes.len() {
        let c = bytes[i];
        if in_str {
            if c == b'"' && !esc {
                in_str = false;
            } else if c == b'\\' {
                esc = !esc;
            } else {
                esc = false;
            }
        } else if c == b'"' {
            in_str = true;
        } else if c == b'[' {
            depth += 1;
        } else if c == b']' {
            depth -= 1;
            if depth == 0 {
                return cut_json_segment(text, j, i + 1);
            }
        }
        i += 1;
    }
    text.to_owned()
}

fn strip_fallback_credit_token(text: &str) -> String {
    let key = "\"fallback_credit_token\":\"";
    let Some(j) = text.find(key) else {
        return text.to_owned();
    };
    let bytes = text.as_bytes();
    let mut k = j + key.len();
    while k < bytes.len() {
        if bytes[k] == b'\\' && k + 1 < bytes.len() {
            k += 2;
            continue;
        }
        if bytes[k] == b'"' {
            return cut_json_segment(text, j, k + 1);
        }
        k += 1;
    }
    text.to_owned()
}

fn strip_max_tokens(text: &str) -> String {
    let key = "\"max_tokens\":";
    let Some(j) = text.find(key) else {
        return text.to_owned();
    };
    let bytes = text.as_bytes();
    let mut k = j + key.len();
    if k >= bytes.len() || !bytes[k].is_ascii_digit() {
        return text.to_owned();
    }
    while k < bytes.len() && bytes[k].is_ascii_digit() {
        k += 1;
    }
    cut_json_segment(text, j, k)
}

pub fn project_billing_fields(text: &str) -> String {
    let s1 = clear_model_values(text);
    let s2 = strip_fallbacks(&s1);
    let s3 = strip_fallback_credit_token(&s2);
    strip_max_tokens(&s3)
}

pub fn compute_claude_code_cch(body_bytes: &[u8]) -> String {
    let h = xxh64(body_bytes, CCH_XXH64_SEED);
    format!("{:05x}", h & 0xfffff)
}

fn normalize_billing_cch_text(text: &str) -> String {
    let Some(caps) = BILLING_HEADER_FIRST_LINE_RE.captures(text) else {
        return text.to_owned();
    };
    let line_match = caps.get(0).unwrap();
    let first_line = line_match.as_str();
    let remainder = &text[line_match.end()..];

    let mut found = false;
    let mut normalized_line = String::with_capacity(first_line.len() + 12);
    let mut last = 0usize;
    for m in BILLING_LINE_CCH_TOKEN_RE.find_iter(first_line) {
        normalized_line.push_str(&first_line[last..m.start()]);
        if !found {
            found = true;
            normalized_line.push_str(&format!(" cch={CCH_PLACEHOLDER};"));
        }
        last = m.end();
    }
    normalized_line.push_str(&first_line[last..]);

    let final_first_line = if found {
        normalized_line
    } else {
        let trimmed = normalized_line.trim_end_matches([' ', '\t']);
        let semi = if trimmed.ends_with(';') { "" } else { ";" };
        format!("{trimmed}{semi} cch={CCH_PLACEHOLDER};")
    };

    let mut out = String::with_capacity(final_first_line.len() + remainder.len());
    out.push_str(&final_first_line);
    out.push_str(remainder);
    out
}

fn normalize_first_system_billing_cch(body: &Value) -> Option<Value> {
    let top_obj = body.as_object()?;
    let mut found = false;
    let mut new_top = serde_json::Map::with_capacity(top_obj.len());

    for (k, v) in top_obj {
        if k == "system" && !found {
            match v {
                Value::String(s) if starts_with_billing_header(s) => {
                    found = true;
                    new_top.insert(k.clone(), Value::String(normalize_billing_cch_text(s)));
                    continue;
                }
                Value::Array(arr) => {
                    let mut new_arr = Vec::with_capacity(arr.len());
                    for entry in arr {
                        if !found {
                            if let Some(s) = entry.as_str() {
                                if starts_with_billing_header(s) {
                                    found = true;
                                    new_arr.push(Value::String(normalize_billing_cch_text(s)));
                                    continue;
                                }
                            }
                            if let Some(bobj) = entry.as_object() {
                                if let Some(s) = bobj.get("text").and_then(Value::as_str) {
                                    if starts_with_billing_header(s) {
                                        found = true;
                                        let mut new_bobj =
                                            serde_json::Map::with_capacity(bobj.len());
                                        for (bk, bv) in bobj {
                                            if bk == "text" {
                                                new_bobj.insert(
                                                    bk.clone(),
                                                    Value::String(normalize_billing_cch_text(s)),
                                                );
                                            } else {
                                                new_bobj.insert(bk.clone(), bv.clone());
                                            }
                                        }
                                        new_arr.push(Value::Object(new_bobj));
                                        continue;
                                    }
                                }
                            }
                        }
                        new_arr.push(entry.clone());
                    }
                    new_top.insert(k.clone(), Value::Array(new_arr));
                    continue;
                }
                _ => {}
            }
        }
        new_top.insert(k.clone(), v.clone());
    }

    found.then_some(Value::Object(new_top))
}

pub fn project_claude_code_cch_text(raw_body_bytes: &[u8]) -> Option<(String, String)> {
    let body: Value = serde_json::from_slice(raw_body_bytes).ok()?;
    let normalized = normalize_first_system_billing_cch(&body)?;
    let compact_reset = serde_json::to_string(&normalized).ok()?;
    let projected = project_billing_fields(&compact_reset);
    Some((projected, compact_reset))
}

fn replace_first_cch_value(raw_str: &str, cch_val: &str) -> Option<String> {
    let lower = raw_str.to_ascii_lowercase();
    let needle = format!("cch={}", cch_val.to_ascii_lowercase());
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(&needle) {
        let pos = search_from + rel;
        let before_ok = pos == 0
            || !raw_str.as_bytes()[pos - 1].is_ascii_alphanumeric()
                && raw_str.as_bytes()[pos - 1] != b'_';
        let end = pos + needle.len();
        let after_ok = end < raw_str.len()
            && matches!(
                raw_str.as_bytes()[end],
                b';' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\\'
            );
        if before_ok && after_ok {
            let mut out = String::with_capacity(raw_str.len());
            out.push_str(&raw_str[..pos + 4]);
            out.push_str(CCH_PLACEHOLDER);
            out.push_str(&raw_str[end..]);
            return Some(out);
        }
        search_from = pos + 1;
    }
    None
}

#[inline]
fn find_first_cch_span_bytes(raw: &[u8], cch_val: &str) -> Option<(usize, usize)> {
    let val_bytes = cch_val.as_bytes();
    if val_bytes.len() != 5 || raw.len() < 9 {
        return None;
    }
    let mut pos = 0usize;
    while pos + 9 <= raw.len() {
        let Some(rel) = memchr::memchr2(b'c', b'C', &raw[pos..raw.len() - 8]) else {
            return None;
        };
        let idx = pos + rel;
        if raw[idx..idx + 4].eq_ignore_ascii_case(b"cch=")
            && raw[idx + 4..idx + 9].eq_ignore_ascii_case(val_bytes)
        {
            let before_ok =
                idx == 0 || (!raw[idx - 1].is_ascii_alphanumeric() && raw[idx - 1] != b'_');
            let end = idx + 9;
            let after_ok = end < raw.len()
                && matches!(raw[end], b';' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\\');
            if before_ok && after_ok {
                return Some((idx + 4, end));
            }
        }
        pos = idx + 1;
    }
    None
}

fn streaming_cch_hashes_on_raw_bytes(
    raw: &[u8],
    cch_val_start: usize,
    cch_val_end: usize,
) -> (u64, Option<u64>) {
    let mut h_unproj = Xxh64Hasher::new(CCH_XXH64_SEED);
    h_unproj.update(&raw[..cch_val_start]);
    h_unproj.update(CCH_PLACEHOLDER.as_bytes());
    h_unproj.update(&raw[cch_val_end..]);
    let unproj_hash = h_unproj.finish();

    let mut cuts: smallvec::SmallVec<[(usize, usize); 8]> = smallvec::SmallVec::new();

    let model_needle = b"\"model\":\"";
    let mut search = 0usize;
    while let Some(rel) = memchr::memmem::find(&raw[search..], model_needle) {
        let j = search + rel;
        let val_start = j + model_needle.len();
        let mut k = val_start;
        while k < raw.len() {
            if raw[k] == b'\\' && k + 1 < raw.len() {
                k += 2;
                continue;
            }
            if raw[k] == b'"' {
                break;
            }
            k += 1;
        }
        if k > val_start {
            cuts.push((val_start, k));
        }
        search = k;
    }

    let mut add_cut_segment = |mut s: usize, mut e: usize| -> bool {
        if e < raw.len() && raw[e] == b',' {
            e += 1;
        } else if s > 0 && raw[s - 1] == b',' {
            s -= 1;
        }
        cuts.push((s, e));
        true
    };

    let fb_needle = b"\"fallbacks\":[";
    if let Some(j) = memchr::memmem::find(raw, fb_needle) {
        let mut i = j + fb_needle.len() - 1;
        let mut depth = 0usize;
        let mut in_str = false;
        let mut esc = false;
        while i < raw.len() {
            let c = raw[i];
            if in_str {
                if c == b'"' && !esc {
                    in_str = false;
                } else if c == b'\\' {
                    esc = !esc;
                } else {
                    esc = false;
                }
            } else if c == b'"' {
                in_str = true;
            } else if c == b'[' {
                depth += 1;
            } else if c == b']' {
                depth -= 1;
                if depth == 0 {
                    add_cut_segment(j, i + 1);
                    break;
                }
            }
            i += 1;
        }
    }

    let fct_needle = b"\"fallback_credit_token\":\"";
    if let Some(j) = memchr::memmem::find(raw, fct_needle) {
        let mut k = j + fct_needle.len();
        while k < raw.len() {
            if raw[k] == b'\\' && k + 1 < raw.len() {
                k += 2;
                continue;
            }
            if raw[k] == b'"' {
                add_cut_segment(j, k + 1);
                break;
            }
            k += 1;
        }
    }

    let mt_needle = b"\"max_tokens\":";
    if let Some(j) = memchr::memmem::find(raw, mt_needle) {
        let mut k = j + mt_needle.len();
        if k < raw.len() && raw[k].is_ascii_digit() {
            while k < raw.len() && raw[k].is_ascii_digit() {
                k += 1;
            }
            add_cut_segment(j, k);
        }
    }

    cuts.sort_unstable_by_key(|&(s, _)| s);

    // Reject overlapping or touching cuts (comma-chain edge case) and fall back to DOM projection.
    for w in cuts.windows(2) {
        if w[0].1 >= w[1].0 {
            return (unproj_hash, None);
        }
    }
    for &(s, e) in &cuts {
        if !(e <= cch_val_start || s >= cch_val_end) {
            return (unproj_hash, None);
        }
    }

    let mut h_proj = Xxh64Hasher::new(CCH_XXH64_SEED);
    let mut cursor = 0usize;
    let mut cch_emitted = false;
    let feed_range = |h: &mut Xxh64Hasher, start: usize, end: usize, cch_emitted: &mut bool| {
        if start >= end {
            return;
        }
        if !*cch_emitted && cch_val_start >= start && cch_val_end <= end {
            h.update(&raw[start..cch_val_start]);
            h.update(CCH_PLACEHOLDER.as_bytes());
            h.update(&raw[cch_val_end..end]);
            *cch_emitted = true;
        } else {
            h.update(&raw[start..end]);
        }
    };
    for &(s, e) in &cuts {
        feed_range(&mut h_proj, cursor, s, &mut cch_emitted);
        cursor = e;
    }
    feed_range(&mut h_proj, cursor, raw.len(), &mut cch_emitted);
    (unproj_hash, Some(h_proj.finish()))
}

#[inline]
fn cch_matches_u64(hash: u64, cch_val: &str) -> bool {
    let want = u64::from_str_radix(cch_val, 16).ok();
    want == Some(hash & 0xfffff)
}

#[inline]
fn raw_bytes_look_strictly_compact_no_u_escape(raw: &[u8]) -> bool {
    if memchr::memmem::find(raw, b"\\u").is_some() || memchr::memchr2(b'\n', b'\r', raw).is_some() {
        return false;
    }
    // Space right after ':' or ',' outside strings indicates pretty-printed JSON.
    let mut in_str = false;
    let mut esc = false;
    for &b in raw {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else if b == b'"' {
            in_str = true;
        } else if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
            return false;
        }
    }
    true
}

fn verify_raw_body_cch_cached(raw_bytes: &[u8], cch_val: &str) -> bool {
    let mut cch_key = [0u8; 5];
    if cch_val.len() == 5 {
        cch_key.copy_from_slice(cch_val.as_bytes());
    }
    let h1 = xxh64(raw_bytes, 0);
    let h2 = xxh64(raw_bytes, 0x9e37_79b9_7f4a_7c15);
    let cache_key = (h1, h2, raw_bytes.len(), cch_key);
    {
        let cache = CCH_VERIFY_CACHE.lock();
        if let Some(&hit) = cache.get(&cache_key) {
            return hit;
        }
    }

    let mut matched = false;
    if let Some((cch_s, cch_e)) = find_first_cch_span_bytes(raw_bytes, cch_val) {
        let (unproj_h, proj_h) = streaming_cch_hashes_on_raw_bytes(raw_bytes, cch_s, cch_e);
        if cch_matches_u64(unproj_h, cch_val)
            || proj_h.is_some_and(|ph| cch_matches_u64(ph, cch_val))
        {
            matched = true;
        } else if proj_h.is_none() || !raw_bytes_look_strictly_compact_no_u_escape(raw_bytes) {
            if let Some((projected, compact_reset)) = project_claude_code_cch_text(raw_bytes) {
                if compute_claude_code_cch(projected.as_bytes()) == cch_val
                    || compute_claude_code_cch(compact_reset.as_bytes()) == cch_val
                {
                    matched = true;
                }
            }
        }
    } else if let Some((projected, compact_reset)) = project_claude_code_cch_text(raw_bytes) {
        if compute_claude_code_cch(projected.as_bytes()) == cch_val
            || compute_claude_code_cch(compact_reset.as_bytes()) == cch_val
        {
            matched = true;
        }
    }

    if !matched && !raw_bytes_look_strictly_compact_no_u_escape(raw_bytes) {
        let raw_str = String::from_utf8_lossy(raw_bytes);
        if let Some(reset) = replace_first_cch_value(&raw_str, cch_val) {
            let projected = project_billing_fields(&reset);
            if compute_claude_code_cch(projected.as_bytes()) == cch_val
                || compute_claude_code_cch(reset.as_bytes()) == cch_val
            {
                matched = true;
            }
        }
    }

    {
        let mut cache = CCH_VERIFY_CACHE.lock();
        if cache.len() >= CCH_VERIFY_CACHE_MAX {
            cache.clear();
        }
        cache.insert(cache_key, matched);
    }
    matched
}

pub fn verify_billing_header(
    system: Option<&Value>,
    messages: Option<&Value>,
    ua_version: &str,
    ua_entrypoint: &str,
    raw_body_bytes: Option<&[u8]>,
    allow_billing_version_mismatch: bool,
) -> BillingHeaderVerdict {
    let blocks = extract_system_block_texts(system);
    let mut base = BillingHeaderVerdict {
        valid: true,
        ..Default::default()
    };
    if blocks.is_empty() {
        return base;
    }
    let first_raw = &blocks[0];
    if !starts_with_billing_header(first_raw) {
        if blocks
            .iter()
            .any(|b| contains_ignore_ascii_case(b, "x-anthropic-billing-header"))
        {
            base.unanchored_billing = true;
        }
        return base;
    }
    base.present = true;
    let lines: Vec<&str> = first_raw
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .collect();
    let first_line = lines.first().copied().unwrap_or("");
    base.is_subagent = BILLING_SUBAGENT_RE.is_match(first_line);
    if lines.iter().skip(1).any(|l| !l.trim().is_empty()) {
        base.has_trailing_content = true;
        base.fail_reasons
            .push(CompactString::const_new("billing_trailing_content"));
    }

    match BILLING_VER_RE.captures(first_line).and_then(|c| c.get(1)) {
        None => base
            .fail_reasons
            .push(CompactString::const_new("billing_version_missing")),
        Some(m) => match BILLING_VER_PARSE_RE.captures(m.as_str()) {
            None => base
                .fail_reasons
                .push(CompactString::const_new("billing_version_invalid")),
            Some(parsed) => {
                base.version = parsed
                    .get(1)
                    .map(|v| v.as_str().to_owned())
                    .unwrap_or_default();
                base.fp3 = parsed
                    .get(2)
                    .map(|v| v.as_str().to_owned())
                    .unwrap_or_default();
            }
        },
    }

    match BILLING_EP_RE.captures(first_line).and_then(|c| c.get(1)) {
        Some(m) if BILLING_EP_VALID_RE.is_match(m.as_str()) => {
            base.entrypoint = m.as_str().to_ascii_lowercase();
        }
        _ => base
            .fail_reasons
            .push(CompactString::const_new("billing_entrypoint_missing")),
    }

    if let Some(cch_m) = BILLING_CCH_RE.captures(first_line).and_then(|c| c.get(1)) {
        let cch_val = cch_m.as_str();
        base.cch = cch_val.to_owned();
        if cch_val == CCH_PLACEHOLDER {
            base.fail_reasons.push(CompactString::const_new("cch_zero"));
        } else if !HEX5_LOWER_RE.is_match(cch_val) {
            base.fail_reasons
                .push(CompactString::const_new("cch_invalid"));
        } else if let Some(raw_bytes) = raw_body_bytes {
            let matched = verify_raw_body_cch_cached(raw_bytes, cch_val);
            if matched {
                base.cch_verified = true;
            } else {
                base.fail_reasons
                    .push(CompactString::const_new("cch_mismatch"));
            }
        }
    }

    if !allow_billing_version_mismatch
        && !ua_version.is_empty()
        && !base.version.is_empty()
        && base.version != ua_version
    {
        base.fail_reasons
            .push(CompactString::const_new("billing_version_mismatch"));
    }
    if !ua_entrypoint.is_empty()
        && !base.entrypoint.is_empty()
        && !base.entrypoint.eq_ignore_ascii_case(ua_entrypoint)
    {
        base.fail_reasons
            .push(CompactString::const_new("billing_entrypoint_mismatch"));
    }

    if !base.version.is_empty() && !base.fp3.is_empty() {
        if let Some(msgs) = messages {
            let allow_all = base.entrypoint.eq_ignore_ascii_case("claude-desktop-3p");
            let allow_leading_desktop_reminders =
                base.entrypoint.eq_ignore_ascii_case("local-agent");
            let cands =
                candidate_first_user_texts(Some(msgs), allow_all, allow_leading_desktop_reminders);
            if cands
                .iter()
                .any(|txt| compute_fingerprint_from_text_utf16(txt, &base.version) == base.fp3)
            {
                base.fp3_verified = true;
            } else {
                base.fail_reasons
                    .push(CompactString::const_new("fp3_mismatch"));
            }
        }
    }

    base.valid = base.fail_reasons.is_empty();
    base
}
