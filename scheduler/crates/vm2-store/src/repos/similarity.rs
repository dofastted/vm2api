//! The pieces of `src/lib/core/refusal-similarity.mjs` the risk repositories need to compare
//! stored signatures: `decodeSignature`, `signatureSimilarity`, `gramSimilarity`.

use std::collections::HashSet;

pub const REFUSAL_SIMILARITY: f64 = 0.9;
pub const SHORT_ASK_SIMILARITY: f64 = 0.8;
const SLOTS: usize = 128;

/// `Number(part) >>> 0` (ToUint32) for an all-digit string.
fn to_uint32(digits: &str) -> u32 {
    let n: f64 = digits.parse().unwrap_or(0.0);
    if !n.is_finite() {
        return 0;
    }
    n.trunc().rem_euclid(4_294_967_296.0) as u32
}

/// `decodeSignature(raw)`: 128 comma-separated unsigned integers, else `None`.
pub fn decode_signature(raw: Option<&str>) -> Option<Vec<u32>> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != SLOTS {
        return None;
    }
    let mut out = Vec::with_capacity(SLOTS);
    for p in parts {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        out.push(to_uint32(p));
    }
    Some(out)
}

/// `signatureSimilarity(left, right)`: estimated Jaccard.
pub fn signature_similarity(left: Option<&[u32]>, right: Option<&[u32]>) -> f64 {
    match (left, right) {
        (Some(l), Some(r)) if l.len() == r.len() && !l.is_empty() => {
            let same = l.iter().zip(r).filter(|(a, b)| a == b).count();
            same as f64 / l.len() as f64
        }
        _ => 0.0,
    }
}

/// `gramSimilarity(a, b)`: Dice overlap of two `askGrams` strings.
pub fn gram_similarity(a: Option<&str>, b: Option<&str>) -> f64 {
    let (Some(a), Some(b)) = (a.filter(|s| !s.is_empty()), b.filter(|s| !s.is_empty())) else {
        return 0.0;
    };
    let left: HashSet<&str> = a.split('.').collect();
    let right: HashSet<&str> = b.split('.').collect();
    let shared = left.iter().filter(|g| right.contains(*g)).count();
    (2 * shared) as f64 / (left.len() + right.len()) as f64
}
