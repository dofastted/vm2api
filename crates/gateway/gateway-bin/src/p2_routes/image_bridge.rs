//! Remote image URL materialization and Chat/Responses image-model bridge pure helpers.

use crate::proxy::{current_time_ms, localized_error_response};
use axum::http::HeaderMap;
use axum::response::Response;
use gateway_ir::WireProtocol;
use serde_json::{Value, json};

const IMAGE_BRIDGE_OPTION_FIELDS: &[&str] = &[
    "size",
    "quality",
    "background",
    "output_format",
    "output_compression",
    "moderation",
    "n",
    "input_fidelity",
];

fn is_non_inline_remote_image_uri(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed
        .as_bytes()
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"data:"))
    {
        return false;
    }
    if gateway_ir::is_sediment_uri_str(trimmed) {
        return false;
    }
    if let Some(colon) = trimmed.find(':') {
        if colon > 0 {
            let scheme = &trimmed[..colon];
            let mut chars = scheme.chars();
            if chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            {
                return true;
            }
        }
    }
    false
}

async fn materialize_image_entry(
    entry: &mut Value,
    opts: &gateway_upstream::RemoteImageMaterializeOptions,
) -> Result<usize, gateway_upstream::GatewayError> {
    if let Some(s) = entry.as_str() {
        if is_non_inline_remote_image_uri(s) {
            let data_url = gateway_upstream::fetch_remote_image_as_data_url(s, opts).await?;
            *entry = Value::String(data_url);
            return Ok(1);
        }
        return Ok(0);
    }
    if let Some(obj) = entry.as_object_mut() {
        if let Some(v) = obj.get_mut("image_url") {
            if let Some(s) = v.as_str() {
                if is_non_inline_remote_image_uri(s) {
                    let data_url =
                        gateway_upstream::fetch_remote_image_as_data_url(s, opts).await?;
                    *v = Value::String(data_url);
                    return Ok(1);
                }
                return Ok(0);
            }
            if let Some(inner) = v.as_object_mut() {
                if let Some(u) = inner.get_mut("url") {
                    if let Some(s) = u.as_str() {
                        if is_non_inline_remote_image_uri(s) {
                            let data_url =
                                gateway_upstream::fetch_remote_image_as_data_url(s, opts).await?;
                            *u = Value::String(data_url);
                            return Ok(1);
                        }
                    }
                }
            }
            return Ok(0);
        }
        if let Some(v) = obj.get_mut("url") {
            if let Some(s) = v.as_str() {
                if is_non_inline_remote_image_uri(s) {
                    let data_url =
                        gateway_upstream::fetch_remote_image_as_data_url(s, opts).await?;
                    *v = Value::String(data_url);
                    return Ok(1);
                }
            }
        }
    }
    Ok(0)
}

/// Materializes remote `http(s):` image URLs inside `/v1/images/{generations,edits}` request
/// bodies (`image`, `images`, `mask`), reusing `media_materialize`'s SSRF & 20 MiB guards.
pub(crate) async fn materialize_images_request_body(
    body: &mut Value,
    opts: &gateway_upstream::RemoteImageMaterializeOptions,
) -> Result<usize, gateway_upstream::GatewayError> {
    let Some(map) = body.as_object_mut() else {
        return Ok(0);
    };
    let mut count = 0usize;
    if let Some(img) = map.get_mut("image") {
        if let Some(arr) = img.as_array_mut() {
            for item in arr {
                count += materialize_image_entry(item, opts).await?;
            }
        } else {
            count += materialize_image_entry(img, opts).await?;
        }
    }
    if let Some(images) = map.get_mut("images").and_then(Value::as_array_mut) {
        for item in images {
            count += materialize_image_entry(item, opts).await?;
        }
    }
    if let Some(mask) = map.get_mut("mask") {
        count += materialize_image_entry(mask, opts).await?;
    }
    Ok(count)
}

pub(super) fn map_remote_image_materialize_error(
    proto: WireProtocol,
    err: gateway_upstream::GatewayError,
) -> Response {
    match err {
        gateway_upstream::GatewayError::UpstreamTimeout(msg) => {
            localized_error_response(proto, 504, "gateway_timeout", msg)
        }
        gateway_upstream::GatewayError::Proto(e) => {
            localized_error_response(proto, 400, "invalid_image_url", e.to_string())
        }
        other => localized_error_response(proto, 502, "upstream_error", other.to_string()),
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ImageBridgeTurn {
    pub(crate) kind: &'static str,
    pub(crate) body: Value,
}

#[derive(Debug, Clone)]
pub(crate) struct ImageBridgeError {
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) param: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub(crate) enum ImageBridgeRendered {
    Json(Value),
    Sse(String),
}

pub(super) fn validate_image_turn(body: &Value, chat: bool) -> Option<()> {
    let items = &body[if chat { "messages" } else { "input" }];
    if !chat && items.is_string() {
        return Some(());
    }
    for item in items.as_array()? {
        if !item
            .as_object()?
            .keys()
            .all(|k| matches!(k.as_str(), "type" | "role" | "content"))
            || item.get("type").is_some_and(|v| v != "message")
            || !matches!(item["role"].as_str(), Some("user" | "assistant" | "system"))
        {
            return None;
        }
        if item["content"].is_string() {
            continue;
        }
        for part in item["content"].as_array()? {
            if part.as_object()?.len() != 2 {
                return None;
            }
            match part["type"].as_str()? {
                "text" | "input_text" if part["text"].is_string() => (),
                "image_url" | "input_image"
                    if part["image_url"]
                        .as_str()
                        .is_some_and(|v| !v.trim().is_empty()) => {}
                "image_url"
                    if part["image_url"]["url"]
                        .as_str()
                        .is_some_and(|v| !v.trim().is_empty())
                        && part["image_url"]
                            .as_object()?
                            .keys()
                            .all(|k| matches!(k.as_str(), "url" | "detail")) => {}
                _ => return None,
            }
        }
    }
    Some(())
}

fn last_user_turn(items: Option<&Value>) -> Option<&Value> {
    let arr = items?.as_array()?;
    for item in arr.iter().rev() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let is_user = obj.get("role").and_then(Value::as_str) == Some("user");
        let type_ok = match obj.get("type") {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s == "message",
            _ => false,
        };
        if is_user && type_ok {
            return Some(item);
        }
    }
    None
}

fn read_image_bridge_user_content(content: Option<&Value>) -> (Vec<String>, Vec<Value>) {
    let Some(content) = content else {
        return (Vec::new(), Vec::new());
    };
    if let Some(s) = content.as_str() {
        return (vec![s.to_owned()], Vec::new());
    }
    let mut texts = Vec::new();
    let mut images = Vec::new();
    if let Some(parts) = content.as_array() {
        for part in parts {
            let Some(obj) = part.as_object() else {
                continue;
            };
            let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(ty, "text" | "input_text") {
                if let Some(t) = obj.get("text").and_then(Value::as_str) {
                    texts.push(t.to_owned());
                }
            } else if ty == "image_url" {
                let url = obj
                    .get("image_url")
                    .and_then(|v| v.as_str().or_else(|| v.get("url").and_then(Value::as_str)));
                if let Some(u) = url.map(str::trim).filter(|s| !s.is_empty()) {
                    images.push(json!({ "image_url": u }));
                }
            } else if ty == "input_image" {
                if let Some(u) = obj
                    .get("image_url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    images.push(json!({ "image_url": u }));
                } else if let Some(fid) = obj
                    .get("file_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    images.push(json!({ "file_id": fid }));
                }
            }
        }
    }
    (texts, images)
}

/// 1:1 port of `imagesRequestFromTurn` (`legacy/node/src/lib/protocol/image-model-bridge.mjs`).
pub(crate) fn images_request_from_turn(
    proto: WireProtocol,
    body: &Value,
) -> Result<ImageBridgeTurn, ImageBridgeError> {
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        proto,
        WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses
    ) {
        return Err(ImageBridgeError {
            code: "model_not_supported",
            message: format!(
                "model '{model}' is an image model; use /v1/chat/completions, /v1/responses or /v1/images/generations"
            ),
            param: Some("model"),
        });
    }
    let user_content = match proto {
        WireProtocol::OpenAiChat => {
            last_user_turn(body.get("messages")).and_then(|t| t.get("content"))
        }
        WireProtocol::OpenAiResponses => {
            if body.get("input").is_some_and(Value::is_string) {
                body.get("input")
            } else {
                last_user_turn(body.get("input")).and_then(|t| t.get("content"))
            }
        }
        _ => None,
    };
    let (texts, images) = read_image_bridge_user_content(user_content);
    let prompt: String = texts
        .into_iter()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if prompt.is_empty() {
        return Err(ImageBridgeError {
            code: "prompt_required",
            message: format!("image model '{model}' needs a text prompt in the last user message"),
            param: Some(if proto == WireProtocol::OpenAiChat {
                "messages"
            } else {
                "input"
            }),
        });
    }
    let mut out = serde_json::Map::new();
    out.insert("model".to_owned(), Value::String(model.to_owned()));
    out.insert("prompt".to_owned(), Value::String(prompt));
    if let Some(src_obj) = body.as_object() {
        for &field in IMAGE_BRIDGE_OPTION_FIELDS {
            if let Some(v) = src_obj.get(field) {
                if !v.is_null() {
                    out.insert(field.to_owned(), v.clone());
                }
            }
        }
    }
    let kind = if !images.is_empty() {
        out.insert("images".to_owned(), Value::Array(images));
        "edits"
    } else {
        "generations"
    };
    Ok(ImageBridgeTurn {
        kind,
        body: Value::Object(out),
    })
}

fn image_bridge_random_id(prefix: &str) -> String {
    let raw = crate::proxy::resolve_request_id(&HeaderMap::new());
    let hex: String = raw.chars().filter(|c| *c != '-').take(24).collect();
    format!("{prefix}{hex}")
}

fn image_bridge_mime_for_format(format: Option<&str>) -> &'static str {
    match format.unwrap_or("png").trim().to_ascii_lowercase().as_str() {
        "jpeg" | "jpg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => "image/png",
    }
}

fn image_bridge_output_format_from_mime(
    mime_type: Option<&str>,
    fallback_format: Option<&str>,
) -> Option<String> {
    if let Some(m) = mime_type.map(|s| s.trim().to_ascii_lowercase()) {
        if m == "image/jpeg" || m == "image/jpg" {
            return Some("jpeg".to_owned());
        }
        if m == "image/webp" {
            return Some("webp".to_owned());
        }
        if m == "image/gif" {
            return Some("gif".to_owned());
        }
        if m == "image/png" {
            return Some("png".to_owned());
        }
    }
    fallback_format
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn is_valid_image_mime(s: &str) -> bool {
    let Some(sub) = s.strip_prefix("image/") else {
        return false;
    };
    !sub.is_empty()
        && sub
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
}

fn image_bridge_chat_usage(usage: Option<&Value>) -> Option<Value> {
    let obj = usage?.as_object()?;
    let prompt = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let completion = obj
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = obj
        .get("total_tokens")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .unwrap_or(prompt.saturating_add(completion));
    let mut result =
        json!({"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": total});
    for (src, dst) in [
        ("input_tokens_details", "prompt_tokens_details"),
        ("output_tokens_details", "completion_tokens_details"),
        ("cached_tokens", "cached_tokens"),
        ("cached_tokens_details", "cached_tokens_details"),
    ] {
        if let Some(value) = obj.get(src) {
            result[dst] = value.clone();
        }
    }
    Some(result)
}

fn image_bridge_responses_usage(usage: Option<&Value>) -> Option<Value> {
    let obj = usage?.as_object()?;
    let input = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let output = obj
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = obj
        .get("total_tokens")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .unwrap_or(input.saturating_add(output));
    let mut in_details = serde_json::Map::new();
    if let Some(extra) = obj.get("input_tokens_details").and_then(Value::as_object) {
        for (k, v) in extra {
            in_details.insert(k.clone(), v.clone());
        }
    }
    let mut out_details = serde_json::Map::new();
    out_details.insert("reasoning_tokens".to_owned(), json!(0));
    if let Some(extra) = obj.get("output_tokens_details").and_then(Value::as_object) {
        for (k, v) in extra {
            out_details.insert(k.clone(), v.clone());
        }
    }
    let mut result = json!({
        "input_tokens": input,
        "input_tokens_details": Value::Object(in_details),
        "output_tokens": output,
        "output_tokens_details": Value::Object(out_details),
        "total_tokens": total,
    });
    for field in ["cached_tokens", "cached_tokens_details"] {
        if let Some(value) = obj.get(field) {
            result[field] = value.clone();
        }
    }
    Some(result)
}

fn image_bridge_chat_content(
    rows: &[&serde_json::Map<String, Value>],
    format: Option<&str>,
) -> String {
    let fallback_mime = image_bridge_mime_for_format(format);
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            let row_mime = row
                .get("mime_type")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| is_valid_image_mime(s))
                .unwrap_or_else(|| fallback_mime.to_owned());
            let target = if let Some(b64) = row.get("b64_json").and_then(Value::as_str) {
                format!("data:{row_mime};base64,{b64}")
            } else {
                row.get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            format!("![image {}]({target})", i + 1)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// 1:1 port of `imageModelAnswer` (`legacy/node/src/lib/protocol/image-model-bridge.mjs`).
pub(crate) fn render_image_model_answer(
    proto: WireProtocol,
    payload: &Value,
    model: &str,
    stream: bool,
    include_usage: bool,
) -> Result<ImageBridgeRendered, ImageBridgeError> {
    let rows: Vec<&serde_json::Map<String, Value>> = payload
        .get("data")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|row| {
                    row.get("b64_json").is_some_and(Value::is_string)
                        || row.get("url").is_some_and(Value::is_string)
                })
                .collect()
        })
        .unwrap_or_default();
    if rows.is_empty() {
        return Err(ImageBridgeError {
            code: "upstream_invalid_body",
            message: "Images upstream returned no image".to_owned(),
            param: None,
        });
    }

    let created = payload
        .get("created")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .unwrap_or_else(|| current_time_ms() / 1000);
    let payload_format = payload.get("output_format").and_then(Value::as_str);

    if proto == WireProtocol::OpenAiChat {
        let id = image_bridge_random_id("chatcmpl-");
        let content = image_bridge_chat_content(&rows, payload_format);
        let usage = image_bridge_chat_usage(payload.get("usage"));
        if !stream {
            let mut out = json!({
                "id": id,
                "object": "chat.completion",
                "created": created,
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": content, "refusal": null },
                    "logprobs": null,
                    "finish_reason": "stop",
                }],
            });
            if let (Some(u), Some(map)) = (usage, out.as_object_mut()) {
                map.insert("usage".to_owned(), u);
            }
            return Ok(ImageBridgeRendered::Json(out));
        }
        let mut sse = String::new();
        let first = json!({
            "id": &id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": content },
                "logprobs": null,
                "finish_reason": null,
            }],
        });
        sse.push_str(&format!("data: {first}\n\n"));
        let stop = json!({
            "id": &id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": {},
                "logprobs": null,
                "finish_reason": "stop",
            }],
        });
        sse.push_str(&format!("data: {stop}\n\n"));
        if include_usage {
            if let Some(u) = usage {
                let usage_chunk = json!({
                    "id": &id,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model,
                    "choices": [],
                    "usage": u,
                });
                sse.push_str(&format!("data: {usage_chunk}\n\n"));
            }
        }
        sse.push_str("data: [DONE]\n\n");
        return Ok(ImageBridgeRendered::Sse(sse));
    }

    // OpenAI Responses rendering
    let items: Vec<Value> =
        rows.iter()
            .map(|row| {
                let mut item = serde_json::Map::new();
                item.insert("type".to_owned(), json!("image_generation_call"));
                item.insert("id".to_owned(), json!(image_bridge_random_id("ig_")));
                item.insert("status".to_owned(), json!("completed"));
                let result = row
                    .get("b64_json")
                    .or_else(|| row.get("url"))
                    .cloned()
                    .unwrap_or(Value::Null);
                item.insert("result".to_owned(), result);
                if let Some(rp) = row.get("revised_prompt").and_then(Value::as_str) {
                    item.insert("revised_prompt".to_owned(), json!(rp));
                }
                if let Some(fmt) = image_bridge_output_format_from_mime(
                    row.get("mime_type").and_then(Value::as_str),
                    payload_format,
                ) {
                    item.insert("output_format".to_owned(), json!(fmt));
                }
                for &opt_field in &["size", "quality", "background"] {
                    if let Some(v) = payload.get(opt_field).filter(|v| {
                        !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true)
                    }) {
                        item.insert(opt_field.to_owned(), v.clone());
                    }
                }
                Value::Object(item)
            })
            .collect();
    let usage = image_bridge_responses_usage(payload.get("usage"));
    let resp_id = image_bridge_random_id("resp_");
    let mut response = json!({
        "id": &resp_id,
        "object": "response",
        "created_at": created,
        "status": "completed",
        "model": model,
        "output": items,
    });
    if let (Some(u), Some(map)) = (usage, response.as_object_mut()) {
        map.insert("usage".to_owned(), u);
    }
    if !stream {
        return Ok(ImageBridgeRendered::Json(response));
    }
    let pending = json!({
        "id": &resp_id,
        "object": "response",
        "created_at": created,
        "status": "in_progress",
        "model": model,
        "output": [],
    });
    let mut seq: u64 = 0;
    let mut sse = String::new();
    let mut emit = |ty: &str, mut data: serde_json::Map<String, Value>| {
        data.insert("type".to_owned(), json!(ty));
        data.insert("sequence_number".to_owned(), json!(seq));
        seq += 1;
        sse.push_str(&format!("event: {ty}\ndata: {}\n\n", Value::Object(data)));
    };
    let mut m = serde_json::Map::new();
    m.insert("response".to_owned(), pending.clone());
    emit("response.created", m);
    let mut m = serde_json::Map::new();
    m.insert("response".to_owned(), pending);
    emit("response.in_progress", m);
    if let Some(out_arr) = response.get("output").and_then(Value::as_array) {
        for (index, item) in out_arr.iter().enumerate() {
            let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
            let mut m = serde_json::Map::new();
            m.insert("output_index".to_owned(), json!(index));
            m.insert(
                "item".to_owned(),
                json!({ "type": "image_generation_call", "id": item_id, "status": "in_progress" }),
            );
            emit("response.output_item.added", m);
            let mut m = serde_json::Map::new();
            m.insert("output_index".to_owned(), json!(index));
            m.insert("item_id".to_owned(), json!(item_id));
            emit("response.image_generation_call.completed", m);
            let mut m = serde_json::Map::new();
            m.insert("output_index".to_owned(), json!(index));
            m.insert("item".to_owned(), item.clone());
            emit("response.output_item.done", m);
        }
    }
    let mut m = serde_json::Map::new();
    m.insert("response".to_owned(), response);
    emit("response.completed", m);
    Ok(ImageBridgeRendered::Sse(sse))
}

#[test]
fn image_bridge_preserves_cache_evidence_without_inventing_hits() {
    let mut u = json!({"input_tokens":80,"output_tokens":200,"input_tokens_details":{"text_tokens":40,"image_tokens":40}});
    let plain = image_bridge_responses_usage(Some(&u)).unwrap();
    assert!(plain["input_tokens_details"].get("cached_tokens").is_none());
    u["cached_tokens"] = json!(20);
    u["cached_tokens_details"] = json!({"cached_text_tokens":5,"cached_image_tokens":15});
    for result in [
        image_bridge_responses_usage(Some(&u)),
        image_bridge_chat_usage(Some(&u)),
    ] {
        let result = result.unwrap();
        assert_eq!(result["cached_tokens"], 20);
        assert_eq!(result["cached_tokens_details"], u["cached_tokens_details"]);
    }
}

#[test]
fn image_bridge_uri_utf8_multibyte_does_not_panic() {
    assert!(!is_non_inline_remote_image_uri("图片地址"));
    assert!(!is_non_inline_remote_image_uri("data:image/png;base64,abc"));
    assert!(!is_non_inline_remote_image_uri(
        "DATA:image/jpeg;base64,abc"
    ));
    assert!(is_non_inline_remote_image_uri("https://example.com/a.png"));
}
