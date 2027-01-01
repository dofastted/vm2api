use gateway_ir::{FlatBlock, NormalizedFlatRequest, SealedBlob, VendorProto};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CountTokensMode {
    #[default]
    Local,
    Calibrated,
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

pub fn is_count_tokens_enabled(routing_raw: &Value) -> bool {
    routing_raw
        .get("compatibility")
        .and_then(|c| c.get("count_tokens"))
        .and_then(Value::as_bool)
        != Some(false)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TokenEstimatorFamily {
    #[default]
    Claude,
    OpenAi,
    Gemini,
}

#[inline]
fn is_cjk_char(ch: char) -> bool {
    let cp = ch as u32;
    (0x2E80..=0x9FFF).contains(&cp)
        || (0xAC00..=0xD7AF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFE30..=0xFE4F).contains(&cp)
        || (0xFF00..=0xFFEF).contains(&cp)
        || (0x20000..=0x2FA1F).contains(&cp)
}

pub fn estimate_bpe_text_tokens(text: &str, family: TokenEstimatorFamily) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let (cjk_w, u4_w): (u64, u64) = match family {
        TokenEstimatorFamily::OpenAi => (80, 140),
        TokenEstimatorFamily::Claude => (120, 220),
        TokenEstimatorFamily::Gemini => (100, 180),
    };
    let mut total: u64 = 0;
    let mut in_alpha = false;
    let mut alpha_len: usize = 0;
    let mut digit_len: usize = 0;
    let mut prev_is_lower = false;
    let mut punct_run: usize = 0;

    if text.is_ascii() {
        let mut prev: u8 = 0;
        let mut run: usize = 0;
        for &b in text.as_bytes() {
            if b == prev {
                run += 1;
            } else {
                run = 1;
            }
            if b.is_ascii_alphabetic() {
                digit_len = 0;
                punct_run = 0;
                let is_upper = b.is_ascii_uppercase();
                if !in_alpha {
                    total = total.saturating_add(if prev == b'\'' { 20 } else { 100 });
                    in_alpha = true;
                    alpha_len = 1;
                } else if prev_is_lower && is_upper {
                    total = total.saturating_add(90);
                    alpha_len = 1;
                } else {
                    alpha_len += 1;
                    if alpha_len > 11 {
                        total = total.saturating_add(14);
                    }
                }
                prev_is_lower = b.is_ascii_lowercase();
            } else if b.is_ascii_digit() {
                in_alpha = false;
                alpha_len = 0;
                prev_is_lower = false;
                punct_run = 0;
                digit_len += 1;
                if digit_len % 3 == 1 {
                    total = total.saturating_add(100);
                }
            } else {
                in_alpha = false;
                alpha_len = 0;
                digit_len = 0;
                prev_is_lower = false;
                if b == b' ' {
                    punct_run = 0;
                    if run > 1 {
                        total = total.saturating_add(if run <= 4 { 6 } else { 2 });
                    }
                } else if matches!(b, b'\n' | b'\r' | b'\t') {
                    punct_run = 0;
                    total = total.saturating_add(if run == 1 {
                        60
                    } else if run <= 4 {
                        15
                    } else {
                        5
                    });
                } else {
                    punct_run += 1;
                    total = total.saturating_add(if run > 1 {
                        if run <= 4 { 12 } else { 2 }
                    } else if punct_run == 1 {
                        65
                    } else {
                        25
                    });
                }
            }
            prev = b;
        }
    } else {
        let mut prev_ch: char = '\0';
        let mut run: usize = 0;
        for ch in text.chars() {
            if ch == prev_ch {
                run += 1;
            } else {
                run = 1;
            }
            if ch.is_ascii() {
                let b = ch as u8;
                if b.is_ascii_alphabetic() {
                    digit_len = 0;
                    punct_run = 0;
                    let is_upper = b.is_ascii_uppercase();
                    if !in_alpha {
                        total = total.saturating_add(if prev_ch == '\'' { 20 } else { 100 });
                        in_alpha = true;
                        alpha_len = 1;
                    } else if prev_is_lower && is_upper {
                        total = total.saturating_add(90);
                        alpha_len = 1;
                    } else {
                        alpha_len += 1;
                        if alpha_len > 11 {
                            total = total.saturating_add(14);
                        }
                    }
                    prev_is_lower = b.is_ascii_lowercase();
                } else if b.is_ascii_digit() {
                    in_alpha = false;
                    alpha_len = 0;
                    prev_is_lower = false;
                    punct_run = 0;
                    digit_len += 1;
                    if digit_len % 3 == 1 {
                        total = total.saturating_add(100);
                    }
                } else {
                    in_alpha = false;
                    alpha_len = 0;
                    digit_len = 0;
                    prev_is_lower = false;
                    if b == b' ' {
                        punct_run = 0;
                        if run > 1 {
                            total = total.saturating_add(if run <= 4 { 6 } else { 2 });
                        }
                    } else if matches!(b, b'\n' | b'\r' | b'\t') {
                        punct_run = 0;
                        total = total.saturating_add(if run == 1 {
                            60
                        } else if run <= 4 {
                            15
                        } else {
                            5
                        });
                    } else {
                        punct_run += 1;
                        total = total.saturating_add(if run > 1 {
                            if run <= 4 { 12 } else { 2 }
                        } else if punct_run == 1 {
                            65
                        } else {
                            25
                        });
                    }
                }
            } else {
                digit_len = 0;
                prev_is_lower = false;
                punct_run = 0;
                if is_cjk_char(ch) {
                    in_alpha = false;
                    alpha_len = 0;
                    total = total.saturating_add(cjk_w);
                } else if ch.is_alphabetic() {
                    if !in_alpha {
                        total = total.saturating_add(100);
                        in_alpha = true;
                        alpha_len = 1;
                    } else {
                        alpha_len += 1;
                        if alpha_len > 6 {
                            total = total.saturating_add(20);
                        }
                    }
                } else {
                    in_alpha = false;
                    alpha_len = 0;
                    if ch.is_whitespace() {
                        if run > 1 {
                            total = total.saturating_add(4);
                        }
                    } else if ch.len_utf8() >= 4 {
                        total = total.saturating_add(u4_w);
                    } else {
                        total = total.saturating_add(if run == 1 { 70 } else { 10 });
                    }
                }
            }
            prev_ch = ch;
        }
    }

    total.div_ceil(100)
}

pub fn estimate_calibrated_text_tokens(text: &str) -> u64 {
    estimate_bpe_text_tokens(text, TokenEstimatorFamily::Claude)
}

pub fn estimate_calibrated_flat_input_tokens(req: &NormalizedFlatRequest, is_gemini: bool) -> u64 {
    let family = if is_gemini {
        TokenEstimatorFamily::Gemini
    } else {
        TokenEstimatorFamily::Claude
    };
    estimate_calibrated_flat_input_tokens_for_family(req, family)
}

pub fn estimate_calibrated_flat_input_tokens_for_family(
    req: &NormalizedFlatRequest,
    family: TokenEstimatorFamily,
) -> u64 {
    let media_tokens: u64 = if family == TokenEstimatorFamily::Gemini {
        258
    } else {
        1_600
    };
    let mut total = 0u64;

    for d in &req.directives {
        if !d.text.trim().is_empty() {
            total = total.saturating_add(estimate_bpe_text_tokens(&d.text, family) + 4);
        }
    }

    for it in &req.items {
        total = total.saturating_add(4);
        let block_tokens = match &it.block {
            FlatBlock::Text { text, .. } => estimate_bpe_text_tokens(text, family),
            FlatBlock::Thinking {
                text: None,
                sealed:
                    Some(SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        payload,
                    }),
                ..
            } if matches!(
                payload.get("type").and_then(Value::as_str),
                Some(
                    "apply_patch_call_output"
                        | "local_shell_call_output"
                        | "shell_call_output"
                        | "web_search_call_output"
                        | "mcp_call_output"
                        | "video_metadata_call_output"
                        | "video_read_call_output"
                        | "tool_search_output"
                )
            ) =>
            {
                let output = &payload["output"];
                let parts = output
                    .as_array()
                    .map_or(std::slice::from_ref(output), Vec::as_slice);
                parts
                    .iter()
                    .map(|part| {
                        if let Some(text) = part.as_str() {
                            return estimate_bpe_text_tokens(text, family);
                        }
                        ["text", "stdout", "stderr"]
                            .iter()
                            .filter_map(|key| part.get(*key).and_then(Value::as_str))
                            .map(|s| estimate_bpe_text_tokens(s, family))
                            .sum::<u64>()
                    })
                    .sum()
            }
            FlatBlock::Thinking { text, .. } => text
                .as_deref()
                .map_or(0, |t| estimate_bpe_text_tokens(t, family)),
            FlatBlock::ToolCall {
                name, args_json, ..
            } => estimate_bpe_text_tokens(name, family)
                .saturating_add(estimate_bpe_text_tokens(args_json, family))
                .saturating_add(16),
            FlatBlock::ToolResult {
                output_text,
                attachments,
                ..
            } => estimate_bpe_text_tokens(output_text, family)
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
            let tool_tok = estimate_bpe_text_tokens(&t.name, family)
                .saturating_add(
                    t.description
                        .as_deref()
                        .map_or(0, |d| estimate_bpe_text_tokens(d, family)),
                )
                .saturating_add(estimate_bpe_text_tokens(
                    &t.input_schema.to_string(),
                    family,
                ))
                .saturating_add(16);
            total = total.saturating_add(tool_tok);
        }
    }

    if !req.items.is_empty() {
        total = total.saturating_add(3);
    }

    total.max(1)
}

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
    fn responses_opaque_output_counts_visible_text_only() {
        use crate::wire::{InboundParser, openai_responses::OpenAiResponsesWireParser};
        let count = |item: Value| {
            let raw = serde_json::to_vec(&json!({"model":"gpt-5.4","input":[item]})).unwrap();
            let mut req = OpenAiResponsesWireParser
                .parse(&raw, &http::HeaderMap::new())
                .unwrap();
            req.after_parse();
            estimate_calibrated_flat_input_tokens(&req, false)
        };
        let patch =
            |n| json!({"type":"apply_patch_call_output","call_id":"ap","output":"x".repeat(n)});
        assert_eq!(
            count(patch(10000)) - count(patch(1)),
            estimate_calibrated_text_tokens(&"x".repeat(10000)) - 1
        );
        let shell = |n| json!({"type":"shell_call_output","call_id":"sh","output":[{"stdout":"a".repeat(n),"stderr":"b".repeat(n)}]});
        assert!(count(shell(10000)) > count(shell(1)));
        let binary = |n| json!({"type":"computer_call_output","output":{"type":"computer_screenshot","image_url":"x".repeat(n)}});
        assert_eq!(count(binary(1)), count(binary(10000)));
        let sealed = |n| json!({"type":"compaction","encrypted_content":"x".repeat(n)});
        assert_eq!(count(sealed(1)), count(sealed(10000)));
    }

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
        assert_eq!(estimate_calibrated_text_tokens("你好世界"), 5);
        assert_eq!(estimate_calibrated_text_tokens("你好hello"), 4);
        assert!(
            estimate_bpe_text_tokens("    ".repeat(500).as_str(), TokenEstimatorFamily::OpenAi)
                < 100
        );
        assert_eq!(
            estimate_bpe_text_tokens("123456789", TokenEstimatorFamily::OpenAi),
            3
        );
    }

    #[test]
    fn calibrate_upstream_subtracts_net_overhead_and_respects_floor() {
        assert_eq!(calibrate_upstream_count_tokens(4242, 12, 0), 4242);
        assert_eq!(calibrate_upstream_count_tokens(4182, 10, 4170), 12);
        assert_eq!(calibrate_upstream_count_tokens(4150, 10, 4170), 6);
        assert_eq!(calibrate_upstream_count_tokens(5, 100, 10), 5);
    }
}
