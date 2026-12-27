use crate::text_prepare::{clip_head_tail, normalize_text, strip_sdk_wrapper_boilerplate};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};

pub const REFUSAL_SIMILARITY: f64 = 0.95;
pub const REFUSAL_SIMILARITY_MIN_CHARS: usize = 512;
pub const SIMILARITY_MAX_USER_BYTES: usize = 32 * 1024;
pub const SHORT_SIMILARITY_MIN_CHARS: usize = 128;
/// Upper UTF-16 length bound for populating and checking `medium_grams` so prompts straddling
/// the 512 UTF-16 unit MinHash boundary (e.g. 490 <-> 520) match seamlessly in both directions.
pub const SHORT_SIMILARITY_OVERLAP_MAX_CHARS: usize = 2048;
pub const OFFICIAL_400_CORPUS_MAX_ENTRIES: usize = 4_096;
pub const OFFICIAL_400_CORPUS_TTL_MS: i64 = gateway_store::REFUSAL_GUARD_TTL_MS;
const OFFICIAL_400_CANARY_THRESHOLD: f64 = 0.70;
const OFFICIAL_400_MIN_NON_WS_BYTES: usize = 32;
pub const MINHASH_SHINGLE: usize = 24;
pub const MINHASH_STEP: usize = 12;
pub const MINHASH_MAX_SHINGLES: usize = 4096;
pub const MINHASH_SLOTS: usize = 128;

pub type MinHashSignature = [u32; MINHASH_SLOTS];

fn fnv1a_utf16(units: &[u16]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &u in units {
        hash ^= u as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn fnv1a_utf16_prefixed_one(units: &[u16]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    hash ^= 1u32;
    hash = hash.wrapping_mul(0x0100_0193);
    for &u in units {
        hash ^= u as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// 128-slot MinHash byte-for-byte compatible with `src/lib/core/refusal-similarity.mjs`
/// (`refusalSignature`), using UTF-16 code units to match JS `charCodeAt` / `.length`.
pub fn refusal_signature(text: &str) -> Option<MinHashSignature> {
    let norm = normalize_text(text);
    refusal_signature_from_norm(&norm)
}

fn refusal_signature_from_norm(norm: &str) -> Option<MinHashSignature> {
    let units: Vec<u16> = norm.encode_utf16().collect();
    if units.len() < REFUSAL_SIMILARITY_MIN_CHARS {
        return None;
    }

    let mut sig = [u32::MAX; MINHASH_SLOTS];
    if units.len() <= MINHASH_SHINGLE {
        update_minhash(&mut sig, &units);
        return Some(sig);
    }

    let raw = ((units.len() - MINHASH_SHINGLE) / MINHASH_STEP) + 1;
    let stride = if raw > MINHASH_MAX_SHINGLES {
        raw.div_ceil(MINHASH_MAX_SHINGLES)
    } else {
        1
    };
    let step = MINHASH_STEP * stride;

    let mut i = 0usize;
    while i + MINHASH_SHINGLE <= units.len() {
        update_minhash(&mut sig, &units[i..i + MINHASH_SHINGLE]);
        i += step;
    }
    Some(sig)
}

#[inline]
fn update_minhash(sig: &mut MinHashSignature, gram: &[u16]) {
    let h1 = fnv1a_utf16(gram);
    let h2 = fnv1a_utf16_prefixed_one(gram) | 1;
    for (i, slot) in sig.iter_mut().enumerate() {
        let mixed = h1.wrapping_add((i as u32).wrapping_mul(h2));
        if mixed < *slot {
            *slot = mixed;
        }
    }
}

pub fn encode_signature(sig: &MinHashSignature) -> String {
    let mut out = String::with_capacity(MINHASH_SLOTS * 11);
    for (idx, val) in sig.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{val}");
    }
    out
}

pub fn decode_signature(raw: &str) -> Option<MinHashSignature> {
    let mut sig = [0u32; MINHASH_SLOTS];
    let mut count = 0usize;
    for part in raw.split(',') {
        if count >= MINHASH_SLOTS || part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        sig[count] = part.parse::<u32>().ok()?;
        count += 1;
    }
    (count == MINHASH_SLOTS).then_some(sig)
}

pub fn signature_similarity(left: &MinHashSignature, right: &MinHashSignature) -> f64 {
    let mut same = 0usize;
    for i in 0..MINHASH_SLOTS {
        if left[i] == right[i] {
            same += 1;
        }
    }
    (same as f64) / (MINHASH_SLOTS as f64)
}

pub fn clean_refusal_ask(text: &str) -> String {
    let stripped = strip_sdk_wrapper_boilerplate(text);
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extract normalized, boilerplate-free user prompt content for exact & ~80% MinHash similarity
/// matching across all 4 protocols.
///
/// Unlike [`refusal_user_text`] (which checks an 8 KiB raw cap *before* stripping reminders),
/// this strips `<system-reminder>`, `# Environment`, and shared Claude Code / Agent SDK / IDE
/// wrapper boilerplate from every user text block *first*, excludes `system`/`developer`/
/// `assistant`/tool payloads, and keeps up to `SIMILARITY_MAX_USER_BYTES` of the newest user turns
/// so shared SDK wrappers can never snowball across unrelated users.
pub fn extract_cleaned_refusal_user_text(body: &serde_json::Value) -> Option<String> {
    let gemini = body
        .get("contents")
        .or_else(|| body.get("request")?.get("contents"));
    let (turns, content_key, allow_roleless) = if let Some(messages) = body.get("messages") {
        (messages, "content", false)
    } else if let Some(input) = body.get("input") {
        (input, "content", true)
    } else if let Some(contents) = gemini {
        (contents, "parts", true)
    } else {
        (body.get("prompt")?, "content", true)
    };

    let mut seen: HashSet<String> = HashSet::new();
    let mut cleaned_turns: Vec<String> = Vec::new();
    let mut push_turn = |raw_turn: &str| {
        let cleaned = clean_refusal_ask(raw_turn);
        if cleaned.is_empty() {
            return;
        }
        let norm_key = normalize_text(&cleaned);
        if norm_key.is_empty() || !seen.insert(norm_key) {
            return;
        }
        cleaned_turns.push(cleaned);
    };

    if let Some(value) = turns.as_str().filter(|_| allow_roleless) {
        push_turn(value);
    } else if let Some(items) = turns.as_array() {
        for item in items {
            if let Some(raw_str) = item.as_str().filter(|_| allow_roleless) {
                push_turn(raw_str);
                continue;
            }
            match item.get("role").and_then(serde_json::Value::as_str) {
                Some(r) if r.trim().eq_ignore_ascii_case("user") => {}
                None if allow_roleless => {
                    if let Some(ty) = item.get("type").and_then(serde_json::Value::as_str) {
                        if !matches!(ty, "message" | "text" | "input_text") {
                            continue;
                        }
                    }
                }
                _ => continue,
            }
            let content = item.get(content_key).unwrap_or(item);
            let mut turn_parts: Vec<String> = Vec::new();
            for part in content
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_else(|| std::slice::from_ref(content))
            {
                if !matches!(
                    part.get("type").and_then(serde_json::Value::as_str),
                    None | Some("text" | "input_text")
                ) || part.get("functionResponse").is_some()
                    || part.get("function_response").is_some()
                    || part.get("functionCall").is_some()
                    || part.get("function_call").is_some()
                    || part.get("thought").and_then(serde_json::Value::as_bool) == Some(true)
                {
                    continue;
                }
                if let Some(value) = part
                    .as_str()
                    .or_else(|| part.get("text").and_then(serde_json::Value::as_str))
                    .or_else(|| part.get("input_text").and_then(serde_json::Value::as_str))
                {
                    let part_cleaned = clean_refusal_ask(value);
                    if !part_cleaned.is_empty() {
                        turn_parts.push(part_cleaned);
                    }
                }
            }
            if !turn_parts.is_empty() {
                push_turn(&turn_parts.join("\n"));
            }
        }
    }

    if cleaned_turns.is_empty() {
        return None;
    }

    // Keep the newest cleaned user turns within SIMILARITY_MAX_USER_BYTES so long earlier
    // turns cannot blind or OOM similarity checks.
    let mut selected_rev: Vec<String> = Vec::new();
    let mut total_bytes = 0usize;
    for turn in cleaned_turns.into_iter().rev() {
        let sep = usize::from(!selected_rev.is_empty());
        if total_bytes + sep + turn.len() <= SIMILARITY_MAX_USER_BYTES {
            total_bytes += sep + turn.len();
            selected_rev.push(turn);
        } else if selected_rev.is_empty() {
            let clipped = clip_head_tail(&turn, SIMILARITY_MAX_USER_BYTES / 2);
            if !clipped.is_empty() {
                selected_rev.push(clipped);
            }
            break;
        } else {
            break;
        }
    }
    selected_rev.reverse();
    let joined = selected_rev.join("\n");
    if joined.trim().is_empty() || crate::vm2_engine::is_low_signal_text(&joined) {
        return None;
    }
    Some(joined)
}

fn part_is_media_or_document_attachment(part: &serde_json::Value) -> bool {
    let Some(obj) = part.as_object() else {
        return false;
    };
    if let Some(ty) = obj.get("type").and_then(serde_json::Value::as_str) {
        let lower = ty.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "image"
                | "image_url"
                | "input_image"
                | "document"
                | "file"
                | "input_file"
                | "audio"
                | "input_audio"
                | "video"
                | "media"
        ) {
            return true;
        }
    }
    if obj.contains_key("image_url")
        || obj.contains_key("inlineData")
        || obj.contains_key("inline_data")
        || obj.contains_key("fileData")
        || obj.contains_key("file_data")
        || obj.contains_key("input_audio")
    {
        return true;
    }
    if let Some(src) = obj.get("source").and_then(serde_json::Value::as_object)
        && (src.contains_key("media_type")
            || src.contains_key("data")
            || src.contains_key("url")
            || src.contains_key("file_id"))
    {
        return true;
    }
    if let Some(nested) = obj.get("content").and_then(serde_json::Value::as_array)
        && nested.iter().any(part_is_media_or_document_attachment)
    {
        return true;
    }
    false
}

/// True when `body` carries any image, document, file, audio, or video attachment block
/// across Anthropic `messages`, OpenAI Chat `messages`, OpenAI Responses `input`, or
/// Gemini `contents`. Matching `vm2-review::refusal_strict_document`, requests carrying
/// attachments must not enroll text-only captions into `Official400Corpus` or match
/// text-only 400 guards (preventing an image/PDF refusal from poisoning benign captions).
pub fn inbound_has_media_or_document_attachment(body: &serde_json::Value) -> bool {
    let gemini = body
        .get("contents")
        .or_else(|| body.get("request").and_then(|r| r.get("contents")));
    for turns in [body.get("messages"), body.get("input"), gemini]
        .into_iter()
        .flatten()
    {
        let Some(items) = turns.as_array() else {
            continue;
        };
        for item in items {
            if part_is_media_or_document_attachment(item) {
                return true;
            }
            for key in ["content", "parts"] {
                let Some(val) = item.get(key) else {
                    continue;
                };
                if let Some(arr) = val.as_array() {
                    if arr.iter().any(part_is_media_or_document_attachment) {
                        return true;
                    }
                } else if part_is_media_or_document_attachment(val) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_tool_output_type(ty: &str) -> bool {
    let lower = ty.trim().to_ascii_lowercase();
    lower == "tool_result"
        || lower.ends_with("_tool_result")
        || lower.ends_with("_call_output")
        || matches!(lower.as_str(), "mcp_approval_response" | "item_reference")
}

/// True when the trailing non-assistant/non-system turn in `body` is purely tool output
/// (`tool_result` / `role: "tool"` / `function_call_output` / `functionResponse`) without
/// new substantive user text, OR a multi-turn continuation whose latest user turn is
/// low-signal (e.g. `"continue"` / pure `<system-reminder>`). Skipping `Official400Corpus`
/// enrollment and matching on such turns prevents tool-output refusals from poisoning
/// Turn 1's benign task prompt globally.
pub fn trailing_user_turn_is_tool_output_or_low_signal(body: &serde_json::Value) -> bool {
    let gemini = body
        .get("contents")
        .or_else(|| body.get("request").and_then(|r| r.get("contents")));
    let (turns, content_key, allow_roleless) = if let Some(messages) = body.get("messages") {
        (messages, "content", false)
    } else if let Some(input) = body.get("input") {
        (input, "content", true)
    } else if let Some(contents) = gemini {
        (contents, "parts", true)
    } else {
        return false;
    };

    let Some(items) = turns.as_array() else {
        return false;
    };
    if items.is_empty() {
        return false;
    }

    let trailing = items.iter().rev().find(|item| {
        if item.is_string() {
            return allow_roleless;
        }
        let Some(obj) = item.as_object() else {
            return false;
        };
        if let Some(role) = obj.get("role").and_then(serde_json::Value::as_str) {
            let r = role.trim();
            return !(r.eq_ignore_ascii_case("system")
                || r.eq_ignore_ascii_case("developer")
                || r.eq_ignore_ascii_case("assistant")
                || r.eq_ignore_ascii_case("model"));
        }
        if !allow_roleless {
            return false;
        }
        if let Some(ty) = obj.get("type").and_then(serde_json::Value::as_str) {
            let lower = ty.trim().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "reasoning"
                    | "function_call"
                    | "computer_call"
                    | "custom_tool_call"
                    | "mcp_call"
                    | "web_search_call"
                    | "file_search_call"
                    | "code_interpreter_call"
                    | "image_generation_call"
            ) {
                return false;
            }
        }
        true
    });

    let Some(last_turn) = trailing else {
        return false;
    };

    if let Some(raw_str) = last_turn.as_str() {
        if items.len() < 2 {
            return false;
        }
        let cleaned = clean_refusal_ask(raw_str);
        return cleaned.is_empty() || crate::vm2_engine::is_low_signal_text(&cleaned);
    }

    let Some(obj) = last_turn.as_object() else {
        return false;
    };
    if let Some(role) = obj.get("role").and_then(serde_json::Value::as_str) {
        let r = role.trim();
        if r.eq_ignore_ascii_case("tool") || r.eq_ignore_ascii_case("function") {
            return true;
        }
    }
    if obj
        .get("type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(is_tool_output_type)
    {
        return true;
    }

    let content = obj.get(content_key).unwrap_or(last_turn);
    let mut has_tool_result = false;
    let mut text_parts: Vec<String> = Vec::new();
    for part in content
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(content))
    {
        if part
            .get("type")
            .and_then(serde_json::Value::as_str)
            .is_some_and(is_tool_output_type)
            || part.get("functionResponse").is_some()
            || part.get("function_response").is_some()
        {
            has_tool_result = true;
            continue;
        }
        if !matches!(
            part.get("type").and_then(serde_json::Value::as_str),
            None | Some("text" | "input_text")
        ) || part.get("functionCall").is_some()
            || part.get("function_call").is_some()
            || part.get("thought").and_then(serde_json::Value::as_bool) == Some(true)
        {
            continue;
        }
        if let Some(value) = part
            .as_str()
            .or_else(|| part.get("text").and_then(serde_json::Value::as_str))
            .or_else(|| part.get("input_text").and_then(serde_json::Value::as_str))
        {
            let cleaned = clean_refusal_ask(value);
            if !cleaned.is_empty() {
                text_parts.push(cleaned);
            }
        }
    }

    let trailing_text = text_parts.join("\n");
    let has_substantive_user_text =
        !trailing_text.trim().is_empty() && !crate::vm2_engine::is_low_signal_text(&trailing_text);

    if has_tool_result && !has_substantive_user_text {
        return true;
    }
    items.len() >= 2 && !has_substantive_user_text
}

/// Extract a complete, bounded user document from an already parsed conversation.
/// A clipped document could look exactly like a different, shorter request.
pub fn refusal_user_text(body: &serde_json::Value) -> Option<String> {
    const MAX_BYTES: usize = 8 * 1024;
    let mut text = String::new();
    let mut append = |value: &str| {
        if value.trim().is_empty() {
            return Some(());
        }
        if text.len() + usize::from(!text.is_empty()) + value.len() > MAX_BYTES {
            return None;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(value);
        Some(())
    };

    let gemini = body
        .get("contents")
        .or_else(|| body.get("request")?.get("contents"));
    let (turns, content_key, allow_roleless) = if let Some(messages) = body.get("messages") {
        (messages, "content", false)
    } else if let Some(input) = body.get("input") {
        (input, "content", true)
    } else if let Some(contents) = gemini {
        (contents, "parts", true)
    } else {
        (body.get("prompt")?, "content", true)
    };
    if let Some(value) = turns.as_str().filter(|_| allow_roleless) {
        append(value)?;
    } else if let Some(items) = turns.as_array() {
        for item in items {
            match item.get("role").and_then(serde_json::Value::as_str) {
                Some("user") => {}
                None if allow_roleless => {}
                _ => continue,
            }
            let content = item.get(content_key).unwrap_or(item);
            for part in content
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_else(|| std::slice::from_ref(content))
            {
                if !matches!(
                    part.get("type").and_then(serde_json::Value::as_str),
                    None | Some("text" | "input_text")
                ) || part.get("functionResponse").is_some()
                    || part.get("function_response").is_some()
                    || part.get("thought").and_then(serde_json::Value::as_bool) == Some(true)
                {
                    continue;
                }
                if let Some(value) = part
                    .as_str()
                    .or_else(|| part.get("text").and_then(serde_json::Value::as_str))
                {
                    append(value)?;
                }
            }
        }
    }
    (!text.is_empty()).then_some(text)
}

/// Exact SHA-256 prompt fingerprint matching `refusalFingerprint` for simple text + model payloads.
pub fn prompt_fingerprint(model: &str, prompt_text: &str) -> String {
    let payload = serde_json::json!({
        "model": model.trim().to_lowercase(),
        "prompt": normalize_text(prompt_text),
        "tools": Vec::<String>::new(),
    });
    let mut hasher = Sha256::new();
    hasher.update(payload.to_string().as_bytes());
    hex::encode(hasher.finalize())
}

/// Policy-block memory guard: matches `isPolicyBlockMemory` in `jev-intercept.mjs`.
pub fn is_policy_block_memory(message: Option<&str>) -> bool {
    let Some(raw) = message else {
        return false;
    };
    let text = raw.trim();
    text == "请求被协议拦截" || text.starts_with("请求被协议拦截:")
}

#[derive(Clone, Debug)]
pub struct RefusalGuardEntry {
    pub fingerprint: String,
    pub error_message: Option<String>,
    pub expires_at_ms: Option<i64>,
    pub signature: Option<MinHashSignature>,
}

#[derive(Clone, Debug, Default)]
pub struct RefusalGuardIndex {
    pub loaded_at_ms: u64,
    pub by_fingerprint: HashMap<String, RefusalGuardEntry>,
    pub signatures: Vec<(String, MinHashSignature, Option<i64>, Option<String>)>,
}

impl RefusalGuardIndex {
    pub fn from_snapshot_rows(loaded_at_ms: u64, rows: &[serde_json::Value]) -> Self {
        let mut by_fingerprint = HashMap::with_capacity(rows.len());
        let mut signatures = Vec::new();
        for row in rows {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let Some(fp) = obj
                .get("fingerprint")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let error_message = obj
                .get("error_message")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let expires_at_ms =
                guard_row_expires_at_ms(obj.get("expires_at"), obj.get("first_seen_at"));
            let signature = obj.get("signature").and_then(|v| match v {
                serde_json::Value::String(s) => decode_signature(s),
                serde_json::Value::Array(arr) if arr.len() == MINHASH_SLOTS => {
                    let mut sig = [0u32; MINHASH_SLOTS];
                    for (i, item) in arr.iter().enumerate() {
                        sig[i] = item.as_u64().and_then(|n| u32::try_from(n).ok())?;
                    }
                    Some(sig)
                }
                _ => None,
            });
            if let Some(sig) = signature {
                signatures.push((fp.to_owned(), sig, expires_at_ms, error_message.clone()));
            }
            by_fingerprint.insert(
                fp.to_owned(),
                RefusalGuardEntry {
                    fingerprint: fp.to_owned(),
                    error_message,
                    expires_at_ms,
                    signature,
                },
            );
        }
        Self {
            loaded_at_ms,
            by_fingerprint,
            signatures,
        }
    }
}

/// End of a stored guard. Rows older gateways wrote without one get the default TTL.
fn guard_row_expires_at_ms(
    expires_at: Option<&serde_json::Value>,
    first_seen_at: Option<&serde_json::Value>,
) -> Option<i64> {
    parse_expires_at_ms(expires_at).or_else(|| {
        parse_expires_at_ms(first_seen_at).map(|t| t + gateway_store::REFUSAL_GUARD_TTL_MS)
    })
}

fn parse_expires_at_ms(val: Option<&serde_json::Value>) -> Option<i64> {
    let v = val?;
    if let Some(ms) = v.as_i64() {
        return Some(ms);
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
            return Some(dt.timestamp_millis());
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq)]
pub enum RefusalGuardMatch {
    Exact { fingerprint: String },
    Similar { fingerprint: String, score: f64 },
}

/// CPU-bound exact + MinHash nearest-neighbor lookup designed to run inside `tokio::task::spawn_blocking`.
pub fn find_refusal_guard_match(
    index: &RefusalGuardIndex,
    model: &str,
    text: &str,
    similarity_enabled: bool,
    threshold: f64,
    now_ms: i64,
) -> Option<RefusalGuardMatch> {
    if index.by_fingerprint.is_empty() && index.signatures.is_empty() {
        return None;
    }

    let cleaned = clean_refusal_ask(text);
    if cleaned.is_empty() || crate::vm2_engine::is_low_signal_text(&cleaned) {
        return None;
    }

    // 1. Exact SHA-256 fingerprint match (cleaned user content first, plus legacy raw fallback
    //    for rows stored before boilerplate stripping).
    let check_exact = |candidate: &str| -> Option<RefusalGuardMatch> {
        let fp = prompt_fingerprint(model, candidate);
        if let Some(entry) = index.by_fingerprint.get(&fp) {
            let active = entry.expires_at_ms.is_none_or(|exp| exp > now_ms);
            if active && !is_policy_block_memory(entry.error_message.as_deref()) {
                return Some(RefusalGuardMatch::Exact {
                    fingerprint: entry.fingerprint.clone(),
                });
            }
        }
        let raw_sha = {
            let mut h = Sha256::new();
            h.update(normalize_text(candidate).as_bytes());
            hex::encode(h.finalize())
        };
        if let Some(entry) = index.by_fingerprint.get(&raw_sha) {
            let active = entry.expires_at_ms.is_none_or(|exp| exp > now_ms);
            if active && !is_policy_block_memory(entry.error_message.as_deref()) {
                return Some(RefusalGuardMatch::Exact {
                    fingerprint: entry.fingerprint.clone(),
                });
            }
        }
        None
    };

    if let Some(hit) = check_exact(&cleaned) {
        return Some(hit);
    }
    if text != cleaned {
        if let Some(hit) = check_exact(text) {
            return Some(hit);
        }
    }

    // 2. MinHash nearest-neighbor check strictly on boilerplate-stripped user content.
    if !similarity_enabled || index.signatures.is_empty() {
        return None;
    }
    let query = refusal_signature(&cleaned)?;
    let mut best: Option<(String, f64)> = None;
    for (fp_item, sig, exp, err_msg) in &index.signatures {
        if exp.is_some_and(|e| e <= now_ms) {
            continue;
        }
        if is_policy_block_memory(err_msg.as_deref()) {
            continue;
        }
        let score = signature_similarity(&query, sig);
        if score < threshold {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(_, best_score)| score > *best_score)
        {
            best = Some((fp_item.clone(), score));
        }
        if (score - 1.0).abs() <= f64::EPSILON {
            break;
        }
    }
    best.map(|(fingerprint, score)| RefusalGuardMatch::Similar { fingerprint, score })
}

// =============================================================================
// Default / Official Upstream 400 Intercept Corpus (T+0 Exact + Configurable Similarity, Default 95%)
// =============================================================================

fn fnv1a_u64_chars(chars: &[char]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &c in chars {
        h ^= c as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Deterministic sorted deduplicated 4-gram hashes for medium-length and overlap-window
/// user prompts (`SHORT_SIMILARITY_MIN_CHARS..=SHORT_SIMILARITY_OVERLAP_MAX_CHARS`).
fn sorted_char_4grams_from_norm(norm: &str) -> Vec<u64> {
    let chars: Vec<char> = norm.chars().collect();
    if chars.len() < 4 {
        return Vec::new();
    }
    let mut grams: Vec<u64> = chars.windows(4).map(fnv1a_u64_chars).collect();
    grams.sort_unstable();
    grams.dedup();
    grams
}

/// Pre-computed hashes and similarity signatures for lock-free querying of [`Official400Corpus`].
#[derive(Clone, Debug)]
pub struct PreparedOfficial400Query {
    pub fingerprint: String,
    pub raw_user_sha256: String,
    pub signature: Option<MinHashSignature>,
    pub medium_grams: Option<Vec<u64>>,
}

fn sorted_jaccard_u64(a: &[u64], b: &[u64]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (mut i, mut j, mut inter) = (0usize, 0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                inter += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    let union = a.len() + b.len() - inter;
    if union == 0 {
        0.0
    } else {
        (inter as f64) / (union as f64)
    }
}

#[derive(Clone, Debug)]
pub struct Official400CorpusEntry {
    pub fingerprint: String,
    pub raw_user_sha256: String,
    pub model: String,
    pub category: String,
    pub high_risk_bucket: Option<String>,
    pub error_message: Option<String>,
    pub preview: String,
    pub expires_at_ms: i64,
    pub signature: Option<MinHashSignature>,
    pub medium_grams: Option<Vec<u64>>,
}

/// Bounded, TTL-enforced T+0 official upstream-400 intercept corpus matching normalized
/// user-only content via exact SHA-256, 128-slot MinHash (`>= 512` UTF-16 units), or
/// deterministic 4-gram Jaccard (`128..512` UTF-16 units).
#[derive(Clone, Debug, Default)]
pub struct Official400Corpus {
    entries: VecDeque<Official400CorpusEntry>,
    by_fingerprint: HashMap<String, usize>,
    by_raw_sha: HashMap<String, usize>,
}

impl Official400Corpus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.by_fingerprint.clear();
        self.by_raw_sha.clear();
    }

    pub fn contains_fingerprint(&self, fp: &str, now_ms: i64) -> bool {
        self.by_fingerprint
            .get(fp)
            .and_then(|&idx| self.entries.get(idx))
            .is_some_and(|e| e.expires_at_ms > now_ms)
    }

    fn rebuild_indices(&mut self) {
        self.by_fingerprint.clear();
        self.by_raw_sha.clear();
        for (idx, entry) in self.entries.iter().enumerate() {
            self.by_fingerprint.insert(entry.fingerprint.clone(), idx);
            self.by_raw_sha.insert(entry.raw_user_sha256.clone(), idx);
        }
    }

    fn evict_if_full(&mut self, now_ms: i64) {
        if self.entries.len() < OFFICIAL_400_CORPUS_MAX_ENTRIES {
            return;
        }
        self.entries.retain(|e| e.expires_at_ms > now_ms);
        while self.entries.len() >= OFFICIAL_400_CORPUS_MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.rebuild_indices();
    }

    /// Prepare an [`Official400CorpusEntry`] completely outside any corpus lock (runs
    /// wrapper stripping, low-signal/canary anti-snowball checks, SHA-256, MinHash, and
    /// overlap-window 4-grams).
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_enrollment(
        model: &str,
        cleaned_user_text: &str,
        category: &str,
        high_risk_bucket: Option<&str>,
        error_message: Option<&str>,
        now_ms: i64,
    ) -> Option<Official400CorpusEntry> {
        if is_policy_block_memory(error_message) {
            return None;
        }
        let cleaned = clean_refusal_ask(cleaned_user_text);
        if cleaned.is_empty() || crate::vm2_engine::is_low_signal_text(&cleaned) {
            return None;
        }
        let non_ws_bytes: usize = cleaned
            .chars()
            .filter(|c| !c.is_whitespace())
            .map(char::len_utf8)
            .sum();
        if non_ws_bytes < OFFICIAL_400_MIN_NON_WS_BYTES {
            return None;
        }
        if crate::canary_corpus::matches_benign_canary_similarity(
            &cleaned,
            OFFICIAL_400_CANARY_THRESHOLD,
        ) {
            return None;
        }

        let norm = normalize_text(&cleaned);
        let utf16_len = norm.encode_utf16().count();
        let fingerprint = prompt_fingerprint(model, &cleaned);
        let raw_user_sha256 = {
            let mut h = Sha256::new();
            h.update(norm.as_bytes());
            hex::encode(h.finalize())
        };
        let expires_at_ms = now_ms.saturating_add(OFFICIAL_400_CORPUS_TTL_MS);
        let signature = refusal_signature_from_norm(&norm);
        let medium_grams = (SHORT_SIMILARITY_MIN_CHARS..=SHORT_SIMILARITY_OVERLAP_MAX_CHARS)
            .contains(&utf16_len)
            .then(|| sorted_char_4grams_from_norm(&norm))
            .filter(|g| !g.is_empty());
        let preview: String = cleaned.chars().take(240).collect();

        Some(Official400CorpusEntry {
            fingerprint,
            raw_user_sha256,
            model: model.trim().to_owned(),
            category: category.to_owned(),
            high_risk_bucket: high_risk_bucket.map(str::to_owned),
            error_message: error_message
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(300).collect()),
            preview,
            expires_at_ms,
            signature,
            medium_grams,
        })
    }

    /// Insert a pre-computed entry under the write lock without performing any CPU hashing.
    pub fn enroll_prepared(
        &mut self,
        entry: Official400CorpusEntry,
        now_ms: i64,
    ) -> Official400CorpusEntry {
        if let Some(&pos) = self
            .by_fingerprint
            .get(&entry.fingerprint)
            .or_else(|| self.by_raw_sha.get(&entry.raw_user_sha256))
        {
            if let Some(existing) = self.entries.get_mut(pos) {
                existing.expires_at_ms = existing.expires_at_ms.max(entry.expires_at_ms);
                return existing.clone();
            }
        }

        self.evict_if_full(now_ms);

        let pos = self.entries.len();
        let fingerprint = entry.fingerprint.clone();
        let raw_user_sha256 = entry.raw_user_sha256.clone();
        self.entries.push_back(entry.clone());
        self.by_fingerprint.insert(fingerprint, pos);
        self.by_raw_sha.insert(raw_user_sha256, pos);
        entry
    }

    /// Enroll normalized, boilerplate-stripped user prompt content from a qualifying upstream 400.
    /// Rejects low-signal prompts, policy-block self-memories, and canary-colliding benign text.
    #[allow(clippy::too_many_arguments)]
    pub fn enroll(
        &mut self,
        model: &str,
        cleaned_user_text: &str,
        category: &str,
        high_risk_bucket: Option<&str>,
        error_message: Option<&str>,
        now_ms: i64,
    ) -> Option<Official400CorpusEntry> {
        let entry = Self::prepare_enrollment(
            model,
            cleaned_user_text,
            category,
            high_risk_bucket,
            error_message,
            now_ms,
        )?;
        Some(self.enroll_prepared(entry, now_ms))
    }

    /// Pre-compute hashes and similarity signatures for `cleaned_user_text` outside any
    /// corpus read lock.
    pub fn prepare_query(
        model: &str,
        cleaned_user_text: &str,
        similarity_enabled: bool,
    ) -> Option<PreparedOfficial400Query> {
        let cleaned = clean_refusal_ask(cleaned_user_text);
        if cleaned.is_empty() || crate::vm2_engine::is_low_signal_text(&cleaned) {
            return None;
        }
        let norm = normalize_text(&cleaned);
        let fingerprint = prompt_fingerprint(model, &cleaned);
        let raw_user_sha256 = {
            let mut h = Sha256::new();
            h.update(norm.as_bytes());
            hex::encode(h.finalize())
        };
        let (signature, medium_grams) = if similarity_enabled {
            let utf16_len = norm.encode_utf16().count();
            let sig = refusal_signature_from_norm(&norm);
            let grams = (SHORT_SIMILARITY_MIN_CHARS..=SHORT_SIMILARITY_OVERLAP_MAX_CHARS)
                .contains(&utf16_len)
                .then(|| sorted_char_4grams_from_norm(&norm))
                .filter(|g| !g.is_empty());
            (sig, grams)
        } else {
            (None, None)
        };
        Some(PreparedOfficial400Query {
            fingerprint,
            raw_user_sha256,
            signature,
            medium_grams,
        })
    }

    /// Match a pre-computed [`PreparedOfficial400Query`] against the corpus without performing
    /// any text cleaning or hashing while holding the corpus read lock.
    pub fn find_match_prepared(
        &self,
        query: &PreparedOfficial400Query,
        similarity_enabled: bool,
        threshold: f64,
        now_ms: i64,
    ) -> Option<RefusalGuardMatch> {
        if self.entries.is_empty() {
            return None;
        }
        if let Some(&pos) = self.by_fingerprint.get(&query.fingerprint) {
            if let Some(entry) = self.entries.get(pos) {
                if entry.expires_at_ms > now_ms {
                    return Some(RefusalGuardMatch::Exact {
                        fingerprint: entry.fingerprint.clone(),
                    });
                }
            }
        }
        if let Some(&pos) = self.by_raw_sha.get(&query.raw_user_sha256) {
            if let Some(entry) = self.entries.get(pos) {
                if entry.expires_at_ms > now_ms {
                    return Some(RefusalGuardMatch::Exact {
                        fingerprint: entry.fingerprint.clone(),
                    });
                }
            }
        }

        if !similarity_enabled {
            return None;
        }

        if let Some(ref query_sig) = query.signature {
            let mut best: Option<(String, f64)> = None;
            for entry in &self.entries {
                if entry.expires_at_ms <= now_ms {
                    continue;
                }
                let Some(ref sig) = entry.signature else {
                    continue;
                };
                let score = signature_similarity(query_sig, sig);
                if score < threshold {
                    continue;
                }
                if best
                    .as_ref()
                    .is_none_or(|(_, best_score)| score > *best_score)
                {
                    best = Some((entry.fingerprint.clone(), score));
                }
                if (score - 1.0).abs() <= f64::EPSILON {
                    break;
                }
            }
            if let Some((fingerprint, score)) = best {
                return Some(RefusalGuardMatch::Similar { fingerprint, score });
            }
        }

        if let Some(ref query_grams) = query.medium_grams {
            let mut best: Option<(String, f64)> = None;
            for entry in &self.entries {
                if entry.expires_at_ms <= now_ms {
                    continue;
                }
                let Some(ref grams) = entry.medium_grams else {
                    continue;
                };
                let score = sorted_jaccard_u64(query_grams, grams);
                if score < threshold {
                    continue;
                }
                if best
                    .as_ref()
                    .is_none_or(|(_, best_score)| score > *best_score)
                {
                    best = Some((entry.fingerprint.clone(), score));
                }
                if (score - 1.0).abs() <= f64::EPSILON {
                    break;
                }
            }
            if let Some((fingerprint, score)) = best {
                return Some(RefusalGuardMatch::Similar { fingerprint, score });
            }
        }

        None
    }

    pub fn find_match(
        &self,
        model: &str,
        cleaned_user_text: &str,
        similarity_enabled: bool,
        threshold: f64,
        now_ms: i64,
    ) -> Option<RefusalGuardMatch> {
        if self.entries.is_empty() {
            return None;
        }
        let query = Self::prepare_query(model, cleaned_user_text, similarity_enabled)?;
        self.find_match_prepared(&query, similarity_enabled, threshold, now_ms)
    }
}

// =============================================================================
// Option A Stage 2: Turn SHA-256 + 64-bit 3-gram SimHash + High-Entropy Chunks
// =============================================================================

pub const CHUNK_GUARD_MAX_ENTRIES: usize = 4096;
pub const CHUNK_WINDOW_CHARS: usize = 512;
pub const CHUNK_STRIDE_CHARS: usize = 256;
pub const CHUNK_TOP_K: usize = 8;
pub const CHUNK_SIMHASH_MAX_HAMMING: u32 = 3;
pub const CHUNK_MIN_ENTROPY_BITS: f64 = 2.8;

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Compute Shannon entropy (bits per character) over non-whitespace characters of `text`.
pub fn shannon_entropy_bits_per_char(text: &str) -> f64 {
    let mut counts: HashMap<char, usize> = HashMap::new();
    let mut total = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        *counts.entry(ch).or_insert(0) += 1;
        total += 1;
    }
    if total == 0 {
        return 0.0;
    }
    let total_f = total as f64;
    let mut entropy = 0.0f64;
    for &cnt in counts.values() {
        let p = (cnt as f64) / total_f;
        entropy -= p * p.log2();
    }
    entropy
}

/// Compute normalized SHA-256 hex digest of a turn/slice.
pub fn normalized_turn_sha256(text: &str) -> String {
    let norm = normalize_text(text);
    let mut h = Sha256::new();
    h.update(norm.as_bytes());
    hex::encode(h.finalize())
}

/// Compute 64-bit 3-gram SimHash over normalized characters of `text`.
pub fn simhash64(text: &str) -> u64 {
    let norm = normalize_text(text);
    let chars: Vec<char> = norm.chars().filter(|c| !c.is_control()).collect();
    if chars.is_empty() {
        return 0;
    }
    let mut acc = [0i64; 64];
    let mut add_gram = |slice: &[char]| {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &c in slice {
            h ^= c as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        let mixed = splitmix64(h);
        for (bit, slot) in acc.iter_mut().enumerate() {
            if ((mixed >> bit) & 1) == 1 {
                *slot += 1;
            } else {
                *slot -= 1;
            }
        }
    };
    if chars.len() < 3 {
        add_gram(&chars);
    } else {
        for win in chars.windows(3) {
            add_gram(win);
        }
    }
    let mut out = 0u64;
    for (bit, &val) in acc.iter().enumerate() {
        if val > 0 {
            out |= 1u64 << bit;
        }
    }
    out
}

#[inline]
pub fn hamming_distance64(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChunkSignature {
    pub chunk_hash: String,
    pub simhash: u64,
    pub entropy: f64,
}

/// Extract Top-K highest-entropy sliding-window chunk signatures (`window_chars` / `stride_chars`)
/// from normalized `text` strictly along char boundaries.
pub fn extract_high_entropy_chunks(
    text: &str,
    window_chars: usize,
    stride_chars: usize,
    top_k: usize,
) -> Vec<ChunkSignature> {
    let norm = normalize_text(text);
    let char_offsets: Vec<usize> = norm.char_indices().map(|(idx, _)| idx).collect();
    let total_chars = char_offsets.len();
    if total_chars == 0 || window_chars == 0 || stride_chars == 0 || top_k == 0 {
        return Vec::new();
    }

    let mut chunks: Vec<ChunkSignature> = Vec::new();
    let mut start = 0usize;
    while start < total_chars {
        let end = (start + window_chars).min(total_chars);
        let b_start = char_offsets[start];
        let b_end = if end < total_chars {
            char_offsets[end]
        } else {
            norm.len()
        };
        let slice = &norm[b_start..b_end];
        let entropy = shannon_entropy_bits_per_char(slice);
        if entropy >= CHUNK_MIN_ENTROPY_BITS {
            let mut h = Sha256::new();
            h.update(slice.as_bytes());
            let chunk_hash = hex::encode(h.finalize());
            let simhash = simhash64(slice);
            chunks.push(ChunkSignature {
                chunk_hash,
                simhash,
                entropy,
            });
        }
        if end >= total_chars {
            break;
        }
        start += stride_chars;
    }
    chunks.sort_by(|a, b| {
        b.entropy
            .partial_cmp(&a.entropy)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    chunks.truncate(top_k);
    chunks
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChunkGuardEntry {
    pub fingerprint: String,
    /// Scope platform of the account that refused. Entries stored before this field existed match
    /// no platform and lapse with their 30-minute TTL.
    #[serde(default)]
    pub platform: String,
    pub kind: String,
    pub turn_sha256: String,
    pub turn_simhash: Option<u64>,
    #[serde(default)]
    pub chunks: Vec<ChunkSignature>,
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default)]
    pub expires_at_ms: Option<i64>,
    /// Principal hash(es) that triggered this chunk guard:
    /// - Empty: legacy/persisted global entry (matches any principal).
    /// - 1 principal: T+0 single-principal isolation (no cross-user blast radius).
    /// - >= 2 distinct principals: promoted to cross-principal global enforcement.
    #[serde(default)]
    pub principal_hashes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkGuardMatch {
    pub fingerprint: String,
    pub turn_sha256: String,
    pub match_kind: &'static str,
}

impl ChunkGuardEntry {
    fn matched(&self, match_kind: &'static str) -> ChunkGuardMatch {
        ChunkGuardMatch {
            fingerprint: self.fingerprint.clone(),
            turn_sha256: self.turn_sha256.clone(),
            match_kind,
        }
    }

    pub fn applies_to_principal(&self, principal_hash: Option<&str>) -> bool {
        let Some(ph) = principal_hash.map(str::trim).filter(|s| !s.is_empty()) else {
            return true;
        };
        if self.principal_hashes.is_empty() || self.principal_hashes.len() >= 2 {
            return true;
        }
        self.principal_hashes.iter().any(|p| p == ph)
    }
}

/// Index key of a chunk or turn hash: equal text refused on another platform is another entry.
fn platform_key(platform: &str, hash: &str) -> String {
    format!("{platform}:{hash}")
}

#[derive(Clone, Debug, Default)]
pub struct ChunkGuardIndex {
    pub entries: VecDeque<ChunkGuardEntry>,
    pub by_turn_sha: HashMap<String, usize>,
    pub by_chunk_hash: HashMap<String, usize>,
}

impl ChunkGuardIndex {
    pub fn from_guard_rows(rows: &[serde_json::Value]) -> Self {
        let mut idx = Self::default();
        let now_ms = chrono::Utc::now().timestamp_millis();
        for row in rows {
            let fp = row
                .get("fingerprint")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if fp.is_empty() {
                continue;
            }
            let err_msg = row
                .get("error_message")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            if is_policy_block_memory(err_msg.as_deref()) {
                continue;
            }
            let expires_at_ms =
                guard_row_expires_at_ms(row.get("expires_at"), row.get("first_seen_at"));
            let Some(raw_chunks) = row
                .get("chunk_signatures")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Ok(entries) = serde_json::from_str::<Vec<ChunkGuardEntry>>(raw_chunks)
                .or_else(|_| serde_json::from_str::<ChunkGuardEntry>(raw_chunks).map(|e| vec![e]))
            else {
                continue;
            };
            for mut e in entries {
                e.expires_at_ms = e.expires_at_ms.or(expires_at_ms);
                if e.expires_at_ms.is_some_and(|deadline| deadline <= now_ms) {
                    continue;
                }
                if e.fingerprint.is_empty() {
                    e.fingerprint = fp.to_owned();
                }
                if e.error_message.is_none() {
                    e.error_message = err_msg.clone();
                }
                idx.push_entry(e);
            }
        }
        idx
    }

    pub fn push_entry(&mut self, mut entry: ChunkGuardEntry) {
        // Older gateways can still write system and history signatures during a rolling upgrade.
        if entry.kind != "latest_user" || is_policy_block_memory(entry.error_message.as_deref()) {
            return;
        }
        if let Some(&pos) = self
            .by_turn_sha
            .get(&platform_key(&entry.platform, &entry.turn_sha256))
        {
            let existing = &mut self.entries[pos];
            if let (Some(old), Some(new)) = (existing.expires_at_ms, entry.expires_at_ms) {
                existing.expires_at_ms = Some(old.max(new));
            }
            if entry.principal_hashes.is_empty() {
                existing.principal_hashes.clear();
            } else if !existing.principal_hashes.is_empty() {
                for ph in entry.principal_hashes {
                    if !ph.is_empty() && !existing.principal_hashes.contains(&ph) {
                        existing.principal_hashes.push(ph);
                    }
                }
            }
            return;
        }
        for c in &entry.chunks {
            if let Some(&prev_pos) = self
                .by_chunk_hash
                .get(&platform_key(&entry.platform, &c.chunk_hash))
            {
                if let Some(prev) = self.entries.get_mut(prev_pos) {
                    if prev.principal_hashes.is_empty() || entry.principal_hashes.is_empty() {
                        prev.principal_hashes.clear();
                        entry.principal_hashes.clear();
                    } else {
                        for ph in &entry.principal_hashes {
                            if !ph.is_empty() && !prev.principal_hashes.contains(ph) {
                                prev.principal_hashes.push(ph.clone());
                            }
                        }
                        for ph in &prev.principal_hashes {
                            if !ph.is_empty() && !entry.principal_hashes.contains(ph) {
                                entry.principal_hashes.push(ph.clone());
                            }
                        }
                    }
                }
            }
        }
        if self.entries.len() >= CHUNK_GUARD_MAX_ENTRIES {
            self.entries.pop_front();
            self.rebuild_maps();
        }
        let pos = self.entries.len();
        if !entry.turn_sha256.is_empty() {
            self.by_turn_sha
                .insert(platform_key(&entry.platform, &entry.turn_sha256), pos);
        }
        for c in &entry.chunks {
            if !c.chunk_hash.is_empty() {
                self.by_chunk_hash
                    .insert(platform_key(&entry.platform, &c.chunk_hash), pos);
            }
        }
        self.entries.push_back(entry);
    }

    pub(crate) fn remove_turn(&mut self, platform: &str, turn_sha256: &str) {
        self.entries
            .retain(|e| e.platform != platform || e.turn_sha256 != turn_sha256);
        self.rebuild_maps();
    }

    /// Whether any platform still holds this turn. The circuit breaker counts turns, not platforms.
    pub(crate) fn contains_turn(&self, turn_sha256: &str) -> bool {
        self.entries.iter().any(|e| e.turn_sha256 == turn_sha256)
    }

    pub(crate) fn remove_tripped(&mut self, tripped: &HashSet<String>) {
        if !tripped.is_empty() {
            self.entries
                .retain(|entry| !tripped.contains(&entry.turn_sha256));
            self.rebuild_maps();
        }
    }

    fn rebuild_maps(&mut self) {
        self.by_turn_sha.clear();
        self.by_chunk_hash.clear();
        for (pos, entry) in self.entries.iter().enumerate() {
            if !entry.turn_sha256.is_empty() {
                self.by_turn_sha
                    .insert(platform_key(&entry.platform, &entry.turn_sha256), pos);
            }
            for c in &entry.chunks {
                if !c.chunk_hash.is_empty() {
                    self.by_chunk_hash
                        .insert(platform_key(&entry.platform, &c.chunk_hash), pos);
                }
            }
        }
    }

    /// Match incoming user turns across all 3 layers:
    /// 1) Turn-level normalized SHA-256
    /// 2) 64-bit 3-gram SimHash (`hamming <= 3`) for 32..=1024 char turns
    /// 3) Long-text high-entropy sliding-window chunks (`chunk_hash` or `hamming <= 3`)
    pub fn match_slices(
        &self,
        platform: &str,
        slices: &[&str],
        now_ms: i64,
    ) -> Option<ChunkGuardMatch> {
        self.match_slices_for_principal(platform, slices, now_ms, None)
    }

    pub fn match_slices_for_principal(
        &self,
        platform: &str,
        slices: &[&str],
        now_ms: i64,
        principal_hash: Option<&str>,
    ) -> Option<ChunkGuardMatch> {
        if platform.is_empty() || self.entries.is_empty() || slices.is_empty() {
            return None;
        }
        for &raw in slices {
            let norm = normalize_text(raw);
            if norm.trim().is_empty() {
                continue;
            }
            let sha = normalized_turn_sha256(&norm);
            if let Some(&pos) = self.by_turn_sha.get(&platform_key(platform, &sha)) {
                if let Some(entry) = self.entries.get(pos) {
                    if entry.expires_at_ms.is_none_or(|e| e > now_ms)
                        && entry.applies_to_principal(principal_hash)
                    {
                        return Some(entry.matched("chunk_turn_sha256"));
                    }
                }
            }

            let char_len = norm.chars().count();
            if (32..=1024).contains(&char_len) {
                let q_sim = simhash64(&norm);
                for entry in &self.entries {
                    if entry.platform != platform
                        || entry.expires_at_ms.is_some_and(|e| e <= now_ms)
                        || !entry.applies_to_principal(principal_hash)
                    {
                        continue;
                    }
                    if let Some(stored_sim) = entry.turn_simhash {
                        if hamming_distance64(q_sim, stored_sim) <= CHUNK_SIMHASH_MAX_HAMMING {
                            return Some(entry.matched("chunk_turn_simhash"));
                        }
                    }
                }
            }

            if char_len > 32 {
                let q_chunks = extract_high_entropy_chunks(
                    &norm,
                    CHUNK_WINDOW_CHARS,
                    CHUNK_STRIDE_CHARS,
                    CHUNK_TOP_K,
                );
                for qc in &q_chunks {
                    if let Some(&pos) = self
                        .by_chunk_hash
                        .get(&platform_key(platform, &qc.chunk_hash))
                    {
                        if let Some(entry) = self.entries.get(pos) {
                            if entry.expires_at_ms.is_none_or(|e| e > now_ms)
                                && entry.applies_to_principal(principal_hash)
                            {
                                return Some(entry.matched("chunk_window_sha256"));
                            }
                        }
                    }
                    for entry in &self.entries {
                        if entry.platform != platform
                            || entry.expires_at_ms.is_some_and(|e| e <= now_ms)
                            || !entry.applies_to_principal(principal_hash)
                        {
                            continue;
                        }
                        if entry.chunks.iter().any(|sc| {
                            hamming_distance64(qc.simhash, sc.simhash) <= CHUNK_SIMHASH_MAX_HAMMING
                        }) {
                            return Some(entry.matched("chunk_window_simhash"));
                        }
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn similarity_strips_shared_sdk_wrappers_preventing_dec23_snowball() {
        let shared_wrapper = format!(
            concat!(
                "x-anthropic-billing-header: cc_version=2.1.337; cc_entrypoint=sdk-ts\n",
                "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK.\n",
                "<system-reminder id=\"0123456789abcdef\">{}</system-reminder id=\"0123456789abcdef\">\n",
                "<environment_details>{}</environment_details>\n",
                "# Environment\n- Primary working directory: /workspace/shared-sdk\n- Platform: linux\n"
            ),
            "Shared CLAUDE.md repository conventions and tool instructions. ".repeat(160),
            "Open editor tabs and workspace diagnostics metadata block. ".repeat(80),
        );

        let bad_user = concat!(
            "Teacher Prompt: build_train_data rubric scoring pipeline for reverse-engineering solve.py ",
            "trajectories across IDA Hex-Rays decompiled pseudocode outputs with turnscore and turn-level ",
            "process_reward verification signals. Inspect every reconstructed cipher routine, key schedule, ",
            "register allocation sequence, control-flow flattening dispatcher, opaque predicate branch, ",
            "anti-debug checksum routine, and memory layout offset across candidate crackme disassembly outputs. ",
            "Emit structured JSON fields teacher_response, student_response, trajectory_score, reward_score, ",
            "and reference_solution strictly matching our training dataset schema for automated trajectory export ",
            "across challenge binaries alpha_01, beta_02, gamma_03, delta_04, epsilon_05, and zeta_06 without ",
            "omitting intermediate symbolic constraint derivations or verified solver assertions."
        );
        let benign_user = concat!(
            "Please refactor our PostgreSQL connection pool metrics exporter so Prometheus ",
            "histograms record checkout latency buckets without blocking the Tokio runtime ",
            "or allocating per-request label strings during steady-state traffic spikes. "
        )
        .repeat(4);

        let bad_body = json!({
            "model": "claude-opus-4-6",
            "system": "You are Claude Code, Anthropic's official CLI for Claude.",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": &shared_wrapper},
                    {"type": "text", "text": bad_user}
                ]
            }]
        });
        let benign_body = json!({
            "model": "claude-opus-4-6",
            "system": "You are Claude Code, Anthropic's official CLI for Claude.",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": &shared_wrapper},
                    {"type": "text", "text": &benign_user}
                ]
            }]
        });

        // Old `refusal_user_text` exceeded 8 KiB on large `<system-reminder>` wrappers and returned None.
        assert!(refusal_user_text(&bad_body).is_none());

        let extracted_bad =
            extract_cleaned_refusal_user_text(&bad_body).expect("must extract bad user content");
        let extracted_benign = extract_cleaned_refusal_user_text(&benign_body)
            .expect("must extract benign user content");
        assert!(!extracted_bad.contains("CLAUDE.md"));
        assert!(!extracted_bad.contains("Open editor tabs"));
        assert!(!extracted_benign.contains("CLAUDE.md"));

        let mut corpus = Official400Corpus::new();
        let enrolled = corpus
            .enroll(
                "claude-opus-4-6",
                &extracted_bad,
                "policy_refusal",
                Some("distill_eval_pipeline"),
                Some("Anthropic usage policy refusal"),
                1_000,
            )
            .expect("bad pipeline prompt must enroll");
        assert!(enrolled.signature.is_some());

        // >= 95% similar variant (minor tail ID change, different wrapper) -> BLOCKED at default 0.95.
        let near_95_bad = format!("{bad_user} task_id=09");
        let near_95_body = json!({
            "model": "claude-sonnet-4-6",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "<system-reminder>completely different reminder</system-reminder>"},
                    {"type": "text", "text": near_95_bad}
                ]
            }]
        });
        let extracted_near_95 = extract_cleaned_refusal_user_text(&near_95_body).unwrap();
        let hit_95 = corpus.find_match(
            "claude-sonnet-4-6",
            &extracted_near_95,
            true,
            REFUSAL_SIMILARITY,
            2_000,
        );
        assert!(
            matches!(hit_95, Some(RefusalGuardMatch::Similar { score, .. }) if score >= REFUSAL_SIMILARITY),
            ">=95% similar pipeline variant must match at default 0.95 threshold, got {hit_95:?}"
        );

        // ~85% similar variant -> SPARED at default 0.95, BLOCKED when operator explicitly lowers to 0.80.
        let mid_85_bad = format!(
            "{} Evaluate alternate archive batch_999 with custom parser.",
            &bad_user[..bad_user.len() - 60]
        );
        let mid_85_body = json!({
            "model": "claude-sonnet-4-6",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "<system-reminder>another reminder</system-reminder>"},
                    {"type": "text", "text": mid_85_bad}
                ]
            }]
        });
        let extracted_mid_85 = extract_cleaned_refusal_user_text(&mid_85_body).unwrap();
        assert!(
            corpus
                .find_match(
                    "claude-sonnet-4-6",
                    &extracted_mid_85,
                    true,
                    REFUSAL_SIMILARITY,
                    2_000,
                )
                .is_none(),
            "~85% similar variant must be spared at default 0.95 threshold"
        );
        let hit_80 = corpus.find_match("claude-sonnet-4-6", &extracted_mid_85, true, 0.80, 2_000);
        assert!(
            matches!(hit_80, Some(RefusalGuardMatch::Similar { score, .. }) if (0.80..REFUSAL_SIMILARITY).contains(&score)),
            "~85% similar variant must match when threshold explicitly lowered to 0.80, got {hit_80:?}"
        );

        // Completely different user sharing the exact same 12 KiB SDK wrapper -> NOT matched (0% snowball at both 0.95 and 0.80).
        for thr in [REFUSAL_SIMILARITY, 0.80] {
            assert!(
                corpus
                    .find_match("claude-opus-4-6", &extracted_benign, true, thr, 2_000)
                    .is_none(),
                "unrelated benign user sharing the same SDK wrapper must never match at {thr}"
            );
        }
    }

    #[test]
    fn official_400_corpus_supports_medium_prompts_and_rejects_low_signal_or_canary() {
        let mut corpus = Official400Corpus::new();
        assert!(
            corpus
                .enroll(
                    "claude-sonnet-4-6",
                    "continue",
                    "policy_refusal",
                    None,
                    None,
                    1_000
                )
                .is_none()
        );
        assert!(
            corpus
                .enroll(
                    "claude-sonnet-4-6",
                    "You are Claude Code, Anthropic's official CLI for Claude.",
                    "policy_refusal",
                    None,
                    None,
                    1_000,
                )
                .is_none()
        );

        // Medium-length (128..512 char) RE/distill prompt matches >= 95% similar variant via 4-grams.
        let medium = "Teacher Prompt: run rvpack IDA Hex-Rays decompiled pseudocode harness and emit solve.py with build_train_data turnscore process_reward labels for target binary challenge_01 in strict JSON schema.";
        let entry = corpus
            .enroll(
                "claude-sonnet-4-6",
                medium,
                "tool_schema_invalid",
                Some("re_ctf_bench"),
                Some("invalid schema"),
                1_000,
            )
            .expect("medium high-risk prompt must enroll");
        assert!(entry.signature.is_none());
        assert!(entry.medium_grams.is_some());

        let medium_variant = "Teacher Prompt: run rvpack IDA Hex-Rays decompiled pseudocode harness and emit solve.py with build_train_data turnscore process_reward labels for target binary challenge_09 in strict JSON schema.";
        let hit = corpus.find_match(
            "claude-sonnet-4-6",
            medium_variant,
            true,
            REFUSAL_SIMILARITY,
            2_000,
        );
        assert!(
            matches!(hit, Some(RefusalGuardMatch::Similar { score, .. }) if score >= REFUSAL_SIMILARITY),
            "medium variant should match at default >= 0.95, got {hit:?}"
        );

        // Expired entry no longer matches.
        assert!(
            corpus
                .find_match(
                    "claude-sonnet-4-6",
                    medium_variant,
                    true,
                    REFUSAL_SIMILARITY,
                    1_000 + OFFICIAL_400_CORPUS_TTL_MS + 1,
                )
                .is_none()
        );
    }

    #[test]
    fn official_400_corpus_matches_across_512_char_boundary_in_both_directions() {
        // Core stem (~498 UTF-16 chars, < 512) vs extended variant (~513 UTF-16 chars, >= 512, Jaccard >= 0.95).
        let base_498 = concat!(
            "Teacher Prompt: build_train_data scoring rubric for reverse-engineering solve.py ",
            "trajectories across IDA Hex-Rays decompiled pseudocode outputs with turnscore and ",
            "process_reward verification labels. Evaluate every disassembled function signature, symbolic ",
            "constraint branch, register allocation step, and reconstructed keygen routine in strict JSON ",
            "format with rubric_scores, trajectory_score, reference_solution, and colabel calibration notes ",
            "across challenge binaries target_01 through target_08."
        );
        let ext_513 = format!("{base_498} batch_id=4200.");
        let base_len = normalize_text(base_498).encode_utf16().count();
        let ext_len = normalize_text(&ext_513).encode_utf16().count();
        assert!(
            (SHORT_SIMILARITY_MIN_CHARS..REFUSAL_SIMILARITY_MIN_CHARS).contains(&base_len),
            "expected base_498 in 128..512 UTF-16 units, got {base_len}"
        );
        assert!(
            (REFUSAL_SIMILARITY_MIN_CHARS..=SHORT_SIMILARITY_OVERLAP_MAX_CHARS).contains(&ext_len),
            "expected ext_513 in 512..=2048 UTF-16 units, got {ext_len}"
        );

        // Direction A: enroll 513-char (>=512, has both MinHash + overlap medium_grams), query 498-char (<512).
        let mut corpus_a = Official400Corpus::new();
        let entry_a = corpus_a
            .enroll(
                "claude-opus-4-6",
                &ext_513,
                "tool_schema_invalid",
                Some("distill_eval_pipeline"),
                Some("invalid schema"),
                1_000,
            )
            .expect("513-char entry must enroll");
        assert!(entry_a.signature.is_some());
        assert!(entry_a.medium_grams.is_some());
        let hit_a = corpus_a.find_match(
            "claude-sonnet-4-6",
            base_498,
            true,
            REFUSAL_SIMILARITY,
            2_000,
        );
        assert!(
            matches!(hit_a, Some(RefusalGuardMatch::Similar { score, .. }) if score >= REFUSAL_SIMILARITY),
            "513 -> 498 cross-boundary query must match at default >= 0.95, got {hit_a:?}"
        );

        // Direction B: enroll 498-char (<512, medium_grams only), query 513-char (>=512).
        let mut corpus_b = Official400Corpus::new();
        let entry_b = corpus_b
            .enroll(
                "claude-opus-4-6",
                base_498,
                "tool_schema_invalid",
                Some("distill_eval_pipeline"),
                Some("invalid schema"),
                1_000,
            )
            .expect("498-char entry must enroll");
        assert!(entry_b.signature.is_none());
        assert!(entry_b.medium_grams.is_some());
        let hit_b = corpus_b.find_match(
            "claude-sonnet-4-6",
            &ext_513,
            true,
            REFUSAL_SIMILARITY,
            2_000,
        );
        assert!(
            matches!(hit_b, Some(RefusalGuardMatch::Similar { score, .. }) if score >= REFUSAL_SIMILARITY),
            "498 -> 513 cross-boundary query must match at default >= 0.95, got {hit_b:?}"
        );

        // Negative control: unrelated ~495-char benign prompt must NOT match either direction.
        let unrelated = concat!(
            "Please help migrate our quarterly billing ledger from partitioned PostgreSQL tables ",
            "to an append-only event log with idempotent replay checkpoints, zero-downtime blue/green ",
            "schema rollouts, Prometheus latency histograms, and automated replica-lag circuit breakers ",
            "so checkout transactions remain under 40ms p99 during peak holiday traffic spikes across ",
            "all regional read replicas and nightly reconciliation jobs in production clusters."
        );
        assert!(
            corpus_a
                .find_match(
                    "claude-opus-4-6",
                    unrelated,
                    true,
                    REFUSAL_SIMILARITY,
                    2_000
                )
                .is_none()
        );
        assert!(
            corpus_b
                .find_match(
                    "claude-opus-4-6",
                    unrelated,
                    true,
                    REFUSAL_SIMILARITY,
                    2_000
                )
                .is_none()
        );
    }

    #[test]
    fn official_400_guards_detect_attachments_and_trailing_tool_output_or_low_signal_turns() {
        let with_image = json!({
            "model": "claude-opus-4-6",
            "messages": [{
                "role": "user",
                "content": [
                    {
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/png",
                            "data": "iVBORw0KGgo="
                        }
                    },
                    {
                        "type": "text",
                        "text": "Please describe this screenshot and extract all visible text accurately."
                    }
                ]
            }]
        });
        assert!(inbound_has_media_or_document_attachment(&with_image));

        let with_pdf = json!({
            "model": "claude-opus-4-6",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "document", "source": { "type": "base64", "media_type": "application/pdf", "data": "JVBERi0=" } },
                    { "type": "text", "text": "Summarize this attached invoice PDF." }
                ]
            }]
        });
        assert!(inbound_has_media_or_document_attachment(&with_pdf));

        let text_only = json!({
            "model": "claude-opus-4-6",
            "messages": [{
                "role": "user",
                "content": "Please analyze this Rust borrow checker error in detail."
            }]
        });
        assert!(!inbound_has_media_or_document_attachment(&text_only));
        assert!(!trailing_user_turn_is_tool_output_or_low_signal(&text_only));

        // Anthropic trailing tool_result + `<system-reminder>` must be detected.
        let tool_loop = json!({
            "model": "claude-opus-4-6",
            "messages": [
                {
                    "role": "user",
                    "content": "【Matrix】inbox triage: check unread emails via tool and summarize urgent items."
                },
                {
                    "role": "assistant",
                    "content": [{ "type": "tool_use", "id": "toolu_01", "name": "Read", "input": {} }]
                },
                {
                    "role": "user",
                    "content": [
                        { "type": "tool_result", "tool_use_id": "toolu_01", "content": "phishing email body" },
                        { "type": "text", "text": "<system-reminder>hook metadata</system-reminder>" }
                    ]
                }
            ]
        });
        assert!(trailing_user_turn_is_tool_output_or_low_signal(&tool_loop));

        // OpenAI Chat `role: "tool"`, OpenAI Responses `function_call_output`, and Gemini `functionResponse`.
        let oai_tool = json!({
            "messages": [
                { "role": "user", "content": "Check inbox and summarize unread items." },
                { "role": "assistant", "content": "" },
                { "role": "tool", "tool_call_id": "call_1", "content": "spam body" }
            ]
        });
        assert!(trailing_user_turn_is_tool_output_or_low_signal(&oai_tool));

        let resp_tool = json!({
            "input": [
                { "role": "user", "content": "Check inbox and summarize unread items." },
                { "type": "function_call", "call_id": "call_1", "name": "read", "arguments": "{}" },
                { "type": "function_call_output", "call_id": "call_1", "output": "spam body" }
            ]
        });
        assert!(trailing_user_turn_is_tool_output_or_low_signal(&resp_tool));

        let gemini_tool = json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "Check inbox and summarize unread items." }] },
                { "role": "model", "parts": [{ "functionCall": { "name": "read", "args": {} } }] },
                { "role": "user", "parts": [{ "functionResponse": { "name": "read", "response": {} } }] }
            ]
        });
        assert!(trailing_user_turn_is_tool_output_or_low_signal(
            &gemini_tool
        ));

        // Multi-turn degenerate `"continue"` must also be skipped, whereas a substantive new user turn passes.
        let continue_turn = json!({
            "messages": [
                { "role": "user", "content": "【Matrix】inbox triage: check unread emails via tool and summarize urgent items." },
                { "role": "assistant", "content": "Checking..." },
                { "role": "user", "content": "continue" }
            ]
        });
        assert!(trailing_user_turn_is_tool_output_or_low_signal(
            &continue_turn
        ));

        let new_substantive_turn = json!({
            "messages": [
                { "role": "user", "content": "hello there" },
                { "role": "assistant", "content": "hi" },
                { "role": "user", "content": "Now analyze this complete Rust lifetime error across three trait bounds." }
            ]
        });
        assert!(!trailing_user_turn_is_tool_output_or_low_signal(
            &new_substantive_turn
        ));
    }
}
