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

mod facts;

use crate::crypto_util::{hex_encode_lower, sha256};
use crate::wire::anthropic::{
    BoundedPreviewBuffers, av_media_from_reference, classify_file_attachment,
    detect_non_cc_client_origin, extract_header_session_key, guess_image_media_type,
    is_agy_cli_identity_text, push_anthropic_text_segments, push_classified_directive,
    split_data_url,
};
use crate::wire::error_localize::{is_context_length_exceeded_message, write_error_as};
use crate::wire::gemini::is_mock_thought_signature;
use crate::wire::{
    ClientResponseRenderer, ClientStreamEncoder, InboundParser, RenderedClientResponse,
    ResponseIds, WireError, parse_inline_document_resource,
};
use base64::Engine as _;
use bytes::{Bytes, BytesMut};
use compact_str::CompactString;
use gateway_ir::{
    CanonicalStreamError, ClientOrigin, CollectedFlatResponse, DirectivePos, DirectiveRole,
    FlatBlock, FlatItem, FlatMedia, FlatRole, FlatStopReason, FlatStreamEvent, FlatToolDef,
    FlatUsage, MediaKind, MediaSource, NormalizedFlatRequest, RoutingFacts, SealedBlob,
    SystemDirective, ThinkingMode, ToolChoice, UpstreamItem, VendorProto, WireProtocol,
    extract_custom_tool_raw_input,
};
use http::{HeaderMap, StatusCode};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{LazyLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CODEX_ENC_MIN_CHARS: usize = 8;
const CODEX_ENC_OWNER_MAX_ENTRIES: usize = 16_384;
const CODEX_ENC_INVALID_MAX_ENTRIES: usize = 4_096;
const CODEX_NAMED_CIPHERTEXT_MAX_ENTRIES: usize = 16_384;
/// As long as the scheduler keeps the mark of a session that switched accounts.
const CODEX_NAMED_CIPHERTEXT_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Default)]
struct CodexEncryptedOwnerRegistry {
    owners: HashMap<String, CompactString>,
    order: VecDeque<String>,
}

impl CodexEncryptedOwnerRegistry {
    fn insert(&mut self, key: String, account: &str) {
        let known = self
            .owners
            .insert(key.clone(), CompactString::from(account));
        if known.is_none() {
            if self.order.len() >= CODEX_ENC_OWNER_MAX_ENTRIES
                && let Some(oldest) = self.order.pop_front()
            {
                self.owners.remove(&oldest);
            }
            self.order.push_back(key);
        }
    }
}

#[derive(Default)]
struct CodexEncryptedInvalidRegistry {
    keys: HashSet<String>,
    order: VecDeque<String>,
}

static CODEX_ENCRYPTED_CONTENT_OWNERS: LazyLock<RwLock<CodexEncryptedOwnerRegistry>> =
    LazyLock::new(|| RwLock::new(CodexEncryptedOwnerRegistry::default()));

/// Ciphertext nobody recorded the issuer of, by the account it was first sent to.
static CODEX_CIPHERTEXT_CLAIMS: LazyLock<RwLock<CodexEncryptedOwnerRegistry>> =
    LazyLock::new(|| RwLock::new(CodexEncryptedOwnerRegistry::default()));

/// Tool arguments a session has named as ciphertext, by [`codex_ciphertext_scope`] and value, with the
/// time they were last sent. The oldest goes first when full.
#[derive(Default)]
struct CodexNamedCiphertext {
    seen: HashMap<String, Instant>,
    order: VecDeque<String>,
}

impl CodexNamedCiphertext {
    fn holds(&self, key: &str, now: Instant) -> bool {
        let seen = self.seen.get(key);
        seen.is_some_and(|at| now.duration_since(*at) < CODEX_NAMED_CIPHERTEXT_TTL)
    }

    fn insert(&mut self, key: String, now: Instant) {
        if let Some(at) = self.seen.get_mut(&key) {
            *at = now;
            return;
        }
        while let Some(oldest) = self.order.front()
            && (self.order.len() >= CODEX_NAMED_CIPHERTEXT_MAX_ENTRIES || !self.holds(oldest, now))
        {
            self.seen.remove(oldest);
            self.order.pop_front();
        }
        self.order.push_back(key.clone());
        self.seen.insert(key, now);
    }
}

static CODEX_NAMED_CIPHERTEXT: LazyLock<RwLock<CodexNamedCiphertext>> =
    LazyLock::new(|| RwLock::new(CodexNamedCiphertext::default()));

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
        guard.insert(key, acct);
    }
}

/// Marks a `reasoning.encrypted_content` blob permanently unreadable so future rebuilds strip it.
pub fn mark_codex_encrypted_content_invalid(raw_enc: &str) {
    let Some(key) = codex_encrypted_content_owner_key(raw_enc) else {
        return;
    };
    // The account it was sent to could not read it, so it may belong to another one.
    if let Ok(mut claims) = CODEX_CIPHERTEXT_CLAIMS.write()
        && claims.owners.remove(&key).is_some()
    {
        claims.order.retain(|claimed| *claimed != key);
    }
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
    match codex_encrypted_content_owner(raw_enc) {
        Some(issuing) => issuing.as_str() == target_account_id.trim(),
        None => !switched_or_purified,
    }
}

/// The account on record as the issuer of `raw_enc`.
pub fn codex_encrypted_content_owner(raw_enc: &str) -> Option<CompactString> {
    let key = codex_encrypted_content_owner_key(raw_enc)?;
    let registry = CODEX_ENCRYPTED_CONTENT_OWNERS.read().ok()?;
    registry.owners.get(&key).cloned()
}

/// Ties ciphertext without a recorded issuer to the account it is sent to, unless it is tied already.
/// Kept apart from the issuers: the markers it was found by come from the client.
pub fn claim_codex_ciphertext(raw_enc: &str, account_id: &str) {
    let Some(key) = codex_encrypted_content_owner_key(raw_enc) else {
        return;
    };
    if let Ok(mut claims) = CODEX_CIPHERTEXT_CLAIMS.write()
        && !claims.owners.contains_key(&key)
    {
        claims.insert(key, account_id.trim());
    }
}

/// The account [`claim_codex_ciphertext`] tied `raw_enc` to.
pub fn codex_ciphertext_claim(raw_enc: &str) -> Option<CompactString> {
    let key = codex_encrypted_content_owner_key(raw_enc)?;
    let claims = CODEX_CIPHERTEXT_CLAIMS.read().ok()?;
    claims.owners.get(&key).cloned()
}

/// One session of one API key, for [`codex_named_ciphertext`]. Empty when either is not known.
pub fn codex_ciphertext_scope(api_key_id: &str, session_id: &str) -> CompactString {
    if api_key_id.is_empty() || session_id.is_empty() {
        return CompactString::default();
    }
    let digest = sha256(format!("{api_key_id}\0{session_id}").as_bytes());
    CompactString::from(&hex_encode_lower(&digest)[..32])
}

/// Whether `raw` is ciphertext by what the session says: the request at hand does (`named`), or an
/// earlier one of the same `scope` did. A client can lose the label on the way. What it says counts
/// for its own session only: elsewhere the same words may be plain text.
pub fn codex_named_ciphertext(scope: &str, raw: &str, named: bool) -> bool {
    let key = Some(scope).filter(|scope| !scope.is_empty());
    let key = key.and_then(|scope| {
        Some(format!(
            "{scope}{}",
            codex_encrypted_content_owner_key(raw)?
        ))
    });
    let Some(key) = key else {
        return named;
    };
    let now = Instant::now();
    let known = named || (CODEX_NAMED_CIPHERTEXT.read()).is_ok_and(|table| table.holds(&key, now));
    if known && let Ok(mut table) = CODEX_NAMED_CIPHERTEXT.write() {
        table.insert(key, now);
    }
    known
}

/// Sealed values of a `function_call`: `encrypted_function_args` only names the parameters, their
/// ciphertext sits in `arguments`.
pub fn codex_sealed_function_args(item: &Value) -> Vec<String> {
    let names = codex_sealed_arg_names(item).unwrap_or_default();
    if names.is_empty() {
        return Vec::new();
    }
    let args: Value = item["arguments"]
        .as_str()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    names
        .iter()
        .filter_map(|name| args.get(name))
        .map(|arg| arg.as_str().map_or_else(|| arg.to_string(), str::to_owned))
        .collect()
}

/// The parameters a `function_call` labels as sealed; `None` without a label.
pub fn codex_sealed_arg_names(item: &Value) -> Option<Vec<String>> {
    let names = item["encrypted_function_args"].as_array()?.iter();
    Some(names.filter_map(Value::as_str).map(str::to_owned).collect())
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

/// Use the same ID for client-visible Responses frames and previous_response_id lookup.
pub fn responses_wire_id(raw_id: &str) -> String {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() || trimmed.starts_with("resp_") {
        trimmed.to_owned()
    } else {
        format!("resp_{trimmed}")
    }
}

fn ensure_resp_prefix(raw_id: &str, ids: &ResponseIds) -> String {
    if raw_id.trim().is_empty() {
        return ids.synth("resp_", 0);
    }
    responses_wire_id(raw_id)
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
    let id = ensure_resp_prefix(response_id.unwrap_or(""), &ResponseIds::default());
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
        facts::extract_responses_facts_streaming(raw, headers)
    }

    fn parse(&self, raw: &[u8], headers: &HeaderMap) -> Result<NormalizedFlatRequest, WireError> {
        parse_responses_full(raw, headers)
    }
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

// Codex embeds the current role catalog in this one string. Keep every other
// field (including strict, required, enums and other descriptions) significant.
fn spawn_agent_contract(tool: &Value) -> Option<Value> {
    let mut contract = tool.clone();
    let description = contract.pointer_mut("/parameters/properties/agent_type/description")?;
    if !description.is_string() {
        return None;
    }
    *description = Value::Null;
    Some(contract)
}

// Count all spellings the parser maps to the same name, including flat
// declarations. Only the canonical namespace children can be refreshed.
fn spawn_agent_count(tool: &Value) -> usize {
    let matches = |namespace: Option<&str>, function: &Value| {
        function["name"].as_str().is_some_and(|name| {
            name.trim().ends_with("spawn_agent")
                && qualify_namespaced_tool(namespace, name) == "collaboration__spawn_agent"
        })
    };
    if tool["type"].as_str().map(str::trim) == Some("namespace") {
        return tool["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|child| matches(tool["name"].as_str(), child))
            .count();
    }
    let function = tool
        .get("function")
        .filter(|f| f.is_object())
        .unwrap_or(tool);
    usize::from(matches(tool["namespace"].as_str(), function))
}

fn additional_tools(item: &Value) -> &[Value] {
    item["tools"]
        .as_array()
        .map(Vec::as_slice)
        .or_else(|| item.get("tool").map(std::slice::from_ref))
        .unwrap_or_default()
}

fn has_multiple_snapshots(items: &[Value]) -> bool {
    items
        .iter()
        .filter(|v| v["type"] == "additional_tools")
        .take(2)
        .count()
        == 2
}

/// Codex replays old MCP catalogs and collaboration role descriptions on resume.
/// Only roll forward function schemas across *distinct* additional_tools items.
/// Do this before IR parsing and on the separate native Responses passthrough copy.
/// Never touch top-level tools, function calls, results, or sealed compactions.
pub fn reconcile_mcp_snapshots(body: &mut Map<String, Value>) {
    let Some(items) = body.get("input").and_then(Value::as_array) else {
        return;
    };
    if !has_multiple_snapshots(items) {
        return;
    }

    // A flat tool and a namespace child are separate identities. Never relax
    // conflicts within a single batch or between different kinds of tools.
    type Position = (usize, usize, Option<usize>);
    let mut stale = HashSet::<Position>::new();
    {
        let mut catalogs: HashMap<(&str, &str), Vec<(Position, &Value)>> = HashMap::new();
        for (i, item) in items.iter().enumerate() {
            if item["type"] != "additional_tools" {
                continue;
            }
            for (j, t) in additional_tools(item).iter().enumerate() {
                let Some(name) = t["name"].as_str().map(str::trim) else {
                    continue;
                };
                let mcp = name.starts_with("mcp__") && name.len() > 5;
                if !mcp && name != "collaboration" {
                    continue;
                }
                if t["type"] == "namespace" {
                    if let Some(children) = t["tools"].as_array() {
                        for (k, child) in children.iter().enumerate() {
                            let Some(n) = child["name"]
                                .as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            else {
                                continue;
                            };
                            if (mcp || n == "spawn_agent")
                                && child["type"] == "function"
                                && child["parameters"].is_object()
                            {
                                catalogs
                                    .entry((name, n))
                                    .or_default()
                                    .push(((i, j, Some(k)), child));
                            }
                        }
                    }
                } else if mcp
                    && t["type"] == "function"
                    && t["parameters"].is_object()
                    && t.get("namespace").is_none()
                    && t.get("function").is_none()
                    && name[5..].contains("__")
                {
                    catalogs
                        .entry(("", name))
                        .or_default()
                        .push(((i, j, None), t));
                }
            }
        }
        for ((namespace, _), entries) in catalogs {
            let Some(((_, latest), prior)) = entries.split_last() else {
                continue;
            };
            if prior
                .iter()
                .all(|(_, tool)| tool["parameters"] == latest["parameters"])
            {
                continue;
            }
            if entries
                .windows(2)
                .any(|pair| (pair[0].0).0 == (pair[1].0).0)
            {
                continue;
            }
            if namespace == "collaboration" {
                let declarations = body
                    .get("tools")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .chain(
                        items
                            .iter()
                            .filter(|v| v["type"] == "additional_tools")
                            .flat_map(additional_tools),
                    )
                    .map(spawn_agent_count)
                    .sum::<usize>();
                if declarations != entries.len() {
                    continue;
                }
                let Some(contract) = spawn_agent_contract(latest) else {
                    continue;
                };
                if !prior
                    .iter()
                    .all(|(_, tool)| spawn_agent_contract(tool).as_ref() == Some(&contract))
                {
                    continue;
                }
            }
            stale.extend(prior.iter().map(|(pos, _)| *pos));
        }
    }
    if stale.is_empty() {
        return;
    }
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return;
    };

    fn keep(tool: &mut Value, i: usize, j: usize, stale: &HashSet<Position>) -> bool {
        if stale.contains(&(i, j, None)) {
            return false;
        }
        if tool["type"] == "namespace" {
            if let Some(children) = tool.get_mut("tools").and_then(Value::as_array_mut) {
                let was_empty = children.is_empty();
                let mut k = 0;
                children.retain(|_| {
                    let retain = !stale.contains(&(i, j, Some(k)));
                    k += 1;
                    retain
                });
                return was_empty || !children.is_empty();
            }
        }
        true
    }

    let mut n = 0;
    items.retain_mut(|item| {
        let i = n;
        n += 1;
        if item["type"] != "additional_tools" {
            return true;
        }
        if let Some(tools) = item.get_mut("tools").and_then(Value::as_array_mut) {
            let was_empty = tools.is_empty();
            let mut j = 0;
            tools.retain_mut(|tool| {
                let result = keep(tool, i, j, &stale);
                j += 1;
                result
            });
            was_empty || !tools.is_empty()
        } else {
            item.get_mut("tool")
                .is_none_or(|tool| keep(tool, i, 0, &stale))
        }
    });
}

fn parse_responses_full(
    raw: &[u8],
    headers: &HeaderMap,
) -> Result<NormalizedFlatRequest, WireError> {
    let root: Value = serde_json::from_slice(raw)?;
    parse_responses_dom(root, headers)
}

// Keep the shared DOM immutable. Only envelopes and competing MCP
// snapshots need the original owned rewrite path.
pub(crate) fn parse_cached_responses(
    root: &Value,
    headers: &HeaderMap,
) -> Result<NormalizedFlatRequest, WireError> {
    if let Some(obj) = root.as_object()
        && !obj.get("type").is_some_and(Value::is_string)
        && !obj
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|a| has_multiple_snapshots(a))
    {
        return parse_responses_payload(
            obj,
            false,
            obj.get("generate").and_then(Value::as_bool),
            headers,
        );
    }
    parse_responses_dom(root.clone(), headers)
}

fn parse_responses_dom(
    root: Value,
    headers: &HeaderMap,
) -> Result<NormalizedFlatRequest, WireError> {
    let UnwrappedResponsesEnvelope {
        payload: mut raw_obj,
        is_ws: is_ws_envelope,
        generate: generate_flag,
    } = unwrap_responses_envelope(root)?;
    reconcile_mcp_snapshots(&mut raw_obj);
    parse_responses_payload(&raw_obj, is_ws_envelope, generate_flag, headers)
}

fn parse_responses_payload(
    raw_obj: &Map<String, Value>,
    is_ws_envelope: bool,
    generate_flag: Option<bool>,
    headers: &HeaderMap,
) -> Result<NormalizedFlatRequest, WireError> {
    let merged_obj = super::merge_extra_body(raw_obj)?;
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
    if !facts.client_origin.is_agy_cli() && is_agy_cli_identity_text(&facts.system_preview) {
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
                    if let Some(sealed) = codex_sealed_arg_names(item_val) {
                        req.passthrough
                            .sealed_tool_args
                            .entry(call_id.clone())
                            .or_default()
                            .extend(sealed);
                    }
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
                validate_responses_media_part(itype, iobj)?;
                if let Some(mut media) = parse_responses_media_part(itype, iobj) {
                    crate::wire::gemini::apply_part_media_options(&mut media, iobj);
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
                        media_options: None,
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
                    media_options: None,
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
                media_options: None,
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
                media_options: None,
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
                    media_options: None,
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

fn validate_responses_media_part(ptype: &str, pobj: &Map<String, Value>) -> Result<(), WireError> {
    if ptype != "input_file" {
        return Ok(());
    }
    let filename = pobj.get("filename").and_then(Value::as_str);
    let raw = pobj
        .get("file_url")
        .or_else(|| pobj.get("file_data"))
        .and_then(Value::as_str)
        .map(str::trim);
    let Some(raw) = raw else {
        return Ok(());
    };
    if !gateway_ir::is_local_file_reference(raw) {
        return Ok(());
    }
    let looks_like_pdf = |value: &str| {
        value
            .split(['?', '#'])
            .next()
            .unwrap_or(value)
            .trim()
            .to_ascii_lowercase()
            .ends_with(".pdf")
    };
    if filename.is_some_and(looks_like_pdf) || looks_like_pdf(raw) {
        return Err(WireError::InvalidRequest(
            "unsupported_media_type: local PDF input_file references are not allowed".to_owned(),
        ));
    }
    Ok(())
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
                        validate_responses_media_part(ptype, pobj)?;
                        if let Some(mut media) = parse_responses_media_part(ptype, pobj) {
                            crate::wire::gemini::apply_part_media_options(&mut media, pobj);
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
                    "resource" | "resource_link" => {
                        if let Some(media) = parse_inline_document_resource(pobj)? {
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
                } else {
                    validate_responses_media_part(ptype, pobj)?;
                    if let Some(mut media) = parse_responses_media_part(ptype, pobj) {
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

pub fn parse_responses_tools(arr: &[Value], out: &mut Vec<FlatToolDef>) -> Result<(), WireError> {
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

/// Native Responses tool search calls and results, shared by the decoder and encoder.
pub fn is_responses_tool_search_item(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("tool_search_call" | "tool_search_output")
    )
}

/// Native Responses callback items that reserve an output index on `.added` and emit their
/// final payload as `SealedBlob::Opaque(OpenAiResponses)` on `.done`.
pub fn is_responses_callback_item(item: &Value) -> bool {
    is_responses_video_item(item)
        || is_responses_tool_search_item(item)
        || gateway_ir::is_responses_local_tool_item(item)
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
        has_logprobs: bool,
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
    /// `*.done` for the arguments went out; `output_item.done` may still wait for the upstream item.
    args_done: bool,
    closed: bool,
}

/// Text of every part when all of them have `kind`, the only shape official clients can replay.
fn joined_part_text(parts: &Value, kind: &str) -> Option<String> {
    parts
        .as_array()?
        .iter()
        .map(|part| part["text"].as_str().filter(|_| part["type"] == kind))
        .collect()
}

/// Overwrites `fields` with the upstream values, so the next turn replays them as issued.
fn restore_upstream_fields(target: &mut Map<String, Value>, upstream: &Value, fields: &[&str]) {
    for field in fields {
        if !upstream[*field].is_null() {
            target.insert((*field).to_owned(), upstream[*field].clone());
        }
    }
}

#[derive(Debug, Default)]
pub struct OpenAiResponsesStreamEncoder {
    ids: ResponseIds,
    response_tier: Option<CompactString>,
    /// When `true`, writes newline-delimited bare JSON event objects (1 line = 1 WebSocket message)
    /// without `event:` / `data:` SSE wrappers.
    ws_bare_json: bool,
    codex_keepalive: bool,
    custom_tool_names: HashSet<String>,
    namespaced_tools: BTreeMap<String, (CompactString, String)>,
    pending_reasoning_item_ids: HashMap<u32, String>,
    pending_item_ids: HashMap<u32, String>,
    pending_revised_prompts: HashMap<u32, String>,
    pending_text_logprobs: HashSet<u32>,
    upstream_items: HashMap<u32, UpstreamItem>,
    response_id: String,
    model: String,
    created_at: u64,
    seq: u64,
    emitted_preamble: bool,
    saw_stop: bool,
    saw_error: bool,
    active_item: Option<ActiveResponsesItem>,
    tool_items: HashMap<u32, ActiveToolCallItem>,
    callback_output_indices: HashMap<u32, usize>,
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
        if !self.response_id.starts_with("resp_") {
            self.response_id = ensure_resp_prefix(&self.response_id, &self.ids);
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
        if matches!(
            event_type,
            "response.completed" | "response.incomplete" | "response.failed"
        ) && let Some(image) = self.usage.image_tool
            && let Some(response) = fields.get_mut("response")
        {
            response["tool_usage"] = json!({"image_gen":image});
        }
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

    fn take_upstream_item(&mut self, upstream_index: u32) -> Option<Box<Value>> {
        match self.upstream_items.remove(&upstream_index) {
            Some(UpstreamItem::Done(item)) => Some(item),
            _ => None,
        }
    }

    // The upstream original is used only when the client received exactly its text. Masking,
    // redaction, translation or truncation in between keeps the rebuilt item.
    fn close_active_item(&mut self, out: &mut BytesMut) {
        let Some(active) = self.active_item.take() else {
            return;
        };
        match active {
            ActiveResponsesItem::Reasoning {
                upstream_index,
                output_index,
                item_id,
                summary_opened,
                text_buf,
                encrypted_content,
                preset_summary,
            } => {
                let upstream = self.take_upstream_item(upstream_index).filter(|item| {
                    // Raw `reasoning_text` also reaches the client as summary text and stays there:
                    // replayed as `content`, the upstream would refuse it.
                    joined_part_text(&item["summary"], "summary_text").as_ref() == Some(&text_buf)
                });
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

                let use_preset = !preset_summary.is_empty()
                    && (text_buf.is_empty()
                        || (preset_summary.len() > 1 && preset_summary.concat() == text_buf));
                let summary_arr: Vec<Value> = if use_preset {
                    preset_summary
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .map(|s| json!({ "type": "summary_text", "text": s }))
                        .collect()
                } else if !text_buf.is_empty() {
                    vec![json!({ "type": "summary_text", "text": text_buf })]
                } else {
                    Vec::new()
                };

                let mut item_obj = Map::new();
                item_obj.insert("type".to_owned(), Value::String("reasoning".to_owned()));
                item_obj.insert("id".to_owned(), Value::String(item_id));
                item_obj.insert("summary".to_owned(), Value::Array(summary_arr));
                if let Some(enc) = encrypted_content {
                    item_obj.insert("encrypted_content".to_owned(), Value::String(enc));
                }
                if let Some(item) = upstream {
                    restore_upstream_fields(
                        &mut item_obj,
                        &item,
                        &["summary", "encrypted_content"],
                    );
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
                upstream_index,
                output_index,
                item_id,
                text_buf,
                phase,
                annotations,
                has_logprobs,
            } => {
                let upstream = self.take_upstream_item(upstream_index).filter(|item| {
                    joined_part_text(&item["content"], "output_text").as_ref() == Some(&text_buf)
                });
                let mut done_txt = Map::new();
                done_txt.insert("item_id".to_owned(), Value::String(item_id.clone()));
                done_txt.insert(
                    "output_index".to_owned(),
                    Value::Number(output_index.into()),
                );
                done_txt.insert("content_index".to_owned(), Value::Number(0.into()));
                done_txt.insert("text".to_owned(), Value::String(text_buf.clone()));
                self.emit_event(out, "response.output_text.done", done_txt);

                let mut part_obj = Map::new();
                part_obj.insert("type".to_owned(), Value::String("output_text".to_owned()));
                part_obj.insert("text".to_owned(), Value::String(text_buf));
                part_obj.insert("annotations".to_owned(), Value::Array(annotations));
                if has_logprobs {
                    part_obj.insert("logprobs".to_owned(), Value::Array(Vec::new()));
                }
                let part_val = Value::Object(part_obj);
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
                if let Some(mut item) = upstream {
                    for part in item["content"].as_array_mut().into_iter().flatten() {
                        if part["annotations"].is_null() {
                            part["annotations"] = json!([]);
                        }
                    }
                    restore_upstream_fields(
                        &mut item_obj,
                        &item,
                        &["status", "phase", "content", "encrypted_content"],
                    );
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
        }
    }

    fn close_open_tools(
        &mut self,
        out: &mut BytesMut,
        select: impl Fn(&ActiveToolCallItem) -> bool,
    ) {
        let mut open: Vec<(usize, u32)> = self
            .tool_items
            .iter()
            .filter(|(_, slot)| !slot.closed && select(slot))
            .map(|(index, slot)| (slot.output_index, *index))
            .collect();
        open.sort_unstable();
        for (_, index) in open {
            self.close_tool_call(out, index);
        }
    }

    fn add_callback_item(&mut self, out: &mut BytesMut, item: Value) -> usize {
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

    fn finish_tool_args(&mut self, out: &mut BytesMut, upstream_index: u32) {
        let Some(slot) = self.tool_items.get_mut(&upstream_index) else {
            return;
        };
        if slot.args_done {
            return;
        }
        slot.args_done = true;
        let output_index = slot.output_index;
        let item_id = slot.item_id.clone();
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
            input_done.insert("item_id".to_owned(), Value::String(item_id));
            input_done.insert(
                "output_index".to_owned(),
                Value::Number(output_index.into()),
            );
            input_done.insert("input".to_owned(), Value::String(final_input));
            self.emit_event(out, "response.custom_tool_call_input.done", input_done);
            return;
        }

        let args = if args_buf.trim().is_empty() {
            "{}".to_owned()
        } else {
            args_buf
        };
        let mut args_done = Map::new();
        args_done.insert("item_id".to_owned(), Value::String(item_id));
        args_done.insert(
            "output_index".to_owned(),
            Value::Number(output_index.into()),
        );
        args_done.insert("arguments".to_owned(), Value::String(args));
        self.emit_event(out, "response.function_call_arguments.done", args_done);
    }

    fn close_tool_call(&mut self, out: &mut BytesMut, upstream_index: u32) {
        self.finish_tool_args(out, upstream_index);
        let upstream = self.take_upstream_item(upstream_index);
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

        if is_custom {
            let final_input = extract_custom_tool_raw_input(&args_buf);
            let upstream = upstream.filter(|item| item["input"] == final_input);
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
            if let Some(item) = upstream {
                restore_upstream_fields(
                    &mut completed_obj,
                    &item,
                    &["status", "encrypted_content"],
                );
            }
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

        let upstream = upstream.filter(|item| item["arguments"] == args_buf);
        let args = if args_buf.trim().is_empty() {
            "{}".to_owned()
        } else {
            args_buf
        };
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
        if let Some(item) = upstream {
            restore_upstream_fields(
                &mut completed_obj,
                &item,
                &[
                    "arguments",
                    "status",
                    "encrypted_function_args",
                    "encrypted_content",
                ],
            );
        }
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
                if !self.emitted_preamble && !message_id.trim().is_empty() {
                    self.response_id = message_id;
                }
                if !model.is_empty() {
                    self.model = model;
                }
                self.ensure_preamble(out);
            }
            FlatStreamEvent::ThinkingStart { index, item_id } => {
                if let Some(id) = item_id.filter(|s| !s.trim().is_empty()) {
                    let already_active = matches!(
                        &self.active_item,
                        Some(ActiveResponsesItem::Reasoning { upstream_index, .. })
                            if *upstream_index == index
                    );
                    if !already_active {
                        self.ensure_preamble(out);
                        self.close_active_item(out);
                        let output_index = self.next_output_index;
                        self.next_output_index += 1;
                        let mut added = Map::new();
                        added.insert(
                            "output_index".to_owned(),
                            Value::Number(output_index.into()),
                        );
                        added.insert(
                            "item".to_owned(),
                            json!({
                                "type": "reasoning",
                                "id": id,
                                "summary": [],
                            }),
                        );
                        self.emit_event(out, "response.output_item.added", added);
                        self.active_item = Some(ActiveResponsesItem::Reasoning {
                            upstream_index: index,
                            output_index,
                            item_id: id,
                            summary_opened: false,
                            text_buf: String::new(),
                            encrypted_content: None,
                            preset_summary: Vec::new(),
                        });
                    }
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
            FlatStreamEvent::ItemMeta {
                index,
                item_id,
                revised_prompt,
                has_output_logprobs,
                upstream_item,
            } => {
                match upstream_item {
                    Some(UpstreamItem::Pending) => {
                        self.upstream_items
                            .entry(index)
                            .or_insert(UpstreamItem::Pending);
                    }
                    Some(done) => {
                        self.upstream_items.insert(index, done);
                        if self.tool_items.get(&index).is_some_and(|s| s.args_done) {
                            self.close_tool_call(out, index);
                        }
                    }
                    None => {}
                }
                if let Some(id) = item_id.filter(|s| !s.trim().is_empty()) {
                    self.pending_item_ids.insert(index, id);
                }
                if let Some(rp) = revised_prompt.filter(|s| !s.is_empty()) {
                    self.pending_revised_prompts.insert(index, rp);
                }
                if has_output_logprobs {
                    if let Some(ActiveResponsesItem::Message {
                        upstream_index,
                        has_logprobs,
                        ..
                    }) = self.active_item.as_mut()
                        && *upstream_index == index
                    {
                        *has_logprobs = true;
                    } else {
                        self.pending_text_logprobs.insert(index);
                    }
                }
            }
            FlatStreamEvent::SearchResult { .. } => {}

            FlatStreamEvent::MediaOutput { index, media } => {
                if let MediaSource::Base64 { data } = media.source {
                    let trimmed = data.trim();
                    if !trimmed.is_empty() {
                        self.ensure_preamble(out);
                        self.close_active_item(out);

                        let output_index = self.next_output_index;
                        self.next_output_index += 1;
                        let item_id = self
                            .pending_item_ids
                            .remove(&index)
                            .unwrap_or_else(|| self.ids.synth("ig_", output_index));
                        let revised_prompt = self.pending_revised_prompts.remove(&index);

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

                        let mut done_obj = Map::new();
                        done_obj.insert("id".to_owned(), Value::String(item_id));
                        done_obj.insert(
                            "type".to_owned(),
                            Value::String("image_generation_call".to_owned()),
                        );
                        done_obj.insert("status".to_owned(), Value::String("completed".to_owned()));
                        if let Some(rp) = revised_prompt {
                            done_obj.insert("revised_prompt".to_owned(), Value::String(rp));
                        }
                        done_obj.insert("result".to_owned(), Value::String(trimmed.to_owned()));
                        let done_item_val = Value::Object(done_obj);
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
                let resolved_id = self
                    .pending_reasoning_item_ids
                    .remove(&index)
                    .unwrap_or_else(|| self.ids.synth("rs_", output_index));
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
                let resolved_id = self.ids.synth("rs_", output_index);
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
                        .unwrap_or_else(|| self.ids.synth("rs_", output_index));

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
                            .or(self.pending_reasoning_item_ids.remove(&index))
                            .unwrap_or_else(|| self.ids.synth("rs_", output_index));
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
                    SealedBlob::ResponsesCallbackItemAdded { item }
                        if is_responses_callback_item(&item) =>
                    {
                        let output_index = self.add_callback_item(out, item);
                        self.callback_output_indices.insert(index, output_index);
                    }
                    SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        payload,
                    } => {
                        let output_index = if is_responses_callback_item(&payload) {
                            self.callback_output_indices
                                .remove(&index)
                                .unwrap_or_else(|| self.add_callback_item(out, payload.clone()))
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
                    let item_id = self
                        .pending_item_ids
                        .remove(&index)
                        .unwrap_or_else(|| self.ids.synth("msg_", output_index));
                    let has_logprobs = self.pending_text_logprobs.remove(&index);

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

                    let mut part_obj = Map::new();
                    part_obj.insert("type".to_owned(), Value::String("output_text".to_owned()));
                    part_obj.insert("text".to_owned(), Value::String(String::new()));
                    part_obj.insert("annotations".to_owned(), Value::Array(Vec::new()));
                    if has_logprobs {
                        part_obj.insert("logprobs".to_owned(), Value::Array(Vec::new()));
                    }
                    let mut part_added = Map::new();
                    part_added.insert("item_id".to_owned(), Value::String(item_id.clone()));
                    part_added.insert(
                        "output_index".to_owned(),
                        Value::Number(output_index.into()),
                    );
                    part_added.insert("content_index".to_owned(), Value::Number(0.into()));
                    part_added.insert("part".to_owned(), Value::Object(part_obj));
                    self.emit_event(out, "response.content_part.added", part_added);

                    self.active_item = Some(ActiveResponsesItem::Message {
                        upstream_index: index,
                        output_index,
                        item_id,
                        text_buf: String::new(),
                        phase: norm_phase.clone(),
                        annotations: Vec::new(),
                        has_logprobs,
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
                    self.ids.synth("call_", output_index)
                } else {
                    call_id
                };
                let item_id = self.pending_item_ids.remove(&index).unwrap_or_else(|| {
                    self.ids
                        .synth(if effective_custom { "ctc_" } else { "fc_" }, output_index)
                });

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
                        args_done: false,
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
                    if !slot.args_done {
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
                self.finish_tool_args(out, index);
                if self.upstream_items.get(&index) != Some(&UpstreamItem::Pending) {
                    self.close_tool_call(out, index);
                }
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
                self.close_open_tools(out, |_| true);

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
                // Calls that already ended are complete, even if the upstream item never came.
                self.close_open_tools(out, |slot| slot.args_done);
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
                if self.usage.openai_write.is_some()
                    && let Some(response) = fields.get_mut("response")
                {
                    response["usage"] = build_responses_usage_json(&self.usage);
                }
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
    let read = u.cache_read_input_tokens.unwrap_or(0);
    let write = u.cache_creation_input_tokens.unwrap_or(0);
    let cached = if u.openai_write.is_some() {
        read
    } else {
        read + write
    };
    let prompt = input + read + write;
    let output = u.output_tokens.unwrap_or(0);
    let reasoning = u.reasoning_tokens.unwrap_or(0);
    let mut input_details = Map::new();
    input_details.insert("cached_tokens".to_owned(), Value::Number(cached.into()));
    u.write_openai_cache(&mut input_details);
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
        let ids = ResponseIds::default();
        let id = ensure_resp_prefix(&response.message_id, &ids);

        let mut output_items: Vec<Value> = Vec::with_capacity(response.blocks.len());
        let mut pending_text = String::new();
        let mut text_open = false;

        let mut pending_phase: Option<CompactString> = None;
        let mut pending_annotations = Vec::<Value>::new();
        let mut pending_msg_id: Option<String> = None;
        let mut pending_has_logprobs = false;
        let flush_text = |text_open: &mut bool,
                          pending_text: &mut String,
                          pending_phase: &mut Option<CompactString>,
                          pending_annotations: &mut Vec<Value>,
                          pending_msg_id: &mut Option<String>,
                          pending_has_logprobs: &mut bool,
                          output_items: &mut Vec<Value>| {
            if !*text_open {
                return;
            }
            let msg_id = pending_msg_id
                .take()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| ids.synth("msg_", output_items.len()));
            let txt = std::mem::take(pending_text);
            let has_logprobs = std::mem::take(pending_has_logprobs);
            *text_open = false;
            let mut part_obj = Map::new();
            part_obj.insert("type".to_owned(), Value::String("output_text".to_owned()));
            part_obj.insert("text".to_owned(), Value::String(txt));
            part_obj.insert(
                "annotations".to_owned(),
                Value::Array(std::mem::take(pending_annotations)),
            );
            if has_logprobs {
                part_obj.insert("logprobs".to_owned(), Value::Array(Vec::new()));
            }
            let mut msg = json!({
                "type": "message",
                "id": msg_id,
                "role": "assistant",
                "status": "completed",
                "content": [Value::Object(part_obj)]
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
                            &mut pending_msg_id,
                            &mut pending_has_logprobs,
                            &mut output_items,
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
                        &mut pending_msg_id,
                        &mut pending_has_logprobs,
                        &mut output_items,
                    );
                    let rs_id = item_id
                        .filter(|id| !id.trim().is_empty())
                        .or_else(|| response.reasoning_item_ids.get(&idx).cloned())
                        .unwrap_or_else(|| ids.synth("rs_", output_items.len()));
                    let use_preset = !preset_sum.is_empty()
                        && (thought_txt.is_empty()
                            || (preset_sum.len() > 1 && preset_sum.concat() == thought_txt));
                    let summary_arr: Vec<Value> = if use_preset {
                        preset_sum
                            .into_iter()
                            .filter(|s| !s.is_empty())
                            .map(|s| json!({ "type": "summary_text", "text": s }))
                            .collect()
                    } else if !thought_txt.is_empty() {
                        vec![json!({ "type": "summary_text", "text": thought_txt })]
                    } else {
                        Vec::new()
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
                        let block_msg_id = response.item_ids.get(&idx).cloned();
                        let block_has_logprobs = response.text_logprobs_blocks.contains(&idx);
                        if text_open
                            && (pending_phase != norm_phase
                                || (block_msg_id.is_some() && pending_msg_id != block_msg_id))
                        {
                            flush_text(
                                &mut text_open,
                                &mut pending_text,
                                &mut pending_phase,
                                &mut pending_annotations,
                                &mut pending_msg_id,
                                &mut pending_has_logprobs,
                                &mut output_items,
                            );
                        }
                        if !text_open {
                            pending_phase = norm_phase;
                            pending_msg_id = block_msg_id;
                        } else if pending_msg_id.is_none() {
                            pending_msg_id = block_msg_id;
                        }
                        pending_has_logprobs |= block_has_logprobs;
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
                        &mut pending_msg_id,
                        &mut pending_has_logprobs,
                        &mut output_items,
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
                        ids.synth("call_", output_items.len())
                    } else {
                        call_id.clone()
                    };
                    let is_custom = response.custom_tool_blocks.contains(&idx)
                        || custom_tool_names.contains(name.as_str());
                    if is_custom {
                        let ctc_id = response
                            .item_ids
                            .get(&idx)
                            .filter(|s| !s.trim().is_empty())
                            .cloned()
                            .unwrap_or_else(|| ids.synth("ctc_", output_items.len()));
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
                        let fc_id = response
                            .item_ids
                            .get(&idx)
                            .filter(|s| !s.trim().is_empty())
                            .cloned()
                            .unwrap_or_else(|| ids.synth("fc_", output_items.len()));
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
                                &mut pending_msg_id,
                                &mut pending_has_logprobs,
                                &mut output_items,
                            );
                            let ig_id = response
                                .item_ids
                                .get(&idx)
                                .filter(|s| !s.trim().is_empty())
                                .cloned()
                                .unwrap_or_else(|| ids.synth("ig_", output_items.len()));
                            let mut ig_obj = Map::new();
                            ig_obj.insert("id".to_owned(), Value::String(ig_id));
                            ig_obj.insert(
                                "type".to_owned(),
                                Value::String("image_generation_call".to_owned()),
                            );
                            ig_obj
                                .insert("status".to_owned(), Value::String("completed".to_owned()));
                            if let Some(rp) = response.image_revised_prompts.get(&idx) {
                                ig_obj
                                    .insert("revised_prompt".to_owned(), Value::String(rp.clone()));
                            }
                            ig_obj.insert("result".to_owned(), Value::String(trimmed.to_owned()));
                            output_items.push(Value::Object(ig_obj));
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
            &mut pending_msg_id,
            &mut pending_has_logprobs,
            &mut output_items,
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
                    let rs_id = ids.synth("rs_", 0);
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
        if let Some(image) = response.usage.image_tool {
            body_map.insert("tool_usage".into(), json!({"image_gen":image}));
        }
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
        let hash = hex_encode_lower(&sha256(normalized.as_bytes()));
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
    let ids = ResponseIds::default();
    let id = ensure_resp_prefix(&response.message_id, &ids);
    let cmp_id = ids.synth("cmp_", 0);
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
mod tests;
