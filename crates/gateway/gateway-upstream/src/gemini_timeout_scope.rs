use serde_json::{Value, json};

pub const ADAPTIVE_FIRST_BYTE_BASE_TOKENS: u64 = 100_000;
pub const ADAPTIVE_FIRST_BYTE_MS_PER_1K_TOKENS: u64 = 150;
pub const ADAPTIVE_FIRST_BYTE_MAX_MS: u64 = 240_000;

/// Older CRAGGemini kernels (`<= 0.6.42`) reject `gateway_policy.*_ms > 600_000` with 400.
pub const GATEWAY_POLICY_COMPAT_MAX_MS: u64 = 600_000;
pub const GATEWAY_POLICY_MIN_MS: u64 = 100;
/// Rust UDS wait outlives the kernel's deadline by this grace so the kernel answers 504 and cancels before socket drop.
pub const KERNEL_FIRST_BYTE_GRACE_MS: u64 = 5_000;
/// Minimum viable retry budget to prevent shrinking Attempt 2/3 to ~100ms and causing fake 504s on healthy accounts.
pub const MIN_RETRY_FIRST_BYTE_MS: u64 = 10_000;

pub fn gemini_retry_budget_insufficient(elapsed_ms: u64, rem_ms: u64) -> bool {
    let min_total = KERNEL_FIRST_BYTE_GRACE_MS.saturating_add(MIN_RETRY_FIRST_BYTE_MS);
    elapsed_ms >= min_total && rem_ms < min_total
}

const BYTES_PER_TOKEN: u64 = 4;
const MAX_COUNTED_BYTES: u64 = 16 * 1024 * 1024;

fn is_inline_text_mime(mime: &str) -> bool {
    let m = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    m.starts_with("text/")
        || matches!(
            m.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/x-yaml"
                | "application/yaml"
                | "application/toml"
                | "application/x-sh"
                | "application/sql"
                | "application/graphql"
        )
}

fn inline_payload_bytes(mime: &str, base64_len: usize) -> u64 {
    if is_inline_text_mime(mime) {
        (base64_len as u64) * 3 / 4
    } else {
        0
    }
}

pub fn estimate_input_tokens(body: &Value) -> u64 {
    let mut bytes: u64 = 0;
    let mut stack: Vec<&Value> = vec![body];
    while let Some(node) = stack.pop() {
        if bytes >= MAX_COUNTED_BYTES {
            break;
        }
        match node {
            Value::String(s) => {
                if let Some(rest) = s.strip_prefix("data:") {
                    if let Some((meta, payload)) = rest.split_once(',') {
                        if meta.len() <= 100 && meta.to_ascii_lowercase().ends_with(";base64") {
                            let mime = meta.split(';').next().unwrap_or("");
                            bytes += inline_payload_bytes(mime, payload.len());
                            continue;
                        }
                    }
                }
                bytes += s.len() as u64;
            }
            Value::Array(items) => stack.extend(items.iter()),
            Value::Object(map) => {
                let mime = map
                    .get("mimeType")
                    .or_else(|| map.get("mime_type"))
                    .or_else(|| map.get("media_type"))
                    .and_then(Value::as_str);
                let inline = match (mime, map.get("data").and_then(Value::as_str)) {
                    (Some(m), Some(data))
                        if map.get("type").and_then(Value::as_str) != Some("text") =>
                    {
                        bytes += inline_payload_bytes(m, data.len());
                        true
                    }
                    _ => false,
                };
                for (k, v) in map {
                    if !(inline && k == "data") {
                        stack.push(v);
                    }
                }
            }
            _ => {}
        }
    }
    bytes.div_ceil(BYTES_PER_TOKEN)
}

pub fn estimate_input_tokens_from_raw(raw: &[u8]) -> u64 {
    if !needs_token_estimate(raw.len()) {
        return 0;
    }
    serde_json::from_slice::<Value>(raw)
        .map(|v| estimate_input_tokens(&v))
        .unwrap_or(0)
}

pub(crate) fn needs_token_estimate(raw_len: usize) -> bool {
    (raw_len as u64) / BYTES_PER_TOKEN > ADAPTIVE_FIRST_BYTE_BASE_TOKENS
}

pub fn adaptive_first_byte_timeout_ms(base_ms: u64, estimated_input_tokens: u64) -> u64 {
    if base_ms == 0 || estimated_input_tokens <= ADAPTIVE_FIRST_BYTE_BASE_TOKENS {
        return base_ms;
    }
    let extra = (estimated_input_tokens - ADAPTIVE_FIRST_BYTE_BASE_TOKENS)
        .saturating_mul(ADAPTIVE_FIRST_BYTE_MS_PER_1K_TOKENS)
        .div_ceil(1000);
    let extended = base_ms.saturating_add(extra);
    base_ms.max(extended.min(ADAPTIVE_FIRST_BYTE_MAX_MS))
}

fn clamp_policy_ms(ms: u64) -> u64 {
    ms.clamp(GATEWAY_POLICY_MIN_MS, GATEWAY_POLICY_COMPAT_MAX_MS)
}

fn pool_ms(routing: &Value, key: &str, default_ms: u64) -> u64 {
    routing
        .get("gemini")
        .and_then(|g| g.get("pool"))
        .and_then(|p| p.get(key))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_f64().map(|f| f.max(0.0).round() as u64))
        })
        .filter(|&n| n > 0)
        .unwrap_or(default_ms)
}

pub fn build_gateway_policy(
    routing: &Value,
    first_byte_timeout_ms: u64,
    stream_idle_timeout_ms: u64,
) -> Value {
    json!({
        "queue_wait_ms": clamp_policy_ms(pool_ms(routing, "queue_timeout_ms", 20_000)),
        "first_byte_timeout_ms": clamp_policy_ms(first_byte_timeout_ms),
        "stream_idle_timeout_ms": clamp_policy_ms(stream_idle_timeout_ms),
    })
}

pub fn inject_gateway_policy(envelope: Option<&mut Value>, policy: Value) -> Option<u64> {
    let env = envelope?.as_object_mut()?;
    let fb = policy.get("first_byte_timeout_ms").and_then(Value::as_u64);
    env.insert("gateway_policy".to_owned(), policy);
    fb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_first_byte_matches_node_timeout_scope() {
        assert_eq!(adaptive_first_byte_timeout_ms(180_000, 50_000), 180_000);
        assert_eq!(adaptive_first_byte_timeout_ms(90_000, 300_000), 120_000);
        assert_eq!(adaptive_first_byte_timeout_ms(90_000, 2_000_000), 240_000);
        assert_eq!(adaptive_first_byte_timeout_ms(300_000, 2_000_000), 300_000);
    }

    #[test]
    fn estimate_skips_binary_media_and_counts_text() {
        let text = "a".repeat(400_000);
        let body = json!({
            "contents": [{"parts": [
                {"text": text},
                {"inlineData": {"mimeType": "image/png", "data": "A".repeat(4_000_000)}},
                {"inlineData": {"mimeType": "text/plain", "data": "A".repeat(40_000)}}
            ]}]
        });
        let est = estimate_input_tokens(&body);
        assert!((100_000..=110_000).contains(&est), "estimate {est}");
        assert_eq!(estimate_input_tokens_from_raw(b"{\"contents\":[]}"), 0);
    }

    #[test]
    fn gateway_policy_caps_at_600s_for_old_kernels() {
        let routing = json!({"gemini": {"pool": {"queue_timeout_ms": 900_000}}});
        let p = build_gateway_policy(&routing, 900_000, 1_200_000);
        assert_eq!(p["first_byte_timeout_ms"], 600_000);
        assert_eq!(p["stream_idle_timeout_ms"], 600_000);
        assert_eq!(p["queue_wait_ms"], 600_000);
        let p = build_gateway_policy(&json!({}), 180_000, 180_000);
        assert_eq!(
            p,
            json!({"queue_wait_ms": 20_000, "first_byte_timeout_ms": 180_000, "stream_idle_timeout_ms": 180_000})
        );
    }

    #[test]
    fn remaining_budget_guard_prevents_doomed_100ms_retry_without_affecting_tight_tests() {
        assert!(gemini_retry_budget_insufficient(49_963, 5_030));
        assert!(gemini_retry_budget_insufficient(40_000, 14_999));
        assert!(!gemini_retry_budget_insufficient(40_000, 15_000));
        assert!(!gemini_retry_budget_insufficient(0, 150));
        assert!(!gemini_retry_budget_insufficient(300, 150));
    }
}
