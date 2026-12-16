//! ARCHIVED — NOT COMPILED. Wave-2 `x-kin-spec-stripped` diagnostic header formatter retired
//! from `crates/gateway/gateway-proto/src/headers.rs` (baseline `origin/dev` `e0c1f9774`).
//! Previously used only by Wave-2 `failover.rs::attach_spec_stripped_header` alongside
//! `TopLevelGovernanceReport`. Active traffic uses typed IR codecs in `gateway_proto::wire::*`.
//! See `README.md` in this directory.

use std::collections::HashSet;

const MAX_SPEC_STRIPPED_HEADER_LEN: usize = 256;

fn is_safe_spec_stripped_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 64
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Format stripped out-of-spec top-level field names for the `x-kin-spec-stripped`
/// diagnostic header (bounded length <= 256, sanitized identifier tokens only, no CR/LF).
pub fn format_spec_stripped_header(fields: &[String]) -> Option<String> {
    if fields.is_empty() {
        return None;
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = String::new();
    for raw in fields {
        let token = raw.trim();
        if !is_safe_spec_stripped_token(token) || !seen.insert(token) {
            continue;
        }
        let needed = if out.is_empty() {
            token.len()
        } else {
            out.len() + 1 + token.len()
        };
        if needed > MAX_SPEC_STRIPPED_HEADER_LEN {
            break;
        }
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(token);
    }
    (!out.is_empty()).then_some(out)
}
