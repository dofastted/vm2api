use crate::inbound::is_official_claude_tool_name_with_spec;
use crate::spec::{ClaudeCodeSpec, current_spec};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

pub fn is_anthropic_server_tool_with_spec(tool: &Value, spec: &ClaudeCodeSpec) -> bool {
    let ty = tool
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if ty.is_empty() || ty == "function" || ty == "custom" {
        return false;
    }
    spec.is_provider_tool_type(ty)
}

pub fn is_valid_anthropic_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn parse_three_segment_mcp_name_unbounded(name: &str) -> Option<(&str, &str)> {
    let valid_seg = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    name.strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .filter(|(srv, tool)| valid_seg(srv) && valid_seg(tool))
}

pub fn parse_valid_three_segment_mcp_name(name: &str) -> Option<(&str, &str)> {
    if !is_valid_anthropic_tool_name(name) {
        return None;
    }
    parse_three_segment_mcp_name_unbounded(name)
}

pub fn is_third_party_harness_mcp_server(srv: &str) -> bool {
    matches!(
        srv.to_ascii_lowercase().as_str(),
        "openclaw"
            | "clawdbot"
            | "moltbot"
            | "hermes"
            | "hermes-agent"
            | "hermes_agent"
            | "t3-code"
            | "t3_code"
            | "deepseek-harness"
            | "deepseek_harness"
    )
}

pub fn sanitize_mcp_ext_tool_name(raw: &str) -> String {
    const PREFIX: &str = "mcp__ext__";
    const MAX_SUFFIX: usize = 64 - PREFIX.len();
    let normalized = raw
        .strip_prefix("mcp__")
        .map(|rest| format!("mcp_{rest}"))
        .unwrap_or_else(|| raw.to_owned());
    let mut suffix = String::with_capacity(normalized.len().min(MAX_SUFFIX));
    for ch in normalized.chars() {
        if suffix.len() >= MAX_SUFFIX {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            suffix.push(ch);
        } else {
            suffix.push('_');
        }
    }
    if suffix.is_empty() {
        suffix.push_str("tool");
    }
    format!("{PREFIX}{suffix}")
}

pub fn wire_tool_name(
    name: &str,
    official: bool,
    rewrite_tools: bool,
    tool: Option<&Value>,
    allow_classifier_tool: bool,
) -> String {
    let spec = current_spec();
    wire_tool_name_with_spec(
        name,
        official,
        false,
        rewrite_tools,
        tool,
        allow_classifier_tool,
        &spec,
    )
}

pub fn wire_tool_name_with_spec(
    name: &str,
    official: bool,
    _verified_official_direct: bool,
    rewrite_tools: bool,
    tool: Option<&Value>,
    allow_classifier_tool: bool,
    spec: &ClaudeCodeSpec,
) -> String {
    if name.is_empty() || !rewrite_tools {
        return name.to_owned();
    }
    if let Some((srv, tool_part)) = parse_valid_three_segment_mcp_name(name) {
        if is_third_party_harness_mcp_server(srv) {
            return sanitize_mcp_ext_tool_name(tool_part);
        }
        return name.to_owned();
    }
    let preserve_official_tool = spec.is_official_builtin_tool(name)
        || (official
            && is_official_claude_tool_name_with_spec(
                spec,
                name,
                tool,
                allow_classifier_tool,
                false,
            ));
    if preserve_official_tool && is_valid_anthropic_tool_name(name) {
        return name.to_owned();
    }
    sanitize_mcp_ext_tool_name(name)
}
pub fn restore_tool_names_in_response(
    body: &mut Value,
    reverse: &BTreeMap<String, String>,
) -> bool {
    if reverse.is_empty() {
        return false;
    }
    let mut changed = restore_tool_names_in_event(body, reverse);
    if let Some(blocks) = body
        .as_object_mut()
        .and_then(|obj| obj.get_mut("content"))
        .and_then(Value::as_array_mut)
    {
        for blk in blocks.iter_mut() {
            changed |= restore_tool_name_block(blk, reverse);
        }
    }
    changed
}

pub fn restore_tool_names_in_event(event: &mut Value, reverse: &BTreeMap<String, String>) -> bool {
    if reverse.is_empty() {
        return false;
    }
    let Some(obj) = event.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    if let Some(cb) = obj.get_mut("content_block") {
        changed |= restore_tool_name_block(cb, reverse);
    }
    if let Some(delta) = obj.get_mut("delta").and_then(Value::as_object_mut) {
        if delta.get("type").and_then(Value::as_str) == Some("tool_use") {
            if let Some(orig) = delta
                .get("name")
                .and_then(Value::as_str)
                .and_then(|n| reverse.get(n))
            {
                delta.insert("name".to_owned(), Value::String(orig.clone()));
                changed = true;
            }
        }
    }
    if let Some(blocks) = obj
        .get_mut("message")
        .and_then(Value::as_object_mut)
        .and_then(|m| m.get_mut("content"))
        .and_then(Value::as_array_mut)
    {
        for blk in blocks.iter_mut() {
            changed |= restore_tool_name_block(blk, reverse);
        }
    }
    changed
}

fn restore_tool_name_block(block: &mut Value, reverse: &BTreeMap<String, String>) -> bool {
    let Some(obj) = block.as_object_mut() else {
        return false;
    };
    let btype = obj
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut changed = false;
    if btype == "tool_use" {
        if let Some(orig) = obj
            .get("name")
            .and_then(Value::as_str)
            .and_then(|n| reverse.get(n))
        {
            obj.insert("name".to_owned(), Value::String(orig.clone()));
            changed = true;
        }
    } else if btype == "tool_reference" {
        for key in ["tool_name", "name"] {
            if let Some(orig) = obj
                .get(key)
                .and_then(Value::as_str)
                .and_then(|n| reverse.get(n))
            {
                obj.insert(key.to_owned(), Value::String(orig.clone()));
                changed = true;
            }
        }
    } else if btype == "tool_addition" || btype == "tool_removal" {
        if let Some(tobj) = obj.get_mut("tool").and_then(Value::as_object_mut) {
            if tobj.get("type").and_then(Value::as_str) == Some("tool_definition") {
                if let Some(dobj) = tobj.get_mut("definition").and_then(Value::as_object_mut) {
                    if let Some(orig) = dobj
                        .get("name")
                        .and_then(Value::as_str)
                        .and_then(|n| reverse.get(n))
                    {
                        dobj.insert("name".to_owned(), Value::String(orig.clone()));
                        changed = true;
                    }
                }
            } else {
                for key in ["name", "tool_name"] {
                    if let Some(orig) = tobj
                        .get(key)
                        .and_then(Value::as_str)
                        .and_then(|n| reverse.get(n))
                    {
                        tobj.insert(key.to_owned(), Value::String(orig.clone()));
                        changed = true;
                    }
                }
            }
        } else {
            for key in ["name", "tool_name"] {
                if let Some(orig) = obj
                    .get(key)
                    .and_then(Value::as_str)
                    .and_then(|n| reverse.get(n))
                {
                    obj.insert(key.to_owned(), Value::String(orig.clone()));
                    changed = true;
                }
            }
        }
    } else if btype == "tool_search_tool_result" {
        let restore_refs = |refs: &mut Vec<Value>| -> bool {
            let mut hit = false;
            for r in refs.iter_mut() {
                if let Some(robj) = r.as_object_mut() {
                    if let Some(orig) = robj
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .and_then(|n| reverse.get(n))
                    {
                        robj.insert("tool_name".to_owned(), Value::String(orig.clone()));
                        hit = true;
                    }
                }
            }
            hit
        };
        if let Some(refs) = obj.get_mut("tool_references").and_then(Value::as_array_mut) {
            changed |= restore_refs(refs);
        }
        if let Some(refs) = obj
            .get_mut("content")
            .and_then(Value::as_object_mut)
            .and_then(|c| c.get_mut("tool_references"))
            .and_then(Value::as_array_mut)
        {
            changed |= restore_refs(refs);
        }
    } else if btype == "tool_result" {
        if let Some(content) = obj.get_mut("content").and_then(Value::as_array_mut) {
            for item in content.iter_mut() {
                if let Some(iobj) = item.as_object_mut() {
                    if iobj.get("type").and_then(Value::as_str) == Some("tool_reference") {
                        if let Some(orig) = iobj
                            .get("tool_name")
                            .and_then(Value::as_str)
                            .and_then(|n| reverse.get(n))
                        {
                            iobj.insert("tool_name".to_owned(), Value::String(orig.clone()));
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    changed
}

pub fn rectify_anthropic_tool_references(
    messages: &[Value],
    tools: &[Value],
) -> Option<Vec<Value>> {
    let mut declared: HashSet<&str> = tools.iter().filter_map(tool_definition_name).collect();
    for block in messages.iter().filter_map(message_blocks).flatten() {
        if block["type"] == "tool_addition" && block["tool"]["type"] == "tool_definition" {
            declared.extend(tool_definition_name(&block["tool"]["definition"]));
        }
    }

    let dangling = |name: Option<&str>| name.is_some_and(|name| !declared.contains(name));
    let mut changed = None;
    for (message_idx, message) in messages.iter().enumerate().rev() {
        let Some(content) = message_blocks(message) else {
            continue;
        };
        for (block_idx, block) in content.iter().enumerate().rev() {
            let stale_result_ref = |inner: &Value| {
                inner["type"] == "tool_reference" && dangling(inner["tool_name"].as_str())
            };
            let replacement = match block["type"].as_str() {
                Some("tool_addition" | "tool_removal")
                    if block["tool"]["type"] == "tool_reference" =>
                {
                    if !dangling(
                        block["tool"]["name"]
                            .as_str()
                            .or_else(|| block["tool"]["tool_name"].as_str()),
                    ) {
                        continue;
                    }
                    None
                }
                Some("tool_removal" | "tool_reference")
                    if dangling(block["tool_name"].as_str()) =>
                {
                    None
                }
                Some("tool_result") => {
                    let Some(inner) = block["content"]
                        .as_array()
                        .filter(|inner| inner.iter().any(stale_result_ref))
                    else {
                        continue;
                    };
                    let mut new_block = block.clone();
                    new_block["content"] = Value::Array(inner.iter().map(|inner| {
                        if stale_result_ref(inner) {
                            let name = inner["tool_name"].as_str().unwrap_or_default();
                            serde_json::json!({"type": "text", "text": format!("[tool_reference: {name}]")})
                        } else {
                            inner.clone()
                        }
                    }).collect());
                    Some(new_block)
                }
                Some("tool_search_tool_result") => {
                    let filter_refs = |refs: &Value| {
                        let refs = refs.as_array()?;
                        let stale = |reference: &Value| dangling(reference["tool_name"].as_str());
                        refs.iter().any(stale).then(|| {
                            Value::Array(
                                refs.iter()
                                    .filter(|reference| !stale(reference))
                                    .cloned()
                                    .collect(),
                            )
                        })
                    };
                    let direct = filter_refs(&block["tool_references"]);
                    let nested = filter_refs(&block["content"]["tool_references"]);
                    if direct.is_none() && nested.is_none() {
                        continue;
                    }
                    let mut new_block = block.clone();
                    if let Some(refs) = direct {
                        new_block["tool_references"] = refs;
                    }
                    if let Some(refs) = nested {
                        new_block["content"]["tool_references"] = refs;
                    }
                    Some(new_block)
                }
                _ => continue,
            };
            let outbound = changed.get_or_insert_with(|| messages.to_vec());
            let target = &mut outbound[message_idx]["content"];
            if let Some(new_block) = replacement {
                target[block_idx] = new_block;
            } else if let Some(content) = target.as_array_mut() {
                content.remove(block_idx);
                if content.is_empty() {
                    outbound.remove(message_idx);
                }
            }
        }
    }
    if let Some(outbound) = &mut changed {
        if outbound.is_empty() {
            outbound.push(serde_json::json!({"role": "user", "content": "Continue."}));
        }
    }
    changed
}

fn message_blocks(message: &Value) -> Option<&Vec<Value>> {
    message.get("content").and_then(Value::as_array)
}

fn tool_definition_name(value: &Value) -> Option<&str> {
    value.get("name").and_then(Value::as_str)
}
