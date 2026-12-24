//! Request-size aware first-byte budget and the internal CRAGGemini `gateway_policy`
//! (Rust port of `src/lib/gemini/timeout-scope.mjs` + `scheduler.mjs` `gatewayPolicy`).
//!
//! Long-context turns routinely need well over a minute before the first byte. The budget grows
//! with the estimated input size so a slow-but-healthy turn is not cut short, and the same budget
//! is pushed to the kernel (`gateway_policy.first_byte_timeout_ms`) so vm2api's panel controls the
//! kernel's own first-byte deadline instead of the kernel default.

use serde_json::{Value, json};

/// Inputs at or below this size keep the configured base deadline.
pub const ADAPTIVE_FIRST_BYTE_BASE_TOKENS: u64 = 100_000;
/// Extra first-byte budget per 1k estimated input tokens above the base.
pub const ADAPTIVE_FIRST_BYTE_MS_PER_1K_TOKENS: u64 = 150;
/// Upper bound for the adaptive deadline (never lowers a larger configured base).
pub const ADAPTIVE_FIRST_BYTE_MAX_MS: u64 = 240_000;

/// Older CRAGGemini kernels (`<= 0.6.42`) reject any `gateway_policy.*_ms` above 600_000 with 400,
/// and newer ones advertise no capability for the wider `100..=3_600_000` range. Every value sent
/// is therefore capped here; the common 180s-600s range is unaffected. Remove once all kernels in
/// the fleet accept 3_600_000.
pub const GATEWAY_POLICY_COMPAT_MAX_MS: u64 = 600_000;
pub const GATEWAY_POLICY_MIN_MS: u64 = 100;
/// The Rust UDS wait outlives the kernel's own first-byte deadline by this much, so the kernel
/// answers `504 first_byte_timeout` and cancels its turn before the socket is dropped.
pub const KERNEL_FIRST_BYTE_GRACE_MS: u64 = 5_000;
/// Minimum viable remaining first-byte budget (excluding `KERNEL_FIRST_BYTE_GRACE_MS`) before
/// launching a Gemini attempt when the configured base budget is at least that large. Prevents
/// a 55s pre-commit cap from shrinking Attempt 2/3 down to `100ms` and amplifying fake
/// `504 first_byte_timeout` errors onto healthy accounts.
pub const MIN_RETRY_FIRST_BYTE_MS: u64 = 10_000;

/// Safe fallback for `gateway_policy.queue_wait_ms` when `routing.gemini.pool.queue_timeout_ms`
/// is unset or zero. Keeps hidden kernel queues bounded below the old `20_000ms` blackhole default.
pub const DEFAULT_GEMINI_QUEUE_WAIT_MS: u64 = 8_000;
/// Upper bound of a tight pre-commit deadline window (e.g. non-keepalive `55s`) where Attempt 1
/// is capped to half of `rem_ms` so Attempt 2 still keeps a viable budget (`>= min_total`).
pub const TIGHT_SPLIT_DEADLINE_MAX_MS: u64 = 60_000;

/// Returns `true` when `rem_ms` is too small to run a meaningful Gemini turn given `raw_fb_ms`.
/// Tight explicit timeouts (e.g. test configs with `raw_fb_ms < GRACE + MIN_RETRY`) are unaffected.
pub fn gemini_remaining_budget_insufficient(raw_fb_ms: u64, rem_ms: u64) -> bool {
    let min_total = KERNEL_FIRST_BYTE_GRACE_MS.saturating_add(MIN_RETRY_FIRST_BYTE_MS);
    raw_fb_ms >= min_total && rem_ms < min_total
}

/// Computes the effective first-byte budget for a Gemini attempt under a pre-commit deadline.
/// When a tight deadline (e.g. `55s`) still fits at least two viable attempts (`>= 30s`),
/// Attempt 1 is capped at `rem_ms / 2` (rounded up) so a stalling node cannot burn `50s` and
/// starve Attempt 2. Once `rem_ms < 2 * min_total` (or for long-context deadlines `> 60s`),
/// the attempt receives `raw_fb_ms.min(rem_ms)`.
pub fn gemini_effective_attempt_fb_ms(raw_fb_ms: u64, rem_ms: u64) -> u64 {
    let capped = raw_fb_ms.min(rem_ms.max(1));
    let min_total = KERNEL_FIRST_BYTE_GRACE_MS.saturating_add(MIN_RETRY_FIRST_BYTE_MS);
    let two_attempt_min = min_total.saturating_mul(2);
    if raw_fb_ms >= two_attempt_min
        && rem_ms >= two_attempt_min
        && rem_ms <= TIGHT_SPLIT_DEADLINE_MAX_MS
    {
        capped.min(rem_ms.div_ceil(2))
    } else {
        capped
    }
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

/// `estimateGeminiInputTokens(body)`: UTF-8 bytes / 4 over every string in the body, skipping
/// binary inline media (Gemini `inlineData`, Anthropic base64 `source`, `data:` URLs).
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

/// Token estimate straight from raw request bytes. Bodies too small to exceed the adaptive base
/// (bytes / 4 <= base) are not parsed at all.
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

/// `adaptiveFirstByteTimeoutMs(baseMs, estimatedInputTokens)`.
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

/// Internal `gateway_policy` for a CRAGGemini envelope, built from the live
/// `routing.gemini.pool` (never from the inbound request).
pub fn build_gateway_policy(
    routing: &Value,
    first_byte_timeout_ms: u64,
    stream_idle_timeout_ms: u64,
) -> Value {
    json!({
        "queue_wait_ms": clamp_policy_ms(pool_ms(routing, "queue_timeout_ms", DEFAULT_GEMINI_QUEUE_WAIT_MS)),
        "first_byte_timeout_ms": clamp_policy_ms(first_byte_timeout_ms),
        "stream_idle_timeout_ms": clamp_policy_ms(stream_idle_timeout_ms),
    })
}

/// Overwrite `transport_envelope.gateway_policy` with the internal policy. Returns the kernel's
/// first-byte deadline that was sent.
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
        // Never lowers a larger configured base.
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
            json!({"queue_wait_ms": 8_000, "first_byte_timeout_ms": 180_000, "stream_idle_timeout_ms": 180_000})
        );
    }

    #[test]
    fn effective_attempt_fb_splits_tight_55s_budget_without_capping_long_deadlines() {
        // 55s pre-commit deadline with 90s base: Attempt 1 gets 27.5s (leaving 27.5s for Attempt 2).
        assert_eq!(gemini_effective_attempt_fb_ms(90_000, 55_000), 27_500);
        // Attempt 2 sees 27.5s (< 30s) and receives the entire remaining budget.
        assert_eq!(gemini_effective_attempt_fb_ms(90_000, 27_500), 27_500);
        // Long deadlines (> 60s) and tight explicit test timeouts are left untouched.
        assert_eq!(gemini_effective_attempt_fb_ms(180_000, 120_000), 120_000);
        assert_eq!(gemini_effective_attempt_fb_ms(20_000, 55_000), 20_000);
        assert_eq!(gemini_effective_attempt_fb_ms(80, 80), 80);
    }

    #[test]
    fn remaining_budget_guard_prevents_doomed_100ms_retry_without_affecting_tight_tests() {
        // Production: 90s base budget, only 5.03s left after Attempt 1 timed out at 50s.
        assert!(gemini_remaining_budget_insufficient(90_000, 5_030));
        assert!(gemini_remaining_budget_insufficient(55_000, 14_999));
        // Healthy remaining budget still proceeds.
        assert!(!gemini_remaining_budget_insufficient(90_000, 15_000));
        assert!(!gemini_remaining_budget_insufficient(90_000, 30_000));
        // Tight explicit test timeouts are left untouched.
        assert!(!gemini_remaining_budget_insufficient(80, 80));
        assert!(!gemini_remaining_budget_insufficient(1, 1));
        assert!(!gemini_remaining_budget_insufficient(5_000, 1_000));
    }
}
