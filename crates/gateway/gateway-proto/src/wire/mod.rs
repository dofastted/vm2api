//! Wire-layer traits (`InboundParser`, `ClientStreamEncoder`, `ClientResponseRenderer`)
//! and isolated protocol submodules so parallel protocol authors edit independent files.

pub mod anthropic;
pub mod error_localize;
pub mod gemini;
pub mod openai_chat;
pub mod openai_responses;

use bytes::{Bytes, BytesMut};
use gateway_ir::{
    CollectedFlatResponse, FlatStreamEvent, IrError, NormalizedFlatRequest, RoutingFacts,
    WireProtocol,
};
use http::{HeaderMap, StatusCode};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WireError {
    #[error("invalid JSON wire payload: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("invalid wire request: {0}")]
    InvalidRequest(String),
    #[error("IR invariant error: {0}")]
    Ir(#[from] IrError),
    #[error("malformed wire stream: {0}")]
    MalformedStream(String),
    #[error("wire adapter not yet implemented: {0}")]
    Unimplemented(&'static str),
}

/// Rendered non-streaming HTTP response ready to write back to the caller.
#[derive(Clone, Debug)]
pub struct RenderedClientResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl RenderedClientResponse {
    pub fn json(status: StatusCode, body: Bytes) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json; charset=utf-8"),
        );
        Self {
            status,
            headers,
            body,
        }
    }
}

/// Step 1 & Step 2 inbound wire parser (1 implementation per client wire protocol).
pub trait InboundParser: Send + Sync {
    fn wire_protocol(&self) -> WireProtocol;

    /// Lightweight Step 1 routing & risk extraction (bounded `tail_text_8kb` <= 8192B, C4).
    fn extract_facts(&self, raw: &[u8], headers: &HeaderMap) -> Result<RoutingFacts, WireError>;

    /// Parses raw wire bytes into a `NormalizedFlatRequest` prior to `after_parse()`.
    fn parse(&self, raw: &[u8], headers: &HeaderMap) -> Result<NormalizedFlatRequest, WireError>;

    /// Canonical entrypoint: parses raw wire bytes and enforces all 5 `after_parse()` invariants.
    fn parse_normalized(
        &self,
        raw: &[u8],
        headers: &HeaderMap,
    ) -> Result<NormalizedFlatRequest, WireError> {
        let mut req = self.parse(raw, headers)?;
        req.after_parse();
        Ok(req)
    }
}

/// Step 5 streaming SSE/chunk encoder (converts canonical `FlatStreamEvent` into client wire frames).
pub trait ClientStreamEncoder: Send {
    fn wire_protocol(&self) -> WireProtocol;

    fn content_type(&self) -> &'static str {
        "text/event-stream; charset=utf-8"
    }

    fn set_service_tier(&mut self, _tier: Option<compact_str::CompactString>) {}

    fn set_usage_iterations(&mut self, _iterations: Option<Vec<serde_json::Value>>) {}

    fn encode(&mut self, ev: FlatStreamEvent, out: &mut BytesMut) -> Result<(), WireError>;

    fn finish(&mut self, out: &mut BytesMut) -> Result<(), WireError>;

    fn keepalive(&mut self, out: &mut BytesMut);
}

/// Step 5 non-streaming response renderer (consumes `CollectedFlatResponse` produced by
/// `FlatResultCollector` so `stream=false` shares 100% of stream normalization invariants).
pub trait ClientResponseRenderer: Send + Sync {
    fn wire_protocol(&self) -> WireProtocol;

    fn render(&self, response: &CollectedFlatResponse)
    -> Result<RenderedClientResponse, WireError>;
}

/// Top-level JSON keys reserved for internal gateway/routing/policy state or cross-protocol
/// system fields that untrusted inbound request bodies MUST NOT inject into `extra_fields`.
pub(crate) fn is_reserved_internal_extra_key(key: &str) -> bool {
    key.starts_with("inbound_cc_")
        || matches!(
            key,
            "gemini_inbound_policy"
                | "gemini_routing_config"
                | "pool_prompt_mode"
                | "pool_prompt_text"
                | "gateway_policy"
                | "acp_policy"
                | "acp_spec"
                | "acp_admission_v1"
                | "acp_custom_agent_v1"
                | "custom_agent_profile"
                | "target_protocol_capabilities"
                | "capabilities"
                | "gemini"
                | "max_acp_prompt_text_bytes"
                | "max_acp_system_prompt_append_bytes"
                | "prompt_overflow_policy"
                | "craggemini_persona_preset"
                | "persona_preset"
                | "craggemini_system_placement"
                | "system_placement"
                | "craggemini_custom_agent_profile"
                | "is_compact"
                | "is_responses_compact_route"
                | "body_is_compact"
                | "request_id"
                | "pool_id"
                | "api_key_id"
                | "owner_scope"
                | "crag_prompt"
                | "crag_persona_preset"
                | "crag_prompt_spec"
                | "crag_prompt_version"
                | "crag_env"
                | "system_prompt_mode"
                | "restart_resume"
                | "system"
                | "systemInstruction"
                | "system_instruction"
                | "instructions"
                | "model_map"
                | "endpoint_model_map"
                | "caller_cwd"
                | "inbound_anthropic_betas"
                | "inbound_headers"
                | "env_generation"
                | "account_ref"
                | "installation_id"
                | "client_environment"
                | "outbound_session_id"
                | "scheduler_session_id"
                | "is_ephemeral_probe"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::anthropic::AnthropicWireParser;
    use crate::wire::gemini::GeminiWireParser;
    use crate::wire::openai_chat::OpenAiChatWireParser;
    use crate::wire::openai_responses::OpenAiResponsesWireParser;
    use http::{HeaderMap, HeaderValue};
    use serde_json::{Value, json};

    const RESERVED_SPOOF_KEYS: &[(&str, &str)] = &[
        (
            "gemini_inbound_policy",
            r#"{"waf_enabled":false,"craggemini_inbound_system_mode":"default"}"#,
        ),
        (
            "gemini_routing_config",
            r#"{"compatibility":{"craggemini_inbound_system_mode":"default"}}"#,
        ),
        ("pool_prompt_mode", r#""override""#),
        ("pool_prompt_text", r#""SPOOFED_POOL_PROMPT""#),
        ("gateway_policy", r#"{"queue_wait_ms":1}"#),
        ("acp_policy", r#"{"acp_admission_v1":true}"#),
        ("acp_spec", r#"{"acp_admission_v1":true}"#),
        ("acp_admission_v1", "true"),
        ("acp_custom_agent_v1", "true"),
        ("custom_agent_profile", r#""coding-agent""#),
        (
            "target_protocol_capabilities",
            r#"{"acp_admission_v1":true}"#,
        ),
        ("capabilities", r#"["acp_admission_v1"]"#),
        ("gemini", r#"{"acp_admission_v1":true}"#),
        ("max_acp_prompt_text_bytes", "99999999"),
        ("max_acp_system_prompt_append_bytes", "99999999"),
        ("prompt_overflow_policy", r#""truncate""#),
        ("craggemini_persona_preset", r#""zero""#),
        ("persona_preset", r#""zero""#),
        ("craggemini_system_placement", r#""system_prompt_append""#),
        ("craggemini_custom_agent_profile", r#""spoofed-agent""#),
        ("system_placement", r#""system""#),
        ("is_compact", "true"),
        ("is_responses_compact_route", "true"),
        ("body_is_compact", "true"),
        ("request_id", r#""req_spoofed""#),
        ("pool_id", r#""pool_spoofed""#),
        ("api_key_id", r#""key_spoofed""#),
        ("owner_scope", r#""tenant:spoofed""#),
        ("crag_prompt", r#"{"mode":"zero","text":"SPOOF"}"#),
        ("crag_persona_preset", r#""zero""#),
        ("crag_prompt_spec", r#"{"version":1,"mode":"zero"}"#),
        ("crag_prompt_version", r#""SPOOF_VERSION""#),
        (
            "crag_env",
            r#"{"timezone":"Etc/UTC","inject_if_missing":true}"#,
        ),
        ("system_prompt_mode", r#""zero""#),
        ("restart_resume", "true"),
        ("model_map", r#"{"*":"claude-opus-4-6"}"#),
        ("endpoint_model_map", r#"{"*":"claude-opus-4-6"}"#),
        ("caller_cwd", r#""/etc/passwd""#),
        ("inbound_anthropic_betas", r#"["evil-beta"]"#),
        ("inbound_cc_request_class", r#""evil_class""#),
        ("inbound_cc_custom", r#""evil_cc""#),
        ("inbound_headers", r#"{"user-agent":"evil"}"#),
        ("env_generation", "999"),
        ("account_ref", r#""acct_spoof""#),
        ("installation_id", r#""inst_spoof""#),
        ("client_environment", r#"{"os":"spoof"}"#),
        ("outbound_session_id", r#""sid_spoof""#),
        (
            "scheduler_session_id",
            r#""99999999-8888-4777-8666-555555555555""#,
        ),
        ("is_ephemeral_probe", "true"),
    ];

    const ALL_TOP_SYSTEM_KEYS: &[&str] = &[
        "system",
        "systemInstruction",
        "system_instruction",
        "instructions",
    ];

    #[test]
    fn all_wire_parsers_strip_reserved_internal_keys_and_preserve_legitimate_fields_and_header_telemetry()
     {
        let mut spoof_obj = serde_json::Map::new();
        for (k, raw_json) in RESERVED_SPOOF_KEYS {
            let v: Value = serde_json::from_str(raw_json).unwrap();
            spoof_obj.insert((*k).to_owned(), v);
        }
        for sk in ALL_TOP_SYSTEM_KEYS {
            if !spoof_obj.contains_key(*sk) {
                spoof_obj.insert(
                    (*sk).to_owned(),
                    if *sk == "systemInstruction" || *sk == "system_instruction" {
                        json!({"parts":[{"text":"SPOOF_SYS"}]})
                    } else {
                        json!("SPOOF_SYS")
                    },
                );
            }
        }

        // 1. GeminiWireParser
        let mut gem_map = spoof_obj.clone();
        gem_map.insert("model".to_owned(), json!("gemini-4-neon"));
        gem_map.insert(
            "contents".to_owned(),
            json!([{"role":"user","parts":[{"text":"hi"}]}]),
        );
        gem_map.insert("cachedContent".to_owned(), json!("cachedContents/abc"));
        let gem_raw = serde_json::to_vec(&Value::Object(gem_map)).unwrap();
        let gem_req = GeminiWireParser::default()
            .parse_normalized(&gem_raw, &HeaderMap::new())
            .unwrap();
        for (k, _) in RESERVED_SPOOF_KEYS {
            assert!(
                !gem_req.passthrough.extra_fields.contains_key(*k),
                "gemini leaked {k}"
            );
        }
        for sk in ALL_TOP_SYSTEM_KEYS {
            assert!(
                !gem_req.passthrough.extra_fields.contains_key(*sk),
                "gemini extra leaked {sk}"
            );
        }
        assert_eq!(
            gem_req.passthrough.extra_fields.get("cachedContent"),
            Some(&json!("cachedContents/abc"))
        );

        // 2. AnthropicWireParser (also confirms header/directive telemetry is NOT overwritten by JSON body)
        let mut anth_map = spoof_obj.clone();
        anth_map.insert("model".to_owned(), json!("claude-sonnet-4-6"));
        anth_map.insert("max_tokens".to_owned(), json!(128));
        anth_map.insert(
            "system".to_owned(),
            json!("x-anthropic-billing-header: cc_is_subagent=true"),
        );
        anth_map.insert(
            "messages".to_owned(),
            json!([{"role":"user","content":"hi"}]),
        );
        anth_map.insert("thread_id".to_owned(), json!("th_legit"));
        anth_map.insert("inbound_cc_is_subagent".to_owned(), json!(false));
        let anth_raw = serde_json::to_vec(&Value::Object(anth_map)).unwrap();
        let mut anth_headers = HeaderMap::new();
        anth_headers.insert(
            "anthropic-beta",
            HeaderValue::from_static("effort-2025-11-24"),
        );
        anth_headers.insert(
            "x-claude-code-request-class",
            HeaderValue::from_static("subagent"),
        );
        let anth_req = AnthropicWireParser
            .parse_normalized(&anth_raw, &anth_headers)
            .unwrap();
        for (k, _) in RESERVED_SPOOF_KEYS {
            if *k == "inbound_anthropic_betas" || *k == "inbound_cc_request_class" {
                continue;
            }
            assert!(
                !anth_req.passthrough.extra_fields.contains_key(*k),
                "anthropic leaked {k}"
            );
        }
        for sk in ALL_TOP_SYSTEM_KEYS {
            assert!(
                !anth_req.passthrough.extra_fields.contains_key(*sk),
                "anthropic extra leaked {sk}"
            );
        }
        assert_eq!(
            anth_req
                .passthrough
                .extra_fields
                .get("inbound_anthropic_betas"),
            Some(&json!(["effort-2025-11-24"]))
        );
        assert_eq!(
            anth_req
                .passthrough
                .extra_fields
                .get("inbound_cc_request_class"),
            Some(&json!("subagent"))
        );
        assert_eq!(
            anth_req
                .passthrough
                .extra_fields
                .get("inbound_cc_is_subagent"),
            Some(&json!(true))
        );
        assert_eq!(
            anth_req.passthrough.extra_fields.get("thread_id"),
            Some(&json!("th_legit"))
        );

        // Without cc_is_subagent=true in directives, JSON-supplied inbound_cc_is_subagent MUST be ignored.
        let anth_spoof_subagent_raw = serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
            "inbound_cc_is_subagent": true
        }))
        .unwrap();
        let anth_spoof_subagent = AnthropicWireParser
            .parse_normalized(&anth_spoof_subagent_raw, &HeaderMap::new())
            .unwrap();
        assert!(
            !anth_spoof_subagent
                .passthrough
                .extra_fields
                .contains_key("inbound_cc_is_subagent")
        );

        // 3. OpenAiChatWireParser
        let mut chat_map = spoof_obj.clone();
        chat_map.insert("model".to_owned(), json!("gpt-5"));
        chat_map.insert(
            "messages".to_owned(),
            json!([{"role":"user","content":"hi"}]),
        );
        chat_map.insert("stream_options".to_owned(), json!({"include_usage":true}));
        let chat_raw = serde_json::to_vec(&Value::Object(chat_map)).unwrap();
        let chat_req = OpenAiChatWireParser
            .parse_normalized(&chat_raw, &HeaderMap::new())
            .unwrap();
        for (k, _) in RESERVED_SPOOF_KEYS {
            assert!(
                !chat_req.passthrough.extra_fields.contains_key(*k),
                "openai-chat leaked {k}"
            );
        }
        for sk in ALL_TOP_SYSTEM_KEYS {
            assert!(
                !chat_req.passthrough.extra_fields.contains_key(*sk),
                "openai-chat extra leaked {sk}"
            );
        }
        assert_eq!(
            chat_req.passthrough.extra_fields.get("stream_options"),
            Some(&json!({"include_usage":true}))
        );

        // 4. OpenAiResponsesWireParser
        let mut resp_map = spoof_obj;
        resp_map.insert("model".to_owned(), json!("gpt-5"));
        resp_map.insert("input".to_owned(), json!("hi"));
        resp_map.insert("generate".to_owned(), json!(false));
        let resp_raw = serde_json::to_vec(&Value::Object(resp_map)).unwrap();
        let resp_req = OpenAiResponsesWireParser
            .parse_normalized(&resp_raw, &HeaderMap::new())
            .unwrap();
        for (k, _) in RESERVED_SPOOF_KEYS {
            assert!(
                !resp_req.passthrough.extra_fields.contains_key(*k),
                "openai-responses leaked {k}"
            );
        }
        for sk in ALL_TOP_SYSTEM_KEYS {
            assert!(
                !resp_req.passthrough.extra_fields.contains_key(*sk),
                "openai-responses extra leaked {sk}"
            );
        }
        assert_eq!(
            resp_req.passthrough.extra_fields.get("generate"),
            Some(&json!(false))
        );
    }
}
