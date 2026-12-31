use super::{SKIP_GEMINI_THOUGHT_SIG, resolve_api_direct_model};
use crate::{BuildError, OutboundRequest, PlatformBuilder};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, DirectivePos, FlatBlock, FlatMedia, FlatRole, MediaKind, MediaSource, SealedBlob,
    SlotContext, SystemDirective, ThinkingMode, ToolChoice, VendorProto, VendorSignature,
};
use http::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiApiDirectPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_instruction: Option<Value>,
    pub contents: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation_config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safety_settings: Option<Value>,
}

#[derive(Clone, Debug, Default)]
pub struct GeminiApiDirectBuilder {
    pub model_map: BTreeMap<String, String>,
}

impl GeminiApiDirectBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_model_map(model_map: BTreeMap<String, String>) -> Self {
        Self { model_map }
    }
}

impl PlatformBuilder for GeminiApiDirectBuilder {
    type NativePayload = GeminiApiDirectPayload;

    fn builder_name(&self) -> &'static str {
        "gemini_api_direct"
    }

    fn fill(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<OutboundRequest<Self::NativePayload>, BuildError> {
        let resolved_model = resolve_api_direct_model(draft, ctx, &self.model_map)?;
        let (bare_model, implied_effort) =
            crate::gemini_native::normalize_gemini_model_and_effort(&resolved_model);
        if bare_model.is_empty() {
            return Err(BuildError::InvalidDraft(
                "GeminiApiDirectBuilder requires a valid model identifier".to_owned(),
            ));
        }

        let mut sys_parts: Vec<Value> = Vec::new();
        let mut mid_turn_dirs: HashMap<usize, Vec<&SystemDirective>> = HashMap::new();
        for dir in draft.directives() {
            match dir.position {
                DirectivePos::Leading => {
                    if !dir.text.is_empty() {
                        sys_parts.push(json!({ "text": dir.text }));
                    }
                }
                DirectivePos::AfterItem(idx) => {
                    mid_turn_dirs.entry(idx).or_default().push(dir);
                }
            }
        }
        let system_instruction = (!sys_parts.is_empty()).then(|| json!({ "parts": sys_parts }));

        let contents = build_gemini_direct_contents(draft, ctx, &mid_turn_dirs);

        let (tools, tool_config) = build_gemini_direct_tools_and_config(draft);

        let generation_config =
            build_gemini_direct_generation_config(draft, &bare_model, implied_effort.as_deref());
        let safety_settings = draft.passthrough().gemini_safety_settings.clone();

        let endpoint_path = if draft.facts().stream {
            CompactString::from(format!(
                "/v1beta/models/{bare_model}:streamGenerateContent?alt=sse"
            ))
        } else {
            CompactString::from(format!("/v1beta/models/{bare_model}:generateContent"))
        };

        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );

        let payload = GeminiApiDirectPayload {
            system_instruction,
            contents,
            tools,
            tool_config,
            generation_config,
            safety_settings,
        };

        Ok(OutboundRequest {
            payload,
            headers,
            endpoint_path,
            transport_envelope: None,
        })
    }
}

fn build_gemini_direct_contents(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    mid_turn_dirs: &HashMap<usize, Vec<&SystemDirective>>,
) -> Vec<Value> {
    let mut call_id_to_name: HashMap<String, String> = HashMap::new();
    for item in draft.items() {
        if let FlatBlock::ToolCall { call_id, name, .. } = &item.block {
            if !call_id.is_empty() && !name.is_empty() {
                let up_id = draft.id_map.to_upstream_tool_id(call_id).to_owned();
                let up_name = draft.id_map.to_upstream_tool_name(name).to_owned();
                call_id_to_name.insert(call_id.clone(), up_name.clone());
                call_id_to_name.insert(up_id, up_name);
            }
        }
    }

    let mut turns: Vec<(&'static str, Vec<Value>)> = Vec::new();
    let push_part =
        |turns_out: &mut Vec<(&'static str, Vec<Value>)>, role: &'static str, part: Value| {
            if let Some((last_role, last_parts)) = turns_out.last_mut() {
                if *last_role == role {
                    last_parts.push(part);
                    return;
                }
            }
            turns_out.push((role, vec![part]));
        };

    for (idx, item) in draft.items().iter().enumerate() {
        match item.role {
            FlatRole::User => match &item.block {
                FlatBlock::Text { text, .. } => {
                    if !text.is_empty() {
                        push_part(&mut turns, "user", json!({ "text": text }));
                    }
                }
                FlatBlock::Media(media) => {
                    push_part(&mut turns, "user", flat_media_to_gemini_part(media));
                }
                FlatBlock::ToolResult {
                    call_id,
                    tool_name,
                    output_text,
                    attachments,
                    is_error,
                    ..
                } => {
                    let upstream_id = draft.id_map.to_upstream_tool_id(call_id);
                    let resolved_name = tool_name
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(|n| draft.id_map.to_upstream_tool_name(n).to_owned())
                        .or_else(|| call_id_to_name.get(call_id).cloned())
                        .or_else(|| call_id_to_name.get(upstream_id).cloned())
                        .unwrap_or_else(|| "tool".to_owned());

                    let response_obj = wrap_gemini_function_response_object(output_text, *is_error);
                    let mut fr = Map::new();
                    if !upstream_id.is_empty() {
                        fr.insert("id".to_owned(), Value::String(upstream_id.to_owned()));
                    }
                    fr.insert("name".to_owned(), Value::String(resolved_name));
                    fr.insert("response".to_owned(), response_obj);
                    let native_document_parts = attachments
                        .iter()
                        .filter(|media| is_native_document(media))
                        .map(flat_media_to_gemini_part)
                        .collect::<Vec<_>>();
                    if !native_document_parts.is_empty() {
                        fr.insert("parts".to_owned(), Value::Array(native_document_parts));
                    }
                    push_part(
                        &mut turns,
                        "user",
                        json!({ "functionResponse": Value::Object(fr) }),
                    );
                    for att in attachments {
                        if !is_native_document(att) {
                            push_part(&mut turns, "user", flat_media_to_gemini_part(att));
                        }
                    }
                }
                FlatBlock::Thinking {
                    sealed:
                        Some(SealedBlob::Opaque {
                            proto: VendorProto::OpenAiResponses,
                            payload,
                        }),
                    ..
                } => {
                    if let Some((call_id, fallback_name, output_text)) =
                        crate::gemini_native::responses_builtin_opaque_to_gemini_output(payload)
                    {
                        let upstream_id = draft.id_map.to_upstream_tool_id(&call_id);
                        let resolved_name = call_id_to_name
                            .get(&call_id)
                            .cloned()
                            .or_else(|| call_id_to_name.get(upstream_id).cloned())
                            .unwrap_or_else(|| {
                                draft
                                    .id_map
                                    .to_upstream_tool_name(&fallback_name)
                                    .to_owned()
                            });
                        let response_obj =
                            wrap_gemini_function_response_object(&output_text, false);
                        let mut fr = Map::new();
                        if !upstream_id.is_empty() {
                            fr.insert("id".to_owned(), Value::String(upstream_id.to_owned()));
                        }
                        fr.insert("name".to_owned(), Value::String(resolved_name));
                        fr.insert("response".to_owned(), response_obj);
                        push_part(
                            &mut turns,
                            "user",
                            json!({ "functionResponse": Value::Object(fr) }),
                        );
                    }
                }
                FlatBlock::Thinking { .. }
                | FlatBlock::ToolCall { .. }
                | FlatBlock::InlineToolOp(_) => {}
            },
            FlatRole::Assistant => match &item.block {
                FlatBlock::Thinking {
                    text,
                    signature,
                    sealed,
                } => {
                    if let Some(SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        payload,
                    }) = sealed
                    {
                        if let Some((call_id, tool_name, args_obj)) =
                            crate::gemini_native::responses_builtin_opaque_to_gemini_call(payload)
                        {
                            let upstream_id = draft.id_map.to_upstream_tool_id(&call_id);
                            let upstream_name = draft.id_map.to_upstream_tool_name(&tool_name);
                            if !call_id.is_empty() {
                                call_id_to_name.insert(call_id.clone(), upstream_name.to_owned());
                                call_id_to_name
                                    .insert(upstream_id.to_owned(), upstream_name.to_owned());
                            }
                            let mut fc = Map::new();
                            if !upstream_id.is_empty() {
                                fc.insert("id".to_owned(), Value::String(upstream_id.to_owned()));
                            }
                            fc.insert("name".to_owned(), Value::String(upstream_name.to_owned()));
                            fc.insert("args".to_owned(), args_obj);
                            push_part(
                                &mut turns,
                                "model",
                                json!({ "functionCall": Value::Object(fc) }),
                            );
                            continue;
                        }
                    }
                    let valid_sig = gemini_valid_signature(signature.as_ref(), ctx);
                    let drop_unverified_thought =
                        ctx.slot_switched || ctx.session_purified || ctx.needs_signature_strip;
                    if drop_unverified_thought && valid_sig.is_none() {
                        // Drop foreign/unverified `thought: true` blocks when switching Gemini endpoints/accounts.
                    } else if let Some(t) = text.as_deref().filter(|s| !s.is_empty()) {
                        let mut p = Map::new();
                        p.insert("text".to_owned(), Value::String(t.to_owned()));
                        p.insert("thought".to_owned(), Value::Bool(true));
                        if let Some(sig) = valid_sig {
                            p.insert("thoughtSignature".to_owned(), Value::String(sig.to_owned()));
                        }
                        push_part(&mut turns, "model", Value::Object(p));
                    } else if let Some(sig) = valid_sig {
                        push_part(
                            &mut turns,
                            "model",
                            json!({
                                "text": "",
                                "thought": true,
                                "thoughtSignature": sig,
                            }),
                        );
                    }
                }
                FlatBlock::Text {
                    text, signature, ..
                } => {
                    let valid_sig = gemini_valid_signature(signature.as_ref(), ctx);
                    if !text.is_empty() || valid_sig.is_some() {
                        let mut p = Map::new();
                        p.insert("text".to_owned(), Value::String(text.clone()));
                        if let Some(sig) = valid_sig {
                            p.insert("thoughtSignature".to_owned(), Value::String(sig.to_owned()));
                        }
                        push_part(&mut turns, "model", Value::Object(p));
                    }
                }
                FlatBlock::ToolCall {
                    call_id,
                    name,
                    args_json,
                    signature,
                } => {
                    let upstream_id = draft.id_map.to_upstream_tool_id(call_id);
                    let upstream_name = draft.id_map.to_upstream_tool_name(name);
                    let args_obj = serde_json::from_str::<Value>(args_json)
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    let mut fc = Map::new();
                    if !upstream_id.is_empty() {
                        fc.insert("id".to_owned(), Value::String(upstream_id.to_owned()));
                    }
                    fc.insert("name".to_owned(), Value::String(upstream_name.to_owned()));
                    fc.insert("args".to_owned(), args_obj);

                    let mut part = Map::new();
                    part.insert("functionCall".to_owned(), Value::Object(fc));
                    if let Some(sig) = gemini_valid_signature(signature.as_ref(), ctx) {
                        part.insert("thoughtSignature".to_owned(), Value::String(sig.to_owned()));
                    } else {
                        part.insert(
                            "thoughtSignature".to_owned(),
                            Value::String(SKIP_GEMINI_THOUGHT_SIG.to_owned()),
                        );
                    }
                    push_part(&mut turns, "model", Value::Object(part));
                }
                FlatBlock::Media(_) | FlatBlock::ToolResult { .. } | FlatBlock::InlineToolOp(_) => {
                }
            },
        }

        if let Some(dirs) = mid_turn_dirs.get(&idx) {
            for dir in dirs {
                if !dir.text.is_empty() {
                    push_part(&mut turns, "user", json!({ "text": dir.text }));
                }
            }
        }
    }

    // Ensure `thought: true` parts sit at the front of each `"model"` turn.
    for (role, parts) in &mut turns {
        if *role == "model" {
            parts.sort_by_key(|p| {
                usize::from(p.get("thought").and_then(Value::as_bool) != Some(true))
            });
        }
    }

    if turns.first().is_none_or(|(role, _)| *role != "user") {
        turns.insert(0, ("user", vec![json!({ "text": "." })]));
    }

    turns
        .into_iter()
        .map(|(role, parts)| {
            json!({
                "role": role,
                "parts": parts,
            })
        })
        .collect()
}

fn gemini_valid_signature<'a>(
    sig: Option<&'a VendorSignature>,
    ctx: &SlotContext,
) -> Option<&'a str> {
    let s = sig?;
    if !s.matches_account(VendorProto::Gemini, &ctx.account_id) {
        return None;
    }
    let require_known_owner =
        ctx.slot_switched || ctx.session_purified || ctx.needs_signature_strip;
    if require_known_owner {
        let target_acct = ctx.account_id.trim();
        let owner = s
            .origin_account_id
            .as_deref()
            .map(str::trim)
            .filter(|o| !o.is_empty());
        if target_acct.is_empty() || owner != Some(target_acct) {
            return None;
        }
    }
    let raw = s.raw_signature.trim();
    if raw.is_empty() || raw == SKIP_GEMINI_THOUGHT_SIG {
        None
    } else {
        Some(raw)
    }
}

pub(super) fn wrap_gemini_function_response_object(output_text: &str, is_error: bool) -> Value {
    let trimmed = output_text.trim();
    if !trimmed.is_empty() && trimmed.starts_with('{') {
        if let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(trimmed) {
            if is_error && !obj.contains_key("error") {
                obj.insert("is_error".to_owned(), Value::Bool(true));
            }
            return Value::Object(obj);
        }
    }
    if is_error {
        json!({ "error": output_text })
    } else {
        json!({ "result": output_text })
    }
}

fn flat_media_to_gemini_part(media: &FlatMedia) -> Value {
    let raw = media.media_type.trim();
    let mime: CompactString = match media.kind {
        MediaKind::Audio => gateway_ir::normalize_gemini_audio_mime(raw),
        MediaKind::Video => gateway_ir::normalize_gemini_video_mime(raw),
        MediaKind::Image if raw.is_empty() => CompactString::const_new("image/png"),
        MediaKind::Document if raw.is_empty() => CompactString::const_new("application/pdf"),
        _ => CompactString::from(raw),
    };

    let mut part = match &media.source {
        MediaSource::Base64 { data } => json!({
            "inlineData": {
                "mimeType": mime.as_str(),
                "data": data,
            }
        }),
        MediaSource::Text { data } => {
            return json!({
                "text": data,
            });
        }
        // Multi-tenant LFI guard: never forward a local file URI as `fileUri`.
        MediaSource::Url { url: uri } | MediaSource::FileId { file_id: uri }
            if gateway_ir::is_local_file_reference(uri) =>
        {
            return json!({ "text": format!("[Attached {mime}: local file reference rejected]") });
        }
        MediaSource::Url { url: uri } | MediaSource::FileId { file_id: uri } => json!({
            "fileData": {
                "mimeType": mime.as_str(),
                "fileUri": uri,
            }
        }),
    };
    if let Some(obj) = part.as_object_mut() {
        if let Some(vm) = media.video_metadata.as_ref().filter(|v| !v.is_empty()) {
            let mut video = Map::new();
            if let Some(value) = &vm.start_offset {
                video.insert("startOffset".to_owned(), Value::String(value.to_string()));
            }
            if let Some(value) = &vm.end_offset {
                video.insert("endOffset".to_owned(), Value::String(value.to_string()));
            }
            if let Some(value) = &vm.fps {
                video.insert("fps".to_owned(), Value::Number(value.clone()));
            }
            if let Some(layers) = &vm.content_layers {
                video.insert(
                    "contentLayers".to_owned(),
                    Value::Array(
                        layers
                            .iter()
                            .map(|layer| Value::String(layer.to_string()))
                            .collect(),
                    ),
                );
            }
            obj.insert("videoMetadata".to_owned(), Value::Object(video));
            if let Some(Value::Object(vmo)) = obj.get_mut("videoMetadata") {
                vmo.retain(|_, v| !v.is_null());
            }
        }
        if let Some(res) = &media.media_resolution {
            obj.insert("mediaResolution".to_owned(), res.clone());
        }
        if let Some(options) = &media.media_options {
            if let Some(value) = &options.document_metadata {
                obj.insert("documentMetadata".to_owned(), value.clone());
            }
            if let Some(value) = &options.spreadsheet_metadata {
                obj.insert("spreadsheetMetadata".to_owned(), value.clone());
            }
            if let Some(value) = &options.audio_metadata {
                obj.insert("audioMetadata".to_owned(), value.clone());
            }
            if let Some(value) = &options.media_processing {
                obj.insert("mediaProcessing".to_owned(), value.clone());
            }
        }
    }
    part
}

fn is_native_document(media: &FlatMedia) -> bool {
    media.kind == MediaKind::Document
        && (media
            .media_type
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/pdf"))
            || gateway_proto::wire::is_native_office_document_mime(media.media_type.as_str()))
}

fn build_gemini_direct_tools_and_config(
    draft: &AttemptDraft,
) -> (Option<Vec<Value>>, Option<Value>) {
    if matches!(draft.tool_choice(), ToolChoice::None) {
        return (
            None,
            Some(json!({
                "functionCallingConfig": { "mode": "NONE" }
            })),
        );
    }

    let mut fn_decls: Vec<Value> = Vec::new();
    let mut google_tools: Vec<Value> = draft.passthrough().gemini_google_tools.clone();

    for tool in draft.tools() {
        if let Some(srv_ty) = tool.server_tool_type.as_deref() {
            if srv_ty.eq_ignore_ascii_case("image_generation") {
                continue;
            }
            if srv_ty.starts_with("web_search") || srv_ty == "google_search" {
                google_tools.push(json!({ "googleSearch": {} }));
            } else if let Some(builtin_decl) =
                crate::gemini_native::responses_builtin_client_tool_gemini_decl(srv_ty, tool)
            {
                fn_decls.push(builtin_decl);
            } else if let Some(spec) = &tool.raw_server_spec {
                if let Some(filtered) = crate::gemini_native::filter_gemini_google_tool_spec(spec) {
                    google_tools.push(filtered);
                }
            }
            continue;
        }
        let trimmed_name = tool.name.trim();
        if trimmed_name.is_empty() {
            continue;
        }
        let upstream_name = draft.id_map.to_upstream_tool_name(trimmed_name);
        let mut decl = Map::new();
        decl.insert("name".to_owned(), Value::String(upstream_name.to_owned()));
        if let Some(desc) = crate::custom_tool_folded_description(tool) {
            decl.insert("description".to_owned(), Value::String(desc));
        }
        if tool.input_schema.is_object() {
            decl.insert(
                "parameters".to_owned(),
                crate::gemini_native::sanitize_gemini_parameters_schema(&tool.input_schema, 0),
            );
        }
        fn_decls.push(Value::Object(decl));
    }

    let mut tools_arr: Vec<Value> = Vec::new();
    if !fn_decls.is_empty() {
        tools_arr.push(json!({ "functionDeclarations": fn_decls }));
    }
    tools_arr.extend(google_tools);

    let tool_config = if !fn_decls.is_empty() {
        match draft.tool_choice() {
            ToolChoice::Auto => None,
            ToolChoice::Any => Some(json!({
                "functionCallingConfig": { "mode": "ANY" }
            })),
            ToolChoice::None => Some(json!({
                "functionCallingConfig": { "mode": "NONE" }
            })),
            ToolChoice::Tool { name } => Some(json!({
                "functionCallingConfig": {
                    "mode": "ANY",
                    "allowedFunctionNames": [draft.id_map.to_upstream_tool_name(name.trim())]
                }
            })),
            ToolChoice::Allowed { submode, tools } => {
                let mode = match submode.trim().to_ascii_uppercase().as_str() {
                    "ANY" | "REQUIRED" => "ANY",
                    "NONE" => "NONE",
                    _ => "AUTO",
                };
                let allowed: Vec<&str> = tools
                    .iter()
                    .map(|n| draft.id_map.to_upstream_tool_name(n.trim()))
                    .filter(|n| !n.is_empty())
                    .collect();
                let mut fcc = Map::new();
                fcc.insert("mode".to_owned(), Value::String(mode.to_owned()));
                if mode == "ANY" && !allowed.is_empty() {
                    fcc.insert("allowedFunctionNames".to_owned(), json!(allowed));
                }
                Some(json!({ "functionCallingConfig": Value::Object(fcc) }))
            }
        }
    } else {
        None
    };

    ((!tools_arr.is_empty()).then_some(tools_arr), tool_config)
}

fn build_gemini_direct_generation_config(
    draft: &AttemptDraft,
    bare_model: &str,
    implied_effort: Option<&str>,
) -> Option<Value> {
    let mut cfg = draft
        .passthrough()
        .gemini_generation_config
        .as_ref()
        .and_then(Value::as_object)
        .map(gateway_proto::wire::gemini::normalize_gemini_generation_config_map)
        .unwrap_or_default();

    let params = draft.params();
    if let Some(max_tok) = params.max_tokens {
        cfg.insert("maxOutputTokens".to_owned(), json!(max_tok));
    }
    if let Some(temp) = params.temperature {
        cfg.insert("temperature".to_owned(), json!(temp));
    }
    if let Some(top_p) = params.top_p {
        cfg.insert("topP".to_owned(), json!(top_p));
    }
    if let Some(top_k) = params.top_k {
        cfg.insert("topK".to_owned(), json!(top_k));
    }
    if !params.stop_sequences.is_empty() {
        cfg.insert("stopSequences".to_owned(), json!(params.stop_sequences));
    }
    if let Some(seed) = params.seed {
        cfg.insert("seed".to_owned(), json!(seed));
    }
    if let Some(fp) = params.frequency_penalty.filter(|v| v.is_finite()) {
        cfg.insert("frequencyPenalty".to_owned(), json!(fp));
    }
    if let Some(pp) = params.presence_penalty.filter(|v| v.is_finite()) {
        cfg.insert("presencePenalty".to_owned(), json!(pp));
    }
    if let Some(img_cfg) = &draft.passthrough().gemini_image_config {
        cfg.insert(
            "imageConfig".to_owned(),
            gateway_proto::wire::gemini::normalize_gemini_image_config_value(img_cfg),
        );
    }
    if let Some(rf) = &params.response_format {
        let rf_type = rf.get("type").and_then(Value::as_str).unwrap_or("");
        if rf_type == "json_object" {
            cfg.insert(
                "responseMimeType".to_owned(),
                Value::String("application/json".to_owned()),
            );
        } else if rf_type == "json_schema" {
            cfg.insert(
                "responseMimeType".to_owned(),
                Value::String("application/json".to_owned()),
            );
            if let Some(schema) = rf
                .get("json_schema")
                .and_then(|js| js.get("schema"))
                .or_else(|| rf.get("schema"))
            {
                cfg.insert(
                    "responseJsonSchema".to_owned(),
                    gateway_proto::wire::gemini::lower_openapi_schema_types(schema),
                );
            }
        } else if let Some(enum_values) = crate::enum_response_format_values(rf) {
            cfg.insert(
                "responseMimeType".to_owned(),
                Value::String("text/x.enum".to_owned()),
            );
            cfg.remove("responseJsonSchema");
            cfg.insert(
                "responseSchema".to_owned(),
                json!({ "type": "STRING", "enum": enum_values }),
            );
        }
    }

    cfg.remove("thinkingConfig");
    cfg.remove("thinking_config");
    if !crate::gemini_native::is_non_thinking_gemini_model(bare_model) {
        if let Some(think_cfg) =
            build_gemini_direct_thinking_config(draft, bare_model, implied_effort)
        {
            cfg.insert("thinkingConfig".to_owned(), think_cfg);
        }
    }

    (!cfg.is_empty()).then_some(Value::Object(cfg))
}

fn build_gemini_direct_thinking_config(
    draft: &AttemptDraft,
    bare_model: &str,
    implied_effort: Option<&str>,
) -> Option<Value> {
    use crate::gemini_native::{GeminiEffortSignal, classify_gemini_effort};

    let lower_model = bare_model.to_ascii_lowercase();
    let is_google_gemini = lower_model.starts_with("gemini-");
    let is_helium = crate::gemini_native::is_gemini_helium_model(&lower_model);
    let is_gemini_3_or_newer =
        lower_model.starts_with("gemini-3") || lower_model.starts_with("gemini-4") || is_helium;
    let is_gemini_4 = lower_model.starts_with("gemini-4") || is_helium;
    let is_gemini_2 = !is_gemini_3_or_newer;
    let is_flash = lower_model.contains("flash") || is_helium;
    let effort_hint = draft
        .params()
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(implied_effort);

    let direct_disabled = || {
        if is_gemini_2 {
            let budget = if is_google_gemini && !is_flash {
                128
            } else {
                0
            };
            json!({ "thinkingBudget": budget, "includeThoughts": false })
        } else {
            json!({ "thinkingLevel": "LOW", "includeThoughts": false })
        }
    };
    let direct_auto = |include_thoughts: bool| {
        if is_gemini_2 {
            json!({ "includeThoughts": include_thoughts, "thinkingBudget": 8_192 })
        } else {
            json!({ "includeThoughts": include_thoughts, "thinkingLevel": "MEDIUM" })
        }
    };
    let direct_for_effort = |raw: &str, include_thoughts: bool| -> Value {
        match classify_gemini_effort(raw) {
            GeminiEffortSignal::Disabled => direct_disabled(),
            GeminiEffortSignal::Auto => direct_auto(include_thoughts),
            GeminiEffortSignal::Level(lvl) => effort_to_gemini_thinking_config(
                lvl,
                is_gemini_2,
                is_gemini_4,
                is_flash,
                include_thoughts,
            ),
            GeminiEffortSignal::Budget(b) => {
                if is_gemini_2 {
                    json!({
                        "includeThoughts": include_thoughts,
                        "thinkingBudget": b.clamp(128, 24_576),
                    })
                } else {
                    let lvl = if b <= 1_024 && is_flash {
                        "MINIMAL"
                    } else if b <= 4_096 {
                        "LOW"
                    } else if is_gemini_4 && b > 24_576 {
                        "XHIGH"
                    } else if b >= 16_384 {
                        "HIGH"
                    } else {
                        "MEDIUM"
                    };
                    json!({
                        "includeThoughts": include_thoughts,
                        "thinkingLevel": lvl,
                    })
                }
            }
        }
    };

    match &draft.params().thinking {
        ThinkingMode::Unspecified => match effort_hint {
            Some(eff) => Some(direct_for_effort(eff, true)),
            None if is_google_gemini => Some(direct_auto(true)),
            None => None,
        },
        ThinkingMode::Disabled => Some(direct_disabled()),
        ThinkingMode::Adaptive { display } => {
            let inc = display.as_deref() != Some("omitted");
            match effort_hint {
                Some(eff) => Some(direct_for_effort(eff, inc)),
                None => Some(direct_auto(inc)),
            }
        }
        ThinkingMode::Enabled {
            budget_tokens,
            display,
        }
        | ThinkingMode::BetweenTools {
            budget_tokens,
            display,
        } => {
            if budget_tokens == &Some(0) {
                return Some(direct_disabled());
            }
            let inc = display.as_deref() != Some("omitted");
            match budget_tokens {
                Some(b) => {
                    if is_gemini_2 {
                        Some(json!({
                            "includeThoughts": inc,
                            "thinkingBudget": (*b).clamp(128, 24_576),
                        }))
                    } else {
                        let lvl = if *b <= 1_024 && is_flash {
                            "MINIMAL"
                        } else if *b <= 4_096 {
                            "LOW"
                        } else if is_gemini_4 && *b > 24_576 {
                            "XHIGH"
                        } else if *b >= 16_384 {
                            "HIGH"
                        } else {
                            "MEDIUM"
                        };
                        Some(json!({
                            "includeThoughts": inc,
                            "thinkingLevel": lvl,
                        }))
                    }
                }
                None => match effort_hint {
                    Some(eff) => Some(direct_for_effort(eff, inc)),
                    None => Some(direct_auto(inc)),
                },
            }
        }
        ThinkingMode::Level { level } => Some(direct_for_effort(level, true)),
    }
}

fn effort_to_gemini_thinking_config(
    eff: &str,
    is_gemini_2: bool,
    is_gemini_4: bool,
    is_flash: bool,
    include_thoughts: bool,
) -> Value {
    if is_gemini_2 {
        let budget = match eff {
            "minimal" => 1_024,
            "low" => 4_096,
            "high" => 16_384,
            "xhigh" | "max" | "ultra" => 24_576,
            _ => 8_192,
        };
        json!({
            "includeThoughts": include_thoughts,
            "thinkingBudget": budget,
        })
    } else {
        let lvl = match eff {
            "minimal" => {
                if is_flash {
                    "MINIMAL"
                } else {
                    "LOW"
                }
            }
            "low" => "LOW",
            "xhigh" | "max" | "ultra" if is_gemini_4 => "XHIGH",
            "high" | "xhigh" | "max" | "ultra" => "HIGH",
            _ => "MEDIUM",
        };
        json!({
            "includeThoughts": include_thoughts,
            "thinkingLevel": lvl,
        })
    }
}
