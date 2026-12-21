//! CRAGGemini ACP prompt text byte-budget policy, measurement, and compact UTF-8 trimming.

use crate::BuildError;
use gateway_ir::AttemptDraft;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{GeminiNativeBuilderConfig, GeminiNativePayload};

/// Default single-request prompt text byte ceiling on CRAGGemini ACP (`config/agy-acp-spec.json`).
pub const DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES: usize = 190_000;

/// Hard per-turn OOM text byte ceiling (`4 MiB`) enforced even under `AcpPromptOverflowPolicy::Truncate`.
pub const DEFAULT_MAX_ACP_OOM_TEXT_BYTES: usize = 4 * 1024 * 1024;

/// Overflow policy for CRAGGemini ACP prompt text (`config/agy-acp-spec.json`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpPromptOverflowPolicy {
    /// Delegates `> 190KB` prompts to CRAGGemini layered truncation and enforces only the `4 MiB` OOM ceiling.
    #[default]
    Truncate,
    /// Hard-rejects single-turn / prompt text exceeding `max_acp_prompt_text_bytes`.
    Reject,
}

pub(super) fn effective_acp_limits(
    config: &GeminiNativeBuilderConfig,
    draft: &AttemptDraft,
) -> (usize, usize, AcpPromptOverflowPolicy) {
    let extra = &draft.passthrough().extra_fields;
    let acp_obj = extra
        .get("acp_policy")
        .or_else(|| extra.get("gateway_policy"))
        .and_then(Value::as_object);
    let max_acp = config.admin_max_acp_prompt_text_bytes.unwrap_or_else(|| {
        extra
            .get("max_acp_prompt_text_bytes")
            .or_else(|| acp_obj.and_then(|o| o.get("max_acp_prompt_text_bytes")))
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .filter(|&v| v > 0)
            .unwrap_or(config.max_acp_prompt_text_bytes)
    });
    let max_oom = extra
        .get("max_acp_system_prompt_append_bytes")
        .or_else(|| acp_obj.and_then(|o| o.get("max_acp_system_prompt_append_bytes")))
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .filter(|&v| v > 0)
        .unwrap_or(config.max_oom_text_bytes);
    let policy = extra
        .get("prompt_overflow_policy")
        .or_else(|| acp_obj.and_then(|o| o.get("prompt_overflow_policy")))
        .and_then(Value::as_str)
        .map(|s| match s.trim().to_ascii_lowercase().as_str() {
            "reject" => AcpPromptOverflowPolicy::Reject,
            "truncate" => AcpPromptOverflowPolicy::Truncate,
            _ => config.prompt_overflow_policy,
        })
        .filter(|_| config.prompt_overflow_policy != AcpPromptOverflowPolicy::Reject)
        .unwrap_or(config.prompt_overflow_policy);
    (max_acp, max_oom, policy)
}

pub(super) fn enforce_crag_acp_prompt_budget(
    config: &GeminiNativeBuilderConfig,
    draft: &AttemptDraft,
    is_compact: bool,
    payload: &mut GeminiNativePayload,
) -> Result<(), BuildError> {
    let (max_acp, max_oom, overflow_policy) = effective_acp_limits(config, draft);
    let effective_limit = match overflow_policy {
        AcpPromptOverflowPolicy::Reject => max_acp.min(max_oom),
        AcpPromptOverflowPolicy::Truncate => max_oom,
    };
    let max_turn_bytes = measure_max_user_turn_text_bytes(payload);
    let total_bytes = measure_acp_prompt_text_bytes(payload);
    // An admin `acp_overrides` reject (builder config) bounds the single user turn, like Node;
    // `/compact` and the legacy `acp_policy` / `acp_spec` reject keep the whole-payload check.
    let per_turn_reject = config.prompt_overflow_policy == AcpPromptOverflowPolicy::Reject;
    let checked_bytes = match overflow_policy {
        AcpPromptOverflowPolicy::Reject if !per_turn_reject || is_compact => {
            total_bytes.max(max_turn_bytes)
        }
        _ => max_turn_bytes,
    };
    if checked_bytes > effective_limit {
        if is_compact {
            trim_compact_gemini_payload_to_fit(payload, effective_limit, overflow_policy);
        } else {
            return Err(BuildError::InvalidDraft(format!(
                "Gemini ACP prompt text bytes ({checked_bytes}) exceed limit ({effective_limit}, policy={overflow_policy:?})"
            )));
        }
    }
    Ok(())
}

pub(super) fn measure_max_user_turn_text_bytes(payload: &GeminiNativePayload) -> usize {
    let mut max_turn = 0usize;
    for turn in &payload.contents {
        let is_user = turn
            .get("role")
            .and_then(Value::as_str)
            .is_none_or(|r| r == "user");
        if !is_user {
            continue;
        }
        let mut turn_bytes = 0usize;
        let mut text_count = 0usize;
        if let Some(parts) = turn.get("parts").and_then(Value::as_array) {
            for p in parts {
                if p.get("thought").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    if !t.is_empty() {
                        if text_count > 0 {
                            turn_bytes += 1; // `\n` separator in `mergedUserTextPieces.join('\n')`
                        }
                        turn_bytes += t.len();
                        text_count += 1;
                    }
                }
            }
        }
        max_turn = max_turn.max(turn_bytes);
    }
    max_turn
}

pub(super) fn measure_acp_prompt_text_bytes(payload: &GeminiNativePayload) -> usize {
    let mut total = 0usize;
    if let Some(sys) = &payload.system_instruction {
        if let Some(parts) = sys.get("parts").and_then(Value::as_array) {
            for p in parts {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    total += t.len();
                }
            }
        }
    }
    for turn in &payload.contents {
        if let Some(parts) = turn.get("parts").and_then(Value::as_array) {
            for p in parts {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    total += t.len();
                } else if let Some(fr) = p.get("functionResponse") {
                    total += fr.to_string().len();
                }
            }
        }
    }
    total
}

fn floor_char_boundary_utf8(s: &str, idx: usize) -> usize {
    let mut end = idx.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn ceil_char_boundary_utf8(s: &str, idx: usize) -> usize {
    let mut start = idx.min(s.len());
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    start
}

fn truncate_utf8_keep_head_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes == 0 {
        return String::new();
    }
    let worst_marker = format!(
        "\n[... omitted {} bytes during compaction ...]\n",
        text.len()
    );
    if max_bytes <= worst_marker.len() {
        return text[..floor_char_boundary_utf8(text, max_bytes)].to_owned();
    }
    let budget = max_bytes - worst_marker.len();
    let head_budget = (budget * 2) / 5;
    let tail_budget = budget - head_budget;
    let head_end = floor_char_boundary_utf8(text, head_budget);
    let tail_start =
        ceil_char_boundary_utf8(text, text.len().saturating_sub(tail_budget)).max(head_end);
    let omitted = tail_start.saturating_sub(head_end);
    let marker = format!("\n[... omitted {omitted} bytes during compaction ...]\n");
    let mut out = String::with_capacity(head_end + marker.len() + (text.len() - tail_start));
    out.push_str(&text[..head_end]);
    out.push_str(&marker);
    out.push_str(&text[tail_start..]);
    debug_assert!(out.len() <= max_bytes);
    out
}

fn trim_compact_gemini_payload_to_fit(
    payload: &mut GeminiNativePayload,
    effective_limit: usize,
    overflow_policy: AcpPromptOverflowPolicy,
) {
    let exceeds = |p: &GeminiNativePayload| -> bool {
        let max_turn = measure_max_user_turn_text_bytes(p);
        let total = measure_acp_prompt_text_bytes(p);
        match overflow_policy {
            AcpPromptOverflowPolicy::Reject => total.max(max_turn) > effective_limit,
            AcpPromptOverflowPolicy::Truncate => max_turn > effective_limit,
        }
    };

    // 1. Shed oversized system instruction text parts first (> 8 KiB)
    if exceeds(payload) {
        if let Some(sys) = payload.system_instruction.as_mut() {
            if let Some(parts) = sys.get_mut("parts").and_then(Value::as_array_mut) {
                for p in parts.iter_mut() {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        if t.len() > 8_192 {
                            p["text"] = Value::String(truncate_utf8_keep_head_tail(t, 8_192));
                        }
                    }
                }
            }
        }
    }

    // 2. Drop older middle turns while keeping opening turn (index 0) and trailing compact turn(s)
    if exceeds(payload) && payload.contents.len() > 2 {
        let mut dropped_any = false;
        while exceeds(payload) && payload.contents.len() > 2 {
            payload.contents.remove(1);
            dropped_any = true;
        }
        if dropped_any {
            if let Some(first_parts) = payload
                .contents
                .first_mut()
                .and_then(|c| c.get_mut("parts"))
                .and_then(Value::as_array_mut)
            {
                first_parts.push(json!({
                    "text": "[... older middle conversation turns omitted during compaction ...]"
                }));
            }
        }
    }

    // 3. Ensure every individual user turn fits `effective_limit` via UTF-8 head+tail trimming
    for turn in &mut payload.contents {
        let Some(parts) = turn.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        let text_indices: Vec<usize> = parts
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                (p.get("thought").and_then(Value::as_bool) != Some(true)
                    && p.get("text").and_then(Value::as_str).is_some())
                .then_some(i)
            })
            .collect();
        if text_indices.is_empty() {
            continue;
        }
        let sep_bytes = text_indices.len().saturating_sub(1);
        let turn_text_bytes: usize = text_indices
            .iter()
            .map(|&i| parts[i]["text"].as_str().map_or(0, str::len))
            .sum::<usize>()
            + sep_bytes;
        if turn_text_bytes > effective_limit {
            let per_part_cap = effective_limit
                .saturating_sub(sep_bytes)
                .checked_div(text_indices.len())
                .unwrap_or(0);
            for &i in &text_indices {
                if let Some(t) = parts[i].get("text").and_then(Value::as_str) {
                    if t.len() > per_part_cap {
                        parts[i]["text"] =
                            Value::String(truncate_utf8_keep_head_tail(t, per_part_cap));
                    }
                }
            }
        }
    }

    // 4. Final total-bytes guard for `Reject` policy (including system_instruction + functionResponse)
    for _ in 0..3 {
        if !exceeds(payload) {
            break;
        }
        let total = measure_acp_prompt_text_bytes(payload);
        if total <= effective_limit {
            break;
        }
        let ratio = ((effective_limit as f64 / total as f64) * 0.80).clamp(0.10, 0.85);
        if let Some(sys) = payload.system_instruction.as_mut() {
            if let Some(parts) = sys.get_mut("parts").and_then(Value::as_array_mut) {
                for p in parts.iter_mut() {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        let cap = ((t.len() as f64 * ratio) as usize).max(128).min(t.len());
                        if t.len() > cap {
                            p["text"] = Value::String(truncate_utf8_keep_head_tail(t, cap));
                        }
                    }
                }
            }
        }
        for turn in &mut payload.contents {
            let Some(parts) = turn.get_mut("parts").and_then(Value::as_array_mut) else {
                continue;
            };
            for p in parts.iter_mut() {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    let cap = ((t.len() as f64 * ratio) as usize).max(128).min(t.len());
                    if t.len() > cap {
                        p["text"] = Value::String(truncate_utf8_keep_head_tail(t, cap));
                    }
                } else if let Some(fr) = p.get("functionResponse") {
                    let serialized = fr.to_string();
                    let cap = ((serialized.len() as f64 * ratio) as usize)
                        .max(128)
                        .min(serialized.len());
                    if serialized.len() > cap {
                        *p = json!({
                            "text": truncate_utf8_keep_head_tail(&serialized, cap)
                        });
                    }
                }
            }
        }
    }
}
