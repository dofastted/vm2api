//! `CodexUdsClient` — Persistent HTTP/1.1 Unix Domain Socket (and optional HTTP mock bridge)
//! client for `kin-codex-kernel` (`/internal/v1/codex/responses`, `/files`, `/realtime/calls`).

use crate::api_direct::{ApiDirectBodyStream, ApiDirectClient, UpstreamTlsMode};
use crate::cluster_direct::{
    ClusterDirectDialer, DirectSlotDialOutcome, GATE_DIAL_TIMEOUT_MS, GateDialError, GateSocketKind,
};
use crate::crag_uds::{HEADER_INTERNAL_TOKEN, HEADER_KIN_INTERNAL_TOKEN};
use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use bytes::Bytes;
use compact_str::CompactString;
use dashmap::DashMap;
use gateway_platform::codex_oauth::{
    CODEX_KERNEL_RESPONSES_PACKED_PATH, CODEX_KERNEL_RESPONSES_PATH, CodexKernelAccount,
    CodexKernelEnvelope,
};
use gateway_store::{ApiEndpointRecord, FleetSnapshotStore, VmRuntimeRecord};
use http::header::{
    CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, LOCATION, SEC_WEBSOCKET_KEY,
    SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION, UPGRADE,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use scheduler_proto::NodeKey;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::UnixStream;

pub struct CodexUpstreamResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: CodexBodyStream,
}

pub enum CodexBodyStream {
    Uds {
        incoming: Incoming,
        idle_timeout: Duration,
        finished: bool,
    },
    Http(ApiDirectBodyStream),
    Channel(tokio::sync::mpsc::Receiver<Result<Bytes, UpstreamStreamError>>),
    Buffered(Option<Bytes>),
}

impl CodexBodyStream {
    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, UpstreamStreamError>> {
        match self {
            Self::Http(s) => s.next_chunk().await,
            Self::Channel(rx) => rx.recv().await,
            Self::Buffered(slot) => slot.take().filter(|b| !b.is_empty()).map(Ok),
            Self::Uds {
                incoming,
                idle_timeout,
                finished,
            } => {
                if *finished {
                    return None;
                }
                loop {
                    let fut = incoming.frame();
                    let next = if idle_timeout.is_zero() {
                        fut.await
                    } else {
                        match tokio::time::timeout(*idle_timeout, fut).await {
                            Ok(v) => v,
                            Err(_) => {
                                *finished = true;
                                return Some(Err(UpstreamStreamError::new(
                                    UpstreamTransportKind::IdleTimeout,
                                    format!(
                                        "codex-kernel UDS stream idle timeout after {}ms",
                                        idle_timeout.as_millis()
                                    ),
                                )));
                            }
                        }
                    };
                    match next {
                        Some(Ok(frame)) => {
                            if let Ok(data) = frame.into_data() {
                                if !data.is_empty() {
                                    return Some(Ok(data));
                                }
                            }
                        }
                        Some(Err(err)) => {
                            *finished = true;
                            return Some(Err(UpstreamStreamError::new(
                                UpstreamTransportKind::StreamReset,
                                format!("codex-kernel UDS frame error: {err}"),
                            )));
                        }
                        None => {
                            *finished = true;
                            return None;
                        }
                    }
                }
            }
        }
    }

    pub async fn collect_bounded(
        &mut self,
        max_bytes: usize,
    ) -> Result<Bytes, UpstreamStreamError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.next_chunk().await {
            let bytes = chunk?;
            let rem = max_bytes.saturating_sub(out.len());
            if rem == 0 {
                break;
            }
            let take = bytes.len().min(rem);
            out.extend_from_slice(&bytes[..take]);
            if out.len() >= max_bytes {
                break;
            }
        }
        Ok(Bytes::from(out))
    }
}

const SHARED_ACCOUNT_GEN_TTL: Duration = Duration::from_secs(30);
const KERNEL_CAPABILITY_TTL: Duration = Duration::from_secs(30);
const MAX_ACCOUNT_LIST_BYTES: usize = 4 * 1024 * 1024;
const MAX_DESCRIBE_BODY_BYTES: usize = 256 * 1024;
const MAX_MISMATCH_BODY_BYTES: usize = 64 * 1024;

pub const CODEX_CAP_FILES_UPLOAD: &str = "files_upload";
pub const CODEX_CAP_REALTIME_CALLS: &str = "realtime_calls";
pub const CODEX_KERNEL_FILES_PATH: &str = "/internal/v1/codex/files";
pub const CODEX_KERNEL_REALTIME_CALLS_PATH: &str = "/internal/v1/codex/realtime/calls";
pub const CODEX_KERNEL_INTERRUPT_PATH: &str = "/internal/v1/interrupt";
pub const CODEX_KERNEL_CANCEL_PATH: &str = "/internal/v1/cancel";
pub const HEADER_KIN_REALTIME_CALL_ID: &str = "x-kin-realtime-call-id";

/// Outcome of a graceful turn interrupt (`POST /internal/v1/interrupt`) sent to `kin-codex-kernel`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodexInterruptOutcome {
    /// Kernel accepted and forwarded `response.interrupt` upstream (`204 No Content`).
    Accepted,
    /// Turn was not interruptible, mismatched, or already finished (`409 Conflict`).
    Conflict,
    /// Legacy kernel does not expose `/internal/v1/interrupt` (`404`/`405`/`501`).
    Unsupported,
    /// Transport error, timeout, or unexpected HTTP status.
    Failed,
}

/// Structured error returned by Codex kernel feature endpoints (`/files`, `/realtime/*`)
/// so callers map capability gaps cleanly to 501 and unreachable kernels to 503.
#[derive(Debug, thiserror::Error)]
pub enum CodexKernelFeatureError {
    #[error("codex kernel does not advertise capability '{capability}': {detail}")]
    UnsupportedCapability {
        capability: &'static str,
        detail: String,
    },
    #[error("codex kernel unavailable: {detail}")]
    KernelUnavailable { detail: String },
    #[error("invalid codex kernel request: {0}")]
    InvalidRequest(String),
    #[error("{0}")]
    Transport(#[from] GatewayError),
}

/// Validates a Codex account reference before interpolating it into `/internal/v1/accounts/{ref}/...`.
pub fn is_valid_codex_account_ref(account_ref: &str) -> bool {
    !account_ref.is_empty()
        && account_ref.len() <= 64
        && account_ref != "reconcile"
        && !account_ref.contains("..")
        && account_ref
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Validates a Realtime `call_id` (matching `kin-codex-kernel` `valid_call_id`).
pub fn is_valid_realtime_call_id(call_id: &str) -> bool {
    !call_id.is_empty()
        && call_id.len() <= 128
        && call_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn is_realtime_call_id_segment(segment: &str) -> bool {
    if segment.starts_with("rtc_")
        && segment.len() > "rtc_".len()
        && is_valid_realtime_call_id(segment)
    {
        return true;
    }
    segment.len() == 36
        && segment.char_indices().all(|(index, ch)| match index {
            8 | 13 | 18 | 23 => ch == '-',
            _ => ch.is_ascii_hexdigit(),
        })
}

/// Parses `call_id` (`rtc_*` or UUID) from a Realtime `Location` header.
pub fn parse_realtime_call_id_from_location(location: &str) -> Option<String> {
    location
        .trim()
        .split(['?', '#'])
        .next()?
        .rsplit('/')
        .find(|segment| is_realtime_call_id_segment(segment))
        .map(str::to_owned)
}

/// Normalizes an OpenAI / Codex file ID by trimming whitespace and stripping `sediment://`.
pub fn normalize_codex_file_id(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let id = trimmed
        .strip_prefix("sediment://")
        .unwrap_or(trimmed)
        .trim();
    if id.is_empty() || id.len() > 256 {
        return None;
    }
    Some(id)
}

/// Extracts all OpenAI/Codex `file_id` references from an inbound Responses or Chat JSON payload
/// (`input_audio`, `input_image`, `input_file`, `file`, `function_call_output`, and `sediment://` URIs).
pub fn extract_referenced_file_ids(body: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push_id = |raw: &str| {
        if let Some(id) = normalize_codex_file_id(raw) {
            if seen.insert(id.to_owned()) {
                out.push(id.to_owned());
            }
        }
    };

    fn walk_content_part(part: &serde_json::Value, push_id: &mut impl FnMut(&str)) {
        let Some(obj) = part.as_object() else {
            return;
        };
        let ty = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        // Direct `file_id` on `input_audio`, `input_image`, `input_file`, `file`, etc.
        if let Some(fid) = obj.get("file_id").and_then(|v| v.as_str()) {
            push_id(fid);
        }
        // Nested Chat `{"type":"file","file":{"file_id":"..."}}` or `input_audio: {"file_id":"..."}`
        for nested_key in ["file", "input_audio", "input_image", "input_file"] {
            if let Some(nested) = obj.get(nested_key).and_then(|v| v.as_object()) {
                if let Some(fid) = nested.get("file_id").and_then(|v| v.as_str()) {
                    push_id(fid);
                }
                for url_key in ["url", "audio_url", "image_url", "file_url"] {
                    if let Some(u) = nested.get(url_key).and_then(|v| v.as_str()) {
                        if let Some(rest) = u.trim().strip_prefix("sediment://") {
                            push_id(rest);
                        }
                    }
                }
            }
        }
        // `sediment://file_...` URIs on `audio_url`, `image_url`, `file_url`, `video_url`
        for url_key in ["audio_url", "image_url", "file_url", "video_url"] {
            if let Some(u) = obj.get(url_key).and_then(|v| v.as_str()) {
                if let Some(rest) = u.trim().strip_prefix("sediment://") {
                    push_id(rest);
                }
            } else if let Some(u) = obj
                .get(url_key)
                .and_then(|v| v.get("url"))
                .and_then(|v| v.as_str())
            {
                if let Some(rest) = u.trim().strip_prefix("sediment://") {
                    push_id(rest);
                }
            }
        }
        // Recursive message content / function_call_output array
        if let Some(content) = obj.get("content").and_then(|v| v.as_array()) {
            for item in content {
                walk_content_part(item, push_id);
            }
        }
        if matches!(ty, "function_call_output" | "custom_tool_call_output") {
            if let Some(arr) = obj.get("output").and_then(|v| v.as_array()) {
                for item in arr {
                    walk_content_part(item, push_id);
                }
            }
        }
    }

    if let Some(input) = body.get("input").and_then(|v| v.as_array()) {
        for item in input {
            walk_content_part(item, &mut push_id);
        }
    }
    if let Some(messages) = body.get("messages").and_then(|v| v.as_array()) {
        for msg in messages {
            walk_content_part(msg, &mut push_id);
        }
    }
    out
}

/// Ownership record for a Codex uploaded `file_id`, enforcing same-tenant access and
/// same-account scheduling stickiness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexFileOwnership {
    pub api_key_id: CompactString,
    pub node_key: NodeKey,
    pub node_id: CompactString,
    pub account_ref: CompactString,
    pub env_generation: u64,
    pub binding_generation: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexFileLookupResult {
    NotTracked,
    Owned(CodexFileOwnership),
    ForbiddenOwner,
}

#[derive(Clone, Debug)]
struct StoredFileOwnership {
    record: CodexFileOwnership,
    expires_at: Instant,
}

const DEFAULT_FILE_OWNERSHIP_TTL: Duration = Duration::from_secs(24 * 3600);
const DEFAULT_FILE_OWNERSHIP_MAX_ENTRIES: usize = 16_384;

/// Bounded TTL in-memory registry mapping `file_id -> (api_key_id, node_key/account_ref)`.
#[derive(Debug)]
pub struct CodexFileOwnershipRegistry {
    ttl: Duration,
    max_entries: usize,
    entries: Mutex<HashMap<String, StoredFileOwnership>>,
}

impl Default for CodexFileOwnershipRegistry {
    fn default() -> Self {
        Self::new(
            DEFAULT_FILE_OWNERSHIP_TTL,
            DEFAULT_FILE_OWNERSHIP_MAX_ENTRIES,
        )
    }
}

impl CodexFileOwnershipRegistry {
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries: max_entries.max(1),
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn record(&self, file_id: &str, record: CodexFileOwnership) {
        let Some(norm_id) = normalize_codex_file_id(file_id) else {
            return;
        };
        let now = Instant::now();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.expires_at > now);
        if map.len() >= self.max_entries && !map.contains_key(norm_id) {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, v)| v.expires_at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert(
            norm_id.to_owned(),
            StoredFileOwnership {
                record,
                expires_at: now + self.ttl,
            },
        );
    }

    pub fn lookup_checked(&self, file_id: &str, caller_api_key_id: &str) -> CodexFileLookupResult {
        let Some(norm_id) = normalize_codex_file_id(file_id) else {
            return CodexFileLookupResult::NotTracked;
        };
        let now = Instant::now();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get(norm_id) else {
            return CodexFileLookupResult::NotTracked;
        };
        if entry.expires_at <= now {
            map.remove(norm_id);
            return CodexFileLookupResult::NotTracked;
        }
        if entry.record.api_key_id.as_str() != caller_api_key_id {
            return CodexFileLookupResult::ForbiddenOwner;
        }
        CodexFileLookupResult::Owned(entry.record.clone())
    }

    pub fn len(&self) -> usize {
        let now = Instant::now();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.expires_at > now);
        map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Ownership and routing binding for an active Codex Realtime `call_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexRealtimeCallBinding {
    pub api_key_id: CompactString,
    pub node_key: NodeKey,
    pub node_id: CompactString,
    pub account_ref: CompactString,
    pub env_generation: u64,
    pub binding_generation: Option<u64>,
    pub registration_seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexRealtimeLookupResult {
    NotFound,
    Owned(CodexRealtimeCallBinding),
    ForbiddenOwner,
}

#[derive(Clone, Debug)]
struct StoredRealtimeCall {
    binding: CodexRealtimeCallBinding,
    expires_at: Instant,
}

/// Matches `kin-codex-kernel` `CALL_TTL` (1 hour).
pub const DEFAULT_REALTIME_CALL_TTL: Duration = Duration::from_secs(3600);
const DEFAULT_REALTIME_CALL_MAX_ENTRIES: usize = 4_096;

/// Bounded 1-hour TTL in-memory registry mapping
/// `call_id -> (api_key_id, node_id/account_ref, env_generation, binding_generation)`.
#[derive(Debug)]
pub struct CodexRealtimeCallRegistry {
    ttl: Duration,
    max_entries: usize,
    seq: AtomicU64,
    entries: Mutex<HashMap<String, StoredRealtimeCall>>,
}

impl Default for CodexRealtimeCallRegistry {
    fn default() -> Self {
        Self::new(DEFAULT_REALTIME_CALL_TTL, DEFAULT_REALTIME_CALL_MAX_ENTRIES)
    }
}

impl CodexRealtimeCallRegistry {
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries: max_entries.max(1),
            seq: AtomicU64::new(1),
            entries: Mutex::new(HashMap::new()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &self,
        call_id: &str,
        api_key_id: CompactString,
        node_key: NodeKey,
        node_id: CompactString,
        account_ref: CompactString,
        env_generation: u64,
        binding_generation: Option<u64>,
    ) -> Option<u64> {
        if !is_valid_realtime_call_id(call_id) {
            return None;
        }
        let now = Instant::now();
        let registration_seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.expires_at > now);
        if map.len() >= self.max_entries && !map.contains_key(call_id) {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, v)| v.expires_at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert(
            call_id.to_owned(),
            StoredRealtimeCall {
                binding: CodexRealtimeCallBinding {
                    api_key_id,
                    node_key,
                    node_id,
                    account_ref,
                    env_generation,
                    binding_generation,
                    registration_seq,
                },
                expires_at: now + self.ttl,
            },
        );
        Some(registration_seq)
    }

    pub fn lookup_checked(
        &self,
        call_id: &str,
        caller_api_key_id: &str,
    ) -> CodexRealtimeLookupResult {
        if !is_valid_realtime_call_id(call_id) {
            return CodexRealtimeLookupResult::NotFound;
        }
        let now = Instant::now();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get(call_id) else {
            return CodexRealtimeLookupResult::NotFound;
        };
        if entry.expires_at <= now {
            map.remove(call_id);
            return CodexRealtimeLookupResult::NotFound;
        }
        if entry.binding.api_key_id.as_str() != caller_api_key_id {
            return CodexRealtimeLookupResult::ForbiddenOwner;
        }
        CodexRealtimeLookupResult::Owned(entry.binding.clone())
    }

    /// Removes the call entry only if its `registration_seq` matches, preventing a stale
    /// hangup or sideband 404/410 from clearing a newly registered call with the same ID.
    pub fn remove_if_seq(&self, call_id: &str, expected_seq: u64) -> bool {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(call_id)
            .is_some_and(|e| e.binding.registration_seq == expected_seq)
        {
            map.remove(call_id);
            return true;
        }
        false
    }

    /// Refreshes the TTL for an active call when a sideband disconnects cleanly (reconnection support).
    pub fn touch_if_seq(&self, call_id: &str, expected_seq: u64) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(call_id) {
            if entry.binding.registration_seq == expected_seq {
                entry.expires_at = Instant::now() + self.ttl;
            }
        }
    }

    pub fn len(&self) -> usize {
        let now = Instant::now();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.expires_at > now);
        map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Sideband WebSocket style forwarded to `kin-codex-kernel`
/// (`GET /internal/v1/codex/realtime/calls/{call_id}/sideband?style=...`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CodexSidebandStyle {
    #[default]
    RealtimeQuery,
    RealtimeCalls,
    Live,
}

impl CodexSidebandStyle {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "" | "realtime_query" | "realtime" => Some(Self::RealtimeQuery),
            "realtime_calls" | "calls" => Some(Self::RealtimeCalls),
            "live" => Some(Self::Live),
            _ => None,
        }
    }

    pub fn as_query_str(self) -> &'static str {
        match self {
            Self::RealtimeQuery => "realtime_query",
            Self::RealtimeCalls => "realtime_calls",
            Self::Live => "live",
        }
    }
}

/// Payload format for [`CodexUdsClient::dispatch_file_upload`].
#[derive(Clone, Debug)]
pub enum CodexFileUploadPayload {
    Raw {
        bytes: Bytes,
        content_type: Option<String>,
        file_name: String,
        use_case: Option<String>,
    },
    Json(serde_json::Value),
}

#[derive(Clone, Debug)]
pub struct CodexFileUploadRequest {
    pub account_ref: String,
    pub env_generation: Option<u64>,
    pub binding_generation: Option<u64>,
    pub request_id: Option<String>,
    pub payload: CodexFileUploadPayload,
}

pub struct CodexFileUploadOutcome {
    pub response: CodexUpstreamResponse,
    pub env_generation: u64,
    pub binding_generation: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct CodexRealtimeCreateRequest {
    pub account_ref: String,
    pub env_generation: Option<u64>,
    pub binding_generation: Option<u64>,
    pub request_id: Option<String>,
    pub query: Option<String>,
    pub content_type: String,
    pub body: Bytes,
    pub extra_headers: HeaderMap,
}

pub struct CodexRealtimeCreateOutcome {
    pub response: CodexUpstreamResponse,
    pub call_id: Option<String>,
    pub env_generation: u64,
    pub binding_generation: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct CodexRealtimeSidebandRequest {
    pub call_id: String,
    pub style: CodexSidebandStyle,
    pub account_ref: Option<String>,
    pub env_generation: Option<u64>,
    pub binding_generation: Option<u64>,
    pub request_id: Option<String>,
    pub sec_websocket_key: String,
    pub sec_websocket_protocol: Option<String>,
    pub extra_headers: HeaderMap,
}

pub enum CodexRealtimeSidebandOutcome {
    Upgraded {
        headers: HeaderMap,
        on_upgrade: OnUpgrade,
    },
    Rejected(CodexUpstreamResponse),
}

#[derive(Clone, Debug)]
pub struct CodexRealtimeHangupRequest {
    pub call_id: String,
    pub account_ref: Option<String>,
    pub env_generation: Option<u64>,
    pub binding_generation: Option<u64>,
    pub request_id: Option<String>,
    pub content_type: Option<String>,
    pub body: Bytes,
}

struct ResolvedCodexTarget {
    socket_path: PathBuf,
    token: Option<Arc<str>>,
    is_shared: bool,
}

pub fn is_codex_per_slot_mode() -> bool {
    std::env::var("KIN_CODEX_KERNEL_MODE")
        .ok()
        .map(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "per-slot" | "perslot" | "single" | "abi1"
            )
        })
        .unwrap_or(false)
}

/// Response from an internal JSON control/admin call against `kin-codex-kernel` over UDS
/// (used by `CodexKernelSupervisor` for `/internal/health`, `/internal/v1/describe`,
/// `/internal/v1/accounts*`, credential push, and refresh ops).
#[derive(Clone, Debug)]
pub struct CodexUdsJsonResponse {
    pub status: u16,
    pub ok: bool,
    pub json: Option<serde_json::Value>,
    pub raw: String,
    pub error: Option<String>,
}

impl CodexUdsJsonResponse {
    pub fn transport_err(msg: impl Into<String>) -> Self {
        Self {
            status: 0,
            ok: false,
            json: None,
            raw: String::new(),
            error: Some(msg.into()),
        }
    }
}

/// Read an internal bearer/token file (`internal.token` / `codex-shared-kernel.token`),
/// returning the trimmed non-empty token string.
pub fn read_codex_token_file(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Perform a bounded JSON HTTP/1.1 request over a `kin-codex-kernel` Unix Domain Socket.
/// Reuses the exact header contract (`x-kin-internal-token` + `x-internal-token`) and
/// bounded body collection of `CodexUdsClient`.
pub async fn codex_uds_json_request(
    sock_path: &Path,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<&serde_json::Value>,
    timeout: Duration,
) -> CodexUdsJsonResponse {
    let connect_fut = UnixStream::connect(sock_path);
    let stream = match tokio::time::timeout(timeout, connect_fut).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return CodexUdsJsonResponse::transport_err(format!("uds connect failed: {e}"));
        }
        Err(_) => {
            return CodexUdsJsonResponse::transport_err(format!(
                "uds connect timed out after {}ms",
                timeout.as_millis()
            ));
        }
    };

    let (mut sender, conn) = match tokio::time::timeout(
        timeout,
        http1::Builder::new().handshake(TokioIo::new(stream)),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            return CodexUdsJsonResponse::transport_err(format!("uds handshake failed: {e}"));
        }
        Err(_) => {
            return CodexUdsJsonResponse::transport_err(format!(
                "uds handshake timed out after {}ms",
                timeout.as_millis()
            ));
        }
    };
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let payload_bytes = match body {
        Some(v) => match serde_json::to_vec(v) {
            Ok(b) => Bytes::from(b),
            Err(e) => {
                return CodexUdsJsonResponse::transport_err(format!("serialize json failed: {e}"));
            }
        },
        None => Bytes::new(),
    };

    let mut req_builder = Request::builder()
        .method(method)
        .uri(path)
        .header(HOST, "localhost")
        .header(CONNECTION, "close");
    if !payload_bytes.is_empty() {
        req_builder = req_builder
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, payload_bytes.len().to_string());
    }
    if let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(hv) = HeaderValue::from_str(tok) {
            req_builder = req_builder
                .header(HEADER_KIN_INTERNAL_TOKEN, hv.clone())
                .header(HEADER_INTERNAL_TOKEN, hv);
        }
    }

    let req = match req_builder.body(Full::new(payload_bytes)) {
        Ok(r) => r,
        Err(e) => {
            return CodexUdsJsonResponse::transport_err(format!("build request failed: {e}"));
        }
    };

    let resp = match tokio::time::timeout(timeout, sender.send_request(req)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return CodexUdsJsonResponse::transport_err(format!("uds request failed: {e}"));
        }
        Err(_) => {
            return CodexUdsJsonResponse::transport_err(format!(
                "uds request timed out after {}ms",
                timeout.as_millis()
            ));
        }
    };

    let status = resp.status().as_u16();
    let mut body_stream = CodexBodyStream::Uds {
        incoming: resp.into_body(),
        idle_timeout: timeout,
        finished: false,
    };
    let bytes = match body_stream.collect_bounded(MAX_ACCOUNT_LIST_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return CodexUdsJsonResponse::transport_err(format!("uds read failed: {e}"));
        }
    };
    let raw = String::from_utf8_lossy(&bytes).into_owned();
    let json = if raw.trim().is_empty() {
        None
    } else {
        serde_json::from_str::<serde_json::Value>(&raw).ok()
    };
    CodexUdsJsonResponse {
        status,
        ok: (200..300).contains(&status),
        json,
        raw,
        error: None,
    }
}

fn extract_token_from_text(raw: &str) -> Option<Arc<str>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            return val
                .get("internal_token")
                .or_else(|| val.get("token"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(Arc::from);
        }
    }
    Some(Arc::from(trimmed))
}

fn header_upstream_sent_is_zero(headers: &HeaderMap) -> bool {
    headers
        .get("x-kin-upstream-sent")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim() == "0")
        .unwrap_or(false)
}

fn body_is_account_generation_mismatch(body: &[u8]) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let code = val
        .get("error")
        .and_then(|e| e.get("code"))
        .or_else(|| val.get("code"))
        .and_then(|v| v.as_str())
        .map(str::trim);
    code == Some("account_generation_mismatch")
}

fn body_is_shared_account_unregistered(body: &[u8]) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let code = val
        .get("error")
        .and_then(|e| e.get("code"))
        .or_else(|| val.get("code"))
        .and_then(|v| v.as_str())
        .map(str::trim);
    matches!(code, Some("account_not_found" | "account_unknown"))
}

struct PooledUdsSender {
    sender: http1::SendRequest<Full<Bytes>>,
    returned_at: Instant,
}

/// Resolved Codex slot identity derived from `<project_root>/data/computers/<account_ref>/computer-profile.json`
/// (1:1 with `codex-kernel-supervisor.mjs:resolveCodexIdentity` & `codex-kernel-client.mjs:prepareCodexEnvelope`).
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedCodexSlotIdentity {
    pub device_id: Option<String>,
    pub client_environment: Option<serde_json::Value>,
    pub telemetry_runtime: Option<serde_json::Value>,
}

fn looks_like_uuid_str(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.len() != 36 {
        return false;
    }
    let expected = [8, 4, 4, 4, 12];
    let mut parts = trimmed.split('-');
    for want in expected {
        let Some(p) = parts.next() else {
            return false;
        };
        if p.len() != want || !p.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
    }
    parts.next().is_none()
}

fn normalize_codex_distro_id(raw: Option<&str>) -> Option<&'static str> {
    let s = raw?.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if s.contains("ubuntu") {
        Some("ubuntu")
    } else if s.contains("debian") {
        Some("debian")
    } else if s.contains("fedora") {
        Some("fedora")
    } else {
        None
    }
}

fn normalize_codex_version_id(raw: Option<&str>, distro_id: &str) -> String {
    if let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        // Match leading numeric semantic version (`^\d+(?:\.\d+){0,2}`) just like Node `normalizeSemanticVersionId`.
        let mut collected: Vec<&str> = Vec::new();
        for part in s.split('.') {
            if collected.len() >= 3 || part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit())
            {
                break;
            }
            collected.push(part);
        }
        if !collected.is_empty() {
            return collected.join(".");
        }
    }
    match distro_id {
        "debian" => "12".to_owned(),
        "fedora" => "41".to_owned(),
        _ => "24.04".to_owned(),
    }
}

fn first_non_empty_str<'a>(candidates: &[Option<&'a str>]) -> Option<&'a str> {
    candidates
        .iter()
        .copied()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
}

fn read_slot_installation_id_file(project_root: &Path, account_ref: &str) -> Option<String> {
    let path = project_root
        .join("vms")
        .join(account_ref)
        .join("run")
        .join("codex-installation-id");
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    looks_like_uuid_str(trimmed).then(|| trimmed.to_owned())
}

fn read_vm_record_json(project_root: &Path, account_ref: &str) -> Option<serde_json::Value> {
    let path = project_root.join("vms").join(format!("{account_ref}.json"));
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn derive_identity_from_computer_profile(
    profile: &serde_json::Value,
    fallback_device_id: Option<&str>,
) -> Option<ResolvedCodexSlotIdentity> {
    let profile_obj = profile.as_object()?;
    let dev = profile_obj.get("device").and_then(|v| v.as_object());
    let explicit_env = profile_obj
        .get("codex")
        .and_then(|v| v.get("client_environment"))
        .and_then(|v| v.as_object());

    let profile_install = dev
        .and_then(|d| d.get("installation_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| looks_like_uuid_str(s))
        .map(str::to_owned);
    let device_id = profile_install.or_else(|| {
        fallback_device_id
            .map(str::trim)
            .filter(|s| looks_like_uuid_str(s))
            .map(str::to_owned)
    });

    let distro_id = normalize_codex_distro_id(
        explicit_env
            .and_then(|e| e.get("os_release"))
            .and_then(|o| o.get("id"))
            .and_then(|v| v.as_str()),
    )
    .or_else(|| {
        normalize_codex_distro_id(first_non_empty_str(&[
            dev.and_then(|d| d.get("os_release"))
                .and_then(|o| o.get("id"))
                .and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("os_id")).and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("distro")).and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("os_name")).and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("source_profile"))
                .and_then(|v| v.as_str()),
        ]))
    })
    .unwrap_or("ubuntu");

    let version_id = normalize_codex_version_id(
        first_non_empty_str(&[
            explicit_env
                .and_then(|e| e.get("os_release"))
                .and_then(|o| o.get("version_id"))
                .and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("os_release"))
                .and_then(|o| o.get("version_id"))
                .and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("os_version"))
                .and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("version_id"))
                .and_then(|v| v.as_str()),
        ]),
        distro_id,
    );

    let machine = first_non_empty_str(&[
        explicit_env
            .and_then(|e| e.get("machine"))
            .and_then(|v| v.as_str()),
        dev.and_then(|d| d.get("machine")).and_then(|v| v.as_str()),
        dev.and_then(|d| d.get("arch")).and_then(|v| v.as_str()),
    ])
    .map(|m| {
        if m.eq_ignore_ascii_case("aarch64") || m.eq_ignore_ascii_case("arm64") {
            "aarch64"
        } else {
            "x86_64"
        }
    })
    .unwrap_or("x86_64");

    let term = first_non_empty_str(&[
        explicit_env
            .and_then(|e| e.get("term"))
            .and_then(|v| v.as_str()),
        dev.and_then(|d| d.get("term")).and_then(|v| v.as_str()),
    ])
    .unwrap_or("xterm-256color");

    let mut client_env = serde_json::Map::new();
    client_env.insert(
        "os_release".into(),
        serde_json::json!({
            "id": distro_id,
            "version_id": version_id,
        }),
    );
    client_env.insert("machine".into(), serde_json::json!(machine));
    client_env.insert("term".into(), serde_json::json!(term));
    if let Some(tp) = explicit_env
        .and_then(|e| e.get("term_program"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        client_env.insert("term_program".into(), serde_json::json!(tp));
    }
    if let Some(tpv) = explicit_env
        .and_then(|e| e.get("term_program_version"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        client_env.insert("term_program_version".into(), serde_json::json!(tpv));
    }

    let telemetry_runtime = serde_json::json!({
        "runtime_os": "linux",
        "runtime_os_version": version_id,
        "runtime_arch": machine,
    });

    Some(ResolvedCodexSlotIdentity {
        device_id,
        client_environment: Some(serde_json::Value::Object(client_env)),
        telemetry_runtime: Some(telemetry_runtime),
    })
}

/// Resolve a Codex slot's `client_environment`, `telemetry_runtime`, and `installation_id`
/// from `<project_root>/data/computers/<account_ref>/computer-profile.json` (with fallback to
/// `vms/<account_ref>/run/codex-installation-id` and `vms/<account_ref>.json`).
pub fn resolve_codex_slot_identity(
    project_root: &Path,
    account_ref: &str,
) -> Option<ResolvedCodexSlotIdentity> {
    let slot_id = account_ref.trim();
    if slot_id.is_empty()
        || slot_id.contains('/')
        || slot_id.contains('\\')
        || slot_id.contains("..")
    {
        return None;
    }
    let existing_id = read_slot_installation_id_file(project_root, slot_id);
    let profile_path = project_root
        .join("data")
        .join("computers")
        .join(slot_id)
        .join("computer-profile.json");
    if let Ok(raw) = std::fs::read_to_string(&profile_path) {
        if let Ok(profile) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(mut resolved) =
                derive_identity_from_computer_profile(&profile, existing_id.as_deref())
            {
                if resolved.device_id.is_none() {
                    resolved.device_id =
                        read_vm_record_json(project_root, slot_id).and_then(|vm| {
                            vm.get("codex")
                                .and_then(|c| c.get("installation_id"))
                                .or_else(|| vm.get("device_id"))
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| looks_like_uuid_str(s))
                                .map(str::to_owned)
                        });
                }
                return Some(resolved);
            }
        }
    }

    // Legacy Docker/KVM fallback: no unified computer-profile.json, check vm.json guest runtime + installation_id.
    let vm = read_vm_record_json(project_root, slot_id);
    let telemetry_runtime = vm.as_ref().and_then(|v| {
        let rt = v.get("runtime")?.as_object()?;
        let collected = rt.get("identity_collected_at")?;
        if collected.is_null()
            || collected == &serde_json::Value::Bool(false)
            || collected.as_str() == Some("")
        {
            return None;
        }
        let os = rt
            .get("guest_platform")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let ver = rt
            .get("guest_os_version")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let arch = rt
            .get("guest_arch")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        Some(serde_json::json!({
            "runtime_os": os,
            "runtime_os_version": ver,
            "runtime_arch": arch,
        }))
    });
    let device_id = existing_id.or_else(|| {
        vm.as_ref().and_then(|v| {
            v.get("codex")
                .and_then(|c| c.get("installation_id"))
                .or_else(|| v.get("device_id"))
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| looks_like_uuid_str(s))
                .map(str::to_owned)
        })
    });
    if device_id.is_none() && telemetry_runtime.is_none() {
        return None;
    }
    Some(ResolvedCodexSlotIdentity {
        device_id,
        client_environment: None,
        telemetry_runtime,
    })
}

/// Inject missing `options.{client_environment, telemetry_runtime}` into `envelope` without
/// overwriting caller-supplied fields or creating an empty `options` block. `installation_id`
/// is always pinned to the slot's registered `device_id` when one is known.
pub fn inject_codex_identity_options(
    envelope: &mut CodexKernelEnvelope,
    identity: &ResolvedCodexSlotIdentity,
) {
    let mut opts = envelope.options.clone().unwrap_or_default();
    if opts.client_environment.is_none() {
        opts.client_environment = identity.client_environment.clone();
    }
    if opts.telemetry_runtime.is_none() {
        opts.telemetry_runtime = identity.telemetry_runtime.clone();
    }
    // The slot's registered `device_id` is authoritative: the shared kernel rejects any other
    // `installation_id` for this account with 409 `AccountIdentityMismatch`, so a gateway-synthesized
    // id (e.g. `ensure_uuid_v4_installation_id` seeded from the slot id) must not win over it.
    if identity.device_id.is_some() {
        opts.installation_id = identity.device_id.clone();
    }
    if !opts.is_empty() {
        envelope.options = Some(opts);
    }
}

pub struct CodexUdsClient {
    project_root: PathBuf,
    fleet_store: Arc<dyn FleetSnapshotStore>,
    http_bridge: Arc<ApiDirectClient>,
    direct_ws_http: Arc<crate::codex_ws::CodexDirectWsHttpTransport>,
    pool: DashMap<PathBuf, VecDeque<PooledUdsSender>>,
    shared_account_gens: DashMap<(PathBuf, String), (u64, Option<u64>, Instant)>,
    shared_account_gen_inflight: DashMap<PathBuf, Arc<tokio::sync::Notify>>,
    kernel_capabilities: DashMap<String, (HashSet<String>, Instant)>,
    connect_timeout: Duration,
    idle_ttl: Duration,
    direct_dialer: Option<Arc<ClusterDirectDialer>>,
}

impl CodexUdsClient {
    pub fn new(
        project_root: PathBuf,
        fleet_store: Arc<dyn FleetSnapshotStore>,
        http_bridge: Arc<ApiDirectClient>,
    ) -> Self {
        Self {
            project_root,
            fleet_store,
            http_bridge,
            direct_ws_http: Arc::new(crate::codex_ws::CodexDirectWsHttpTransport::default()),
            pool: DashMap::new(),
            shared_account_gens: DashMap::new(),
            shared_account_gen_inflight: DashMap::new(),
            kernel_capabilities: DashMap::new(),
            connect_timeout: Duration::from_secs(10),
            idle_ttl: Duration::from_secs(60),
            direct_dialer: None,
        }
    }

    pub fn direct_ws_http(&self) -> &Arc<crate::codex_ws::CodexDirectWsHttpTransport> {
        &self.direct_ws_http
    }

    pub fn with_direct_dialer(mut self, dialer: Arc<ClusterDirectDialer>) -> Self {
        self.direct_dialer = Some(dialer);
        self
    }

    pub fn direct_dialer(&self) -> Option<&Arc<ClusterDirectDialer>> {
        self.direct_dialer.as_ref()
    }

    fn read_token_file_if_present(&self, path: &Path) -> Option<Arc<str>> {
        if !path.exists() {
            return None;
        }
        let raw = self
            .fleet_store
            .read_token_cached(path)
            .ok()
            .or_else(|| std::fs::read_to_string(path).ok().map(Arc::from))?;
        extract_token_from_text(&raw)
    }

    fn resolve_per_slot_token(&self, vm: &VmRuntimeRecord) -> Option<Arc<str>> {
        vm.worker_token_file
            .as_deref()
            .and_then(|p| self.fleet_store.read_token_cached(p).ok())
            .and_then(|raw| extract_token_from_text(&raw))
            .or_else(|| {
                std::env::var("KIN_CODEX_INTERNAL_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| Arc::from(s.trim()))
            })
    }

    /// Resolve shared ABI 2 daemon paths (`<project_root>/vms/run/codex-shared-kernel.{json,sock,token}`)
    /// matching `sharedCodexKernelPaths` in `src/lib/transport/codex-kernel-supervisor.mjs`.
    fn resolve_shared_daemon_info(&self) -> (PathBuf, Option<Arc<str>>) {
        let run_dir = self.project_root.join("vms").join("run");
        let cfg_path = run_dir.join("codex-shared-kernel.json");
        let token_path = run_dir.join("codex-shared-kernel.token");

        let mut sock_path = run_dir.join("codex-shared-kernel.sock");
        let mut cfg_token: Option<Arc<str>> = None;

        if cfg_path.exists() {
            let raw_cfg = self
                .fleet_store
                .read_token_cached(&cfg_path)
                .ok()
                .or_else(|| std::fs::read_to_string(&cfg_path).ok().map(Arc::from));
            if let Some(raw) = raw_cfg {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(sp) = val
                        .get("socket_path")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        sock_path = PathBuf::from(sp);
                    }
                    cfg_token = val
                        .get("internal_token")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(Arc::from);
                }
            }
        }

        let token = self
            .read_token_file_if_present(&token_path)
            .or(cfg_token)
            .or_else(|| {
                std::env::var("KIN_CODEX_INTERNAL_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| Arc::from(s.trim()))
            });

        (sock_path, token)
    }

    /// Returns `true` when this Codex VM routes through the ABI 2 shared kernel daemon
    /// (sole credential writer — host-side OAuth refresh MUST NOT run on this target).
    pub fn is_shared_target(&self, vm: &VmRuntimeRecord) -> bool {
        self.resolve_codex_target(vm).is_shared
    }

    fn resolve_codex_target(&self, vm: &VmRuntimeRecord) -> ResolvedCodexTarget {
        let per_slot_token = self.resolve_per_slot_token(vm);
        let fallback_sock = || {
            if let Some(ref sock) = vm.kernel_socket {
                return sock.clone();
            }
            if let Ok(env_sock) = std::env::var("KIN_CODEX_KERNEL_SOCK") {
                let trimmed = env_sock.trim();
                if !trimmed.is_empty() {
                    return PathBuf::from(trimmed);
                }
            }
            self.project_root
                .join("data")
                .join("run")
                .join("codex-kernel.sock")
        };

        // Remote cluster slots are dialed via TLS 1.3 direct gate (never via local shared daemon).
        if self
            .direct_dialer
            .as_ref()
            .is_some_and(|d| d.resolve_vm_node_id(&self.project_root, vm).is_some())
        {
            return ResolvedCodexTarget {
                socket_path: fallback_sock(),
                token: per_slot_token,
                is_shared: false,
            };
        }

        let allow_shared = !is_codex_per_slot_mode();
        let (shared_sock, shared_token) = if allow_shared {
            self.resolve_shared_daemon_info()
        } else {
            (PathBuf::new(), None)
        };

        if let Some(ref explicit_sock) = vm.kernel_socket {
            if allow_shared && !shared_sock.as_os_str().is_empty() && *explicit_sock == shared_sock
            {
                return ResolvedCodexTarget {
                    socket_path: shared_sock,
                    token: shared_token.or(per_slot_token),
                    is_shared: true,
                };
            }
            if explicit_sock.exists() {
                return ResolvedCodexTarget {
                    socket_path: explicit_sock.clone(),
                    token: per_slot_token,
                    is_shared: false,
                };
            }
        }

        if allow_shared && !shared_sock.as_os_str().is_empty() && shared_sock.exists() {
            return ResolvedCodexTarget {
                socket_path: shared_sock,
                token: shared_token.or(per_slot_token),
                is_shared: true,
            };
        }

        if !vm.vm_id.is_empty() {
            let per_slot_sock = self
                .project_root
                .join("vms")
                .join(vm.vm_id.as_str())
                .join("run")
                .join("codex-kernel.sock");
            if per_slot_sock.exists() {
                return ResolvedCodexTarget {
                    socket_path: per_slot_sock,
                    token: per_slot_token,
                    is_shared: false,
                };
            }
        }

        ResolvedCodexTarget {
            socket_path: fallback_sock(),
            token: per_slot_token,
            is_shared: false,
        }
    }

    async fn resolve_shared_account_generation(
        &self,
        sock_path: &Path,
        token: Option<&str>,
        account_ref: &str,
        force_refresh: bool,
    ) -> Option<u64> {
        self.resolve_shared_account_generations(sock_path, token, account_ref, force_refresh)
            .await
            .map(|(env_gen, _)| env_gen)
    }

    async fn resolve_shared_account_generations(
        &self,
        sock_path: &Path,
        token: Option<&str>,
        account_ref: &str,
        force_refresh: bool,
    ) -> Option<(u64, Option<u64>)> {
        let ref_clean = account_ref.trim();
        if ref_clean.is_empty() {
            return None;
        }
        let sock_key = sock_path.to_path_buf();
        let cache_key = (sock_key.clone(), ref_clean.to_owned());
        let now = Instant::now();
        if !force_refresh {
            if let Some(entry) = self.shared_account_gens.get(&cache_key) {
                let (env_gen, binding_gen, fetched_at) = *entry.value();
                if now.duration_since(fetched_at) <= SHARED_ACCOUNT_GEN_TTL && env_gen >= 1 {
                    return Some((env_gen, binding_gen));
                }
            }
        }

        // Singleflight per shared daemon socket: deduplicate concurrent `/internal/v1/accounts`
        // refreshes so bursts (>=20 RPM) issue only 1 UDS round-trip instead of N stampedes.
        let waiter = {
            use dashmap::mapref::entry::Entry;
            match self.shared_account_gen_inflight.entry(sock_key.clone()) {
                Entry::Occupied(occ) => Some(Arc::clone(occ.get())),
                Entry::Vacant(vac) => {
                    vac.insert(Arc::new(tokio::sync::Notify::new()));
                    None
                }
            }
        };
        if let Some(notify) = waiter {
            let wait_timeout = self.connect_timeout.min(Duration::from_secs(5));
            let _ = tokio::time::timeout(wait_timeout, notify.notified()).await;
            if let Some(entry) = self.shared_account_gens.get(&cache_key) {
                let (env_gen, binding_gen, fetched_at) = *entry.value();
                if Instant::now().duration_since(fetched_at) <= SHARED_ACCOUNT_GEN_TTL
                    && env_gen >= 1
                {
                    return Some((env_gen, binding_gen));
                }
            }
            return None;
        }

        struct SingleflightGuard<'a> {
            map: &'a DashMap<PathBuf, Arc<tokio::sync::Notify>>,
            key: PathBuf,
        }
        impl Drop for SingleflightGuard<'_> {
            fn drop(&mut self) {
                if let Some((_, notify)) = self.map.remove(&self.key) {
                    notify.notify_waiters();
                }
            }
        }
        let _sf_guard = SingleflightGuard {
            map: &self.shared_account_gen_inflight,
            key: sock_key,
        };

        // Re-check cache after winning singleflight slot in case a prior leader just updated it.
        if !force_refresh {
            if let Some(entry) = self.shared_account_gens.get(&cache_key) {
                let (env_gen, binding_gen, fetched_at) = *entry.value();
                if Instant::now().duration_since(fetched_at) <= SHARED_ACCOUNT_GEN_TTL
                    && env_gen >= 1
                {
                    return Some((env_gen, binding_gen));
                }
            }
        }

        let mut sender = self.checkout_or_dial(sock_path).await.ok()?;
        let mut req_builder = Request::builder()
            .method(Method::GET)
            .uri("/internal/v1/accounts")
            .header(HOST, "localhost");
        if let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(hv) = HeaderValue::from_str(tok) {
                req_builder = req_builder
                    .header(HEADER_KIN_INTERNAL_TOKEN, hv.clone())
                    .header(HEADER_INTERNAL_TOKEN, hv);
            }
        }
        let req = req_builder.body(Full::new(Bytes::new())).ok()?;
        let timeout = self.connect_timeout.min(Duration::from_secs(5));
        let resp = tokio::time::timeout(timeout, sender.send_request(req))
            .await
            .ok()?
            .ok()?;
        let (parts, incoming) = resp.into_parts();
        if !parts.status.is_success() {
            return None;
        }
        let mut body_stream = CodexBodyStream::Uds {
            incoming,
            idle_timeout: timeout,
            finished: false,
        };
        let bytes = body_stream
            .collect_bounded(MAX_ACCOUNT_LIST_BYTES)
            .await
            .ok()?;
        if sender.is_ready() {
            self.return_sender(sock_path, sender);
        }

        let parsed: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let accounts = parsed.get("accounts").and_then(|v| v.as_array())?;
        let fetched_at = Instant::now();
        let mut matched: Option<(u64, Option<u64>)> = None;
        for item in accounts {
            let Some(item_ref) = item
                .get("ref")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(env_gen) = item
                .get("env_generation")
                .and_then(|v| v.as_u64())
                .filter(|&g| g >= 1)
            else {
                continue;
            };
            let binding_gen = item.get("binding_generation").and_then(|v| v.as_u64());
            self.shared_account_gens.insert(
                (sock_path.to_path_buf(), item_ref.to_owned()),
                (env_gen, binding_gen, fetched_at),
            );
            if item_ref == ref_clean {
                matched = Some((env_gen, binding_gen));
            }
        }
        matched
    }

    fn resolve_http_mock_url(&self, vm: &VmRuntimeRecord) -> Option<String> {
        if let Ok(url) = std::env::var("KIN_CODEX_MOCK_HTTP_URL") {
            let trimmed = url.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        if vm.dataplane.eq_ignore_ascii_case("http_mock") {
            if let Some(ref url) = vm.proxy_url {
                if url.starts_with("http://") || url.starts_with("https://") {
                    return Some(url.clone());
                }
            }
        }
        None
    }

    pub async fn dispatch_responses(
        &self,
        vm: &VmRuntimeRecord,
        envelope: &CodexKernelEnvelope,
        use_packed: bool,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        self.dispatch_responses_with_cancel(
            vm,
            envelope,
            use_packed,
            first_byte_timeout,
            stream_idle_timeout,
            None,
        )
        .await
    }

    /// Graceful turn interrupt (`POST /internal/v1/interrupt`) on `kin-codex-kernel` UDS /
    /// cluster-direct so the upstream WS turn stops generating and still delivers its terminal
    /// frame and real usage before closing.
    pub async fn interrupt_request(
        &self,
        vm: &VmRuntimeRecord,
        request_id: &str,
        response_id: &str,
        timeout: Duration,
    ) -> CodexInterruptOutcome {
        let req_id = request_id.trim();
        let resp_id = response_id.trim();
        if req_id.is_empty() || resp_id.is_empty() || resp_id.len() > 256 {
            return CodexInterruptOutcome::Failed;
        }
        let target = self.resolve_codex_target(vm);
        let payload = match serde_json::to_vec(&serde_json::json!({
            "request_id": req_id,
            "response_id": resp_id,
        })) {
            Ok(b) => Bytes::from(b),
            Err(_) => return CodexInterruptOutcome::Failed,
        };
        let rpc_timeout = if timeout.is_zero() {
            Duration::from_secs(3)
        } else {
            timeout.min(Duration::from_secs(3))
        };
        let Ok(mut resp) = self
            .send_uds_post_bytes_resolved(
                vm,
                &target,
                CODEX_KERNEL_INTERRUPT_PATH,
                payload,
                rpc_timeout,
                rpc_timeout,
            )
            .await
        else {
            return CodexInterruptOutcome::Failed;
        };
        let status = resp.status;
        if status != StatusCode::NO_CONTENT {
            let _ = resp.body.collect_bounded(4096).await;
        }
        match status {
            s if s.is_success() => CodexInterruptOutcome::Accepted,
            StatusCode::CONFLICT => CodexInterruptOutcome::Conflict,
            StatusCode::NOT_FOUND
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::NOT_IMPLEMENTED => CodexInterruptOutcome::Unsupported,
            _ => CodexInterruptOutcome::Failed,
        }
    }

    /// Best-effort hard cancel (`POST /internal/v1/cancel`) on `kin-codex-kernel` UDS /
    /// cluster-direct when a graceful interrupt times out or cannot be delivered.
    pub async fn cancel_request(&self, vm: &VmRuntimeRecord, request_id: &str) {
        let req_id = request_id.trim();
        if req_id.is_empty() {
            return;
        }
        let target = self.resolve_codex_target(vm);
        let Ok(payload) = serde_json::to_vec(&serde_json::json!({
            "request_id": req_id,
        })) else {
            return;
        };
        let timeout = Duration::from_secs(1);
        if let Ok(mut resp) = self
            .send_uds_post_bytes_resolved(
                vm,
                &target,
                CODEX_KERNEL_CANCEL_PATH,
                Bytes::from(payload),
                timeout,
                timeout,
            )
            .await
        {
            let _ = resp.body.collect_bounded(4096).await;
        }
    }

    pub async fn dispatch_responses_with_cancel(
        &self,
        vm: &VmRuntimeRecord,
        envelope: &CodexKernelEnvelope,
        use_packed: bool,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
        cancel: Option<crate::codex_ws::CancelToken>,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        // Optional direct/mock WS+HTTP bridge (e.g. `cli-replay serve` or direct Codex endpoint):
        // uses WS-first with 800ms fast-path budget, pre-send HTTP SSE fallback, 5m cooldown, and
        // `CancelToken` propagation.
        if let Some(mock_base) = self.resolve_http_mock_url(vm) {
            let mut eff_env = envelope.clone();
            if vm.dataplane.eq_ignore_ascii_case("http_mock")
                && eff_env
                    .options
                    .as_ref()
                    .and_then(|o| o.upstream_transport.as_deref())
                    .is_none_or(|t| t.eq_ignore_ascii_case("prefer_websocket"))
            {
                eff_env
                    .options
                    .get_or_insert_with(Default::default)
                    .upstream_transport = Some("http".to_owned());
            }
            return self
                .direct_ws_http
                .dispatch_responses_envelope(
                    &mock_base,
                    None,
                    vm.account_id.as_deref(),
                    &eff_env,
                    first_byte_timeout,
                    stream_idle_timeout,
                    cancel,
                )
                .await;
        }

        let path = if use_packed {
            CODEX_KERNEL_RESPONSES_PACKED_PATH
        } else {
            CODEX_KERNEL_RESPONSES_PATH
        };
        let target = self.resolve_codex_target(vm);
        let account_ref = envelope
            .account
            .as_ref()
            .map(|a| a.account_ref.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| vm.vm_id.trim())
            .to_owned();

        // Parity with Node `codex-kernel-client.mjs:prepareCodexEnvelope`: inject missing
        // `options.{client_environment, telemetry_runtime, installation_id}` derived from
        // `<project_root>/data/computers/<account_ref>/computer-profile.json` so `kin-codex-kernel`
        // does not fall back to generic identity on shared/per-slot requests.
        let mut prepared_envelope = envelope.clone();
        if !account_ref.is_empty() {
            if let Some(identity) = resolve_codex_slot_identity(&self.project_root, &account_ref) {
                inject_codex_identity_options(&mut prepared_envelope, &identity);
            }
        }

        let (payload_bytes, sent_gen) =
            if target.is_shared && prepared_envelope.account.is_none() && !account_ref.is_empty() {
                let env_gen = self
                    .resolve_shared_account_generation(
                        &target.socket_path,
                        target.token.as_deref(),
                        &account_ref,
                        false,
                    )
                    .await
                    .unwrap_or(1);
                let mut patched = prepared_envelope.clone();
                patched.account = Some(CodexKernelAccount {
                    account_ref: account_ref.clone(),
                    env_generation: env_gen,
                    binding_generation: None,
                });
                let bytes = Bytes::from(serde_json::to_vec(&patched).map_err(|e| {
                    GatewayError::Upstream(format!("serialize codex envelope: {e}"))
                })?);
                (bytes, Some(env_gen))
            } else {
                let env_gen = prepared_envelope.account.as_ref().map(|a| a.env_generation);
                let bytes = Bytes::from(serde_json::to_vec(&prepared_envelope).map_err(|e| {
                    GatewayError::Upstream(format!("serialize codex envelope: {e}"))
                })?);
                (bytes, env_gen)
            };

        let mut resp = self
            .send_uds_post_bytes_resolved(
                vm,
                &target,
                path,
                payload_bytes,
                first_byte_timeout,
                stream_idle_timeout,
            )
            .await?;

        // Parity with `src/lib/transport/codex-kernel-client.mjs` (`isSafeGenerationMismatch`):
        // strictly retry once ONLY when status == 409, `x-kin-upstream-sent: 0`, and error code is
        // `account_generation_mismatch` (guarantees zero upstream submission).
        if target.is_shared
            && resp.status == StatusCode::CONFLICT
            && header_upstream_sent_is_zero(&resp.headers)
            && !account_ref.is_empty()
        {
            let err_bytes = resp
                .body
                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                .await
                .unwrap_or_default();
            if body_is_account_generation_mismatch(&err_bytes) {
                if let Some(next_gen) = self
                    .resolve_shared_account_generation(
                        &target.socket_path,
                        target.token.as_deref(),
                        &account_ref,
                        true,
                    )
                    .await
                {
                    if next_gen >= 1 && Some(next_gen) != sent_gen {
                        let mut patched = prepared_envelope.clone();
                        patched.account = Some(CodexKernelAccount {
                            account_ref,
                            env_generation: next_gen,
                            binding_generation: None,
                        });
                        let retry_bytes =
                            Bytes::from(serde_json::to_vec(&patched).map_err(|e| {
                                GatewayError::Upstream(format!("serialize codex envelope: {e}"))
                            })?);
                        return self
                            .send_uds_post_bytes_resolved(
                                vm,
                                &target,
                                path,
                                retry_bytes,
                                first_byte_timeout,
                                stream_idle_timeout,
                            )
                            .await;
                    }
                }
            }
            return Ok(CodexUpstreamResponse {
                status: resp.status,
                headers: resp.headers,
                body: CodexBodyStream::Buffered(Some(err_bytes)),
            });
        }

        // Shared ABI2 startup / partial-reconcile race: if the shared kernel has not registered
        // `account_ref` yet (`404 account_not_found` / `account_unknown` with `x-kin-upstream-sent: 0`,
        // guaranteeing zero upstream submission), re-probe `/internal/v1/accounts` once after a short
        // backoff and otherwise surface a pre-commit transport error (`Connect`) so `FailoverRunner`
        // switches to a registered slot instead of returning a fatal client 404.
        if target.is_shared
            && resp.status == StatusCode::NOT_FOUND
            && header_upstream_sent_is_zero(&resp.headers)
            && !account_ref.is_empty()
        {
            let err_bytes = resp
                .body
                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                .await
                .unwrap_or_default();
            if body_is_shared_account_unregistered(&err_bytes) {
                self.shared_account_gens
                    .remove(&(target.socket_path.clone(), account_ref.clone()));
                let wait_dur = Duration::from_millis(150).min(first_byte_timeout / 4);
                if !wait_dur.is_zero() {
                    tokio::time::sleep(wait_dur).await;
                }
                if let Some(next_gen) = self
                    .resolve_shared_account_generation(
                        &target.socket_path,
                        target.token.as_deref(),
                        &account_ref,
                        true,
                    )
                    .await
                {
                    if next_gen >= 1 {
                        let mut patched = prepared_envelope.clone();
                        patched.account = Some(CodexKernelAccount {
                            account_ref: account_ref.clone(),
                            env_generation: next_gen,
                            binding_generation: None,
                        });
                        let retry_bytes =
                            Bytes::from(serde_json::to_vec(&patched).map_err(|e| {
                                GatewayError::Upstream(format!("serialize codex envelope: {e}"))
                            })?);
                        let mut retry_resp = self
                            .send_uds_post_bytes_resolved(
                                vm,
                                &target,
                                path,
                                retry_bytes,
                                first_byte_timeout,
                                stream_idle_timeout,
                            )
                            .await?;
                        if retry_resp.status == StatusCode::NOT_FOUND
                            && header_upstream_sent_is_zero(&retry_resp.headers)
                        {
                            let retry_err_bytes = retry_resp
                                .body
                                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                                .await
                                .unwrap_or_default();
                            if !body_is_shared_account_unregistered(&retry_err_bytes) {
                                return Ok(CodexUpstreamResponse {
                                    status: retry_resp.status,
                                    headers: retry_resp.headers,
                                    body: CodexBodyStream::Buffered(Some(retry_err_bytes)),
                                });
                            }
                        } else {
                            return Ok(retry_resp);
                        }
                    }
                }
                return Err(GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!(
                        "shared codex kernel account '{account_ref}' not registered yet (pre-send)"
                    ),
                )));
            }
            return Ok(CodexUpstreamResponse {
                status: resp.status,
                headers: resp.headers,
                body: CodexBodyStream::Buffered(Some(err_bytes)),
            });
        }

        Ok(resp)
    }

    /// Dispatch a Codex shared account operation (`POST /internal/v1/accounts/<ref>/ops/<op>`,
    /// e.g. `search`, `images_generate`, `images_edit`) matching `callCodexAccountOp` in
    /// `src/lib/transport/codex-kernel-client.mjs`.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_account_op(
        &self,
        vm: &VmRuntimeRecord,
        account_ref: &str,
        op: &str,
        env_generation: u64,
        request_id: Option<&str>,
        body: Option<&serde_json::Value>,
        headers: &BTreeMap<String, String>,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        let acct_clean = account_ref.trim();
        let op_clean = op.trim();
        if acct_clean.is_empty() || op_clean.is_empty() {
            return Err(GatewayError::Upstream(
                "account_ref and op are required for codex account op".to_owned(),
            ));
        }
        let target = self.resolve_codex_target(vm);
        let effective_gen = if env_generation >= 1 {
            env_generation
        } else if target.is_shared {
            self.resolve_shared_account_generation(
                &target.socket_path,
                target.token.as_deref(),
                acct_clean,
                false,
            )
            .await
            .unwrap_or(1)
        } else {
            1
        };
        let sent_gen = Some(effective_gen.max(1));
        let path = format!("/internal/v1/accounts/{acct_clean}/ops/{op_clean}");
        let mut env_obj = serde_json::Map::new();
        env_obj.insert(
            "env_generation".to_owned(),
            serde_json::Value::from(effective_gen.max(1)),
        );
        if let Some(rid) = request_id.map(str::trim).filter(|s| !s.is_empty()) {
            env_obj.insert(
                "request_id".to_owned(),
                serde_json::Value::String(rid.to_owned()),
            );
        }
        if let Some(b) = body {
            env_obj.insert("body".to_owned(), b.clone());
        }
        if !headers.is_empty() {
            env_obj.insert(
                "headers".to_owned(),
                serde_json::to_value(headers)
                    .unwrap_or(serde_json::Value::Object(Default::default())),
            );
        }
        let envelope_bytes = Bytes::from(
            serde_json::to_vec(&serde_json::Value::Object(env_obj.clone())).map_err(|e| {
                GatewayError::Upstream(format!("serialize codex account op envelope: {e}"))
            })?,
        );

        if let Some(mock_base) = self.resolve_http_mock_url(vm) {
            let mut hdrs = HeaderMap::new();
            for (k, v) in headers {
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(v),
                ) {
                    hdrs.insert(hn, hv);
                }
            }
            let ep = ApiEndpointRecord {
                id: vm.vm_id.clone(),
                node_key: vm.node_key.clone(),
                base_url: mock_base,
                api_key: String::new(),
                protocol: "openai_responses".into(),
                proxy_url: None,
                headers: BTreeMap::new(),
                body_policy: None,
                model_map: BTreeMap::new(),
                enabled: true,
                ..Default::default()
            };
            let model = body
                .and_then(|v| v.get("model"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            let resp = self
                .http_bridge
                .dispatch_typed_http(
                    &ep,
                    &path,
                    model,
                    envelope_bytes,
                    hdrs,
                    UpstreamTlsMode::Default,
                    first_byte_timeout,
                    stream_idle_timeout,
                )
                .await?;
            return Ok(CodexUpstreamResponse {
                status: resp.status,
                headers: resp.headers,
                body: CodexBodyStream::Http(resp.body),
            });
        }

        let mut resp = self
            .send_uds_post_bytes_resolved(
                vm,
                &target,
                &path,
                envelope_bytes,
                first_byte_timeout,
                stream_idle_timeout,
            )
            .await?;

        // Parity with `dispatch_responses`: strictly retry once when shared ABI2 returns
        // 409 `account_generation_mismatch` with `x-kin-upstream-sent: 0`.
        if target.is_shared
            && resp.status == StatusCode::CONFLICT
            && header_upstream_sent_is_zero(&resp.headers)
        {
            let err_bytes = resp
                .body
                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                .await
                .unwrap_or_default();
            if body_is_account_generation_mismatch(&err_bytes) {
                if let Some(next_gen) = self
                    .resolve_shared_account_generation(
                        &target.socket_path,
                        target.token.as_deref(),
                        acct_clean,
                        true,
                    )
                    .await
                {
                    if next_gen >= 1 && Some(next_gen) != sent_gen {
                        env_obj.insert(
                            "env_generation".to_owned(),
                            serde_json::Value::from(next_gen),
                        );
                        let retry_bytes = Bytes::from(
                            serde_json::to_vec(&serde_json::Value::Object(env_obj)).map_err(
                                |e| {
                                    GatewayError::Upstream(format!(
                                        "serialize codex account op envelope: {e}"
                                    ))
                                },
                            )?,
                        );
                        return self
                            .send_uds_post_bytes_resolved(
                                vm,
                                &target,
                                &path,
                                retry_bytes,
                                first_byte_timeout,
                                stream_idle_timeout,
                            )
                            .await;
                    }
                }
            }
            return Ok(CodexUpstreamResponse {
                status: resp.status,
                headers: resp.headers,
                body: CodexBodyStream::Buffered(Some(err_bytes)),
            });
        }

        // Parity with `dispatch_responses` for shared ABI2 startup / partial-reconcile race.
        if target.is_shared
            && resp.status == StatusCode::NOT_FOUND
            && header_upstream_sent_is_zero(&resp.headers)
        {
            let err_bytes = resp
                .body
                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                .await
                .unwrap_or_default();
            if body_is_shared_account_unregistered(&err_bytes) {
                self.shared_account_gens
                    .remove(&(target.socket_path.clone(), acct_clean.to_owned()));
                let wait_dur = Duration::from_millis(150).min(first_byte_timeout / 4);
                if !wait_dur.is_zero() {
                    tokio::time::sleep(wait_dur).await;
                }
                if let Some(next_gen) = self
                    .resolve_shared_account_generation(
                        &target.socket_path,
                        target.token.as_deref(),
                        acct_clean,
                        true,
                    )
                    .await
                {
                    if next_gen >= 1 {
                        env_obj.insert(
                            "env_generation".to_owned(),
                            serde_json::Value::from(next_gen),
                        );
                        let retry_bytes = Bytes::from(
                            serde_json::to_vec(&serde_json::Value::Object(env_obj)).map_err(
                                |e| {
                                    GatewayError::Upstream(format!(
                                        "serialize codex account op envelope: {e}"
                                    ))
                                },
                            )?,
                        );
                        let mut retry_resp = self
                            .send_uds_post_bytes_resolved(
                                vm,
                                &target,
                                &path,
                                retry_bytes,
                                first_byte_timeout,
                                stream_idle_timeout,
                            )
                            .await?;
                        if retry_resp.status == StatusCode::NOT_FOUND
                            && header_upstream_sent_is_zero(&retry_resp.headers)
                        {
                            let retry_err_bytes = retry_resp
                                .body
                                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                                .await
                                .unwrap_or_default();
                            if !body_is_shared_account_unregistered(&retry_err_bytes) {
                                return Ok(CodexUpstreamResponse {
                                    status: retry_resp.status,
                                    headers: retry_resp.headers,
                                    body: CodexBodyStream::Buffered(Some(retry_err_bytes)),
                                });
                            }
                        } else {
                            return Ok(retry_resp);
                        }
                    }
                }
                return Err(GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!(
                        "shared codex kernel account '{acct_clean}' not registered yet (pre-send)"
                    ),
                )));
            }
            return Ok(CodexUpstreamResponse {
                status: resp.status,
                headers: resp.headers,
                body: CodexBodyStream::Buffered(Some(err_bytes)),
            });
        }

        Ok(resp)
    }

    fn capability_cache_key(&self, vm: &VmRuntimeRecord, target: &ResolvedCodexTarget) -> String {
        if self
            .direct_dialer
            .as_ref()
            .is_some_and(|d| d.resolve_vm_node_id(&self.project_root, vm).is_some())
        {
            format!("remote:{}", vm.vm_id)
        } else {
            format!("uds:{}", target.socket_path.display())
        }
    }

    pub fn invalidate_capability_cache(&self) {
        self.kernel_capabilities.clear();
    }

    async fn ensure_capability(
        &self,
        vm: &VmRuntimeRecord,
        target: &ResolvedCodexTarget,
        capability: &'static str,
        timeout: Duration,
    ) -> Result<(), CodexKernelFeatureError> {
        let cache_key = self.capability_cache_key(vm, target);
        let now = Instant::now();
        if let Some(entry) = self.kernel_capabilities.get(&cache_key) {
            let (caps, fetched_at) = entry.value();
            if now.duration_since(*fetched_at) <= KERNEL_CAPABILITY_TTL {
                if caps.contains(capability) {
                    return Ok(());
                }
                return Err(CodexKernelFeatureError::UnsupportedCapability {
                    capability,
                    detail: "kernel /internal/v1/describe does not include required capability"
                        .to_owned(),
                });
            }
        }

        let probe_timeout = timeout
            .min(Duration::from_secs(5))
            .max(Duration::from_millis(200));
        let mut resp = self
            .send_uds_request_resolved(
                vm,
                target,
                Method::GET,
                "/internal/v1/describe",
                HeaderMap::new(),
                Bytes::new(),
                probe_timeout,
                probe_timeout,
            )
            .await
            .map_err(|e| CodexKernelFeatureError::KernelUnavailable {
                detail: e.to_string(),
            })?;

        if matches!(
            resp.status,
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
        ) {
            self.kernel_capabilities
                .insert(cache_key, (HashSet::new(), Instant::now()));
            return Err(CodexKernelFeatureError::UnsupportedCapability {
                capability,
                detail: format!(
                    "kernel /internal/v1/describe answered {} (legacy kernel)",
                    resp.status.as_u16()
                ),
            });
        }
        if !resp.status.is_success() {
            return Err(CodexKernelFeatureError::KernelUnavailable {
                detail: format!(
                    "kernel /internal/v1/describe returned HTTP {}",
                    resp.status.as_u16()
                ),
            });
        }

        let bytes = resp
            .body
            .collect_bounded(MAX_DESCRIBE_BODY_BYTES)
            .await
            .map_err(|e| CodexKernelFeatureError::KernelUnavailable {
                detail: format!("failed reading /internal/v1/describe: {e}"),
            })?;
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| {
            CodexKernelFeatureError::KernelUnavailable {
                detail: format!("invalid JSON from /internal/v1/describe: {e}"),
            }
        })?;
        let caps: HashSet<String> = parsed
            .get("capabilities")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let has_cap = caps.contains(capability);
        self.kernel_capabilities
            .insert(cache_key, (caps, Instant::now()));
        if has_cap {
            Ok(())
        } else {
            Err(CodexKernelFeatureError::UnsupportedCapability {
                capability,
                detail: "kernel /internal/v1/describe does not include required capability"
                    .to_owned(),
            })
        }
    }

    /// Forward a Codex 3-stage file upload to `POST /internal/v1/codex/files` (ABI 1) or
    /// `POST /internal/v1/accounts/{ref}/files` (ABI 2), checking the kernel `files_upload`
    /// capability before dispatch.
    pub async fn dispatch_file_upload(
        &self,
        vm: &VmRuntimeRecord,
        req: CodexFileUploadRequest,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexFileUploadOutcome, CodexKernelFeatureError> {
        let target = self.resolve_codex_target(vm);
        self.ensure_capability(vm, &target, CODEX_CAP_FILES_UPLOAD, first_byte_timeout)
            .await?;

        let acct_clean = req.account_ref.trim();
        let (path, mut env_gen, binding_gen) = if target.is_shared {
            if !is_valid_codex_account_ref(acct_clean) {
                return Err(CodexKernelFeatureError::InvalidRequest(
                    "invalid Codex account_ref for file upload".to_owned(),
                ));
            }
            let fetched = self
                .resolve_shared_account_generations(
                    &target.socket_path,
                    target.token.as_deref(),
                    acct_clean,
                    false,
                )
                .await;
            let resolved_env = req
                .env_generation
                .filter(|&g| g >= 1)
                .or_else(|| fetched.map(|(g, _)| g))
                .unwrap_or(1);
            let resolved_binding = req
                .binding_generation
                .or_else(|| fetched.and_then(|(_, b)| b));
            (
                format!("/internal/v1/accounts/{acct_clean}/files"),
                resolved_env,
                resolved_binding,
            )
        } else {
            (
                CODEX_KERNEL_FILES_PATH.to_owned(),
                req.env_generation.unwrap_or(1).max(1),
                req.binding_generation,
            )
        };

        let build_req = |cur_env_gen: u64| -> Result<(HeaderMap, Bytes), CodexKernelFeatureError> {
            let mut hdrs = HeaderMap::new();
            if let Some(rid) = req
                .request_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Ok(hv) = HeaderValue::from_str(rid) {
                    hdrs.insert(HeaderName::from_static("x-kin-request-id"), hv);
                }
            }
            match &req.payload {
                CodexFileUploadPayload::Raw {
                    bytes,
                    content_type,
                    file_name,
                    use_case,
                } => {
                    let clean_name = file_name.trim();
                    if clean_name.is_empty() || clean_name.len() > 512 {
                        return Err(CodexKernelFeatureError::InvalidRequest(
                            "file_name must be 1..=512 bytes".to_owned(),
                        ));
                    }
                    let name_hv = HeaderValue::from_str(clean_name).map_err(|_| {
                        CodexKernelFeatureError::InvalidRequest(
                            "x-kin-file-name contains invalid header characters".to_owned(),
                        )
                    })?;
                    hdrs.insert(HeaderName::from_static("x-kin-file-name"), name_hv);
                    if let Some(uc) = use_case.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        let uc_hv = HeaderValue::from_str(uc).map_err(|_| {
                            CodexKernelFeatureError::InvalidRequest(
                                "x-kin-use-case contains invalid header characters".to_owned(),
                            )
                        })?;
                        hdrs.insert(HeaderName::from_static("x-kin-use-case"), uc_hv);
                    }
                    if target.is_shared {
                        hdrs.insert(
                            HeaderName::from_static("x-kin-account-ref"),
                            HeaderValue::from_str(acct_clean).map_err(|_| {
                                CodexKernelFeatureError::InvalidRequest(
                                    "invalid x-kin-account-ref".to_owned(),
                                )
                            })?,
                        );
                        hdrs.insert(
                            HeaderName::from_static("x-kin-env-generation"),
                            HeaderValue::from_str(&cur_env_gen.to_string()).unwrap(),
                        );
                        if let Some(bg) = binding_gen {
                            hdrs.insert(
                                HeaderName::from_static("x-kin-binding-generation"),
                                HeaderValue::from_str(&bg.to_string()).unwrap(),
                            );
                        }
                    }
                    let effective_ct = content_type
                        .as_deref()
                        .map(str::trim)
                        .filter(|ct| {
                            !ct.is_empty()
                                && !ct.to_ascii_lowercase().starts_with("application/json")
                        })
                        .unwrap_or("application/octet-stream");
                    let ct_hv = HeaderValue::from_str(effective_ct)
                        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
                    hdrs.insert(CONTENT_TYPE, ct_hv);
                    Ok((hdrs, bytes.clone()))
                }
                CodexFileUploadPayload::Json(val) => {
                    let mut obj = val.as_object().cloned().ok_or_else(|| {
                        CodexKernelFeatureError::InvalidRequest(
                            "JSON file upload payload must be an object".to_owned(),
                        )
                    })?;
                    if let Some(rid) = req
                        .request_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        obj.entry("request_id".to_owned())
                            .or_insert_with(|| serde_json::Value::String(rid.to_owned()));
                    }
                    if target.is_shared {
                        let mut acct_obj = serde_json::Map::new();
                        acct_obj.insert(
                            "ref".to_owned(),
                            serde_json::Value::String(acct_clean.to_owned()),
                        );
                        acct_obj.insert(
                            "env_generation".to_owned(),
                            serde_json::Value::from(cur_env_gen),
                        );
                        if let Some(bg) = binding_gen {
                            acct_obj.insert(
                                "binding_generation".to_owned(),
                                serde_json::Value::from(bg),
                            );
                        }
                        obj.insert("account".to_owned(), serde_json::Value::Object(acct_obj));
                        obj.remove("env_generation");
                        obj.remove("binding_generation");
                    }
                    let body_bytes = Bytes::from(
                        serde_json::to_vec(&serde_json::Value::Object(obj)).map_err(|e| {
                            CodexKernelFeatureError::InvalidRequest(format!(
                                "serialize codex file upload json: {e}"
                            ))
                        })?,
                    );
                    hdrs.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                    Ok((hdrs, body_bytes))
                }
            }
        };

        let (hdrs, body_bytes) = build_req(env_gen)?;
        let mut resp = self
            .send_uds_request_resolved(
                vm,
                &target,
                Method::POST,
                &path,
                hdrs,
                body_bytes,
                first_byte_timeout,
                stream_idle_timeout,
            )
            .await?;

        if target.is_shared
            && resp.status == StatusCode::CONFLICT
            && header_upstream_sent_is_zero(&resp.headers)
        {
            let err_bytes = resp
                .body
                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                .await
                .unwrap_or_default();
            if body_is_account_generation_mismatch(&err_bytes) {
                if let Some((next_gen, next_binding)) = self
                    .resolve_shared_account_generations(
                        &target.socket_path,
                        target.token.as_deref(),
                        acct_clean,
                        true,
                    )
                    .await
                {
                    if next_gen >= 1 && next_gen != env_gen {
                        env_gen = next_gen;
                        let (retry_hdrs, retry_bytes) = build_req(env_gen)?;
                        let retry_resp = self
                            .send_uds_request_resolved(
                                vm,
                                &target,
                                Method::POST,
                                &path,
                                retry_hdrs,
                                retry_bytes,
                                first_byte_timeout,
                                stream_idle_timeout,
                            )
                            .await?;
                        return Ok(CodexFileUploadOutcome {
                            response: retry_resp,
                            env_generation: env_gen,
                            binding_generation: req.binding_generation.or(next_binding),
                        });
                    }
                }
            }
            return Ok(CodexFileUploadOutcome {
                response: CodexUpstreamResponse {
                    status: resp.status,
                    headers: resp.headers,
                    body: CodexBodyStream::Buffered(Some(err_bytes)),
                },
                env_generation: env_gen,
                binding_generation: binding_gen,
            });
        }

        Ok(CodexFileUploadOutcome {
            response: resp,
            env_generation: env_gen,
            binding_generation: binding_gen,
        })
    }

    /// Forward WebRTC SDP offer call creation to `POST /internal/v1/codex/realtime/calls` (ABI 1)
    /// or `POST /internal/v1/accounts/{ref}/realtime/calls` (ABI 2), checking the kernel
    /// `realtime_calls` capability before dispatch.
    pub async fn dispatch_realtime_create_call(
        &self,
        vm: &VmRuntimeRecord,
        req: CodexRealtimeCreateRequest,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexRealtimeCreateOutcome, CodexKernelFeatureError> {
        let target = self.resolve_codex_target(vm);
        self.ensure_capability(vm, &target, CODEX_CAP_REALTIME_CALLS, first_byte_timeout)
            .await?;

        let acct_clean = req.account_ref.trim();
        let (base_path, mut env_gen, binding_gen) = if target.is_shared {
            if !is_valid_codex_account_ref(acct_clean) {
                return Err(CodexKernelFeatureError::InvalidRequest(
                    "invalid Codex account_ref for realtime call".to_owned(),
                ));
            }
            let fetched = self
                .resolve_shared_account_generations(
                    &target.socket_path,
                    target.token.as_deref(),
                    acct_clean,
                    false,
                )
                .await;
            let resolved_env = req
                .env_generation
                .filter(|&g| g >= 1)
                .or_else(|| fetched.map(|(g, _)| g))
                .unwrap_or(1);
            let resolved_binding = req
                .binding_generation
                .or_else(|| fetched.and_then(|(_, b)| b));
            (
                format!("/internal/v1/accounts/{acct_clean}/realtime/calls"),
                resolved_env,
                resolved_binding,
            )
        } else {
            (
                CODEX_KERNEL_REALTIME_CALLS_PATH.to_owned(),
                req.env_generation.unwrap_or(1).max(1),
                req.binding_generation,
            )
        };

        let mut uri = base_path;
        if let Some(q) = req
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            uri.push('?');
            uri.push_str(q);
        }

        const ALLOWED_CREATE_HEADERS: &[&str] = &[
            "session-id",
            "session_id",
            "thread-id",
            "x-codex-turn-metadata",
            "openai-beta",
            "openai-alpha",
            "x-session-id",
            "voice-session-id",
            "x-oai-attestation",
            "x-kin-realtime-path",
        ];

        let build_headers = |cur_env_gen: u64| -> Result<HeaderMap, CodexKernelFeatureError> {
            let mut hdrs = HeaderMap::new();
            let ct = req.content_type.trim();
            let ct_hv = HeaderValue::from_str(if ct.is_empty() {
                "application/json"
            } else {
                ct
            })
            .map_err(|_| {
                CodexKernelFeatureError::InvalidRequest(
                    "invalid Content-Type for realtime call".to_owned(),
                )
            })?;
            hdrs.insert(CONTENT_TYPE, ct_hv);
            for name in ALLOWED_CREATE_HEADERS {
                if let Some(v) = req.extra_headers.get(*name) {
                    hdrs.insert(HeaderName::from_static(name), v.clone());
                }
            }
            if let Some(rid) = req
                .request_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Ok(hv) = HeaderValue::from_str(rid) {
                    hdrs.insert(HeaderName::from_static("x-kin-request-id"), hv);
                }
            }
            if target.is_shared {
                hdrs.insert(
                    HeaderName::from_static("x-kin-account-ref"),
                    HeaderValue::from_str(acct_clean).map_err(|_| {
                        CodexKernelFeatureError::InvalidRequest(
                            "invalid x-kin-account-ref".to_owned(),
                        )
                    })?,
                );
                hdrs.insert(
                    HeaderName::from_static("x-kin-env-generation"),
                    HeaderValue::from_str(&cur_env_gen.to_string()).unwrap(),
                );
                if let Some(bg) = binding_gen {
                    hdrs.insert(
                        HeaderName::from_static("x-kin-binding-generation"),
                        HeaderValue::from_str(&bg.to_string()).unwrap(),
                    );
                }
            }
            Ok(hdrs)
        };

        let extract_call_id = |headers: &HeaderMap| -> Option<String> {
            headers
                .get(HEADER_KIN_REALTIME_CALL_ID)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|id| is_valid_realtime_call_id(id))
                .map(str::to_owned)
                .or_else(|| {
                    headers
                        .get(LOCATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_realtime_call_id_from_location)
                })
        };

        let hdrs = build_headers(env_gen)?;
        let mut resp = self
            .send_uds_request_resolved(
                vm,
                &target,
                Method::POST,
                &uri,
                hdrs,
                req.body.clone(),
                first_byte_timeout,
                stream_idle_timeout,
            )
            .await?;

        if target.is_shared
            && resp.status == StatusCode::CONFLICT
            && header_upstream_sent_is_zero(&resp.headers)
        {
            let err_bytes = resp
                .body
                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                .await
                .unwrap_or_default();
            if body_is_account_generation_mismatch(&err_bytes) {
                if let Some((next_gen, next_binding)) = self
                    .resolve_shared_account_generations(
                        &target.socket_path,
                        target.token.as_deref(),
                        acct_clean,
                        true,
                    )
                    .await
                {
                    if next_gen >= 1 && next_gen != env_gen {
                        env_gen = next_gen;
                        let retry_hdrs = build_headers(env_gen)?;
                        let retry_resp = self
                            .send_uds_request_resolved(
                                vm,
                                &target,
                                Method::POST,
                                &uri,
                                retry_hdrs,
                                req.body,
                                first_byte_timeout,
                                stream_idle_timeout,
                            )
                            .await?;
                        let call_id = extract_call_id(&retry_resp.headers);
                        return Ok(CodexRealtimeCreateOutcome {
                            response: retry_resp,
                            call_id,
                            env_generation: env_gen,
                            binding_generation: req.binding_generation.or(next_binding),
                        });
                    }
                }
            }
            return Ok(CodexRealtimeCreateOutcome {
                response: CodexUpstreamResponse {
                    status: resp.status,
                    headers: resp.headers,
                    body: CodexBodyStream::Buffered(Some(err_bytes)),
                },
                call_id: None,
                env_generation: env_gen,
                binding_generation: binding_gen,
            });
        }

        let call_id = extract_call_id(&resp.headers);
        Ok(CodexRealtimeCreateOutcome {
            response: resp,
            call_id,
            env_generation: env_gen,
            binding_generation: binding_gen,
        })
    }

    /// Establish an HTTP/1.1 WebSocket upgrade over UDS (or direct-gate) to
    /// `GET /internal/v1/codex/realtime/calls/{call_id}/sideband?style=...`, checking the kernel
    /// `realtime_calls` capability before dialing.
    pub async fn connect_realtime_sideband(
        &self,
        vm: &VmRuntimeRecord,
        req: CodexRealtimeSidebandRequest,
        handshake_timeout: Duration,
    ) -> Result<CodexRealtimeSidebandOutcome, CodexKernelFeatureError> {
        if !is_valid_realtime_call_id(&req.call_id) {
            return Err(CodexKernelFeatureError::InvalidRequest(
                "invalid realtime call_id".to_owned(),
            ));
        }
        let ws_key = req.sec_websocket_key.trim();
        if ws_key.is_empty() {
            return Err(CodexKernelFeatureError::InvalidRequest(
                "missing sec-websocket-key".to_owned(),
            ));
        }
        let target = self.resolve_codex_target(vm);
        self.ensure_capability(vm, &target, CODEX_CAP_REALTIME_CALLS, handshake_timeout)
            .await?;

        let path = format!(
            "/internal/v1/codex/realtime/calls/{}/sideband?style={}",
            req.call_id,
            req.style.as_query_str()
        );
        let mut sender = self
            .dial_upgrade_connection(vm, &target.socket_path)
            .await?;

        let mut req_builder = Request::builder()
            .method(Method::GET)
            .uri(&path)
            .header(HOST, "localhost")
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .header(SEC_WEBSOCKET_KEY, ws_key);

        if let Some(proto) = req
            .sec_websocket_protocol
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(hv) = HeaderValue::from_str(proto) {
                req_builder = req_builder.header(SEC_WEBSOCKET_PROTOCOL, hv);
            }
        }
        if let Some(rid) = req
            .request_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(hv) = HeaderValue::from_str(rid) {
                req_builder = req_builder.header("x-kin-request-id", hv);
            }
        }
        if let Some(acct) = req
            .account_ref
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(hv) = HeaderValue::from_str(acct) {
                req_builder = req_builder.header("x-kin-account-ref", hv);
            }
        }
        if let Some(env_gen) = req.env_generation.filter(|&g| g >= 1) {
            req_builder = req_builder.header("x-kin-env-generation", env_gen.to_string());
        }
        if let Some(bg) = req.binding_generation {
            req_builder = req_builder.header("x-kin-binding-generation", bg.to_string());
        }

        const ALLOWED_SIDEBAND_HEADERS: &[&str] = &[
            "session-id",
            "session_id",
            "thread-id",
            "openai-beta",
            "openai-alpha",
            "x-session-id",
            "voice-session-id",
            "x-oai-attestation",
        ];
        for name in ALLOWED_SIDEBAND_HEADERS {
            if let Some(v) = req.extra_headers.get(*name) {
                req_builder = req_builder.header(*name, v.clone());
            }
        }

        if let Some(tok) = target.token.as_deref() {
            if let Ok(hv) = HeaderValue::from_str(tok.trim()) {
                req_builder = req_builder
                    .header(HEADER_KIN_INTERNAL_TOKEN, hv.clone())
                    .header(HEADER_INTERNAL_TOKEN, hv);
            }
        }

        let http_req = req_builder.body(Full::new(Bytes::new())).map_err(|e| {
            CodexKernelFeatureError::InvalidRequest(format!("build sideband req: {e}"))
        })?;

        let send_fut = sender.send_request(http_req);
        let mut resp = if handshake_timeout.is_zero() {
            send_fut.await.map_err(|e| {
                GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("codex sideband upgrade failed: {e}"),
                ))
            })?
        } else {
            match tokio::time::timeout(handshake_timeout, send_fut).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    return Err(CodexKernelFeatureError::Transport(GatewayError::from(
                        UpstreamStreamError::new(
                            UpstreamTransportKind::Connect,
                            format!("codex sideband upgrade failed: {e}"),
                        ),
                    )));
                }
                Err(_) => {
                    return Err(CodexKernelFeatureError::Transport(GatewayError::from(
                        UpstreamStreamError::new(
                            UpstreamTransportKind::Timeout,
                            format!(
                                "codex sideband handshake timed out after {}ms",
                                handshake_timeout.as_millis()
                            ),
                        ),
                    )));
                }
            }
        };

        if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
            let on_upgrade = hyper::upgrade::on(&mut resp);
            let (parts, _body) = resp.into_parts();
            return Ok(CodexRealtimeSidebandOutcome::Upgraded {
                headers: parts.headers,
                on_upgrade,
            });
        }

        let (parts, incoming) = resp.into_parts();
        Ok(CodexRealtimeSidebandOutcome::Rejected(
            CodexUpstreamResponse {
                status: parts.status,
                headers: parts.headers,
                body: CodexBodyStream::Uds {
                    incoming,
                    idle_timeout: handshake_timeout,
                    finished: false,
                },
            },
        ))
    }

    /// Forward a Realtime call hangup to `POST /internal/v1/codex/realtime/calls/{call_id}/hangup`,
    /// checking the kernel `realtime_calls` capability before dispatch.
    pub async fn dispatch_realtime_hangup(
        &self,
        vm: &VmRuntimeRecord,
        req: CodexRealtimeHangupRequest,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexUpstreamResponse, CodexKernelFeatureError> {
        if !is_valid_realtime_call_id(&req.call_id) {
            return Err(CodexKernelFeatureError::InvalidRequest(
                "invalid realtime call_id".to_owned(),
            ));
        }
        let target = self.resolve_codex_target(vm);
        self.ensure_capability(vm, &target, CODEX_CAP_REALTIME_CALLS, first_byte_timeout)
            .await?;

        let path = format!("/internal/v1/codex/realtime/calls/{}/hangup", req.call_id);
        let mut hdrs = HeaderMap::new();
        if let Some(ct) = req
            .content_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(hv) = HeaderValue::from_str(ct) {
                hdrs.insert(CONTENT_TYPE, hv);
            }
        }
        if let Some(rid) = req
            .request_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(hv) = HeaderValue::from_str(rid) {
                hdrs.insert(HeaderName::from_static("x-kin-request-id"), hv);
            }
        }
        if let Some(acct) = req
            .account_ref
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(hv) = HeaderValue::from_str(acct) {
                hdrs.insert(HeaderName::from_static("x-kin-account-ref"), hv);
            }
        }
        if let Some(env_gen) = req.env_generation.filter(|&g| g >= 1) {
            hdrs.insert(
                HeaderName::from_static("x-kin-env-generation"),
                HeaderValue::from_str(&env_gen.to_string()).unwrap(),
            );
        }
        if let Some(bg) = req.binding_generation {
            hdrs.insert(
                HeaderName::from_static("x-kin-binding-generation"),
                HeaderValue::from_str(&bg.to_string()).unwrap(),
            );
        }

        let resp = self
            .send_uds_request_resolved(
                vm,
                &target,
                Method::POST,
                &path,
                hdrs,
                req.body,
                first_byte_timeout,
                stream_idle_timeout,
            )
            .await?;
        Ok(resp)
    }

    async fn send_uds_post_bytes_resolved(
        &self,
        vm: &VmRuntimeRecord,
        target: &ResolvedCodexTarget,
        path: &str,
        payload_bytes: Bytes,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        let mut hdrs = HeaderMap::new();
        hdrs.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        self.send_uds_request_resolved(
            vm,
            target,
            Method::POST,
            path,
            hdrs,
            payload_bytes,
            first_byte_timeout,
            stream_idle_timeout,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_uds_request_resolved(
        &self,
        vm: &VmRuntimeRecord,
        target: &ResolvedCodexTarget,
        method: Method,
        path: &str,
        extra_headers: HeaderMap,
        payload_bytes: Bytes,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        let sock_path = &target.socket_path;
        let token_opt = target.token.as_deref();

        let (mut sender, via_direct_gate) = self.checkout_or_dial_vm(vm, sock_path).await?;
        let mut req_builder = Request::builder()
            .method(&method)
            .uri(path)
            .header(HOST, "localhost");
        if method != Method::GET || !payload_bytes.is_empty() {
            req_builder = req_builder.header(CONTENT_LENGTH, payload_bytes.len().to_string());
        }
        for (name, value) in &extra_headers {
            if name == HOST || name == CONTENT_LENGTH || name == CONNECTION {
                continue;
            }
            req_builder = req_builder.header(name, value);
        }
        if via_direct_gate {
            req_builder = req_builder.header(CONNECTION, "close");
        }

        if let Some(tok) = token_opt {
            if let Ok(hv) = HeaderValue::from_str(tok.trim()) {
                req_builder = req_builder
                    .header(HEADER_KIN_INTERNAL_TOKEN, hv.clone())
                    .header(HEADER_INTERNAL_TOKEN, hv);
            }
        }

        let http_req = req_builder
            .body(Full::new(payload_bytes))
            .map_err(|e| GatewayError::Upstream(format!("build codex UDS request: {e}")))?;

        let send_fut = sender.send_request(http_req);
        let resp = if first_byte_timeout.is_zero() {
            send_fut.await.map_err(|e| {
                GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("codex UDS send failed ({}): {e}", sock_path.display()),
                ))
            })?
        } else {
            match tokio::time::timeout(first_byte_timeout, send_fut).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    return Err(GatewayError::from(UpstreamStreamError::new(
                        UpstreamTransportKind::Connect,
                        format!("codex UDS send failed ({}): {e}", sock_path.display()),
                    )));
                }
                Err(_) => {
                    return Err(GatewayError::from(UpstreamStreamError::new(
                        UpstreamTransportKind::Timeout,
                        format!(
                            "codex UDS first-byte timeout after {}ms",
                            first_byte_timeout.as_millis()
                        ),
                    )));
                }
            }
        };

        let (parts, incoming) = resp.into_parts();
        if !via_direct_gate && sender.is_ready() {
            self.return_sender(sock_path, sender);
        }

        Ok(CodexUpstreamResponse {
            status: parts.status,
            headers: parts.headers,
            body: CodexBodyStream::Uds {
                incoming,
                idle_timeout: stream_idle_timeout,
                finished: false,
            },
        })
    }

    /// Dial a dedicated HTTP/1.1 connection with `.with_upgrades()` enabled (for WebSocket
    /// upgrades such as Realtime sideband) over either the remote TLS direct gate or local UDS.
    async fn dial_upgrade_connection(
        &self,
        vm: &VmRuntimeRecord,
        sock_path: &Path,
    ) -> Result<http1::SendRequest<Full<Bytes>>, GatewayError> {
        if let Some(ref dialer) = self.direct_dialer {
            let gate_timeout = self
                .connect_timeout
                .min(Duration::from_millis(GATE_DIAL_TIMEOUT_MS))
                .max(Duration::from_millis(200));
            match dialer
                .try_dial_vm_slot(&self.project_root, vm, GateSocketKind::Kernel, gate_timeout)
                .await
            {
                DirectSlotDialOutcome::LocalOnly => {}
                DirectSlotDialOutcome::Connected { node_id, stream } => {
                    match http1::Builder::new().handshake(TokioIo::new(stream)).await {
                        Ok((sender, conn)) => {
                            tokio::spawn(async move {
                                let _ = conn.with_upgrades().await;
                            });
                            return Ok(sender);
                        }
                        Err(e) => {
                            let hs_err = GateDialError::Unreachable(format!(
                                "codex gate upgrade handshake failed: {e}"
                            ));
                            dialer.record_failure(
                                node_id.as_str(),
                                &hs_err,
                                crate::cluster_direct::current_unix_ms(),
                            );
                        }
                    }
                }
                DirectSlotDialOutcome::FallbackLocalUds { .. } => {}
            }
        }

        let stream = match tokio::time::timeout(
            self.connect_timeout,
            UnixStream::connect(sock_path),
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                return Err(GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("connect codex UDS {} failed: {e}", sock_path.display()),
                )));
            }
            Err(_) => {
                return Err(GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Timeout,
                    format!("connect codex UDS {} timed out", sock_path.display()),
                )));
            }
        };
        let (sender, conn) = http1::Builder::new()
            .handshake(TokioIo::new(stream))
            .await
            .map_err(|e| {
                GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("codex UDS upgrade handshake failed: {e}"),
                ))
            })?;
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        Ok(sender)
    }

    async fn checkout_or_dial_vm(
        &self,
        vm: &VmRuntimeRecord,
        sock_path: &Path,
    ) -> Result<(http1::SendRequest<Full<Bytes>>, bool), GatewayError> {
        if let Some(ref dialer) = self.direct_dialer {
            let gate_timeout = self
                .connect_timeout
                .min(Duration::from_millis(GATE_DIAL_TIMEOUT_MS))
                .max(Duration::from_millis(200));
            match dialer
                .try_dial_vm_slot(&self.project_root, vm, GateSocketKind::Kernel, gate_timeout)
                .await
            {
                DirectSlotDialOutcome::LocalOnly => {}
                DirectSlotDialOutcome::Connected { node_id, stream } => {
                    match http1::Builder::new().handshake(TokioIo::new(stream)).await {
                        Ok((sender, conn)) => {
                            tokio::spawn(async move {
                                let _ = conn.await;
                            });
                            return Ok((sender, true));
                        }
                        Err(e) => {
                            let hs_err = GateDialError::Unreachable(format!(
                                "codex gate handshake failed: {e}"
                            ));
                            dialer.record_failure(
                                node_id.as_str(),
                                &hs_err,
                                crate::cluster_direct::current_unix_ms(),
                            );
                            return self.checkout_or_dial(sock_path).await.map(|s| (s, false));
                        }
                    }
                }
                DirectSlotDialOutcome::FallbackLocalUds { .. } => {
                    return self.checkout_or_dial(sock_path).await.map(|s| (s, false));
                }
            }
        }
        self.checkout_or_dial(sock_path).await.map(|s| (s, false))
    }

    async fn checkout_or_dial(
        &self,
        sock_path: &Path,
    ) -> Result<http1::SendRequest<Full<Bytes>>, GatewayError> {
        let now = Instant::now();
        loop {
            let candidate = self.pool.get_mut(sock_path).and_then(|mut q| q.pop_front());
            let Some(mut item) = candidate else {
                break;
            };
            if now.duration_since(item.returned_at) <= self.idle_ttl
                && item.sender.ready().await.is_ok()
            {
                return Ok(item.sender);
            }
        }

        let connect_fut = UnixStream::connect(sock_path);
        let stream = match tokio::time::timeout(self.connect_timeout, connect_fut).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                return Err(GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("connect codex UDS {} failed: {e}", sock_path.display()),
                )));
            }
            Err(_) => {
                return Err(GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Timeout,
                    format!("connect codex UDS {} timed out", sock_path.display()),
                )));
            }
        };

        let (sender, conn) = http1::Builder::new()
            .handshake(TokioIo::new(stream))
            .await
            .map_err(|e| {
                GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("codex UDS handshake failed: {e}"),
                ))
            })?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(sender)
    }

    fn return_sender(&self, sock_path: &Path, sender: http1::SendRequest<Full<Bytes>>) {
        let mut entry = self.pool.entry(sock_path.to_path_buf()).or_default();
        if entry.len() < 8 {
            entry.push_back(PooledUdsSender {
                sender,
                returned_at: Instant::now(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inject_identity_pins_registered_installation_id_over_synthesized() {
        use gateway_platform::codex_oauth::CodexKernelOptions;
        let registered = "9c2aff04-451e-4a76-b550-4da28744764a";
        let identity = ResolvedCodexSlotIdentity {
            device_id: Some(registered.to_owned()),
            client_environment: None,
            telemetry_runtime: None,
        };
        let mut envelope = sample_codex_envelope();
        envelope.options = Some(CodexKernelOptions {
            installation_id: Some("00000000-0000-4000-8000-000000000001".to_owned()),
            ..Default::default()
        });
        inject_codex_identity_options(&mut envelope, &identity);
        assert_eq!(
            envelope
                .options
                .as_ref()
                .unwrap()
                .installation_id
                .as_deref(),
            Some(registered)
        );

        // Without a registered id the caller-supplied value is kept.
        let unknown = ResolvedCodexSlotIdentity {
            device_id: None,
            client_environment: None,
            telemetry_runtime: None,
        };
        let mut envelope = sample_codex_envelope();
        envelope.options = Some(CodexKernelOptions {
            installation_id: Some("caller-id".to_owned()),
            ..Default::default()
        });
        inject_codex_identity_options(&mut envelope, &unknown);
        assert_eq!(
            envelope
                .options
                .as_ref()
                .unwrap()
                .installation_id
                .as_deref(),
            Some("caller-id")
        );
    }
    use crate::cluster_direct::ClusterDirectLinkConfig;
    use crate::cluster_direct::tests::{build_mock_gate_acceptor, make_mock_gate_tls_identity};
    use compact_str::CompactString;
    use gateway_platform::codex_oauth::{
        CodexKernelAccount, CodexKernelSession, CodexOAuthPayload,
    };
    use gateway_store::{RoutingSnapshot, StoreError};
    use http::Response;
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UnixListener};

    struct DummyFleet;
    impl FleetSnapshotStore for DummyFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, _path: &Path) -> Result<Arc<str>, StoreError> {
            Ok(Arc::from("codex-slot-tok"))
        }
    }

    fn sample_codex_envelope() -> CodexKernelEnvelope {
        CodexKernelEnvelope {
            body: CodexOAuthPayload {
                model: "gpt-5.3-codex".to_owned(),
                instructions: None,
                input: vec![
                    serde_json::json!({"role":"user","content":[{"type":"input_text","text":"hi"}]}),
                ],
                tools: vec![],
                tool_choice: None,
                parallel_tool_calls: None,
                reasoning: None,
                text: None,
                service_tier: None,
                prompt_cache_key: None,
                include: vec![],
                client_metadata: None,
                store: false,
                stream: true,
                raw_passthrough: None,
            },
            headers: BTreeMap::new(),
            stream: true,
            session: CodexKernelSession::default(),
            request_id: None,
            account: Some(CodexKernelAccount {
                account_ref: "acct-1".to_owned(),
                env_generation: 1,
                binding_generation: None,
            }),
            options: None,
        }
    }

    #[tokio::test]
    async fn codex_uds_routes_remote_slot_via_tls13_gate_and_local_slot_via_uds() {
        let (cert, key, pin) = make_mock_gate_tls_identity(8001);
        let acceptor = build_mock_gate_acceptor(cert, key);
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gate_addr = tcp_listener.local_addr().unwrap();
        let gate_hits = Arc::new(AtomicUsize::new(0));
        let uds_hits = Arc::new(AtomicUsize::new(0));

        let gate_tok = "c".repeat(64);
        let srv_gate_tok = gate_tok.clone();
        let srv_gate_hits = Arc::clone(&gate_hits);
        let gate_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = tcp_listener.accept().await {
                let acc = acceptor.clone();
                let tok = srv_gate_tok.clone();
                let hits = Arc::clone(&srv_gate_hits);
                tokio::spawn(async move {
                    let Ok(mut tls) = acc.accept(tcp).await else {
                        return;
                    };
                    let mut line = Vec::new();
                    let mut b = [0u8; 1];
                    while tls.read(&mut b).await.unwrap_or(0) == 1 {
                        line.push(b[0]);
                        if b[0] == b'\n' {
                            break;
                        }
                    }
                    let parts: Vec<&str> = std::str::from_utf8(&line)
                        .unwrap_or("")
                        .split_whitespace()
                        .collect();
                    if parts.len() != 4 || parts[0] != "KSG1" || parts[1] != tok {
                        let _ = tls.write_all(b"ERR auth\n").await;
                        return;
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    let _ = tls.write_all(b"OK\n").await;
                    let _ = tls.flush().await;
                    let svc = service_fn(|_req: Request<Incoming>| async move {
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("x-codex-via", "gate")
                                .body(Full::new(Bytes::from_static(
                                    b"event: response.completed\ndata: {}\n\n",
                                )))
                                .unwrap(),
                        )
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(tls), svc)
                        .await;
                });
            }
        });

        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let mut local_sock = std::env::temp_dir().join(format!("cu-{short_id}.s"));
        if local_sock.as_os_str().len() >= 100 {
            local_sock = PathBuf::from("/tmp").join(format!("cu-{short_id}.s"));
        }
        let _ = std::fs::remove_file(&local_sock);
        let uds_listener = UnixListener::bind(&local_sock).unwrap();
        let srv_uds_hits = Arc::clone(&uds_hits);
        let uds_task = tokio::spawn(async move {
            while let Ok((stream, _)) = uds_listener.accept().await {
                let hits = Arc::clone(&srv_uds_hits);
                tokio::spawn(async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let svc = service_fn(|_req: Request<Incoming>| async move {
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("x-codex-via", "uds")
                                .body(Full::new(Bytes::from_static(
                                    b"event: response.completed\ndata: {}\n\n",
                                )))
                                .unwrap(),
                        )
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let dialer = Arc::new(ClusterDirectDialer::new());
        dialer.upsert_link(ClusterDirectLinkConfig {
            node_id: CompactString::const_new("node-codex-1"),
            address: gate_addr.ip().to_string(),
            port: gate_addr.port(),
            token: gate_tok,
            cert_sha256: pin,
        });
        dialer.register_vm_node("codex-remote-1", "node-codex-1");

        let client = CodexUdsClient::new(
            std::env::temp_dir(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_direct_dialer(dialer);

        let env = sample_codex_envelope();

        // Remote slot -> TLS 1.3 direct gate
        let remote_vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("codex-remote-1"),
            node_key: CompactString::const_new("codex_vm:codex-remote-1"),
            kernel_socket: Some(local_sock.clone()),
            ..Default::default()
        };
        let mut resp_remote = client
            .dispatch_responses(
                &remote_vm,
                &env,
                false,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .unwrap();
        assert_eq!(resp_remote.headers.get("x-codex-via").unwrap(), "gate");
        let _ = resp_remote.body.collect_bounded(4096).await.unwrap();
        assert_eq!(gate_hits.load(Ordering::SeqCst), 1);
        assert_eq!(uds_hits.load(Ordering::SeqCst), 0);

        // Local slot (no `node_id`) -> local UnixStream
        let local_vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("codex-local-1"),
            node_key: CompactString::const_new("codex_vm:codex-local-1"),
            kernel_socket: Some(local_sock.clone()),
            ..Default::default()
        };
        let mut resp_local = client
            .dispatch_responses(
                &local_vm,
                &env,
                false,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .unwrap();
        assert_eq!(resp_local.headers.get("x-codex-via").unwrap(), "uds");
        let _ = resp_local.body.collect_bounded(4096).await.unwrap();
        assert_eq!(uds_hits.load(Ordering::SeqCst), 1);

        gate_task.abort();
        uds_task.abort();
        let _ = std::fs::remove_file(&local_sock);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn checkout_or_dial_drops_dashmap_guard_before_awaiting_sender_ready() {
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let mut sock_path = std::env::temp_dir().join(format!("cl-{short_id}.s"));
        if sock_path.as_os_str().len() >= 100 {
            sock_path = PathBuf::from("/tmp").join(format!("cl-{short_id}.s"));
        }
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (body_release_tx, body_release_rx) = tokio::sync::oneshot::channel::<()>();
        let srv_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let rx_slot = std::sync::Mutex::new(Some(body_release_rx));
            let svc = service_fn(move |_req: Request<Incoming>| {
                let maybe_rx = rx_slot.lock().unwrap().take();
                async move {
                    let stream = futures_util::stream::once(async move {
                        if let Some(rx) = maybe_rx {
                            let _ = rx.await;
                        }
                        Ok::<_, Infallible>(hyper::body::Frame::data(Bytes::from_static(
                            b"event: response.completed\ndata: {}\n\n",
                        )))
                    });
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .body(http_body_util::StreamBody::new(stream))
                            .unwrap(),
                    )
                }
            });
            let _ = srv_http1::Builder::new()
                .serve_connection(TokioIo::new(stream), svc)
                .await;
        });

        let client = Arc::new(CodexUdsClient::new(
            std::env::temp_dir(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        ));

        let raw_stream = UnixStream::connect(&sock_path).await.unwrap();
        let (mut sender, conn) = http1::Builder::new()
            .handshake(TokioIo::new(raw_stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let first_req = Request::builder()
            .method(Method::POST)
            .uri("/internal/v1/codex/responses")
            .header(HOST, "localhost")
            .header(CONTENT_LENGTH, "2")
            .body(Full::new(Bytes::from_static(b"{}")))
            .unwrap();
        let first_resp = sender.send_request(first_req).await.unwrap();
        // Put the in-flight HTTP/1.1 sender into the pool so `checkout_or_dial` suspends on `ready().await`.
        client.return_sender(&sock_path, sender);

        let client_checkout = Arc::clone(&client);
        let sock_checkout = sock_path.clone();
        let checkout_fut = async move {
            let mut checked_out = client_checkout
                .checkout_or_dial(&sock_checkout)
                .await
                .unwrap();
            assert!(checked_out.ready().await.is_ok());
        };

        let client_contend = Arc::clone(&client);
        let sock_contend = sock_path.clone();
        let contend_fut = async move {
            tokio::task::yield_now().await;
            // Must not deadlock on DashMap shard lock while `checkout_or_dial` awaits `sender.ready()`.
            assert!(client_contend.pool.get_mut(&sock_contend).is_some());
            let _ = body_release_tx.send(());
            let _ = first_resp.into_body().collect().await.unwrap();
        };

        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(checkout_fut, contend_fut);
        })
        .await
        .expect("pool access deadlocked while checkout_or_dial awaited sender.ready()");

        srv_task.abort();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[tokio::test]
    async fn codex_uds_discovers_shared_abi2_daemon_and_injects_account_generation() {
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let project_root = PathBuf::from("/tmp").join(format!("cxsh-{short_id}"));
        let run_dir = project_root.join("vms").join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        let shared_sock = run_dir.join("codex-shared-kernel.sock");
        let _ = std::fs::remove_file(&shared_sock);
        let shared_token = "shared-secret-tok-1234";
        std::fs::write(
            run_dir.join("codex-shared-kernel.json"),
            serde_json::json!({
                "socket_path": shared_sock.to_string_lossy(),
                "internal_token": shared_token,
                "max_accounts": 1024
            })
            .to_string(),
        )
        .unwrap();

        let accounts_hits = Arc::new(AtomicUsize::new(0));
        let post_hits = Arc::new(AtomicUsize::new(0));
        let listener = UnixListener::bind(&shared_sock).unwrap();
        let srv_accounts_hits = Arc::clone(&accounts_hits);
        let srv_post_hits = Arc::clone(&post_hits);
        let srv_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acc_hits = Arc::clone(&srv_accounts_hits);
                let p_hits = Arc::clone(&srv_post_hits);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let acc_hits = Arc::clone(&acc_hits);
                        let p_hits = Arc::clone(&p_hits);
                        async move {
                            let tok = req
                                .headers()
                                .get("x-kin-internal-token")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("");
                            if tok != shared_token {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::UNAUTHORIZED)
                                        .body(Full::new(Bytes::from_static(b"unauthorized")))
                                        .unwrap(),
                                );
                            }
                            if req.method() == Method::GET
                                && req.uri().path() == "/internal/v1/accounts"
                            {
                                acc_hits.fetch_add(1, Ordering::SeqCst);
                                let body = serde_json::json!({
                                    "registry_state": "ready",
                                    "accounts": [
                                        {"ref": "vm-codex-01", "env_generation": 3, "state": "ready"}
                                    ]
                                })
                                .to_string();
                                return Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap());
                            }
                            p_hits.fetch_add(1, Ordering::SeqCst);
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let parsed: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                            let acct_ref = parsed["account"]["ref"].as_str().unwrap_or("");
                            let env_gen = parsed["account"]["env_generation"].as_u64().unwrap_or(0);
                            assert_eq!(acct_ref, "vm-codex-01");
                            assert_eq!(env_gen, 3);
                            Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("x-codex-via", "shared-abi2")
                                .body(Full::new(Bytes::from_static(
                                    b"event: response.completed\ndata: {}\n\n",
                                )))
                                .unwrap())
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        struct EmptyTokenFleet;
        impl FleetSnapshotStore for EmptyTokenFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                vec![]
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
                std::fs::read_to_string(path)
                    .map(Arc::from)
                    .map_err(|e| StoreError::NotFound(e.to_string()))
            }
        }

        let client = CodexUdsClient::new(
            project_root.clone(),
            Arc::new(EmptyTokenFleet),
            Arc::new(ApiDirectClient::default()),
        );
        // Simulate real production state: `vm.kernel_socket` points to nonexistent per-slot path,
        // and `envelope.account` is `None`.
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-codex-01"),
            node_key: CompactString::const_new("codex_vm:vm-codex-01"),
            kernel_socket: Some(project_root.join("vms/vm-codex-01/run/kernel.sock")),
            ..Default::default()
        };
        let mut env = sample_codex_envelope();
        env.account = None;

        let mut resp1 = client
            .dispatch_responses(
                &vm,
                &env,
                false,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("first shared dispatch should succeed");
        assert_eq!(resp1.status, StatusCode::OK);
        assert_eq!(resp1.headers.get("x-codex-via").unwrap(), "shared-abi2");
        let _ = resp1.body.collect_bounded(4096).await.unwrap();

        // Second call reuses cached generation (GET /internal/v1/accounts still called once).
        let mut resp2 = client
            .dispatch_responses(
                &vm,
                &env,
                false,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("second shared dispatch should succeed");
        assert_eq!(resp2.status, StatusCode::OK);
        let _ = resp2.body.collect_bounded(4096).await.unwrap();
        assert_eq!(accounts_hits.load(Ordering::SeqCst), 1);
        assert_eq!(post_hits.load(Ordering::SeqCst), 2);

        srv_task.abort();
        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[tokio::test]
    async fn codex_uds_retries_safe_409_generation_mismatch_only_when_upstream_sent_zero() {
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let project_root = PathBuf::from("/tmp").join(format!("cx409-{short_id}"));
        let run_dir = project_root.join("vms").join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        let shared_sock = run_dir.join("codex-shared-kernel.sock");
        let _ = std::fs::remove_file(&shared_sock);
        std::fs::write(run_dir.join("codex-shared-kernel.token"), "tok-409\n").unwrap();

        let live_gen = Arc::new(AtomicUsize::new(1));
        let post_attempts = Arc::new(AtomicUsize::new(0));
        let listener = UnixListener::bind(&shared_sock).unwrap();
        let srv_gen = Arc::clone(&live_gen);
        let srv_posts = Arc::clone(&post_attempts);
        let srv_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let lg = Arc::clone(&srv_gen);
                let pa = Arc::clone(&srv_posts);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let lg = Arc::clone(&lg);
                        let pa = Arc::clone(&pa);
                        async move {
                            if req.method() == Method::GET
                                && req.uri().path() == "/internal/v1/accounts"
                            {
                                let g = lg.load(Ordering::SeqCst);
                                let body = serde_json::json!({
                                    "accounts": [{"ref": "vm-01", "env_generation": g}]
                                })
                                .to_string();
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .body(Full::new(Bytes::from(body)))
                                        .unwrap(),
                                );
                            }
                            let attempt = pa.fetch_add(1, Ordering::SeqCst) + 1;
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let parsed: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                            let got_gen = parsed["account"]["env_generation"].as_u64().unwrap_or(0);
                            if attempt == 1 {
                                assert_eq!(got_gen, 1);
                                // Bump generation on the daemon and return safe 409 (x-kin-upstream-sent: 0).
                                lg.store(2, Ordering::SeqCst);
                                return Ok(Response::builder()
                                    .status(StatusCode::CONFLICT)
                                    .header("x-kin-upstream-sent", "0")
                                    .body(Full::new(Bytes::from_static(
                                        br#"{"error":{"code":"account_generation_mismatch"}}"#,
                                    )))
                                    .unwrap());
                            }
                            if attempt == 2 {
                                assert_eq!(got_gen, 2);
                                return Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from_static(b"ok-after-refresh")))
                                    .unwrap());
                            }
                            // Attempt 3: unsafe 409 (x-kin-upstream-sent: 1) -> must NOT retry!
                            lg.store(3, Ordering::SeqCst);
                            Ok(Response::builder()
                                .status(StatusCode::CONFLICT)
                                .header("x-kin-upstream-sent", "1")
                                .body(Full::new(Bytes::from_static(
                                    br#"{"error":{"code":"account_generation_mismatch"}}"#,
                                )))
                                .unwrap())
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        struct FsFleet;
        impl FleetSnapshotStore for FsFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                vec![]
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
                std::fs::read_to_string(path)
                    .map(Arc::from)
                    .map_err(|e| StoreError::NotFound(e.to_string()))
            }
        }

        let client = CodexUdsClient::new(
            project_root.clone(),
            Arc::new(FsFleet),
            Arc::new(ApiDirectClient::default()),
        );
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-01"),
            node_key: CompactString::const_new("codex_vm:vm-01"),
            ..Default::default()
        };
        let mut env = sample_codex_envelope();
        env.account = None;

        // Safe 409 (upstream_sent=0) -> auto-refreshes gen 1->2 and succeeds!
        let mut resp = client
            .dispatch_responses(
                &vm,
                &env,
                false,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .unwrap();
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(
            resp.body.collect_bounded(1024).await.unwrap(),
            Bytes::from_static(b"ok-after-refresh")
        );
        assert_eq!(post_attempts.load(Ordering::SeqCst), 2);

        // Unsafe 409 (upstream_sent=1) -> strictly NO retry, returns 409 with preserved body!
        let mut resp_unsafe = client
            .dispatch_responses(
                &vm,
                &env,
                false,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .unwrap();
        assert_eq!(resp_unsafe.status, StatusCode::CONFLICT);
        assert_eq!(post_attempts.load(Ordering::SeqCst), 3);
        let body_unsafe = resp_unsafe.body.collect_bounded(1024).await.unwrap();
        assert!(
            std::str::from_utf8(&body_unsafe)
                .unwrap()
                .contains("account_generation_mismatch")
        );

        srv_task.abort();
        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[tokio::test]
    async fn shared_codex_unregistered_account_pre_send_404_recovers_or_triggers_transport_failover()
     {
        use http::Response;
        use hyper::server::conn::http1 as srv_http1;
        use hyper::service::service_fn;
        use std::convert::Infallible;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let project_root =
            std::env::temp_dir().join(format!("kin-codex-unreg-{}", uuid::Uuid::new_v4().simple()));
        let run_dir = project_root.join("vms").join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        let sock_path = run_dir.join("codex-shared-kernel.sock");
        std::fs::write(
            run_dir.join("codex-shared-kernel.json"),
            r#"{"internal_token":"tok-shared-unreg"}"#,
        )
        .unwrap();

        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        let stage = Arc::new(AtomicUsize::new(0));
        let stage_srv = Arc::clone(&stage);

        let srv_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let st = Arc::clone(&stage_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let st = Arc::clone(&st);
                        async move {
                            if req.method() == Method::GET
                                && req.uri().path() == "/internal/v1/accounts"
                            {
                                let cur = st.load(Ordering::SeqCst);
                                // Stage 1: vm-transient has finished reconciling; vm-missing is still absent.
                                let body = if cur >= 1 {
                                    r#"{"accounts":[{"ref":"vm-transient","env_generation":3}]}"#
                                } else {
                                    r#"{"accounts":[]}"#
                                };
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .body(Full::new(Bytes::from_static(body.as_bytes())))
                                        .unwrap(),
                                );
                            }
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let val: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                            let acct = val["account"]["ref"].as_str().unwrap_or("");
                            let env_gen = val["account"]["env_generation"].as_u64().unwrap_or(0);
                            if acct == "vm-transient" {
                                let cur = st.fetch_add(1, Ordering::SeqCst);
                                if cur == 0 {
                                    return Ok(Response::builder()
                                        .status(StatusCode::NOT_FOUND)
                                        .header("x-kin-upstream-sent", "0")
                                        .body(Full::new(Bytes::from_static(
                                            br#"{"ok":false,"error":{"type":"not_found_error","code":"account_not_found","message":"account not registered"}}"#,
                                        )))
                                        .unwrap());
                                }
                                assert_eq!(env_gen, 3);
                                return Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from_static(b"ok-after-reconcile")))
                                    .unwrap());
                            }
                            if acct == "vm-missing" {
                                return Ok(Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .header("x-kin-upstream-sent", "0")
                                    .body(Full::new(Bytes::from_static(
                                        br#"{"ok":false,"error":{"type":"not_found_error","code":"account_not_found","message":"account not registered"}}"#,
                                    )))
                                    .unwrap());
                            }
                            // Upstream-sent=1 404 (e.g. OpenAI model_not_found) -> must pass through verbatim!
                            Ok(Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .header("x-kin-upstream-sent", "1")
                                .body(Full::new(Bytes::from_static(
                                    br#"{"error":{"code":"model_not_found","message":"upstream 404"}}"#,
                                )))
                                .unwrap())
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        struct SimpleFleet;
        impl FleetSnapshotStore for SimpleFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                vec![]
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
                std::fs::read_to_string(path)
                    .map(Arc::from)
                    .map_err(|e| StoreError::NotFound(e.to_string()))
            }
        }

        let client = CodexUdsClient::new(
            project_root.clone(),
            Arc::new(SimpleFleet),
            Arc::new(ApiDirectClient::default()),
        );
        let mut env = sample_codex_envelope();
        env.account = None;

        // 1) Transient startup reconcile race recovers transparently on single re-probe.
        let vm_transient = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-transient"),
            node_key: CompactString::const_new("codex_vm:vm-transient"),
            ..Default::default()
        };
        let mut resp_ok = client
            .dispatch_responses(
                &vm_transient,
                &env,
                false,
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .expect("transient unregistered account should recover after reconcile");
        assert_eq!(resp_ok.status, StatusCode::OK);
        assert_eq!(
            resp_ok.body.collect_bounded(1024).await.unwrap(),
            Bytes::from_static(b"ok-after-reconcile")
        );

        // 2) Persistently unregistered account surfaces UpstreamTransportKind::Connect for slot failover.
        let vm_missing = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-missing"),
            node_key: CompactString::const_new("codex_vm:vm-missing"),
            ..Default::default()
        };
        let err = client
            .dispatch_responses(
                &vm_missing,
                &env,
                false,
                Duration::from_millis(200),
                Duration::from_secs(1),
            )
            .await
            .err()
            .expect("unregistered account must surface pre-send transport error for failover");
        assert!(
            matches!(
                err,
                GatewayError::Upstream(ref msg) if msg.contains("not registered yet")
            ),
            "expected GatewayError::Upstream(not registered yet), got: {err:?}"
        );

        // 3) Upstream 404 (`x-kin-upstream-sent: 1`) is preserved verbatim without retry or transport conversion.
        let vm_upstream_404 = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-upstream-404"),
            node_key: CompactString::const_new("codex_vm:vm-upstream-404"),
            ..Default::default()
        };
        let mut resp_404 = client
            .dispatch_responses(
                &vm_upstream_404,
                &env,
                false,
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .expect("upstream 404 must pass through");
        assert_eq!(resp_404.status, StatusCode::NOT_FOUND);
        let body_404 = resp_404.body.collect_bounded(1024).await.unwrap();
        assert!(
            std::str::from_utf8(&body_404)
                .unwrap()
                .contains("model_not_found")
        );

        srv_task.abort();
        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[tokio::test]
    async fn codex_uds_file_upload_abi1_abi2_capability_gate_and_409_retry() {
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let project_root = PathBuf::from("/tmp").join(format!("cxfile-{short_id}"));
        let run_dir = project_root.join("vms").join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        let shared_sock = run_dir.join("codex-shared-kernel.sock");
        let _ = std::fs::remove_file(&shared_sock);
        std::fs::write(run_dir.join("codex-shared-kernel.token"), "tok-files\n").unwrap();

        let advertise_files = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let live_gen = Arc::new(AtomicUsize::new(1));
        let upload_hits = Arc::new(AtomicUsize::new(0));
        let listener = UnixListener::bind(&shared_sock).unwrap();

        let srv_adv = Arc::clone(&advertise_files);
        let srv_gen = Arc::clone(&live_gen);
        let srv_hits = Arc::clone(&upload_hits);
        let srv_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let adv = Arc::clone(&srv_adv);
                let lg = Arc::clone(&srv_gen);
                let uh = Arc::clone(&srv_hits);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let adv = Arc::clone(&adv);
                        let lg = Arc::clone(&lg);
                        let uh = Arc::clone(&uh);
                        async move {
                            let path = req.uri().path().to_owned();
                            if req.method() == Method::GET && path == "/internal/v1/describe" {
                                let caps = if adv.load(Ordering::SeqCst) {
                                    serde_json::json!([
                                        "responses",
                                        "files_upload",
                                        "realtime_calls"
                                    ])
                                } else {
                                    serde_json::json!(["responses"])
                                };
                                let body = serde_json::json!({
                                    "abi": 2,
                                    "kernel": "kin-codex-kernel",
                                    "capabilities": caps
                                })
                                .to_string();
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .body(Full::new(Bytes::from(body)))
                                        .unwrap(),
                                );
                            }
                            if req.method() == Method::GET && path == "/internal/v1/accounts" {
                                let g = lg.load(Ordering::SeqCst);
                                let body = serde_json::json!({
                                    "accounts": [{"ref": "vm-f1", "env_generation": g, "binding_generation": 42}]
                                })
                                .to_string();
                                return Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap());
                            }
                            assert_eq!(path, "/internal/v1/accounts/vm-f1/files");
                            let hit = uh.fetch_add(1, Ordering::SeqCst) + 1;
                            let ct = req
                                .headers()
                                .get("content-type")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            if !ct.starts_with("application/json") {
                                assert_eq!(
                                    req.headers().get("x-kin-file-name").unwrap(),
                                    "voice.wav"
                                );
                                assert_eq!(req.headers().get("x-kin-use-case").unwrap(), "codex");
                                assert_eq!(
                                    req.headers().get("x-kin-account-ref").unwrap(),
                                    "vm-f1"
                                );
                                assert_eq!(
                                    req.headers().get("x-kin-binding-generation").unwrap(),
                                    "42"
                                );
                                let got_gen: usize = req
                                    .headers()
                                    .get("x-kin-env-generation")
                                    .unwrap()
                                    .to_str()
                                    .unwrap()
                                    .parse()
                                    .unwrap();
                                if hit == 1 {
                                    assert_eq!(got_gen, 1);
                                    lg.store(2, Ordering::SeqCst);
                                    return Ok(Response::builder()
                                        .status(StatusCode::CONFLICT)
                                        .header("x-kin-upstream-sent", "0")
                                        .body(Full::new(Bytes::from_static(
                                            br#"{"error":{"code":"account_generation_mismatch"}}"#,
                                        )))
                                        .unwrap());
                                }
                                assert_eq!(got_gen, 2);
                            } else {
                                let raw = req.into_body().collect().await.unwrap().to_bytes();
                                let val: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                                assert_eq!(val["account"]["ref"], "vm-f1");
                                assert_eq!(val["account"]["env_generation"], 2);
                                assert_eq!(val["account"]["binding_generation"], 42);
                            }
                            Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .header("x-kin-upstream-sent", "1")
                                .body(Full::new(Bytes::from_static(
                                    br#"{"file_id":"file_uds_1","uri":"sediment://file_uds_1","download_url":"https://example.invalid/d","file_name":"voice.wav","file_size_bytes":4}"#,
                                )))
                                .unwrap())
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        struct FsFleet;
        impl FleetSnapshotStore for FsFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                vec![]
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
                std::fs::read_to_string(path)
                    .map(Arc::from)
                    .map_err(|e| StoreError::NotFound(e.to_string()))
            }
        }

        let client = CodexUdsClient::new(
            project_root.clone(),
            Arc::new(FsFleet),
            Arc::new(ApiDirectClient::default()),
        );
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-f1"),
            node_key: CompactString::const_new("codex_vm:vm-f1"),
            ..Default::default()
        };

        // 1) Kernel missing `files_upload` capability -> explicit UnsupportedCapability, 0 upload hits!
        let err = client
            .dispatch_file_upload(
                &vm,
                CodexFileUploadRequest {
                    account_ref: "vm-f1".to_owned(),
                    env_generation: None,
                    binding_generation: None,
                    request_id: Some("req-cap".to_owned()),
                    payload: CodexFileUploadPayload::Raw {
                        bytes: Bytes::from_static(b"RIFF"),
                        content_type: Some("audio/wav".to_owned()),
                        file_name: "voice.wav".to_owned(),
                        use_case: Some("codex".to_owned()),
                    },
                },
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .err()
            .expect("must fail when files_upload capability is absent");
        assert!(matches!(
            err,
            CodexKernelFeatureError::UnsupportedCapability {
                capability: "files_upload",
                ..
            }
        ));
        assert_eq!(upload_hits.load(Ordering::SeqCst), 0);

        // 2) Enable capability -> raw binary upload hits 409 generation mismatch (sent=0), refreshes 1->2, succeeds!
        advertise_files.store(true, Ordering::SeqCst);
        client.invalidate_capability_cache();
        let mut out = client
            .dispatch_file_upload(
                &vm,
                CodexFileUploadRequest {
                    account_ref: "vm-f1".to_owned(),
                    env_generation: None,
                    binding_generation: None,
                    request_id: Some("req-raw".to_owned()),
                    payload: CodexFileUploadPayload::Raw {
                        bytes: Bytes::from_static(b"RIFF"),
                        content_type: Some("audio/wav".to_owned()),
                        file_name: "voice.wav".to_owned(),
                        use_case: Some("codex".to_owned()),
                    },
                },
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .expect("raw upload should succeed after safe 409 retry");
        assert_eq!(out.response.status, StatusCode::OK);
        assert_eq!(out.env_generation, 2);
        assert_eq!(out.binding_generation, Some(42));
        let raw_body = out.response.body.collect_bounded(4096).await.unwrap();
        assert!(String::from_utf8_lossy(&raw_body).contains("file_uds_1"));
        assert_eq!(upload_hits.load(Ordering::SeqCst), 2);

        // 3) JSON payload upload also injects account + env_generation + binding_generation
        let out_json = client
            .dispatch_file_upload(
                &vm,
                CodexFileUploadRequest {
                    account_ref: "vm-f1".to_owned(),
                    env_generation: None,
                    binding_generation: None,
                    request_id: Some("req-json".to_owned()),
                    payload: CodexFileUploadPayload::Json(serde_json::json!({
                        "file_name": "voice.wav",
                        "content_base64": "UklGRg=="
                    })),
                },
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .expect("json upload should succeed");
        assert_eq!(out_json.response.status, StatusCode::OK);
        assert_eq!(upload_hits.load(Ordering::SeqCst), 3);

        // 4) ABI 1 single-account socket routes to `/internal/v1/codex/files`
        let abi1_sock = project_root.join("abi1-codex.sock");
        let _ = std::fs::remove_file(&abi1_sock);
        let abi1_listener = UnixListener::bind(&abi1_sock).unwrap();
        let abi1_hits = Arc::new(AtomicUsize::new(0));
        let srv_abi1_hits = Arc::clone(&abi1_hits);
        let abi1_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = abi1_listener.accept().await {
                let h = Arc::clone(&srv_abi1_hits);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let h = Arc::clone(&h);
                        async move {
                            let path = req.uri().path().to_owned();
                            if req.method() == Method::GET && path == "/internal/v1/describe" {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .body(Full::new(Bytes::from_static(
                                            br#"{"abi":1,"capabilities":["responses","files_upload"]}"#,
                                        )))
                                        .unwrap(),
                                );
                            }
                            assert_eq!(path, "/internal/v1/codex/files");
                            assert_eq!(req.headers().get("x-kin-file-name").unwrap(), "single.wav");
                            assert!(req.headers().get("x-kin-account-ref").is_none());
                            h.fetch_add(1, Ordering::SeqCst);
                            Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("x-kin-upstream-sent", "1")
                                .body(Full::new(Bytes::from_static(
                                    br#"{"file_id":"file_abi1","uri":"sediment://file_abi1","download_url":"https://example.invalid/1","file_name":"single.wav","file_size_bytes":4}"#,
                                )))
                                .unwrap())
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        let abi1_vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-abi1"),
            node_key: CompactString::const_new("codex_vm:vm-abi1"),
            kernel_socket: Some(abi1_sock),
            ..Default::default()
        };
        let out_abi1 = client
            .dispatch_file_upload(
                &abi1_vm,
                CodexFileUploadRequest {
                    account_ref: "vm-abi1".to_owned(),
                    env_generation: None,
                    binding_generation: None,
                    request_id: Some("req-abi1".to_owned()),
                    payload: CodexFileUploadPayload::Raw {
                        bytes: Bytes::from_static(b"RIFF"),
                        content_type: Some("audio/wav".to_owned()),
                        file_name: "single.wav".to_owned(),
                        use_case: None,
                    },
                },
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .expect("ABI 1 file upload should route to /internal/v1/codex/files");
        assert_eq!(out_abi1.response.status, StatusCode::OK);
        assert_eq!(abi1_hits.load(Ordering::SeqCst), 1);
        abi1_srv.abort();

        srv_task.abort();
        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[tokio::test]
    async fn codex_uds_realtime_create_sideband_ws_and_hangup_with_capability_gate() {
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let project_root = PathBuf::from("/tmp").join(format!("cxrt-{short_id}"));
        let run_dir = project_root.join("vms").join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        let shared_sock = run_dir.join("codex-shared-kernel.sock");
        let _ = std::fs::remove_file(&shared_sock);
        std::fs::write(run_dir.join("codex-shared-kernel.token"), "tok-rt\n").unwrap();

        let advertise_rt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let listener = UnixListener::bind(&shared_sock).unwrap();

        let srv_adv = Arc::clone(&advertise_rt);
        let srv_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let adv = Arc::clone(&srv_adv);
                tokio::spawn(async move {
                    let svc = service_fn(move |mut req: Request<Incoming>| {
                        let adv = Arc::clone(&adv);
                        async move {
                            let path = req.uri().path().to_owned();
                            let query = req.uri().query().unwrap_or("").to_owned();
                            if req.method() == Method::GET && path == "/internal/v1/describe" {
                                let caps = if adv.load(Ordering::SeqCst) {
                                    serde_json::json!(["responses", "realtime_calls"])
                                } else {
                                    serde_json::json!(["responses"])
                                };
                                let body = serde_json::json!({
                                    "abi": 2,
                                    "kernel": "kin-codex-kernel",
                                    "capabilities": caps
                                })
                                .to_string();
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .body(Full::new(Bytes::from(body)))
                                        .unwrap(),
                                );
                            }
                            if req.method() == Method::GET && path == "/internal/v1/accounts" {
                                return Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from_static(
                                        br#"{"accounts":[{"ref":"vm-r1","env_generation":5,"binding_generation":9}]}"#,
                                    )))
                                    .unwrap());
                            }
                            if req.method() == Method::POST
                                && path == "/internal/v1/accounts/vm-r1/realtime/calls"
                            {
                                assert_eq!(query, "intent=quicksilver&architecture=avas");
                                assert_eq!(
                                    req.headers().get("x-kin-account-ref").unwrap(),
                                    "vm-r1"
                                );
                                assert_eq!(req.headers().get("x-kin-env-generation").unwrap(), "5");
                                assert_eq!(
                                    req.headers().get("x-kin-binding-generation").unwrap(),
                                    "9"
                                );
                                return Ok(Response::builder()
                                    .status(StatusCode::CREATED)
                                    .header("content-type", "application/sdp")
                                    .header("location", "/v1/realtime/calls/rtc_uds_42")
                                    .header("x-kin-realtime-call-id", "rtc_uds_42")
                                    .header("x-kin-upstream-sent", "1")
                                    .body(Full::new(Bytes::from_static(b"v=0\r\ns=answer\r\n")))
                                    .unwrap());
                            }
                            if req.method() == Method::GET
                                && path == "/internal/v1/codex/realtime/calls/rtc_uds_42/sideband"
                            {
                                assert_eq!(query, "style=realtime_calls");
                                assert_eq!(
                                    req.headers().get("x-kin-binding-generation").unwrap(),
                                    "9"
                                );
                                let on_upg = hyper::upgrade::on(&mut req);
                                tokio::spawn(async move {
                                    if let Ok(upgraded) = on_upg.await {
                                        let mut io = TokioIo::new(upgraded);
                                        let mut buf = [0u8; 64];
                                        if let Ok(n) = io.read(&mut buf).await {
                                            let _ = io.write_all(&buf[..n]).await;
                                            let _ = io.flush().await;
                                        }
                                    }
                                });
                                return Ok(Response::builder()
                                    .status(StatusCode::SWITCHING_PROTOCOLS)
                                    .header("upgrade", "websocket")
                                    .header("connection", "Upgrade")
                                    .header("sec-websocket-accept", "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
                                    .body(Full::new(Bytes::new()))
                                    .unwrap());
                            }
                            if req.method() == Method::POST
                                && path == "/internal/v1/codex/realtime/calls/rtc_uds_42/hangup"
                            {
                                assert_eq!(
                                    req.headers().get("x-kin-account-ref").unwrap(),
                                    "vm-r1"
                                );
                                return Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from_static(br#"{"ok":true}"#)))
                                    .unwrap());
                            }
                            Ok(Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(Full::new(Bytes::new()))
                                .unwrap())
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .with_upgrades()
                        .await;
                });
            }
        });

        struct FsFleet;
        impl FleetSnapshotStore for FsFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                vec![]
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
                std::fs::read_to_string(path)
                    .map(Arc::from)
                    .map_err(|e| StoreError::NotFound(e.to_string()))
            }
        }

        let client = CodexUdsClient::new(
            project_root.clone(),
            Arc::new(FsFleet),
            Arc::new(ApiDirectClient::default()),
        );
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-r1"),
            node_key: CompactString::const_new("codex_vm:vm-r1"),
            ..Default::default()
        };

        // 1) Missing capability -> UnsupportedCapability
        let err = client
            .dispatch_realtime_create_call(
                &vm,
                CodexRealtimeCreateRequest {
                    account_ref: "vm-r1".to_owned(),
                    env_generation: None,
                    binding_generation: None,
                    request_id: Some("rt-1".to_owned()),
                    query: Some("intent=quicksilver&architecture=avas".to_owned()),
                    content_type: "application/sdp".to_owned(),
                    body: Bytes::from_static(b"v=0\r\n"),
                    extra_headers: HeaderMap::new(),
                },
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .err()
            .expect("must fail when realtime_calls capability is absent");
        assert!(matches!(
            err,
            CodexKernelFeatureError::UnsupportedCapability {
                capability: "realtime_calls",
                ..
            }
        ));

        // 2) Enable capability -> create call -> sideband WS upgrade echo -> hangup
        advertise_rt.store(true, Ordering::SeqCst);
        client.invalidate_capability_cache();
        let mut created = client
            .dispatch_realtime_create_call(
                &vm,
                CodexRealtimeCreateRequest {
                    account_ref: "vm-r1".to_owned(),
                    env_generation: None,
                    binding_generation: None,
                    request_id: Some("rt-2".to_owned()),
                    query: Some("intent=quicksilver&architecture=avas".to_owned()),
                    content_type: "application/sdp".to_owned(),
                    body: Bytes::from_static(b"v=0\r\n"),
                    extra_headers: HeaderMap::new(),
                },
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .expect("realtime create should succeed");
        assert_eq!(created.response.status, StatusCode::CREATED);
        assert_eq!(created.call_id.as_deref(), Some("rtc_uds_42"));
        assert_eq!(created.env_generation, 5);
        assert_eq!(created.binding_generation, Some(9));
        let _ = created.response.body.collect_bounded(1024).await.unwrap();

        let sideband = client
            .connect_realtime_sideband(
                &vm,
                CodexRealtimeSidebandRequest {
                    call_id: "rtc_uds_42".to_owned(),
                    style: CodexSidebandStyle::RealtimeCalls,
                    account_ref: Some("vm-r1".to_owned()),
                    env_generation: Some(5),
                    binding_generation: Some(9),
                    request_id: Some("rt-sb".to_owned()),
                    sec_websocket_key: "dGhlIHNhbXBsZSBub25jZQ==".to_owned(),
                    sec_websocket_protocol: None,
                    extra_headers: HeaderMap::new(),
                },
                Duration::from_secs(2),
            )
            .await
            .expect("sideband upgrade should succeed");
        let CodexRealtimeSidebandOutcome::Upgraded {
            headers,
            on_upgrade,
        } = sideband
        else {
            panic!("expected 101 Upgraded");
        };
        assert_eq!(
            headers.get("sec-websocket-accept").unwrap(),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        let upgraded = on_upgrade.await.expect("UDS upgrade should complete");
        let mut io = TokioIo::new(upgraded);
        io.write_all(b"ping-frame").await.unwrap();
        let mut echoed = [0u8; 10];
        io.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ping-frame");

        let mut hang = client
            .dispatch_realtime_hangup(
                &vm,
                CodexRealtimeHangupRequest {
                    call_id: "rtc_uds_42".to_owned(),
                    account_ref: Some("vm-r1".to_owned()),
                    env_generation: Some(5),
                    binding_generation: Some(9),
                    request_id: Some("rt-hang".to_owned()),
                    content_type: Some("application/json".to_owned()),
                    body: Bytes::from_static(b"{}"),
                },
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .expect("hangup should succeed");
        assert_eq!(hang.status, StatusCode::OK);
        let _ = hang.body.collect_bounded(1024).await.unwrap();

        srv_task.abort();
        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[test]
    fn codex_file_and_realtime_registries_enforce_tenant_isolation_ttl_and_seq_safety() {
        let file_reg = CodexFileOwnershipRegistry::new(Duration::from_secs(60), 2);
        let own_a = CodexFileOwnership {
            api_key_id: CompactString::const_new("key-a"),
            node_key: NodeKey::from("codex_vm:vm-a"),
            node_id: CompactString::const_new("vm-a"),
            account_ref: CompactString::const_new("vm-a"),
            env_generation: 2,
            binding_generation: Some(7),
        };
        file_reg.record("sediment://file_1", own_a.clone());
        assert_eq!(
            file_reg.lookup_checked("file_1", "key-a"),
            CodexFileLookupResult::Owned(own_a.clone())
        );
        assert_eq!(
            file_reg.lookup_checked("sediment://file_1", "key-b"),
            CodexFileLookupResult::ForbiddenOwner
        );
        assert_eq!(
            file_reg.lookup_checked("file_unknown", "key-a"),
            CodexFileLookupResult::NotTracked
        );

        let extracted = extract_referenced_file_ids(&serde_json::json!({
            "input": [
                {"role": "user", "content": [
                    {"type": "input_audio", "file_id": "file_a"},
                    {"type": "input_image", "image_url": "sediment://file_img"},
                    {"type": "input_file", "file_id": "file_pdf"}
                ]},
                {"type": "function_call_output", "output": [
                    {"type": "input_audio", "file_id": "file_tool_audio"}
                ]}
            ],
            "messages": [
                {"role": "user", "content": [
                    {"type": "file", "file": {"file_id": "file_chat"}}
                ]}
            ]
        }));
        assert_eq!(
            extracted,
            vec![
                "file_a",
                "file_img",
                "file_pdf",
                "file_tool_audio",
                "file_chat"
            ]
        );

        let rt_reg = CodexRealtimeCallRegistry::new(Duration::from_secs(60), 4);
        let seq1 = rt_reg
            .register(
                "rtc_same",
                CompactString::const_new("key-a"),
                NodeKey::from("codex_vm:vm-a"),
                CompactString::const_new("vm-a"),
                CompactString::const_new("vm-a"),
                3,
                Some(11),
            )
            .unwrap();
        assert_eq!(
            rt_reg.lookup_checked("rtc_same", "key-b"),
            CodexRealtimeLookupResult::ForbiddenOwner
        );
        assert!(matches!(
            rt_reg.lookup_checked("rtc_same", "key-a"),
            CodexRealtimeLookupResult::Owned(ref b) if b.binding_generation == Some(11)
        ));
        // Re-registering same call_id bumps seq; stale seq1 removal must NOT wipe the new entry!
        let seq2 = rt_reg
            .register(
                "rtc_same",
                CompactString::const_new("key-a"),
                NodeKey::from("codex_vm:vm-b"),
                CompactString::const_new("vm-b"),
                CompactString::const_new("vm-b"),
                4,
                Some(12),
            )
            .unwrap();
        assert!(!rt_reg.remove_if_seq("rtc_same", seq1));
        assert!(matches!(
            rt_reg.lookup_checked("rtc_same", "key-a"),
            CodexRealtimeLookupResult::Owned(ref b) if b.node_id == "vm-b"
        ));
        assert!(rt_reg.remove_if_seq("rtc_same", seq2));
        assert_eq!(
            rt_reg.lookup_checked("rtc_same", "key-a"),
            CodexRealtimeLookupResult::NotFound
        );
    }

    #[tokio::test]
    async fn codex_uds_dispatch_responses_injects_client_environment_from_computer_profile() {
        use gateway_platform::codex_oauth::CodexKernelOptions;
        use gateway_store::{RoutingSnapshot, StoreError};
        use http_body_util::BodyExt as _;
        use hyper::server::conn::http1 as server_http1;
        use hyper::service::service_fn;
        use hyper_util::rt::TokioIo;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::UnixListener;

        let tmp = std::env::temp_dir().join(format!(
            "codex-uds-ce-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let run_dir = tmp.join("vms").join("run");
        let comp_dir = tmp.join("data").join("computers").join("vm-ce-01");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::create_dir_all(&comp_dir).unwrap();

        let install_id = "11111111-2222-4333-8444-555555555555";
        std::fs::write(
            comp_dir.join("computer-profile.json"),
            serde_json::json!({
                "schema_version": 2,
                "provider": "codex",
                "platform": "linux",
                "env_id": "vm-ce-01",
                "device": {
                    "installation_id": install_id,
                    "os_id": "debian",
                    "os_version": "12",
                    "os_release": { "id": "debian", "version_id": "12" },
                    "machine": "x86_64",
                    "term": "xterm-256color"
                }
            })
            .to_string(),
        )
        .unwrap();

        let sock_path = run_dir.join("codex-shared-kernel.sock");
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let attempt_counter = Arc::new(AtomicUsize::new(0));
        let captured_srv = captured.clone();
        let attempt_srv = attempt_counter.clone();

        let server = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let captured_conn = captured_srv.clone();
                let attempt_conn = attempt_srv.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let captured_req = captured_conn.clone();
                        let attempt_req = attempt_conn.clone();
                        async move {
                            let path = req.uri().path().to_owned();
                            let body_bytes = req
                                .into_body()
                                .collect()
                                .await
                                .map(|c| c.to_bytes())
                                .unwrap_or_default();
                            if path == "/internal/v1/accounts" {
                                let gen_num = if attempt_req.load(Ordering::SeqCst) == 0 {
                                    1u64
                                } else {
                                    2u64
                                };
                                let body = serde_json::json!({
                                    "accounts": [
                                        { "ref": "vm-ce-01", "env_generation": gen_num }
                                    ]
                                })
                                .to_string();
                                return Ok::<_, hyper::Error>(
                                    hyper::Response::builder()
                                        .status(200)
                                        .header("content-type", "application/json")
                                        .body(Full::new(Bytes::from(body)))
                                        .unwrap(),
                                );
                            }
                            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body_bytes)
                            {
                                captured_req.lock().unwrap().push(v);
                            }
                            let n = attempt_req.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                // Trigger 409 account_generation_mismatch retry to verify retry keeps options!
                                let err_body = serde_json::json!({
                                    "error": { "code": "account_generation_mismatch" }
                                })
                                .to_string();
                                return Ok(hyper::Response::builder()
                                    .status(409)
                                    .header("x-kin-upstream-sent", "0")
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(err_body)))
                                    .unwrap());
                            }
                            Ok(hyper::Response::builder()
                                .status(200)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(r#"{"ok":true}"#)))
                                .unwrap())
                        }
                    });
                    let _ = server_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        struct CeFleet;
        impl FleetSnapshotStore for CeFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                vec![]
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
                std::fs::read_to_string(path)
                    .map(Arc::from)
                    .map_err(|e| StoreError::NotFound(e.to_string()))
            }
        }

        let client = CodexUdsClient::new(
            tmp.clone(),
            Arc::new(CeFleet),
            Arc::new(ApiDirectClient::default()),
        );
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-ce-01"),
            node_key: CompactString::const_new("codex_vm:vm-ce-01"),
            ..Default::default()
        };

        let mut envelope = sample_codex_envelope();
        envelope.account = None;
        envelope.options = None;

        let resp = client
            .dispatch_responses(
                &vm,
                &envelope,
                false,
                Duration::from_secs(5),
                Duration::from_secs(5),
            )
            .await
            .expect("dispatch_responses should succeed after 409 generation retry");
        assert_eq!(resp.status, StatusCode::OK);

        // Also test caller-supplied client_environment is preserved (never overwritten).
        let mut explicit_env = envelope.clone();
        explicit_env.options = Some(CodexKernelOptions {
            installation_id: None,
            client_environment: Some(serde_json::json!({
                "os_release": { "id": "ubuntu", "version_id": "24.04" },
                "machine": "x86_64",
                "term": "screen-256color"
            })),
            telemetry_runtime: None,
            ..Default::default()
        });
        let resp2 = client
            .dispatch_responses(
                &vm,
                &explicit_env,
                false,
                Duration::from_secs(5),
                Duration::from_secs(5),
            )
            .await
            .expect("second dispatch should succeed");
        assert_eq!(resp2.status, StatusCode::OK);

        server.abort();
        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 3, "initial + 409 retry + explicit override");

        for req in &reqs[0..2] {
            assert_eq!(
                req["options"]["client_environment"],
                serde_json::json!({
                    "os_release": { "id": "debian", "version_id": "12" },
                    "machine": "x86_64",
                    "term": "xterm-256color"
                })
            );
            assert_eq!(
                req["options"]["telemetry_runtime"],
                serde_json::json!({
                    "runtime_os": "linux",
                    "runtime_os_version": "12",
                    "runtime_arch": "x86_64"
                })
            );
            assert_eq!(req["options"]["installation_id"], install_id);
        }
        // Retry updated env_generation to 2 while keeping options intact.
        assert_eq!(reqs[0]["account"]["env_generation"], 1);
        assert_eq!(reqs[1]["account"]["env_generation"], 2);

        // Third request kept caller-supplied client_environment while backfilling installation_id/telemetry_runtime.
        assert_eq!(
            reqs[2]["options"]["client_environment"]["os_release"]["id"],
            "ubuntu"
        );
        assert_eq!(
            reqs[2]["options"]["client_environment"]["term"],
            "screen-256color"
        );
        assert_eq!(reqs[2]["options"]["installation_id"], install_id);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn shared_account_generations_singleflight_coalesces_concurrent_gets() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let tmp = std::env::temp_dir().join(format!(
            "codex_sf_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let sock_path = tmp.join("codex-shared.sock");
        let tok_path = tmp.join("codex-shared.token");
        std::fs::write(&tok_path, "sf-secret-token").unwrap();

        let listener = UnixListener::bind(&sock_path).unwrap();
        let hit_count = Arc::new(AtomicU64::new(0));
        let hit_count_srv = Arc::clone(&hit_count);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let hits = Arc::clone(&hit_count_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    // Hold briefly so concurrent callers definitely collide on singleflight.
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let body = r#"{"accounts":[{"ref":"acct-a","env_generation":7}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let client = Arc::new(CodexUdsClient::new(
            tmp.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        ));
        let mut futs = Vec::new();
        for _ in 0..20 {
            let c = Arc::clone(&client);
            let sp = sock_path.clone();
            futs.push(tokio::spawn(async move {
                c.resolve_shared_account_generations(&sp, Some("sf-secret-token"), "acct-a", false)
                    .await
            }));
        }
        for f in futs {
            let gens = f.await.unwrap().expect("generation tuple");
            assert_eq!(gens, (7, None));
        }
        assert_eq!(
            hit_count.load(Ordering::SeqCst),
            1,
            "20 concurrent cold callers must coalesce into exactly 1 UDS GET /v1/accounts"
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
