//! Upstream HTTP response header allowlist (`src/lib/http/respond.mjs:147-193`).

use http::HeaderMap;
use std::collections::BTreeMap;

const OFFICIAL_RESPONSE_HEADER_EXACT: &[&str] = &[
    "request-id",
    "retry-after",
    "x-should-retry",
    "anthropic-organization-id",
    "anthropic-should-fallback",
    "cf-ray",
];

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

/// Returns true if `lower_name` is an allowlisted official Anthropic/upstream
/// response header and NOT a reserved gateway header.
pub fn is_allowed_upstream_response_header(lower_name: &str) -> bool {
    if lower_name.is_empty() || RESERVED_GATEWAY_HEADERS.contains(&lower_name) {
        return false;
    }
    OFFICIAL_RESPONSE_HEADER_EXACT.contains(&lower_name)
        || lower_name.starts_with("anthropic-ratelimit-")
}

/// Extract allowlisted official Anthropic/upstream HTTP response headers from a
/// `HeaderMap` without ever overwriting gateway headers or allowing CR/LF injection.
pub fn extract_official_response_headers(upstream: &HeaderMap) -> BTreeMap<String, String> {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (raw_name, raw_val) in upstream.iter() {
        let key = raw_name.as_str().trim().to_ascii_lowercase();
        if !is_allowed_upstream_response_header(&key) {
            continue;
        }
        let Ok(val_str) = raw_val.to_str() else {
            continue;
        };
        let trimmed = val_str.trim();
        if trimmed.is_empty() || trimmed.contains('\r') || trimmed.contains('\n') {
            continue;
        }
        grouped.entry(key).or_default().push(trimmed.to_owned());
    }
    grouped
        .into_iter()
        .filter_map(|(k, vals)| {
            let joined = vals.join(", ");
            if joined.is_empty() || joined.contains('\r') || joined.contains('\n') {
                None
            } else {
                Some((k, joined))
            }
        })
        .collect()
}

/// Extract allowlisted official response headers from a JSON object (e.g. `response_headers` SSE frame).
pub fn extract_official_response_headers_from_json(
    headers: &serde_json::Map<String, serde_json::Value>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (raw_key, raw_val) in headers {
        let key = raw_key.trim().to_ascii_lowercase();
        if !is_allowed_upstream_response_header(&key) {
            continue;
        }
        let value = match raw_val {
            serde_json::Value::String(s) => s.trim().to_owned(),
            serde_json::Value::Array(arr) => arr
                .iter()
                .filter_map(|item| match item {
                    serde_json::Value::String(s) => {
                        let t = s.trim();
                        (!t.is_empty()).then(|| t.to_owned())
                    }
                    serde_json::Value::Number(n) => Some(n.to_string()),
                    serde_json::Value::Bool(b) => Some(b.to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(", "),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            _ => continue,
        };
        if value.is_empty() || value.contains('\r') || value.contains('\n') {
            continue;
        }
        out.insert(key, value);
    }
    out
}
