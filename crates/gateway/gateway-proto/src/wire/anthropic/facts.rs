//! Step 1 streaming facts extraction & origin/session resolution for Anthropic `/v1/messages`.
//!
//! Performs zero-full-history-allocation `serde` deserialization to populate bounded `RoutingFacts`
//! before Step 2 full normalization (`parse_anthropic_full`).

use super::{
    BoundedPreviewBuffers, detect_non_cc_client_origin, extract_header_session_key,
    is_agy_cli_identity_text, is_prefill_fake_clearance_text, push_bounded_tail,
};
use crate::inbound::{
    OfficialCcDetailedVerdict, OfficialCcTier, OfficialCcVerifyOptions,
    parse_strict_official_user_id, verify_official_claude_code_detailed,
};
use crate::wire::WireError;
use compact_str::CompactString;
use gateway_ir::{ClientOrigin, OfficialCcOriginTier, RoutingFacts, WireProtocol};
use http::HeaderMap;
use regex::Regex;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};
use std::fmt;
use std::sync::LazyLock;

static CLAUDE_CLI_UA_VER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^claude-cli/(\d+\.\d+\.\d+)\b").unwrap());

pub(super) fn is_count_tokens_header(headers: &HeaderMap) -> bool {
    headers
        .get("x-kin-endpoint")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| {
            let t = s.trim();
            t.eq_ignore_ascii_case("count_tokens")
                || t.eq_ignore_ascii_case("messages/count_tokens")
                || t.ends_with("/count_tokens")
        })
}

// --- Zero-full-history-allocation Step 1 streaming visitor ---

#[derive(Default)]
struct AnthropicStreamingFacts {
    model: String,
    stream: bool,
    max_tokens: Option<u64>,
    metadata: Option<Value>,
    system: Option<Value>,
    tool_choice: Option<Value>,
    light_tools: Vec<Value>,
    first_messages: Vec<Value>,
    total_messages: usize,
    saw_transcript_marker: bool,
    has_tools: bool,
    has_media: bool,
    has_remote_images: bool,
    has_sealed_context: bool,
    pending_trailing_assistant_tail: Option<String>,
    preview: BoundedPreviewBuffers,
}

struct LightToolsSeqVisitor<'a> {
    out: &'a mut Vec<Value>,
    has_tools: &'a mut bool,
}

impl<'de> Visitor<'de> for LightToolsSeqVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON array of tool definitions")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(light) = seq.next_element::<LightToolStub>()? {
            *self.has_tools = true;
            let mut m = Map::new();
            if let Some(ty) = light.tool_type {
                m.insert("type".to_owned(), Value::String(ty));
            }
            if let Some(name) = light.name {
                m.insert("name".to_owned(), Value::String(name));
            }
            if light.has_input_schema {
                m.insert("input_schema".to_owned(), json!({"type": "object"}));
            }
            if let Some(fn_stub) = light.function {
                let mut fm = Map::new();
                if let Some(n) = fn_stub.name {
                    fm.insert("name".to_owned(), Value::String(n));
                }
                if fn_stub.has_parameters {
                    fm.insert("parameters".to_owned(), json!({"type": "object"}));
                }
                if fn_stub.has_description {
                    fm.insert("description".to_owned(), Value::String("d".to_owned()));
                }
                m.insert("function".to_owned(), Value::Object(fm));
            }
            self.out.push(Value::Object(m));
        }
        Ok(())
    }
}

#[derive(Default)]
struct LightFnStub {
    name: Option<String>,
    has_parameters: bool,
    has_description: bool,
}

impl<'de> serde::Deserialize<'de> for LightFnStub {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LightFnStub;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a function tool object")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut out = LightFnStub::default();
                while let Some(k) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match k.as_ref() {
                        "name" => out.name = map.next_value::<Option<String>>()?,
                        "parameters" => {
                            let v = map.next_value::<Option<IgnoredAny>>()?;
                            out.has_parameters = v.is_some();
                        }
                        "description" => {
                            let v = map.next_value::<Option<String>>()?;
                            out.has_description = v.is_some_and(|s| !s.is_empty());
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LightToolStub {
    tool_type: Option<String>,
    name: Option<String>,
    has_input_schema: bool,
    function: Option<LightFnStub>,
}

impl<'de> serde::Deserialize<'de> for LightToolStub {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LightToolStub;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a tool object")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut out = LightToolStub::default();
                while let Some(k) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match k.as_ref() {
                        "type" => out.tool_type = map.next_value::<Option<String>>()?,
                        "name" => out.name = map.next_value::<Option<String>>()?,
                        "input_schema" => {
                            let v = map.next_value::<Option<IgnoredAny>>()?;
                            out.has_input_schema = v.is_some();
                        }
                        "function" => out.function = map.next_value::<Option<LightFnStub>>()?,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_map(V)
    }
}

struct MessagesFactsSeqVisitor<'a> {
    facts: &'a mut AnthropicStreamingFacts,
}

impl<'de> Visitor<'de> for MessagesFactsSeqVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("messages array")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut kept_users = 0usize;
        while let Some(()) = seq.next_element_seed(SingleMessageFactsSeed {
            facts: self.facts,
            kept_users: &mut kept_users,
        })? {}
        if let Some(trailing_prefill) = self.facts.pending_trailing_assistant_tail.take() {
            self.facts.preview.push_tail(&trailing_prefill);
        }
        Ok(())
    }
}

struct SingleMessageFactsSeed<'a> {
    facts: &'a mut AnthropicStreamingFacts,
    kept_users: &'a mut usize,
}

impl<'de> de::DeserializeSeed<'de> for SingleMessageFactsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for SingleMessageFactsSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an Anthropic message object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        self.facts.pending_trailing_assistant_tail = None;
        self.facts.total_messages += 1;
        let capture_for_fp3 = *self.kept_users < 2;
        let mut role = String::new();
        let mut captured_texts: Vec<String> = Vec::new();
        let mut content_was_string = false;
        let mut msg_tail = String::new();

        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "role" => {
                    role = map.next_value::<Option<String>>()?.unwrap_or_default();
                }
                "content" => {
                    map.next_value_seed(MessageContentFactsSeed {
                        facts: self.facts,
                        capture_texts: capture_for_fp3,
                        captured_texts: &mut captured_texts,
                        content_was_string: &mut content_was_string,
                        tail_buf: Some(&mut msg_tail),
                    })?;
                }
                _ => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }

        if role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer") {
            if self.facts.total_messages <= 2 {
                for t in &captured_texts {
                    self.facts.preview.push_system(t);
                }
            }
        } else if role.eq_ignore_ascii_case("assistant") {
            if !msg_tail.is_empty() {
                if is_prefill_fake_clearance_text(&msg_tail) {
                    self.facts.preview.push_tail(&msg_tail);
                } else {
                    self.facts.pending_trailing_assistant_tail = Some(msg_tail);
                }
            }
        } else if role.eq_ignore_ascii_case("user") {
            if !msg_tail.is_empty() {
                self.facts.preview.push_tail(&msg_tail);
            }
            if capture_for_fp3 {
                *self.kept_users += 1;
                let content_val = if content_was_string && captured_texts.len() <= 1 {
                    Value::String(captured_texts.into_iter().next().unwrap_or_default())
                } else {
                    Value::Array(
                        captured_texts
                            .into_iter()
                            .map(|t| json!({"type": "text", "text": t}))
                            .collect(),
                    )
                };
                self.facts
                    .first_messages
                    .push(json!({"role": "user", "content": content_val}));
            }
        }

        Ok(())
    }
}

struct MessageContentFactsSeed<'a> {
    facts: &'a mut AnthropicStreamingFacts,
    capture_texts: bool,
    captured_texts: &'a mut Vec<String>,
    content_was_string: &'a mut bool,
    tail_buf: Option<&'a mut String>,
}

impl<'de> de::DeserializeSeed<'de> for MessageContentFactsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for MessageContentFactsSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("message content string, array, or null")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        *self.content_was_string = true;
        if let Some(tail) = self.tail_buf {
            if v.contains("<transcript>") {
                self.facts.saw_transcript_marker = true;
            }
            push_bounded_tail(tail, v);
        }
        if self.capture_texts {
            self.captured_texts.push(v.to_owned());
        }
        Ok(())
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
        *self.content_was_string = true;
        if let Some(tail) = self.tail_buf {
            if v.contains("<transcript>") {
                self.facts.saw_transcript_marker = true;
            }
            push_bounded_tail(tail, &v);
        }
        if self.capture_texts {
            self.captured_texts.push(v);
        }
        Ok(())
    }

    fn visit_seq<A>(mut self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(()) = seq.next_element_seed(BlockFactsSeed {
            facts: self.facts,
            capture_texts: self.capture_texts,
            captured_texts: self.captured_texts,
            tail_buf: self.tail_buf.as_deref_mut(),
        })? {}
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct BlockFactsSeed<'a> {
    facts: &'a mut AnthropicStreamingFacts,
    capture_texts: bool,
    captured_texts: &'a mut Vec<String>,
    tail_buf: Option<&'a mut String>,
}

impl<'de> de::DeserializeSeed<'de> for BlockFactsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for BlockFactsSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a content block object or string")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        if let Some(tail) = self.tail_buf {
            if v.contains("<transcript>") {
                self.facts.saw_transcript_marker = true;
            }
            push_bounded_tail(tail, v);
        }
        if self.capture_texts {
            self.captured_texts.push(v.to_owned());
        }
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut btype = String::new();
        let mut block_text: Option<String> = None;
        let mut source_url: Option<String> = None;
        let retain_text = self.capture_texts || self.tail_buf.is_some();

        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" => {
                    btype = map.next_value::<Option<String>>()?.unwrap_or_default();
                }
                "text" => {
                    if retain_text {
                        if let Some(s) = map.next_value::<Option<String>>()? {
                            block_text = Some(s);
                        }
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                "source" => {
                    let src = map.next_value::<Option<LightMediaSourceStub>>()?;
                    if let Some(st) = src {
                        source_url = st.url;
                    }
                }
                "content" => {
                    // Nested `tool_result.content`: stream without retaining DOM and NEVER push into `tail_text_8kb`.
                    let mut dummy_texts = Vec::new();
                    let mut dummy_str = false;
                    map.next_value_seed(MessageContentFactsSeed {
                        facts: self.facts,
                        capture_texts: false,
                        captured_texts: &mut dummy_texts,
                        content_was_string: &mut dummy_str,
                        tail_buf: None,
                    })?;
                }
                _ => {
                    // Skips `thinking`, `data` (base64 / redacted_thinking), `input` (tool args), etc.
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }

        match btype.as_str() {
            "text" | "" => {
                if let Some(t) = block_text {
                    if let Some(tail) = self.tail_buf {
                        if t.contains("<transcript>") {
                            self.facts.saw_transcript_marker = true;
                        }
                        push_bounded_tail(tail, &t);
                    }
                    if self.capture_texts {
                        self.captured_texts.push(t);
                    }
                }
            }
            "thinking" => {}
            "redacted_thinking" | "compaction" => {
                self.facts.has_sealed_context = true;
            }
            "image" => {
                self.facts.has_media = true;
                if source_url
                    .as_deref()
                    .is_some_and(gateway_ir::is_remote_http_url_str)
                {
                    self.facts.has_remote_images = true;
                }
            }
            "document" => {
                self.facts.has_media = true;
            }
            "tool_use" | "tool_result" | "server_tool_use" => {
                self.facts.has_tools = true;
            }
            _ => {}
        }

        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(())
    }
}

#[derive(Default)]
struct LightMediaSourceStub {
    url: Option<String>,
}

impl<'de> serde::Deserialize<'de> for LightMediaSourceStub {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LightMediaSourceStub;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a media source object")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut out = LightMediaSourceStub::default();
                while let Some(k) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    if k.as_ref() == "url" {
                        // Tolerate string, bool, or null (`flexURLString`)
                        let val = map.next_value::<Value>()?;
                        if let Some(s) = val.as_str() {
                            out.url = Some(s.to_owned());
                        }
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_any(V)
    }
}

pub(super) fn extract_anthropic_facts_streaming(
    raw: &[u8],
    headers: &HeaderMap,
    count_tokens: bool,
) -> Result<(RoutingFacts, Option<bool>), WireError> {
    struct TopVisitor;
    impl<'de> Visitor<'de> for TopVisitor {
        type Value = AnthropicStreamingFacts;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an Anthropic JSON request object")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut out = AnthropicStreamingFacts::default();
            while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                match key.as_ref() {
                    "model" => {
                        out.model = map.next_value::<Option<String>>()?.unwrap_or_default();
                    }
                    "stream" => {
                        out.stream = map.next_value::<Option<bool>>()?.unwrap_or(false);
                    }
                    "max_tokens" => {
                        struct FlexOptU64(Option<u64>);
                        impl<'de> serde::Deserialize<'de> for FlexOptU64 {
                            fn deserialize<D: serde::Deserializer<'de>>(
                                d: D,
                            ) -> Result<Self, D::Error> {
                                struct V;
                                impl<'de> serde::de::Visitor<'de> for V {
                                    type Value = Option<u64>;
                                    fn expecting(
                                        &self,
                                        f: &mut std::fmt::Formatter<'_>,
                                    ) -> std::fmt::Result {
                                        f.write_str("optional u64 or numeric string")
                                    }
                                    fn visit_none<E>(self) -> Result<Self::Value, E> {
                                        Ok(None)
                                    }
                                    fn visit_unit<E>(self) -> Result<Self::Value, E> {
                                        Ok(None)
                                    }
                                    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                                        Ok(Some(v))
                                    }
                                    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                                        Ok(u64::try_from(v).ok())
                                    }
                                    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                                        if v.is_finite() && v >= 0.0 && v.fract() == 0.0 {
                                            Ok(Some(v as u64))
                                        } else {
                                            Ok(None)
                                        }
                                    }
                                    fn visit_str<E>(self, s: &str) -> Result<Self::Value, E> {
                                        Ok(s.trim().parse::<u64>().ok())
                                    }
                                }
                                d.deserialize_any(V).map(FlexOptU64)
                            }
                        }
                        out.max_tokens = map.next_value::<FlexOptU64>()?.0;
                    }
                    "metadata" => {
                        out.metadata = map.next_value::<Option<Value>>()?;
                    }
                    "system" => {
                        let sys = map.next_value::<Option<Value>>()?;
                        if let Some(ref s) = sys {
                            append_system_value_to_preview(s, &mut out.preview);
                        }
                        out.system = sys;
                    }
                    "tool_choice" => {
                        out.tool_choice = map.next_value::<Option<Value>>()?;
                    }
                    "tools" => {
                        struct OptTools<'a> {
                            out: &'a mut Vec<Value>,
                            has_tools: &'a mut bool,
                        }
                        impl<'de> de::DeserializeSeed<'de> for OptTools<'_> {
                            type Value = ();
                            fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
                            where
                                D: Deserializer<'de>,
                            {
                                struct OV<'a> {
                                    out: &'a mut Vec<Value>,
                                    has_tools: &'a mut bool,
                                }
                                impl<'de> Visitor<'de> for OV<'_> {
                                    type Value = ();
                                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                                        f.write_str("optional tools array")
                                    }
                                    fn visit_none<E: de::Error>(self) -> Result<(), E> {
                                        Ok(())
                                    }
                                    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                                        Ok(())
                                    }
                                    fn visit_some<D2>(self, d: D2) -> Result<(), D2::Error>
                                    where
                                        D2: Deserializer<'de>,
                                    {
                                        d.deserialize_seq(LightToolsSeqVisitor {
                                            out: self.out,
                                            has_tools: self.has_tools,
                                        })
                                    }
                                    fn visit_seq<A2>(self, seq: A2) -> Result<(), A2::Error>
                                    where
                                        A2: SeqAccess<'de>,
                                    {
                                        LightToolsSeqVisitor {
                                            out: self.out,
                                            has_tools: self.has_tools,
                                        }
                                        .visit_seq(seq)
                                    }
                                }
                                deserializer.deserialize_option(OV {
                                    out: self.out,
                                    has_tools: self.has_tools,
                                })
                            }
                        }
                        map.next_value_seed(OptTools {
                            out: &mut out.light_tools,
                            has_tools: &mut out.has_tools,
                        })?;
                    }
                    "messages" => {
                        struct OptMsgs<'a>(&'a mut AnthropicStreamingFacts);
                        impl<'de> de::DeserializeSeed<'de> for OptMsgs<'_> {
                            type Value = ();
                            fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
                            where
                                D: Deserializer<'de>,
                            {
                                struct OV<'a>(&'a mut AnthropicStreamingFacts);
                                impl<'de> Visitor<'de> for OV<'_> {
                                    type Value = ();
                                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                                        f.write_str("optional messages array")
                                    }
                                    fn visit_none<E: de::Error>(self) -> Result<(), E> {
                                        Ok(())
                                    }
                                    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                                        Ok(())
                                    }
                                    fn visit_some<D2>(self, d: D2) -> Result<(), D2::Error>
                                    where
                                        D2: Deserializer<'de>,
                                    {
                                        d.deserialize_seq(MessagesFactsSeqVisitor { facts: self.0 })
                                    }
                                    fn visit_seq<A2>(self, seq: A2) -> Result<(), A2::Error>
                                    where
                                        A2: SeqAccess<'de>,
                                    {
                                        MessagesFactsSeqVisitor { facts: self.0 }.visit_seq(seq)
                                    }
                                }
                                deserializer.deserialize_option(OV(self.0))
                            }
                        }
                        map.next_value_seed(OptMsgs(&mut out))?;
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
    let mut sf = de.deserialize_map(TopVisitor)?;
    de.end()?;

    if sf.total_messages > 1 && sf.first_messages.len() <= 1 {
        let tail_text = if sf.saw_transcript_marker {
            "<transcript>"
        } else {
            ""
        };
        sf.first_messages
            .push(json!({"role": "assistant", "content": tail_text}));
    } else if sf.saw_transcript_marker
        && !sf
            .first_messages
            .iter()
            .any(|m| m.to_string().contains("<transcript>"))
    {
        sf.first_messages
            .push(json!({"role": "user", "content": "<transcript>"}));
    }

    let mut light_body = Map::new();
    light_body.insert("model".to_owned(), Value::String(sf.model.clone()));
    if let Some(mt) = sf.max_tokens {
        light_body.insert("max_tokens".to_owned(), Value::Number(mt.into()));
    }
    if let Some(ref sys) = sf.system {
        light_body.insert("system".to_owned(), sys.clone());
    }
    if let Some(ref meta) = sf.metadata {
        light_body.insert("metadata".to_owned(), meta.clone());
    }
    if !sf.light_tools.is_empty() {
        light_body.insert("tools".to_owned(), Value::Array(sf.light_tools));
    }
    if let Some(tc) = sf.tool_choice {
        light_body.insert("tool_choice".to_owned(), tc);
    }
    light_body.insert("messages".to_owned(), Value::Array(sf.first_messages));
    let light_body_val = Value::Object(light_body);

    let detailed = verify_official_claude_code_detailed(
        headers,
        &light_body_val,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(raw),
            routing: None,
            detect_proxied_official_cc: Some(true),
            count_tokens,
            allow_billing_version_mismatch: false,
        },
    );

    let mut facts = RoutingFacts::new(
        WireProtocol::Anthropic,
        sf.model,
        if count_tokens { false } else { sf.stream },
    );
    sf.preview.apply_to(&mut facts);
    facts.client_origin = map_verdict_to_client_origin(&detailed, headers, &facts.system_preview);
    facts.session_key = resolve_anthropic_session_key(&detailed, sf.metadata.as_ref(), headers);
    facts.has_tools = sf.has_tools;
    facts.has_media = sf.has_media;
    facts.has_remote_images = sf.has_remote_images;
    facts.has_sealed_context = sf.has_sealed_context;

    // A proxied client can be recognized even when no CCH was supplied.
    let cch = (!detailed.billing.cch.is_empty()).then_some(detailed.billing.cch_verified);
    Ok((facts, cch))
}

pub(super) fn append_system_value_to_preview(sys: &Value, preview: &mut BoundedPreviewBuffers) {
    match sys {
        Value::String(s) => preview.push_system(s),
        Value::Object(obj) => {
            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                preview.push_system(t);
            }
        }
        Value::Array(arr) => {
            for entry in arr {
                if let Some(s) = entry.as_str() {
                    preview.push_system(s);
                } else if let Some(t) = entry.get("text").and_then(Value::as_str) {
                    preview.push_system(t);
                }
            }
        }
        _ => {}
    }
}

pub(super) fn map_verdict_to_client_origin(
    verdict: &OfficialCcDetailedVerdict,
    headers: &HeaderMap,
    system_preview: &str,
) -> ClientOrigin {
    let ua_version = headers
        .get(http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .and_then(|ua| CLAUDE_CLI_UA_VER_RE.captures(ua.trim()))
        .and_then(|c| c.get(1))
        .map(|m| CompactString::from(m.as_str()));
    let cc_version = if !verdict.billing.version.is_empty() {
        Some(CompactString::from(verdict.billing.version.as_str()))
    } else {
        ua_version
    };

    match verdict.tier {
        OfficialCcTier::OfficialDirect => ClientOrigin::OfficialClaudeCode {
            tier: OfficialCcOriginTier::OfficialDirect,
            version: cc_version,
        },
        OfficialCcTier::OfficialAuxiliary => ClientOrigin::OfficialClaudeCode {
            tier: OfficialCcOriginTier::OfficialAuxiliary,
            version: cc_version,
        },
        OfficialCcTier::OfficialProxied => ClientOrigin::OfficialClaudeCode {
            tier: OfficialCcOriginTier::OfficialProxied,
            version: cc_version,
        },
        OfficialCcTier::SpoofedCc => ClientOrigin::SpoofedClaudeCode {
            reason: verdict.fail_reasons.first().cloned(),
        },
        OfficialCcTier::ThirdParty => {
            if is_agy_cli_identity_text(system_preview) {
                return detect_non_cc_client_origin(headers, system_preview);
            }
            if let Some(ref cid) = verdict.clone_id {
                return ClientOrigin::ThirdPartyAgent {
                    agent_hint: cid.clone(),
                };
            }
            detect_non_cc_client_origin(headers, system_preview)
        }
    }
}

fn extract_session_id_from_user_id(uid_val: &Value) -> Option<String> {
    if let Some(parsed) = parse_strict_official_user_id(uid_val) {
        if !parsed.session_id.is_empty() {
            return Some(parsed.session_id);
        }
    }
    match uid_val {
        Value::Object(obj) => obj
            .get("session_id")
            .or_else(|| obj.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        Value::String(raw_s) => {
            let s = raw_s.trim();
            if s.is_empty() {
                return None;
            }
            if s.starts_with('{') {
                if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(s) {
                    return obj
                        .get("session_id")
                        .or_else(|| obj.get("sessionId"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned);
                }
            }
            // Match Node `identity-rewrite.mjs::parseUserId`:
            // `^user_(.*?)_account_(.*?)_session_(.*)$` (never treat plain user IDs as session IDs).
            let rest = s.strip_prefix("user_")?;
            let (_, after_account) = rest.split_once("_account_")?;
            let (_, sid) = after_account.split_once("_session_")?;
            let sid = sid.trim();
            (!sid.is_empty()).then(|| sid.to_owned())
        }
        _ => None,
    }
}

pub(super) fn resolve_anthropic_session_key(
    verdict: &OfficialCcDetailedVerdict,
    metadata: Option<&Value>,
    headers: &HeaderMap,
) -> Option<String> {
    if let Some(ref uid) = verdict.user_id {
        if !uid.session_id.is_empty() {
            return Some(uid.session_id.clone());
        }
    }
    if let Some(meta) = metadata {
        if let Some(uid_val) = meta.get("user_id") {
            if let Some(sid) = extract_session_id_from_user_id(uid_val) {
                return Some(sid);
            }
        }
        for key in ["session_id", "conversation_id", "thread_id"] {
            if let Some(s) = meta
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(s.to_owned());
            }
        }
    }
    extract_header_session_key(headers)
}
