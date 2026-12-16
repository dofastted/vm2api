//! Unified per-account format-preserving 8-round Feistel anonymization for
//! Anthropic/OpenAI tool IDs (`src/lib/identity/tool-id-mapping.mjs`).

use crate::crypto_util::{
    BigUint, hex_decode_32, hex_encode_lower, hkdf_sha256_32, hmac_sha256, sha256,
};
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::{HashMap, VecDeque};
use std::io::Write as _;
use std::sync::LazyLock;

const SEED_KEY_CACHE_MAX: usize = 256;
const TOOL_ID_CACHE_MAX: usize = 4096;

static SEED_KEY_CACHE: LazyLock<Mutex<HashMap<String, [u8; 32]>>> =
    LazyLock::new(|| Mutex::new(HashMap::with_capacity(64)));

type ToolIdCacheMap = HashMap<([u8; 32], bool, String), String>;

static TOOL_ID_CACHE: LazyLock<Mutex<ToolIdCacheMap>> =
    LazyLock::new(|| Mutex::new(HashMap::with_capacity(512)));

const BASE62_ALPHABET: &[u8; 62] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const BASE62_RADIX: u128 = 62;
const BASE62_HALF_LEN: usize = 11;
/// 62^11 = 52_036_560_683_837_093_888
const BASE62_HALF_MOD: u128 = 52_036_560_683_837_093_888;
const BASE62_TAIL_MOD: u32 = 62;
const FEISTEL_ROUNDS: usize = 8;

static STANDARD_TOOLU_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^((?:srv|mcp)?toolu_01)([0-9A-Za-z]{22})$").unwrap());
static FALLBACK_TOOLU_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(toolu_01|srvtoolu_01|mcptoolu_01|toolu_bdrk_|toolu_vrtx_|toolu_plugin_|toolu_patch_|srvtoolu_|mcptoolu_|toolu_|call_)([0-9A-Za-z_-]{4,128})$").unwrap()
});

pub const USE_BLOCK_TYPES: &[&str] = &["tool_use", "server_tool_use", "mcp_tool_use"];
pub const RESULT_BLOCK_TYPES: &[&str] = &[
    "tool_result",
    "mcp_tool_result",
    "web_search_tool_result",
    "code_execution_tool_result",
    "bash_code_execution_tool_result",
    "text_editor_code_execution_tool_result",
    "advisor_tool_result",
];

#[inline]
fn base62_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'Z' => Some(b - b'A' + 10),
        b'a'..=b'z' => Some(b - b'a' + 36),
        _ => None,
    }
}

/// Derive a 32-byte key from an account identifier and pepper via HKDF-SHA256
/// (matches `deriveAccountToolIdKey` in `tool-id-mapping.mjs`).
/// Maximum wire-safe tool name length before deterministic short-hash compaction
/// (leaves room for upstream namespace/prefix ceilings such as Anthropic 64B / Codex 64B).
pub const MAX_CANONICAL_WIRE_TOOL_NAME_LEN: usize = 59;

/// Maximum length accepted by Codex OAuth for tool `call_id` fields (`codex-proxy-rs/compat/chat.rs`).
pub const MAX_CODEX_CALL_ID_LEN: usize = 64;

/// Deterministically shortens an overlong `call_id` (`len > 64 && chars > 64`) to a Codex-safe
/// `call_<sha256_hex>` identifier (`<= 64` ASCII bytes), avoiding collisions with `used`.
pub fn shorten_codex_call_id(raw: &str, used: &mut std::collections::HashSet<String>) -> String {
    let digest = crate::crypto_util::sha256(raw.as_bytes());
    let mut base = String::with_capacity(5 + 64);
    base.push_str("call_");
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut base, "{b:02x}");
    }
    let mut candidate = base[..base.len().min(MAX_CODEX_CALL_ID_LEN)].to_owned();
    let mut index = 0usize;
    while !used.insert(candidate.clone()) {
        index += 1;
        let suffix = format!("_{index}");
        let prefix_len = MAX_CODEX_CALL_ID_LEN.saturating_sub(suffix.len());
        candidate = format!("{}{suffix}", &base[..base.len().min(prefix_len)]);
    }
    candidate
}

/// True when `name` already fits within `max_len` and contains only `[A-Za-z0-9_-]`.
#[inline]
pub fn is_valid_canonical_wire_tool_name(name: &str, max_len: usize) -> bool {
    !name.is_empty()
        && name.len() <= max_len
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Saltless deterministic short-hash mapper for tool names exceeding `max_len` (default 59)
/// or containing characters outside `[A-Za-z0-9_-]`.
/// Produces `<clean_prefix>__<12hex>` (with deterministic `_2`, `_3` collision disambiguation
/// when `used_names` is supplied) so callers can register `(raw_name, mapped)` into `AttemptIdMap`
/// for lossless bidirectional round-tripping across request/response/history turns.
pub fn map_long_or_invalid_tool_name(
    raw_name: &str,
    max_len: usize,
    mut used_names: Option<&mut std::collections::HashSet<String>>,
) -> String {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let effective_max = max_len.max(16);
    if is_valid_canonical_wire_tool_name(trimmed, effective_max) {
        if let Some(ref mut used) = used_names {
            if !used.contains(trimmed) {
                used.insert(trimmed.to_owned());
                return trimmed.to_owned();
            }
        } else {
            return trimmed.to_owned();
        }
    }

    let digest = crate::crypto_util::sha256(trimmed.as_bytes());
    let hash12 = crate::crypto_util::hex_encode_lower(&digest[..6]);
    let mut clean = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
            clean.push(ch);
        } else {
            clean.push('_');
        }
    }
    if clean.is_empty() {
        clean.push_str("tool");
    }
    let prefix_budget = effective_max.saturating_sub(14).max(1);
    let prefix = if clean.len() > prefix_budget {
        &clean[..prefix_budget]
    } else {
        clean.as_str()
    };
    let mut candidate = format!("{prefix}__{hash12}");
    if let Some(ref mut used) = used_names {
        let mut suffix_n = 2usize;
        while used.contains(&candidate) {
            let tail = format!("__{hash12}_{suffix_n}");
            suffix_n += 1;
            let keep = effective_max.saturating_sub(tail.len()).max(1);
            let p = if clean.len() > keep {
                &clean[..keep]
            } else {
                clean.as_str()
            };
            candidate = format!("{p}{tail}");
        }
        used.insert(candidate.clone());
    }
    candidate
}

pub fn derive_account_tool_id_key(account_key: &str, pepper: Option<&str>) -> Option<[u8; 32]> {
    let acct = account_key.trim();
    if acct.is_empty() {
        return None;
    }
    let secret = pepper
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("kin-tool-id-default-pepper-v1");
    let info = format!("acct:{acct}");
    Some(hkdf_sha256_32(
        secret.as_bytes(),
        b"kin-tool-id-seed-hkdf-v1",
        info.as_bytes(),
    ))
}

/// Derive a 64-char hex seed string for a slot (matches `resolveSlotToolIdSeed`).
pub fn resolve_slot_tool_id_seed(
    profile_seed: Option<&str>,
    account_id: Option<&str>,
    vm_id: Option<&str>,
    pepper: Option<&str>,
) -> Option<String> {
    if let Some(s) = profile_seed.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_owned());
    }
    let clean_acct = account_id.map(str::trim).unwrap_or("");
    let clean_vm = vm_id.map(str::trim).unwrap_or("");
    if clean_acct.is_empty() && clean_vm.is_empty() {
        return None;
    }
    let secret = pepper
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("kin-tool-id-default-pepper-v1");
    let info = if !clean_acct.is_empty() {
        format!("acct:{clean_acct}|vm:{clean_vm}")
    } else {
        format!("vm:{clean_vm}")
    };
    let derived = hkdf_sha256_32(
        secret.as_bytes(),
        b"kin-tool-id-seed-hkdf-v1",
        info.as_bytes(),
    );
    Some(hex_encode_lower(&derived))
}

/// Normalize a seed string into a 32-byte key buffer (matches `seedBuffer`).
pub fn seed_to_key(seed: &str) -> Option<[u8; 32]> {
    let clean = seed.trim();
    if clean.is_empty() {
        return None;
    }
    if let Some(key) = hex_decode_32(clean) {
        return Some(key);
    }
    {
        let cache = SEED_KEY_CACHE.lock();
        if let Some(&key) = cache.get(clean) {
            return Some(key);
        }
    }
    let preimage = format!("kin-tool-seed-v1:{clean}");
    let derived = sha256(preimage.as_bytes());
    {
        let mut cache = SEED_KEY_CACHE.lock();
        if cache.len() >= SEED_KEY_CACHE_MAX {
            cache.clear();
        }
        cache.insert(clean.to_owned(), derived);
    }
    Some(derived)
}

fn round_prf_u128(
    key: &[u8; 32],
    domain: &str,
    round: usize,
    right_val: u128,
    modulus: u128,
) -> u128 {
    let digest = if domain.len() <= 96 {
        let mut buf = [0u8; 160];
        let mut cursor = std::io::Cursor::new(&mut buf[..]);
        let _ = write!(cursor, "{domain}|r={round}|{right_val:x}");
        let len = cursor.position() as usize;
        hmac_sha256(key, &buf[..len])
    } else {
        let msg = format!("{domain}|r={round}|{right_val:x}");
        hmac_sha256(key, msg.as_bytes())
    };
    let mut rem = 0u128;
    for &b in &digest {
        rem = ((rem << 8) | (b as u128)) % modulus;
    }
    rem
}

fn feistel_encrypt_u128(
    key: &[u8; 32],
    domain: &str,
    mut l: u128,
    mut r: u128,
    modulus: u128,
) -> (u128, u128) {
    for round in 0..FEISTEL_ROUNDS {
        let f = round_prf_u128(key, domain, round, r, modulus);
        let next_l = r;
        let next_r = (l + f) % modulus;
        l = next_l;
        r = next_r;
    }
    (l, r)
}

fn feistel_decrypt_u128(
    key: &[u8; 32],
    domain: &str,
    mut l: u128,
    mut r: u128,
    modulus: u128,
) -> (u128, u128) {
    for round in (0..FEISTEL_ROUNDS).rev() {
        let f = round_prf_u128(key, domain, round, l, modulus);
        let prev_r = l;
        let prev_l = if r >= f { r - f } else { r + modulus - f };
        l = prev_l;
        r = prev_r;
    }
    (l, r)
}

fn decode_base62_u128(slice: &[u8]) -> Option<u128> {
    let mut acc = 0u128;
    for &b in slice {
        let d = base62_digit(b)? as u128;
        acc = acc * BASE62_RADIX + d;
    }
    Some(acc)
}

fn encode_base62_u128(mut num: u128, len: usize, out: &mut Vec<u8>) {
    let start = out.len();
    out.resize(start + len, b'0');
    for i in (0..len).rev() {
        out[start + i] = BASE62_ALPHABET[(num % BASE62_RADIX) as usize];
        num /= BASE62_RADIX;
    }
}

fn round_prf_big(
    key: &[u8; 32],
    domain: &str,
    round: usize,
    right_val: &BigUint,
    modulus: &BigUint,
) -> BigUint {
    let msg = format!("{domain}|r={round}|{}", right_val.to_lower_hex());
    let digest = hmac_sha256(key, msg.as_bytes());
    BigUint::from_be_bytes(&digest).rem(modulus)
}

fn feistel_encrypt_big(
    key: &[u8; 32],
    domain: &str,
    mut l: BigUint,
    mut r: BigUint,
    modulus: &BigUint,
) -> (BigUint, BigUint) {
    for round in 0..FEISTEL_ROUNDS {
        let f = round_prf_big(key, domain, round, &r, modulus);
        let next_r = l.add_mod(&f, modulus);
        l = r;
        r = next_r;
    }
    (l, r)
}

fn feistel_decrypt_big(
    key: &[u8; 32],
    domain: &str,
    mut l: BigUint,
    mut r: BigUint,
    modulus: &BigUint,
) -> (BigUint, BigUint) {
    for round in (0..FEISTEL_ROUNDS).rev() {
        let f = round_prf_big(key, domain, round, &l, modulus);
        let prev_l = r.sub_mod(&f, modulus);
        r = l;
        l = prev_l;
    }
    (l, r)
}

fn decode_digits_big(digits: &[u8]) -> BigUint {
    let mut acc = BigUint::zero();
    for &d in digits {
        acc.mul_add_u32(62, d as u32);
    }
    acc
}

fn encode_digits_big(val: &BigUint, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut cur = val.clone();
    for i in (0..len).rev() {
        let (q, r) = cur.div_rem_u32(62);
        out[i] = r as u8;
        cur = q;
    }
    out
}

struct FallbackParsed<'a> {
    prefix: &'a str,
    chars: Vec<u8>,
    positions: Vec<usize>,
    digits: Vec<u8>,
    has_punctuation: bool,
}

fn parse_fallback_tool_id(raw_id: &str) -> Option<FallbackParsed<'_>> {
    let caps = FALLBACK_TOOLU_RE.captures(raw_id)?;
    let prefix = caps.get(1)?.as_str();
    let body = caps.get(2)?.as_str().as_bytes();
    let mut positions = Vec::with_capacity(body.len());
    let mut digits = Vec::with_capacity(body.len());
    for (i, &b) in body.iter().enumerate() {
        if let Some(d) = base62_digit(b) {
            positions.push(i);
            digits.push(d);
        }
    }
    if digits.len() < 8 {
        return None;
    }
    let has_punctuation = positions.len() != body.len();
    Some(FallbackParsed {
        prefix,
        chars: body.to_vec(),
        positions,
        digits,
        has_punctuation,
    })
}

pub fn is_permutable_tool_id(raw_id: &str) -> bool {
    if raw_id.is_empty() || raw_id.len() > 160 {
        return false;
    }
    STANDARD_TOOLU_RE.is_match(raw_id) || parse_fallback_tool_id(raw_id).is_some()
}

fn transform_tool_use_id(key: &[u8; 32], raw_id: &str, encrypt: bool) -> String {
    if raw_id.is_empty() {
        return String::new();
    }
    let cache_key = (*key, encrypt, raw_id.to_owned());
    {
        let cache = TOOL_ID_CACHE.lock();
        if let Some(hit) = cache.get(&cache_key) {
            return hit.clone();
        }
    }
    let computed = transform_tool_use_id_uncached(key, raw_id, encrypt);
    {
        let mut cache = TOOL_ID_CACHE.lock();
        if cache.len() >= TOOL_ID_CACHE_MAX {
            cache.clear();
        }
        cache.insert(cache_key, computed.clone());
    }
    computed
}

fn transform_tool_use_id_uncached(key: &[u8; 32], raw_id: &str, encrypt: bool) -> String {
    if let Some(caps) = STANDARD_TOOLU_RE.captures(raw_id) {
        let prefix = caps.get(1).unwrap().as_str();
        let payload = caps.get(2).unwrap().as_str().as_bytes();
        if let (Some(left), Some(right)) = (
            decode_base62_u128(&payload[..BASE62_HALF_LEN]),
            decode_base62_u128(&payload[BASE62_HALF_LEN..]),
        ) {
            let domain = format!("toolu01-b62-v1|{prefix}");
            let (out_l, out_r) = if encrypt {
                feistel_encrypt_u128(key, &domain, left, right, BASE62_HALF_MOD)
            } else {
                feistel_decrypt_u128(key, &domain, left, right, BASE62_HALF_MOD)
            };
            let mut out = Vec::with_capacity(prefix.len() + 22);
            out.extend_from_slice(prefix.as_bytes());
            encode_base62_u128(out_l, BASE62_HALF_LEN, &mut out);
            encode_base62_u128(out_r, BASE62_HALF_LEN, &mut out);
            return String::from_utf8(out).unwrap_or_else(|_| raw_id.to_owned());
        }
        return raw_id.to_owned();
    }

    let Some(parsed) = parse_fallback_tool_id(raw_id) else {
        return raw_id.to_owned();
    };
    let n = parsed.digits.len();
    let half_len = n / 2;
    let has_odd_tail = n % 2 == 1;
    let modulus = BigUint::pow_u32(62, half_len);
    let pos_tag = if parsed.has_punctuation {
        let joined = parsed
            .positions
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(",");
        format!("p={joined}")
    } else {
        "dense".to_owned()
    };
    let domain = format!("toolu-b62-fb-v1|{}|n={n}|{pos_tag}", parsed.prefix);

    let left = decode_digits_big(&parsed.digits[..half_len]);
    let right = decode_digits_big(&parsed.digits[half_len..half_len * 2]);

    if !has_odd_tail {
        let mut cur_l = left;
        let mut cur_r = right;
        loop {
            let (nl, nr) = if encrypt {
                feistel_encrypt_big(key, &domain, cur_l, cur_r, &modulus)
            } else {
                feistel_decrypt_big(key, &domain, cur_l, cur_r, &modulus)
            };
            cur_l = nl;
            cur_r = nr;
            let mut out_digits = encode_digits_big(&cur_l, half_len);
            out_digits.extend(encode_digits_big(&cur_r, half_len));
            let mut out_chars = parsed.chars.clone();
            for i in 0..n {
                out_chars[parsed.positions[i]] = BASE62_ALPHABET[out_digits[i] as usize];
            }
            let candidate = format!(
                "{}{}",
                parsed.prefix,
                std::str::from_utf8(&out_chars).unwrap_or("")
            );
            if !(!parsed.has_punctuation && n == 24 && STANDARD_TOOLU_RE.is_match(&candidate)) {
                return candidate;
            }
        }
    }

    let tail_val = parsed.digits[n - 1] as u32;
    let tail_mod = BigUint::from_u64(BASE62_TAIL_MOD as u64);
    let tail_domain = format!("{domain}|tail");
    let (out_l, out_r, out_tail) = if encrypt {
        let (ol, or) = feistel_encrypt_big(key, &domain, left, right, &modulus);
        let combined = ol.mul(&modulus).add(&or);
        let shift = round_prf_big(key, &tail_domain, 0, &combined, &tail_mod).to_u64_lossy() as u32;
        let ot = (tail_val + shift) % BASE62_TAIL_MOD;
        (ol, or, ot as u8)
    } else {
        let combined = left.mul(&modulus).add(&right);
        let shift = round_prf_big(key, &tail_domain, 0, &combined, &tail_mod).to_u64_lossy() as u32;
        let ot = (tail_val + BASE62_TAIL_MOD - (shift % BASE62_TAIL_MOD)) % BASE62_TAIL_MOD;
        let (ol, or) = feistel_decrypt_big(key, &domain, left, right, &modulus);
        (ol, or, ot as u8)
    };

    let mut out_digits = encode_digits_big(&out_l, half_len);
    out_digits.extend(encode_digits_big(&out_r, half_len));
    out_digits.push(out_tail);
    let mut out_chars = parsed.chars;
    for i in 0..n {
        out_chars[parsed.positions[i]] = BASE62_ALPHABET[out_digits[i] as usize];
    }
    format!(
        "{}{}",
        parsed.prefix,
        std::str::from_utf8(&out_chars).unwrap_or("")
    )
}

/// Forward-map a canonical/public `tool_use.id` into the target account's Feistel space.
pub fn map_tool_use_id_for_account(seed: &str, tool_id: &str) -> String {
    match seed_to_key(seed) {
        Some(key) => transform_tool_use_id(&key, tool_id, true),
        None => tool_id.to_owned(),
    }
}

/// Reverse-map an upstream account's `tool_use.id` back into canonical/public ID space.
pub fn unmap_tool_use_id_from_account(seed: &str, upstream_tool_id: &str) -> String {
    match seed_to_key(seed) {
        Some(key) => transform_tool_use_id(&key, upstream_tool_id, false),
        None => upstream_tool_id.to_owned(),
    }
}

pub fn is_tool_use_block_type(block_type: &str) -> bool {
    USE_BLOCK_TYPES.contains(&block_type)
}

pub fn is_result_block_type(block_type: &str) -> bool {
    RESULT_BLOCK_TYPES.contains(&block_type)
}

fn rewrite_id_array_in_place(arr: &mut [Value], key: &[u8; 32], encrypt: bool) -> bool {
    let mut changed = false;
    for item in arr.iter_mut() {
        if let Some(s) = item.as_str() {
            let mapped = transform_tool_use_id(key, s, encrypt);
            if mapped != s {
                *item = Value::String(mapped);
                changed = true;
            }
        }
    }
    changed
}

fn rewrite_guard_in_place(guard: &mut Map<String, Value>, key: &[u8; 32], encrypt: bool) -> bool {
    let mut changed = false;
    if let Some(arr) = guard.get_mut("tool_use_ids").and_then(Value::as_array_mut) {
        changed |= rewrite_id_array_in_place(arr, key, encrypt);
    }
    if let Some(prior) = guard
        .get_mut("classifier_context")
        .and_then(Value::as_object_mut)
        .and_then(|c| c.get_mut("prior_turn_context"))
        .and_then(Value::as_array_mut)
    {
        for turn in prior.iter_mut() {
            if let Some(arr) = turn
                .as_object_mut()
                .and_then(|o| o.get_mut("tool_use_ids"))
                .and_then(Value::as_array_mut)
            {
                changed |= rewrite_id_array_in_place(arr, key, encrypt);
            }
        }
    }
    changed
}

fn rewrite_safeguard_results_in_place(
    results: &mut [Value],
    key: &[u8; 32],
    encrypt: bool,
) -> bool {
    let mut changed = false;
    for entry in results.iter_mut() {
        let Some(obj) = entry.as_object_mut() else {
            continue;
        };
        if let Some(arr) = obj.get_mut("tool_use_ids").and_then(Value::as_array_mut) {
            changed |= rewrite_id_array_in_place(arr, key, encrypt);
        }
        if let Some(tool_uses) = obj
            .get_mut("status")
            .and_then(Value::as_object_mut)
            .and_then(|s| s.get_mut("tool_uses"))
            .and_then(Value::as_object_mut)
        {
            let needs_remap = tool_uses
                .keys()
                .any(|k| transform_tool_use_id(key, k, encrypt) != *k);
            if needs_remap {
                let old = std::mem::take(tool_uses);
                for (k, v) in old {
                    let mapped = transform_tool_use_id(key, &k, encrypt);
                    tool_uses.insert(mapped, v);
                }
                changed = true;
            }
        }
    }
    changed
}

pub fn rewrite_safeguard_tool_ids_in_place(
    body: &mut Map<String, Value>,
    key: &[u8; 32],
    encrypt: bool,
) -> bool {
    let mut changed = false;
    if let Some(guard) = body.get_mut("guard").and_then(Value::as_object_mut) {
        changed |= rewrite_guard_in_place(guard, key, encrypt);
    }
    if let Some(safeguards) = body.get_mut("safeguards").and_then(Value::as_array_mut) {
        for sg in safeguards.iter_mut() {
            if let Some(obj) = sg.as_object_mut() {
                changed |= rewrite_guard_in_place(obj, key, encrypt);
            }
        }
    }
    if let Some(results) = body
        .get_mut("safeguard_results")
        .and_then(Value::as_array_mut)
    {
        changed |= rewrite_safeguard_results_in_place(results, key, encrypt);
    }
    if let Some(results) = body
        .get_mut("delta")
        .and_then(Value::as_object_mut)
        .and_then(|d| d.get_mut("safeguard_results"))
        .and_then(Value::as_array_mut)
    {
        changed |= rewrite_safeguard_results_in_place(results, key, encrypt);
    }
    changed
}

fn rewrite_content_blocks_in_place(blocks: &mut [Value], key: &[u8; 32], encrypt: bool) -> bool {
    let mut changed = false;
    for block in blocks.iter_mut() {
        let Some(obj) = block.as_object_mut() else {
            continue;
        };
        let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "thinking" || ty == "redacted_thinking" {
            continue;
        }
        if is_tool_use_block_type(ty) {
            if let Some(id) = obj.get("id").and_then(Value::as_str) {
                let mapped = transform_tool_use_id(key, id, encrypt);
                if mapped != id {
                    obj.insert("id".to_owned(), Value::String(mapped));
                    changed = true;
                }
            }
        }
        if let Some(tuid) = obj.get("tool_use_id").and_then(Value::as_str) {
            let mapped = transform_tool_use_id(key, tuid, encrypt);
            if mapped != tuid {
                obj.insert("tool_use_id".to_owned(), Value::String(mapped));
                changed = true;
            }
        }
        if let Some(puid) = obj.get("parent_tool_use_id").and_then(Value::as_str) {
            let mapped = transform_tool_use_id(key, puid, encrypt);
            if mapped != puid {
                obj.insert("parent_tool_use_id".to_owned(), Value::String(mapped));
                changed = true;
            }
        }
        if let Some(nested) = obj.get_mut("content").and_then(Value::as_array_mut) {
            changed |= rewrite_content_blocks_in_place(nested, key, encrypt);
        }
    }
    changed
}

/// Mutate an Anthropic request body in-place to map all tool IDs into `seed`'s Feistel space.
/// Never touches `thinking` or `redacted_thinking` blocks.
pub fn rewrite_request_tool_ids_in_place(body: &mut Value, seed: &str) -> bool {
    let Some(key) = seed_to_key(seed) else {
        return false;
    };
    let Some(obj) = body.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in messages.iter_mut() {
            let Some(mobj) = msg.as_object_mut() else {
                continue;
            };
            if let Some(puid) = mobj.get("parent_tool_use_id").and_then(Value::as_str) {
                let mapped = transform_tool_use_id(&key, puid, true);
                if mapped != puid {
                    mobj.insert("parent_tool_use_id".to_owned(), Value::String(mapped));
                    changed = true;
                }
            }
            if let Some(blocks) = mobj.get_mut("content").and_then(Value::as_array_mut) {
                changed |= rewrite_content_blocks_in_place(blocks, &key, true);
            }
        }
    }
    changed |= rewrite_safeguard_tool_ids_in_place(obj, &key, true);
    changed
}

/// Reverse-map tool IDs inside a single parsed SSE event JSON object in-place
/// (supports both Feistel seed decryption and explicit `id_map` overrides).
pub fn restore_tool_ids_in_event(
    event: &mut Value,
    feistel_seed: Option<&str>,
    explicit_map: Option<&std::collections::BTreeMap<String, String>>,
) -> bool {
    let key = feistel_seed.and_then(seed_to_key);
    let has_map = explicit_map.is_some_and(|m| !m.is_empty());
    if key.is_none() && !has_map {
        return false;
    }
    let Some(obj) = event.as_object_mut() else {
        return false;
    };
    let decode = |raw: &str| -> String {
        if let Some(map) = explicit_map {
            if let Some(mapped) = map.get(raw) {
                return mapped.clone();
            }
        }
        if let Some(ref k) = key {
            return transform_tool_use_id(k, raw, false);
        }
        raw.to_owned()
    };

    let mut changed = false;
    if let Some(puid) = obj.get("parent_tool_use_id").and_then(Value::as_str) {
        let decoded = decode(puid);
        if decoded != puid {
            obj.insert("parent_tool_use_id".to_owned(), Value::String(decoded));
            changed = true;
        }
    }

    let ty = obj
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    match ty.as_str() {
        "content_block_start" => {
            if let Some(cb) = obj.get_mut("content_block").and_then(Value::as_object_mut) {
                changed |= restore_block_obj(cb, &decode, key.as_ref());
            }
        }
        "message_delta" => {
            if let Some(ref k) = key {
                changed |= rewrite_safeguard_tool_ids_in_place(obj, k, false);
            }
        }
        "message_start" => {
            if let Some(msg) = obj.get_mut("message").and_then(Value::as_object_mut) {
                if let Some(puid) = msg.get("parent_tool_use_id").and_then(Value::as_str) {
                    let decoded = decode(puid);
                    if decoded != puid {
                        msg.insert("parent_tool_use_id".to_owned(), Value::String(decoded));
                        changed = true;
                    }
                }
                if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
                    changed |= restore_blocks_slice(blocks, &decode, key.as_ref());
                }
            }
        }
        "message" => {
            if let Some(blocks) = obj.get_mut("content").and_then(Value::as_array_mut) {
                changed |= restore_blocks_slice(blocks, &decode, key.as_ref());
            }
            if let Some(ref k) = key {
                changed |= rewrite_safeguard_tool_ids_in_place(obj, k, false);
            }
        }
        _ => {}
    }
    changed
}

fn restore_block_obj(
    cb: &mut Map<String, Value>,
    decode: &impl Fn(&str) -> String,
    key: Option<&[u8; 32]>,
) -> bool {
    let ty = cb.get("type").and_then(Value::as_str).unwrap_or("");
    if ty == "thinking" || ty == "redacted_thinking" {
        return false;
    }
    let mut changed = false;
    if is_tool_use_block_type(ty) {
        if let Some(id) = cb.get("id").and_then(Value::as_str) {
            let decoded = decode(id);
            if decoded != id {
                cb.insert("id".to_owned(), Value::String(decoded));
                changed = true;
            }
        }
    }
    if let Some(tuid) = cb.get("tool_use_id").and_then(Value::as_str) {
        let decoded = decode(tuid);
        if decoded != tuid {
            cb.insert("tool_use_id".to_owned(), Value::String(decoded));
            changed = true;
        }
    }
    if let Some(puid) = cb.get("parent_tool_use_id").and_then(Value::as_str) {
        let decoded = decode(puid);
        if decoded != puid {
            cb.insert("parent_tool_use_id".to_owned(), Value::String(decoded));
            changed = true;
        }
    }
    if let Some(nested) = cb.get_mut("content").and_then(Value::as_array_mut) {
        changed |= restore_blocks_slice(nested, decode, key);
    }
    changed
}

fn restore_blocks_slice(
    blocks: &mut [Value],
    decode: &impl Fn(&str) -> String,
    key: Option<&[u8; 32]>,
) -> bool {
    let mut changed = false;
    for blk in blocks.iter_mut() {
        if let Some(obj) = blk.as_object_mut() {
            changed |= restore_block_obj(obj, decode, key);
        }
    }
    changed
}

/// Bounded LRU tracker recording which upstream account minted each public `toolu_*` ID.
#[derive(Debug)]
pub struct ToolIdOwnerTracker {
    max_entries: usize,
    owners: HashMap<String, String>,
    order: VecDeque<String>,
}

impl Default for ToolIdOwnerTracker {
    fn default() -> Self {
        Self::new(8192)
    }
}

impl ToolIdOwnerTracker {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            owners: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn record_id(&mut self, id: &str, account_id: &str) {
        if id.is_empty() || account_id.is_empty() || !is_permutable_tool_id(id) {
            return;
        }
        if self.owners.contains_key(id) {
            self.order.retain(|k| k != id);
        }
        self.owners.insert(id.to_owned(), account_id.to_owned());
        self.order.push_back(id.to_owned());
        while self.owners.len() > self.max_entries {
            if let Some(oldest) = self.order.pop_front() {
                self.owners.remove(&oldest);
            } else {
                break;
            }
        }
    }

    pub fn owner_of(&self, id: &str) -> Option<&str> {
        self.owners.get(id).map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.owners.len()
    }

    pub fn is_empty(&self) -> bool {
        self.owners.is_empty()
    }
}
