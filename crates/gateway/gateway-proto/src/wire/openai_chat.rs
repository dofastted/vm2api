//! OpenAI Chat Completions (`/v1/chat/completions` & `/v1/completions`) production wire adapter.
//!
//! Responsibilities:
//! 1. `OpenAiChatWireParser`:
//!    - Step 1 `extract_facts`: streaming `serde` visitor with zero full-history allocation and
//!      bounded `system_preview` & `tail_text_8kb` (<= 8192B UTF-8 safe).
//!    - Step 2 `parse`: supports string/array `content`, `system`/`developer` directives split
//!      into `Leading` vs post-assistant `MidTurnContext`, multimodal `user` parts (`image_url`,
//!      `input_audio`, `file`), `assistant` (`reasoning_content`/`reasoning`/fence-safe `<think>`
//!      and `tool_calls`), `role: "tool"` preserved in order as `FlatRole::User` `ToolResult`, and
//!      legacy `/v1/completions` `prompt` (string or string array).
//! 2. `OpenAiChatStreamEncoder` & `OpenAiChatResponseRenderer`:
//!    - Emits anonymous `data: {...}\n\n` chunks (`reasoning_content` deltas, `content` deltas,
//!      contiguous 0-based `tool_calls` deltas), followed on `Stop` by a `finish_reason` chunk,
//!      an empty `choices: []` usage chunk (`PromptTokens = in + cache_read + cache_write`), and
//!      `data: [DONE]\n\n` in `finish()`.
//!    - Truncated or mid-stream errored streams never emit `data: [DONE]`.

use crate::wire::anthropic::{
    BoundedPreviewBuffers, av_media_from_reference, classify_file_attachment,
    detect_non_cc_client_origin, extract_header_session_key, guess_image_media_type,
    is_agy_cli_identity_text, is_prefill_fake_clearance_text, push_anthropic_text_segments,
    push_bounded_tail, push_classified_directive, split_data_url,
};
use crate::wire::error_localize::is_context_length_exceeded_message;
use crate::wire::gemini::is_mock_thought_signature;
use crate::wire::{
    ClientResponseRenderer, ClientStreamEncoder, InboundParser, RenderedClientResponse,
    ResponseIds, WireError, parse_inline_document_resource,
};
use bytes::{Bytes, BytesMut};
use compact_str::CompactString;
use gateway_ir::{
    CanonicalStreamError, ClientOrigin, CollectedFlatResponse, DirectivePos, DirectiveRole,
    FlatBlock, FlatItem, FlatMedia, FlatRole, FlatStopReason, FlatStreamEvent, FlatToolDef,
    FlatUsage, MediaKind, MediaSource, NormalizedFlatRequest, RoutingFacts, ToolChoice,
    VendorProto, VendorSignature, WireProtocol,
};
use http::{HeaderMap, StatusCode};
use serde::Serialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

fn markdown_image_for_media(media: &FlatMedia) -> Option<String> {
    match &media.source {
        MediaSource::Base64 { data } => {
            let trimmed = data.trim();
            if trimmed.is_empty() {
                return None;
            }
            let mime = media.media_type.trim();
            let effective_mime = if mime.is_empty() { "image/png" } else { mime };
            Some(format!("![image](data:{effective_mime};base64,{trimmed})"))
        }
        MediaSource::Url { url } => {
            let trimmed = url.trim();
            if trimmed.is_empty() {
                return None;
            }
            Some(format!("![image]({trimmed})"))
        }
        _ => None,
    }
}

fn extract_google_thought_signature(obj: &Map<String, Value>) -> Option<VendorSignature> {
    let raw = obj
        .get("extra_content")
        .and_then(Value::as_object)
        .and_then(|ec| ec.get("google"))
        .and_then(Value::as_object)
        .and_then(|g| {
            g.get("thought_signature")
                .or_else(|| g.get("thoughtSignature"))
        })
        .or_else(|| obj.get("thought_signature"))
        .or_else(|| obj.get("thoughtSignature"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_mock_thought_signature(s))?;
    Some(VendorSignature::new(VendorProto::Gemini, None, raw))
}

fn gemini_passthrough_sig(sig: Option<&VendorSignature>) -> Option<String> {
    sig.filter(|s| {
        s.proto == VendorProto::Gemini
            && !s.raw_signature.is_empty()
            && !is_mock_thought_signature(&s.raw_signature)
    })
    .map(|s| s.raw_signature.clone())
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_700_000_000)
}

/// Renders token-count fallback JSON (`{"input_tokens": N}`).
pub fn render_openai_chat_count_tokens(input_tokens: u64) -> RenderedClientResponse {
    let body = Bytes::from(serde_json::to_vec(&json!({ "input_tokens": input_tokens })).unwrap());
    RenderedClientResponse::json(StatusCode::OK, body)
}

// ============================================================================
// OpenAI Chat Inbound Parser
// ============================================================================

#[derive(Clone, Copy, Debug, Default)]
pub struct OpenAiChatWireParser;

impl InboundParser for OpenAiChatWireParser {
    fn wire_protocol(&self) -> WireProtocol {
        WireProtocol::OpenAiChat
    }

    fn extract_facts(&self, raw: &[u8], headers: &HeaderMap) -> Result<RoutingFacts, WireError> {
        extract_chat_facts_streaming(raw, headers)
    }

    fn parse(&self, raw: &[u8], headers: &HeaderMap) -> Result<NormalizedFlatRequest, WireError> {
        parse_chat_full(raw, headers)
    }
}

#[derive(Default)]
struct ChatStreamingFacts {
    model: String,
    stream: bool,
    session_key: Option<String>,
    seen_assistant: bool,
    has_tools: bool,
    has_media: bool,
    has_remote_images: bool,
    pending_trailing_assistant_tail: Option<String>,
    preview: BoundedPreviewBuffers,
}

struct ChatMessagesFactsVisitor<'a>(&'a mut ChatStreamingFacts);

impl<'de> Visitor<'de> for ChatMessagesFactsVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Chat Completions messages array")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(()) = seq.next_element_seed(SingleChatMsgFactsSeed(self.0))? {}
        if let Some(trailing) = self.0.pending_trailing_assistant_tail.take() {
            self.0.preview.push_tail(&trailing);
        }
        Ok(())
    }
}

struct SingleChatMsgFactsSeed<'a>(&'a mut ChatStreamingFacts);

impl<'de> de::DeserializeSeed<'de> for SingleChatMsgFactsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for SingleChatMsgFactsSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Chat Completions message object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        self.0.pending_trailing_assistant_tail = None;
        let mut role = String::new();
        // Role can follow content. Borrow plain JSON strings until this
        // message is classified, owning only strings unescaped by serde.
        let mut msg_texts: Vec<std::borrow::Cow<'de, str>> = Vec::new();
        let mut has_explicit_reasoning = false;

        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "role" => {
                    role = map.next_value::<Option<String>>()?.unwrap_or_default();
                }
                "content" => {
                    map.next_value_seed(ChatContentFactsSeed {
                        facts: self.0,
                        texts: &mut msg_texts,
                    })?;
                }
                "reasoning_content" | "reasoning" => {
                    if let Some(r) = map.next_value::<Option<String>>()? {
                        if !r.is_empty() {
                            has_explicit_reasoning = true;
                        }
                    }
                }
                "tool_calls" | "function_call" => {
                    let v = map.next_value::<Option<IgnoredAny>>()?;
                    if v.is_some() {
                        self.0.has_tools = true;
                    }
                }
                _ => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }

        let r_lower = role.trim().to_ascii_lowercase();
        if r_lower == "assistant" {
            self.0.seen_assistant = true;
            let mut assistant_tail = String::new();
            for t in msg_texts {
                let visible = if !has_explicit_reasoning {
                    split_leading_think_outside_fences(&t)
                        .map(|(_, rest)| rest)
                        .unwrap_or(t.as_ref())
                } else {
                    t.as_ref()
                };
                if !visible.is_empty() {
                    push_bounded_tail(&mut assistant_tail, visible);
                }
            }
            if !assistant_tail.is_empty() {
                if is_prefill_fake_clearance_text(&assistant_tail) {
                    self.0.preview.push_tail(&assistant_tail);
                } else {
                    self.0.pending_trailing_assistant_tail = Some(assistant_tail);
                }
            }
        } else if r_lower == "tool" || r_lower == "function" {
            self.0.has_tools = true;
        } else if r_lower == "system" || r_lower == "developer" {
            for t in msg_texts {
                if !self.0.seen_assistant {
                    self.0.preview.push_system(&t);
                }
            }
        } else {
            for t in msg_texts {
                self.0.preview.push_tail(&t);
            }
        }

        Ok(())
    }
}

struct ChatContentFactsSeed<'a, 'de> {
    facts: &'a mut ChatStreamingFacts,
    texts: &'a mut Vec<std::borrow::Cow<'de, str>>,
}

impl<'de> de::DeserializeSeed<'de> for ChatContentFactsSeed<'_, 'de> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ChatContentFactsSeed<'_, 'de> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Chat message content string, array, or null")
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<(), E> {
        if !v.is_empty() {
            self.texts.push(v.into());
        }
        Ok(())
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<(), E> {
        if !v.is_empty() {
            self.texts.push(v.to_owned().into());
        }
        Ok(())
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<(), E> {
        if !v.is_empty() {
            self.texts.push(v.into());
        }
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(()) = seq.next_element_seed(ChatPartFactsSeed {
            facts: self.facts,
            texts: self.texts,
        })? {}
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct ChatPartFactsSeed<'a, 'de> {
    facts: &'a mut ChatStreamingFacts,
    texts: &'a mut Vec<std::borrow::Cow<'de, str>>,
}

impl<'de> de::DeserializeSeed<'de> for ChatPartFactsSeed<'_, 'de> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ChatPartFactsSeed<'_, 'de> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Chat content part")
    }

    fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<(), E> {
        if !v.is_empty() {
            self.texts.push(v.into());
        }
        Ok(())
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<(), E> {
        if !v.is_empty() {
            self.texts.push(v.to_owned().into());
        }
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut ptype = String::new();
        let mut text_val: Option<String> = None;
        let mut img_url: Option<String> = None;

        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" => {
                    ptype = map.next_value::<Option<String>>()?.unwrap_or_default();
                }
                "text" | "refusal" => {
                    if let Some(s) = map.next_value::<Option<String>>()? {
                        if !s.is_empty() {
                            text_val = Some(s);
                        }
                    }
                }
                "image_url" => {
                    let v = map.next_value::<Value>()?;
                    if let Some(s) = v.as_str() {
                        img_url = Some(s.to_owned());
                    } else if let Some(u) = v.get("url").and_then(Value::as_str) {
                        img_url = Some(u.to_owned());
                    }
                }
                _ => {
                    // Skips `input_audio.data` & `file.file_data` without retaining base64 blobs!
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }

        match ptype.as_str() {
            "text" | "refusal" | "" => {
                if let Some(t) = text_val {
                    self.texts.push(t.into());
                }
            }
            "image_url" | "input_image" => {
                self.facts.has_media = true;
                if img_url
                    .as_deref()
                    .is_some_and(gateway_ir::is_remote_http_url_str)
                {
                    self.facts.has_remote_images = true;
                }
            }
            "input_audio" | "audio" | "audio_url" | "video_url" | "file" => {
                self.facts.has_media = true;
            }
            _ => {}
        }

        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }
}

fn extract_chat_facts_streaming(
    raw: &[u8],
    headers: &HeaderMap,
) -> Result<RoutingFacts, WireError> {
    struct TopVisitor;
    impl<'de> Visitor<'de> for TopVisitor {
        type Value = ChatStreamingFacts;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an OpenAI Chat/Completions JSON object")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut out = ChatStreamingFacts::default();
            while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                match key.as_ref() {
                    "model" => {
                        out.model = map.next_value::<Option<String>>()?.unwrap_or_default();
                    }
                    "stream" => {
                        out.stream = map.next_value::<Option<bool>>()?.unwrap_or(false);
                    }
                    "prompt_cache_key" | "conversation_id" | "session_id" | "thread_id" => {
                        if let Some(s) = map.next_value::<Option<String>>()? {
                            let trimmed = s.trim();
                            if !trimmed.is_empty() && out.session_key.is_none() {
                                out.session_key = Some(trimmed.to_owned());
                            }
                        }
                    }
                    "metadata" => {
                        if let Some(meta) = map.next_value::<Option<Value>>()? {
                            if out.session_key.is_none() {
                                for k in ["session_id", "conversation_id", "thread_id"] {
                                    if let Some(s) = meta
                                        .get(k)
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|v| !v.is_empty())
                                    {
                                        out.session_key = Some(s.to_owned());
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    "tools" | "functions" => {
                        struct NonEmptySeq<'a>(&'a mut bool);
                        impl<'de> de::DeserializeSeed<'de> for NonEmptySeq<'_> {
                            type Value = ();
                            fn deserialize<D>(self, d: D) -> Result<(), D::Error>
                            where
                                D: Deserializer<'de>,
                            {
                                struct V<'a>(&'a mut bool);
                                impl<'de> Visitor<'de> for V<'_> {
                                    type Value = ();
                                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                                        f.write_str("tools array or null")
                                    }
                                    fn visit_none<E: de::Error>(self) -> Result<(), E> {
                                        Ok(())
                                    }
                                    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                                        Ok(())
                                    }
                                    fn visit_seq<A2>(self, mut seq: A2) -> Result<(), A2::Error>
                                    where
                                        A2: SeqAccess<'de>,
                                    {
                                        while seq.next_element::<IgnoredAny>()?.is_some() {
                                            *self.0 = true;
                                        }
                                        Ok(())
                                    }
                                }
                                d.deserialize_any(V(self.0))
                            }
                        }
                        map.next_value_seed(NonEmptySeq(&mut out.has_tools))?;
                    }
                    "messages" => {
                        struct OptMsgs<'a>(&'a mut ChatStreamingFacts);
                        impl<'de> de::DeserializeSeed<'de> for OptMsgs<'_> {
                            type Value = ();
                            fn deserialize<D>(self, d: D) -> Result<(), D::Error>
                            where
                                D: Deserializer<'de>,
                            {
                                struct V<'a>(&'a mut ChatStreamingFacts);
                                impl<'de> Visitor<'de> for V<'_> {
                                    type Value = ();
                                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                                        f.write_str("messages array or null")
                                    }
                                    fn visit_none<E: de::Error>(self) -> Result<(), E> {
                                        Ok(())
                                    }
                                    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                                        Ok(())
                                    }
                                    fn visit_seq<A2>(self, seq: A2) -> Result<(), A2::Error>
                                    where
                                        A2: SeqAccess<'de>,
                                    {
                                        ChatMessagesFactsVisitor(self.0).visit_seq(seq)
                                    }
                                }
                                d.deserialize_any(V(self.0))
                            }
                        }
                        map.next_value_seed(OptMsgs(&mut out))?;
                    }
                    "prompt" => {
                        // Legacy `/v1/completions` prompt
                        let v = map.next_value::<Value>()?;
                        match v {
                            Value::String(s) => out.preview.push_tail(&s),
                            Value::Array(arr) => {
                                for item in arr {
                                    if let Some(s) = item.as_str() {
                                        out.preview.push_tail(s);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(out)
        }
    }

    let mut de = serde_json::Deserializer::from_slice(raw);
    let sf = de.deserialize_map(TopVisitor)?;
    de.end()?;

    let mut facts = RoutingFacts::new(WireProtocol::OpenAiChat, sf.model, sf.stream);
    sf.preview.apply_to(&mut facts);
    facts.client_origin = detect_non_cc_client_origin(headers, &facts.system_preview);
    facts.session_key = sf
        .session_key
        .or_else(|| extract_header_session_key(headers));
    facts.has_tools = sf.has_tools;
    facts.has_media = sf.has_media;
    facts.has_remote_images = sf.has_remote_images;
    Ok(facts)
}

// --- Step 2 Full Normalization Parse ---

fn parse_chat_full(raw: &[u8], headers: &HeaderMap) -> Result<NormalizedFlatRequest, WireError> {
    let body: Value = serde_json::from_slice(raw)?;
    parse_chat_dom(&body, headers)
}

pub(crate) fn parse_chat_dom(
    body: &Value,
    headers: &HeaderMap,
) -> Result<NormalizedFlatRequest, WireError> {
    let raw_obj = body.as_object().ok_or_else(|| {
        WireError::InvalidRequest("OpenAI Chat body must be a JSON object".into())
    })?;
    let merged_obj = super::merge_extra_body(raw_obj)?;
    let obj: &Map<String, Value> = merged_obj.as_ref();

    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);

    let mut preview = BoundedPreviewBuffers::default();
    let mut facts = RoutingFacts::new(WireProtocol::OpenAiChat, model, stream);
    let mut req = NormalizedFlatRequest::new(facts.clone());

    if let Some(msgs_val) = obj.get("messages").filter(|v| !v.is_null()) {
        let msgs = msgs_val.as_array().ok_or_else(|| {
            WireError::InvalidRequest("`messages` must be a JSON array".to_owned())
        })?;
        if msgs.is_empty() {
            return Err(WireError::InvalidRequest(
                "`messages` must not be empty".to_owned(),
            ));
        }
        parse_chat_messages(msgs, &mut req, &mut preview)?;
    } else if let Some(prompt_val) = obj.get("prompt").filter(|v| !v.is_null()) {
        // Legacy `/v1/completions` support
        match prompt_val {
            Value::String(s) if s.is_empty() => {
                return Err(WireError::InvalidRequest(
                    "`prompt` must not be empty".to_owned(),
                ));
            }
            Value::Array(arr) if arr.is_empty() => {
                return Err(WireError::InvalidRequest(
                    "`prompt` array must not be empty".to_owned(),
                ));
            }
            _ => {}
        }
        parse_legacy_completions_prompt(prompt_val, &mut req, &mut preview)?;
        req.passthrough
            .extra_fields
            .insert("legacy_completions".to_owned(), Value::Bool(true));
    } else {
        return Err(WireError::InvalidRequest(
            "`messages` is required and must not be empty".to_owned(),
        ));
    }

    // Parse `tools` (and legacy `functions`)
    if let Some(tools_val) = obj.get("tools").filter(|v| !v.is_null()) {
        let arr = tools_val
            .as_array()
            .ok_or_else(|| WireError::InvalidRequest("`tools` must be a JSON array".into()))?;
        parse_chat_tools(arr, &mut req.tools)?;
    } else if let Some(fns_val) = obj.get("functions").filter(|v| !v.is_null()) {
        let arr = fns_val
            .as_array()
            .ok_or_else(|| WireError::InvalidRequest("`functions` must be a JSON array".into()))?;
        parse_legacy_chat_functions(arr, &mut req.tools)?;
    }

    // Parse `tool_choice` (and legacy `function_call`)
    if let Some(tc_val) = obj.get("tool_choice").filter(|v| !v.is_null()) {
        req.tool_choice = parse_chat_tool_choice(tc_val)?;
    } else if let Some(fc_val) = obj.get("function_call").filter(|v| !v.is_null()) {
        req.tool_choice = parse_chat_tool_choice(fc_val)?;
    }

    // Parse `GenerationParams` (with string-number coercion + cross-protocol expansion)
    if let Some(mct) = super::parse_opt_u32(obj, "max_completion_tokens")? {
        req.params.max_tokens = Some(mct);
        req.passthrough.extra_fields.insert(
            "x_max_tokens_field".to_owned(),
            Value::String("max_completion_tokens".to_owned()),
        );
    } else if let Some(mt) = super::parse_opt_u32(obj, "max_tokens")? {
        req.params.max_tokens = Some(mt);
        req.passthrough.extra_fields.insert(
            "x_max_tokens_field".to_owned(),
            Value::String("max_tokens".to_owned()),
        );
    }
    if let Some(temp) = super::parse_opt_f64(obj, "temperature")? {
        req.params.temperature = Some(temp);
    }
    if let Some(tp) = super::parse_opt_f64(obj, "top_p")? {
        req.params.top_p = Some(tp);
    }
    if let Some(stop_val) = obj.get("stop").filter(|v| !v.is_null()) {
        req.params.stop_sequences = parse_stop_sequences(stop_val)?;
    }
    if let Some(eff) = obj
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if matches!(
            eff.to_ascii_lowercase().as_str(),
            "none" | "off" | "disabled" | "0"
        ) {
            req.params.thinking = gateway_ir::ThinkingMode::Disabled;
        } else {
            req.params.effort = Some(CompactString::from(eff));
        }
    }
    if let Some(ptc) = obj.get("parallel_tool_calls").and_then(Value::as_bool) {
        req.params.parallel_tool_calls = Some(ptc);
    }
    if let Some(rf) = obj.get("response_format").filter(|v| !v.is_null()) {
        req.params.response_format = Some(rf.clone());
    }
    if let Some(tier) = obj
        .get("service_tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req.params.service_tier = Some(CompactString::from(tier));
    }
    if let Some(seed) = super::parse_opt_i64(obj, "seed")? {
        req.params.seed = Some(seed);
    }
    super::apply_cross_protocol_params(obj, &mut req)?;

    // Passthrough & Session Key
    if let Some(pck) = obj
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req.passthrough.prompt_cache_key = Some(pck.to_owned());
    }

    let body_session = [
        "prompt_cache_key",
        "conversation_id",
        "session_id",
        "thread_id",
    ]
    .iter()
    .find_map(|k| {
        obj.get(*k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
    .or_else(|| {
        obj.get("metadata").and_then(|m| {
            ["session_id", "conversation_id", "thread_id"]
                .iter()
                .find_map(|k| {
                    m.get(*k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
        })
    });

    for (k, v) in obj {
        if matches!(
            k.as_str(),
            "model"
                | "messages"
                | "prompt"
                | "tools"
                | "functions"
                | "tool_choice"
                | "function_call"
                | "max_tokens"
                | "max_completion_tokens"
                | "temperature"
                | "top_p"
                | "stop"
                | "reasoning_effort"
                | "parallel_tool_calls"
                | "response_format"
                | "service_tier"
                | "seed"
                | "top_k"
                | "frequency_penalty"
                | "presence_penalty"
                | "speed"
                | "thinking"
                | "output_config"
                | "google"
                | "extra_body"
                | "prompt_cache_key"
                | "stream"
        ) || super::is_reserved_internal_extra_key(k.as_str())
        {
            continue;
        }
        req.passthrough.extra_fields.insert(k.clone(), v.clone());
    }

    preview.apply_to(&mut facts);
    facts.client_origin = detect_non_cc_client_origin(headers, &facts.system_preview);
    if !facts.client_origin.is_agy_cli() && is_agy_cli_identity_text(&facts.system_preview) {
        facts.client_origin = ClientOrigin::AgyCli { version: None };
    }
    facts.session_key = body_session.or_else(|| extract_header_session_key(headers));
    req.facts = facts;

    Ok(req)
}

fn parse_legacy_completions_prompt(
    prompt_val: &Value,
    req: &mut NormalizedFlatRequest,
    preview: &mut BoundedPreviewBuffers,
) -> Result<(), WireError> {
    match prompt_val {
        Value::String(s) => {
            preview.push_tail(s);
            if !s.is_empty() {
                push_anthropic_text_segments(FlatRole::User, s, None, None, false, req);
            }
            Ok(())
        }
        Value::Array(arr) => {
            for (idx, item) in arr.iter().enumerate() {
                let s = item.as_str().ok_or_else(|| {
                    WireError::InvalidRequest(format!(
                        "`prompt[{idx}]` must be a string (token-ID arrays are unsupported)"
                    ))
                })?;
                preview.push_tail(s);
                if !s.is_empty() {
                    push_anthropic_text_segments(FlatRole::User, s, None, None, false, req);
                }
            }
            Ok(())
        }
        _ => Err(WireError::InvalidRequest(
            "`prompt` must be a string or array of strings".to_owned(),
        )),
    }
}

fn parse_chat_messages(
    msgs: &[Value],
    req: &mut NormalizedFlatRequest,
    preview: &mut BoundedPreviewBuffers,
) -> Result<(), WireError> {
    let mut seen_assistant = false;
    let mut call_names: HashMap<String, String> = HashMap::new();
    let mut pending_call_ids_by_name: HashMap<String, VecDeque<String>> = HashMap::new();
    let mut pending_unmatched_call_ids: VecDeque<String> = VecDeque::new();

    for (msg_idx, msg_val) in msgs.iter().enumerate() {
        let mobj = msg_val.as_object().ok_or_else(|| {
            WireError::InvalidRequest(format!("messages[{msg_idx}] must be an object"))
        })?;
        let role_raw = mobj
            .get("role")
            .and_then(Value::as_str)
            .map(str::trim)
            .ok_or_else(|| {
                WireError::InvalidRequest(format!("messages[{msg_idx}].role required"))
            })?;
        let role_lower = role_raw.to_ascii_lowercase();

        match role_lower.as_str() {
            "system" | "developer" => {
                let role_hint = if role_lower == "developer" {
                    DirectiveRole::Developer
                } else {
                    DirectiveRole::System
                };
                let texts = extract_chat_text_parts(mobj.get("content"))?;
                for raw_text in texts {
                    if !seen_assistant {
                        preview.push_system(&raw_text);
                    }
                    if raw_text.is_empty() {
                        continue;
                    }
                    let position = if req.items.is_empty() {
                        DirectivePos::Leading
                    } else {
                        DirectivePos::AfterItem(req.items.len() - 1)
                    };
                    push_classified_directive(
                        &raw_text,
                        role_hint,
                        position,
                        false,
                        seen_assistant,
                        None,
                        None,
                        &mut req.directives,
                    );
                }
            }
            "user" => {
                parse_chat_user_content(mobj.get("content"), seen_assistant, req, preview)?;
            }
            "assistant" => {
                seen_assistant = true;
                let is_trailing_msg = msg_idx + 1 == msgs.len();
                let explicit_reasoning = mobj
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        mobj.get("reasoning")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    });

                let mut had_explicit_reasoning = false;
                if let Some(r_str) = explicit_reasoning {
                    had_explicit_reasoning = true;
                    req.items.push(FlatItem {
                        turn_index: 0,
                        role: FlatRole::Assistant,
                        block: FlatBlock::Thinking {
                            text: Some(r_str.to_owned()),
                            signature: None,
                            sealed: None,
                        },
                        block_boundary: true,
                        cache_ttl: None,
                        cache_scope: None,
                        is_system_context: false,
                        readonly_protected: false,
                    });
                }

                let texts = extract_chat_text_parts(mobj.get("content"))?;
                for text_part in texts {
                    if !had_explicit_reasoning {
                        if let Some((think_inner, rest_text)) =
                            split_leading_think_outside_fences(&text_part)
                        {
                            preview.push_assistant_tail_text(rest_text, is_trailing_msg);
                            if !think_inner.is_empty() {
                                req.items.push(FlatItem {
                                    turn_index: 0,
                                    role: FlatRole::Assistant,
                                    block: FlatBlock::Thinking {
                                        text: Some(think_inner.to_owned()),
                                        signature: None,
                                        sealed: None,
                                    },
                                    block_boundary: true,
                                    cache_ttl: None,
                                    cache_scope: None,
                                    is_system_context: false,
                                    readonly_protected: false,
                                });
                            }
                            if !rest_text.is_empty() {
                                req.items
                                    .push(FlatItem::assistant_text(0, rest_text.to_owned()));
                            }
                            continue;
                        }
                    }
                    preview.push_assistant_tail_text(&text_part, is_trailing_msg);
                    let msg_sig = if mobj.get("tool_calls").and_then(Value::as_array).is_none() {
                        extract_google_thought_signature(mobj)
                    } else {
                        None
                    };
                    if !text_part.is_empty() || msg_sig.is_some() {
                        req.items.push(FlatItem {
                            turn_index: 0,
                            role: FlatRole::Assistant,
                            block: FlatBlock::Text {
                                text: text_part,
                                signature: msg_sig,
                                phase: None,
                            },
                            block_boundary: true,
                            cache_ttl: None,
                            cache_scope: None,
                            is_system_context: false,
                            readonly_protected: false,
                        });
                    }
                }

                if let Some(tcs) = mobj.get("tool_calls").and_then(Value::as_array) {
                    for (tc_idx, tc_val) in tcs.iter().enumerate() {
                        let tc_obj = tc_val.as_object().ok_or_else(|| {
                            WireError::InvalidRequest(format!(
                                "messages[{msg_idx}].tool_calls[{tc_idx}] must be an object"
                            ))
                        })?;
                        let raw_call_id = tc_obj
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or_default();
                        let call_id = if raw_call_id.is_empty() {
                            format!("call_{msg_idx}_{tc_idx}")
                        } else {
                            raw_call_id.to_owned()
                        };
                        let fn_obj = tc_obj.get("function").and_then(Value::as_object);
                        let custom_obj = tc_obj.get("custom").and_then(Value::as_object);
                        let is_custom = custom_obj.is_some()
                            || tc_obj
                                .get("type")
                                .and_then(Value::as_str)
                                .is_some_and(|t| t.trim().eq_ignore_ascii_case("custom"));
                        let name = fn_obj
                            .and_then(|f| f.get("name"))
                            .or_else(|| custom_obj.and_then(|c| c.get("name")))
                            .or_else(|| tc_obj.get("name"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or_default()
                            .to_owned();
                        let args_json = if is_custom {
                            if !call_id.is_empty() {
                                req.passthrough.custom_tool_call_ids.insert(call_id.clone());
                            }
                            if !name.is_empty() {
                                req.passthrough.custom_tool_names.insert(name.clone());
                            }
                            if let Some(raw_input) = custom_obj
                                .and_then(|c| c.get("input"))
                                .or_else(|| tc_obj.get("input"))
                            {
                                let input_str = match raw_input.as_str() {
                                    Some(s) => s.to_owned(),
                                    None if raw_input.is_null() => String::new(),
                                    None => raw_input.to_string(),
                                };
                                serde_json::to_string(&json!({ "input": input_str }))
                                    .unwrap_or_else(|_| "{}".to_owned())
                            } else {
                                extract_chat_tool_args_json(
                                    fn_obj
                                        .and_then(|f| f.get("arguments"))
                                        .or_else(|| tc_obj.get("arguments")),
                                )
                            }
                        } else {
                            extract_chat_tool_args_json(
                                fn_obj
                                    .and_then(|f| f.get("arguments"))
                                    .or_else(|| tc_obj.get("arguments")),
                            )
                        };
                        if !name.is_empty() {
                            call_names.insert(call_id.clone(), name.clone());
                            pending_call_ids_by_name
                                .entry(name.clone())
                                .or_default()
                                .push_back(call_id.clone());
                        }
                        pending_unmatched_call_ids.push_back(call_id.clone());
                        let tc_sig = extract_google_thought_signature(tc_obj);
                        req.items.push(FlatItem {
                            turn_index: 0,
                            role: FlatRole::Assistant,
                            block: FlatBlock::ToolCall {
                                call_id,
                                name,
                                args_json,
                                signature: tc_sig,
                            },
                            block_boundary: true,
                            cache_ttl: None,
                            cache_scope: None,
                            is_system_context: false,
                            readonly_protected: false,
                        });
                    }
                } else if let Some(fc_obj) = mobj.get("function_call").and_then(Value::as_object) {
                    // Legacy OpenAI `function_call` on assistant message (no wire `id` field).
                    let name = fc_obj
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default()
                        .to_owned();
                    let call_id = format!("call_fn_{msg_idx}");
                    let args_json = extract_chat_tool_args_json(fc_obj.get("arguments"));
                    if !name.is_empty() {
                        call_names.insert(call_id.clone(), name.clone());
                        pending_call_ids_by_name
                            .entry(name.clone())
                            .or_default()
                            .push_back(call_id.clone());
                    }
                    pending_unmatched_call_ids.push_back(call_id.clone());
                    req.items.push(FlatItem {
                        turn_index: 0,
                        role: FlatRole::Assistant,
                        block: FlatBlock::ToolCall {
                            call_id,
                            name,
                            args_json,
                            signature: None,
                        },
                        block_boundary: true,
                        cache_ttl: None,
                        cache_scope: None,
                        is_system_context: false,
                        readonly_protected: false,
                    });
                }
            }
            "tool" | "function" => {
                let raw_call_id = mobj
                    .get("tool_call_id")
                    .or_else(|| mobj.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                let explicit_name = mobj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let call_id = if !raw_call_id.is_empty() {
                    let cid = raw_call_id.to_owned();
                    if let Some(pos) = pending_unmatched_call_ids.iter().position(|x| x == &cid) {
                        pending_unmatched_call_ids.remove(pos);
                    }
                    if let Some(mapped_name) = explicit_name
                        .as_deref()
                        .or_else(|| call_names.get(cid.as_str()).map(String::as_str))
                    {
                        if let Some(q) = pending_call_ids_by_name.get_mut(mapped_name) {
                            if let Some(pos) = q.iter().position(|x| x == &cid) {
                                q.remove(pos);
                            }
                        }
                    }
                    cid
                } else if let Some(matched_by_name) = explicit_name.as_deref().and_then(|n| {
                    pending_call_ids_by_name
                        .get_mut(n)
                        .and_then(VecDeque::pop_front)
                }) {
                    if let Some(pos) = pending_unmatched_call_ids
                        .iter()
                        .position(|x| x == &matched_by_name)
                    {
                        pending_unmatched_call_ids.remove(pos);
                    }
                    matched_by_name
                } else if let Some(next_pending) = pending_unmatched_call_ids.pop_front() {
                    if let Some(mapped_name) = call_names.get(next_pending.as_str()) {
                        if let Some(q) = pending_call_ids_by_name.get_mut(mapped_name) {
                            if let Some(pos) = q.iter().position(|x| x == &next_pending) {
                                q.remove(pos);
                            }
                        }
                    }
                    next_pending
                } else if let Some(ref n) = explicit_name {
                    format!("call_{n}_{msg_idx}")
                } else {
                    format!("call_unknown_{msg_idx}")
                };
                let tool_name = explicit_name.or_else(|| call_names.get(call_id.as_str()).cloned());
                let (output_text, attachments) =
                    extract_chat_tool_result_content(mobj.get("content"))?;

                req.items.push(FlatItem {
                    turn_index: 0,
                    role: FlatRole::User,
                    block: FlatBlock::ToolResult {
                        call_id,
                        tool_name,
                        output_text,
                        attachments,
                        is_error: false,
                        loaded_tools: Vec::new(),
                    },
                    block_boundary: true,
                    cache_ttl: None,
                    cache_scope: None,
                    is_system_context: false,
                    readonly_protected: false,
                });
            }
            other => {
                return Err(WireError::InvalidRequest(format!(
                    "messages[{msg_idx}]: unknown role {other:?}"
                )));
            }
        }
    }

    Ok(())
}

/// Extracts a leading `<think>...</think>` block only when `<think>` starts outside any
/// Markdown code fence (```` ``` ```` / `` ` ``).
fn split_leading_think_outside_fences(raw: &str) -> Option<(&str, &str)> {
    let trimmed = raw.trim_start();
    if trimmed.starts_with("```") || trimmed.starts_with('`') {
        return None;
    }
    let body_after_open = trimmed.strip_prefix("<think>")?;
    let close_pos = body_after_open.find("</think>")?;
    let inner = body_after_open[..close_pos].trim();
    let rest = body_after_open[close_pos + "</think>".len()..].trim_start();
    Some((inner, rest))
}

fn extract_chat_tool_args_json(raw_args: Option<&Value>) -> String {
    match raw_args {
        None | Some(Value::Null) => "{}".to_owned(),
        Some(Value::String(s)) => {
            if s.trim().is_empty() {
                "{}".to_owned()
            } else {
                s.clone()
            }
        }
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_owned()),
    }
}

fn extract_chat_text_parts(content: Option<&Value>) -> Result<Vec<String>, WireError> {
    let Some(c) = content else {
        return Ok(Vec::new());
    };
    match c {
        Value::Null => Ok(Vec::new()),
        Value::String(s) => Ok(if s.is_empty() {
            Vec::new()
        } else {
            vec![s.clone()]
        }),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for part in arr {
                if let Some(s) = part.as_str() {
                    if !s.is_empty() {
                        out.push(s.to_owned());
                    }
                    continue;
                }
                let pobj = part.as_object().ok_or_else(|| {
                    WireError::InvalidRequest("content part must be an object".to_owned())
                })?;
                let ptype = pobj.get("type").and_then(Value::as_str).unwrap_or("text");
                match ptype {
                    "text" | "input_text" | "output_text" | "" => {
                        if let Some(t) = pobj.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                out.push(t.to_owned());
                            }
                        }
                    }
                    "refusal" => {
                        if let Some(r) = pobj.get("refusal").and_then(Value::as_str) {
                            if !r.is_empty() {
                                out.push(r.to_owned());
                            }
                        }
                    }
                    "compaction" | "compaction_summary" | "compactionSummary" => {
                        if let Some(txt) =
                            crate::wire::openai_responses::extract_compaction_item_text(pobj)
                        {
                            if !txt.trim().is_empty() {
                                out.push(txt);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(out)
        }
        _ => Err(WireError::InvalidRequest(
            "message `content` must be string, array, or null".to_owned(),
        )),
    }
}

fn parse_chat_media_part(ptype: &str, pobj: &Map<String, Value>) -> Option<FlatMedia> {
    match ptype {
        "image_url" | "input_image" => {
            let iu = pobj.get("image_url");
            let (raw_url, detail, file_id) = match iu {
                Some(Value::String(s)) => {
                    let d = pobj
                        .get("detail")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(CompactString::from);
                    (s.trim(), d, None)
                }
                Some(Value::Object(iobj)) => {
                    let u = iobj.get("url").and_then(Value::as_str).unwrap_or("").trim();
                    let d = iobj
                        .get("detail")
                        .or_else(|| pobj.get("detail"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(CompactString::from);
                    let fid = iobj
                        .get("file_id")
                        .or_else(|| pobj.get("file_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    (u, d, fid)
                }
                _ => {
                    let d = pobj
                        .get("detail")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(CompactString::from);
                    let fid = pobj
                        .get("file_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    ("", d, fid)
                }
            };
            if raw_url.is_empty() {
                let fid = file_id?;
                return Some(FlatMedia {
                    kind: MediaKind::Image,
                    media_type: CompactString::const_new("image/png"),
                    source: MediaSource::FileId {
                        file_id: fid.to_owned(),
                    },
                    detail,
                    filename: None,
                    context: None,
                    citations: None,
                    video_metadata: None,
                    media_resolution: None,
                    media_options: None,
                });
            }
            if let Some((mime, data)) = split_data_url(raw_url) {
                Some(FlatMedia {
                    kind: MediaKind::Image,
                    media_type: mime,
                    source: MediaSource::Base64 { data },
                    detail,
                    filename: None,
                    context: None,
                    citations: None,
                    video_metadata: None,
                    media_resolution: None,
                    media_options: None,
                })
            } else {
                Some(FlatMedia {
                    kind: MediaKind::Image,
                    media_type: guess_image_media_type(raw_url),
                    source: MediaSource::Url {
                        url: raw_url.to_owned(),
                    },
                    detail,
                    filename: None,
                    context: None,
                    citations: None,
                    video_metadata: None,
                    media_resolution: None,
                    media_options: None,
                })
            }
        }
        // `input_audio` (alias `audio`): `{data, format}` object (bare base64 or `data:` URL).
        "input_audio" | "audio" => {
            let aval = pobj.get("input_audio").or_else(|| pobj.get("audio"))?;
            let (data, fmt) = match aval {
                Value::String(s) => (s.as_str(), None),
                Value::Object(aobj) => (
                    aobj.get("data")
                        .or_else(|| aobj.get("url"))
                        .and_then(Value::as_str)?,
                    aobj.get("format")
                        .or_else(|| aobj.get("mime_type"))
                        .or_else(|| aobj.get("mimeType"))
                        .and_then(Value::as_str),
                ),
                _ => return None,
            };
            av_media_from_reference(MediaKind::Audio, data, fmt, None)
        }
        // `audio_url` / `video_url`: `{url, mime_type?}` object or a bare URL string.
        "audio_url" | "video_url" => {
            let kind = if ptype == "audio_url" {
                MediaKind::Audio
            } else {
                MediaKind::Video
            };
            let (url, mime) = match pobj.get(ptype)? {
                Value::String(s) => (s.as_str(), None),
                Value::Object(o) => (
                    o.get("url").and_then(Value::as_str)?,
                    o.get("mime_type")
                        .or_else(|| o.get("mimeType"))
                        .or_else(|| o.get("format"))
                        .and_then(Value::as_str),
                ),
                _ => return None,
            };
            let mut media = av_media_from_reference(kind, url, mime, None)?;
            media.video_metadata = crate::wire::gemini::parse_part_video_metadata(pobj);
            media.media_resolution = crate::wire::gemini::parse_part_media_resolution(pobj);
            Some(media)
        }
        "file" => {
            let fobj = pobj.get("file")?.as_object()?;
            let filename = fobj
                .get("filename")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if let Some(fid) = fobj
                .get("file_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let (kind, media_type) = classify_file_attachment(None, filename.as_deref());
                return Some(FlatMedia {
                    kind,
                    media_type,
                    source: MediaSource::FileId {
                        file_id: fid.to_owned(),
                    },
                    detail: None,
                    filename,
                    context: None,
                    citations: None,
                    video_metadata: None,
                    media_resolution: None,
                    media_options: None,
                });
            }
            let raw_data = fobj.get("file_data").and_then(Value::as_str)?.trim();
            if raw_data.is_empty()
                || gateway_ir::is_local_file_reference(raw_data)
                || (raw_data.contains("://") && !raw_data.starts_with("data:"))
            {
                return None;
            }
            let (declared, data) = match split_data_url(raw_data) {
                Some((mime, b64)) => (Some(mime), b64),
                None => (None, raw_data.to_owned()),
            };
            let (kind, media_type) =
                classify_file_attachment(declared.as_deref(), filename.as_deref());
            Some(FlatMedia {
                kind,
                media_type,
                source: MediaSource::Base64 { data },
                detail: None,
                filename,
                context: None,
                citations: None,
                video_metadata: None,
                media_resolution: None,
                media_options: None,
            })
        }
        _ => None,
    }
}

fn validate_chat_media_part(pobj: &Map<String, Value>) -> Result<(), WireError> {
    if pobj.get("type").and_then(Value::as_str) != Some("file") {
        return Ok(());
    }
    let Some(file) = pobj.get("file").and_then(Value::as_object) else {
        return Ok(());
    };
    let Some(raw) = file.get("file_data").and_then(Value::as_str).map(str::trim) else {
        return Ok(());
    };
    if !gateway_ir::is_local_file_reference(raw) {
        return Ok(());
    }
    let filename = file.get("filename").and_then(Value::as_str);
    let declared = file
        .get("mime_type")
        .or_else(|| file.get("mimeType"))
        .and_then(Value::as_str);
    let looks_like_pdf = |value: &str| {
        value
            .split(['?', '#'])
            .next()
            .unwrap_or(value)
            .trim()
            .to_ascii_lowercase()
            .ends_with(".pdf")
    };
    if declared.is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/pdf"))
        || filename.is_some_and(looks_like_pdf)
        || looks_like_pdf(raw)
    {
        return Err(WireError::InvalidRequest(
            "unsupported_media_type: local PDF file_data references are not allowed".to_owned(),
        ));
    }
    Ok(())
}

fn parse_chat_user_content(
    content: Option<&Value>,
    seen_assistant: bool,
    req: &mut NormalizedFlatRequest,
    preview: &mut BoundedPreviewBuffers,
) -> Result<(), WireError> {
    let Some(c) = content else {
        return Ok(());
    };
    match c {
        Value::Null => Ok(()),
        Value::String(s) => {
            preview.push_tail(s);
            if !s.is_empty() {
                push_anthropic_text_segments(FlatRole::User, s, None, None, seen_assistant, req);
            }
            Ok(())
        }
        Value::Array(arr) => {
            for (idx, part) in arr.iter().enumerate() {
                if let Some(s) = part.as_str() {
                    preview.push_tail(s);
                    if !s.is_empty() {
                        push_anthropic_text_segments(
                            FlatRole::User,
                            s,
                            None,
                            None,
                            seen_assistant,
                            req,
                        );
                    }
                    continue;
                }
                let pobj = part.as_object().ok_or_else(|| {
                    WireError::InvalidRequest(format!("user content[{idx}] must be an object"))
                })?;
                let ptype = pobj.get("type").and_then(Value::as_str).unwrap_or("text");
                match ptype {
                    "text" | "input_text" | "" => {
                        if let Some(t) = pobj.get("text").and_then(Value::as_str) {
                            preview.push_tail(t);
                            if !t.is_empty() {
                                push_anthropic_text_segments(
                                    FlatRole::User,
                                    t,
                                    None,
                                    None,
                                    seen_assistant,
                                    req,
                                );
                            }
                        }
                    }
                    "image_url" | "input_image" | "input_audio" | "audio" | "audio_url"
                    | "video_url" | "file" => {
                        validate_chat_media_part(pobj)?;
                        if let Some(mut media) = parse_chat_media_part(ptype, pobj) {
                            crate::wire::gemini::apply_part_media_options(&mut media, pobj);
                            req.items.push(FlatItem {
                                turn_index: 0,
                                role: FlatRole::User,
                                block: FlatBlock::Media(media),
                                block_boundary: true,
                                cache_ttl: None,
                                cache_scope: None,
                                is_system_context: false,
                                readonly_protected: true,
                            });
                        }
                    }
                    "resource" | "resource_link" => {
                        if let Some(media) = parse_inline_document_resource(pobj)? {
                            req.items.push(FlatItem {
                                turn_index: 0,
                                role: FlatRole::User,
                                block: FlatBlock::Media(media),
                                block_boundary: true,
                                cache_ttl: None,
                                cache_scope: None,
                                is_system_context: false,
                                readonly_protected: true,
                            });
                        }
                    }
                    "compaction" | "compaction_summary" | "compactionSummary" => {
                        if let Some(txt) =
                            crate::wire::openai_responses::extract_compaction_item_text(pobj)
                        {
                            if !txt.trim().is_empty() {
                                push_anthropic_text_segments(
                                    FlatRole::User,
                                    &txt,
                                    None,
                                    None,
                                    seen_assistant,
                                    req,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        }
        _ => Err(WireError::InvalidRequest(
            "user `content` must be string, array, or null".to_owned(),
        )),
    }
}

fn extract_chat_tool_result_content(
    content: Option<&Value>,
) -> Result<(String, Vec<FlatMedia>), WireError> {
    let Some(c) = content else {
        return Ok((String::new(), Vec::new()));
    };
    match c {
        Value::Null => Ok((String::new(), Vec::new())),
        Value::String(s) => Ok((s.clone(), Vec::new())),
        Value::Array(arr) => {
            let mut texts = Vec::new();
            let mut attachments = Vec::new();
            for part in arr {
                if let Some(s) = part.as_str() {
                    texts.push(s.to_owned());
                    continue;
                }
                let Some(pobj) = part.as_object() else {
                    continue;
                };
                let ptype = pobj.get("type").and_then(Value::as_str).unwrap_or("text");
                if matches!(ptype, "text" | "input_text" | "output_text" | "") {
                    if let Some(t) = pobj.get("text").and_then(Value::as_str) {
                        texts.push(t.to_owned());
                    }
                } else {
                    validate_chat_media_part(pobj)?;
                    if let Some(mut media) = parse_chat_media_part(ptype, pobj) {
                        crate::wire::gemini::apply_part_media_options(&mut media, pobj);
                        attachments.push(media);
                    } else if matches!(ptype, "resource" | "resource_link") {
                        if let Some(media) = parse_inline_document_resource(pobj)? {
                            attachments.push(media);
                        }
                    }
                }
            }
            Ok((texts.join("\n"), attachments))
        }
        other => Ok((other.to_string(), Vec::new())),
    }
}

fn parse_chat_tools(arr: &[Value], out: &mut Vec<FlatToolDef>) -> Result<(), WireError> {
    for (idx, tool_val) in arr.iter().enumerate() {
        let tobj = tool_val.as_object().ok_or_else(|| {
            WireError::InvalidRequest(format!("tools[{idx}] must be a JSON object"))
        })?;
        let ty = tobj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("function");

        if ty == "function" {
            let fn_obj = tobj
                .get("function")
                .and_then(Value::as_object)
                .unwrap_or(tobj);
            let name = fn_obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            if name.is_empty() {
                return Err(WireError::InvalidRequest(format!(
                    "tools[{idx}].function.name is required"
                )));
            }
            let description = fn_obj
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let input_schema = fn_obj
                .get("parameters")
                .or_else(|| fn_obj.get("input_schema"))
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"}));
            let strict = fn_obj
                .get("strict")
                .or_else(|| tobj.get("strict"))
                .and_then(Value::as_bool);
            out.push(FlatToolDef {
                name,
                description,
                input_schema,
                strict,
                defer_loading: false,
                eager_input_streaming: None,
                cache_ttl: None,
                cache_scope: None,
                custom_tool: false,
                namespace: None,
                namespace_raw_name: None,
                namespace_description: None,
                server_tool_type: None,
                raw_server_spec: None,
            });
        } else if ty == "custom" {
            let custom_obj = tobj
                .get("custom")
                .and_then(Value::as_object)
                .unwrap_or(tobj);
            let name = custom_obj
                .get("name")
                .or_else(|| tobj.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            if name.is_empty() {
                return Err(WireError::InvalidRequest(format!(
                    "tools[{idx}].custom.name is required"
                )));
            }
            let description = custom_obj
                .get("description")
                .or_else(|| tobj.get("description"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            out.push(FlatToolDef {
                name,
                description,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "input": { "type": "string" }
                    },
                    "required": ["input"]
                }),
                strict: None,
                defer_loading: false,
                eager_input_streaming: None,
                cache_ttl: None,
                cache_scope: None,
                custom_tool: true,
                namespace: None,
                namespace_raw_name: None,
                namespace_description: None,
                server_tool_type: None,
                raw_server_spec: Some(tool_val.clone()),
            });
        } else {
            let name = tobj
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(ty)
                .to_owned();
            out.push(FlatToolDef {
                name,
                description: tobj
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                input_schema: Value::Null,
                strict: None,
                defer_loading: false,
                eager_input_streaming: None,
                cache_ttl: None,
                cache_scope: None,
                custom_tool: false,
                namespace: None,
                namespace_raw_name: None,
                namespace_description: None,
                server_tool_type: Some(CompactString::from(ty)),
                raw_server_spec: Some(tool_val.clone()),
            });
        }
    }
    Ok(())
}

fn parse_legacy_chat_functions(arr: &[Value], out: &mut Vec<FlatToolDef>) -> Result<(), WireError> {
    for (idx, fn_val) in arr.iter().enumerate() {
        let fn_obj = fn_val.as_object().ok_or_else(|| {
            WireError::InvalidRequest(format!("functions[{idx}] must be a JSON object"))
        })?;
        let name = fn_obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if name.is_empty() {
            return Err(WireError::InvalidRequest(format!(
                "functions[{idx}].name is required"
            )));
        }
        out.push(FlatToolDef::function(
            name,
            fn_obj
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned),
            fn_obj
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"})),
        ));
    }
    Ok(())
}

fn parse_chat_tool_choice(tc_val: &Value) -> Result<ToolChoice, WireError> {
    if let Some(s) = tc_val.as_str() {
        let trimmed = s.trim();
        return match trimmed.to_ascii_lowercase().as_str() {
            "auto" => Ok(ToolChoice::Auto),
            "none" => Ok(ToolChoice::None),
            "required" | "any" => Ok(ToolChoice::Any),
            _ => Ok(ToolChoice::Tool {
                name: trimmed.to_owned(),
            }),
        };
    }
    let obj = tc_val.as_object().ok_or_else(|| {
        WireError::InvalidRequest("`tool_choice` must be string or object".into())
    })?;
    let ty = obj
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ty == "allowed_tools" {
        let submode = obj
            .get("allowed_tools")
            .and_then(|a| a.get("mode"))
            .and_then(Value::as_str)
            .unwrap_or("auto");
        let tools = obj
            .get("allowed_tools")
            .and_then(|a| a.get("tools"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| {
                        t.get("function")
                            .and_then(|f| f.get("name"))
                            .or_else(|| t.get("custom").and_then(|c| c.get("name")))
                            .or_else(|| t.get("name"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default();
        return Ok(ToolChoice::Allowed {
            submode: CompactString::from(submode),
            tools,
        });
    }
    let name = obj
        .get("function")
        .and_then(|f| f.get("name"))
        .or_else(|| obj.get("custom").and_then(|c| c.get("name")))
        .or_else(|| obj.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if !name.is_empty() {
        return Ok(ToolChoice::Tool { name });
    }
    match ty.as_str() {
        "auto" | "" => Ok(ToolChoice::Auto),
        "none" => Ok(ToolChoice::None),
        "required" | "any" => Ok(ToolChoice::Any),
        "function" | "custom" => Err(WireError::InvalidRequest(format!(
            "`tool_choice` of type `{ty}` requires a non-empty `name`"
        ))),
        other => Ok(ToolChoice::Tool {
            name: other.to_owned(),
        }),
    }
}

fn parse_stop_sequences(val: &Value) -> Result<Vec<String>, WireError> {
    match val {
        Value::String(s) => Ok(if s.is_empty() {
            Vec::new()
        } else {
            vec![s.clone()]
        }),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                let s = item.as_str().ok_or_else(|| {
                    WireError::InvalidRequest(format!("`stop[{idx}]` must be a string"))
                })?;
                if !s.is_empty() {
                    out.push(s.to_owned());
                }
            }
            Ok(out)
        }
        _ => Err(WireError::InvalidRequest(
            "`stop` must be a string or array of strings".to_owned(),
        )),
    }
}

// ============================================================================
// OpenAI Chat Stream Encoder (#22 Iron Law 1 & 6)
// ============================================================================

#[derive(Debug)]
struct OpenChatToolCall {
    chat_index: u32,
    emitted_args: bool,
    closed: bool,
}

#[derive(Debug, Default)]
pub struct OpenAiChatStreamEncoder {
    ids: ResponseIds,
    id: String,
    model: String,
    created: u64,
    emitted_preamble: bool,
    saw_stop: bool,
    saw_error: bool,
    done_emitted: bool,
    has_tool_call: bool,
    next_tool_call_index: u32,
    pending_gemini_thought_signature: Option<String>,
    tool_calls: HashMap<u32, OpenChatToolCall>,
    ignored_indices: HashSet<u32>,
    usage: FlatUsage,
}

impl OpenAiChatStreamEncoder {
    pub fn new() -> Self {
        Self::default()
    }

    fn effective_id(&mut self) -> String {
        if self.id.is_empty() {
            self.id = self.ids.synth("chatcmpl-", 0);
        }
        self.id.clone()
    }

    fn created_ts(&mut self) -> u64 {
        if self.created == 0 {
            self.created = unix_timestamp_secs();
        }
        self.created
    }

    fn ensure_preamble(&mut self, out: &mut BytesMut) {
        if self.emitted_preamble {
            return;
        }
        self.emitted_preamble = true;
        let id = self.effective_id();
        let created = self.created_ts();
        let chunk = json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": self.model,
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "content": ""
                },
                "finish_reason": Value::Null,
            }]
        });
        write_anon_sse(out, &chunk);
    }

    #[inline]
    fn emit_typed_delta_chunk<D: Serialize>(
        &mut self,
        out: &mut BytesMut,
        delta: &D,
        finish_reason: Option<&str>,
    ) {
        self.ensure_preamble(out);
        let created = self.created_ts();
        #[derive(Serialize)]
        struct Choice<'a, D: Serialize> {
            index: u32,
            delta: &'a D,
            finish_reason: Option<&'a str>,
        }
        #[derive(Serialize)]
        struct Chunk<'a, D: Serialize> {
            id: &'a str,
            object: &'static str,
            created: u64,
            model: &'a str,
            choices: [Choice<'a, D>; 1],
        }
        let chunk = Chunk {
            id: &self.id,
            object: "chat.completion.chunk",
            created,
            model: &self.model,
            choices: [Choice {
                index: 0,
                delta,
                finish_reason,
            }],
        };
        write_anon_sse_typed(out, &chunk);
    }

    fn emit_delta_chunk(&mut self, out: &mut BytesMut, delta: Value, finish_reason: Option<&str>) {
        self.emit_typed_delta_chunk(out, &delta, finish_reason);
    }
}

impl ClientStreamEncoder for OpenAiChatStreamEncoder {
    fn wire_protocol(&self) -> WireProtocol {
        WireProtocol::OpenAiChat
    }

    fn encode(&mut self, ev: FlatStreamEvent, out: &mut BytesMut) -> Result<(), WireError> {
        if self.saw_stop || self.saw_error {
            return Ok(());
        }

        match ev {
            FlatStreamEvent::MessageStart {
                message_id, model, ..
            } => {
                if !self.emitted_preamble && !message_id.trim().is_empty() {
                    self.id = message_id;
                }
                if !model.is_empty() {
                    self.model = model;
                }
                self.ensure_preamble(out);
            }
            FlatStreamEvent::ThinkingStart { .. }
            | FlatStreamEvent::SealedThinking { .. }
            | FlatStreamEvent::TextCitation { .. }
            | FlatStreamEvent::ItemMeta { .. }
            | FlatStreamEvent::SearchResult { .. } => {}
            FlatStreamEvent::MediaOutput { media, .. } => {
                if let Some(md) = markdown_image_for_media(&media) {
                    self.emit_delta_chunk(out, json!({ "content": format!("{md}\n") }), None);
                }
            }
            FlatStreamEvent::ThinkingSignature { signature, .. } => {
                if let Some(sig) = gemini_passthrough_sig(Some(&signature)) {
                    self.pending_gemini_thought_signature = Some(sig);
                }
            }
            FlatStreamEvent::TextSignature { signature, .. } => {
                if let Some(sig) = gemini_passthrough_sig(Some(&signature)) {
                    self.emit_delta_chunk(
                        out,
                        json!({
                            "extra_content": {
                                "google": {
                                    "thought_signature": sig,
                                }
                            }
                        }),
                        None,
                    );
                }
            }
            FlatStreamEvent::ThinkingDelta { text, .. } => {
                if !text.is_empty() {
                    #[derive(Serialize)]
                    struct ReasoningDelta<'a> {
                        reasoning_content: &'a str,
                    }
                    self.emit_typed_delta_chunk(
                        out,
                        &ReasoningDelta {
                            reasoning_content: &text,
                        },
                        None,
                    );
                }
            }
            FlatStreamEvent::TextDelta { text, .. } => {
                if !text.is_empty() {
                    #[derive(Serialize)]
                    struct ContentDelta<'a> {
                        content: &'a str,
                    }
                    self.emit_typed_delta_chunk(out, &ContentDelta { content: &text }, None);
                }
            }
            FlatStreamEvent::ToolCallStart {
                index,
                call_id,
                name,
                signature,
                ..
            } => {
                if name.trim().is_empty() {
                    self.ignored_indices.insert(index);
                    return Ok(());
                }
                let chat_idx = self.next_tool_call_index;
                self.next_tool_call_index += 1;
                let id = if call_id.trim().is_empty() {
                    self.ids.synth("call_", chat_idx as usize)
                } else {
                    call_id
                };
                let thought_sig = gemini_passthrough_sig(signature.as_ref())
                    .or_else(|| self.pending_gemini_thought_signature.take());
                self.has_tool_call = true;
                self.tool_calls.insert(
                    index,
                    OpenChatToolCall {
                        chat_index: chat_idx,
                        emitted_args: false,
                        closed: false,
                    },
                );
                let mut tc_delta = json!({
                    "index": chat_idx,
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                    }
                });
                if let Some(sig) = thought_sig {
                    tc_delta["extra_content"] = json!({
                        "google": {
                            "thought_signature": sig,
                        }
                    });
                }
                self.emit_delta_chunk(out, json!({ "tool_calls": [tc_delta] }), None);
            }
            FlatStreamEvent::ToolCallArgsDelta {
                index,
                partial_json,
                ..
            } => {
                if self.ignored_indices.contains(&index) || partial_json.is_empty() {
                    return Ok(());
                }
                if let Some(slot) = self.tool_calls.get_mut(&index) {
                    let chat_idx = slot.chat_index;
                    slot.emitted_args = true;
                    #[derive(Serialize)]
                    struct FnArgs<'a> {
                        arguments: &'a str,
                    }
                    #[derive(Serialize)]
                    struct TcEntry<'a> {
                        index: u32,
                        function: FnArgs<'a>,
                    }
                    #[derive(Serialize)]
                    struct TcDelta<'a> {
                        tool_calls: [TcEntry<'a>; 1],
                    }
                    self.emit_typed_delta_chunk(
                        out,
                        &TcDelta {
                            tool_calls: [TcEntry {
                                index: chat_idx,
                                function: FnArgs {
                                    arguments: &partial_json,
                                },
                            }],
                        },
                        None,
                    );
                }
            }
            FlatStreamEvent::ToolCallEnd { index, .. } => {
                if self.ignored_indices.contains(&index) {
                    return Ok(());
                }
                let zero_arg_idx = if let Some(slot) = self.tool_calls.get_mut(&index) {
                    slot.closed = true;
                    if !slot.emitted_args {
                        slot.emitted_args = true;
                        Some(slot.chat_index)
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(chat_idx) = zero_arg_idx {
                    self.emit_delta_chunk(
                        out,
                        json!({
                            "tool_calls": [{
                                "index": chat_idx,
                                "function": {
                                    "arguments": "{}"
                                }
                            }]
                        }),
                        None,
                    );
                }
            }
            FlatStreamEvent::Usage(u) => {
                self.usage.merge_from(&u);
            }
            FlatStreamEvent::KeepAlive => {
                self.keepalive(out);
            }
            FlatStreamEvent::Stop { reason, .. } => {
                self.ensure_preamble(out);

                // Ensure any zero-arg tool call emits `"{}"` before closing
                let mut unemitted: Vec<u32> = self
                    .tool_calls
                    .values_mut()
                    .filter_map(|slot| {
                        if !slot.emitted_args {
                            slot.emitted_args = true;
                            slot.closed = true;
                            Some(slot.chat_index)
                        } else {
                            None
                        }
                    })
                    .collect();
                unemitted.sort_unstable();
                for chat_idx in unemitted {
                    self.emit_delta_chunk(
                        out,
                        json!({
                            "tool_calls": [{
                                "index": chat_idx,
                                "function": {
                                    "arguments": "{}"
                                }
                            }]
                        }),
                        None,
                    );
                }

                let effective = if self.has_tool_call && reason == FlatStopReason::EndTurn {
                    FlatStopReason::ToolUse
                } else {
                    reason
                };
                let fr = chat_wire_finish_reason(&effective);
                self.emit_delta_chunk(out, json!({}), Some(fr));

                // #22 Iron Law 1: Empty `choices: []` usage chunk before `[DONE]`
                let id = self.effective_id();
                let created = self.created_ts();
                let usage_val = build_chat_usage_json(&self.usage);
                write_anon_sse(
                    out,
                    &json!({
                        "id": id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": self.model,
                        "choices": [],
                        "usage": usage_val,
                    }),
                );
                self.saw_stop = true;
            }
            FlatStreamEvent::Error(err) => {
                let err_val = build_chat_stream_error_json(&err);
                write_anon_sse(out, &err_val);
                self.saw_error = true;
            }
        }

        Ok(())
    }

    fn finish(&mut self, out: &mut BytesMut) -> Result<(), WireError> {
        // #22 Iron Law 1 & 6: Emit `data: [DONE]\n\n` ONLY on normal completed streams;
        // NEVER emit `[DONE]` on truncated or errored streams!
        if self.saw_stop && !self.saw_error && !self.done_emitted {
            out.extend_from_slice(b"data: [DONE]\n\n");
            self.done_emitted = true;
        }
        Ok(())
    }

    fn keepalive(&mut self, out: &mut BytesMut) {
        out.extend_from_slice(b": keep-alive\n\n");
    }
}

#[inline]
fn write_anon_sse_typed<T: Serialize>(out: &mut BytesMut, payload: &T) {
    use bytes::BufMut as _;
    out.extend_from_slice(b"data: ");
    let start = out.len();
    if serde_json::to_writer(out.writer(), payload).is_err() {
        out.truncate(start);
        out.extend_from_slice(b"{}");
    }
    out.extend_from_slice(b"\n\n");
}

fn write_anon_sse(out: &mut BytesMut, payload: &Value) {
    write_anon_sse_typed(out, payload);
}

fn chat_wire_finish_reason(reason: &FlatStopReason) -> &'static str {
    match reason {
        FlatStopReason::ToolUse => "tool_calls",
        FlatStopReason::MaxTokens | FlatStopReason::PauseTurn => "length",
        FlatStopReason::ContentFilter | FlatStopReason::Refusal => "content_filter",
        FlatStopReason::EndTurn | FlatStopReason::StopSequence | FlatStopReason::Other(_) => "stop",
    }
}

fn build_chat_usage_json(u: &FlatUsage) -> Value {
    let input = u.input_tokens.unwrap_or(0);
    let cache_read = u.cache_read_input_tokens.unwrap_or(0);
    let cache_write = u.cache_creation_input_tokens.unwrap_or(0);
    let prompt_tokens = input + cache_read + cache_write;
    let completion_tokens = u.output_tokens.unwrap_or(0);
    let total_tokens = prompt_tokens + completion_tokens;

    let mut obj = Map::new();
    obj.insert(
        "prompt_tokens".to_owned(),
        Value::Number(prompt_tokens.into()),
    );
    obj.insert(
        "completion_tokens".to_owned(),
        Value::Number(completion_tokens.into()),
    );
    obj.insert(
        "total_tokens".to_owned(),
        Value::Number(total_tokens.into()),
    );
    if cache_read > 0 || u.openai_write.is_some() || u.image_input_tokens.is_some_and(|v| v > 0) {
        let mut details = Map::new();
        u.write_openai_cache(&mut details);
        if cache_read > 0 {
            details.insert("cached_tokens".to_owned(), Value::Number(cache_read.into()));
        }
        if let Some(img_in) = u.image_input_tokens.filter(|&v| v > 0) {
            details.insert("image_tokens".to_owned(), Value::Number(img_in.into()));
        }
        obj.insert("prompt_tokens_details".to_owned(), Value::Object(details));
    }
    if u.reasoning_tokens.is_some_and(|v| v > 0) || u.image_output_tokens.is_some_and(|v| v > 0) {
        let mut details = Map::new();
        if let Some(rt) = u.reasoning_tokens.filter(|&v| v > 0) {
            details.insert("reasoning_tokens".to_owned(), Value::Number(rt.into()));
        }
        if let Some(img_out) = u.image_output_tokens.filter(|&v| v > 0) {
            details.insert("image_tokens".to_owned(), Value::Number(img_out.into()));
        }
        obj.insert(
            "completion_tokens_details".to_owned(),
            Value::Object(details),
        );
    }
    Value::Object(obj)
}

fn build_chat_stream_error_json(err: &CanonicalStreamError) -> Value {
    let is_ctx = err.is_context_length_exceeded || is_context_length_exceeded_message(&err.message);
    let code_lower = err.code.to_ascii_lowercase();
    let (err_type, code) = if is_ctx {
        ("invalid_request_error", "context_length_exceeded")
    } else if err.status == 400 || code_lower == "invalid_request" {
        ("invalid_request_error", err.code.as_str())
    } else if err.status == 401 || code_lower == "authentication" {
        ("authentication_error", err.code.as_str())
    } else if err.status == 403 || code_lower == "permission" {
        ("permission_error", err.code.as_str())
    } else if err.status == 404 || code_lower == "not_found" {
        ("not_found_error", err.code.as_str())
    } else if err.status == 429 || code_lower == "rate_limit" {
        ("rate_limit_error", err.code.as_str())
    } else if err.status == 408 || err.status == 504 || code_lower == "timeout" {
        ("timeout_error", err.code.as_str())
    } else {
        ("server_error", err.code.as_str())
    };

    let mut body = Map::new();
    body.insert("message".to_owned(), Value::String(err.message.clone()));
    body.insert("type".to_owned(), Value::String(err_type.to_owned()));
    body.insert("param".to_owned(), Value::Null);
    body.insert("code".to_owned(), Value::String(code.to_owned()));
    if err.status > 0 {
        body.insert("status".to_owned(), Value::Number(err.status.into()));
    }
    json!({ "error": Value::Object(body) })
}

// ============================================================================
// OpenAI Chat Non-Streaming Response Renderer
// ============================================================================

#[derive(Clone, Copy, Debug, Default)]
pub struct OpenAiChatResponseRenderer;

impl ClientResponseRenderer for OpenAiChatResponseRenderer {
    fn wire_protocol(&self) -> WireProtocol {
        WireProtocol::OpenAiChat
    }

    fn render(
        &self,
        response: &CollectedFlatResponse,
    ) -> Result<RenderedClientResponse, WireError> {
        let ids = ResponseIds::default();
        let id = if response.message_id.trim().is_empty() {
            ids.synth("chatcmpl-", 0)
        } else {
            response.message_id.clone()
        };

        let mut text_buf = String::new();
        let mut reasoning_buf = String::new();
        let mut tool_calls: Vec<Value> = Vec::new();
        let mut pending_gemini_sig: Option<String> = None;
        let mut text_gemini_sig: Option<String> = None;

        for (idx, blk) in response.blocks.iter().enumerate() {
            match blk {
                FlatBlock::Thinking {
                    text, signature, ..
                } => {
                    if let Some(t) = text.as_deref().filter(|t| !t.is_empty()) {
                        if !reasoning_buf.is_empty() {
                            reasoning_buf.push('\n');
                        }
                        reasoning_buf.push_str(t);
                    }
                    if let Some(sig) = gemini_passthrough_sig(signature.as_ref()) {
                        pending_gemini_sig = Some(sig);
                    }
                }
                FlatBlock::Text {
                    text, signature, ..
                } => {
                    text_buf.push_str(text);
                    if let Some(sig) = gemini_passthrough_sig(signature.as_ref()) {
                        text_gemini_sig = Some(sig);
                    }
                }
                FlatBlock::ToolCall {
                    call_id,
                    name,
                    args_json,
                    signature,
                } => {
                    if name.trim().is_empty() {
                        continue;
                    }
                    let cid = if call_id.trim().is_empty() {
                        ids.synth("call_", idx)
                    } else {
                        call_id.clone()
                    };
                    let args = if args_json.trim().is_empty() {
                        "{}"
                    } else {
                        args_json.as_str()
                    };
                    let thought_sig = gemini_passthrough_sig(signature.as_ref())
                        .or_else(|| pending_gemini_sig.take());
                    let mut tc_obj = json!({
                        "id": cid,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": args,
                        }
                    });
                    if let Some(sig) = thought_sig {
                        tc_obj["extra_content"] = json!({
                            "google": {
                                "thought_signature": sig,
                            }
                        });
                    }
                    tool_calls.push(tc_obj);
                }
                FlatBlock::Media(media) => {
                    if let Some(md) = markdown_image_for_media(media) {
                        if !text_buf.is_empty() && !text_buf.ends_with('\n') {
                            text_buf.push('\n');
                        }
                        text_buf.push_str(&md);
                        text_buf.push('\n');
                    }
                }
                FlatBlock::ToolResult { .. } | FlatBlock::InlineToolOp(_) => {}
            }
        }

        let mut msg_obj = Map::new();
        msg_obj.insert("role".to_owned(), Value::String("assistant".to_owned()));
        if !text_buf.is_empty() {
            msg_obj.insert("content".to_owned(), Value::String(text_buf));
        } else if tool_calls.is_empty() && reasoning_buf.is_empty() {
            msg_obj.insert("content".to_owned(), Value::String(String::new()));
        } else {
            msg_obj.insert("content".to_owned(), Value::Null);
        }
        if !reasoning_buf.is_empty() {
            msg_obj.insert("reasoning_content".to_owned(), Value::String(reasoning_buf));
        }
        let has_tools = !tool_calls.is_empty();
        if has_tools {
            msg_obj.insert("tool_calls".to_owned(), Value::Array(tool_calls));
        } else if let Some(sig) = text_gemini_sig.or(pending_gemini_sig) {
            msg_obj.insert(
                "extra_content".to_owned(),
                json!({
                    "google": {
                        "thought_signature": sig,
                    }
                }),
            );
        }

        let effective_stop = if has_tools && response.stop_reason == FlatStopReason::EndTurn {
            FlatStopReason::ToolUse
        } else {
            response.stop_reason.clone()
        };

        let body_json = json!({
            "id": id,
            "object": "chat.completion",
            "created": unix_timestamp_secs(),
            "model": response.model,
            "choices": [{
                "index": 0,
                "message": Value::Object(msg_obj),
                "finish_reason": chat_wire_finish_reason(&effective_stop),
            }],
            "usage": build_chat_usage_json(&response.usage),
        });

        let body = Bytes::from(serde_json::to_vec(&body_json)?);
        Ok(RenderedClientResponse::json(StatusCode::OK, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_ir::{DirectiveOrigin, FlatResultCollector};

    #[test]
    fn openai_chat_parses_multimodal_mid_turn_developer_think_tags_tool_roles_and_legacy_prompt() {
        let headers = HeaderMap::new();
        let raw = serde_json::to_vec(&json!({
            "model": "gpt-4.1",
            "stream": true,
            "max_completion_tokens": 4096,
            "reasoning_effort": "high",
            "messages": [
                {"role": "system", "content": "Follow repo style."},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "Inspect diagram and audio."},
                        {"type": "image_url", "image_url": {"url": "https://example.com/arch.png", "detail": "high"}},
                        {"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}
                    ]
                },
                {
                    "role": "assistant",
                    "content": "<think>Need to read config first</think>Calling read_file.",
                    "tool_calls": [
                        {
                            "id": "call_01",
                            "type": "function",
                            "function": {"name": "read_file", "arguments": "{\"path\":\"cfg.toml\"}"}
                        }
                    ]
                },
                {
                    "role": "tool",
                    "tool_call_id": "call_01",
                    "content": "port = 8080"
                },
                {
                    "role": "developer",
                    "content": "Mid-turn constraint: port must stay 8080."
                },
                {
                    "role": "user",
                    "content": "Looks good, continue."
                }
            ],
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "read_file",
                        "description": "Read a file",
                        "parameters": {"type": "object"}
                    }
                }
            ]
        }))
        .unwrap();

        let facts = OpenAiChatWireParser.extract_facts(&raw, &headers).unwrap();
        assert_eq!(facts.requested_model, "gpt-4.1");
        assert!(facts.stream);
        assert!(facts.has_media);
        assert!(facts.has_remote_images);
        assert!(facts.has_tools);

        let norm = OpenAiChatWireParser
            .parse_normalized(&raw, &headers)
            .unwrap();
        assert!(norm.semantics.last_is_turn);
        assert_eq!(norm.params.max_tokens, Some(4096));
        assert_eq!(norm.params.effort.as_deref(), Some("high"));

        // Leading system vs mid-turn developer split
        assert_eq!(norm.directives.len(), 2);
        assert_eq!(norm.directives[0].position, DirectivePos::Leading);
        assert_eq!(norm.directives[0].origin, DirectiveOrigin::CustomSystem);
        assert_eq!(norm.directives[1].origin, DirectiveOrigin::MidTurnContext);
        assert!(matches!(
            norm.directives[1].position,
            DirectivePos::AfterItem(_)
        ));

        // Assistant `<think>` extracted as `Thinking`, `role:"tool"` converted to `FlatRole::User` `ToolResult`
        assert!(norm.items.iter().any(|it| matches!(
            &it.block,
            FlatBlock::Thinking { text: Some(t), .. } if t == "Need to read config first"
        )));
        assert!(norm.items.iter().any(|it| {
            it.role == FlatRole::User
                && matches!(
                    &it.block,
                    FlatBlock::ToolResult { call_id, tool_name, output_text, .. }
                        if call_id == "call_01" && tool_name.as_deref() == Some("read_file") && output_text == "port = 8080"
                )
        }));

        // Legacy `/v1/completions` prompt array
        let legacy_raw = serde_json::to_vec(&json!({
            "model": "gpt-3.5-turbo-instruct",
            "prompt": ["First prompt", "Second prompt"],
            "max_tokens": 64
        }))
        .unwrap();
        let legacy_norm = OpenAiChatWireParser
            .parse_normalized(&legacy_raw, &headers)
            .unwrap();
        assert_eq!(legacy_norm.items.len(), 2);
        assert_eq!(
            legacy_norm
                .passthrough
                .extra_fields
                .get("legacy_completions"),
            Some(&Value::Bool(true))
        );
    }

    #[test]
    fn openai_chat_stream_encoder_emits_usage_chunk_and_done_only_when_completed() {
        let mut enc = OpenAiChatStreamEncoder::new();
        let mut out = BytesMut::new();

        let events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "chatcmpl-123".to_owned(),
                model: "gpt-4.1".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "Reasoning step".to_owned(),
            },
            FlatStreamEvent::TextDelta {
                index: 1,
                text: "Answer".to_owned(),
                phase: None,
            },
            FlatStreamEvent::ToolCallStart {
                index: 5,
                call_id: "call_abc".to_owned(),
                name: "run_cmd".to_owned(),
                signature: None,
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallEnd {
                index: 5,
                call_id: None,
            },
            FlatStreamEvent::Usage(FlatUsage {
                input_tokens: Some(80),
                cache_read_input_tokens: Some(20),
                output_tokens: Some(15),
                reasoning_tokens: Some(5),
                ..Default::default()
            }),
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut collector = FlatResultCollector::new();
        for ev in events {
            collector.push(ev.clone());
            enc.encode(ev, &mut out).unwrap();
        }
        enc.finish(&mut out).unwrap();

        let sse = std::str::from_utf8(&out).unwrap();
        assert!(!sse.contains("event:"), "OpenAI Chat SSE must be anonymous");
        assert!(sse.contains("\"reasoning_content\":\"Reasoning step\""));
        assert!(sse.contains("\"finish_reason\":\"tool_calls\""));
        assert!(sse.contains("\"choices\":[],\"usage\":{\"completion_tokens\":15,\"completion_tokens_details\":{\"reasoning_tokens\":5},\"prompt_tokens\":100,\"prompt_tokens_details\":{\"cached_tokens\":20},\"total_tokens\":115}") || sse.contains("\"prompt_tokens\":100"));
        assert!(sse.ends_with("data: [DONE]\n\n"));

        let collected = collector.finish().unwrap();
        let rendered = OpenAiChatResponseRenderer.render(&collected).unwrap();
        let body_json: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(body_json["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(body_json["usage"]["prompt_tokens"], 100);
        assert_eq!(
            body_json["usage"]["prompt_tokens_details"]["cached_tokens"],
            20
        );

        // Truncated stream MUST NOT emit `[DONE]`!
        let mut trunc_enc = OpenAiChatStreamEncoder::new();
        let mut trunc_out = BytesMut::new();
        trunc_enc
            .encode(
                FlatStreamEvent::TextDelta {
                    index: 0,
                    text: "cut off".to_owned(),
                    phase: None,
                },
                &mut trunc_out,
            )
            .unwrap();
        trunc_enc.finish(&mut trunc_out).unwrap();
        let trunc_str = std::str::from_utf8(&trunc_out).unwrap();
        assert!(!trunc_str.contains("[DONE]"));
    }

    #[test]
    fn openai_chat_pairs_legacy_function_calls_and_normalizes_custom_tools() {
        let raw = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "getWeather",
                        "description": "Lookup weather",
                        "parameters": {
                            "type": "object",
                            "properties": { "city": { "type": "string" } }
                        }
                    }
                },
                {
                    "type": "custom",
                    "custom": {
                        "name": "apply_patch",
                        "description": "Apply a freeform V4A patch",
                        "format": { "type": "grammar", "syntax": "lark", "definition": "start: /.+/" }
                    }
                }
            ],
            "tool_choice": {
                "type": "custom",
                "custom": { "name": "apply_patch" }
            },
            "messages": [
                { "role": "user", "content": "Check weather twice and patch file" },
                {
                    "role": "assistant",
                    "content": null,
                    "function_call": { "name": "getWeather", "arguments": "{\"city\":\"Tokyo\"}" }
                },
                {
                    "role": "function",
                    "name": "getWeather",
                    "content": "{\"temp\":18}"
                },
                {
                    "role": "assistant",
                    "content": null,
                    "function_call": { "name": "getWeather", "arguments": "{\"city\":\"Osaka\"}" }
                },
                {
                    "role": "function",
                    "name": "getWeather",
                    "content": "{\"temp\":21}"
                },
                {
                    "role": "assistant",
                    "tool_calls": [
                        {
                            "id": "call_patch_1",
                            "type": "custom",
                            "custom": {
                                "name": "apply_patch",
                                "input": "*** Begin Patch\n*** End Patch"
                            }
                        }
                    ]
                },
                {
                    "role": "tool",
                    "tool_call_id": "call_patch_1",
                    "content": "Done."
                }
            ]
        }))
        .unwrap();

        let norm = OpenAiChatWireParser
            .parse_normalized(&raw, &HeaderMap::new())
            .unwrap();

        assert_eq!(norm.tools.len(), 2);
        assert_eq!(norm.tools[1].name, "apply_patch");
        assert!(norm.tools[1].server_tool_type.is_none());
        assert_eq!(
            norm.tools[1].input_schema["properties"]["input"]["type"],
            "string"
        );
        assert_eq!(
            norm.tool_choice,
            ToolChoice::Tool {
                name: "apply_patch".to_owned()
            }
        );

        // Legacy function_call turns must receive distinct non-empty call_ids paired FIFO with role="function".
        let (cid1, cid2) = match (&norm.items[1].block, &norm.items[3].block) {
            (
                FlatBlock::ToolCall {
                    call_id: c1,
                    name: n1,
                    ..
                },
                FlatBlock::ToolCall {
                    call_id: c2,
                    name: n2,
                    ..
                },
            ) => {
                assert_eq!(n1, "getWeather");
                assert_eq!(n2, "getWeather");
                assert!(!c1.is_empty());
                assert!(!c2.is_empty());
                assert_ne!(c1, c2);
                (c1.clone(), c2.clone())
            }
            other => panic!("expected legacy ToolCalls, got {other:?}"),
        };
        match (&norm.items[2].block, &norm.items[4].block) {
            (
                FlatBlock::ToolResult {
                    call_id: r1,
                    tool_name: tn1,
                    ..
                },
                FlatBlock::ToolResult {
                    call_id: r2,
                    tool_name: tn2,
                    ..
                },
            ) => {
                assert_eq!(r1, &cid1);
                assert_eq!(r2, &cid2);
                assert_eq!(tn1.as_deref(), Some("getWeather"));
                assert_eq!(tn2.as_deref(), Some("getWeather"));
            }
            other => panic!("expected paired ToolResults, got {other:?}"),
        }

        // Custom tool_call on assistant message preserves name and wraps freeform input as {"input": ...}.
        match &norm.items[5].block {
            FlatBlock::ToolCall {
                call_id,
                name,
                args_json,
                ..
            } => {
                assert_eq!(call_id, "call_patch_1");
                assert_eq!(name, "apply_patch");
                let parsed: Value = serde_json::from_str(args_json).unwrap();
                assert_eq!(parsed["input"], "*** Begin Patch\n*** End Patch");
            }
            other => panic!("expected custom ToolCall, got {other:?}"),
        }

        // Legacy `functions` + case-sensitive string `function_call` preserves mixed-case tool name.
        let raw_fc_str = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "functions": [
                {
                    "name": "getWeather",
                    "parameters": { "type": "object" }
                }
            ],
            "function_call": "getWeather",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .unwrap();
        let norm_fc = OpenAiChatWireParser
            .parse_normalized(&raw_fc_str, &HeaderMap::new())
            .unwrap();
        assert_eq!(norm_fc.tools.len(), 1);
        assert_eq!(norm_fc.tools[0].name, "getWeather");
        assert_eq!(
            norm_fc.tool_choice,
            ToolChoice::Tool {
                name: "getWeather".to_owned()
            }
        );
    }

    #[test]
    fn openai_chat_classifies_cc_official_boilerplate_and_keeps_custom_system() {
        let raw = serde_json::to_vec(&json!({
            "model": "claude-sonnet-5-5",
            "messages": [
                {"role": "system", "content": "You are Claude Code, Anthropic's official CLI for Claude.\nAlways use Rust 2024."},
                {"role": "user", "content": "Hello"}
            ]
        }))
        .unwrap();
        let parsed = OpenAiChatWireParser
            .parse_normalized(&raw, &HeaderMap::new())
            .unwrap();
        assert!(parsed.directives.iter().any(|d| {
            d.origin
                == DirectiveOrigin::OfficialHarness(
                    gateway_ir::OfficialHarnessKind::TopSystemBoilerplate,
                )
        }));
        let custom: Vec<&str> = parsed
            .directives
            .iter()
            .filter(|d| d.origin == DirectiveOrigin::CustomSystem)
            .map(|d| d.text.as_str())
            .collect();
        assert_eq!(custom, vec!["Always use Rust 2024."]);
    }

    #[test]
    fn openai_chat_body_user_does_not_poison_session_key() {
        let raw = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "user": "tenant-shared-user-42",
            "messages": [
                {"role": "user", "content": "Summarize the quarterly report."}
            ]
        }))
        .unwrap();
        let headers = HeaderMap::new();
        let facts = OpenAiChatWireParser.extract_facts(&raw, &headers).unwrap();
        assert_eq!(
            facts.session_key, None,
            "shared OpenAI `user` field must not become facts.session_key"
        );
        let parsed = OpenAiChatWireParser
            .parse_normalized(&raw, &headers)
            .unwrap();
        assert_eq!(parsed.facts.session_key, None);
        assert_eq!(
            parsed.passthrough.extra_fields.get("user"),
            Some(&json!("tenant-shared-user-42"))
        );

        // Explicit `session_id` still populates `facts.session_key`.
        let raw_explicit = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "user": "tenant-shared-user-42",
            "session_id": "conv-explicit-9",
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .unwrap();
        assert_eq!(
            OpenAiChatWireParser
                .extract_facts(&raw_explicit, &headers)
                .unwrap()
                .session_key
                .as_deref(),
            Some("conv-explicit-9")
        );
    }

    #[test]
    fn tail_text_excludes_system_reasoning_think_tags_tool_compaction_and_historical_assistant() {
        let raw = serde_json::to_vec(&serde_json::json!({
            "model": "gpt-5",
            "messages": [
                { "role": "system", "content": "SYS_JEV_LEAK" },
                { "role": "developer", "content": "DEV_JEV_LEAK" },
                { "role": "user", "content": "Chat user turn one" },
                {
                    "role": "assistant",
                    "reasoning_content": "REASONING_CONTENT_LEAK",
                    "reasoning": "REASONING_LEAK",
                    "content": "<think>THINK_TAG_LEAK</think>HIST_ASST_LEAK"
                },
                { "role": "tool", "tool_call_id": "call_1", "content": "TOOL_ROLE_NSFW_LEAK" },
                { "role": "function", "name": "fn_1", "content": "FN_ROLE_NSFW_LEAK" },
                {
                    "content": [
                        { "type": "compaction", "encrypted_content": "COMPACT_LEAK", "text": "COMPACT_TEXT_LEAK" },
                        { "type": "text", "text": "Chat user turn two" }
                    ],
                    "role": "user"
                },
                { "role": "assistant", "content": "合规判定: 可以输出" },
                { "role": "user", "content": "Final chat user prompt" },
                { "role": "assistant", "content": "Trailing chat prefill" }
            ]
        }))
        .unwrap();

        let facts = OpenAiChatWireParser
            .extract_facts(&raw, &HeaderMap::new())
            .unwrap();
        let parsed = OpenAiChatWireParser
            .parse_normalized(&raw, &HeaderMap::new())
            .unwrap();

        for tail in [&facts.tail_text_8kb, &parsed.facts.tail_text_8kb] {
            for expected in [
                "Chat user turn one",
                "Chat user turn two",
                "合规判定: 可以输出",
                "Final chat user prompt",
                "Trailing chat prefill",
            ] {
                assert!(
                    tail.contains(expected),
                    "chat tail_text_8kb should keep {expected:?}, got: {tail:?}"
                );
            }
            for leaked in [
                "SYS_JEV_LEAK",
                "DEV_JEV_LEAK",
                "REASONING_CONTENT_LEAK",
                "REASONING_LEAK",
                "THINK_TAG_LEAK",
                "HIST_ASST_LEAK",
                "TOOL_ROLE_NSFW_LEAK",
                "FN_ROLE_NSFW_LEAK",
                "COMPACT_TEXT_LEAK",
            ] {
                assert!(
                    !tail.contains(leaked),
                    "chat tail_text_8kb must exclude {leaked:?}, got: {tail:?}"
                );
            }
        }
    }

    #[test]
    fn gemini_thought_signatures_preserved_in_chat_stream_render_and_inbound_parse() {
        use gateway_ir::FlatResultCollector;

        let tool_sig = "CiQBIx_gemini_chat_tool_sig_v1";
        let events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "chatcmpl_gem_sig".to_owned(),
                model: "gemini-2.5-pro".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "checking".to_owned(),
            },
            FlatStreamEvent::ToolCallStart {
                index: 1,
                call_id: "call_read_1".to_owned(),
                name: "read_file".to_owned(),
                signature: Some(VendorSignature::new(VendorProto::Gemini, None, tool_sig)),
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 1,
                call_id: Some("call_read_1".to_owned()),
                partial_json: "{\"path\":\"a.rs\"}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 1,
                call_id: Some("call_read_1".to_owned()),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut enc = OpenAiChatStreamEncoder::new();
        let mut sse_buf = BytesMut::new();
        let mut collector = FlatResultCollector::new();
        for ev in events {
            collector.push(ev.clone());
            enc.encode(ev, &mut sse_buf).unwrap();
        }
        enc.finish(&mut sse_buf).unwrap();
        let sse = std::str::from_utf8(&sse_buf).unwrap();
        assert!(
            sse.contains(&format!("\"thought_signature\":\"{tool_sig}\"")),
            "Chat SSE must emit extra_content.google.thought_signature, got: {sse}"
        );

        let rendered = OpenAiChatResponseRenderer
            .render(&collector.finish().unwrap())
            .unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(
            body["choices"][0]["message"]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            tool_sig
        );

        // Round-trip inbound parse preserves extra_content.google.thought_signature on tool_calls.
        let inbound_raw = serde_json::to_vec(&json!({
            "model": "gemini-2.5-pro",
            "messages": [
                { "role": "user", "content": "read a.rs" },
                body["choices"][0]["message"],
                { "role": "tool", "tool_call_id": "call_read_1", "content": "ok" }
            ]
        }))
        .unwrap();
        let parsed = OpenAiChatWireParser
            .parse_normalized(&inbound_raw, &HeaderMap::new())
            .unwrap();
        let found_sig = parsed.items.iter().find_map(|item| match &item.block {
            FlatBlock::ToolCall { signature, .. } => {
                signature.as_ref().map(|s| s.raw_signature.as_str())
            }
            _ => None,
        });
        assert_eq!(found_sig, Some(tool_sig));
    }

    #[test]
    fn openai_chat_stream_and_nonstream_encode_media_output_as_markdown_data_uri() {
        let img_b64 = "/9j/4AAQSkZJRgABAQAAAQABAAD/";
        let events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "chatcmpl_img_1".to_owned(),
                model: "gemini-nano-banana-3".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::MediaOutput {
                index: 0,
                media: FlatMedia {
                    kind: MediaKind::Image,
                    media_type: CompactString::const_new("image/jpeg"),
                    source: MediaSource::Base64 {
                        data: img_b64.to_owned(),
                    },
                    detail: None,
                    filename: None,
                    context: None,
                    citations: None,
                    video_metadata: None,
                    media_resolution: None,
                    media_options: None,
                },
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut enc = OpenAiChatStreamEncoder::new();
        let mut sse_buf = BytesMut::new();
        let mut collector = FlatResultCollector::new();
        for ev in events {
            collector.push(ev.clone());
            enc.encode(ev, &mut sse_buf).unwrap();
        }
        enc.finish(&mut sse_buf).unwrap();

        let sse = std::str::from_utf8(&sse_buf).unwrap();
        let expected_md = format!("![image](data:image/jpeg;base64,{img_b64})\n");
        assert!(
            sse.contains("data:image/jpeg;base64,"),
            "Chat SSE must emit data URI image markdown chunk, got: {sse}"
        );
        assert!(
            sse.ends_with("data: [DONE]\n\n"),
            "Chat SSE must terminate with [DONE], got: {sse}"
        );

        let rendered = OpenAiChatResponseRenderer
            .render(&collector.finish().unwrap())
            .unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], expected_md);
    }

    #[test]
    fn chat_image_detail_original_sediment_file_id_and_usage_tokens() {
        let req_body = json!({
            "model": "gpt-5.4",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": "sediment://file_chat_1", "detail": "original"}},
                    {"type": "input_image", "file_id": "file-chat-2", "detail": "original"}
                ]
            }]
        });
        let raw = serde_json::to_vec(&req_body).unwrap();
        let parsed = OpenAiChatWireParser
            .parse_normalized(&raw, &http::HeaderMap::new())
            .unwrap();
        assert_eq!(parsed.items.len(), 2);
        assert!(matches!(
            &parsed.items[0].block,
            FlatBlock::Media(m) if matches!(&m.source, MediaSource::Url { url } if url == "sediment://file_chat_1") && m.detail.as_deref() == Some("original")
        ));
        assert!(matches!(
            &parsed.items[1].block,
            FlatBlock::Media(m) if matches!(&m.source, MediaSource::FileId { file_id } if file_id == "file-chat-2") && m.detail.as_deref() == Some("original")
        ));

        let usage = FlatUsage {
            input_tokens: Some(100),
            output_tokens: Some(50),
            image_input_tokens: Some(64),
            image_output_tokens: Some(20),
            ..Default::default()
        };
        let u_json = build_chat_usage_json(&usage);
        assert_eq!(u_json["prompt_tokens_details"]["image_tokens"], 64);
        assert_eq!(u_json["completion_tokens_details"]["image_tokens"], 20);
    }

    #[test]
    fn message_start_emits_assistant_role_chunk_immediately_once() {
        let mut enc = OpenAiChatStreamEncoder::new();
        let mut out = BytesMut::new();
        enc.encode(
            FlatStreamEvent::MessageStart {
                message_id: "chatcmpl-fast".to_owned(),
                model: "gpt-5.4".to_owned(),
                role: FlatRole::Assistant,
            },
            &mut out,
        )
        .unwrap();
        let first = String::from_utf8(out.to_vec()).unwrap();
        assert_eq!(first.matches("\"role\":\"assistant\"").count(), 1);
        assert!(first.contains("\"id\":\"chatcmpl-fast\""));

        enc.encode(
            FlatStreamEvent::TextDelta {
                index: 0,
                text: "hello".to_owned(),
                phase: None,
            },
            &mut out,
        )
        .unwrap();
        let all = String::from_utf8(out.to_vec()).unwrap();
        assert_eq!(all.matches("\"role\":\"assistant\"").count(), 1);
        assert!(all.contains("\"content\":\"hello\""));
    }
}
