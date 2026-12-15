use crate::text_prepare::{normalize_text, strip_environment_section, strip_reminders};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

pub const REFUSAL_SIMILARITY: f64 = 0.9;
pub const REFUSAL_SIMILARITY_MIN_CHARS: usize = 512;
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
    let stripped = strip_environment_section(&strip_reminders(text));
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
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
            let expires_at_ms = parse_expires_at_ms(obj.get("expires_at"));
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

    // 1. Exact SHA-256 fingerprint match (both structured JSON fingerprint and raw normalized sha256)
    let fp = prompt_fingerprint(model, text);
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
        h.update(normalize_text(text).as_bytes());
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

    // 2. MinHash nearest-neighbor check
    if !similarity_enabled || index.signatures.is_empty() {
        return None;
    }
    let cleaned = clean_refusal_ask(text);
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
