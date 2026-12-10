//! Data-driven inbound/outbound/response HTTP header allowlist & wire ordering
//! sourced from `ClaudeCodeSpec` (`wire_defaults.headers` and `wire_defaults.static_headers`).

use crate::spec::{ClaudeCodeSpec, FORBIDDEN_INBOUND_FORWARD_HEADERS, current_spec};
use http::{HeaderMap, HeaderName};
use std::collections::{BTreeMap, HashSet};

const FIRST_PARTY_HEADER_PREFIX: &str = "x-claude-1p-";
const MAX_SPEC_STRIPPED_HEADER_LEN: usize = 256;

const RESERVED_GATEWAY_HEADERS: &[&str] = &[
    "content-type",
    "cache-control",
    "connection",
    "x-accel-buffering",
    "x-kin-rewrite",
    "x-kin-spec-stripped",
    "x-request-id",
    "x-kin-request-id",
    "set-cookie",
    "transfer-encoding",
    "content-length",
];

fn is_safe_header_value(val: &str) -> bool {
    !val.is_empty() && !val.contains('\r') && !val.contains('\n')
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty() && HeaderName::from_bytes(name.as_bytes()).is_ok()
}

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

/// Returns true if `lower_name` is an allowlisted official Anthropic/upstream
/// response header according to the live `ClaudeCodeSpec` and NOT a reserved gateway header.
pub fn is_allowed_upstream_response_header(lower_name: &str) -> bool {
    let spec = current_spec();
    is_allowed_upstream_response_header_with_spec(lower_name, &spec)
}

/// Returns true if `lower_name` is an allowlisted upstream response header under `spec`
/// and NOT a reserved gateway header.
pub fn is_allowed_upstream_response_header_with_spec(
    lower_name: &str,
    spec: &ClaudeCodeSpec,
) -> bool {
    let key = lower_name.trim().to_ascii_lowercase();
    if key.is_empty() || RESERVED_GATEWAY_HEADERS.contains(&key.as_str()) {
        return false;
    }
    let hdr = &spec.wire_defaults.headers;
    hdr.response_allow_exact.contains(&key)
        || hdr
            .response_allow_prefixes
            .iter()
            .any(|prefix| key.starts_with(prefix.as_str()))
}

/// Returns true if an inbound caller header may be forwarded upstream under `spec`.
///
/// Security invariant:
/// - Always blocks hop-by-hop, credential, and `x-kin-*` gateway headers.
/// - `x-claude-1p-*` headers (including `x-claude-1p-request-class`) are ONLY permitted
///   for verified official Claude Code requests (`verified_official == true`); spoofed
///   `x-claude-1p-*` headers from non-official callers are ALWAYS stripped!
pub fn is_allowed_inbound_forward_header(
    lower_name: &str,
    verified_official: bool,
    spec: &ClaudeCodeSpec,
) -> bool {
    let key = lower_name.trim().to_ascii_lowercase();
    if key.is_empty()
        || key.starts_with("x-kin-")
        || FORBIDDEN_INBOUND_FORWARD_HEADERS.contains(&key.as_str())
    {
        return false;
    }
    if key.starts_with(FIRST_PARTY_HEADER_PREFIX) && !verified_official {
        return false;
    }
    let hdr = &spec.wire_defaults.headers;
    hdr.inbound_forward_exact.contains(&key)
        || hdr
            .inbound_forward_prefixes
            .iter()
            .any(|prefix| key.starts_with(prefix.as_str()))
}

/// Convenience wrapper for `is_allowed_inbound_forward_header` using the live process spec.
pub fn is_allowed_inbound_forward_header_live(lower_name: &str, verified_official: bool) -> bool {
    let spec = current_spec();
    is_allowed_inbound_forward_header(lower_name, verified_official, &spec)
}

/// Filter inbound caller HTTP headers per `spec.wire_defaults.headers`
/// (`inbound_forward_exact` and `inbound_forward_prefixes`), stripping spoofed
/// `x-claude-1p-*` headers when `verified_official == false` and rejecting CR/LF values.
pub fn filter_inbound_forward_headers(
    headers: &HeaderMap,
    verified_official: bool,
    spec: &ClaudeCodeSpec,
) -> BTreeMap<String, String> {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (raw_name, raw_val) in headers.iter() {
        let key = raw_name.as_str().trim().to_ascii_lowercase();
        if !is_allowed_inbound_forward_header(&key, verified_official, spec) {
            continue;
        }
        let Ok(val_str) = raw_val.to_str() else {
            continue;
        };
        let trimmed = val_str.trim();
        if !is_safe_header_value(trimmed) {
            continue;
        }
        grouped.entry(key).or_default().push(trimmed.to_owned());
    }
    grouped
        .into_iter()
        .filter_map(|(k, vals)| {
            let joined = vals.join(", ");
            is_safe_header_value(&joined).then_some((k, joined))
        })
        .collect()
}

/// Filter a flattened `BTreeMap<String, String>` of inbound headers (e.g. for `crag_uds.rs`),
/// stripping spoofed `x-claude-1p-*` headers when `verified_official == false`.
pub fn filter_inbound_forward_headers_flat(
    headers: &BTreeMap<String, String>,
    verified_official: bool,
    spec: &ClaudeCodeSpec,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (raw_key, raw_val) in headers {
        let key = raw_key.trim().to_ascii_lowercase();
        if !is_allowed_inbound_forward_header(&key, verified_official, spec) {
            continue;
        }
        let trimmed = raw_val.trim();
        if !is_safe_header_value(trimmed) {
            continue;
        }
        out.insert(key, trimmed.to_owned());
    }
    out
}

/// Return static default headers defined in `spec.wire_defaults.static_headers`
/// (e.g. `x-claude-1p-request-class: main`, `x-claude-code-sandy-plover: []`).
pub fn static_default_headers(spec: &ClaudeCodeSpec) -> &BTreeMap<String, String> {
    &spec.wire_defaults.static_headers
}

/// Order a set of headers according to `spec.wire_defaults.headers.wire_order` (case-insensitive
/// match preserving canonical wire-order casing when matched), followed by any remaining headers
/// in deterministic lexicographical order.
pub fn order_headers_by_wire_order(
    headers: &BTreeMap<String, String>,
    spec: &ClaudeCodeSpec,
) -> Vec<(String, String)> {
    let mut lower_lookup: BTreeMap<String, (&str, String)> = BTreeMap::new();
    for (k, v) in headers {
        let trimmed_k = k.trim();
        let trimmed_v = v.trim();
        if !is_valid_header_name(trimmed_k) || !is_safe_header_value(trimmed_v) {
            continue;
        }
        let lower = trimmed_k.to_ascii_lowercase();
        lower_lookup
            .entry(lower)
            .and_modify(|(_, existing)| {
                existing.push_str(", ");
                existing.push_str(trimmed_v);
            })
            .or_insert_with(|| (trimmed_k, trimmed_v.to_owned()));
    }

    let mut out = Vec::with_capacity(lower_lookup.len());
    let mut emitted: HashSet<String> = HashSet::with_capacity(lower_lookup.len());

    for canonical in &spec.wire_defaults.headers.wire_order {
        let lower = canonical.trim().to_ascii_lowercase();
        if let Some((_, val)) = lower_lookup.get(&lower) {
            if emitted.insert(lower) {
                out.push((canonical.clone(), val.clone()));
            }
        }
    }

    for (lower, (orig_k, val)) in lower_lookup {
        if emitted.insert(lower) {
            out.push((orig_k.to_owned(), val));
        }
    }

    out
}

/// Extract allowlisted official Anthropic/upstream HTTP response headers from a
/// `HeaderMap` without ever overwriting gateway headers or allowing CR/LF injection.
pub fn extract_official_response_headers(upstream: &HeaderMap) -> BTreeMap<String, String> {
    let spec = current_spec();
    extract_official_response_headers_with_spec(upstream, &spec)
}

/// Extract allowlisted official upstream response headers using an explicit `ClaudeCodeSpec`.
pub fn extract_official_response_headers_with_spec(
    upstream: &HeaderMap,
    spec: &ClaudeCodeSpec,
) -> BTreeMap<String, String> {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (raw_name, raw_val) in upstream.iter() {
        let key = raw_name.as_str().trim().to_ascii_lowercase();
        if !is_allowed_upstream_response_header_with_spec(&key, spec) {
            continue;
        }
        let Ok(val_str) = raw_val.to_str() else {
            continue;
        };
        let trimmed = val_str.trim();
        if !is_safe_header_value(trimmed) {
            continue;
        }
        grouped.entry(key).or_default().push(trimmed.to_owned());
    }
    grouped
        .into_iter()
        .filter_map(|(k, vals)| {
            let joined = vals.join(", ");
            is_safe_header_value(&joined).then_some((k, joined))
        })
        .collect()
}

/// Extract and order allowlisted official upstream response headers per `spec.wire_defaults.headers`
/// (`response_allow_exact` / `response_allow_prefixes` & `wire_order`).
pub fn extract_ordered_official_response_headers(
    upstream: &HeaderMap,
    spec: &ClaudeCodeSpec,
) -> Vec<(String, String)> {
    let filtered = extract_official_response_headers_with_spec(upstream, spec);
    order_headers_by_wire_order(&filtered, spec)
}

/// Extract allowlisted official response headers from a JSON object (e.g. `response_headers` SSE frame).
pub fn extract_official_response_headers_from_json(
    headers: &serde_json::Map<String, serde_json::Value>,
) -> BTreeMap<String, String> {
    let spec = current_spec();
    extract_official_response_headers_from_json_with_spec(headers, &spec)
}

/// Extract allowlisted official response headers from a JSON object using an explicit `ClaudeCodeSpec`.
pub fn extract_official_response_headers_from_json_with_spec(
    headers: &serde_json::Map<String, serde_json::Value>,
    spec: &ClaudeCodeSpec,
) -> BTreeMap<String, String> {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (raw_key, raw_val) in headers {
        let key = raw_key.trim().to_ascii_lowercase();
        if !is_allowed_upstream_response_header_with_spec(&key, spec) {
            continue;
        }
        match raw_val {
            serde_json::Value::String(s) => {
                let trimmed = s.trim();
                if is_safe_header_value(trimmed) {
                    grouped.entry(key).or_default().push(trimmed.to_owned());
                }
            }
            serde_json::Value::Array(arr) => {
                for item in arr {
                    let part = match item {
                        serde_json::Value::String(s) => s.trim().to_owned(),
                        serde_json::Value::Number(n) => n.to_string(),
                        serde_json::Value::Bool(b) => b.to_string(),
                        _ => continue,
                    };
                    if is_safe_header_value(&part) {
                        grouped.entry(key.clone()).or_default().push(part);
                    }
                }
            }
            serde_json::Value::Number(n) => {
                grouped.entry(key).or_default().push(n.to_string());
            }
            serde_json::Value::Bool(b) => {
                grouped.entry(key).or_default().push(b.to_string());
            }
            _ => continue,
        }
    }
    grouped
        .into_iter()
        .filter_map(|(k, vals)| {
            let joined = vals.join(", ");
            is_safe_header_value(&joined).then_some((k, joined))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn order_headers_rejects_invalid_names_and_trims_unlisted_keys() {
        let spec = current_spec();
        let mut map = BTreeMap::new();
        map.insert("  X-Custom-Trace  ".to_owned(), " trace-1 ".to_owned());
        map.insert("Bad Header\r\nInjected".to_owned(), "evil".to_owned());
        map.insert("Bad:Colon".to_owned(), "evil".to_owned());
        let ordered = order_headers_by_wire_order(&map, &spec);
        assert_eq!(
            ordered,
            vec![("X-Custom-Trace".to_owned(), "trace-1".to_owned())]
        );
    }

    #[test]
    fn extract_official_response_headers_from_json_merges_case_variants_and_filters_crlf() {
        let spec = current_spec();
        let raw = json!({
            "Anthropic-Ratelimit-Requests-Limit": "100",
            "anthropic-ratelimit-requests-limit": "200",
            "request-id": ["req_a", "bad\r\nheader", "req_b"],
            "x-request-id": "must-not-forward-reserved"
        });
        let extracted =
            extract_official_response_headers_from_json_with_spec(raw.as_object().unwrap(), &spec);
        assert_eq!(
            extracted
                .get("anthropic-ratelimit-requests-limit")
                .map(String::as_str),
            Some("100, 200")
        );
        assert_eq!(
            extracted.get("request-id").map(String::as_str),
            Some("req_a, req_b")
        );
        assert!(!extracted.contains_key("x-request-id"));
    }
}
