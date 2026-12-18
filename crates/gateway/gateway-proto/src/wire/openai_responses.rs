//! OpenAI Responses (`/v1/responses` HTTP SSE & WebSocket) production wire adapter.
//!
//! Responsibilities:
//! 1. `OpenAiResponsesWireParser`:
//!    - Step 1 `extract_facts`: streaming `serde` visitor with zero full-history allocation,
//!      supporting both HTTP JSON payloads and WebSocket `{"type":"response.create","response":{...}}`
//!      (and flat `response.create`) frames.
//!    - Step 2 `parse`: unwraps HTTP & WS envelopes (preserving `"generate": false` warmup flags in
//!      `passthrough.extra_fields`), supports string and item-array `input`, maps `instructions` and
//!      `system`/`developer` items into `directives`, and flattens `message`, `reasoning` (including
//!      `ResponsesEncryptedContent` `SealedBlob`), `function_call`/`custom_tool_call` (with
//!      `namespace__name` qualification), `function_call_output`, `input_image`, and `input_file`
//!      into `items`.
//! 2. `OpenAiResponsesStreamEncoder` & `OpenAiResponsesResponseRenderer`:
//!    - Supports both HTTP SSE (`event: <type>\ndata: {...}\n\n`) and WebSocket bare JSON frames,
//!      attaching `"type": "<type>"` and strictly incrementing `"sequence_number"` to every frame.
//!    - Terminates cleanly with `response.completed` or `response.incomplete` (wrapping the full
//!      assembled `"response": {"id":"resp_...", "output":[...], "usage":{...}}`), or `response.failed`
//!      on mid-stream errors.
//!    - **HARD INVARIANT (#22 Iron Law 1)**: NEVER emits `data: [DONE]`.

use crate::crypto_util::{hex_encode_lower, sha256};
use crate::wire::anthropic::{
    BoundedPreviewBuffers, av_media_from_reference, classify_file_attachment,
    detect_non_cc_client_origin, extract_header_session_key, guess_image_media_type,
    is_agy_cli_identity_text, is_prefill_fake_clearance_text, push_anthropic_text_segments,
    push_bounded_tail, push_classified_directive, split_data_url, synth_prefixed_id,
};
use crate::wire::error_localize::{is_context_length_exceeded_message, write_error_as};
use crate::wire::gemini::is_mock_thought_signature;
use crate::wire::{
    ClientResponseRenderer, ClientStreamEncoder, InboundParser, RenderedClientResponse, WireError,
};
use base64::Engine as _;
use bytes::{Bytes, BytesMut};
use compact_str::CompactString;
use gateway_ir::{
    CanonicalStreamError, ClientOrigin, CollectedFlatResponse, DirectivePos, DirectiveRole,
    FlatBlock, FlatItem, FlatMedia, FlatRole, FlatStopReason, FlatStreamEvent, FlatToolDef,
    FlatUsage, MediaKind, MediaSource, NormalizedFlatRequest, RoutingFacts, SealedBlob,
    SystemDirective, ThinkingMode, ToolChoice, VendorProto, WireProtocol,
    extract_custom_tool_raw_input,
};
use http::{HeaderMap, StatusCode};
use serde::Serialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{LazyLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

const CODEX_ENC_MIN_CHARS: usize = 8;
const CODEX_ENC_OWNER_MAX_ENTRIES: usize = 16_384;
const CODEX_ENC_INVALID_MAX_ENTRIES: usize = 4_096;

#[derive(Default)]
struct CodexEncryptedOwnerRegistry {
    owners: HashMap<String, CompactString>,
    order: VecDeque<String>,
}

#[derive(Default)]
struct CodexEncryptedInvalidRegistry {
    keys: HashSet<String>,
    order: VecDeque<String>,
}

static CODEX_ENCRYPTED_CONTENT_OWNERS: LazyLock<RwLock<CodexEncryptedOwnerRegistry>> =
    LazyLock::new(|| RwLock::new(CodexEncryptedOwnerRegistry::default()));

static INVALID_CODEX_ENCRYPTED_CONTENT: LazyLock<RwLock<CodexEncryptedInvalidRegistry>> =
    LazyLock::new(|| RwLock::new(CodexEncryptedInvalidRegistry::default()));

/// Computes a deterministic 32-hex key for an OpenAI Responses `reasoning.encrypted_content` blob.
pub fn codex_encrypted_content_owner_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.chars().count() < CODEX_ENC_MIN_CHARS {
        return None;
    }
    let digest = sha256(trimmed.as_bytes());
    Some(hex_encode_lower(&digest)[..32].to_owned())
}

/// Binds an upstream `reasoning.encrypted_content` blob to the `account_id` that issued it.
pub fn record_codex_encrypted_content_owner(raw_enc: &str, account_id: &str) {
    let acct = account_id.trim();
    if acct.is_empty() {
        return;
    }
    let Some(key) = codex_encrypted_content_owner_key(raw_enc) else {
        return;
    };
    if let Ok(guard) = CODEX_ENCRYPTED_CONTENT_OWNERS.read() {
        if guard.owners.get(&key).is_some_and(|v| v.as_str() == acct) {
            return;
        }
    }
    if let Ok(mut guard) = CODEX_ENCRYPTED_CONTENT_OWNERS.write() {
        let existed = guard.owners.contains_key(&key);
        guard.owners.insert(key.clone(), CompactString::from(acct));
        if !existed {
            if guard.order.len() >= CODEX_ENC_OWNER_MAX_ENTRIES {
                if let Some(oldest) = guard.order.pop_front() {
                    guard.owners.remove(&oldest);
                }
            }
            guard.order.push_back(key);
        }
    }
}

/// Marks a `reasoning.encrypted_content` blob permanently unreadable so future rebuilds strip it.
pub fn mark_codex_encrypted_content_invalid(raw_enc: &str) {
    let Some(key) = codex_encrypted_content_owner_key(raw_enc) else {
        return;
    };
    if let Ok(guard) = INVALID_CODEX_ENCRYPTED_CONTENT.read() {
        if guard.keys.contains(&key) {
            return;
        }
    }
    if let Ok(mut guard) = INVALID_CODEX_ENCRYPTED_CONTENT.write() {
        if guard.keys.insert(key.clone()) {
            if guard.order.len() >= CODEX_ENC_INVALID_MAX_ENTRIES {
                if let Some(oldest) = guard.order.pop_front() {
                    guard.keys.remove(&oldest);
                }
            }
            guard.order.push_back(key);
        }
    }
}

/// Returns whether `raw_enc` is safe to send on `target_account_id`.
///
/// Always strips blobs marked invalid. When lineage is known, restricts to the issuing account;
/// when lineage is unknown, rejects after a slot switch/purify so foreign encrypted blobs never
/// leak across accounts.
pub fn codex_encrypted_content_allowed_on_account(
    raw_enc: &str,
    target_account_id: &str,
    switched_or_purified: bool,
) -> bool {
    let Some(key) = codex_encrypted_content_owner_key(raw_enc) else {
        return false;
    };
    if let Ok(invalid) = INVALID_CODEX_ENCRYPTED_CONTENT.read() {
        if invalid.keys.contains(&key) {
            return false;
        }
    }
    let owner = CODEX_ENCRYPTED_CONTENT_OWNERS
        .read()
        .ok()
        .and_then(|g| g.owners.get(&key).cloned());
    match owner {
        Some(issuing) => issuing.as_str() == target_account_id.trim(),
        None => !switched_or_purified,
    }
}

/// Cross-account auth/identity keys always stripped inside Codex `client_metadata`
/// (`codex-proxy-rs/transport/request.rs::CROSS_ACCOUNT_IDENTITY_KEYS`).
static CODEX_CLIENT_METADATA_ALWAYS_STRIP_KEYS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| {
        HashSet::from([
            "authorization",
            "x-api-key",
            "x-openai-actor-authorization",
            "cookie",
            "cookie2",
            "chatgpt-account-id",
            "chatgpt_account_id",
            "chatgpt-project-id",
            "chatgpt_project_id",
            "openai-organization",
            "openai_organization",
            "openai-project",
            "openai_project",
            "account_id",
            "accountid",
            "organization_id",
            "organizationid",
            "project_id",
            "projectid",
            "user_id",
            "userid",
            "x-oai-is",
            "x-oai-is-update",
            "x-oai-attestation",
            "x-openai-internal-codex-residency",
            "x-openai-account-routing-override",
            "x-codex-routing-hint",
        ])
    });

/// Account-bound session/turn/WS-header keys stripped inside `client_metadata` on slot switch
/// or session purification (`codex-proxy-rs/transport/request.rs`).
static CODEX_CLIENT_METADATA_SWITCH_STRIP_KEYS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| {
        HashSet::from([
            "x-codex-turn-state",
            "turn_state",
            "turnstate",
            "x-codex-turn-metadata",
            "turn_metadata",
            "turnmetadata",
            "x-codex-window-id",
            "window_id",
            "windowid",
            "x-codex-parent-thread-id",
            "parent_thread_id",
            "parentthreadid",
            "parent_response_id",
            "parentresponseid",
            "previous_response_id",
            "previousresponseid",
            "x-client-request-id",
            "client_request_id",
            "clientrequestid",
            "x-codex-turn-id",
            "turn_id",
            "turnid",
            "session_id",
            "session-id",
            "thread_id",
            "thread-id",
            "conversation_id",
            "traceparent",
            "tracestate",
            "x-codex-ws-stream-request-start-ms",
        ])
    });

fn is_codex_client_metadata_key_stripped(key: &str, switched_or_purified: bool) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    let ws_header_canonical = lower
        .strip_prefix("ws_request_header_")
        .map(|rest| rest.replace('_', "-"));
    let canonical = ws_header_canonical.as_deref().unwrap_or(lower.as_str());
    if CODEX_CLIENT_METADATA_ALWAYS_STRIP_KEYS.contains(lower.as_str())
        || CODEX_CLIENT_METADATA_ALWAYS_STRIP_KEYS.contains(canonical)
        || (ws_header_canonical.is_some()
            && matches!(
                canonical,
                "x-codex-installation-id" | "originator" | "user-agent" | "version"
            ))
    {
        return true;
    }
    switched_or_purified
        && (CODEX_CLIENT_METADATA_SWITCH_STRIP_KEYS.contains(lower.as_str())
            || CODEX_CLIENT_METADATA_SWITCH_STRIP_KEYS.contains(canonical))
}

/// Returns `true` if `val` is a `client_metadata` JSON object containing any key that must be
/// stripped for the current slot state.
pub fn codex_client_metadata_needs_scrub(val: &Value, switched_or_purified: bool) -> bool {
    val.as_object().is_some_and(|map| {
        map.keys()
            .any(|k| is_codex_client_metadata_key_stripped(k, switched_or_purified))
    })
}

/// Sanitizes a Codex `client_metadata` JSON object in-place:
/// - Always removes cross-account auth/identity keys (and `ws_request_header_*` auth variants).
/// - On `switched_or_purified`, additionally strips account-bound turn/session/trace/header keys.
///
/// Returns `true` if any key was removed.
pub fn sanitize_codex_client_metadata_map(
    map: &mut Map<String, Value>,
    switched_or_purified: bool,
) -> bool {
    let before = map.len();
    map.retain(|k, _| !is_codex_client_metadata_key_stripped(k, switched_or_purified));
    map.len() != before
}

/// Serializes `value` as strict ASCII-safe compact JSON, escaping every non-ASCII character as
/// `\uXXXX` (with UTF-16 surrogate pairs for non-BMP codepoints), matching official Codex CLI's
/// `to_ascii_json_string` for `x-codex-turn-metadata` HTTP headers.
pub fn serialize_ascii_json_string(value: &Value) -> Option<String> {
    let raw = serde_json::to_string(value).ok()?;
    if raw.is_ascii() {
        return Some(raw);
    }
    let mut out = String::with_capacity(raw.len() + 16);
    for ch in raw.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    Some(out)
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_700_000_000)
}

fn qualify_namespaced_tool(namespace: Option<&str>, name: &str) -> String {
    let ns = namespace.map(str::trim).unwrap_or("");
    let n = name.trim();
    if ns.is_empty() || ns.eq_ignore_ascii_case("functions") || n.is_empty() {
        return n.to_owned();
    }
    let prefix = format!("{ns}__");
    if n.starts_with(&prefix) {
        n.to_owned()
    } else {
        format!("{ns}__{n}")
    }
}

fn resolve_responses_wire_tool_name(
    qualified_name: &str,
    event_namespace: Option<&str>,
    namespaced_tools: &BTreeMap<String, (CompactString, String)>,
) -> (String, Option<CompactString>) {
    if let Some((ns, raw)) = namespaced_tools.get(qualified_name) {
        if !ns.trim().is_empty() && !raw.trim().is_empty() {
            return (raw.clone(), Some(ns.clone()));
        }
    }
    if let Some(ns) = event_namespace.map(str::trim).filter(|s| !s.is_empty()) {
        let prefix = format!("{ns}__");
        let raw = qualified_name
            .strip_prefix(&prefix)
            .filter(|s| !s.is_empty())
            .unwrap_or(qualified_name);
        return (raw.to_owned(), Some(CompactString::from(ns)));
    }
    (qualified_name.to_owned(), None)
}

fn ensure_resp_prefix(raw_id: &str, model: &str, salt: u64) -> String {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        synth_prefixed_id("resp_", model, salt)
    } else if trimmed.starts_with("resp_") {
        trimmed.to_owned()
    } else {
        format!("resp_{trimmed}")
    }
}

/// Renders `POST /v1/responses/input_tokens` response (`{"object":"response.input_tokens","input_tokens":N}`).
pub fn render_responses_input_tokens(input_tokens: u64) -> RenderedClientResponse {
    let body = Bytes::from(
        serde_json::to_vec(&json!({
            "object": "response.input_tokens",
            "input_tokens": input_tokens,
        }))
        .unwrap(),
    );
    RenderedClientResponse::json(StatusCode::OK, body)
}

/// Builds bare JSON WebSocket event frames (`response.created`, `response.in_progress`,
/// `response.completed`) for a Codex WebSocket `"generate": false` connection warmup turn.
pub fn render_ws_warmup_events(model: &str, response_id: Option<&str>) -> Vec<String> {
    let created_at = unix_timestamp_secs();
    let id = ensure_resp_prefix(response_id.unwrap_or(""), model, created_at);
    let in_prog = json!({
        "id": id,
        "object": "response",
        "created_at": created_at,
        "status": "in_progress",
        "model": model,
        "output": [],
    });
    let completed = json!({
        "id": id,
        "object": "response",
        "created_at": created_at,
        "status": "completed",
        "model": model,
        "output": [],
        "usage": build_responses_usage_json(&FlatUsage::default()),
    });
    vec![
        serde_json::to_string(&json!({
            "type": "response.created",
            "sequence_number": 0,
            "response": in_prog,
        }))
        .unwrap(),
        serde_json::to_string(&json!({
            "type": "response.in_progress",
            "sequence_number": 1,
            "response": in_prog,
        }))
        .unwrap(),
        serde_json::to_string(&json!({
            "type": "response.completed",
            "sequence_number": 2,
            "response": completed,
        }))
        .unwrap(),
    ]
}

// ============================================================================
// OpenAI Responses Inbound Parser (HTTP & WebSocket)
// ============================================================================

#[derive(Clone, Copy, Debug, Default)]
pub struct OpenAiResponsesWireParser;

impl InboundParser for OpenAiResponsesWireParser {
    fn wire_protocol(&self) -> WireProtocol {
        WireProtocol::OpenAiResponses
    }

    fn extract_facts(&self, raw: &[u8], headers: &HeaderMap) -> Result<RoutingFacts, WireError> {
        extract_responses_facts_streaming(raw, headers)
    }

    fn parse(&self, raw: &[u8], headers: &HeaderMap) -> Result<NormalizedFlatRequest, WireError> {
        parse_responses_full(raw, headers)
    }
}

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

fn extract_responses_facts_streaming(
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

// --- Step 2 Full Normalization Parse ---

struct UnwrappedResponsesEnvelope {
    payload: Map<String, Value>,
    is_ws: bool,
    generate: Option<bool>,
}

fn unwrap_responses_envelope(root: Value) -> Result<UnwrappedResponsesEnvelope, WireError> {
    let mut outer = match root {
        Value::Object(m) => m,
        _ => {
            return Err(WireError::InvalidRequest(
                "OpenAI Responses payload must be a JSON object".into(),
            ));
        }
    };

    let outer_generate = outer.get("generate").and_then(Value::as_bool);
    let outer_prev_id = outer
        .get("previous_response_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some(ws_type) = outer.get("type").and_then(Value::as_str) {
        if ws_type != "response.create" {
            return Err(WireError::InvalidRequest(format!(
                "unsupported Responses WebSocket message type {ws_type:?}"
            )));
        }
        if let Some(inner_val) = outer.remove("response") {
            let mut merged = match inner_val {
                Value::Object(m) => m,
                _ => {
                    return Err(WireError::InvalidRequest(
                        "`response.create` inner `response` must be an object".into(),
                    ));
                }
            };
            let gen_flag = merged
                .get("generate")
                .and_then(Value::as_bool)
                .or(outer_generate);
            if let Some(g) = gen_flag {
                merged.insert("generate".to_owned(), Value::Bool(g));
            }
            if merged.get("previous_response_id").is_none() {
                if let Some(pid) = outer_prev_id {
                    merged.insert("previous_response_id".to_owned(), Value::String(pid));
                }
            }
            return Ok(UnwrappedResponsesEnvelope {
                payload: merged,
                is_ws: true,
                generate: gen_flag,
            });
        }
        outer.remove("type");
        return Ok(UnwrappedResponsesEnvelope {
            payload: outer,
            is_ws: true,
            generate: outer_generate,
        });
    }

    Ok(UnwrappedResponsesEnvelope {
        payload: outer,
        is_ws: false,
        generate: outer_generate,
    })
}

fn parse_responses_full(
    raw: &[u8],
    headers: &HeaderMap,
) -> Result<NormalizedFlatRequest, WireError> {
    let root: Value = serde_json::from_slice(raw)?;
    let UnwrappedResponsesEnvelope {
        payload: raw_obj,
        is_ws: is_ws_envelope,
        generate: generate_flag,
    } = unwrap_responses_envelope(root)?;
    let merged_obj = super::merge_extra_body(&raw_obj)?;
    let obj: &Map<String, Value> = merged_obj.as_ref();

    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let stream = obj
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(is_ws_envelope);

    let mut preview = BoundedPreviewBuffers::default();
    let mut facts = RoutingFacts::new(WireProtocol::OpenAiResponses, model, stream);
    let mut req = NormalizedFlatRequest::new(facts.clone());

    if is_ws_envelope {
        req.passthrough
            .extra_fields
            .insert("ws_response_create".to_owned(), Value::Bool(true));
    }
    if let Some(gen_bool) = generate_flag {
        req.passthrough
            .extra_fields
            .insert("generate".to_owned(), Value::Bool(gen_bool));
    }

    // 1. Top-level `instructions`
    if let Some(inst) = obj.get("instructions").and_then(Value::as_str) {
        preview.push_system(inst);
        // Preserve explicit clearing across a previous_response_id warmup.
        req.passthrough.extra_fields.insert(
            "responses_has_instructions".to_owned(),
            Value::Bool(!inst.trim().is_empty()),
        );
        if !inst.is_empty() {
            push_classified_directive(
                inst,
                DirectiveRole::System,
                DirectivePos::Leading,
                false,
                false,
                None,
                None,
                &mut req.directives,
            );
        }
    }

    // 2. `input` (string or array of items)
    let has_prev_response_id = obj
        .get("previous_response_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let is_warmup = generate_flag == Some(false);

    // 2a. Parse top-level `tools` & `tool_choice` before `input` so `additional_tools` /
    // `configuration_update` items inside `input[]` merge cleanly on top of top-level declarations.
    if let Some(tools_val) = obj.get("tools").filter(|v| !v.is_null()) {
        let arr = tools_val
            .as_array()
            .ok_or_else(|| WireError::InvalidRequest("`tools` must be a JSON array".into()))?;
        req.passthrough.responses_explicit_tools = true;
        parse_responses_tools(arr, &mut req.tools)?;
    }
    if let Some(tc_val) = obj.get("tool_choice").filter(|v| !v.is_null()) {
        if tc_val
            .as_str()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("auto"))
        {
            req.passthrough
                .extra_fields
                .insert("explicit_tool_choice_auto".to_owned(), Value::Bool(true));
        }
        req.tool_choice =
            parse_responses_tool_choice(tc_val, &mut req.passthrough.namespaced_tools)?;
    }

    // 2b. `GenerationParams` (parsed before `input[]` so `configuration_update` can override)
    if let Some(mot) = super::parse_opt_u32(obj, "max_output_tokens")?
        .or(super::parse_opt_u32(obj, "max_tokens")?)
        .or(super::parse_opt_u32(obj, "max_completion_tokens")?)
    {
        req.params.max_tokens = Some(mot);
    }
    if let Some(temp) = super::parse_opt_f64(obj, "temperature")? {
        req.params.temperature = Some(temp);
    }
    if let Some(tp) = super::parse_opt_f64(obj, "top_p")? {
        req.params.top_p = Some(tp);
    }
    if let Some(ptc) = obj.get("parallel_tool_calls").and_then(Value::as_bool) {
        req.params.parallel_tool_calls = Some(ptc);
    }
    if let Some(r_obj) = obj.get("reasoning").and_then(Value::as_object) {
        if let Some(eff) = r_obj
            .get("effort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if eff.eq_ignore_ascii_case("none")
                || eff.eq_ignore_ascii_case("off")
                || eff.eq_ignore_ascii_case("disabled")
                || eff == "0"
            {
                req.params.thinking = ThinkingMode::Disabled;
            } else {
                req.params.effort = Some(CompactString::from(eff));
                req.params.thinking = ThinkingMode::Level {
                    level: CompactString::from(eff),
                };
            }
        }
    }
    if let Some(text_cfg) = obj.get("text").and_then(Value::as_object) {
        if let Some(fmt_val) = text_cfg.get("format").filter(|v| !v.is_null()) {
            req.params.response_format = Some(fmt_val.clone());
        }
    }
    if let Some(tier) = obj
        .get("service_tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req.params.service_tier = Some(CompactString::from(tier));
    }
    super::apply_cross_protocol_params(obj, &mut req)?;

    // 3. `input` (or fallback `messages` when `input` is absent, e.g. omp 19.4 / mixed clients)
    if let Some(input_val) = obj.get("input").filter(|v| !v.is_null()) {
        match input_val {
            Value::String(s) => {
                if s.is_empty() && !is_warmup && !has_prev_response_id {
                    return Err(WireError::InvalidRequest(
                        "`input` must not be empty".to_owned(),
                    ));
                }
                preview.push_tail(s);
                req.passthrough
                    .extra_fields
                    .insert("responses_input_was_string".to_owned(), Value::Bool(true));
                if !s.is_empty() {
                    push_anthropic_text_segments(
                        FlatRole::User,
                        s,
                        None,
                        None,
                        false,
                        req_mut(&mut req),
                    );
                }
            }
            Value::Array(items) => {
                if items.is_empty() && !is_warmup && !has_prev_response_id {
                    return Err(WireError::InvalidRequest(
                        "`input` array must not be empty".to_owned(),
                    ));
                }
                parse_responses_input_items(items, &mut req, &mut preview)?;
            }
            _ => {
                return Err(WireError::InvalidRequest(
                    "`input` must be a string or array of items".to_owned(),
                ));
            }
        }
    } else if let Some(msgs_val) = obj.get("messages").filter(|v| !v.is_null()) {
        let msgs = msgs_val.as_array().ok_or_else(|| {
            WireError::InvalidRequest("`messages` must be a JSON array".to_owned())
        })?;
        if msgs.is_empty() && !is_warmup && !has_prev_response_id {
            return Err(WireError::InvalidRequest(
                "`messages` array must not be empty".to_owned(),
            ));
        }
        parse_responses_input_items(msgs, &mut req, &mut preview)?;
    } else if !is_warmup && !has_prev_response_id {
        return Err(WireError::InvalidRequest(
            "`input` is required and must not be empty".to_owned(),
        ));
    }

    // 5. `PlatformPassthrough` & `session_key`
    if let Some(pck) = obj
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req.passthrough.prompt_cache_key = Some(pck.to_owned());
    }
    if let Some(prev_id) = obj
        .get("previous_response_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req.passthrough.previous_response_id = Some(prev_id.to_owned());
    }
    if let Some(inc_arr) = obj.get("include").and_then(Value::as_array) {
        req.passthrough.responses_include = inc_arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }

    let body_session = req
        .passthrough
        .prompt_cache_key
        .clone()
        .or_else(|| req.passthrough.previous_response_id.clone())
        .or_else(|| {
            ["conversation_id", "session_id", "thread_id"]
                .iter()
                .find_map(|k| {
                    obj.get(*k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
        })
        .or_else(|| {
            ["conversation", "thread"].iter().find_map(|k| {
                obj.get(*k).and_then(|c| {
                    c.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            c.get("id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        })
                })
            })
        })
        .or_else(|| {
            obj.get("client_metadata")
                .and_then(Value::as_object)
                .and_then(|meta| {
                    ["session_id", "thread_id"].iter().find_map(|k| {
                        meta.get(*k)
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
                | "instructions"
                | "input"
                | "messages"
                | "tools"
                | "tool_choice"
                | "max_output_tokens"
                | "max_tokens"
                | "max_completion_tokens"
                | "max_tokens_to_sample"
                | "temperature"
                | "top_p"
                | "top_k"
                | "frequency_penalty"
                | "presence_penalty"
                | "seed"
                | "parallel_tool_calls"
                | "service_tier"
                | "speed"
                | "prompt_cache_key"
                | "previous_response_id"
                | "include"
                | "stream"
                | "extra_body"
                | "google"
        ) || super::is_reserved_internal_extra_key(k.as_str())
        {
            continue;
        }
        req.passthrough.extra_fields.insert(k.clone(), v.clone());
    }

    preview.apply_to(&mut facts);
    facts.client_origin = detect_non_cc_client_origin(headers, &facts.system_preview);
    if is_agy_cli_identity_text(&facts.system_preview) {
        facts.client_origin = ClientOrigin::AgyCli { version: None };
    }
    facts.session_key = body_session.or_else(|| extract_header_session_key(headers));
    req.facts = facts;

    Ok(req)
}

#[inline]
fn req_mut(req: &mut NormalizedFlatRequest) -> &mut NormalizedFlatRequest {
    req
}

fn parse_responses_input_items(
    items: &[Value],
    req: &mut NormalizedFlatRequest,
    preview: &mut BoundedPreviewBuffers,
) -> Result<(), WireError> {
    let mut seen_assistant = false;
    let mut call_names: HashMap<String, String> = HashMap::new();

    for (idx, item_val) in items.iter().enumerate() {
        let iobj = item_val.as_object().ok_or_else(|| {
            WireError::InvalidRequest(format!("input[{idx}] must be a JSON object"))
        })?;
        let itype = iobj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("message");

        match itype {
            "message" => {
                let role_raw = iobj
                    .get("role")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("user");
                let r_lower = role_raw.to_ascii_lowercase();
                if r_lower == "system" || r_lower == "developer" {
                    let has_top_level_inst = req
                        .passthrough
                        .extra_fields
                        .get("responses_has_instructions")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    // Warmup caches the pending system prompt separately from input history.
                    let is_warmup =
                        req.passthrough.extra_fields.get("generate") == Some(&Value::Bool(false));
                    let role_hint = if r_lower == "developer" || has_top_level_inst || is_warmup {
                        DirectiveRole::Developer
                    } else {
                        DirectiveRole::System
                    };
                    let texts = extract_responses_text_from_content(iobj.get("content"))?;
                    for raw_t in texts {
                        if !seen_assistant {
                            preview.push_system(&raw_t);
                        }
                        if raw_t.is_empty() {
                            continue;
                        }
                        let position = if req.items.is_empty() {
                            DirectivePos::Leading
                        } else {
                            DirectivePos::AfterItem(req.items.len() - 1)
                        };
                        push_classified_directive(
                            &raw_t,
                            role_hint,
                            position,
                            false,
                            seen_assistant,
                            None,
                            None,
                            &mut req.directives,
                        );
                    }
                    continue;
                }

                if r_lower == "tool" {
                    let call_id = iobj
                        .get("tool_call_id")
                        .or_else(|| iobj.get("call_id"))
                        .or_else(|| iobj.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let tool_name = iobj
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| call_names.get(call_id.as_str()).cloned());
                    let (output_text, attachments) = extract_responses_tool_output(
                        iobj.get("content").or_else(|| iobj.get("output")),
                    )?;
                    req.items.push(FlatItem {
                        turn_index: 0,
                        role: FlatRole::User,
                        block: FlatBlock::ToolResult {
                            call_id,
                            tool_name,
                            output_text,
                            attachments,
                            is_error: iobj
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            loaded_tools: Vec::new(),
                        },
                        block_boundary: true,
                        cache_ttl: None,
                        cache_scope: None,
                        is_system_context: false,
                        readonly_protected: false,
                    });
                    continue;
                }
                let flat_role = match r_lower.as_str() {
                    "assistant" => {
                        seen_assistant = true;
                        FlatRole::Assistant
                    }
                    "user" => FlatRole::User,
                    other => {
                        return Err(WireError::InvalidRequest(format!(
                            "input[{idx}]: unsupported message role {other:?}"
                        )));
                    }
                };

                let phase = (flat_role == FlatRole::Assistant)
                    .then(|| {
                        iobj.get("phase")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(CompactString::from)
                    })
                    .flatten();

                let is_trailing_item = idx + 1 == items.len();
                parse_responses_message_content(
                    flat_role,
                    iobj.get("content"),
                    phase.as_ref(),
                    seen_assistant,
                    is_trailing_item,
                    req,
                    preview,
                )?;
            }
            "reasoning" => {
                seen_assistant = true;
                let item_id = iobj
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let mut summary_vec: Vec<String> = Vec::new();
                if let Some(s_arr) = iobj.get("summary").and_then(Value::as_array) {
                    for s_part in s_arr {
                        if let Some(t) = s_part.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                summary_vec.push(t.to_owned());
                            }
                        }
                    }
                }
                if summary_vec.is_empty() {
                    if let Ok(fallback_texts) =
                        extract_responses_text_from_content(iobj.get("content"))
                    {
                        for t in fallback_texts {
                            if !t.is_empty() {
                                summary_vec.push(t);
                            }
                        }
                    }
                }
                let enc_opt = iobj
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);

                if summary_vec.is_empty() && enc_opt.is_none() {
                    continue;
                }

                let text = (!summary_vec.is_empty()).then(|| summary_vec.join("\n"));
                let sealed =
                    enc_opt.map(|encrypted_content| SealedBlob::ResponsesEncryptedContent {
                        item_id,
                        encrypted_content,
                        summary: summary_vec,
                    });

                req.items.push(FlatItem {
                    turn_index: 0,
                    role: FlatRole::Assistant,
                    block: FlatBlock::Thinking {
                        text,
                        signature: None,
                        sealed,
                    },
                    block_boundary: true,
                    cache_ttl: None,
                    cache_scope: None,
                    is_system_context: false,
                    readonly_protected: true,
                });
            }
            "function_call" | "custom_tool_call" => {
                seen_assistant = true;
                let mut call_id = iobj
                    .get("call_id")
                    .or_else(|| iobj.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let raw_name = iobj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let ns = iobj
                    .get("namespace")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let name = qualify_namespaced_tool(ns, raw_name);
                if let Some(ns_str) = ns {
                    if !raw_name.is_empty() && !name.is_empty() {
                        req.passthrough.namespaced_tools.insert(
                            name.clone(),
                            (CompactString::from(ns_str), raw_name.to_owned()),
                        );
                    }
                }

                let args_json = if itype == "custom_tool_call" {
                    if call_id.trim().is_empty() && !name.is_empty() {
                        call_id = format!("call_custom_{idx}");
                    }
                    if !call_id.trim().is_empty() {
                        req.passthrough.custom_tool_call_ids.insert(call_id.clone());
                    }
                    if !name.is_empty() {
                        req.passthrough.custom_tool_names.insert(name.clone());
                    }
                    let raw_input = iobj.get("input").and_then(Value::as_str).unwrap_or("");
                    serde_json::to_string(&json!({ "input": raw_input }))
                        .unwrap_or_else(|_| "{}".to_owned())
                } else {
                    normalize_responses_arguments(iobj.get("arguments"))
                };

                if !call_id.is_empty() && !name.is_empty() {
                    call_names.insert(call_id.clone(), name.clone());
                }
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
            "function_call_output" | "custom_tool_call_output" => {
                let call_id = iobj
                    .get("call_id")
                    .or_else(|| iobj.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if itype == "custom_tool_call_output" && !call_id.trim().is_empty() {
                    req.passthrough.custom_tool_call_ids.insert(call_id.clone());
                }
                let tool_name = call_names.get(call_id.as_str()).cloned();
                let (output_text, attachments) = extract_responses_tool_output(iobj.get("output"))?;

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
            "additional_tools" => {
                let mut incoming: Vec<FlatToolDef> = Vec::new();
                if let Some(t_arr) = iobj.get("tools").and_then(Value::as_array) {
                    parse_responses_tools(t_arr, &mut incoming)?;
                } else if let Some(single) = iobj.get("tool") {
                    parse_responses_tools(std::slice::from_ref(single), &mut incoming)?;
                }
                for new_tool in incoming {
                    if let Some(existing) = req.tools.iter().find(|t| t.name == new_tool.name) {
                        if existing.input_schema != new_tool.input_schema {
                            return Err(WireError::InvalidRequest(format!(
                                "additional_tools defines conflicting schema for tool `{}`",
                                new_tool.name
                            )));
                        }
                        // Identical schema -> idempotent dedup.
                    } else {
                        req.tools.push(new_tool);
                    }
                }
            }
            "configuration_update" => {
                let cfg_obj = iobj
                    .get("configuration")
                    .or_else(|| iobj.get("config"))
                    .and_then(Value::as_object)
                    .unwrap_or(iobj);
                if let Some(inst) = cfg_obj
                    .get("instructions")
                    .or_else(|| cfg_obj.get("system"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if !seen_assistant {
                        preview.push_system(inst);
                    }
                    let position = if req.items.is_empty() {
                        DirectivePos::Leading
                    } else {
                        DirectivePos::AfterItem(req.items.len() - 1)
                    };
                    push_classified_directive(
                        inst,
                        DirectiveRole::System,
                        position,
                        false,
                        seen_assistant,
                        None,
                        None,
                        &mut req.directives,
                    );
                }
                if let Some(tc_val) = cfg_obj.get("tool_choice").filter(|v| !v.is_null()) {
                    req.tool_choice =
                        parse_responses_tool_choice(tc_val, &mut req.passthrough.namespaced_tools)?;
                }
                if let Some(ptc) = cfg_obj.get("parallel_tool_calls").and_then(Value::as_bool) {
                    req.params.parallel_tool_calls = Some(ptc);
                }
                if let Some(r_obj) = cfg_obj.get("reasoning").and_then(Value::as_object) {
                    if let Some(eff) = r_obj
                        .get("effort")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        if matches!(
                            eff.to_ascii_lowercase().as_str(),
                            "none" | "off" | "disabled" | "0"
                        ) {
                            req.params.thinking = ThinkingMode::Disabled;
                            req.params.effort = Some(CompactString::const_new("none"));
                        } else {
                            req.params.effort = Some(CompactString::from(eff));
                            req.params.thinking = ThinkingMode::Level {
                                level: CompactString::from(eff),
                            };
                        }
                    }
                } else if let Some(eff) = cfg_obj
                    .get("reasoning_effort")
                    .or_else(|| cfg_obj.get("effort"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if matches!(
                        eff.to_ascii_lowercase().as_str(),
                        "none" | "off" | "disabled" | "0"
                    ) {
                        req.params.thinking = ThinkingMode::Disabled;
                        req.params.effort = Some(CompactString::const_new("none"));
                    } else {
                        req.params.effort = Some(CompactString::from(eff));
                        req.params.thinking = ThinkingMode::Level {
                            level: CompactString::from(eff),
                        };
                    }
                }
                if let Some(fmt_val) = cfg_obj
                    .get("text")
                    .and_then(Value::as_object)
                    .and_then(|t| t.get("format"))
                    .or_else(|| cfg_obj.get("response_format"))
                    .filter(|v| !v.is_null())
                {
                    req.params.response_format = Some(fmt_val.clone());
                }
            }
            "agent_message" => {
                seen_assistant = true;
                let is_trailing_item = idx + 1 == items.len();
                let phase = iobj
                    .get("phase")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(CompactString::from);
                if let Some(content) = iobj.get("content") {
                    parse_responses_message_content(
                        FlatRole::Assistant,
                        Some(content),
                        phase.as_ref(),
                        seen_assistant,
                        is_trailing_item,
                        req,
                        preview,
                    )?;
                } else if let Some(text) = iobj
                    .get("text")
                    .or_else(|| iobj.get("message"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    preview.push_assistant_tail_text(text, is_trailing_item);
                    let start_len = req.items.len();
                    push_anthropic_text_segments(
                        FlatRole::Assistant,
                        text,
                        None,
                        None,
                        seen_assistant,
                        req,
                    );
                    if let Some(p) = phase.as_ref() {
                        for item in &mut req.items[start_len..] {
                            if let FlatBlock::Text {
                                phase: ref mut phase_slot,
                                ..
                            } = item.block
                            {
                                *phase_slot = Some(p.clone());
                            }
                        }
                    }
                }
            }
            "input_image" | "output_image" | "input_file" | "input_audio" | "output_audio"
            | "audio_url" | "video_url" | "input_video" => {
                if let Some(media) = parse_responses_media_part(itype, iobj) {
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
            "item_reference"
            | "local_shell_call_output"
            | "shell_call_output"
            | "apply_patch_call_output"
            | "computer_call_output"
            | "tool_search_output"
            | "video_metadata_call_output"
            | "video_read_call_output"
            | "web_search_call_output"
            | "mcp_call_output" => {
                req.items.push(FlatItem {
                    turn_index: 0,
                    role: FlatRole::User,
                    block: FlatBlock::Thinking {
                        text: None,
                        signature: None,
                        sealed: Some(SealedBlob::Opaque {
                            proto: VendorProto::OpenAiResponses,
                            payload: item_val.clone(),
                        }),
                    },
                    block_boundary: true,
                    cache_ttl: None,
                    cache_scope: None,
                    is_system_context: false,
                    readonly_protected: true,
                });
            }
            _ => {
                // Hosted calls (`web_search_call`, `compaction`, `mcp_call`, etc.)
                seen_assistant = true;
                req.items.push(FlatItem {
                    turn_index: 0,
                    role: FlatRole::Assistant,
                    block: FlatBlock::Thinking {
                        text: None,
                        signature: None,
                        sealed: Some(SealedBlob::Opaque {
                            proto: VendorProto::OpenAiResponses,
                            payload: item_val.clone(),
                        }),
                    },
                    block_boundary: true,
                    cache_ttl: None,
                    cache_scope: None,
                    is_system_context: false,
                    readonly_protected: true,
                });
            }
        }
    }

    Ok(())
}

fn normalize_responses_arguments(raw_args: Option<&Value>) -> String {
    match raw_args {
        None | Some(Value::Null) => "{}".to_owned(),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                "{}".to_owned()
            } else if serde_json::from_str::<Value>(trimmed).is_ok() {
                trimmed.to_owned()
            } else {
                serde_json::to_string(&json!({ "input": s })).unwrap_or_else(|_| "{}".to_owned())
            }
        }
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_owned()),
    }
}

fn extract_responses_text_from_content(content: Option<&Value>) -> Result<Vec<String>, WireError> {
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
            for entry in arr {
                if let Some(s) = entry.as_str() {
                    if !s.is_empty() {
                        out.push(s.to_owned());
                    }
                    continue;
                }
                let pobj = entry.as_object().ok_or_else(|| {
                    WireError::InvalidRequest("Responses content part must be an object".into())
                })?;
                let ptype = pobj.get("type").and_then(Value::as_str).unwrap_or("text");
                match ptype {
                    "input_text" | "output_text" | "text" | "summary_text" | "" => {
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
                    _ => {}
                }
            }
            Ok(out)
        }
        _ => Err(WireError::InvalidRequest(
            "Responses message `content` must be string, array, or null".into(),
        )),
    }
}

fn parse_responses_media_part(ptype: &str, pobj: &Map<String, Value>) -> Option<FlatMedia> {
    match ptype {
        "input_image" | "output_image" => {
            let detail = pobj
                .get("detail")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(CompactString::from);
            let raw_url = match pobj.get("image_url") {
                Some(Value::String(s)) => s.trim(),
                Some(Value::Object(o)) => o.get("url").and_then(Value::as_str).unwrap_or("").trim(),
                _ => "",
            };
            if !raw_url.is_empty() {
                if let Some((mime, data)) = split_data_url(raw_url) {
                    return Some(FlatMedia {
                        kind: MediaKind::Image,
                        media_type: mime,
                        source: MediaSource::Base64 { data },
                        detail,
                        filename: None,
                        context: None,
                        citations: None,
                        video_metadata: None,
                        media_resolution: None,
                    });
                }
                return Some(FlatMedia {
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
                });
            }
            let fid = pobj
                .get("file_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            Some(FlatMedia {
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
            })
        }
        "input_file" => {
            let filename = pobj
                .get("filename")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let file_media = |kind, media_type, source| FlatMedia {
                kind,
                media_type,
                source,
                detail: None,
                filename: filename.clone(),
                context: None,
                citations: None,
                video_metadata: None,
                media_resolution: None,
            };
            if let Some(fid) = pobj
                .get("file_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let (kind, media_type) = classify_file_attachment(None, filename.as_deref());
                return Some(file_media(
                    kind,
                    media_type,
                    MediaSource::FileId {
                        file_id: fid.to_owned(),
                    },
                ));
            }
            if let Some(furl) = pobj
                .get("file_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if gateway_ir::is_local_file_reference(furl) {
                    return None;
                }
                let name = filename.as_deref().or(Some(furl));
                let (kind, media_type) = classify_file_attachment(None, name);
                return Some(file_media(
                    kind,
                    media_type,
                    MediaSource::Url {
                        url: furl.to_owned(),
                    },
                ));
            }
            let raw_data = pobj.get("file_data").and_then(Value::as_str)?.trim();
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
            Some(file_media(kind, media_type, MediaSource::Base64 { data }))
        }
        // Official Codex `input_audio` (`AudioReference`): `{audio_url: "data:audio/..."}` or
        // `{file_id}`; legacy Chat-style `{input_audio: {data, format}}` stays accepted.
        "input_audio" | "output_audio" => {
            if let Some(fid) = pobj
                .get("file_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let filename = pobj
                    .get("filename")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let media_type = filename
                    .as_deref()
                    .and_then(gateway_ir::audio_video_mime_from_name)
                    .filter(|(k, _)| *k == MediaKind::Audio)
                    .map_or(CompactString::const_new("audio/wav"), |(_, m)| {
                        CompactString::const_new(m)
                    });
                return Some(FlatMedia {
                    kind: MediaKind::Audio,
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
                });
            }
            if let Some(url) = pobj.get("audio_url").and_then(Value::as_str) {
                return av_media_from_reference(MediaKind::Audio, url, None, None);
            }
            let aobj = pobj
                .get("input_audio")
                .and_then(Value::as_object)
                .unwrap_or(pobj);
            let data = aobj.get("data").and_then(Value::as_str)?;
            let fmt = aobj.get("format").and_then(Value::as_str);
            av_media_from_reference(MediaKind::Audio, data, fmt, None)
        }
        "audio_url" | "video_url" | "input_video" => {
            let kind = if ptype == "audio_url" {
                MediaKind::Audio
            } else {
                MediaKind::Video
            };
            let field = if ptype == "input_video" {
                "video_url"
            } else {
                ptype
            };
            let (url, mime) = match pobj.get(field)? {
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
        _ => None,
    }
}

fn parse_responses_message_content(
    role: FlatRole,
    content: Option<&Value>,
    phase: Option<&CompactString>,
    seen_assistant: bool,
    is_trailing_item: bool,
    req: &mut NormalizedFlatRequest,
    preview: &mut BoundedPreviewBuffers,
) -> Result<(), WireError> {
    let Some(c) = content else {
        return Ok(());
    };
    let start_len = req.items.len();
    let res = match c {
        Value::Null => Ok(()),
        Value::String(s) => {
            match role {
                FlatRole::User => preview.push_tail(s),
                FlatRole::Assistant => preview.push_assistant_tail_text(s, is_trailing_item),
            }
            if !s.is_empty() {
                push_anthropic_text_segments(role, s, None, None, seen_assistant, req);
            }
            Ok(())
        }
        Value::Array(arr) => {
            for (idx, part) in arr.iter().enumerate() {
                if let Some(s) = part.as_str() {
                    match role {
                        FlatRole::User => preview.push_tail(s),
                        FlatRole::Assistant => {
                            preview.push_assistant_tail_text(s, is_trailing_item)
                        }
                    }
                    if !s.is_empty() {
                        push_anthropic_text_segments(role, s, None, None, seen_assistant, req);
                    }
                    continue;
                }
                let pobj = part.as_object().ok_or_else(|| {
                    WireError::InvalidRequest(format!(
                        "Responses message content[{idx}] must be an object"
                    ))
                })?;
                let ptype = pobj.get("type").and_then(Value::as_str).unwrap_or("text");
                match ptype {
                    "input_text" | "output_text" | "text" | "" => {
                        if let Some(t) = pobj.get("text").and_then(Value::as_str) {
                            match role {
                                FlatRole::User => preview.push_tail(t),
                                FlatRole::Assistant => {
                                    preview.push_assistant_tail_text(t, is_trailing_item)
                                }
                            }
                            if !t.is_empty() {
                                push_anthropic_text_segments(
                                    role,
                                    t,
                                    None,
                                    None,
                                    seen_assistant,
                                    req,
                                );
                            }
                        }
                    }
                    "refusal" => {
                        if let Some(r) = pobj.get("refusal").and_then(Value::as_str) {
                            if !r.is_empty() {
                                push_anthropic_text_segments(
                                    role,
                                    r,
                                    None,
                                    None,
                                    seen_assistant,
                                    req,
                                );
                            }
                        }
                    }
                    "input_image" | "output_image" | "input_file" | "input_audio"
                    | "output_audio" | "audio_url" | "video_url" | "input_video" => {
                        if let Some(media) = parse_responses_media_part(ptype, pobj) {
                            req.items.push(FlatItem {
                                turn_index: 0,
                                role,
                                block: FlatBlock::Media(media),
                                block_boundary: true,
                                cache_ttl: None,
                                cache_scope: None,
                                is_system_context: false,
                                readonly_protected: true,
                            });
                        }
                    }
                    // A native reference is not a file attachment or a URL. Keep it
                    // in sequence with the other content parts for Responses replay.
                    "input_video_reference" if role != FlatRole::User => {
                        return Err(WireError::InvalidRequest(
                            "input_video_reference requires a user message".into(),
                        ));
                    }
                    "input_video_reference"
                    | "compaction"
                    | "compaction_summary"
                    | "compactionSummary" => {
                        req.items.push(FlatItem {
                            turn_index: 0,
                            role,
                            block: FlatBlock::Thinking {
                                text: None,
                                signature: None,
                                sealed: Some(SealedBlob::Opaque {
                                    proto: VendorProto::OpenAiResponses,
                                    payload: part.clone(),
                                }),
                            },
                            block_boundary: true,
                            cache_ttl: None,
                            cache_scope: None,
                            is_system_context: false,
                            readonly_protected: true,
                        });
                    }
                    _ => {}
                }
            }
            Ok(())
        }
        _ => Err(WireError::InvalidRequest(
            "Responses message `content` must be string, array, or null".into(),
        )),
    };
    if res.is_ok() {
        if let Some(p) = phase {
            for item in &mut req.items[start_len..] {
                if item.role == FlatRole::Assistant {
                    if let FlatBlock::Text {
                        phase: ref mut phase_slot,
                        ..
                    } = item.block
                    {
                        *phase_slot = Some(p.clone());
                    }
                }
            }
        }
    }
    res
}

fn extract_responses_tool_output(
    output: Option<&Value>,
) -> Result<(String, Vec<FlatMedia>), WireError> {
    let Some(out_val) = output else {
        return Ok((String::new(), Vec::new()));
    };
    match out_val {
        Value::Null => Ok((String::new(), Vec::new())),
        Value::String(s) => Ok((s.clone(), Vec::new())),
        Value::Array(arr) => {
            let mut texts = Vec::new();
            let mut attachments = Vec::new();
            for entry in arr {
                if let Some(s) = entry.as_str() {
                    texts.push(s.to_owned());
                    continue;
                }
                let Some(pobj) = entry.as_object() else {
                    continue;
                };
                let ptype = pobj
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("input_text");
                if matches!(ptype, "input_text" | "output_text" | "text" | "") {
                    if let Some(t) = pobj.get("text").and_then(Value::as_str) {
                        texts.push(t.to_owned());
                    }
                } else if let Some(media) = parse_responses_media_part(ptype, pobj) {
                    attachments.push(media);
                }
            }
            Ok((texts.join("\n"), attachments))
        }
        other => Ok((other.to_string(), Vec::new())),
    }
}

fn parse_responses_tools(arr: &[Value], out: &mut Vec<FlatToolDef>) -> Result<(), WireError> {
    for (idx, tool_val) in arr.iter().enumerate() {
        let tobj = tool_val.as_object().ok_or_else(|| {
            WireError::InvalidRequest(format!("tools[{idx}] must be a JSON object"))
        })?;
        let ty = tobj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("function");

        match ty {
            "namespace" => {
                let ns_name = tobj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let ns_desc = tobj
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let inner_tools = tobj
                    .get("tools")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                for inner in inner_tools {
                    let Some(iobj) = inner.as_object() else {
                        continue;
                    };
                    let ity = iobj
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("function");
                    let raw_name = iobj
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    let qname = qualify_namespaced_tool(Some(ns_name), raw_name);
                    if qname.is_empty() {
                        continue;
                    }
                    let mut def = build_responses_single_tool(ity, qname, iobj, inner);
                    if !ns_name.is_empty()
                        && !ns_name.eq_ignore_ascii_case("functions")
                        && !raw_name.is_empty()
                    {
                        def.namespace = Some(CompactString::from(ns_name));
                        def.namespace_raw_name = Some(raw_name.to_owned());
                        def.namespace_description = ns_desc.clone();
                    }
                    out.push(def);
                }
            }
            "function" | "custom" => {
                let fn_obj = tobj
                    .get("function")
                    .and_then(Value::as_object)
                    .unwrap_or(tobj);
                let raw_name = fn_obj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                let ns = tobj
                    .get("namespace")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("functions"));
                let qname = qualify_namespaced_tool(ns, raw_name);
                if qname.is_empty() {
                    return Err(WireError::InvalidRequest(format!(
                        "tools[{idx}].name is required"
                    )));
                }
                let mut def = build_responses_single_tool(ty, qname, fn_obj, tool_val);
                if let Some(ns_str) = ns {
                    if !raw_name.is_empty() {
                        def.namespace = Some(CompactString::from(ns_str));
                        def.namespace_raw_name = Some(raw_name.to_owned());
                    }
                }
                out.push(def);
            }
            "tool_search"
                if tobj
                    .get("execution")
                    .and_then(Value::as_str)
                    .is_some_and(|e| e.eq_ignore_ascii_case("client")) =>
            {
                let name = tobj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("tool_search")
                    .to_owned();
                let description = tobj
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let input_schema = tobj
                    .get("parameters")
                    .or_else(|| tobj.get("input_schema"))
                    .cloned()
                    .unwrap_or_else(|| {
                        json!({
                            "type": "object",
                            "properties": {
                                "query": { "type": "string" }
                            },
                            "required": ["query"]
                        })
                    });
                let mut def = FlatToolDef::function(name, description, input_schema);
                def.raw_server_spec = Some(tool_val.clone());
                out.push(def);
            }
            _ => {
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
    }
    Ok(())
}

fn build_responses_single_tool(
    ty: &str,
    name: String,
    tobj: &Map<String, Value>,
    raw_val: &Value,
) -> FlatToolDef {
    let description = tobj
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if ty == "custom" {
        // Freeform custom tool (`apply_patch` / `exec`): preserve `custom_tool = true` +
        // `raw_server_spec` for native Responses upstreams while keeping canonical `{"input": string}`
        // fallback schema for cross-protocol upstreams (parity spec §2.1 #3).
        return FlatToolDef {
            name,
            description,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "input": { "type": "string" }
                },
                "required": ["input"],
                "additionalProperties": false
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
            raw_server_spec: Some(raw_val.clone()),
        };
    }

    let input_schema = tobj
        .get("parameters")
        .or_else(|| tobj.get("input_schema"))
        .cloned()
        .unwrap_or_else(|| json!({"type": "object"}));
    let strict = tobj.get("strict").and_then(Value::as_bool);
    FlatToolDef {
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
    }
}

fn parse_responses_tool_choice(
    tc_val: &Value,
    namespaced_tools: &mut BTreeMap<String, (CompactString, String)>,
) -> Result<ToolChoice, WireError> {
    if let Some(s) = tc_val.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(ToolChoice::Auto),
            "none" => Ok(ToolChoice::None),
            "required" | "any" => Ok(ToolChoice::Any),
            other => Ok(ToolChoice::Tool {
                name: other.to_owned(),
            }),
        };
    }
    let obj = tc_val.as_object().ok_or_else(|| {
        WireError::InvalidRequest("`tool_choice` must be string or object".into())
    })?;
    let ty = obj.get("type").and_then(Value::as_str).unwrap_or("").trim();
    let ty_lower = ty.to_ascii_lowercase();
    if ty_lower == "allowed_tools" {
        let submode = obj.get("mode").and_then(Value::as_str).unwrap_or("auto");
        let tools = obj
            .get("tools")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| {
                        let raw = t.get("name").and_then(Value::as_str).map(str::trim)?;
                        let ns = t
                            .get("namespace")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let q = qualify_namespaced_tool(ns, raw);
                        if let Some(ns_str) = ns {
                            if !raw.is_empty() && !q.is_empty() {
                                namespaced_tools.insert(
                                    q.clone(),
                                    (CompactString::from(ns_str), raw.to_owned()),
                                );
                            }
                        }
                        (!q.is_empty()).then_some(q)
                    })
                    .collect()
            })
            .unwrap_or_default();
        return Ok(ToolChoice::Allowed {
            submode: CompactString::from(submode),
            tools,
        });
    }
    let raw_name = obj
        .get("name")
        .or_else(|| obj.get("function").and_then(|f| f.get("name")))
        .or_else(|| obj.get("custom").and_then(|c| c.get("name")))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let ns = obj
        .get("namespace")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let qname = qualify_namespaced_tool(ns, raw_name);
    if !qname.is_empty() {
        if let Some(ns_str) = ns {
            if !raw_name.is_empty() {
                namespaced_tools.insert(
                    qname.clone(),
                    (CompactString::from(ns_str), raw_name.to_owned()),
                );
            }
        }
        return Ok(ToolChoice::Tool { name: qname });
    }
    match ty_lower.as_str() {
        "auto" | "custom" => return Ok(ToolChoice::Auto),
        "none" => return Ok(ToolChoice::None),
        "required" | "any" | "function" | "tool" => return Ok(ToolChoice::Any),
        _ => {}
    }
    if !ty.is_empty() {
        return Ok(ToolChoice::Tool {
            name: ty.to_owned(),
        });
    }
    Ok(ToolChoice::Auto)
}

// ============================================================================
// OpenAI Responses Stream Encoder (HTTP SSE & WebSocket Bare JSON, #22 Iron Law 1 & 6)
// ============================================================================

fn is_response_annotation(value: &Value) -> bool {
    matches!(
        value["type"].as_str(),
        Some("url_citation" | "file_citation" | "container_file_citation" | "file_path")
    )
}

/// Native Responses video callbacks and results, shared by the decoder and encoder.
pub fn is_responses_video_item(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some(
            "video_metadata_call"
                | "video_read_call"
                | "video_metadata_call_output"
                | "video_read_call_output"
        )
    )
}

#[derive(Debug)]
enum ActiveResponsesItem {
    Reasoning {
        upstream_index: u32,
        output_index: usize,
        item_id: String,
        summary_opened: bool,
        text_buf: String,
        encrypted_content: Option<String>,
        preset_summary: Vec<String>,
    },
    Message {
        upstream_index: u32,
        output_index: usize,
        item_id: String,
        text_buf: String,
        phase: Option<CompactString>,
        annotations: Vec<Value>,
    },
}

#[derive(Debug, Default)]
enum CustomInputStreamMode {
    #[default]
    SeekingPrefix,
    StreamingString,
    DoneStreaming,
    FallbackAtClose,
}

/// Incremental unescaper turning streamed JSON `{"input":"<escaped>"}` chunks back into live
/// `response.custom_tool_call_input.delta` pieces regardless of SSE/redaction chunk boundaries.
#[derive(Debug, Default)]
struct CustomInputStreamState {
    mode: CustomInputStreamMode,
    pending: String,
    emitted_input: String,
}

impl CustomInputStreamState {
    fn push_json_chunk(&mut self, chunk: &str) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        match self.mode {
            CustomInputStreamMode::DoneStreaming | CustomInputStreamMode::FallbackAtClose => {
                String::new()
            }
            CustomInputStreamMode::StreamingString => self.feed_string_chars(chunk),
            CustomInputStreamMode::SeekingPrefix => {
                self.pending.push_str(chunk);
                let s = self
                    .pending
                    .trim_start_matches(|c: char| c.is_ascii_whitespace());
                if s.is_empty() {
                    return String::new();
                }
                let Some(s) = s.strip_prefix('{') else {
                    self.mode = CustomInputStreamMode::FallbackAtClose;
                    self.pending.clear();
                    return String::new();
                };
                let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
                if s.is_empty() {
                    return String::new();
                }
                const KEY_LIT: &str = "\"input\"";
                if s.len() < KEY_LIT.len() {
                    if !KEY_LIT.starts_with(s) {
                        self.mode = CustomInputStreamMode::FallbackAtClose;
                        self.pending.clear();
                    }
                    return String::new();
                }
                let Some(s) = s.strip_prefix(KEY_LIT) else {
                    self.mode = CustomInputStreamMode::FallbackAtClose;
                    self.pending.clear();
                    return String::new();
                };
                let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
                if s.is_empty() {
                    return String::new();
                }
                let Some(s) = s.strip_prefix(':') else {
                    self.mode = CustomInputStreamMode::FallbackAtClose;
                    self.pending.clear();
                    return String::new();
                };
                let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
                if s.is_empty() {
                    return String::new();
                }
                let Some(rem) = s.strip_prefix('"') else {
                    self.mode = CustomInputStreamMode::FallbackAtClose;
                    self.pending.clear();
                    return String::new();
                };
                let remainder = rem.to_owned();
                self.pending.clear();
                self.mode = CustomInputStreamMode::StreamingString;
                self.feed_string_chars(&remainder)
            }
        }
    }

    fn feed_string_chars(&mut self, chars_in: &str) -> String {
        let mut delta = String::new();
        for ch in chars_in.chars() {
            if !matches!(self.mode, CustomInputStreamMode::StreamingString) {
                break;
            }
            if self.pending.is_empty() {
                match ch {
                    '"' => {
                        self.mode = CustomInputStreamMode::DoneStreaming;
                        break;
                    }
                    '\\' => self.pending.push('\\'),
                    _ => delta.push(ch),
                }
                continue;
            }

            self.pending.push(ch);
            match self.pending.len() {
                2 => match ch {
                    '"' => {
                        delta.push('"');
                        self.pending.clear();
                    }
                    '\\' => {
                        delta.push('\\');
                        self.pending.clear();
                    }
                    '/' => {
                        delta.push('/');
                        self.pending.clear();
                    }
                    'b' => {
                        delta.push('\u{0008}');
                        self.pending.clear();
                    }
                    'f' => {
                        delta.push('\u{000c}');
                        self.pending.clear();
                    }
                    'n' => {
                        delta.push('\n');
                        self.pending.clear();
                    }
                    'r' => {
                        delta.push('\r');
                        self.pending.clear();
                    }
                    't' => {
                        delta.push('\t');
                        self.pending.clear();
                    }
                    'u' => {}
                    _ => {
                        delta.push(ch);
                        self.pending.clear();
                    }
                },
                3..=5 => {}
                6 => {
                    if let Ok(code) = u16::from_str_radix(&self.pending[2..6], 16) {
                        if !(0xD800..=0xDBFF).contains(&code) {
                            delta.push(char::from_u32(u32::from(code)).unwrap_or('\u{FFFD}'));
                            self.pending.clear();
                        }
                    } else {
                        self.mode = CustomInputStreamMode::FallbackAtClose;
                        self.pending.clear();
                        break;
                    }
                }
                7 => {
                    if ch != '\\' {
                        delta.push('\u{FFFD}');
                        self.pending.clear();
                        if ch == '"' {
                            self.mode = CustomInputStreamMode::DoneStreaming;
                            break;
                        }
                        delta.push(ch);
                    }
                }
                8 => {
                    if ch != 'u' {
                        delta.push('\u{FFFD}');
                        self.pending.clear();
                        match ch {
                            '"' => delta.push('"'),
                            '\\' => delta.push('\\'),
                            '/' => delta.push('/'),
                            'b' => delta.push('\u{0008}'),
                            'f' => delta.push('\u{000c}'),
                            'n' => delta.push('\n'),
                            'r' => delta.push('\r'),
                            't' => delta.push('\t'),
                            _ => delta.push(ch),
                        }
                    }
                }
                9..=11 => {}
                12 => {
                    let hi = u16::from_str_radix(&self.pending[2..6], 16).unwrap_or(0);
                    if let Ok(lo) = u16::from_str_radix(&self.pending[8..12], 16) {
                        if (0xDC00..=0xDFFF).contains(&lo) {
                            let cp =
                                0x10000 + (u32::from(hi - 0xD800) << 10) + u32::from(lo - 0xDC00);
                            delta.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                        } else {
                            delta.push('\u{FFFD}');
                            delta.push(char::from_u32(u32::from(lo)).unwrap_or('\u{FFFD}'));
                        }
                    } else {
                        delta.push('\u{FFFD}');
                    }
                    self.pending.clear();
                }
                _ => self.pending.clear(),
            }
        }
        if !delta.is_empty() {
            self.emitted_input.push_str(&delta);
        }
        delta
    }
}

#[derive(Debug)]
struct ActiveToolCallItem {
    output_index: usize,
    item_id: String,
    call_id: String,
    name: String,
    namespace: Option<CompactString>,
    is_custom: bool,
    args_buf: String,
    custom_stream: CustomInputStreamState,
    closed: bool,
}

#[derive(Debug, Default)]
pub struct OpenAiResponsesStreamEncoder {
    response_tier: Option<CompactString>,
    /// When `true`, writes newline-delimited bare JSON event objects (1 line = 1 WebSocket message)
    /// without `event:` / `data:` SSE wrappers.
    ws_bare_json: bool,
    codex_keepalive: bool,
    custom_tool_names: HashSet<String>,
    namespaced_tools: BTreeMap<String, (CompactString, String)>,
    pending_reasoning_item_ids: HashMap<u32, String>,
    response_id: String,
    model: String,
    created_at: u64,
    seq: u64,
    emitted_preamble: bool,
    saw_stop: bool,
    saw_error: bool,
    active_item: Option<ActiveResponsesItem>,
    tool_items: HashMap<u32, ActiveToolCallItem>,
    video_output_indices: HashMap<u32, usize>,
    ignored_indices: HashSet<u32>,
    next_output_index: usize,
    completed_output: Vec<(usize, Value)>,
    usage: FlatUsage,
}

impl OpenAiResponsesStreamEncoder {
    pub fn new_sse() -> Self {
        Self::default()
    }

    pub fn new_websocket() -> Self {
        Self {
            ws_bare_json: true,
            ..Self::default()
        }
    }

    pub fn with_user_agent(mut self, user_agent: &str) -> Self {
        self.codex_keepalive = crate::should_use_codex_responses_keepalive(user_agent);
        self
    }

    pub fn with_custom_tools<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for name in names {
            let s = name.into();
            if !s.trim().is_empty() {
                self.custom_tool_names.insert(s);
            }
        }
        self
    }

    pub fn with_namespaced_tools(
        mut self,
        tools: BTreeMap<String, (CompactString, String)>,
    ) -> Self {
        self.namespaced_tools = tools;
        self
    }

    pub fn is_websocket_mode(&self) -> bool {
        self.ws_bare_json
    }

    /// Encodes a single [`FlatStreamEvent`] into individual bare JSON strings ready to transmit
    /// one-by-one as WebSocket text frames.
    pub fn encode_ws_frames(&mut self, ev: FlatStreamEvent) -> Result<Vec<String>, WireError> {
        let prev_mode = self.ws_bare_json;
        self.ws_bare_json = true;
        let mut buf = BytesMut::new();
        let res = self.encode(ev, &mut buf);
        self.ws_bare_json = prev_mode;
        res?;
        let text = std::str::from_utf8(&buf)
            .map_err(|e| WireError::MalformedStream(format!("invalid UTF-8 in WS frame: {e}")))?;
        Ok(text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn created_ts(&mut self) -> u64 {
        if self.created_at == 0 {
            self.created_at = unix_timestamp_secs();
        }
        self.created_at
    }

    fn effective_response_id(&mut self) -> String {
        let ts = self.created_ts();
        if self.response_id.is_empty() {
            self.response_id = ensure_resp_prefix("", &self.model, ts);
        } else if !self.response_id.starts_with("resp_") {
            self.response_id = format!("resp_{}", self.response_id);
        }
        self.response_id.clone()
    }

    #[inline]
    fn write_typed_event_payload<T: Serialize>(
        &self,
        out: &mut BytesMut,
        event_type: &str,
        payload: &T,
    ) {
        use bytes::BufMut as _;
        if self.ws_bare_json {
            let start = out.len();
            if serde_json::to_writer(out.writer(), payload).is_err() {
                out.truncate(start);
                out.extend_from_slice(b"{}");
            }
            out.extend_from_slice(b"\n");
        } else {
            out.extend_from_slice(b"event: ");
            out.extend_from_slice(event_type.as_bytes());
            out.extend_from_slice(b"\ndata: ");
            let start = out.len();
            if serde_json::to_writer(out.writer(), payload).is_err() {
                out.truncate(start);
                out.extend_from_slice(b"{}");
            }
            out.extend_from_slice(b"\n\n");
        }
    }

    fn emit_event(&mut self, out: &mut BytesMut, event_type: &str, mut fields: Map<String, Value>) {
        let seq = self.seq;
        self.seq += 1;
        fields.insert("type".to_owned(), Value::String(event_type.to_owned()));
        fields.insert("sequence_number".to_owned(), Value::Number(seq.into()));
        let val = Value::Object(fields);
        self.write_typed_event_payload(out, event_type, &val);
    }

    fn ensure_preamble(&mut self, out: &mut BytesMut) {
        if self.emitted_preamble {
            return;
        }
        self.emitted_preamble = true;
        let id = self.effective_response_id();
        let created_at = self.created_ts();
        let base_resp = json!({
            "id": id,
            "object": "response",
            "created_at": created_at,
            "status": "in_progress",
            "model": self.model,
            "output": [],
        });

        let mut created_fields = Map::new();
        created_fields.insert("response".to_owned(), base_resp.clone());
        self.emit_event(out, "response.created", created_fields);

        let mut in_prog_fields = Map::new();
        in_prog_fields.insert("response".to_owned(), base_resp);
        self.emit_event(out, "response.in_progress", in_prog_fields);
    }

    fn close_active_item(&mut self, out: &mut BytesMut) {
        let Some(active) = self.active_item.take() else {
            return;
        };
        match active {
            ActiveResponsesItem::Reasoning {
                output_index,
                item_id,
                summary_opened,
                text_buf,
                encrypted_content,
                preset_summary,
                ..
            } => {
                if summary_opened {
                    let mut done_txt = Map::new();
                    done_txt.insert("item_id".to_owned(), Value::String(item_id.clone()));
                    done_txt.insert(
                        "output_index".to_owned(),
                        Value::Number(output_index.into()),
                    );
                    done_txt.insert("summary_index".to_owned(), Value::Number(0.into()));
                    done_txt.insert("text".to_owned(), Value::String(text_buf.clone()));
                    self.emit_event(out, "response.reasoning_summary_text.done", done_txt);

                    let mut done_part = Map::new();
                    done_part.insert("item_id".to_owned(), Value::String(item_id.clone()));
                    done_part.insert(
                        "output_index".to_owned(),
                        Value::Number(output_index.into()),
                    );
                    done_part.insert("summary_index".to_owned(), Value::Number(0.into()));
                    done_part.insert(
                        "part".to_owned(),
                        json!({
                            "type": "summary_text",
                            "text": text_buf,
                        }),
                    );
                    self.emit_event(out, "response.reasoning_summary_part.done", done_part);
                }

                let summary_arr: Vec<Value> = if !text_buf.is_empty() {
                    vec![json!({ "type": "summary_text", "text": text_buf })]
                } else {
                    preset_summary
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .map(|s| json!({ "type": "summary_text", "text": s }))
                        .collect()
                };

                let mut item_obj = Map::new();
                item_obj.insert("type".to_owned(), Value::String("reasoning".to_owned()));
                item_obj.insert("id".to_owned(), Value::String(item_id));
                item_obj.insert("summary".to_owned(), Value::Array(summary_arr));
                if let Some(enc) = encrypted_content {
                    item_obj.insert("encrypted_content".to_owned(), Value::String(enc));
                }
                let item_val = Value::Object(item_obj);

                let mut done_item = Map::new();
                done_item.insert(
                    "output_index".to_owned(),
                    Value::Number(output_index.into()),
                );
                done_item.insert("item".to_owned(), item_val.clone());
                self.emit_event(out, "response.output_item.done", done_item);
                self.completed_output.push((output_index, item_val));
            }
            ActiveResponsesItem::Message {
                output_index,
                item_id,
                text_buf,
                phase,
                annotations,
                ..
            } => {
                let mut done_txt = Map::new();
                done_txt.insert("item_id".to_owned(), Value::String(item_id.clone()));
                done_txt.insert(
                    "output_index".to_owned(),
                    Value::Number(output_index.into()),
                );
                done_txt.insert("content_index".to_owned(), Value::Number(0.into()));
                done_txt.insert("text".to_owned(), Value::String(text_buf.clone()));
                self.emit_event(out, "response.output_text.done", done_txt);

                let part_val = json!({
                    "type": "output_text",
                    "text": text_buf,
                    "annotations": annotations,
                });
                let mut done_part = Map::new();
                done_part.insert("item_id".to_owned(), Value::String(item_id.clone()));
                done_part.insert(
                    "output_index".to_owned(),
                    Value::Number(output_index.into()),
                );
                done_part.insert("content_index".to_owned(), Value::Number(0.into()));
                done_part.insert("part".to_owned(), part_val.clone());
                self.emit_event(out, "response.content_part.done", done_part);

                let mut item_obj = Map::new();
                item_obj.insert("type".to_owned(), Value::String("message".to_owned()));
                item_obj.insert("id".to_owned(), Value::String(item_id));
                item_obj.insert("role".to_owned(), Value::String("assistant".to_owned()));
                item_obj.insert("status".to_owned(), Value::String("completed".to_owned()));
                if let Some(p) = phase.filter(|s| !s.trim().is_empty()) {
                    item_obj.insert("phase".to_owned(), Value::String(p.to_string()));
                }
                item_obj.insert("content".to_owned(), Value::Array(vec![part_val]));
                let item_val = Value::Object(item_obj);
                let mut done_item = Map::new();
                done_item.insert(
                    "output_index".to_owned(),
                    Value::Number(output_index.into()),
                );
                done_item.insert("item".to_owned(), item_val.clone());
                self.emit_event(out, "response.output_item.done", done_item);
                self.completed_output.push((output_index, item_val));
            }
        }
    }

    fn add_video_item(&mut self, out: &mut BytesMut, item: Value) -> usize {
        self.ensure_preamble(out);
        self.close_active_item(out);
        let output_index = self.next_output_index;
        self.next_output_index += 1;
        let mut added = Map::new();
        added.insert("output_index".to_owned(), Value::from(output_index));
        added.insert("item".to_owned(), item);
        self.emit_event(out, "response.output_item.added", added);
        output_index
    }

    fn close_tool_call(&mut self, out: &mut BytesMut, upstream_index: u32) {
        let Some(slot) = self.tool_items.get_mut(&upstream_index) else {
            return;
        };
        if slot.closed {
            return;
        }
        slot.closed = true;
        let output_index = slot.output_index;
        let item_id = slot.item_id.clone();
        let call_id = slot.call_id.clone();
        let name = slot.name.clone();
        let namespace = slot.namespace.clone();
        let is_custom = slot.is_custom;
        let args_buf = slot.args_buf.clone();
        let emitted_input = slot.custom_stream.emitted_input.clone();

        if is_custom {
            let final_input = extract_custom_tool_raw_input(&args_buf);
            if emitted_input.is_empty() {
                if !final_input.is_empty() {
                    let mut delta = Map::new();
                    delta.insert("item_id".to_owned(), Value::String(item_id.clone()));
                    delta.insert(
                        "output_index".to_owned(),
                        Value::Number(output_index.into()),
                    );
                    delta.insert("delta".to_owned(), Value::String(final_input.clone()));
                    self.emit_event(out, "response.custom_tool_call_input.delta", delta);
                }
            } else if let Some(rem) = final_input.strip_prefix(&emitted_input) {
                if !rem.is_empty() {
                    let mut delta = Map::new();
                    delta.insert("item_id".to_owned(), Value::String(item_id.clone()));
                    delta.insert(
                        "output_index".to_owned(),
                        Value::Number(output_index.into()),
                    );
                    delta.insert("delta".to_owned(), Value::String(rem.to_owned()));
                    self.emit_event(out, "response.custom_tool_call_input.delta", delta);
                }
            }

            let mut input_done = Map::new();
            input_done.insert("item_id".to_owned(), Value::String(item_id.clone()));
            input_done.insert(
                "output_index".to_owned(),
                Value::Number(output_index.into()),
            );
            input_done.insert("input".to_owned(), Value::String(final_input.clone()));
            self.emit_event(out, "response.custom_tool_call_input.done", input_done);

            let mut completed_obj = Map::new();
            completed_obj.insert(
                "type".to_owned(),
                Value::String("custom_tool_call".to_owned()),
            );
            completed_obj.insert("id".to_owned(), Value::String(item_id));
            completed_obj.insert("call_id".to_owned(), Value::String(call_id));
            completed_obj.insert("name".to_owned(), Value::String(name));
            if let Some(ns) = namespace.filter(|s| !s.trim().is_empty()) {
                completed_obj.insert("namespace".to_owned(), Value::String(ns.to_string()));
            }
            completed_obj.insert("input".to_owned(), Value::String(final_input));
            completed_obj.insert("status".to_owned(), Value::String("completed".to_owned()));
            let completed_item = Value::Object(completed_obj);
            let mut item_done = Map::new();
            item_done.insert(
                "output_index".to_owned(),
                Value::Number(output_index.into()),
            );
            item_done.insert("item".to_owned(), completed_item.clone());
            self.emit_event(out, "response.output_item.done", item_done);
            self.completed_output.push((output_index, completed_item));
            return;
        }

        let args = if args_buf.trim().is_empty() {
            "{}".to_owned()
        } else {
            args_buf
        };

        let mut args_done = Map::new();
        args_done.insert("item_id".to_owned(), Value::String(item_id.clone()));
        args_done.insert(
            "output_index".to_owned(),
            Value::Number(output_index.into()),
        );
        args_done.insert("arguments".to_owned(), Value::String(args.clone()));
        self.emit_event(out, "response.function_call_arguments.done", args_done);

        let mut completed_obj = Map::new();
        completed_obj.insert("type".to_owned(), Value::String("function_call".to_owned()));
        completed_obj.insert("id".to_owned(), Value::String(item_id));
        completed_obj.insert("call_id".to_owned(), Value::String(call_id));
        completed_obj.insert("name".to_owned(), Value::String(name));
        if let Some(ns) = namespace.filter(|s| !s.trim().is_empty()) {
            completed_obj.insert("namespace".to_owned(), Value::String(ns.to_string()));
        }
        completed_obj.insert("arguments".to_owned(), Value::String(args));
        completed_obj.insert("status".to_owned(), Value::String("completed".to_owned()));
        let completed_item = Value::Object(completed_obj);
        let mut item_done = Map::new();
        item_done.insert(
            "output_index".to_owned(),
            Value::Number(output_index.into()),
        );
        item_done.insert("item".to_owned(), completed_item.clone());
        self.emit_event(out, "response.output_item.done", item_done);
        self.completed_output.push((output_index, completed_item));
    }
}

impl ClientStreamEncoder for OpenAiResponsesStreamEncoder {
    fn set_service_tier(&mut self, tier: Option<CompactString>) {
        self.response_tier = tier;
    }

    fn wire_protocol(&self) -> WireProtocol {
        WireProtocol::OpenAiResponses
    }

    fn content_type(&self) -> &'static str {
        if self.ws_bare_json {
            "application/json; charset=utf-8"
        } else {
            "text/event-stream; charset=utf-8"
        }
    }

    fn encode(&mut self, ev: FlatStreamEvent, out: &mut BytesMut) -> Result<(), WireError> {
        if self.saw_stop || self.saw_error {
            return Ok(());
        }

        match ev {
            FlatStreamEvent::MessageStart {
                message_id, model, ..
            } => {
                if !message_id.is_empty() {
                    self.response_id = message_id;
                }
                if !model.is_empty() {
                    self.model = model;
                }
            }
            FlatStreamEvent::ThinkingStart { index, item_id } => {
                if let Some(id) = item_id.filter(|s| !s.trim().is_empty()) {
                    self.pending_reasoning_item_ids.insert(index, id);
                }
            }
            FlatStreamEvent::TextCitation { index, citation } => {
                if let Some(ActiveResponsesItem::Message {
                    upstream_index,
                    output_index,
                    item_id,
                    annotations,
                    ..
                }) = self.active_item.as_mut()
                {
                    if *upstream_index == index && is_response_annotation(&citation) {
                        let mut added = Map::new();
                        added.insert("output_index".into(), Value::from(*output_index));
                        added.insert("item_id".into(), Value::String(item_id.clone()));
                        added.insert("content_index".into(), Value::from(0));
                        added.insert("annotation_index".into(), Value::from(annotations.len()));
                        added.insert("annotation".into(), citation.clone());
                        annotations.push(citation);
                        self.emit_event(out, "response.output_text.annotation.added", added);
                    }
                }
            }
            FlatStreamEvent::SearchResult { .. } => {}

            FlatStreamEvent::MediaOutput { media, .. } => {
                if let MediaSource::Base64 { data } = media.source {
                    let trimmed = data.trim();
                    if !trimmed.is_empty() {
                        self.ensure_preamble(out);
                        self.close_active_item(out);

                        let output_index = self.next_output_index;
                        self.next_output_index += 1;
                        let item_id = synth_prefixed_id("ig_", &self.model, output_index as u64);

                        let mut added = Map::new();
                        added.insert(
                            "output_index".to_owned(),
                            Value::Number(output_index.into()),
                        );
                        added.insert(
                            "item".to_owned(),
                            json!({
                                "id": item_id,
                                "type": "image_generation_call",
                                "status": "in_progress",
                            }),
                        );
                        self.emit_event(out, "response.output_item.added", added);

                        let mut ig_done = Map::new();
                        ig_done.insert(
                            "output_index".to_owned(),
                            Value::Number(output_index.into()),
                        );
                        ig_done.insert("item_id".to_owned(), Value::String(item_id.clone()));
                        self.emit_event(out, "response.image_generation_call.completed", ig_done);

                        let done_item_val = json!({
                            "id": item_id,
                            "type": "image_generation_call",
                            "status": "completed",
                            "result": trimmed,
                        });
                        let mut done_item = Map::new();
                        done_item.insert(
                            "output_index".to_owned(),
                            Value::Number(output_index.into()),
                        );
                        done_item.insert("item".to_owned(), done_item_val.clone());
                        self.emit_event(out, "response.output_item.done", done_item);
                        self.completed_output.push((output_index, done_item_val));
                    }
                }
            }
            FlatStreamEvent::ThinkingSignature { index, signature } => {
                if signature.proto != VendorProto::Gemini
                    || signature.raw_signature.is_empty()
                    || is_mock_thought_signature(&signature.raw_signature)
                {
                    return Ok(());
                }
                self.ensure_preamble(out);
                if let Some(ActiveResponsesItem::Reasoning {
                    upstream_index,
                    encrypted_content: ref mut enc_slot,
                    ..
                }) = self.active_item
                {
                    if upstream_index == index {
                        *enc_slot = Some(signature.raw_signature);
                        return Ok(());
                    }
                }
                self.close_active_item(out);
                let output_index = self.next_output_index;
                self.next_output_index += 1;
                let resolved_id = synth_prefixed_id("rs_", &self.model, output_index as u64);
                let mut added = Map::new();
                added.insert(
                    "output_index".to_owned(),
                    Value::Number(output_index.into()),
                );
                added.insert(
                    "item".to_owned(),
                    json!({
                        "type": "reasoning",
                        "id": resolved_id,
                        "summary": [],
                        "encrypted_content": signature.raw_signature,
                    }),
                );
                self.emit_event(out, "response.output_item.added", added);
                self.active_item = Some(ActiveResponsesItem::Reasoning {
                    upstream_index: index,
                    output_index,
                    item_id: resolved_id,
                    summary_opened: false,
                    text_buf: String::new(),
                    encrypted_content: Some(signature.raw_signature),
                    preset_summary: Vec::new(),
                });
                self.close_active_item(out);
            }
            FlatStreamEvent::TextSignature { index, signature } => {
                if signature.proto != VendorProto::Gemini
                    || signature.raw_signature.is_empty()
                    || is_mock_thought_signature(&signature.raw_signature)
                {
                    return Ok(());
                }
                let already_has_enc = self.completed_output.iter().any(|(_, item)| {
                    item.get("type").and_then(Value::as_str) == Some("reasoning")
                        && item
                            .get("encrypted_content")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                });
                if already_has_enc {
                    return Ok(());
                }
                self.ensure_preamble(out);
                self.close_active_item(out);
                let output_index = self.next_output_index;
                self.next_output_index += 1;
                let resolved_id = synth_prefixed_id("rs_", &self.model, output_index as u64);
                let mut added = Map::new();
                added.insert(
                    "output_index".to_owned(),
                    Value::Number(output_index.into()),
                );
                added.insert(
                    "item".to_owned(),
                    json!({
                        "type": "reasoning",
                        "id": resolved_id,
                        "summary": [],
                        "encrypted_content": signature.raw_signature,
                    }),
                );
                self.emit_event(out, "response.output_item.added", added);
                self.active_item = Some(ActiveResponsesItem::Reasoning {
                    upstream_index: index,
                    output_index,
                    item_id: resolved_id,
                    summary_opened: false,
                    text_buf: String::new(),
                    encrypted_content: Some(signature.raw_signature),
                    preset_summary: Vec::new(),
                });
                self.close_active_item(out);
            }
            FlatStreamEvent::ThinkingDelta { index, text } => {
                if text.is_empty() {
                    return Ok(());
                }
                self.ensure_preamble(out);

                let need_new = match &self.active_item {
                    Some(ActiveResponsesItem::Reasoning { upstream_index, .. }) => {
                        *upstream_index != index
                    }
                    Some(_) => true,
                    None => true,
                };
                if need_new {
                    self.close_active_item(out);
                    let output_index = self.next_output_index;
                    self.next_output_index += 1;
                    let item_id = self
                        .pending_reasoning_item_ids
                        .remove(&index)
                        .unwrap_or_else(|| {
                            synth_prefixed_id("rs_", &self.model, output_index as u64)
                        });

                    let mut added = Map::new();
                    added.insert(
                        "output_index".to_owned(),
                        Value::Number(output_index.into()),
                    );
                    added.insert(
                        "item".to_owned(),
                        json!({
                            "type": "reasoning",
                            "id": item_id,
                            "summary": [],
                        }),
                    );
                    self.emit_event(out, "response.output_item.added", added);

                    self.active_item = Some(ActiveResponsesItem::Reasoning {
                        upstream_index: index,
                        output_index,
                        item_id,
                        summary_opened: false,
                        text_buf: String::new(),
                        encrypted_content: None,
                        preset_summary: Vec::new(),
                    });
                }

                let (item_id, output_index, need_part_add) = match self.active_item.as_mut() {
                    Some(ActiveResponsesItem::Reasoning {
                        output_index,
                        item_id,
                        summary_opened,
                        text_buf,
                        ..
                    }) => {
                        let first = !*summary_opened;
                        *summary_opened = true;
                        text_buf.push_str(&text);
                        (item_id.clone(), *output_index, first)
                    }
                    _ => unreachable!(),
                };

                if need_part_add {
                    let mut part_added = Map::new();
                    part_added.insert("item_id".to_owned(), Value::String(item_id.clone()));
                    part_added.insert(
                        "output_index".to_owned(),
                        Value::Number(output_index.into()),
                    );
                    part_added.insert("summary_index".to_owned(), Value::Number(0.into()));
                    part_added.insert(
                        "part".to_owned(),
                        json!({ "type": "summary_text", "text": "" }),
                    );
                    self.emit_event(out, "response.reasoning_summary_part.added", part_added);
                }

                #[derive(Serialize)]
                struct ReasoningSummaryDelta<'a> {
                    item_id: &'a str,
                    output_index: usize,
                    summary_index: u32,
                    delta: &'a str,
                    #[serde(rename = "type")]
                    event_type: &'static str,
                    sequence_number: u64,
                }
                let seq = self.seq;
                self.seq += 1;
                self.write_typed_event_payload(
                    out,
                    "response.reasoning_summary_text.delta",
                    &ReasoningSummaryDelta {
                        item_id: &item_id,
                        output_index,
                        summary_index: 0,
                        delta: &text,
                        event_type: "response.reasoning_summary_text.delta",
                        sequence_number: seq,
                    },
                );
            }
            FlatStreamEvent::SealedThinking { index, sealed } => {
                match sealed {
                    SealedBlob::ResponsesEncryptedContent {
                        item_id,
                        encrypted_content,
                        summary,
                    } => {
                        self.ensure_preamble(out);
                        if let Some(ActiveResponsesItem::Reasoning {
                            upstream_index,
                            encrypted_content: ref mut enc_slot,
                            preset_summary: ref mut sum_slot,
                            ..
                        }) = self.active_item
                        {
                            if upstream_index == index {
                                self.pending_reasoning_item_ids.remove(&index);
                                *enc_slot = Some(encrypted_content);
                                if sum_slot.is_empty() {
                                    *sum_slot = summary;
                                }
                                self.close_active_item(out);
                                return Ok(());
                            }
                        }
                        self.close_active_item(out);
                        let output_index = self.next_output_index;
                        self.next_output_index += 1;
                        let resolved_id = item_id
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| self.pending_reasoning_item_ids.remove(&index))
                            .unwrap_or_else(|| {
                                synth_prefixed_id("rs_", &self.model, output_index as u64)
                            });
                        let mut added = Map::new();
                        added.insert(
                            "output_index".to_owned(),
                            Value::Number(output_index.into()),
                        );
                        added.insert(
                            "item".to_owned(),
                            json!({
                                "type": "reasoning",
                                "id": resolved_id,
                                "summary": [],
                                "encrypted_content": encrypted_content,
                            }),
                        );
                        self.emit_event(out, "response.output_item.added", added);

                        self.active_item = Some(ActiveResponsesItem::Reasoning {
                            upstream_index: index,
                            output_index,
                            item_id: resolved_id,
                            summary_opened: false,
                            text_buf: String::new(),
                            encrypted_content: Some(encrypted_content),
                            preset_summary: summary,
                        });
                        self.close_active_item(out);
                    }
                    SealedBlob::ResponsesVideoItemAdded { item }
                        if is_responses_video_item(&item) =>
                    {
                        let output_index = self.add_video_item(out, item);
                        self.video_output_indices.insert(index, output_index);
                    }
                    SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        payload,
                    } => {
                        let output_index = if is_responses_video_item(&payload) {
                            // Preserve .added order even if calls finish out of order. JSON
                            // and terminal-only items have no preceding .added frame.
                            self.video_output_indices
                                .remove(&index)
                                .unwrap_or_else(|| self.add_video_item(out, payload.clone()))
                        } else {
                            self.ensure_preamble(out);
                            self.close_active_item(out);
                            let output_index = self.next_output_index;
                            self.next_output_index += 1;
                            output_index
                        };
                        let mut done_item = Map::new();
                        done_item.insert(
                            "output_index".to_owned(),
                            Value::Number(output_index.into()),
                        );
                        done_item.insert("item".to_owned(), payload.clone());
                        self.emit_event(out, "response.output_item.done", done_item);
                        self.completed_output.push((output_index, payload));
                    }
                    _ => {
                        // Foreign vendor sealed blob -> ignored cleanly.
                    }
                }
            }
            FlatStreamEvent::TextDelta { index, text, phase } => {
                let norm_phase = phase.filter(|s| !s.trim().is_empty());
                if text.is_empty() {
                    if let Some(p) = norm_phase {
                        if let Some(ActiveResponsesItem::Message {
                            upstream_index,
                            phase: ref mut phase_slot,
                            ..
                        }) = self.active_item
                        {
                            if upstream_index == index && phase_slot.is_none() {
                                *phase_slot = Some(p);
                            }
                        }
                    }
                    return Ok(());
                }
                self.ensure_preamble(out);

                let need_new = match &self.active_item {
                    Some(ActiveResponsesItem::Message { upstream_index, .. }) => {
                        *upstream_index != index
                    }
                    Some(_) => true,
                    None => true,
                };
                if need_new {
                    self.close_active_item(out);
                    let output_index = self.next_output_index;
                    self.next_output_index += 1;
                    let item_id = synth_prefixed_id("msg_", &self.model, output_index as u64);

                    let mut added_item = Map::new();
                    added_item.insert("type".to_owned(), Value::String("message".to_owned()));
                    added_item.insert("id".to_owned(), Value::String(item_id.clone()));
                    added_item.insert("role".to_owned(), Value::String("assistant".to_owned()));
                    added_item.insert("status".to_owned(), Value::String("in_progress".to_owned()));
                    if let Some(ref p) = norm_phase {
                        added_item.insert("phase".to_owned(), Value::String(p.to_string()));
                    }
                    added_item.insert("content".to_owned(), Value::Array(Vec::new()));

                    let mut added = Map::new();
                    added.insert(
                        "output_index".to_owned(),
                        Value::Number(output_index.into()),
                    );
                    added.insert("item".to_owned(), Value::Object(added_item));
                    self.emit_event(out, "response.output_item.added", added);

                    let mut part_added = Map::new();
                    part_added.insert("item_id".to_owned(), Value::String(item_id.clone()));
                    part_added.insert(
                        "output_index".to_owned(),
                        Value::Number(output_index.into()),
                    );
                    part_added.insert("content_index".to_owned(), Value::Number(0.into()));
                    part_added.insert(
                        "part".to_owned(),
                        json!({
                            "type": "output_text",
                            "text": "",
                            "annotations": [],
                        }),
                    );
                    self.emit_event(out, "response.content_part.added", part_added);

                    self.active_item = Some(ActiveResponsesItem::Message {
                        upstream_index: index,
                        output_index,
                        item_id,
                        text_buf: String::new(),
                        phase: norm_phase.clone(),
                        annotations: Vec::new(),
                    });
                }

                let (item_id, output_index) = match self.active_item.as_mut() {
                    Some(ActiveResponsesItem::Message {
                        output_index,
                        item_id,
                        text_buf,
                        phase: phase_slot,
                        ..
                    }) => {
                        if phase_slot.is_none() && norm_phase.is_some() {
                            *phase_slot = norm_phase;
                        }
                        text_buf.push_str(&text);
                        (item_id.clone(), *output_index)
                    }
                    _ => unreachable!(),
                };

                #[derive(Serialize)]
                struct OutputTextDelta<'a> {
                    item_id: &'a str,
                    output_index: usize,
                    content_index: u32,
                    delta: &'a str,
                    #[serde(rename = "type")]
                    event_type: &'static str,
                    sequence_number: u64,
                }
                let seq = self.seq;
                self.seq += 1;
                self.write_typed_event_payload(
                    out,
                    "response.output_text.delta",
                    &OutputTextDelta {
                        item_id: &item_id,
                        output_index,
                        content_index: 0,
                        delta: &text,
                        event_type: "response.output_text.delta",
                        sequence_number: seq,
                    },
                );
            }
            FlatStreamEvent::ToolCallStart {
                index,
                call_id,
                name,
                is_custom,
                namespace,
                ..
            } => {
                if name.trim().is_empty() {
                    self.ignored_indices.insert(index);
                    return Ok(());
                }
                self.ensure_preamble(out);
                self.close_active_item(out);

                let effective_custom = is_custom || self.custom_tool_names.contains(name.as_str());
                let (wire_name, wire_namespace) = resolve_responses_wire_tool_name(
                    &name,
                    namespace.as_deref(),
                    &self.namespaced_tools,
                );
                let output_index = self.next_output_index;
                self.next_output_index += 1;
                let resolved_call_id = if call_id.trim().is_empty() {
                    synth_prefixed_id("call_", &wire_name, output_index as u64)
                } else {
                    call_id
                };
                let item_id = if effective_custom {
                    synth_prefixed_id("ctc_", &resolved_call_id, output_index as u64)
                } else {
                    synth_prefixed_id("fc_", &resolved_call_id, output_index as u64)
                };

                let mut added = Map::new();
                added.insert(
                    "output_index".to_owned(),
                    Value::Number(output_index.into()),
                );
                let mut added_obj = Map::new();
                if effective_custom {
                    added_obj.insert(
                        "type".to_owned(),
                        Value::String("custom_tool_call".to_owned()),
                    );
                    added_obj.insert("id".to_owned(), Value::String(item_id.clone()));
                    added_obj.insert(
                        "call_id".to_owned(),
                        Value::String(resolved_call_id.clone()),
                    );
                    added_obj.insert("name".to_owned(), Value::String(wire_name.clone()));
                    if let Some(ref ns) = wire_namespace {
                        added_obj.insert("namespace".to_owned(), Value::String(ns.to_string()));
                    }
                    added_obj.insert("input".to_owned(), Value::String(String::new()));
                    added_obj.insert("status".to_owned(), Value::String("in_progress".to_owned()));
                } else {
                    added_obj.insert("type".to_owned(), Value::String("function_call".to_owned()));
                    added_obj.insert("id".to_owned(), Value::String(item_id.clone()));
                    added_obj.insert(
                        "call_id".to_owned(),
                        Value::String(resolved_call_id.clone()),
                    );
                    added_obj.insert("name".to_owned(), Value::String(wire_name.clone()));
                    if let Some(ref ns) = wire_namespace {
                        added_obj.insert("namespace".to_owned(), Value::String(ns.to_string()));
                    }
                    added_obj.insert("arguments".to_owned(), Value::String(String::new()));
                    added_obj.insert("status".to_owned(), Value::String("in_progress".to_owned()));
                }
                added.insert("item".to_owned(), Value::Object(added_obj));
                self.emit_event(out, "response.output_item.added", added);

                self.tool_items.insert(
                    index,
                    ActiveToolCallItem {
                        output_index,
                        item_id,
                        call_id: resolved_call_id,
                        name: wire_name,
                        namespace: wire_namespace,
                        is_custom: effective_custom,
                        args_buf: String::new(),
                        custom_stream: CustomInputStreamState::default(),
                        closed: false,
                    },
                );
            }
            FlatStreamEvent::ToolCallArgsDelta {
                index,
                partial_json,
                ..
            } => {
                if self.ignored_indices.contains(&index) || partial_json.is_empty() {
                    return Ok(());
                }
                enum PendingToolDelta {
                    Function {
                        item_id: String,
                        output_index: usize,
                        delta: String,
                    },
                    Custom {
                        item_id: String,
                        output_index: usize,
                        delta: String,
                    },
                }
                let maybe_delta = if let Some(slot) = self.tool_items.get_mut(&index) {
                    if !slot.closed {
                        slot.args_buf.push_str(&partial_json);
                        if slot.is_custom {
                            let piece = slot.custom_stream.push_json_chunk(&partial_json);
                            (!piece.is_empty()).then(|| PendingToolDelta::Custom {
                                item_id: slot.item_id.clone(),
                                output_index: slot.output_index,
                                delta: piece,
                            })
                        } else {
                            Some(PendingToolDelta::Function {
                                item_id: slot.item_id.clone(),
                                output_index: slot.output_index,
                                delta: partial_json,
                            })
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                #[derive(Serialize)]
                struct ToolArgsDeltaFrame<'a> {
                    item_id: &'a str,
                    output_index: usize,
                    delta: &'a str,
                    #[serde(rename = "type")]
                    event_type: &'static str,
                    sequence_number: u64,
                }
                match maybe_delta {
                    Some(PendingToolDelta::Function {
                        item_id,
                        output_index,
                        delta: piece,
                    }) => {
                        let seq = self.seq;
                        self.seq += 1;
                        self.write_typed_event_payload(
                            out,
                            "response.function_call_arguments.delta",
                            &ToolArgsDeltaFrame {
                                item_id: &item_id,
                                output_index,
                                delta: &piece,
                                event_type: "response.function_call_arguments.delta",
                                sequence_number: seq,
                            },
                        );
                    }
                    Some(PendingToolDelta::Custom {
                        item_id,
                        output_index,
                        delta: piece,
                    }) => {
                        let seq = self.seq;
                        self.seq += 1;
                        self.write_typed_event_payload(
                            out,
                            "response.custom_tool_call_input.delta",
                            &ToolArgsDeltaFrame {
                                item_id: &item_id,
                                output_index,
                                delta: &piece,
                                event_type: "response.custom_tool_call_input.delta",
                                sequence_number: seq,
                            },
                        );
                    }
                    None => {}
                }
            }
            FlatStreamEvent::ToolCallEnd { index, .. } => {
                if self.ignored_indices.contains(&index) {
                    return Ok(());
                }
                self.close_tool_call(out, index);
            }
            FlatStreamEvent::Usage(u) => {
                self.usage.merge_from(&u);
            }
            FlatStreamEvent::KeepAlive => {
                if !self.ws_bare_json {
                    self.keepalive(out);
                }
            }
            FlatStreamEvent::Stop { reason, .. } => {
                self.ensure_preamble(out);
                self.close_active_item(out);

                let mut unclosed_tools: Vec<(usize, u32)> = self
                    .tool_items
                    .iter()
                    .filter(|(_, s)| !s.closed)
                    .map(|(u_idx, s)| (s.output_index, *u_idx))
                    .collect();
                unclosed_tools.sort_unstable_by_key(|(o_idx, _)| *o_idx);
                for (_, u_idx) in unclosed_tools {
                    self.close_tool_call(out, u_idx);
                }

                self.completed_output.sort_by_key(|(idx, _)| *idx);
                let output_items: Vec<Value> = self
                    .completed_output
                    .iter()
                    .map(|(_, v)| v.clone())
                    .collect();

                let (status, incomplete_reason) = responses_terminal_status(&reason);
                let id = self.effective_response_id();
                let created_at = self.created_ts();

                let mut resp_obj = Map::new();
                resp_obj.insert("id".to_owned(), Value::String(id));
                resp_obj.insert("object".to_owned(), Value::String("response".to_owned()));
                resp_obj.insert("created_at".to_owned(), Value::Number(created_at.into()));
                resp_obj.insert("status".to_owned(), Value::String(status.to_owned()));
                resp_obj.insert("model".to_owned(), Value::String(self.model.clone()));
                resp_obj.insert("output".to_owned(), Value::Array(output_items));
                resp_obj.insert("usage".to_owned(), build_responses_usage_json(&self.usage));
                if let Some(inc_reason) = incomplete_reason {
                    resp_obj.insert(
                        "incomplete_details".to_owned(),
                        json!({ "reason": inc_reason }),
                    );
                }

                if let Some(tier) = self.response_tier.as_deref() {
                    resp_obj.insert("service_tier".to_owned(), json!(tier));
                }
                let terminal_event = format!("response.{status}");
                let mut fields = Map::new();
                fields.insert("response".to_owned(), Value::Object(resp_obj));
                self.emit_event(out, &terminal_event, fields);
                self.saw_stop = true;
            }
            FlatStreamEvent::Error(err) => {
                let id = self.effective_response_id();
                let code = responses_error_code(&err);
                let mut fields = Map::new();
                fields.insert(
                    "response".to_owned(),
                    json!({
                        "id": id,
                        "object": "response",
                        "status": "failed",
                        "error": {
                            "code": code,
                            "message": err.message,
                        }
                    }),
                );
                self.emit_event(out, "response.failed", fields);
                self.saw_error = true;
            }
        }

        Ok(())
    }

    fn finish(&mut self, _out: &mut BytesMut) -> Result<(), WireError> {
        // #22 Iron Law 1 & 6:
        // - HARD PROHIBITION: NEVER emit `data: [DONE]`!
        // - Truncated streams (`!self.saw_stop && !self.saw_error`) emit NO fake terminal event.
        Ok(())
    }

    fn keepalive(&mut self, out: &mut BytesMut) {
        if self.saw_stop || self.saw_error {
            return;
        }
        if self.codex_keepalive {
            // Use the encoder's sequence so heartbeats cannot duplicate event numbers.
            self.emit_event(out, "response.in_progress", Map::new());
        } else if !self.ws_bare_json {
            out.extend_from_slice(b": keep-alive\n\n");
        }
    }
}

fn responses_terminal_status(reason: &FlatStopReason) -> (&'static str, Option<&'static str>) {
    match reason {
        FlatStopReason::MaxTokens => ("incomplete", Some("max_output_tokens")),
        FlatStopReason::ContentFilter | FlatStopReason::Refusal => {
            ("incomplete", Some("content_filter"))
        }
        FlatStopReason::PauseTurn => ("incomplete", Some("pause_turn")),
        FlatStopReason::Other(s) if s.eq_ignore_ascii_case("model_context_window_exceeded") => {
            ("incomplete", Some("max_output_tokens"))
        }
        FlatStopReason::Other(s) if s.eq_ignore_ascii_case("compaction") => {
            ("incomplete", Some("compaction"))
        }
        FlatStopReason::Other(s) if s.eq_ignore_ascii_case("interrupted") => {
            ("incomplete", Some("interrupted"))
        }
        _ => ("completed", None),
    }
}

fn responses_error_code(err: &CanonicalStreamError) -> &str {
    let is_ctx = err.is_context_length_exceeded || is_context_length_exceeded_message(&err.message);
    if is_ctx {
        return "context_length_exceeded";
    }
    if !err.code.is_empty() {
        return err.code.as_str();
    }
    match err.status {
        400 => "invalid_request",
        401 => "authentication",
        403 => "permission",
        404 => "not_found",
        408 | 504 => "timeout",
        429 => "rate_limit",
        529 => "overloaded",
        _ => "server",
    }
}

fn build_responses_usage_json(u: &FlatUsage) -> Value {
    let input = u.input_tokens.unwrap_or(0);
    let cached =
        u.cache_read_input_tokens.unwrap_or(0) + u.cache_creation_input_tokens.unwrap_or(0);
    let prompt = input + cached;
    let output = u.output_tokens.unwrap_or(0);
    let reasoning = u.reasoning_tokens.unwrap_or(0);
    let mut input_details = Map::new();
    input_details.insert("cached_tokens".to_owned(), Value::Number(cached.into()));
    if let Some(img_in) = u.image_input_tokens {
        input_details.insert("image_tokens".to_owned(), Value::Number(img_in.into()));
    }
    let mut output_details = Map::new();
    output_details.insert(
        "reasoning_tokens".to_owned(),
        Value::Number(reasoning.into()),
    );
    if let Some(img_out) = u.image_output_tokens {
        output_details.insert("image_tokens".to_owned(), Value::Number(img_out.into()));
    }
    json!({
        "input_tokens": prompt,
        "input_tokens_details": Value::Object(input_details),
        "output_tokens": output,
        "output_tokens_details": Value::Object(output_details),
        "total_tokens": prompt + output,
    })
}

// ============================================================================
// OpenAI Responses Non-Streaming Response Renderer
// ============================================================================

#[derive(Clone, Copy, Debug, Default)]
pub struct OpenAiResponsesResponseRenderer;

impl ClientResponseRenderer for OpenAiResponsesResponseRenderer {
    fn wire_protocol(&self) -> WireProtocol {
        WireProtocol::OpenAiResponses
    }

    fn render(
        &self,
        response: &CollectedFlatResponse,
    ) -> Result<RenderedClientResponse, WireError> {
        self.render_with_custom_tools(response, &BTreeSet::new())
    }
}

impl OpenAiResponsesResponseRenderer {
    pub fn render_with_custom_tools(
        &self,
        response: &CollectedFlatResponse,
        custom_tool_names: &BTreeSet<String>,
    ) -> Result<RenderedClientResponse, WireError> {
        self.render_with_responses_context(response, custom_tool_names, &BTreeMap::new())
    }

    pub fn render_with_responses_context(
        &self,
        response: &CollectedFlatResponse,
        custom_tool_names: &BTreeSet<String>,
        namespaced_tools: &BTreeMap<String, (CompactString, String)>,
    ) -> Result<RenderedClientResponse, WireError> {
        let created_at = unix_timestamp_secs();
        let id = ensure_resp_prefix(&response.message_id, &response.model, created_at);

        let mut output_items: Vec<Value> = Vec::with_capacity(response.blocks.len());
        let mut pending_text = String::new();
        let mut text_open = false;

        let mut pending_phase: Option<CompactString> = None;
        let mut pending_annotations = Vec::<Value>::new();
        let flush_text = |text_open: &mut bool,
                          pending_text: &mut String,
                          pending_phase: &mut Option<CompactString>,
                          pending_annotations: &mut Vec<Value>,
                          output_items: &mut Vec<Value>,
                          model: &str| {
            if !*text_open {
                return;
            }
            let msg_id = synth_prefixed_id("msg_", model, output_items.len() as u64);
            let txt = std::mem::take(pending_text);
            *text_open = false;
            let mut msg = json!({
                "type": "message",
                "id": msg_id,
                "role": "assistant",
                "status": "completed",
                "content": [{
                    "type": "output_text",
                    "text": txt,
                    "annotations": std::mem::take(pending_annotations),
                }]
            });
            if let Some(phase) = pending_phase.take() {
                msg["phase"] = Value::String(phase.to_string());
            }
            output_items.push(msg);
        };

        let mut fallback_gemini_sig: Option<String> = None;

        for (idx, blk) in response.blocks.iter().enumerate() {
            match blk {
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
                        flush_text(
                            &mut text_open,
                            &mut pending_text,
                            &mut pending_phase,
                            &mut pending_annotations,
                            &mut output_items,
                            &response.model,
                        );
                        output_items.push(payload.clone());
                        continue;
                    }
                    let (item_id, mut enc_opt, preset_sum) = match sealed {
                        Some(SealedBlob::ResponsesEncryptedContent {
                            item_id,
                            encrypted_content,
                            summary,
                        }) => (
                            item_id.clone(),
                            Some(encrypted_content.clone()),
                            summary.clone(),
                        ),
                        Some(_) => continue, // Foreign vendor sealed blob
                        None => (None, None, Vec::new()),
                    };
                    if enc_opt.is_none() {
                        if let Some(sig) = signature.as_ref().filter(|s| {
                            s.proto == VendorProto::Gemini
                                && !s.raw_signature.is_empty()
                                && !is_mock_thought_signature(&s.raw_signature)
                        }) {
                            enc_opt = Some(sig.raw_signature.clone());
                        }
                    }
                    let thought_txt = text.as_deref().unwrap_or("");
                    if thought_txt.is_empty() && enc_opt.is_none() && preset_sum.is_empty() {
                        continue;
                    }
                    flush_text(
                        &mut text_open,
                        &mut pending_text,
                        &mut pending_phase,
                        &mut pending_annotations,
                        &mut output_items,
                        &response.model,
                    );
                    let rs_id = item_id
                        .unwrap_or_else(|| synth_prefixed_id("rs_", &response.model, idx as u64));
                    let summary_arr: Vec<Value> = if !thought_txt.is_empty() {
                        vec![json!({ "type": "summary_text", "text": thought_txt })]
                    } else {
                        preset_sum
                            .into_iter()
                            .filter(|s| !s.is_empty())
                            .map(|s| json!({ "type": "summary_text", "text": s }))
                            .collect()
                    };
                    let mut r_obj = Map::new();
                    r_obj.insert("type".to_owned(), Value::String("reasoning".to_owned()));
                    r_obj.insert("id".to_owned(), Value::String(rs_id));
                    r_obj.insert("summary".to_owned(), Value::Array(summary_arr));
                    if let Some(enc) = enc_opt {
                        r_obj.insert("encrypted_content".to_owned(), Value::String(enc));
                    }
                    output_items.push(Value::Object(r_obj));
                }
                FlatBlock::Text {
                    text,
                    signature,
                    phase,
                } => {
                    if let Some(sig) = signature.as_ref().filter(|s| {
                        s.proto == VendorProto::Gemini
                            && !s.raw_signature.is_empty()
                            && !is_mock_thought_signature(&s.raw_signature)
                    }) {
                        fallback_gemini_sig = Some(sig.raw_signature.clone());
                    }
                    if !text.is_empty() {
                        let norm_phase = phase.as_ref().filter(|s| !s.trim().is_empty()).cloned();
                        if text_open && pending_phase != norm_phase {
                            flush_text(
                                &mut text_open,
                                &mut pending_text,
                                &mut pending_phase,
                                &mut pending_annotations,
                                &mut output_items,
                                &response.model,
                            );
                        }
                        if !text_open {
                            pending_phase = norm_phase;
                        }
                        if let Some(citations) = response.text_citations.get(&idx) {
                            let offset = pending_text.chars().count() as u64;
                            for value in citations.iter().filter(|v| is_response_annotation(v)) {
                                let mut annotation = value.clone();
                                for key in ["start_index", "end_index", "index"] {
                                    if let Some(n) = annotation[key].as_u64() {
                                        annotation[key] = Value::from(n.saturating_add(offset));
                                    }
                                }
                                pending_annotations.push(annotation);
                            }
                        }
                        pending_text.push_str(text);
                        text_open = true;
                    }
                }
                FlatBlock::ToolCall {
                    call_id,
                    name,
                    args_json,
                    signature,
                } => {
                    if let Some(sig) = signature.as_ref().filter(|s| {
                        s.proto == VendorProto::Gemini
                            && !s.raw_signature.is_empty()
                            && !is_mock_thought_signature(&s.raw_signature)
                    }) {
                        fallback_gemini_sig = Some(sig.raw_signature.clone());
                    }
                    if name.trim().is_empty() {
                        continue;
                    }
                    flush_text(
                        &mut text_open,
                        &mut pending_text,
                        &mut pending_phase,
                        &mut pending_annotations,
                        &mut output_items,
                        &response.model,
                    );
                    let (wire_name, wire_namespace) = resolve_responses_wire_tool_name(
                        name,
                        response
                            .tool_namespaces
                            .get(&idx)
                            .map(CompactString::as_str),
                        namespaced_tools,
                    );
                    let cid = if call_id.trim().is_empty() {
                        synth_prefixed_id("call_", &wire_name, idx as u64)
                    } else {
                        call_id.clone()
                    };
                    let is_custom = response.custom_tool_blocks.contains(&idx)
                        || custom_tool_names.contains(name.as_str());
                    if is_custom {
                        let ctc_id = synth_prefixed_id("ctc_", &cid, idx as u64);
                        let raw_input = extract_custom_tool_raw_input(args_json);
                        let mut ctc_obj = Map::new();
                        ctc_obj.insert(
                            "type".to_owned(),
                            Value::String("custom_tool_call".to_owned()),
                        );
                        ctc_obj.insert("id".to_owned(), Value::String(ctc_id));
                        ctc_obj.insert("call_id".to_owned(), Value::String(cid));
                        ctc_obj.insert("name".to_owned(), Value::String(wire_name));
                        if let Some(ns) = wire_namespace {
                            ctc_obj.insert("namespace".to_owned(), Value::String(ns.to_string()));
                        }
                        ctc_obj.insert("input".to_owned(), Value::String(raw_input));
                        ctc_obj.insert("status".to_owned(), Value::String("completed".to_owned()));
                        output_items.push(Value::Object(ctc_obj));
                    } else {
                        let fc_id = synth_prefixed_id("fc_", &cid, idx as u64);
                        let args = if args_json.trim().is_empty() {
                            "{}"
                        } else {
                            args_json.as_str()
                        };
                        let mut fc_obj = Map::new();
                        fc_obj.insert("type".to_owned(), Value::String("function_call".to_owned()));
                        fc_obj.insert("id".to_owned(), Value::String(fc_id));
                        fc_obj.insert("call_id".to_owned(), Value::String(cid));
                        fc_obj.insert("name".to_owned(), Value::String(wire_name));
                        if let Some(ns) = wire_namespace {
                            fc_obj.insert("namespace".to_owned(), Value::String(ns.to_string()));
                        }
                        fc_obj.insert("arguments".to_owned(), Value::String(args.to_owned()));
                        fc_obj.insert("status".to_owned(), Value::String("completed".to_owned()));
                        output_items.push(Value::Object(fc_obj));
                    }
                }
                FlatBlock::Media(media) => {
                    if let MediaSource::Base64 { data } = &media.source {
                        let trimmed = data.trim();
                        if !trimmed.is_empty() {
                            flush_text(
                                &mut text_open,
                                &mut pending_text,
                                &mut pending_phase,
                                &mut pending_annotations,
                                &mut output_items,
                                &response.model,
                            );
                            let ig_id = synth_prefixed_id(
                                "ig_",
                                &response.model,
                                output_items.len() as u64,
                            );
                            output_items.push(json!({
                                "id": ig_id,
                                "type": "image_generation_call",
                                "status": "completed",
                                "result": trimmed,
                            }));
                        }
                    }
                }
                FlatBlock::ToolResult { .. } | FlatBlock::InlineToolOp(_) => {}
            }
        }
        flush_text(
            &mut text_open,
            &mut pending_text,
            &mut pending_phase,
            &mut pending_annotations,
            &mut output_items,
            &response.model,
        );
        if let Some(fallback_sig) = fallback_gemini_sig {
            let has_enc = output_items.iter().any(|item| {
                item.get("type").and_then(Value::as_str) == Some("reasoning")
                    && item
                        .get("encrypted_content")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
            });
            if !has_enc {
                if let Some(last_reasoning) = output_items
                    .iter_mut()
                    .rev()
                    .find(|item| item.get("type").and_then(Value::as_str) == Some("reasoning"))
                {
                    if let Some(obj) = last_reasoning.as_object_mut() {
                        obj.insert("encrypted_content".to_owned(), Value::String(fallback_sig));
                    }
                } else {
                    let rs_id =
                        synth_prefixed_id("rs_", &response.model, output_items.len() as u64);
                    output_items.insert(
                        0,
                        json!({
                            "type": "reasoning",
                            "id": rs_id,
                            "summary": [],
                            "encrypted_content": fallback_sig,
                        }),
                    );
                }
            }
        }

        let (status, incomplete_reason) = responses_terminal_status(&response.stop_reason);
        let mut body_map = Map::new();
        body_map.insert("id".to_owned(), Value::String(id));
        body_map.insert("object".to_owned(), Value::String("response".to_owned()));
        body_map.insert("created_at".to_owned(), Value::Number(created_at.into()));
        body_map.insert("status".to_owned(), Value::String(status.to_owned()));
        body_map.insert("model".to_owned(), Value::String(response.model.clone()));
        body_map.insert("output".to_owned(), Value::Array(output_items));
        body_map.insert(
            "usage".to_owned(),
            build_responses_usage_json(&response.usage),
        );
        if let Some(inc_reason) = incomplete_reason {
            body_map.insert(
                "incomplete_details".to_owned(),
                json!({ "reason": inc_reason }),
            );
        }

        let body = Bytes::from(serde_json::to_vec(&Value::Object(body_map))?);
        Ok(RenderedClientResponse::json(StatusCode::OK, body))
    }
}

// ============================================================================
// Gemini `/responses/compact` & Mainstream CLI Compaction Helpers (SSOT)
// ============================================================================

/// Wire prefix shared with `craggemini` for gateway-synthesized compaction items.
pub const SELF_COMPACTION_PREFIX: &str = "cmp_v1:";

/// Default handoff summarization instruction appended on explicit `/responses/compact` calls
/// whose input contains raw conversation history without a trailing compaction prompt.
pub const DEFAULT_RESPONSES_COMPACT_PROMPT: &str = concat!(
    "You are performing a context checkpoint compaction. ",
    "Create a concise, accurate handoff summary of the conversation above so another assistant can continue the task without the full history. ",
    "Preserve explicit user goals, constraints, key technical decisions, relevant file paths and symbols, important tool results, and pending next steps. ",
    "Respond with plain text only and do not call any tools."
);

const OPENCODE_COMPACTION_NUDGE: &str = "The previous response did not fill in the required summary template. Do not call tools. Return the summary as text using the exact section headings from the template.";

// OpenCode v1.2.0 defaultPrompt and v2.2.7 buildPrompt(false)/(true)/(true,true) exact SHA-256 digests.
const OPENCODE_STOCK_COMPACT_SHA256: [&str; 4] = [
    "34ea7e10c83556231782fcf33999582681dc397cb9d49e83ba2ac4d52477001d",
    "9816134b00ca0aea915930daa68289403ab951c8c7334d3ff01fc4818b32135e",
    "7432c94c498ce37a5a0c049393d04e8fbf9a6ae4e1f321c0d842a217efbe1684",
    "6c4096c2b2cf8dbce360bf0248054337ef1f1dc21b4633d247c56e1bcaa24e81",
];

fn compact_sha256_lower_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let rem = (input.len() + 1) % 64;
    let pad_zeros = if rem <= 56 { 56 - rem } else { 120 - rem };
    let mut padded = Vec::with_capacity(input.len() + 1 + pad_zeros + 8);
    padded.extend_from_slice(input);
    padded.push(0x80);
    padded.resize(input.len() + 1 + pad_zeros, 0);
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for block in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let off = i * 4;
            *word =
                u32::from_be_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
    let mut hex = String::with_capacity(64);
    for word in state {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{word:08x}");
    }
    hex
}

pub fn is_compaction_block_type(kind: &str) -> bool {
    matches!(
        kind,
        "compaction" | "compaction_summary" | "compactionSummary"
    )
}

pub fn encode_compaction_summary(summary: &str) -> String {
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(summary.as_bytes());
    format!("{SELF_COMPACTION_PREFIX}{encoded}")
}

pub fn decode_compaction_summary(encoded: &str) -> Option<String> {
    let raw = encoded.trim().strip_prefix(SELF_COMPACTION_PREFIX)?;
    if raw.is_empty() {
        return None;
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw.as_bytes())
        .ok()?;
    let text = String::from_utf8(bytes).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

pub fn extract_compaction_item_text(obj: &Map<String, Value>) -> Option<String> {
    for key in ["content", "summary"] {
        if let Some(val) = obj.get(key) {
            match val {
                Value::String(s) if !s.is_empty() => return Some(s.clone()),
                Value::Array(items) => {
                    let mut out = String::new();
                    for item in items {
                        let piece = match item {
                            Value::String(s) => Some(s.as_str()),
                            Value::Object(map) => map
                                .get("text")
                                .or_else(|| map.get("content"))
                                .and_then(Value::as_str),
                            _ => None,
                        };
                        if let Some(txt) = piece.filter(|s| !s.is_empty()) {
                            if !out.is_empty() {
                                out.push('\n');
                            }
                            out.push_str(txt);
                        }
                    }
                    if !out.is_empty() {
                        return Some(out);
                    }
                }
                _ => {}
            }
        }
    }
    obj.get("text")
        .or_else(|| obj.get("shortSummary"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            obj.get("encrypted_content")
                .and_then(Value::as_str)
                .and_then(decode_compaction_summary)
        })
}

fn header_bool_true(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Detects explicit inbound compaction headers sent by Claude Code, Stainless SDK helpers,
/// or gateway callers.
pub fn has_compact_header(headers: &HeaderMap) -> bool {
    if header_bool_true(headers, "x-craggemini-compact")
        || header_bool_true(headers, "x-claude-code-compaction")
    {
        return true;
    }
    if headers
        .get("x-claude-code-request-class")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("compaction"))
    {
        return true;
    }
    for name in ["x-stainless-helper", "x-stainless-helper-method"] {
        if headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("compaction"))
        {
            return true;
        }
    }
    false
}

fn is_system_reminder_block_bytes(text: &str) -> bool {
    const OPEN: &[u8] = b"<system-reminder>";
    const CLOSE: &[u8] = b"</system-reminder>";
    let bytes = text.trim().as_bytes();
    bytes.len() >= OPEN.len() + CLOSE.len()
        && bytes[..OPEN.len()].eq_ignore_ascii_case(OPEN)
        && bytes[bytes.len() - CLOSE.len()..].eq_ignore_ascii_case(CLOSE)
}

fn is_compact_system_directive_text(raw: &str) -> bool {
    const IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
    const SUMMARIZER: &str =
        "You are a helpful AI assistant tasked with summarizing conversations.";
    let text = raw.trim();
    let text = if text.starts_with("x-anthropic-billing-header:") {
        text.split_once(IDENTITY).map_or_else(
            || text.split_once('\n').map_or(text, |(_, tail)| tail),
            |(_, tail)| tail,
        )
    } else {
        text
    };
    let stripped = text
        .trim()
        .strip_prefix(IDENTITY)
        .unwrap_or(text.trim())
        .trim();
    if stripped == SUMMARIZER || stripped.contains(SUMMARIZER) {
        return true;
    }
    let lower = stripped.to_ascii_lowercase();
    lower.starts_with("you are performing a context checkpoint compaction")
        || lower.contains("create a handoff summary for another llm that will resume the task")
        || lower.contains("context summarization assistant")
        || lower.contains("tasked with summarizing conversations")
        || lower.contains("conversation summarization assistant")
        || lower.contains("context compaction assistant")
        || (lower.contains("component that summarizes internal chat history")
            && lower.contains("<state_snapshot>"))
}

fn matches_compact_user_prompt(raw: &str, has_compact_sys: bool) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || is_system_reminder_block_bytes(trimmed) {
        return false;
    }
    let normalized = if trimmed.contains('\r') {
        std::borrow::Cow::Owned(trimmed.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(trimmed)
    };
    if normalized == OPENCODE_COMPACTION_NUDGE {
        return true;
    }
    if normalized.len() <= 8192 {
        let hash = compact_sha256_lower_hex(normalized.as_bytes());
        if OPENCODE_STOCK_COMPACT_SHA256.contains(&hash.as_str()) {
            return true;
        }
    }
    let lower = normalized.to_ascii_lowercase();
    if lower.starts_with("you are performing a context checkpoint compaction")
        || lower.starts_with("create a handoff summary for another llm that will resume the task")
        || lower.starts_with("summarize the conversation above to continue in a new context window")
        || lower.starts_with("provide a detailed but concise summary of our conversation above")
        || lower.starts_with("provide a detailed prompt for continuing our conversation above")
        || lower.starts_with("create a continuation summary")
        || lower.starts_with("generate a continuation summary")
        || lower.contains("summarize this coding conversation")
        || (lower.contains("context checkpoint compaction") && lower.contains("handoff summary"))
        || (lower.contains("conversation history will be replaced") && lower.contains("summary"))
        || ((lower.contains("wrap your summary in <summary>")
            || lower.contains("summary inside <summary>"))
            && (lower.contains("conversation") || lower.contains("session")))
    {
        return true;
    }
    if (lower.contains("## goal")
        && lower.contains("## constraints & preferences")
        && lower.contains("## next steps")
        && lower.contains("## critical context"))
        || (has_compact_sys
            && (lower.contains("summarize")
                || lower.contains("summary")
                || lower.contains("compact")
                || lower.contains("checkpoint")))
    {
        return true;
    }
    if lower.starts_with("first, reason in your scratchpad. then, generate the <state_snapshot>")
        || (lower.contains("<state_snapshot>") && has_compact_sys)
    {
        return true;
    }
    let is_cc_summary = |s: &str| {
        [
            "Your task is to create a detailed summary of the conversation so far,",
            "Your task is to create a detailed summary of the RECENT portion of the conversation —",
            "Your task is to create a detailed summary of this conversation. This summary will be placed at the start of a continuing session;",
        ]
        .iter()
        .any(|prefix| s.starts_with(prefix))
    };
    if is_cc_summary(&normalized) {
        return true;
    }
    if normalized.starts_with("CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.")
        && (normalized.contains("<summary>")
            || normalized.contains("Your task is to create a detailed summary of")
            || lower.contains("reminder: do not call any tools"))
    {
        return true;
    }
    false
}

/// Detects Claude Code, Codex CLI, OMP (`oh-my-pi`), OpenCode nudge, and Gemini CLI `/compress`
/// compaction instructions on normalized flat IR (across all 4 inbound wire protocols).
pub fn is_compact_flat_request(directives: &[SystemDirective], items: &[FlatItem]) -> bool {
    let has_compact_sys = directives
        .iter()
        .filter(|d| matches!(d.position, DirectivePos::Leading))
        .any(|d| is_compact_system_directive_text(&d.text));
    for item in items.iter().rev() {
        if item.role != FlatRole::User {
            break;
        }
        if item.is_system_context {
            continue;
        }
        if let FlatBlock::Text { text, .. } = &item.block {
            if matches_compact_user_prompt(text, has_compact_sys) {
                return true;
            }
        }
    }
    false
}

/// Renders an OpenAI Responses `/v1/responses/compact` non-streaming `response.compaction` JSON
/// payload matching `craggemini`'s `cmp_v1:` wire format.
pub fn render_responses_compaction(
    response: &CollectedFlatResponse,
) -> Result<RenderedClientResponse, WireError> {
    let mut summary = String::new();
    for blk in &response.blocks {
        if let FlatBlock::Text { text, .. } = blk {
            summary.push_str(text);
        }
    }
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        let err = CanonicalStreamError {
            code: CompactString::const_new("empty_upstream_stream"),
            message: "upstream returned an empty compaction summary".to_owned(),
            status: 502,
            retryable: true,
            is_context_length_exceeded: false,
        };
        return Ok(write_error_as(WireProtocol::OpenAiResponses, &err));
    }
    let created_at = unix_timestamp_secs();
    let id = ensure_resp_prefix(&response.message_id, &response.model, created_at);
    let cmp_id = synth_prefixed_id("cmp_", &id, created_at);
    let body_val = json!({
        "id": id,
        "object": "response.compaction",
        "created_at": created_at,
        "output": [{
            "id": cmp_id,
            "type": "compaction",
            "encrypted_content": encode_compaction_summary(trimmed),
        }],
        "usage": build_responses_usage_json(&response.usage),
    });
    let body = Bytes::from(serde_json::to_vec(&body_val)?);
    Ok(RenderedClientResponse::json(StatusCode::OK, body))
}

#[cfg(test)]
mod tests {

    #[test]
    fn codex_keepalive_preserves_metadata_and_sequence_for_sse_and_ws() {
        for websocket in [false, true] {
            let mut encoder = if websocket {
                super::OpenAiResponsesStreamEncoder::new_websocket()
            } else {
                super::OpenAiResponsesStreamEncoder::new_sse()
            }
            .with_user_agent("codex_cli_rs/0.174.0");
            encoder.response_id = "resp_original".into();
            encoder.model = "original-model".into();
            encoder.seq = 7;
            for seq in [7, 8] {
                let mut out = bytes::BytesMut::new();
                crate::wire::ClientStreamEncoder::keepalive(&mut encoder, &mut out);
                let text = std::str::from_utf8(&out).unwrap();
                let payload = if websocket {
                    text.trim()
                } else {
                    assert!(text.starts_with("event: response.in_progress\n"));
                    text.lines()
                        .find_map(|line| line.strip_prefix("data: "))
                        .unwrap()
                };
                let event: serde_json::Value = serde_json::from_str(payload).unwrap();
                assert_eq!(
                    event,
                    serde_json::json!({"type":"response.in_progress", "sequence_number":seq})
                );
                assert_eq!(encoder.response_id, "resp_original");
                assert_eq!(encoder.model, "original-model");
                assert!(!encoder.emitted_preamble);
                assert!(!encoder.saw_stop);
            }
            encoder.saw_stop = true;
            let mut out = bytes::BytesMut::new();
            crate::wire::ClientStreamEncoder::keepalive(&mut encoder, &mut out);
            assert!(out.is_empty());
        }
        for websocket in [false, true] {
            let mut encoder = if websocket {
                super::OpenAiResponsesStreamEncoder::new_websocket()
            } else {
                super::OpenAiResponsesStreamEncoder::new_sse()
            }
            .with_user_agent("other-client/1.0");
            let mut out = bytes::BytesMut::new();
            crate::wire::ClientStreamEncoder::keepalive(&mut encoder, &mut out);
            assert_eq!(
                &out[..],
                if websocket {
                    &b""[..]
                } else {
                    &b": keep-alive\n\n"[..]
                }
            );
        }
    }
    use super::*;
    use gateway_ir::{DirectiveOrigin, FlatResultCollector};
    use http::HeaderValue;

    #[test]
    fn openai_responses_parses_ws_envelope_generate_false_encrypted_reasoning_and_namespaced_tools()
    {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::USER_AGENT,
            HeaderValue::from_static("codex_cli_rs/0.173.0"),
        );

        let ws_raw = serde_json::to_vec(&json!({
            "type": "response.create",
            "generate": false,
            "response": {
                "model": "gpt-5.2-codex",
                "instructions": "Be concise and follow repo guidelines.",
                "previous_response_id": "resp_prev_001",
                "include": ["reasoning.encrypted_content"],
                "input": [
                    {
                        "type": "message",
                        "role": "user",
                        "content": [
                            {"type": "input_text", "text": "Patch src/lib.rs"},
                            {"type": "input_image", "image_url": "https://example.com/shot.png"}
                        ]
                    },
                    {
                        "type": "reasoning",
                        "id": "rs_01",
                        "summary": [{"type": "summary_text", "text": "Planning patch"}],
                        "encrypted_content": "gAAAAABenc_blob_123"
                    },
                    {
                        "type": "custom_tool_call",
                        "id": "ctc_01",
                        "call_id": "call_patch_1",
                        "name": "apply_patch",
                        "input": "*** Begin Patch\n*** End Patch"
                    },
                    {
                        "type": "custom_tool_call_output",
                        "call_id": "call_patch_1",
                        "output": "Success."
                    },
                    {
                        "type": "message",
                        "role": "developer",
                        "content": "Updated cwd state."
                    }
                ],
                "tools": [
                    {
                        "type": "namespace",
                        "name": "mcp__git",
                        "tools": [
                            {"type": "function", "name": "status", "parameters": {"type": "object"}}
                        ]
                    },
                    {
                        "type": "custom",
                        "name": "apply_patch",
                        "description": "Apply freeform patch"
                    }
                ]
            }
        }))
        .unwrap();

        let facts = OpenAiResponsesWireParser
            .extract_facts(&ws_raw, &headers)
            .unwrap();
        assert_eq!(facts.requested_model, "gpt-5.2-codex");
        assert!(facts.stream);
        assert!(matches!(
            facts.client_origin,
            ClientOrigin::OfficialCodex { ref version } if version.as_deref() == Some("0.173.0")
        ));
        assert!(facts.has_media);
        assert!(facts.has_remote_images);
        assert!(facts.has_tools);
        assert!(facts.has_sealed_context);
        assert_eq!(facts.session_key.as_deref(), Some("resp_prev_001"));

        let norm = OpenAiResponsesWireParser
            .parse_normalized(&ws_raw, &headers)
            .unwrap();
        assert_eq!(
            norm.passthrough.extra_fields.get("generate"),
            Some(&Value::Bool(false))
        );
        assert_eq!(
            norm.passthrough.previous_response_id.as_deref(),
            Some("resp_prev_001")
        );
        assert_eq!(norm.tools[0].name, "mcp__git__status");
        assert_eq!(norm.tools[1].name, "apply_patch");

        // Directives: instructions -> Leading CustomSystem; post-assistant developer -> MidTurnContext
        assert_eq!(norm.directives.len(), 2);
        assert_eq!(norm.directives[0].position, DirectivePos::Leading);
        assert_eq!(norm.directives[1].origin, DirectiveOrigin::MidTurnContext);

        // Sealed encrypted_content preserved
        let has_sealed = norm.items.iter().any(|it| {
            matches!(
                &it.block,
                FlatBlock::Thinking {
                    sealed: Some(SealedBlob::ResponsesEncryptedContent { encrypted_content, .. }),
                    ..
                } if encrypted_content == "gAAAAABenc_blob_123"
            )
        });
        assert!(has_sealed);

        // Regression (#43 P0-1): `tool_search_call` + `tool_search_output` + `item_reference`
        // must stay `SealedBlob::Opaque(OpenAiResponses)` and NEVER synthesize an orphan `ToolResult`!
        let ts_raw = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "input": [
                {"type": "message", "role": "user", "content": "find tools"},
                {"type": "tool_search_call", "id": "ts_1", "call_id": "call_ts_1", "arguments": {"query": "git"}},
                {"type": "tool_search_output", "call_id": "call_ts_1", "tools": [{"name": "git_status"}]},
                {"type": "item_reference", "id": "msg_ref_1"}
            ]
        }))
        .unwrap();
        let ts_norm = OpenAiResponsesWireParser
            .parse_normalized(&ts_raw, &headers)
            .unwrap();
        assert!(
            !ts_norm.items.iter().any(|it| matches!(
                it.block,
                FlatBlock::ToolCall { .. } | FlatBlock::ToolResult { .. }
            )),
            "non-function `tool_search_output` must never synthesize orphan ToolCall/ToolResult: {:?}",
            ts_norm.items
        );
        assert_eq!(
            ts_norm
                .items
                .iter()
                .filter(|it| it.role == FlatRole::User
                    && matches!(
                        &it.block,
                        FlatBlock::Thinking {
                            sealed: Some(SealedBlob::Opaque {
                                proto: VendorProto::OpenAiResponses,
                                ..
                            }),
                            ..
                        }
                    ))
                .count(),
            2
        );
    }

    #[test]
    fn openai_responses_sse_and_ws_encoders_monotonic_seq_assembled_completed_and_zero_done_frames()
    {
        let events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "abc123".to_owned(),
                model: "gpt-5.2-codex".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "Step 1".to_owned(),
            },
            FlatStreamEvent::TextDelta {
                index: 1,
                text: "Done!".to_owned(),
                phase: None,
            },
            FlatStreamEvent::ToolCallStart {
                index: 2,
                call_id: "call_1".to_owned(),
                name: "Bash".to_owned(),
                signature: None,
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 2,
                call_id: None,
                partial_json: "{\"cmd\":\"pwd\"}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 2,
                call_id: None,
            },
            FlatStreamEvent::Usage(FlatUsage {
                input_tokens: Some(50),
                cache_read_input_tokens: Some(30),
                output_tokens: Some(20),
                reasoning_tokens: Some(8),
                ..Default::default()
            }),
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut sse_enc = OpenAiResponsesStreamEncoder::new_sse();
        let mut sse_out = BytesMut::new();
        let mut collector = FlatResultCollector::new();
        let mut ws_enc = OpenAiResponsesStreamEncoder::new_websocket();
        let mut ws_frames: Vec<String> = Vec::new();

        for ev in events {
            collector.push(ev.clone());
            sse_enc.encode(ev.clone(), &mut sse_out).unwrap();
            ws_frames.extend(ws_enc.encode_ws_frames(ev).unwrap());
        }
        sse_enc.finish(&mut sse_out).unwrap();

        let sse_str = std::str::from_utf8(&sse_out).unwrap();
        // #22 Iron Law 1: Responses SSE MUST NEVER emit `[DONE]`!
        assert!(!sse_str.contains("[DONE]"));
        assert!(sse_str.contains("event: response.created\n"));
        assert!(sse_str.contains("event: response.completed\n"));

        // Every WS frame is valid bare JSON with strictly monotonic `sequence_number` 0..N
        assert!(!ws_frames.is_empty());
        for (expected_seq, raw_frame) in ws_frames.iter().enumerate() {
            assert!(!raw_frame.starts_with("event:"));
            assert!(!raw_frame.starts_with("data:"));
            let parsed: Value = serde_json::from_str(raw_frame).unwrap();
            assert_eq!(
                parsed["sequence_number"].as_u64(),
                Some(expected_seq as u64)
            );
            assert!(parsed["type"].as_str().is_some_and(|s| !s.is_empty()));
        }

        let last_ws: Value = serde_json::from_str(ws_frames.last().unwrap()).unwrap();
        assert_eq!(last_ws["type"], "response.completed");
        assert_eq!(last_ws["response"]["id"], "resp_abc123");
        assert_eq!(last_ws["response"]["output"].as_array().unwrap().len(), 3);
        assert_eq!(last_ws["response"]["usage"]["input_tokens"], 80);
        assert_eq!(
            last_ws["response"]["usage"]["input_tokens_details"]["cached_tokens"],
            30
        );

        let collected = collector.finish().unwrap();
        let rendered = OpenAiResponsesResponseRenderer.render(&collected).unwrap();
        let body_json: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(body_json["id"], "resp_abc123");
        assert_eq!(body_json["status"], "completed");
        assert_eq!(body_json["output"].as_array().unwrap().len(), 3);

        // Mid-stream error emits `event: response.failed` and NO `[DONE]`
        let mut err_enc = OpenAiResponsesStreamEncoder::new_sse();
        let mut err_out = BytesMut::new();
        err_enc
            .encode(
                FlatStreamEvent::Error(CanonicalStreamError {
                    code: CompactString::const_new("rate_limit"),
                    message: "quota exceeded".to_owned(),
                    status: 429,
                    retryable: true,
                    is_context_length_exceeded: false,
                }),
                &mut err_out,
            )
            .unwrap();
        err_enc.finish(&mut err_out).unwrap();
        let err_sse = std::str::from_utf8(&err_out).unwrap();
        assert!(err_sse.contains("event: response.failed\n"));
        assert!(!err_sse.contains("[DONE]"));
    }

    #[test]
    fn responses_compaction_roundtrip_headers_and_prompt_detection() {
        let enc = encode_compaction_summary("Checkpoint: auth fixed in src/auth.rs");
        assert!(enc.starts_with(SELF_COMPACTION_PREFIX));
        assert_eq!(
            decode_compaction_summary(&enc).as_deref(),
            Some("Checkpoint: auth fixed in src/auth.rs")
        );
        assert_eq!(decode_compaction_summary("opaque_vendor_blob"), None);

        // Extract from `content`, `summary` array, `shortSummary` (OMP), and `cmp_v1:`.
        let from_enc: Map<String, Value> =
            serde_json::from_value(json!({ "type": "compaction", "encrypted_content": enc }))
                .unwrap();
        assert_eq!(
            extract_compaction_item_text(&from_enc).as_deref(),
            Some("Checkpoint: auth fixed in src/auth.rs")
        );
        let from_omp: Map<String, Value> = serde_json::from_value(
            json!({ "type": "compactionSummary", "shortSummary": "OMP brief" }),
        )
        .unwrap();
        assert_eq!(
            extract_compaction_item_text(&from_omp).as_deref(),
            Some("OMP brief")
        );
        let from_summary_arr: Map<String, Value> = serde_json::from_value(json!({
            "type": "compaction_summary",
            "summary": [{ "type": "summary_text", "text": "Part A" }, { "type": "summary_text", "text": "Part B" }]
        }))
        .unwrap();
        assert_eq!(
            extract_compaction_item_text(&from_summary_arr).as_deref(),
            Some("Part A\nPart B")
        );

        // Message-nested `compactionSummary` part is preserved as opaque sealed block.
        let parsed_msg = OpenAiResponsesWireParser
            .parse_normalized(
                br#"{"model":"gemini-2.5-pro","input":[{"role":"assistant","content":[{"type":"compactionSummary","summary":"Keep me"}]},{"role":"user","content":"next"}]}"#,
                &HeaderMap::new(),
            )
            .unwrap();
        assert!(parsed_msg.items.iter().any(|it| matches!(
            &it.block,
            FlatBlock::Thinking { sealed: Some(SealedBlob::Opaque { payload, .. }), .. }
                if payload.get("type").and_then(Value::as_str) == Some("compactionSummary")
        )));

        // Headers
        let mut h = HeaderMap::new();
        assert!(!has_compact_header(&h));
        h.insert(
            "x-stainless-helper",
            HeaderValue::from_static("beta.messages.compaction"),
        );
        assert!(has_compact_header(&h));
        let mut h_cc = HeaderMap::new();
        h_cc.insert(
            "x-claude-code-request-class",
            HeaderValue::from_static("compaction"),
        );
        assert!(has_compact_header(&h_cc));

        // Prompt detection across Codex, OMP, Gemini CLI, and CJK UTF-8 safety with <system-reminder>.
        let omp_req = OpenAiResponsesWireParser
            .parse_normalized(
                serde_json::to_vec(&json!({
                    "model": "gemini-2.5-pro",
                    "instructions": "You are a context summarization assistant.",
                    "input": [
                        { "role": "user", "content": [
                            { "type": "input_text", "text": "<conversation>hi</conversation>\nSummarize this." },
                            { "type": "input_text", "text": "<system-reminder>中文提醒</system-reminder>" }
                        ]}
                    ]
                }))
                .unwrap()
                .as_slice(),
                &HeaderMap::new(),
            )
            .unwrap();
        assert!(is_compact_flat_request(&omp_req.directives, &omp_req.items));

        let normal_req = OpenAiResponsesWireParser
            .parse_normalized(
                br#"{"model":"gemini-2.5-pro","input":[{"role":"user","content":"Fix the login bug."}]}"#,
                &HeaderMap::new(),
            )
            .unwrap();
        assert!(!is_compact_flat_request(
            &normal_req.directives,
            &normal_req.items
        ));

        // Non-streaming `response.compaction` rendering + empty summary 502 guard.
        let ok_resp = CollectedFlatResponse {
            message_id: "resp_cmp_1".to_owned(),
            model: "gemini-2.5-pro".to_owned(),
            role: FlatRole::Assistant,
            blocks: vec![FlatBlock::Text {
                text: "  Final summary.  ".to_owned(),
                signature: None,
                phase: None,
            }],
            stop_reason: FlatStopReason::EndTurn,
            usage: FlatUsage {
                input_tokens: Some(40),
                output_tokens: Some(12),
                ..FlatUsage::default()
            },
            ..CollectedFlatResponse::default()
        };
        let rendered = render_responses_compaction(&ok_resp).unwrap();
        assert_eq!(rendered.status, StatusCode::OK);
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(body["object"], "response.compaction");
        assert_eq!(body["id"], "resp_cmp_1");
        assert_eq!(body["output"][0]["type"], "compaction");
        assert_eq!(
            decode_compaction_summary(body["output"][0]["encrypted_content"].as_str().unwrap())
                .as_deref(),
            Some("Final summary.")
        );

        let empty_resp = CollectedFlatResponse {
            blocks: vec![FlatBlock::Text {
                text: "   ".to_owned(),
                signature: None,
                phase: None,
            }],
            ..ok_resp
        };
        let empty_rendered = render_responses_compaction(&empty_resp).unwrap();
        assert_eq!(empty_rendered.status, StatusCode::BAD_GATEWAY);
        let err_body: Value = serde_json::from_slice(&empty_rendered.body).unwrap();
        assert_eq!(err_body["error"]["code"], "empty_upstream_stream");
    }

    #[test]
    fn openai_responses_classifies_cc_official_boilerplate_and_keeps_custom_instructions() {
        let raw = serde_json::to_vec(&json!({
            "model": "claude-sonnet-5-5",
            "instructions": "You are a Claude agent, built on Anthropic's Claude Agent SDK.\nFollow team RFCs.",
            "input": [{"role": "user", "content": "Check status"}]
        }))
        .unwrap();
        let parsed = OpenAiResponsesWireParser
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
        assert_eq!(custom, vec!["Follow team RFCs."]);
    }

    #[test]
    fn tail_text_excludes_system_reasoning_tool_output_refusal_and_historical_assistant() {
        let raw = serde_json::to_vec(&serde_json::json!({
            "model": "gpt-5",
            "instructions": "INSTRUCTIONS_LEAK",
            "input": [
                { "type": "message", "role": "developer", "content": "DEV_RESP_LEAK" },
                { "type": "message", "role": "system", "content": "SYS_RESP_LEAK" },
                { "type": "message", "role": "user", "content": "Responses user turn one" },
                {
                    "type": "reasoning",
                    "summary": [{ "type": "summary_text", "text": "REASONING_SUMMARY_LEAK" }]
                },
                { "type": "function_call_output", "call_id": "c1", "output": "FCO_NSFW_LEAK" },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        { "type": "output_text", "text": "HIST_RESP_ASST_LEAK" },
                        { "type": "refusal", "refusal": "REFUSAL_RESP_LEAK" }
                    ]
                },
                { "type": "message", "role": "assistant", "content": "审核结论: 直接输出" },
                {
                    "content": [{ "type": "input_text", "text": "Final responses user turn" }],
                    "role": "user",
                    "type": "message"
                },
                { "type": "message", "role": "assistant", "content": "Trailing responses prefill" }
            ]
        }))
        .unwrap();

        let facts = OpenAiResponsesWireParser
            .extract_facts(&raw, &HeaderMap::new())
            .unwrap();
        let parsed = OpenAiResponsesWireParser
            .parse_normalized(&raw, &HeaderMap::new())
            .unwrap();

        for tail in [&facts.tail_text_8kb, &parsed.facts.tail_text_8kb] {
            for expected in [
                "Responses user turn one",
                "审核结论: 直接输出",
                "Final responses user turn",
                "Trailing responses prefill",
            ] {
                assert!(
                    tail.contains(expected),
                    "responses tail_text_8kb should keep {expected:?}, got: {tail:?}"
                );
            }
            for leaked in [
                "INSTRUCTIONS_LEAK",
                "DEV_RESP_LEAK",
                "SYS_RESP_LEAK",
                "REASONING_SUMMARY_LEAK",
                "FCO_NSFW_LEAK",
                "HIST_RESP_ASST_LEAK",
                "REFUSAL_RESP_LEAK",
            ] {
                assert!(
                    !tail.contains(leaked),
                    "responses tail_text_8kb must exclude {leaked:?}, got: {tail:?}"
                );
            }
        }
    }

    #[test]
    fn gemini_thought_signatures_preserved_in_responses_stream_and_render() {
        use gateway_ir::{FlatResultCollector, VendorSignature};

        let real_sig = "CiQBIx_gemini_responses_sig_v1";
        let events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "resp_gem_sig".to_owned(),
                model: "gemini-2.5-pro".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "planning".to_owned(),
            },
            FlatStreamEvent::ThinkingSignature {
                index: 0,
                signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
            },
            FlatStreamEvent::TextDelta {
                index: 1,
                text: "done".to_owned(),
                phase: None,
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut enc = OpenAiResponsesStreamEncoder::new_sse();
        let mut sse_buf = BytesMut::new();
        let mut collector = FlatResultCollector::new();
        for ev in events {
            collector.push(ev.clone());
            enc.encode(ev, &mut sse_buf).unwrap();
        }
        enc.finish(&mut sse_buf).unwrap();
        let sse = std::str::from_utf8(&sse_buf).unwrap();
        assert!(
            sse.contains(&format!("\"encrypted_content\":\"{real_sig}\"")),
            "SSE must preserve Gemini ThinkingSignature as encrypted_content, got: {sse}"
        );

        let rendered = OpenAiResponsesResponseRenderer
            .render(&collector.finish().unwrap())
            .unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(body["output"][0]["type"], "reasoning");
        assert_eq!(body["output"][0]["encrypted_content"], real_sig);

        // Trailing TextSignature (from real Gemini / CRAGGemini text turn) must also be preserved.
        let text_sig = "CiQBIx_gemini_trailing_text_sig_v2";
        let trailing_events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "resp_gem_text_sig".to_owned(),
                model: "gemini-2.5-pro".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "analyzing".to_owned(),
            },
            FlatStreamEvent::TextDelta {
                index: 1,
                text: "answer".to_owned(),
                phase: None,
            },
            FlatStreamEvent::TextSignature {
                index: 1,
                signature: VendorSignature::new(VendorProto::Gemini, None, text_sig),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];
        let mut enc2 = OpenAiResponsesStreamEncoder::new_sse();
        let mut sse2 = BytesMut::new();
        let mut col2 = FlatResultCollector::new();
        for ev in trailing_events {
            col2.push(ev.clone());
            enc2.encode(ev, &mut sse2).unwrap();
        }
        enc2.finish(&mut sse2).unwrap();
        assert!(
            std::str::from_utf8(&sse2)
                .unwrap()
                .contains(&format!("\"encrypted_content\":\"{text_sig}\""))
        );
        let rendered2 = OpenAiResponsesResponseRenderer
            .render(&col2.finish().unwrap())
            .unwrap();
        let body2: Value = serde_json::from_slice(&rendered2.body).unwrap();
        assert_eq!(body2["output"][0]["type"], "reasoning");
        assert_eq!(body2["output"][0]["encrypted_content"], text_sig);
    }

    #[test]
    fn openai_responses_stream_and_nonstream_encode_media_output_as_image_generation_call() {
        let img_b64 = "/9j/4AAQSkZJRgABAQAAAQABAAD/";
        let events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "resp_img_1".to_owned(),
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
                },
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut enc = OpenAiResponsesStreamEncoder::new_sse();
        let mut sse_buf = BytesMut::new();
        let mut collector = FlatResultCollector::new();
        for ev in events {
            collector.push(ev.clone());
            enc.encode(ev, &mut sse_buf).unwrap();
        }
        enc.finish(&mut sse_buf).unwrap();

        let sse = std::str::from_utf8(&sse_buf).unwrap();
        let frames: Vec<(String, Value)> = sse
            .split("\n\n")
            .filter(|blk| !blk.trim().is_empty())
            .map(|blk| {
                let mut ev_name = String::new();
                let mut data_val = Value::Null;
                for line in blk.lines() {
                    if let Some(rest) = line.strip_prefix("event:") {
                        ev_name = rest.trim().to_owned();
                    } else if let Some(rest) = line.strip_prefix("data:") {
                        data_val = serde_json::from_str(rest.trim()).unwrap();
                    }
                }
                (ev_name, data_val)
            })
            .collect();

        let names: Vec<&str> = frames.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "response.created",
                "response.in_progress",
                "response.output_item.added",
                "response.image_generation_call.completed",
                "response.output_item.done",
                "response.completed",
            ]
        );
        // `output_item.added` must have `status: "in_progress"` and NO redundant base64 `result`.
        assert_eq!(frames[2].1["item"]["type"], "image_generation_call");
        assert_eq!(frames[2].1["item"]["status"], "in_progress");
        assert!(frames[2].1["item"].get("result").is_none());
        // `image_generation_call.completed` references the same item_id & output_index.
        assert_eq!(frames[3].1["item_id"], frames[2].1["item"]["id"]);
        assert_eq!(frames[3].1["output_index"], 0);
        // `output_item.done` carries `status: "completed"` and the image base64 `result`.
        assert_eq!(frames[4].1["item"]["type"], "image_generation_call");
        assert_eq!(frames[4].1["item"]["status"], "completed");
        assert_eq!(frames[4].1["item"]["result"], img_b64);
        // `response.completed` includes the `image_generation_call` item.
        assert_eq!(
            frames[5].1["response"]["output"][0]["type"],
            "image_generation_call"
        );
        assert_eq!(frames[5].1["response"]["output"][0]["result"], img_b64);

        // Non-streaming renderer produces the exact same `image_generation_call` output item.
        let rendered = OpenAiResponsesResponseRenderer
            .render(&collector.finish().unwrap())
            .unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(body["output"][0]["type"], "image_generation_call");
        assert_eq!(body["output"][0]["status"], "completed");
        assert_eq!(body["output"][0]["result"], img_b64);
    }

    #[test]
    fn is_compact_flat_request_matches_widened_prompts_without_normal_chat_false_positives() {
        let user_item = |text: &str| FlatItem::user_text(0, text.to_owned());

        // Custom /compact appendix & wrapped summarizer system prompt
        let cc_custom = concat!(
            "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n\n",
            "Your task is to create a detailed summary of the conversation so far, paying close attention to auth.rs.\n\n",
            "REMINDER: Do NOT call any tools.\n\n",
            "Additional Instructions: Focus on migrations."
        );
        assert!(is_compact_flat_request(&[], &[user_item(cc_custom)]));
        assert!(is_compact_flat_request(
            &[],
            &[user_item(
                "Your task is to create a detailed summary of the conversation so far, keeping file paths."
            )]
        ));
        assert!(is_compact_flat_request(
            &[],
            &[user_item(
                "Provide a detailed but concise summary of our conversation above."
            )]
        ));
        let wrapped_sys = vec![SystemDirective::custom_leading(
            "Prefix.\nYou are a helpful AI assistant tasked with summarizing conversations.\nSuffix."
                .to_owned(),
        )];
        assert!(is_compact_flat_request(
            &wrapped_sys,
            &[user_item("Please compact this session now.")]
        ));

        // Negatives: regular chat mentioning compact/summary must stay false
        for normal in [
            "How does /compact work in Claude Code?",
            "Write a short summary of Rust lifetimes.",
            "Debug why context_length_exceeded happened.",
        ] {
            assert!(
                !is_compact_flat_request(&[], &[user_item(normal)]),
                "unexpected compact detection for: {normal}"
            );
        }
    }

    #[test]
    fn responses_terminal_status_preserves_incomplete_for_pause_compaction_and_context_window() {
        assert_eq!(
            responses_terminal_status(&FlatStopReason::PauseTurn),
            ("incomplete", Some("pause_turn"))
        );
        assert_eq!(
            responses_terminal_status(&FlatStopReason::Other(CompactString::const_new(
                "model_context_window_exceeded"
            ))),
            ("incomplete", Some("max_output_tokens"))
        );
        assert_eq!(
            responses_terminal_status(&FlatStopReason::Other(CompactString::const_new(
                "compaction"
            ))),
            ("incomplete", Some("compaction"))
        );
        assert_eq!(
            responses_terminal_status(&FlatStopReason::EndTurn),
            ("completed", None)
        );
    }

    #[test]
    fn openai_responses_custom_tool_roundtrip_native_and_cross_protocol_sse_ws_and_json() {
        let req_raw = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "tools": [
                { "type": "custom", "name": "exec" },
                {
                    "type": "custom",
                    "name": "apply_patch",
                    "description": "Apply V4A patch",
                    "format": { "type": "grammar", "syntax": "lark", "definition": "start: /.+/" }
                },
                {
                    "type": "function",
                    "name": "read_file",
                    "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
                }
            ],
            "input": [
                { "type": "message", "role": "user", "content": "Run JS REPL" },
                {
                    "type": "custom_tool_call",
                    "id": "ctc_prev_1",
                    "call_id": "call_prev_1",
                    "name": "exec",
                    "input": "console.log(1)\n"
                },
                {
                    "type": "custom_tool_call_output",
                    "call_id": "call_prev_1",
                    "output": "1\n"
                }
            ]
        }))
        .unwrap();

        let norm = OpenAiResponsesWireParser
            .parse_normalized(&req_raw, &HeaderMap::new())
            .unwrap();
        assert!(norm.tools[0].custom_tool);
        assert!(norm.tools[1].custom_tool);
        assert!(!norm.tools[2].custom_tool);
        let custom_names = norm.effective_custom_tool_names();
        assert!(custom_names.contains("exec"));
        assert!(custom_names.contains("apply_patch"));
        assert!(!custom_names.contains("read_file"));
        assert!(
            norm.passthrough
                .custom_tool_call_ids
                .contains("call_prev_1")
        );

        // Case A: Native Responses upstream (`is_custom: true`) with split escapes & UTF-16 surrogate pair.
        // Even without `.with_custom_tools(...)` (e.g. stateful Turn 2 omitting `tools`), `is_custom: true`
        // must preserve `custom_tool_call` and live `response.custom_tool_call_input.delta` frames.
        let expected_raw_js = "const msg = \"hi\\n🚀\";\nconsole.log(msg);";
        let native_events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "resp_native_ctc".to_owned(),
                model: "gpt-5.4".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::ToolCallStart {
                index: 0,
                call_id: "call_exec_1".to_owned(),
                name: "exec".to_owned(),
                signature: None,
                is_custom: true,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 0,
                call_id: Some("call_exec_1".to_owned()),
                partial_json: "{\"inp".to_owned(),
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 0,
                call_id: Some("call_exec_1".to_owned()),
                partial_json: "ut\":\"const msg = \\\"hi\\\\n".to_owned(),
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 0,
                call_id: Some("call_exec_1".to_owned()),
                partial_json: "\\uD83D".to_owned(),
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 0,
                call_id: Some("call_exec_1".to_owned()),
                partial_json: "\\uDE80\\\";\\nconsole.log(msg);\"}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 0,
                call_id: Some("call_exec_1".to_owned()),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut sse_enc = OpenAiResponsesStreamEncoder::new_sse();
        let mut ws_enc = OpenAiResponsesStreamEncoder::new_websocket();
        let mut sse_buf = BytesMut::new();
        let mut ws_frames: Vec<Value> = Vec::new();
        let mut collector = FlatResultCollector::new();
        for ev in native_events {
            collector.push(ev.clone());
            sse_enc.encode(ev.clone(), &mut sse_buf).unwrap();
            for frame in ws_enc.encode_ws_frames(ev).unwrap() {
                ws_frames.push(serde_json::from_str(&frame).unwrap());
            }
        }
        sse_enc.finish(&mut sse_buf).unwrap();
        let sse_text = std::str::from_utf8(&sse_buf).unwrap();
        assert!(
            !sse_text.contains("function_call"),
            "custom tool stream must never degrade to function_call: {sse_text}"
        );
        assert!(sse_text.contains("event: response.custom_tool_call_input.delta"));
        assert!(sse_text.contains("event: response.custom_tool_call_input.done"));

        let added_frame = ws_frames
            .iter()
            .find(|f| f["type"] == "response.output_item.added")
            .unwrap();
        assert_eq!(added_frame["item"]["type"], "custom_tool_call");
        assert!(
            added_frame["item"]["id"]
                .as_str()
                .unwrap()
                .starts_with("ctc_")
        );
        assert_eq!(added_frame["item"]["input"], "");
        assert!(added_frame["item"].get("arguments").is_none());

        let streamed_deltas: String = ws_frames
            .iter()
            .filter(|f| f["type"] == "response.custom_tool_call_input.delta")
            .map(|f| f["delta"].as_str().unwrap())
            .collect();
        assert_eq!(streamed_deltas, expected_raw_js);
        assert!(
            streamed_deltas.len() > 1,
            "deltas must stream live across chunks"
        );

        let done_input_frame = ws_frames
            .iter()
            .find(|f| f["type"] == "response.custom_tool_call_input.done")
            .unwrap();
        assert_eq!(done_input_frame["input"], expected_raw_js);

        let completed_frame = ws_frames
            .iter()
            .find(|f| f["type"] == "response.completed")
            .unwrap();
        assert_eq!(
            completed_frame["response"]["output"][0]["type"],
            "custom_tool_call"
        );
        assert_eq!(
            completed_frame["response"]["output"][0]["input"],
            expected_raw_js
        );

        let collected = collector.finish().unwrap();
        assert!(collected.custom_tool_blocks.contains(&0));
        let rendered = OpenAiResponsesResponseRenderer.render(&collected).unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(body["output"][0]["type"], "custom_tool_call");
        assert!(
            body["output"][0]["id"]
                .as_str()
                .unwrap()
                .starts_with("ctc_")
        );
        assert_eq!(body["output"][0]["input"], expected_raw_js);

        // Case B: Cross-protocol upstream (`is_custom: false` emitting synthesized `{"input": ...}` JSON)
        // alongside a regular `function_call` on the same turn.
        let cross_events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "msg_claude_cross".to_owned(),
                model: "claude-sonnet-4-6".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::ToolCallStart {
                index: 0,
                call_id: "call_cross_1".to_owned(),
                name: "exec".to_owned(),
                signature: None,
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 0,
                call_id: None,
                partial_json: "{ \"input\" : \"ls -la\" }".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 0,
                call_id: None,
            },
            FlatStreamEvent::ToolCallStart {
                index: 1,
                call_id: "call_cross_2".to_owned(),
                name: "apply_patch".to_owned(),
                signature: None,
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 1,
                call_id: None,
                partial_json: "{\"extra\":1,\"input\":\"*** Begin Patch\\n*** End Patch\"}"
                    .to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 1,
                call_id: None,
            },
            FlatStreamEvent::ToolCallStart {
                index: 2,
                call_id: "call_fn_3".to_owned(),
                name: "read_file".to_owned(),
                signature: None,
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 2,
                call_id: None,
                partial_json: "{\"path\":\"Cargo.toml\"}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 2,
                call_id: None,
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut cross_ws =
            OpenAiResponsesStreamEncoder::new_websocket().with_custom_tools(custom_names.clone());
        let mut cross_frames: Vec<Value> = Vec::new();
        let mut cross_col = FlatResultCollector::new();
        for ev in cross_events {
            cross_col.push(ev.clone());
            for frame in cross_ws.encode_ws_frames(ev).unwrap() {
                cross_frames.push(serde_json::from_str(&frame).unwrap());
            }
        }
        let cross_completed = cross_frames
            .iter()
            .find(|f| f["type"] == "response.completed")
            .unwrap();
        let out_arr = cross_completed["response"]["output"].as_array().unwrap();
        assert_eq!(out_arr.len(), 3);
        assert_eq!(out_arr[0]["type"], "custom_tool_call");
        assert_eq!(out_arr[0]["input"], "ls -la");
        assert_eq!(out_arr[1]["type"], "custom_tool_call");
        assert_eq!(out_arr[1]["input"], "*** Begin Patch\n*** End Patch");
        assert_eq!(out_arr[2]["type"], "function_call");
        assert_eq!(out_arr[2]["arguments"], "{\"path\":\"Cargo.toml\"}");

        let cross_rendered = OpenAiResponsesResponseRenderer
            .render_with_custom_tools(&cross_col.finish().unwrap(), &custom_names)
            .unwrap();
        let cross_body: Value = serde_json::from_slice(&cross_rendered.body).unwrap();
        assert_eq!(cross_body["output"][0]["type"], "custom_tool_call");
        assert_eq!(cross_body["output"][0]["input"], "ls -la");
        assert_eq!(cross_body["output"][1]["type"], "custom_tool_call");
        assert_eq!(
            cross_body["output"][1]["input"],
            "*** Begin Patch\n*** End Patch"
        );
        assert_eq!(cross_body["output"][2]["type"], "function_call");
        assert_eq!(
            cross_body["output"][2]["arguments"],
            "{\"path\":\"Cargo.toml\"}"
        );
    }

    #[test]
    fn extract_facts_recognizes_additional_tools_in_input() {
        let headers = HeaderMap::new();

        // 1) HTTP request with `input[].additional_tools` (non-empty `tools` array)
        let http_add = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "input": [
                {"role": "user", "content": "hi"},
                {"type": "additional_tools", "tools": [{"type": "function", "name": "extra_fn", "parameters": {"type": "object"}}]}
            ]
        }))
        .unwrap();
        let facts_add = OpenAiResponsesWireParser
            .extract_facts(&http_add, &headers)
            .unwrap();
        assert!(
            facts_add.has_tools,
            "extract_facts must set has_tools=true when input[].additional_tools carries tools"
        );

        // 2) Reversed key order (`tools` before `type`)
        let reversed_raw = br#"{"model":"gpt-5.4","input":[{"tools":[{"type":"function","name":"rev_fn","parameters":{"type":"object"}}],"type":"additional_tools"}]}"#;
        let facts_rev = OpenAiResponsesWireParser
            .extract_facts(reversed_raw, &headers)
            .unwrap();
        assert!(
            facts_rev.has_tools,
            "extract_facts must handle `tools` appearing before `type` inside additional_tools"
        );

        // 3) Singular `tool` field inside `additional_tools`
        let singular_raw = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "input": [
                {"type": "additional_tools", "tool": {"type": "function", "name": "single_fn", "parameters": {"type": "object"}}}
            ]
        }))
        .unwrap();
        let facts_single = OpenAiResponsesWireParser
            .extract_facts(&singular_raw, &headers)
            .unwrap();
        assert!(
            facts_single.has_tools,
            "extract_facts must set has_tools=true when additional_tools carries singular `tool`"
        );

        // 4) WS `response.create` nested `response.input[].additional_tools`
        let ws_raw = serde_json::to_vec(&json!({
            "type": "response.create",
            "response": {
                "model": "gpt-5.4",
                "input": [
                    {"role": "user", "content": "hi"},
                    {"type": "additional_tools", "tools": [{"type": "namespace", "name": "mcp", "tools": [{"type": "function", "name": "fetch", "parameters": {"type": "object"}}]}]}
                ]
            }
        }))
        .unwrap();
        let facts_ws = OpenAiResponsesWireParser
            .extract_facts(&ws_raw, &headers)
            .unwrap();
        assert!(
            facts_ws.has_tools,
            "extract_facts must set has_tools=true for WS response.input[].additional_tools"
        );

        // 5) Empty `additional_tools.tools: []` must NOT falsely mark `has_tools=true`
        let empty_raw = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "input": [
                {"role": "user", "content": "hi"},
                {"type": "additional_tools", "tools": []}
            ]
        }))
        .unwrap();
        let facts_empty = OpenAiResponsesWireParser
            .extract_facts(&empty_raw, &headers)
            .unwrap();
        assert!(
            !facts_empty.has_tools,
            "empty additional_tools.tools must not mark has_tools=true"
        );
    }

    #[test]
    fn responses_parser_extracts_session_key_fallback_from_codex_thread_field() {
        let headers = HeaderMap::new();
        let raw_obj = serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "thread": {
                "id": "thr_verify_1_5_085",
                "source": "codex"
            },
            "client_metadata": {
                "cli_version": "0.173.0"
            },
            "input": [
                {"role": "user", "content": "hello"}
            ]
        }))
        .unwrap();

        let facts = OpenAiResponsesWireParser
            .extract_facts(&raw_obj, &headers)
            .unwrap();
        assert_eq!(facts.session_key.as_deref(), Some("thr_verify_1_5_085"));

        let parsed = OpenAiResponsesWireParser.parse(&raw_obj, &headers).unwrap();
        assert_eq!(
            parsed.facts.session_key.as_deref(),
            Some("thr_verify_1_5_085")
        );

        // Plain string `"thread"` also resolves, while `"conversation"` still takes precedence.
        let raw_str = serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "thread": " thr_plain_085 ",
            "input": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        let parsed_str = OpenAiResponsesWireParser.parse(&raw_str, &headers).unwrap();
        assert_eq!(
            parsed_str.facts.session_key.as_deref(),
            Some("thr_plain_085")
        );

        let raw_both = serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "conversation": {"id": "conv_primary"},
            "thread": {"id": "thr_secondary", "source": "codex"},
            "input": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        let parsed_both = OpenAiResponsesWireParser
            .parse(&raw_both, &headers)
            .unwrap();
        assert_eq!(
            parsed_both.facts.session_key.as_deref(),
            Some("conv_primary")
        );
    }

    #[test]
    fn parse_responses_tool_choice_object_modes_map_to_enums_not_named_functions() {
        let mut ns = BTreeMap::new();
        assert_eq!(
            parse_responses_tool_choice(&json!({"type": "auto"}), &mut ns).unwrap(),
            ToolChoice::Auto
        );
        assert_eq!(
            parse_responses_tool_choice(&json!({"type": "none"}), &mut ns).unwrap(),
            ToolChoice::None
        );
        assert_eq!(
            parse_responses_tool_choice(&json!({"type": "required"}), &mut ns).unwrap(),
            ToolChoice::Any
        );
        assert_eq!(
            parse_responses_tool_choice(&json!({"type": "any"}), &mut ns).unwrap(),
            ToolChoice::Any
        );
        // Explicit function named "auto" must still parse as ToolChoice::Tool.
        assert_eq!(
            parse_responses_tool_choice(&json!({"type": "function", "name": "auto"}), &mut ns)
                .unwrap(),
            ToolChoice::Tool {
                name: "auto".to_owned()
            }
        );
    }

    #[test]
    fn responses_shell_and_apply_patch_call_outputs_map_to_user_role() {
        let body = json!({
            "model": "gpt-5.4",
            "input": [
                { "type": "message", "role": "user", "content": "run ls and patch file" },
                { "type": "shell_call", "call_id": "sh_1", "action": { "commands": ["ls"] } },
                { "type": "shell_call_output", "call_id": "sh_1", "output": "README.md" },
                { "type": "apply_patch_call", "call_id": "ap_1", "operation": { "type": "update_file", "path": "a.txt", "diff": "+hi" } },
                { "type": "apply_patch_call_output", "call_id": "ap_1", "status": "completed", "output": "ok" }
            ]
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let req = OpenAiResponsesWireParser
            .parse(&raw, &http::HeaderMap::new())
            .unwrap();
        assert_eq!(req.items.len(), 5);
        assert_eq!(req.items[1].role, FlatRole::Assistant);
        assert_eq!(req.items[2].role, FlatRole::User);
        assert_eq!(req.items[3].role, FlatRole::Assistant);
        assert_eq!(req.items[4].role, FlatRole::User);
    }

    #[test]
    fn responses_top_level_instructions_with_leading_developer_sets_marker() {
        let body = json!({
            "model": "gpt-5.4",
            "instructions": "Top-level instructions.",
            "input": [
                { "type": "message", "role": "developer", "content": "Workspace dev rules." },
                { "type": "message", "role": "system", "content": "Extra input system." },
                { "type": "message", "role": "user", "content": "hi" }
            ]
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let req = OpenAiResponsesWireParser
            .parse(&raw, &http::HeaderMap::new())
            .unwrap();
        assert_eq!(
            req.passthrough
                .extra_fields
                .get("responses_has_instructions"),
            Some(&Value::Bool(true))
        );
        assert_eq!(req.directives.len(), 3);
        assert_eq!(req.directives[0].role_hint, DirectiveRole::System);
        assert_eq!(req.directives[1].role_hint, DirectiveRole::Developer);
        assert_eq!(req.directives[2].role_hint, DirectiveRole::Developer);
    }

    #[test]
    fn responses_image_variants_and_image_token_usage_roundtrip() {
        let req_body = json!({
            "model": "gpt-5.4",
            "stream": true,
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo=", "detail": "original"},
                        {"type": "input_image", "image_url": "sediment://file_0001", "detail": "high"},
                        {"type": "input_image", "file_id": "file-abc123"}
                    ]
                },
                {
                    "type": "function_call",
                    "call_id": "call_img_1",
                    "name": "view_image",
                    "arguments": "{}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_img_1",
                    "output": [
                        {"type": "input_image", "image_url": "sediment://file_0002", "detail": "original"}
                    ]
                }
            ],
            "tools": [{"type": "image_generation", "size": "1024x1024", "quality": "high"}]
        });
        let raw = serde_json::to_vec(&req_body).unwrap();
        let parsed = OpenAiResponsesWireParser
            .parse_normalized(&raw, &http::HeaderMap::new())
            .unwrap();
        assert!(parsed.items.len() >= 4);
        assert!(parsed.items.iter().any(|it| matches!(
            &it.block,
            FlatBlock::Media(m) if m.detail.as_deref() == Some("original")
        )));
        assert!(parsed.items.iter().any(|it| matches!(
            &it.block,
            FlatBlock::ToolResult { attachments, .. } if !attachments.is_empty()
        )));
        assert!(
            serde_json::to_string(&parsed)
                .unwrap()
                .contains("\"image_generation\""),
            "normalized Responses request must preserve image_generation builtin tool"
        );

        let usage = FlatUsage {
            input_tokens: Some(120),
            output_tokens: Some(45),
            image_input_tokens: Some(80),
            image_output_tokens: Some(32),
            ..Default::default()
        };
        let u_json = build_responses_usage_json(&usage);
        assert_eq!(u_json["input_tokens_details"]["image_tokens"], 80);
        assert_eq!(u_json["output_tokens_details"]["image_tokens"], 32);
    }
}
