use crate::text_prepare::{normalize_text, strip_environment_section, strip_reminders};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};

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
