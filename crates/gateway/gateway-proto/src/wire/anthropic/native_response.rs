//! Zero-loss native Anthropic non-streaming JSON passthrough and direct SSE-to-Message assembly.

use super::{record_advisor_block_owner, record_anthropic_signature_owner};
use crate::wire::error_localize::is_context_length_exceeded_message;
use bytes::Bytes;
use compact_str::CompactString;
use gateway_ir::{CanonicalStreamError, FlatStopReason, FlatUsage};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

// ============================================================================
// Native Anthropic Non-Streaming Passthrough / Direct SSE Assembler (Zero-Loss)
// ============================================================================

/// Outcome of preserving or assembling an official Anthropic non-streaming Message JSON
/// without lossy round-tripping through `FlatResultCollector` / `AnthropicResponseRenderer`.
#[derive(Clone, Debug)]
pub struct NativeAnthropicMessageResult {
    pub body_bytes: Bytes,
    pub usage: FlatUsage,
    pub service_tier: Option<CompactString>,
    pub stop_reason: FlatStopReason,
    pub stop_details_category: Option<CompactString>,
    pub web_search_requests: u32,
    pub usage_iterations: Option<Vec<Value>>,
    pub message_id: Option<String>,
}

fn classify_anthropic_stream_error_code(raw_code: &str) -> (u16, bool) {
    match raw_code {
        "rate_limit_error" => (429, true),
        "overloaded_error" => (529, true),
        "api_error" => (502, true),
        "timeout_error" => (504, true),
        "authentication_error" => (401, false),
        "permission_error" => (403, false),
        "not_found_error" => (404, false),
        "request_too_large" => (413, false),
        "invalid_request_error" => (400, false),
        _ => (502, false),
    }
}

fn map_wire_stop_reason(raw: &str) -> FlatStopReason {
    match raw.trim() {
        "end_turn" | "" => FlatStopReason::EndTurn,
        "tool_use" => FlatStopReason::ToolUse,
        "max_tokens" => FlatStopReason::MaxTokens,
        "stop_sequence" => FlatStopReason::StopSequence,
        "pause_turn" => FlatStopReason::PauseTurn,
        "refusal" => FlatStopReason::Refusal,
        other => FlatStopReason::Other(CompactString::from(other)),
    }
}

fn extract_flat_usage_from_anthropic_value(u: &Map<String, Value>) -> FlatUsage {
    let cc = u.get("cache_creation").and_then(Value::as_object);
    FlatUsage {
        input_tokens: u.get("input_tokens").and_then(Value::as_u64),
        output_tokens: u.get("output_tokens").and_then(Value::as_u64),
        cache_read_input_tokens: u.get("cache_read_input_tokens").and_then(Value::as_u64),
        cache_creation_input_tokens: u.get("cache_creation_input_tokens").and_then(Value::as_u64),
        cache_creation_5m_tokens: cc
            .and_then(|c| c.get("ephemeral_5m_input_tokens"))
            .and_then(Value::as_u64),
        cache_creation_1h_tokens: cc
            .and_then(|c| c.get("ephemeral_1h_input_tokens"))
            .and_then(Value::as_u64),
        reasoning_tokens: u.get("thinking_output_tokens").and_then(Value::as_u64),
        web_search_requests: u
            .get("server_tool_use")
            .and_then(|s| s.get("web_search_requests"))
            .and_then(Value::as_u64),
        ..Default::default()
    }
}

fn merge_anthropic_usage_json(dst: &mut Map<String, Value>, src: &Map<String, Value>) {
    for (k, v) in src {
        match k.as_str() {
            "input_tokens" | "cache_read_input_tokens" | "cache_creation_input_tokens" => {
                let incoming = v.as_u64().unwrap_or(0);
                let existing = dst.get(k).and_then(Value::as_u64).unwrap_or(0);
                if incoming > 0 || existing == 0 || !dst.contains_key(k) {
                    dst.insert(k.clone(), v.clone());
                }
            }
            "cache_creation" => {
                if let Some(src_cc) = v.as_object() {
                    let entry = dst
                        .entry(k.clone())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(dst_cc) = entry.as_object_mut() {
                        for (ck, cv) in src_cc {
                            let incoming = cv.as_u64().unwrap_or(0);
                            let existing = dst_cc.get(ck).and_then(Value::as_u64).unwrap_or(0);
                            if incoming > 0 || existing == 0 || !dst_cc.contains_key(ck) {
                                dst_cc.insert(ck.clone(), cv.clone());
                            }
                        }
                    } else {
                        *entry = v.clone();
                    }
                } else {
                    dst.insert(k.clone(), v.clone());
                }
            }
            _ => {
                if !v.is_null() || !dst.contains_key(k) {
                    dst.insert(k.clone(), v.clone());
                }
            }
        }
    }
}

fn record_message_signature_owners(msg: &Value, origin_account_id: Option<&str>) {
    let Some(acct) = origin_account_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let Some(blocks) = msg.get("content").and_then(Value::as_array) else {
        return;
    };
    for blk in blocks {
        let Some(bobj) = blk.as_object() else {
            continue;
        };
        match bobj.get("type").and_then(Value::as_str).unwrap_or("") {
            "thinking" | "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                if let Some(sig) = bobj
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    record_anthropic_signature_owner(sig, acct);
                }
            }
            "redacted_thinking" => {
                if let Some(data) = bobj
                    .get("data")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    record_anthropic_signature_owner(data, acct);
                }
            }
            "advisor_tool_result" | "advisor_redacted_result" => {
                record_advisor_block_owner(blk, acct);
            }
            _ => {}
        }
    }
}

fn restore_json_strings_in_place(
    val: &mut Value,
    id_map: &gateway_ir::AttemptIdMap,
    force_win_forward_slash: bool,
) -> bool {
    match val {
        Value::String(s) => {
            let restored =
                id_map.restore_virtual_paths_in_text_with_style(s, force_win_forward_slash);
            let restored = id_map.restore_git_shas_in_text(&restored);
            let restored = id_map.restore_brand_aliases_in_text(&restored);
            if restored != *s {
                *s = restored;
                true
            } else {
                false
            }
        }
        Value::Array(arr) => {
            let mut changed = false;
            for item in arr {
                changed |= restore_json_strings_in_place(item, id_map, force_win_forward_slash);
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            for v in map.values_mut() {
                changed |= restore_json_strings_in_place(v, id_map, force_win_forward_slash);
            }
            changed
        }
        _ => false,
    }
}

fn restore_text_paths_in_message(msg: &mut Value, id_map: &gateway_ir::AttemptIdMap) -> bool {
    let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for blk in blocks {
        if gateway_ir::is_anthropic_opaque_tool_block(blk) {
            changed |= gateway_ir::restore_anthropic_opaque_tool_block(blk, id_map);
            continue;
        }
        let Some(obj) = blk.as_object_mut() else {
            continue;
        };
        let btype = obj.get("type").and_then(Value::as_str).unwrap_or("");
        match btype {
            "text" => {
                if let Some(Value::String(s)) = obj.get_mut("text") {
                    let restored = id_map.restore_mapped_text_cow_for_response(s).into_owned();
                    let restored = id_map.restore_git_shas_in_text(&restored);
                    let restored = id_map.restore_brand_aliases_in_text(&restored);
                    if restored != *s {
                        *s = restored;
                        changed = true;
                    }
                }
            }
            "thinking" => {
                if let Some(Value::String(s)) = obj.get_mut("thinking") {
                    let restored = id_map.restore_mapped_text_cow_for_response(s).into_owned();
                    let restored = id_map.restore_git_shas_in_text(&restored);
                    let restored = id_map.restore_brand_aliases_in_text(&restored);
                    if restored != *s {
                        *s = restored;
                        changed = true;
                    }
                }
            }
            "tool_use" => {
                let force_win_forward = obj.get("name").and_then(Value::as_str).is_some_and(|n| {
                    gateway_ir::tool_prefers_win_forward_slash(id_map.to_client_tool_name(n))
                });
                if let Some(input) = obj.get_mut("input") {
                    changed |= restore_json_strings_in_place(input, id_map, force_win_forward);
                }
            }
            _ => {}
        }
    }
    changed
}

#[allow(clippy::too_many_arguments)]
fn build_native_message_result_with_cipher(
    mut message: Value,
    raw_bytes_if_unchanged: Option<&[u8]>,
    origin_account_id: Option<&str>,
    tool_id_seed: Option<&str>,
    tool_id_restore: Option<&std::collections::BTreeMap<String, String>>,
    tool_name_restore: Option<&std::collections::BTreeMap<String, String>>,
    text_path_restore: Option<&gateway_ir::AttemptIdMap>,
    thinking_sig_cipher: Option<&crate::thinking_sig_cipher::ThinkingSigCipher>,
) -> Result<NativeAnthropicMessageResult, CanonicalStreamError> {
    if message.get("type").and_then(Value::as_str) == Some("error") {
        let err_obj = message
            .get("error")
            .and_then(Value::as_object)
            .or_else(|| message.as_object());
        let raw_code = err_obj
            .and_then(|e| e.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("api_error");
        let msg_text = err_obj
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("upstream Anthropic error")
            .to_owned();
        let (status, retryable) = classify_anthropic_stream_error_code(raw_code);
        return Err(CanonicalStreamError {
            is_context_length_exceeded: is_context_length_exceeded_message(&msg_text),
            code: CompactString::from(raw_code),
            message: msg_text,
            status,
            retryable,
        });
    }

    let mut modified = false;
    if message
        .as_object_mut()
        .and_then(|o| o.remove("_kin_provider_result"))
        .is_some()
    {
        modified = true;
    }
    if let Some(rev) = tool_name_restore.filter(|m| !m.is_empty()) {
        modified |= crate::body_prep::restore_tool_names_in_response(&mut message, rev);
    }
    if tool_id_seed.is_some() || tool_id_restore.is_some_and(|m| !m.is_empty()) {
        modified |=
            crate::tool_id::restore_tool_ids_in_event(&mut message, tool_id_seed, tool_id_restore);
    }
    if let Some(id_map) = text_path_restore.filter(|m| m.has_text_path_rewrites()) {
        modified |= restore_text_paths_in_message(&mut message, id_map);
    }

    record_message_signature_owners(&message, origin_account_id);

    if let Some(cipher) = thinking_sig_cipher.filter(|c| c.is_enabled())
        && let Some(arr) = message.get_mut("content").and_then(Value::as_array_mut)
    {
        let mut recorded_response = false;
        for blk in arr.iter_mut() {
            let Some(obj) = blk.as_object_mut() else {
                continue;
            };
            match obj.get("type").and_then(Value::as_str) {
                Some("thinking") => {
                    cipher.record_outbound_thinking_block(&mut recorded_response);
                    if let Some(raw_sig) = obj
                        .get("signature")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                    {
                        let enc = cipher.encrypt_outbound(
                            &raw_sig,
                            gateway_ir::VendorProto::Anthropic,
                            origin_account_id,
                            false,
                        );
                        obj.insert("signature".to_owned(), Value::String(enc));
                        modified = true;
                    }
                }
                Some("redacted_thinking") => {
                    cipher.record_outbound_redacted_thinking_block();
                }
                _ => {}
            }
        }
    }

    let usage_obj = message.get("usage").and_then(Value::as_object);
    let usage = usage_obj
        .map(extract_flat_usage_from_anthropic_value)
        .unwrap_or_default();
    let service_tier = usage_obj
        .and_then(|u| u.get("service_tier"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from);
    let web_search_requests = usage_obj
        .and_then(|u| u.get("server_tool_use"))
        .and_then(|s| s.get("web_search_requests"))
        .and_then(Value::as_u64)
        .map(|v| v.min(u32::MAX as u64) as u32)
        .unwrap_or(0);
    let usage_iterations = usage_obj
        .and_then(|u| u.get("iterations"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .cloned();
    let stop_reason = message
        .get("stop_reason")
        .and_then(Value::as_str)
        .map(map_wire_stop_reason)
        .unwrap_or(FlatStopReason::EndTurn);
    let stop_details_category = message
        .get("stop_details")
        .and_then(|sd| sd.get("category"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from);

    let message_id = message
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let body_bytes = match (raw_bytes_if_unchanged, modified) {
        (Some(raw), false) => Bytes::copy_from_slice(raw),
        _ => Bytes::from(
            serde_json::to_vec(&message).map_err(|e| CanonicalStreamError {
                code: CompactString::const_new("upstream_encode_error"),
                message: e.to_string(),
                status: 502,
                retryable: false,
                is_context_length_exceeded: false,
            })?,
        ),
    };

    Ok(NativeAnthropicMessageResult {
        body_bytes,
        usage,
        service_tier,
        stop_reason,
        stop_details_category,
        web_search_requests,
        usage_iterations,
        message_id,
    })
}

/// Preserves an official Anthropic non-streaming JSON body verbatim (re-serializing ONLY if
/// tool-name or tool-ID restoration mutates a field), while extracting billing/usage facts and
/// recording thinking signature owners.
pub fn finalize_native_anthropic_json(
    raw_bytes: &[u8],
    origin_account_id: Option<&str>,
    tool_id_seed: Option<&str>,
    tool_id_restore: Option<&std::collections::BTreeMap<String, String>>,
    tool_name_restore: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<NativeAnthropicMessageResult, CanonicalStreamError> {
    finalize_native_anthropic_json_with_id_map(
        raw_bytes,
        origin_account_id,
        tool_id_seed,
        tool_id_restore,
        tool_name_restore,
        None,
    )
}

/// Same as [`finalize_native_anthropic_json`] plus targeted virtual-path / Git-SHA restoration
/// on `text`, `thinking`, and `tool_use.input` strings without dropping any native Anthropic fields.
pub fn finalize_native_anthropic_json_with_id_map(
    raw_bytes: &[u8],
    origin_account_id: Option<&str>,
    tool_id_seed: Option<&str>,
    tool_id_restore: Option<&std::collections::BTreeMap<String, String>>,
    tool_name_restore: Option<&std::collections::BTreeMap<String, String>>,
    text_path_restore: Option<&gateway_ir::AttemptIdMap>,
) -> Result<NativeAnthropicMessageResult, CanonicalStreamError> {
    finalize_native_anthropic_json_with_cipher(
        raw_bytes,
        origin_account_id,
        tool_id_seed,
        tool_id_restore,
        tool_name_restore,
        text_path_restore,
        None,
    )
}

pub fn finalize_native_anthropic_json_with_cipher(
    raw_bytes: &[u8],
    origin_account_id: Option<&str>,
    tool_id_seed: Option<&str>,
    tool_id_restore: Option<&std::collections::BTreeMap<String, String>>,
    tool_name_restore: Option<&std::collections::BTreeMap<String, String>>,
    text_path_restore: Option<&gateway_ir::AttemptIdMap>,
    thinking_sig_cipher: Option<&crate::thinking_sig_cipher::ThinkingSigCipher>,
) -> Result<NativeAnthropicMessageResult, CanonicalStreamError> {
    let message: Value = serde_json::from_slice(raw_bytes).map_err(|e| CanonicalStreamError {
        code: CompactString::const_new("upstream_decode_error"),
        message: format!("invalid upstream Anthropic JSON: {e}"),
        status: 502,
        retryable: true,
        is_context_length_exceeded: false,
    })?;
    if !message.is_object() {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("upstream_decode_error"),
            message: "upstream Anthropic JSON must be an object".to_owned(),
            status: 502,
            retryable: true,
            is_context_length_exceeded: false,
        });
    }
    build_native_message_result_with_cipher(
        message,
        Some(raw_bytes),
        origin_account_id,
        tool_id_seed,
        tool_id_restore,
        tool_name_restore,
        text_path_restore,
        thinking_sig_cipher,
    )
}

/// Assembles a native Anthropic non-streaming `Message` JSON directly from upstream Anthropic SSE
/// frames while preserving ALL official fields (`container`, `stop_details`, `context_management`,
/// `usage.inference_geo`, `usage.service_tier`, `usage.cache_creation`, `0` cache counts,
/// `thinking.signature`, `text.citations` + `citations_delta`, `tool_use.caller`, `compaction`,
/// `server_tool_use`, `advisor_*`).
pub fn assemble_native_anthropic_message_from_sse(
    frames: &[(Option<String>, String)],
    origin_account_id: Option<&str>,
    tool_id_seed: Option<&str>,
    tool_id_restore: Option<&std::collections::BTreeMap<String, String>>,
    tool_name_restore: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<NativeAnthropicMessageResult, CanonicalStreamError> {
    assemble_native_anthropic_message_from_sse_with_id_map(
        frames,
        origin_account_id,
        tool_id_seed,
        tool_id_restore,
        tool_name_restore,
        None,
    )
}

/// Same as [`assemble_native_anthropic_message_from_sse`] plus targeted virtual-path / Git-SHA
/// restoration on `text`, `thinking`, and reassembled `tool_use.input` strings without dropping
/// any native Anthropic fields.
pub fn assemble_native_anthropic_message_from_sse_with_id_map(
    frames: &[(Option<String>, String)],
    origin_account_id: Option<&str>,
    tool_id_seed: Option<&str>,
    tool_id_restore: Option<&std::collections::BTreeMap<String, String>>,
    tool_name_restore: Option<&std::collections::BTreeMap<String, String>>,
    text_path_restore: Option<&gateway_ir::AttemptIdMap>,
) -> Result<NativeAnthropicMessageResult, CanonicalStreamError> {
    assemble_native_anthropic_message_from_sse_with_cipher(
        frames,
        origin_account_id,
        tool_id_seed,
        tool_id_restore,
        tool_name_restore,
        text_path_restore,
        None,
    )
}

pub fn assemble_native_anthropic_message_from_sse_with_cipher(
    frames: &[(Option<String>, String)],
    origin_account_id: Option<&str>,
    tool_id_seed: Option<&str>,
    tool_id_restore: Option<&std::collections::BTreeMap<String, String>>,
    tool_name_restore: Option<&std::collections::BTreeMap<String, String>>,
    text_path_restore: Option<&gateway_ir::AttemptIdMap>,
    thinking_sig_cipher: Option<&crate::thinking_sig_cipher::ThinkingSigCipher>,
) -> Result<NativeAnthropicMessageResult, CanonicalStreamError> {
    let mut message: Option<Map<String, Value>> = None;
    let mut blocks: std::collections::BTreeMap<usize, Value> = std::collections::BTreeMap::new();
    let mut tool_json_bufs: HashMap<usize, String> = HashMap::new();
    let mut open_blocks: HashSet<usize> = HashSet::new();
    let mut saw_message_stop = false;
    let mut provider_usage: Option<Map<String, Value>> = None;

    for (ev_name, data) in frames {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            continue;
        }
        if let Some(name) = ev_name.as_deref().map(str::trim) {
            if matches!(name, "ping" | "kin_outbound_headers" | "response_headers") {
                continue;
            }
        }
        let parsed: Value = serde_json::from_str(trimmed).map_err(|e| CanonicalStreamError {
            code: CompactString::const_new("upstream_decode_error"),
            message: format!("malformed Anthropic SSE JSON: {e}"),
            status: 502,
            retryable: false,
            is_context_length_exceeded: false,
        })?;
        let Some(obj) = parsed.as_object() else {
            continue;
        };
        let ev_type = ev_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| obj.get("type").and_then(Value::as_str))
            .unwrap_or("");

        match ev_type {
            "ping" | "kin_outbound_headers" | "response_headers" => {}
            "kin_provider_result" => {
                if let Some(u) = obj.get("usage").and_then(Value::as_object) {
                    provider_usage = Some(u.clone());
                }
            }
            "error" => return Err(crate::anthropic_sse_error(&parsed)),
            "message_start" => {
                if let Some(msg_obj) = obj.get("message").and_then(Value::as_object) {
                    let mut m = msg_obj.clone();
                    if let Some(init_content) = m.get("content").and_then(Value::as_array) {
                        for (idx, blk) in init_content.iter().enumerate() {
                            blocks.insert(idx, blk.clone());
                        }
                    }
                    m.insert("content".to_owned(), Value::Array(Vec::new()));
                    message = Some(m);
                }
            }
            "content_block_start" => {
                let idx = obj
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(blocks.len());
                if let Some(cb) = obj.get("content_block").cloned() {
                    blocks.insert(idx, cb);
                    open_blocks.insert(idx);
                }
            }
            "content_block_delta" => {
                let idx = obj
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(0);
                let Some(delta) = obj.get("delta").and_then(Value::as_object) else {
                    continue;
                };
                let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                if let Some(blk) = blocks.get_mut(&idx).and_then(Value::as_object_mut) {
                    match delta_type {
                        "text_delta" => {
                            if let Some(t) = delta.get("text").and_then(Value::as_str) {
                                let cur = blk
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                blk.insert("text".to_owned(), Value::String(format!("{cur}{t}")));
                            }
                        }
                        "thinking_delta" => {
                            if let Some(t) = delta.get("thinking").and_then(Value::as_str) {
                                let cur = blk
                                    .get("thinking")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                blk.insert(
                                    "thinking".to_owned(),
                                    Value::String(format!("{cur}{t}")),
                                );
                            }
                        }
                        "signature_delta" => {
                            if let Some(s) = delta.get("signature").and_then(Value::as_str) {
                                let cur = blk
                                    .get("signature")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                blk.insert(
                                    "signature".to_owned(),
                                    Value::String(format!("{cur}{s}")),
                                );
                            }
                        }
                        "input_json_delta" => {
                            let part = delta
                                .get("partial_json")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            tool_json_bufs.entry(idx).or_default().push_str(part);
                        }
                        "citations_delta" => {
                            if let Some(citation) = delta.get("citation").filter(|v| !v.is_null()) {
                                let entry = blk
                                    .entry("citations".to_owned())
                                    .or_insert_with(|| Value::Array(Vec::new()));
                                if let Some(arr) = entry.as_array_mut() {
                                    arr.push(citation.clone());
                                }
                            }
                        }
                        "compaction_delta" => {
                            if let Some(c) = delta.get("content").and_then(Value::as_str) {
                                let cur = blk
                                    .get("content")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                blk.insert(
                                    "content".to_owned(),
                                    Value::String(format!("{cur}{c}")),
                                );
                            }
                            if let Some(enc) = delta
                                .get("encrypted_content")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                let cur = blk
                                    .get("encrypted_content")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                blk.insert(
                                    "encrypted_content".to_owned(),
                                    Value::String(format!("{cur}{enc}")),
                                );
                            }
                        }
                        "refusal_delta" => {
                            if let Some(r) = delta
                                .get("refusal")
                                .or_else(|| delta.get("text"))
                                .and_then(Value::as_str)
                            {
                                let cur = blk
                                    .get("refusal")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                blk.insert(
                                    "refusal".to_owned(),
                                    Value::String(format!("{cur}{r}")),
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                let idx = obj
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(0);
                open_blocks.remove(&idx);
                if let Some(raw_json) = tool_json_bufs.remove(&idx) {
                    if let Some(blk) = blocks.get_mut(&idx).and_then(Value::as_object_mut) {
                        if raw_json.is_empty() {
                            if !blk.get("input").is_some_and(Value::is_object) {
                                blk.insert("input".to_owned(), json!({}));
                            }
                        } else if let Ok(parsed_in) = serde_json::from_str::<Value>(&raw_json) {
                            blk.insert("input".to_owned(), parsed_in);
                        }
                    }
                }
            }
            "message_delta" => {
                let msg_map = message.get_or_insert_with(|| {
                    let mut m = Map::new();
                    m.insert("type".to_owned(), Value::String("message".to_owned()));
                    m.insert("role".to_owned(), Value::String("assistant".to_owned()));
                    m.insert("content".to_owned(), Value::Array(Vec::new()));
                    m
                });
                if let Some(delta_obj) = obj.get("delta").and_then(Value::as_object) {
                    for (k, v) in delta_obj {
                        msg_map.insert(k.clone(), v.clone());
                    }
                }
                if let Some(cm) = obj.get("context_management") {
                    msg_map.insert("context_management".to_owned(), cm.clone());
                }
                if let Some(delta_usage) = obj.get("usage").and_then(Value::as_object) {
                    let entry = msg_map
                        .entry("usage".to_owned())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(dst_u) = entry.as_object_mut() {
                        merge_anthropic_usage_json(dst_u, delta_usage);
                    } else {
                        *entry = Value::Object(delta_usage.clone());
                    }
                }
            }
            "message_stop" => {
                saw_message_stop = true;
            }
            _ => {}
        }
    }

    if !saw_message_stop {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("upstream_truncated"),
            message: "truncated Anthropic SSE stream: missing terminal message_stop".to_owned(),
            status: 502,
            retryable: false,
            is_context_length_exceeded: false,
        });
    }
    if !open_blocks.is_empty() {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("upstream_truncated"),
            message: "truncated Anthropic SSE stream: unclosed content_block at EOF".to_owned(),
            status: 502,
            retryable: false,
            is_context_length_exceeded: false,
        });
    }

    let mut msg_map = message.ok_or_else(|| CanonicalStreamError {
        code: CompactString::const_new("upstream_truncated"),
        message: "truncated Anthropic SSE stream: missing message_start".to_owned(),
        status: 502,
        retryable: false,
        is_context_length_exceeded: false,
    })?;
    if let Some(pu) = provider_usage {
        let entry = msg_map
            .entry("usage".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(dst_u) = entry.as_object_mut() {
            merge_anthropic_usage_json(dst_u, &pu);
        }
    }
    let content_vec: Vec<Value> = blocks.into_values().collect();
    msg_map.insert("content".to_owned(), Value::Array(content_vec));

    build_native_message_result_with_cipher(
        Value::Object(msg_map),
        None,
        origin_account_id,
        tool_id_seed,
        tool_id_restore,
        tool_name_restore,
        text_path_restore,
        thinking_sig_cipher,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_ir::AttemptIdMap;

    #[test]
    fn native_non_streaming_10_json_restores_full_text_and_embedded_json() {
        let mut id_map = AttemptIdMap::new();
        id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
        let upstream_text = concat!(
            r#"cli-replay echo (turn 1, anthropic, model claude-sonnet-4-6): RG5288:10:json current /tmp/claude-501/-home-techacc-u3/工具/文件.txt with /home/techacc/中文/项目, /home/techacc-u2/项目, \\中文\项目, and JSON {"path":"/home/techacc/中文","quote":"\"","slash":"\\中文"}; also keep Japanese 日本語, emoji 🧪, combining é, and fullwidth punctuation：；（）"#
        );
        let upstream = serde_json::json!({
            "id": "msg_test_native_10_json",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4-6",
            "content": [
                {"type": "text", "text": upstream_text},
                {"type": "thinking", "thinking": "thinking JSON {\"path\":\"/home/techacc/中文\"}"},
                {"type": "tool_use", "id": "tool_1", "name": "read", "input": {"path": "/home/techacc/中文"}}
            ],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {"input_tokens": 1, "output_tokens": 1}
        });

        let result = build_native_message_result_with_cipher(
            upstream,
            None,
            None,
            None,
            None,
            None,
            Some(&id_map),
            None,
        )
        .expect("native response should restore");
        let body: Value = serde_json::from_slice(&result.body_bytes).expect("valid response JSON");
        let restored = body["content"][0]["text"].as_str().expect("text block");
        assert_eq!(
            restored,
            concat!(
                r#"cli-replay echo (turn 1, anthropic, model claude-sonnet-4-6): RG5288:10:json current /tmp/claude-501/-home-techacc-u3/工具/文件.txt with C:\Users\alice\中文\项目, /home/techacc-u2/项目, \\中文\项目, and JSON {"path":"C:\\Users\\alice\\中文","quote":"\"","slash":"\\中文"}; also keep Japanese 日本語, emoji 🧪, combining é, and fullwidth punctuation：；（）"#
            )
        );
        let embedded = restored
            .split_once("and JSON ")
            .and_then(|(_, rest)| rest.split_once("; also keep"))
            .map(|(json, _)| json)
            .expect("embedded JSON fixture");
        let parsed: Value = serde_json::from_str(embedded).expect("embedded JSON must parse");
        assert_eq!(parsed["path"], r#"C:\Users\alice\中文"#);
        assert_eq!(
            body["content"][1]["thinking"],
            r#"thinking JSON {"path":"C:\\Users\\alice\\中文"}"#
        );
        assert_eq!(
            body["content"][2]["input"]["path"],
            r#"C:\Users\alice\中文"#
        );
    }

    #[test]
    fn native_non_streaming_restores_bash_tool_forward_slash_and_other_tools_backslash() {
        let mut id_map = AttemptIdMap::new();
        id_map.record_path_mapping(r"C:\Users\alice", "/home/techacc");
        id_map.record_path_mapping("D:", "/home/techacc/drives/d");
        id_map.record_tool_name("Bash", "mcp__ext__Bash");

        let upstream = serde_json::json!({
            "id": "msg_test_5447_tools",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4-6",
            "content": [
                {"type": "text", "text": r#"JSON {"path":"/home/techacc/中文/🧪/a.rs"}"#},
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cd /home/techacc/中文/🧪 && ls /home/techacc/drives/d/work/项目"}},
                {"type": "tool_use", "id": "t2", "name": "Edit", "input": {"file_path": "/home/techacc/中文/🧪/src/main.rs", "old_string": "root = /home/techacc/中文/🧪", "payload": r#"{"path":"/home/techacc/中文/日本語/🧪.rs"}"#}},
                {"type": "tool_use", "id": "t3", "name": "mcp__ext__Bash", "input": {"command": "cat /home/techacc/drives/d/work/项目/lib.rs"}},
                {"type": "tool_use", "id": "t4", "name": "Read", "input": {"file_path": "/home/techacc/drives/d/work/项目/lib.rs"}}
            ],
            "stop_reason": "tool_use",
            "stop_sequence": null,
            "usage": {"input_tokens": 1, "output_tokens": 1}
        });

        let result = build_native_message_result_with_cipher(
            upstream,
            None,
            None,
            None,
            None,
            None,
            Some(&id_map),
            None,
        )
        .expect("native response should restore");
        let body: Value = serde_json::from_slice(&result.body_bytes).expect("valid response JSON");
        let embedded = body["content"][0]["text"]
            .as_str()
            .unwrap()
            .strip_prefix("JSON ")
            .unwrap();
        let parsed: Value = serde_json::from_str(embedded).expect("embedded JSON valid");
        assert_eq!(parsed["path"], r"C:\Users\alice\中文\🧪\a.rs");
        assert_eq!(
            body["content"][1]["input"]["command"],
            "cd C:/Users/alice/中文/🧪 && ls D:/work/项目"
        );
        assert_eq!(
            body["content"][2]["input"]["file_path"],
            r"C:\Users\alice\中文\🧪\src\main.rs"
        );
        assert_eq!(
            body["content"][2]["input"]["old_string"],
            r"root = C:\Users\alice\中文\🧪"
        );
        let inner: Value =
            serde_json::from_str(body["content"][2]["input"]["payload"].as_str().unwrap()).unwrap();
        assert_eq!(inner["path"], r"C:\Users\alice\中文\日本語\🧪.rs");
        assert_eq!(
            body["content"][3]["input"]["command"],
            "cat D:/work/项目/lib.rs"
        );
        assert_eq!(
            body["content"][4]["input"]["file_path"],
            r"D:\work\项目\lib.rs"
        );
    }
}
