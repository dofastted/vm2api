//! ETags of the cached inventory answer: `stableStringify` / `computeEtag` / `matchesEtag`
//! (cache/cache-client.mjs:44-74) and `deriveEtag` (http/respond.mjs:145-149).

use serde_json::Value;
use sha2::{Digest, Sha256};
use vm2_catalog::gemini_policy::js;

/// `stableStringify(value)`: object keys sorted (JS default sort = UTF-16 code units),
/// scalars as `JSON.stringify` writes them.
pub fn stable_stringify(value: &Value) -> String {
    let mut out = String::new();
    write_stable(value, &mut out);
    out
}

fn write_stable(value: &Value, out: &mut String) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_stable(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&js::stringify(&Value::String((*k).clone())));
                out.push(':');
                write_stable(&map[k.as_str()], out);
            }
            out.push('}');
        }
        scalar => out.push_str(&js::stringify(scalar)),
    }
}

fn sha256_hex(raw: &str) -> String {
    hex::encode(Sha256::digest(raw.as_bytes()))
}

/// `computeEtag(value)`: `"` + first 32 hex digits of sha256(stableStringify) + `"`.
pub fn compute_etag(value: &Value) -> String {
    let raw = match value {
        Value::String(s) => s.clone(),
        other => stable_stringify(other),
    };
    format!("\"{}\"", &sha256_hex(&raw)[..32])
}

/// `deriveEtag(baseEtag, tag, parts)`; `parts` are strings (the owner / supplier filter).
pub fn derive_etag(base: &str, tag: &str, parts: &[&str]) -> Option<String> {
    if !base.ends_with('"') {
        return None;
    }
    let arr = Value::Array(parts.iter().map(|p| Value::from(*p)).collect());
    let suffix = &sha256_hex(&js::stringify(&arr))[..12];
    Some(format!("{}-{tag}:{suffix}\"", &base[..base.len() - 1]))
}

/// `matchesEtag(ifNoneMatch, etag)`: `*`, weak `W/` prefixes and comma lists.
pub fn matches_etag(if_none_match: &str, etag: &str) -> bool {
    if if_none_match.is_empty() || etag.is_empty() {
        return false;
    }
    let raw = js::trim(if_none_match);
    if raw == "*" {
        return true;
    }
    let norm = |s: &str| -> String {
        let t = js::trim(s);
        if t.len() >= 2 && t[..2].eq_ignore_ascii_case("w/") {
            t[2..].to_owned()
        } else {
            t.to_owned()
        }
    };
    let target = norm(etag);
    raw.split(',').any(|c| norm(c) == target)
}
