use serde_json::json;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};

pub(super) fn is_responses_websocket_enabled(routing_raw: &serde_json::Value) -> bool {
    gateway_proto::is_responses_websocket_enabled(routing_raw)
}

pub(super) fn codex_upstream_transport_is_http(routing_raw: &serde_json::Value) -> bool {
    gateway_proto::codex_upstream_transport_is_http(routing_raw)
}

pub(crate) const RESPONSES_WS_QUEUE_LIMIT: usize = 32;
pub(crate) const RESPONSES_WS_REPLAY_MAX_ITEMS: usize = 32;
pub(crate) const RESPONSES_WS_REPLAY_MAX_BYTES: usize = 8 * 1024 * 1024;

const WS_CALLER_SESSION_BODY_KEYS: &[&str] = &[
    "session_id",
    "conversation_id",
    "prompt_cache_key",
    "conversation",
];
const WS_CLIENT_METADATA_SESSION_KEYS: &[&str] =
    &["session_id", "conversation_id", "thread_id", "turn_id"];
const WS_INHERITED_RESPONSE_CONFIG_KEYS: &[&str] = &[
    "instructions",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
];
pub(super) const WS_UPGRADE_SCOPED_SESSION_HEADERS: &[&str] = &[
    "session_id",
    "x-session-id",
    "x-conversation-id",
    "conversation_id",
    "x-codex-window-id",
    "x-codex-turn-state",
    "x-codex-turn-metadata",
    "x-codex-parent-thread-id",
];

pub(crate) fn ws_error_frame_value(
    status: u16,
    err_type: &str,
    code: &str,
    message: impl Into<String>,
    param: Option<&str>,
    details: Option<serde_json::Value>,
    request_id: Option<&str>,
) -> serde_json::Value {
    let mut err = serde_json::Map::new();
    err.insert("type".to_owned(), json!(err_type));
    err.insert("code".to_owned(), json!(code));
    err.insert("message".to_owned(), json!(message.into()));
    if let Some(p) = param.filter(|s| !s.is_empty()) {
        err.insert("param".to_owned(), json!(p));
    }
    if let Some(serde_json::Value::Object(d)) = details {
        if !d.is_empty() {
            err.insert("details".to_owned(), serde_json::Value::Object(d));
        }
    }
    let mut event = serde_json::Map::new();
    event.insert("type".to_owned(), json!("error"));
    event.insert("status".to_owned(), json!(status));
    event.insert("error".to_owned(), serde_json::Value::Object(err));
    if let Some(rid) = request_id.filter(|s| !s.is_empty()) {
        event.insert("request_id".to_owned(), json!(rid));
        event.insert(
            "headers".to_owned(),
            json!({
                "x-request-id": rid,
                "x-gateway-request-id": rid,
            }),
        );
    }
    serde_json::Value::Object(event)
}

pub(crate) fn ws_error_frame(
    status: u16,
    err_type: &str,
    code: &str,
    message: impl Into<String>,
    param: Option<&str>,
    details: Option<serde_json::Value>,
    request_id: Option<&str>,
) -> String {
    ws_error_frame_value(status, err_type, code, message, param, details, request_id).to_string()
}

// The WS upgrade has already committed HTTP headers. Forward only a bounded
// integer Retry-After delay inside the error event for 429/503 responses.
pub(super) fn ws_retry_after(frame: &mut serde_json::Value, seconds: Option<u64>) {
    if !matches!(frame["status"].as_u64(), Some(429 | 503)) {
        return;
    }
    if let Some(delay) = seconds.filter(|s| (1..=605_100).contains(s)) {
        frame["headers"]["retry-after"] = json!(delay.to_string());
    }
}

pub(super) fn ws_rendered_error_frame(
    response: &gateway_proto::wire::RenderedClientResponse,
) -> serde_json::Value {
    let mut frame = ws_http_error_to_frame(response.status.as_u16(), &response.body);
    let values = response.headers.get_all(http::header::RETRY_AFTER);
    let mut values = values.iter();
    if let (Some(raw), None) = (values.next(), values.next()) {
        let seconds = raw
            .to_str()
            .ok()
            .filter(|s| !s.is_empty() && s.len() <= 6 && s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<u64>().ok());
        ws_retry_after(&mut frame, seconds);
    }
    frame
}

pub(crate) fn ws_http_error_to_frame(status: u16, raw_body: &[u8]) -> serde_json::Value {
    let parsed: Option<serde_json::Value> = serde_json::from_slice(raw_body).ok();
    let err = parsed
        .as_ref()
        .and_then(|v| v.get("error").or(Some(v)))
        .and_then(serde_json::Value::as_object);
    if let Some(err_obj) = err {
        let code = err_obj
            .get("code")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty());
        let message = err_obj
            .get("message")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty());
        let err_type = err_obj
            .get("type")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty());
        if code.is_some() || message.is_some() || err_type.is_some() {
            let eff_status = if status >= 400 { status } else { 400 };
            let param = err_obj
                .get("param")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty());
            let details = err_obj.get("details").filter(|v| v.is_object()).cloned();
            return ws_error_frame_value(
                eff_status,
                err_type.unwrap_or("invalid_request_error"),
                code.unwrap_or("invalid_request_error"),
                message.unwrap_or("request failed"),
                param,
                details,
                None,
            );
        }
    }
    let eff_status = if status >= 400 { status } else { 502 };
    ws_error_frame_value(
        eff_status,
        "api_error",
        "upstream_error",
        "Upstream request failed",
        None,
        None,
        None,
    )
}

pub(crate) fn is_ws_protocol_warmup(body: &serde_json::Map<String, serde_json::Value>) -> bool {
    body.get("generate") == Some(&serde_json::Value::Bool(false))
        && body.get("store") != Some(&serde_json::Value::Bool(true))
}

pub(crate) fn decode_ws_response_create_frame(
    frame_bytes: &[u8],
) -> Result<serde_json::Map<String, serde_json::Value>, serde_json::Value> {
    let root: serde_json::Value = serde_json::from_slice(frame_bytes).map_err(|_| {
        ws_error_frame_value(
            400,
            "invalid_request_error",
            "invalid_json",
            "response.create frame must be valid JSON",
            None,
            None,
            None,
        )
    })?;
    let mut outer = match root {
        serde_json::Value::Object(m) => m,
        _ => {
            return Err(ws_error_frame_value(
                400,
                "invalid_request_error",
                "invalid_value",
                "response.create frame must be a JSON object",
                Some("type"),
                None,
                None,
            ));
        }
    };
    if outer.get("type").and_then(serde_json::Value::as_str) != Some("response.create") {
        return Err(ws_error_frame_value(
            400,
            "invalid_request_error",
            "invalid_value",
            "unsupported Responses WebSocket message type",
            Some("type"),
            None,
            None,
        ));
    }
    if let Some(stream_val) = outer.get("stream") {
        if stream_val != &serde_json::Value::Bool(true) {
            return Err(ws_error_frame_value(
                400,
                "invalid_request_error",
                "websocket_stream_false",
                "Responses WebSocket requests require stream=true",
                Some("stream"),
                None,
                None,
            ));
        }
    }

    let outer_generate = outer.get("generate").cloned();
    let outer_store = outer.get("store").cloned();
    let outer_prev_id = outer
        .get("previous_response_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some(inner_val) = outer.remove("response") {
        let mut merged = match inner_val {
            serde_json::Value::Object(m) => m,
            _ => {
                return Err(ws_error_frame_value(
                    400,
                    "invalid_request_error",
                    "invalid_value",
                    "`response.create` inner `response` must be an object",
                    Some("response"),
                    None,
                    None,
                ));
            }
        };
        if let Some(stream_val) = merged.get("stream") {
            if stream_val != &serde_json::Value::Bool(true) {
                return Err(ws_error_frame_value(
                    400,
                    "invalid_request_error",
                    "websocket_stream_false",
                    "Responses WebSocket requests require stream=true",
                    Some("stream"),
                    None,
                    None,
                ));
            }
        }
        if !merged.contains_key("generate") {
            if let Some(g) = outer_generate {
                merged.insert("generate".to_owned(), g);
            }
        }
        if !merged.contains_key("store") {
            if let Some(s) = outer_store {
                merged.insert("store".to_owned(), s);
            }
        }
        if !merged.contains_key("previous_response_id") {
            if let Some(pid) = outer_prev_id {
                merged.insert(
                    "previous_response_id".to_owned(),
                    serde_json::Value::String(pid),
                );
            }
        }
        merged.insert("stream".to_owned(), serde_json::Value::Bool(true));
        return Ok(merged);
    }

    outer.remove("type");
    outer.insert("stream".to_owned(), serde_json::Value::Bool(true));
    Ok(outer)
}

#[derive(serde::Deserialize)]
struct WsInterruptFramePeek<'a> {
    #[serde(default, borrow)]
    previous_response_id: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    response_id: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    mode: Option<std::borrow::Cow<'a, str>>,
}

pub(crate) fn interrupt_target_response_id(frame_bytes: &[u8]) -> Option<String> {
    let peek: WsInterruptFramePeek<'_> = serde_json::from_slice(frame_bytes).ok()?;
    peek.previous_response_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            peek.response_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_owned)
}

pub(crate) fn response_interrupt_accepted_frame(frame_bytes: &[u8]) -> serde_json::Value {
    let mut frame = serde_json::Map::new();
    frame.insert("type".to_owned(), json!("response.interrupt.accepted"));
    if let Ok(peek) = serde_json::from_slice::<WsInterruptFramePeek<'_>>(frame_bytes) {
        let prev = peek
            .previous_response_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let resp = peek
            .response_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(p) = prev {
            frame.insert("previous_response_id".to_owned(), json!(p));
        } else if let Some(r) = resp {
            frame.insert("response_id".to_owned(), json!(r));
        }
        if let Some(m) = peek.mode.as_deref().filter(|s| !s.is_empty()) {
            frame.insert("mode".to_owned(), json!(m));
        }
    }
    serde_json::Value::Object(frame)
}

pub(super) fn ws_frame_body_session_fields(
    body: &serde_json::Map<String, serde_json::Value>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let mut out = serde_json::Map::new();
    for &key in WS_CALLER_SESSION_BODY_KEYS {
        if let Some(s) = body
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.insert(key.to_owned(), json!(s));
        }
    }
    if let Some(meta) = body
        .get("client_metadata")
        .and_then(serde_json::Value::as_object)
    {
        let mut meta_out = serde_json::Map::new();
        for &key in WS_CLIENT_METADATA_SESSION_KEYS {
            if let Some(s) = meta
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                meta_out.insert(key.to_owned(), json!(s));
            }
        }
        if !meta_out.is_empty() {
            out.insert(
                "client_metadata".to_owned(),
                serde_json::Value::Object(meta_out),
            );
        }
    }
    (!out.is_empty()).then_some(out)
}

pub(super) fn ws_frame_body_session_id(
    body: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    for &key in WS_CALLER_SESSION_BODY_KEYS {
        if let Some(s) = body
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
    }
    if let Some(meta) = body
        .get("client_metadata")
        .and_then(serde_json::Value::as_object)
    {
        for &key in WS_CLIENT_METADATA_SESSION_KEYS {
            if let Some(s) = meta
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(s.to_owned());
            }
        }
    }
    None
}

pub(super) fn ws_upgrade_header_session_id(headers: &http::HeaderMap) -> Option<String> {
    for &name in &[
        "session_id",
        "x-session-id",
        "x-conversation-id",
        "conversation_id",
        "x-codex-window-id",
    ] {
        if let Some(s) = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
    }
    None
}

pub(super) fn ws_extract_request_defaults(
    body: &serde_json::Map<String, serde_json::Value>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let mut out = serde_json::Map::new();
    for &key in WS_INHERITED_RESPONSE_CONFIG_KEYS {
        if let Some(v) = body.get(key) {
            out.insert(key.to_owned(), v.clone());
        }
    }
    (!out.is_empty()).then_some(out)
}

// Continuation probes usually inspect a full transcript. Borrow array items
// until replay expansion actually needs to materialize an owned Vec.
pub(crate) fn normalize_ws_responses_input(
    input: Option<&serde_json::Value>,
) -> Cow<'_, [serde_json::Value]> {
    match input {
        Some(serde_json::Value::String(s)) if !s.is_empty() => Cow::Owned(vec![
            json!({ "type": "message", "role": "user", "content": s }),
        ]),
        Some(serde_json::Value::Array(items)) => Cow::Borrowed(items),
        _ => Cow::Borrowed(&[]),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WsReplaySnapshot {
    pub(crate) metadata: gateway_upstream::ResponseMetadata,
    pub(crate) input: serde_json::Value,
    pub(crate) output: Vec<serde_json::Value>,
    pub(crate) session_fields: Option<serde_json::Map<String, serde_json::Value>>,
    pub(crate) request_defaults: Option<serde_json::Map<String, serde_json::Value>>,
    pub(crate) ws_chain_session_id: Option<String>,
    pub(crate) is_warmup: bool,
    bytes: usize,
}

pub(crate) fn expand_ws_previous_response(
    body: &mut serde_json::Map<String, serde_json::Value>,
    snapshot: &WsReplaySnapshot,
    inherit_instructions: bool,
) {
    body.remove("previous_response_id");
    if ws_frame_body_session_id(body).is_none() {
        if let Some(ref sf) = snapshot.session_fields {
            for &key in WS_CALLER_SESSION_BODY_KEYS {
                if !body.contains_key(key) {
                    if let Some(v) = sf.get(key) {
                        body.insert(key.to_owned(), v.clone());
                    }
                }
            }
            if ws_frame_body_session_id(body).is_none() {
                if let Some(snap_meta) = sf
                    .get("client_metadata")
                    .and_then(serde_json::Value::as_object)
                {
                    let mut merged_meta = snap_meta.clone();
                    if let Some(existing) = body
                        .get("client_metadata")
                        .and_then(serde_json::Value::as_object)
                    {
                        for (k, v) in existing {
                            merged_meta.insert(k.clone(), v.clone());
                        }
                    }
                    body.insert(
                        "client_metadata".to_owned(),
                        serde_json::Value::Object(merged_meta),
                    );
                }
            }
        }
    }
    if let Some(ref defaults) = snapshot.request_defaults {
        for &key in WS_INHERITED_RESPONSE_CONFIG_KEYS {
            if key == "instructions" && !inherit_instructions {
                continue;
            }
            if !body.contains_key(key) {
                if let Some(v) = defaults.get(key) {
                    body.insert(key.to_owned(), v.clone());
                }
            }
        }
    }
    let mut expanded = normalize_ws_responses_input(Some(&snapshot.input)).into_owned();
    expanded.extend(snapshot.output.iter().cloned());
    match body.remove("input") {
        Some(serde_json::Value::Array(items)) => expanded.extend(items),
        value => expanded.extend(normalize_ws_responses_input(value.as_ref()).into_owned()),
    }
    body.insert("input".to_owned(), serde_json::Value::Array(expanded));
}

fn estimate_ws_json_bytes(val: &serde_json::Value) -> usize {
    match val {
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => 8,
        serde_json::Value::String(s) => s.len().saturating_add(2),
        serde_json::Value::Array(items) => items
            .iter()
            .map(estimate_ws_json_bytes)
            .fold(2usize, usize::saturating_add),
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                k.len()
                    .saturating_add(4)
                    .saturating_add(estimate_ws_json_bytes(v))
            })
            .fold(2usize, usize::saturating_add),
    }
}

fn estimate_ws_map_bytes(map: Option<&serde_json::Map<String, serde_json::Value>>) -> usize {
    map.map(|m| {
        m.iter()
            .map(|(k, v)| {
                k.len()
                    .saturating_add(4)
                    .saturating_add(estimate_ws_json_bytes(v))
            })
            .fold(2usize, usize::saturating_add)
    })
    .unwrap_or(0)
}

fn ws_input_contains_prior_assistant_turn(items: &[serde_json::Value]) -> bool {
    items.iter().any(|item| {
        if item
            .get("role")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|r| r.eq_ignore_ascii_case("assistant"))
        {
            return true;
        }
        matches!(
            item.get("type").and_then(serde_json::Value::as_str),
            Some(
                "function_call"
                    | "custom_tool_call"
                    | "tool_search_call"
                    | "reasoning"
                    | "compaction"
                    | "compaction_summary"
            )
        )
    })
}

/// Per-frame Codex window, independent of the handshake and the sticky session id.
#[derive(Clone, Copy)]
pub(super) struct CodexWindow {
    thread: uuid::Uuid,
    number: u64,
}

impl CodexWindow {
    pub(super) fn from_frame(body: &serde_json::Map<String, serde_json::Value>) -> Option<Self> {
        let meta = body.get("client_metadata")?;
        let (thread, number) = meta.get("x-codex-window-id")?.as_str()?.rsplit_once(':')?;
        if meta.get("thread_id")?.as_str()? != thread || !number.bytes().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        Some(Self {
            thread: thread.parse().ok()?,
            number: number.parse().ok()?,
        })
    }
}

pub(crate) struct WsConnectionReplay {
    max_items: usize,
    max_bytes: usize,
    items: HashMap<String, WsReplaySnapshot>,
    order: VecDeque<String>,
    latest_global: Option<(String, gateway_upstream::ResponseMetadata)>,
    pub(super) last_codex_window: Option<CodexWindow>,
    total_bytes: usize,
}

impl WsConnectionReplay {
    pub(crate) fn new(max_items: usize, max_bytes: usize) -> Self {
        Self {
            max_items,
            max_bytes,
            items: HashMap::new(),
            order: VecDeque::new(),
            latest_global: None,
            last_codex_window: None,
            total_bytes: 0,
        }
    }

    fn forget(&mut self, id: &str) {
        if let Some(prev) = self.items.remove(id) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
            if let Some(pos) = self.order.iter().position(|x| x == id) {
                self.order.remove(pos);
            }
        }
    }

    fn evict(&mut self) {
        // Keep at least the latest snapshot so a single large turn cannot evict itself and
        // immediately break the next `previous_response_id` turn on the same connection.
        while self.order.len() > 1
            && (self.order.len() > self.max_items || self.total_bytes > self.max_bytes)
        {
            if let Some(oldest) = self.order.pop_front() {
                if let Some(prev) = self.items.remove(&oldest) {
                    self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "WS replay snapshot records turn id, input, output, session fields, defaults, chain id, and warmup flag"
    )]
    pub(crate) fn remember(
        &mut self,
        id: impl Into<String>,
        input: serde_json::Value,
        output: Vec<serde_json::Value>,
        session_fields: Option<serde_json::Map<String, serde_json::Value>>,
        request_defaults: Option<serde_json::Map<String, serde_json::Value>>,
        ws_chain_session_id: Option<String>,
        is_warmup: bool,
        metadata: gateway_upstream::ResponseMetadata,
    ) {
        let id = id.into();
        if id.is_empty() {
            return;
        }
        self.forget(&id);
        let entry_bytes = id
            .len()
            .saturating_add(estimate_ws_json_bytes(&input))
            .saturating_add(
                output
                    .iter()
                    .map(estimate_ws_json_bytes)
                    .fold(2usize, usize::saturating_add),
            )
            .saturating_add(estimate_ws_map_bytes(session_fields.as_ref()))
            .saturating_add(estimate_ws_map_bytes(request_defaults.as_ref()))
            .saturating_add(ws_chain_session_id.as_ref().map_or(0, String::len))
            .saturating_add(64);
        let snap = WsReplaySnapshot {
            metadata,
            input,
            output,
            session_fields,
            request_defaults,
            ws_chain_session_id,
            is_warmup,
            bytes: entry_bytes,
        };
        self.items.insert(id.clone(), snap);
        self.order.push_back(id);
        self.latest_global = None;
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
        self.evict();
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        self.items.contains_key(id)
    }

    pub(crate) fn resolve_explicit(
        &self,
        previous_id: &str,
    ) -> Result<&WsReplaySnapshot, serde_json::Value> {
        self.items
            .get(previous_id)
            .ok_or_else(ws_previous_not_found)
    }

    pub(super) fn remember_global(
        &mut self,
        id: String,
        metadata: gateway_upstream::ResponseMetadata,
    ) {
        self.forget(&id);
        self.latest_global = Some((id, metadata));
    }

    /// Codex may summarize on a separate socket, then send an ordinary developer/user
    /// history on this one. A window change alone must not drop tool results or deltas.
    pub(super) fn is_codex_replacement(
        &self,
        body: &serde_json::Map<String, serde_json::Value>,
    ) -> bool {
        let Some(previous) = self.last_codex_window else {
            return false;
        };
        let Some(current) = CodexWindow::from_frame(body) else {
            return false;
        };
        if current.thread != previous.thread || current.number <= previous.number {
            return false;
        }
        let Some(items) = body.get("input").and_then(serde_json::Value::as_array) else {
            return false;
        };
        let mut developer = false;
        let mut user = false;
        for item in items {
            match (item["type"].as_str(), item["role"].as_str()) {
                (Some("additional_tools"), Some("developer")) => {}
                (Some("message"), Some("developer")) => developer = true,
                (Some("message"), Some("user")) => user = true,
                _ => return false,
            }
        }
        developer && user
    }

    pub(super) fn implicit_global(
        &self,
        body: &serde_json::Map<String, serde_json::Value>,
        is_warmup: bool,
    ) -> Option<(&str, &gateway_upstream::ResponseMetadata)> {
        let (id, metadata) = self.latest_global.as_ref()?;
        if is_warmup
            || body.contains_key("previous_response_id")
            || ws_input_contains_prior_assistant_turn(&normalize_ws_responses_input(
                body.get("input"),
            ))
        {
            return None;
        }
        Some((id, metadata))
    }

    pub(crate) fn latest(&self) -> Option<&WsReplaySnapshot> {
        if self.latest_global.is_some() {
            return None;
        }
        self.items.get(self.order.back()?)
    }

    /// Expands `body` using either explicit `previous_response_id` (400 if unknown on this
    /// connection) or implicit connection-level chaining when omitted and `body.input` does not
    /// already contain the prior history prefix.
    pub(crate) fn apply_to_turn(
        &self,
        body: &mut serde_json::Map<String, serde_json::Value>,
        is_warmup: bool,
        authorize: impl FnOnce(&gateway_upstream::ResponseMetadata) -> Result<(), serde_json::Value>,
    ) -> Result<Option<String>, serde_json::Value> {
        let explicit_prev_key = body.contains_key("previous_response_id");
        let explicit_prev_id = body
            .get("previous_response_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(prev_id) = explicit_prev_id {
            let snap = self.resolve_explicit(&prev_id)?;
            authorize(&snap.metadata)?;
            let chain_sid = snap.ws_chain_session_id.clone();
            expand_ws_previous_response(body, snap, snap.is_warmup);
            return Ok(chain_sid);
        }
        if !explicit_prev_key && !is_warmup {
            if let Some(last_snap) = self.latest() {
                let incoming_input = normalize_ws_responses_input(body.get("input"));
                // Codex resends a replacement history after remote compaction. Prepending
                // the prior snapshot would replay compaction_trigger and duplicate the summary.
                if last_snap.output.iter().any(|item| {
                    matches!(
                        item.get("type").and_then(serde_json::Value::as_str),
                        Some("compaction" | "compaction_summary")
                    )
                }) && incoming_input.iter().any(|item| {
                    matches!(
                        item.get("type").and_then(serde_json::Value::as_str),
                        Some("compaction" | "compaction_summary")
                    )
                }) {
                    return Ok(last_snap.ws_chain_session_id.clone());
                }
                let prev_input = normalize_ws_responses_input(Some(&last_snap.input));
                let already_full = (!prev_input.is_empty()
                    && incoming_input.len()
                        >= prev_input.len().saturating_add(last_snap.output.len())
                    && incoming_input.starts_with(&prev_input))
                    || ws_input_contains_prior_assistant_turn(&incoming_input);
                if !already_full {
                    authorize(&last_snap.metadata)?;
                    let chain_sid = last_snap.ws_chain_session_id.clone();
                    // Keep the authorized owner and chain id, but not the old window.
                    if !self.is_codex_replacement(body) {
                        expand_ws_previous_response(body, last_snap, true);
                    }
                    return Ok(chain_sid);
                }
            }
        }
        Ok(None)
    }
}

pub(super) fn ws_previous_not_found() -> serde_json::Value {
    ws_error_frame_value(
        400,
        "invalid_request_error",
        "previous_response_not_found",
        "Cannot resume previous_response_id; resend the full input history without it",
        None,
        None,
        None,
    )
}

#[derive(Default)]
pub(super) struct WsTurnObserver {
    pub(super) response_id: Option<String>,
    done_items_by_index: BTreeMap<usize, serde_json::Value>,
    done_items_unindexed: Vec<serde_json::Value>,
    terminal_output: Option<Vec<serde_json::Value>>,
    fallback_output: Option<Vec<serde_json::Value>>,
    observed_usage: Option<serde_json::Value>,
    pub(super) terminal: Option<&'static str>,
    incomplete_reason: Option<String>,
}

impl WsTurnObserver {
    pub(super) fn observe_frame_str(&mut self, frame: &str) {
        // Fast path: skip high-frequency text/reasoning delta frames without full DOM parse.
        if !frame.contains("response.created")
            && !frame.contains("response.completed")
            && !frame.contains("response.incomplete")
            && !frame.contains("response.failed")
            && !frame.contains("response.output_item.done")
            && !frame.contains("\"usage\"")
            && !frame.contains("\"type\":\"error\"")
            && !frame.contains("\"type\": \"error\"")
        {
            return;
        }
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(frame) else {
            return;
        };
        let Some(obj) = parsed.as_object() else {
            return;
        };
        let ty = obj
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if let Some(id) = obj
            .get("response")
            .and_then(|r| r.get("id"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.response_id = Some(id.to_owned());
        }
        if let Some(usage) = obj
            .get("response")
            .and_then(|r| r.get("usage"))
            .or_else(|| obj.get("usage"))
            .filter(|u| u.is_object())
        {
            self.observed_usage = Some(usage.clone());
        }
        if ty == "response.output_item.done" {
            if let Some(item) = obj.get("item").filter(|v| v.is_object()) {
                if let Some(idx) = obj.get("output_index").and_then(serde_json::Value::as_u64) {
                    self.done_items_by_index.insert(idx as usize, item.clone());
                } else {
                    self.done_items_unindexed.push(item.clone());
                }
            }
        }
        if let Some(out) = obj
            .get("response")
            .and_then(|r| r.get("output"))
            .and_then(serde_json::Value::as_array)
        {
            if matches!(
                ty,
                "response.completed" | "response.incomplete" | "response.failed"
            ) {
                self.terminal_output = Some(out.clone());
            } else if !matches!(ty, "response.created" | "response.in_progress") && !out.is_empty()
            {
                self.fallback_output = Some(out.clone());
            }
        }
        match ty {
            "response.completed" => self.terminal = Some("completed"),
            "response.failed" => self.terminal = Some("failed"),
            "response.incomplete" => {
                self.terminal = Some("incomplete");
                self.incomplete_reason = obj
                    .get("response")
                    .and_then(|r| r.get("incomplete_details"))
                    .and_then(|d| d.get("reason"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
            }
            "error" => self.terminal = Some("error"),
            _ => {}
        }
    }

    pub(super) fn resolved_output(&self) -> Vec<serde_json::Value> {
        let mut streamed: Vec<serde_json::Value> =
            self.done_items_by_index.values().cloned().collect();
        streamed.extend(self.done_items_unindexed.iter().cloned());
        if let Some(ref term) = self.terminal_output {
            if term.len() >= streamed.len() && !term.is_empty() {
                return term.clone();
            }
        }
        if !streamed.is_empty() {
            return streamed;
        }
        if let Some(ref fb) = self.fallback_output {
            if !fb.is_empty() {
                return fb.clone();
            }
        }
        Vec::new()
    }

    pub(super) fn interrupt(&mut self) -> Option<String> {
        if self.terminal.is_some() {
            return None;
        }
        let id = self
            .response_id
            .get_or_insert_with(|| format!("resp_{}", uuid::Uuid::new_v4().simple()))
            .clone();
        self.terminal = Some("incomplete");
        self.incomplete_reason = Some("interrupted".to_owned());
        let mut response = json!({
            "object": "response",
            "id": id,
            "status": "incomplete",
            "incomplete_details": {"reason": "interrupted"},
            "output": self.resolved_output()
        });
        if let Some(usage) = &self.observed_usage {
            response["usage"] = usage.clone();
        }
        Some(
            json!({
                "type": "response.incomplete",
                "response": response
            })
            .to_string(),
        )
    }

    pub(super) fn should_remember(&self) -> bool {
        self.terminal == Some("completed")
            || (self.terminal == Some("incomplete")
                && self.incomplete_reason.as_deref() == Some("interrupted"))
    }
}

#[derive(serde::Deserialize)]
struct WsControlFramePeek<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
}

/// Inspect only the top-level `"type"` field of an incoming Responses WS frame without
/// materializing a `serde_json::Value` DOM for large request bodies.
pub(crate) fn peek_ws_control_frame_kind(frame_bytes: &[u8]) -> Option<String> {
    let peek: WsControlFramePeek<'_> = serde_json::from_slice(frame_bytes).ok()?;
    match peek.kind.as_deref() {
        Some(k @ ("ping" | "response.interrupt" | "response.cancel" | "interrupt")) => {
            Some(k.to_owned())
        }
        _ => None,
    }
}
