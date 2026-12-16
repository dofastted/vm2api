//! Calibrated `count_tokens` estimation, mode configuration, and upstream overhead calibration.

use gateway_ir::{FlatBlock, NormalizedFlatRequest};
use serde_json::Value;

/// Execution mode for `count_tokens` endpoints.
///
/// Always resolves to [`Self::Local`]: missing values as well as legacy `"calibrated"`,
/// `"passthrough"`, and any other stored values are accepted and forced to local estimation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CountTokensMode {
    /// Compute locally using the CJK-aware calibrated estimator without dialing upstream.
    #[default]
    Local,
    /// Legacy variant kept for compatibility; forced to [`Self::Local`] at runtime.
    Calibrated,
    /// Legacy variant kept for compatibility; forced to [`Self::Local`] at runtime.
    Passthrough,
}

impl CountTokensMode {
    pub fn from_routing_json(_routing_raw: &Value) -> Self {
        Self::Local
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Calibrated => "calibrated",
            Self::Passthrough => "passthrough",
        }
    }
}

/// Returns whether the `count_tokens` endpoints are enabled.
///
/// Default is `true` (open) unless `routing.compatibility.count_tokens` is explicitly `false`.
pub fn is_count_tokens_enabled(routing_raw: &Value) -> bool {
    routing_raw
        .get("compatibility")
        .and_then(|c| c.get("count_tokens"))
        .and_then(Value::as_bool)
        != Some(false)
}

#[inline]
fn is_cjk_char(ch: char) -> bool {
    let cp = ch as u32;
    (0x2E80..=0x9FFF).contains(&cp)
        || (0xAC00..=0xD7AF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFE30..=0xFE4F).contains(&cp)
        || (0x20000..=0x2FA1F).contains(&cp)
}

/// CJK-aware token count estimate matching Anthropic / Gemini BPE density
/// (~1.5 tokens per CJK char, ~3.5 non-CJK chars per token).
pub fn estimate_calibrated_text_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let mut cjk = 0u64;
    let mut non_cjk = 0u64;
    for ch in text.chars() {
        if is_cjk_char(ch) {
            cjk += 1;
        } else {
            non_cjk += 1;
        }
    }
    ((cjk as f64) * 1.5 + (non_cjk as f64) / 3.5).ceil() as u64
}

/// Calibrated token estimator for gateway-injected English system prompts (~4.0 chars/token on
/// Anthropic BPE; falls back to CJK-aware estimation if any CJK characters are present).
pub fn estimate_injected_prompt_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    if text.chars().any(is_cjk_char) {
        return estimate_calibrated_text_tokens(text);
    }
    ((text.chars().count() as f64) / 4.0).floor() as u64
}

/// Calibrated local token estimation for a normalized inbound request.
pub fn estimate_calibrated_flat_input_tokens(req: &NormalizedFlatRequest, is_gemini: bool) -> u64 {
    let media_tokens: u64 = if is_gemini { 258 } else { 1_600 };
    let mut total = 0u64;

    for d in &req.directives {
        if !d.text.trim().is_empty() {
            total = total.saturating_add(estimate_calibrated_text_tokens(&d.text) + 4);
        }
    }

    for it in &req.items {
        total = total.saturating_add(4);
        let block_tokens = match &it.block {
            FlatBlock::Text { text, .. } => estimate_calibrated_text_tokens(text),
            FlatBlock::Thinking { text, .. } => {
                text.as_deref().map_or(0, estimate_calibrated_text_tokens)
            }
            FlatBlock::ToolCall {
                name, args_json, ..
            } => estimate_calibrated_text_tokens(name)
                .saturating_add(estimate_calibrated_text_tokens(args_json))
                .saturating_add(16),
            FlatBlock::ToolResult {
                output_text,
                attachments,
                ..
            } => estimate_calibrated_text_tokens(output_text)
                .saturating_add((attachments.len() as u64).saturating_mul(media_tokens))
                .saturating_add(12),
            FlatBlock::Media(_) => media_tokens,
            FlatBlock::InlineToolOp(_) => 64,
        };
        total = total.saturating_add(block_tokens);
    }

    if !req.tools.is_empty() {
        total = total.saturating_add(16);
        for t in &req.tools {
            let tool_tok = estimate_calibrated_text_tokens(&t.name)
                .saturating_add(
                    t.description
                        .as_deref()
                        .map_or(0, estimate_calibrated_text_tokens),
                )
                .saturating_add(estimate_calibrated_text_tokens(&t.input_schema.to_string()))
                .saturating_add(16);
            total = total.saturating_add(tool_tok);
        }
    }

    if !req.items.is_empty() {
        total = total.saturating_add(3);
    }

    total.max(1)
}

/// Calibrates upstream `input_tokens` by subtracting gateway-injected net overhead tokens,
/// floored at a conservative fraction of the inbound local estimate so estimation jitter never
/// collapses valid caller tokens to zero.
pub fn calibrate_upstream_count_tokens(
    upstream_tokens: u64,
    inbound_estimate: u64,
    net_injected_overhead: u64,
) -> u64 {
    if net_injected_overhead == 0 {
        return upstream_tokens;
    }
    let floor = ((inbound_estimate * 6) / 10).max(1).min(upstream_tokens);
    upstream_tokens
        .saturating_sub(net_injected_overhead)
        .max(floor)
        .min(upstream_tokens)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn count_tokens_enabled_defaults_open_and_mode_forces_local() {
        assert!(is_count_tokens_enabled(&json!({})));
        assert!(is_count_tokens_enabled(&json!({ "compatibility": {} })));
        assert!(is_count_tokens_enabled(
            &json!({ "compatibility": { "count_tokens": true } })
        ));
        assert!(!is_count_tokens_enabled(
            &json!({ "compatibility": { "count_tokens": false } })
        ));

        assert_eq!(CountTokensMode::default(), CountTokensMode::Local);
        assert_eq!(
            CountTokensMode::from_routing_json(&json!({})),
            CountTokensMode::Local
        );
        assert_eq!(
            CountTokensMode::from_routing_json(
                &json!({ "compatibility": { "count_tokens_mode": "local" } })
            ),
            CountTokensMode::Local
        );
        assert_eq!(
            CountTokensMode::from_routing_json(
                &json!({ "compatibility": { "count_tokens_mode": "calibrated" } })
            ),
            CountTokensMode::Local
        );
        assert_eq!(
            CountTokensMode::from_routing_json(
                &json!({ "compatibility": { "count_tokens_mode": "passthrough" } })
            ),
            CountTokensMode::Local
        );
        assert_eq!(
            CountTokensMode::from_routing_json(
                &json!({ "compatibility": { "count_tokens_mode": "legacy_custom" } })
            ),
            CountTokensMode::Local
        );
    }

    #[test]
    fn calibrated_text_estimator_handles_cjk_and_ascii_accurately() {
        assert_eq!(estimate_calibrated_text_tokens(""), 0);
        assert_eq!(estimate_calibrated_text_tokens("hi"), 1);
        // 4 CJK chars -> 6 tokens (vs 12 bytes / 4 = 3 previously)
        assert_eq!(estimate_calibrated_text_tokens("你好世界"), 6);
        // Mixed CJK + ASCII
        assert_eq!(estimate_calibrated_text_tokens("你好hello"), 5);
    }

    #[test]
    fn calibrate_upstream_subtracts_net_overhead_and_respects_floor() {
        // Zero overhead preserves exact upstream count
        assert_eq!(calibrate_upstream_count_tokens(4242, 12, 0), 4242);
        // Normal calibration: 4182 upstream - 4170 injected = 12
        assert_eq!(calibrate_upstream_count_tokens(4182, 10, 4170), 12);
        // Overestimated overhead clamps cleanly at 60% inbound floor
        assert_eq!(calibrate_upstream_count_tokens(4150, 10, 4170), 6);
        // Never exceeds upstream
        assert_eq!(calibrate_upstream_count_tokens(5, 100, 10), 5);
    }
}
