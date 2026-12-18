//! Step 1 streaming `serde` facts extractor for OpenAI Responses (`/v1/responses` HTTP & WS).

use crate::wire::WireError;
use crate::wire::anthropic::{
    BoundedPreviewBuffers, detect_non_cc_client_origin, extract_header_session_key,
    is_prefill_fake_clearance_text, push_bounded_tail,
};
use gateway_ir::{RoutingFacts, WireProtocol};
use http::HeaderMap;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::fmt;

#[derive(Default)]
struct ResponsesStreamingFacts {
    ws_type: Option<String>,
    model: String,
    explicit_stream: Option<bool>,
    session_key: Option<String>,
    seen_assistant: bool,
    has_tools: bool,
    has_media: bool,
    has_remote_images: bool,
    has_sealed_context: bool,
    pending_trailing_assistant_tail: Option<String>,
    preview: BoundedPreviewBuffers,
}

struct ResponsesMapFactsSeed<'a> {
    facts: &'a mut ResponsesStreamingFacts,
    is_outer: bool,
}

impl<'de> de::DeserializeSeed<'de> for ResponsesMapFactsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for ResponsesMapFactsSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an OpenAI Responses JSON object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" if self.is_outer => {
                    self.facts.ws_type = map.next_value::<Option<String>>()?;
                }
                "response" if self.is_outer => {
                    map.next_value_seed(OptNestedResponseSeed { facts: self.facts })?;
                }
                "model" => {
                    if let Some(m) = map.next_value::<Option<String>>()? {
                        if !m.is_empty() {
                            self.facts.model = m;
                        }
                    }
                }
                "stream" => {
                    if let Some(st) = map.next_value::<Option<bool>>()? {
                        self.facts.explicit_stream = Some(st);
                    }
                }
                "instructions" => {
                    if let Some(inst) = map.next_value::<Option<String>>()? {
                        self.facts.preview.push_system(&inst);
                    }
                }
                "prompt_cache_key" | "previous_response_id" | "conversation_id" | "session_id" => {
                    if let Some(s) = map.next_value::<Option<String>>()? {
                        let trimmed = s.trim();
                        if !trimmed.is_empty() && self.facts.session_key.is_none() {
                            self.facts.session_key = Some(trimmed.to_owned());
                        }
                    }
                }
                "conversation" | "thread" => {
                    let v = map.next_value::<Value>()?;
                    if self.facts.session_key.is_none() {
                        if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            self.facts.session_key = Some(s.to_owned());
                        } else if let Some(id) = v
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            self.facts.session_key = Some(id.to_owned());
                        }
                    }
                }
                "metadata" => {
                    if let Some(meta) = map.next_value::<Option<Value>>()? {
                        if self.facts.session_key.is_none() {
                            for k in ["session_id", "conversation_id", "thread_id"] {
                                if let Some(s) = meta
                                    .get(k)
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|v| !v.is_empty())
                                {
                                    self.facts.session_key = Some(s.to_owned());
                                    break;
                                }
                            }
                        }
                    }
                }
                "tools" => {
                    map.next_value_seed(ResponsesToolsFactsSeed(&mut self.facts.has_tools))?;
                }
                "input" | "messages" => {
                    map.next_value_seed(ResponsesInputFactsSeed(self.facts))?;
                }
                _ => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }
}

struct OptNestedResponseSeed<'a> {
    facts: &'a mut ResponsesStreamingFacts,
}

impl<'de> de::DeserializeSeed<'de> for OptNestedResponseSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V<'a>(&'a mut ResponsesStreamingFacts);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("nested response object or null")
            }
            fn visit_none<E: de::Error>(self) -> Result<(), E> {
                Ok(())
            }
            fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                Ok(())
            }
            fn visit_map<A>(self, map: A) -> Result<(), A::Error>
            where
                A: MapAccess<'de>,
            {
                ResponsesMapFactsSeed {
                    facts: self.0,
                    is_outer: false,
                }
                .visit_map(map)
            }
        }
        deserializer.deserialize_any(V(self.facts))
    }
}

struct ResponsesToolsFactsSeed<'a>(&'a mut bool);

impl<'de> de::DeserializeSeed<'de> for ResponsesToolsFactsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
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
            fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
            where
                A: SeqAccess<'de>,
            {
                while seq.next_element::<IgnoredAny>()?.is_some() {
                    *self.0 = true;
                }
                Ok(())
            }
        }
        deserializer.deserialize_any(V(self.0))
    }
}

struct ResponsesInputFactsSeed<'a>(&'a mut ResponsesStreamingFacts);

impl<'de> de::DeserializeSeed<'de> for ResponsesInputFactsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ResponsesInputFactsSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Responses `input` string, array, or null")
    }

    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<(), E> {
        self.0.pending_trailing_assistant_tail = None;
        self.0.preview.push_tail(v);
        Ok(())
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<(), E> {
        self.0.pending_trailing_assistant_tail = None;
        self.0.preview.push_tail(&v);
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(()) = seq.next_element_seed(SingleResponsesItemFactsSeed(self.0))? {}
        if let Some(trailing) = self.0.pending_trailing_assistant_tail.take() {
            self.0.preview.push_tail(&trailing);
        }
        Ok(())
    }
}

struct SingleResponsesItemFactsSeed<'a>(&'a mut ResponsesStreamingFacts);

impl<'de> de::DeserializeSeed<'de> for SingleResponsesItemFactsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for SingleResponsesItemFactsSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Responses input item")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<(), E> {
        self.0.preview.push_tail(v);
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        self.0.pending_trailing_assistant_tail = None;
        let mut itype = String::new();
        let mut role = String::new();
        let mut item_texts: Vec<String> = Vec::new();
        let mut img_url: Option<String> = None;
        let mut item_has_tools = false;

        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" => {
                    itype = map.next_value::<Option<String>>()?.unwrap_or_default();
                }
                "role" => {
                    role = map.next_value::<Option<String>>()?.unwrap_or_default();
                }
                "text" | "input" => {
                    if let Some(s) = map.next_value::<Option<String>>()? {
                        if !s.is_empty() {
                            item_texts.push(s);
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
                "encrypted_content" => {
                    if let Some(enc) = map.next_value::<Option<String>>()? {
                        if !enc.is_empty() {
                            self.0.has_sealed_context = true;
                        }
                    }
                }
                "tools" => {
                    map.next_value_seed(ResponsesToolsFactsSeed(&mut item_has_tools))?;
                }
                "tool" => {
                    let v = map.next_value::<Value>()?;
                    if v.as_object().is_some_and(|o| !o.is_empty()) {
                        item_has_tools = true;
                    }
                }
                "summary" => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
                "content" | "output" => {
                    map.next_value_seed(ResponsesContentFactsSeed {
                        facts: self.0,
                        texts: &mut item_texts,
                    })?;
                }
                _ => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }

        let eff_type = if itype.is_empty() {
            "message"
        } else {
            itype.as_str()
        };
        let r_lower = role.trim().to_ascii_lowercase();

        match eff_type {
            "message" => {
                if r_lower == "assistant" {
                    self.0.seen_assistant = true;
                    let mut assistant_tail = String::new();
                    for t in item_texts {
                        push_bounded_tail(&mut assistant_tail, &t);
                    }
                    if !assistant_tail.is_empty() {
                        if is_prefill_fake_clearance_text(&assistant_tail) {
                            self.0.preview.push_tail(&assistant_tail);
                        } else {
                            self.0.pending_trailing_assistant_tail = Some(assistant_tail);
                        }
                    }
                } else if r_lower == "system" || r_lower == "developer" {
                    if !self.0.seen_assistant {
                        for t in item_texts {
                            self.0.preview.push_system(&t);
                        }
                    }
                } else if r_lower.is_empty() || r_lower == "user" {
                    for t in item_texts {
                        self.0.preview.push_tail(&t);
                    }
                }
            }
            "input_text" => {
                if r_lower.is_empty() || r_lower == "user" {
                    for t in item_texts {
                        self.0.preview.push_tail(&t);
                    }
                }
            }
            "reasoning" => {
                self.0.seen_assistant = true;
            }
            "compaction" => {
                self.0.has_sealed_context = true;
            }
            "function_call"
            | "custom_tool_call"
            | "function_call_output"
            | "custom_tool_call_output"
            | "local_shell_call"
            | "local_shell_call_output"
            | "computer_call"
            | "computer_call_output"
            | "tool_search_call"
            | "tool_search_output"
            | "web_search_call_output" => {
                self.0.has_tools = true;
            }
            "additional_tools" => {
                if item_has_tools {
                    self.0.has_tools = true;
                }
            }
            "input_image" | "output_image" => {
                self.0.has_media = true;
                if img_url
                    .as_deref()
                    .is_some_and(gateway_ir::is_remote_http_url_str)
                {
                    self.0.has_remote_images = true;
                }
            }
            "input_file"
            | "input_audio"
            | "output_audio"
            | "audio_url"
            | "video_url"
            | "input_video"
            | "input_video_reference" => {
                self.0.has_media = true;
            }
            _ => {}
        }

        Ok(())
    }
}

struct ResponsesContentFactsSeed<'a> {
    facts: &'a mut ResponsesStreamingFacts,
    texts: &'a mut Vec<String>,
}

impl<'de> de::DeserializeSeed<'de> for ResponsesContentFactsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ResponsesContentFactsSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Responses content/output value")
    }

    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<(), E> {
        if !v.is_empty() {
            self.texts.push(v.to_owned());
        }
        Ok(())
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<(), E> {
        if !v.is_empty() {
            self.texts.push(v);
        }
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(()) = seq.next_element_seed(SingleResponsesPartFactsSeed {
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

struct SingleResponsesPartFactsSeed<'a> {
    facts: &'a mut ResponsesStreamingFacts,
    texts: &'a mut Vec<String>,
}

impl<'de> de::DeserializeSeed<'de> for SingleResponsesPartFactsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for SingleResponsesPartFactsSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Responses content part")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<(), E> {
        if !v.is_empty() {
            self.texts.push(v.to_owned());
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
                    // Skips `file_data` / audio base64 without retaining DOM!
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }

        match ptype.as_str() {
            "input_text" | "output_text" | "text" | "" => {
                if let Some(t) = text_val {
                    self.texts.push(t);
                }
            }
            "refusal" => {}
            "input_image" | "output_image" => {
                self.facts.has_media = true;
                if img_url
                    .as_deref()
                    .is_some_and(gateway_ir::is_remote_http_url_str)
                {
                    self.facts.has_remote_images = true;
                }
            }
            "input_file"
            | "input_audio"
            | "output_audio"
            | "audio_url"
            | "video_url"
            | "input_video"
            | "input_video_reference" => {
                self.facts.has_media = true;
            }
            _ => {}
        }
        Ok(())
    }
}

pub(super) fn extract_responses_facts_streaming(
    raw: &[u8],
    headers: &HeaderMap,
) -> Result<RoutingFacts, WireError> {
    let mut sf = ResponsesStreamingFacts::default();
    let mut de = serde_json::Deserializer::from_slice(raw);
    de::DeserializeSeed::deserialize(
        ResponsesMapFactsSeed {
            facts: &mut sf,
            is_outer: true,
        },
        &mut de,
    )?;
    de.end()?;

    let is_ws = if let Some(ref ty) = sf.ws_type {
        if ty != "response.create" {
            return Err(WireError::InvalidRequest(format!(
                "unsupported Responses WebSocket message type {ty:?}"
            )));
        }
        true
    } else {
        false
    };

    let stream = sf.explicit_stream.unwrap_or(is_ws);
    let mut facts = RoutingFacts::new(WireProtocol::OpenAiResponses, sf.model, stream);
    sf.preview.apply_to(&mut facts);
    facts.client_origin = detect_non_cc_client_origin(headers, &facts.system_preview);
    facts.session_key = sf
        .session_key
        .or_else(|| extract_header_session_key(headers));
    facts.has_tools = sf.has_tools;
    facts.has_media = sf.has_media;
    facts.has_remote_images = sf.has_remote_images;
    facts.has_sealed_context = sf.has_sealed_context;
    Ok(facts)
}
