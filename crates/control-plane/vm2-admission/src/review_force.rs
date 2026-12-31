//! Invalid, malformed, or master/panel-token values are silently ignored; can only tighten review.

use crate::headers::NodeHeaders;
use hmac::{Hmac, Mac};
use http::HeaderMap;
use sha2::Sha256;
use std::collections::BTreeMap;

pub const REVIEW_FORCE_HEADER: &str = "x-vm2-review-force";
pub const REVIEW_FORCE_CONTEXT: &str = "vm2-review-force-v1";

fn decode_hex32(raw: &str) -> Option<[u8; 32]> {
    let raw = raw.trim();
    if raw.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(raw, &mut out).ok()?;
    Some(out)
}

pub fn verify_review_force(header_value: &str, api_key: &str, request_id: &str) -> bool {
    if api_key.is_empty() || request_id.is_empty() {
        return false;
    }
    let Some(sig) = decode_hex32(header_value) else {
        return false;
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(api_key.as_bytes())
        .expect("HMAC-SHA256 accepts a key of any length");
    mac.update(REVIEW_FORCE_CONTEXT.as_bytes());
    mac.update(b"\n");
    mac.update(request_id.as_bytes());
    mac.verify_slice(&sig).is_ok()
}

pub fn extract_raw_managed_api_key_from_map(headers: &BTreeMap<String, String>) -> Option<String> {
    let lookup = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
            .filter(|v| !v.is_empty())
    };
    let raw = lookup("x-api-key")
        .or_else(|| lookup("x-goog-api-key"))
        .or_else(|| {
            lookup("authorization").and_then(|v| {
                let mut parts = v.splitn(2, char::is_whitespace);
                let scheme = parts.next()?;
                let token = parts.next()?.trim();
                (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
            })
        })?;
    if raw.starts_with("kin-panel-") {
        return None;
    }
    Some(raw.to_owned())
}

pub fn review_forced_for(headers: &HeaderMap, api_key: &str, request_id: &str) -> bool {
    let nh = NodeHeaders::from_header_map(headers);
    let Some(raw) = nh.get(REVIEW_FORCE_HEADER) else {
        return false;
    };
    verify_review_force(raw, api_key, request_id)
}

pub fn review_forced_from_map(headers: &BTreeMap<String, String>, request_id: &str) -> bool {
    let Some(header_val) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(REVIEW_FORCE_HEADER))
        .map(|(_, v)| v.as_str())
    else {
        return false;
    };
    let Some(api_key) = extract_raw_managed_api_key_from_map(headers) else {
        return false;
    };
    verify_review_force(header_val, &api_key, request_id)
}
