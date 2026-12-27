//! `CodexUdsClient` — Persistent HTTP/1.1 Unix Domain Socket (and optional HTTP mock bridge)
//! client for `kin-codex-kernel` (`/internal/v1/codex/responses`, `/files`, `/realtime/calls`).

use crate::api_direct::{ApiDirectBodyStream, ApiDirectClient, UpstreamTlsMode};
use crate::cluster_direct::{
    ClusterDirectDialer, DirectSlotDialOutcome, GATE_DIAL_TIMEOUT_MS, GateDialError, GateSocketKind,
};
use crate::crag_uds::{HEADER_INTERNAL_TOKEN, HEADER_KIN_INTERNAL_TOKEN};
use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use crate::unified::CodexResponseOwner;
use bytes::Bytes;
use compact_str::CompactString;
use dashmap::DashMap;
use gateway_ir::CodexFileScope;
use gateway_platform::codex_oauth::{
    CODEX_KERNEL_RESPONSES_PACKED_PATH, CODEX_KERNEL_RESPONSES_PATH, CodexKernelAccount,
    CodexKernelEnvelope, CodexOAuthPayload,
};
use gateway_store::{ApiEndpointRecord, FleetSnapshotStore, GatewayCache, VmRuntimeRecord};
use http::header::{
    CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, LOCATION, SEC_WEBSOCKET_KEY,
    SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION, TE, UPGRADE,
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

mod slot_identity;
pub use slot_identity::{
    ResolvedCodexSlotIdentity, inject_codex_identity_options, resolve_codex_slot_identity,
};

const HEADER_KIN_STREAM_ERROR: &str = "x-kin-stream-error";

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
                        Some(Ok(frame)) => match frame.into_data() {
                            Ok(data) if data.is_empty() => {}
                            Ok(data) => return Some(Ok(data)),
                            Err(frame) => {
                                if let Some(err) =
                                    frame.trailers_ref().and_then(kernel_stream_error)
                                {
                                    *finished = true;
                                    return Some(Err(err));
                                }
                            }
                        },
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
pub const CODEX_CAP_VIDEO_FILES: &str = "video_files_v1";
pub const CODEX_CAP_VIDEO_MCP: &str = "video_mcp_v1";
/// Covers both `sound_mcp` and `sound_create`.
pub const CODEX_CAP_SOUND_MCP: &str = "sound_mcp_v1";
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
    let id = if gateway_ir::is_sediment_uri_str(trimmed) {
        trimmed["sediment://".len()..].trim()
    } else {
        trimmed
    };
    if id.is_empty() || id.len() > 256 {
        return None;
    }
    Some(id)
}

/// Collects every `file_id`, `file_ids` and `sediment://` reference below `value`, wherever it
/// is nested, so a new content shape cannot slip past the ownership check.
fn collect_file_ids(
    key: &str,
    value: &serde_json::Value,
    scope: CodexFileScope,
    out: &mut Vec<String>,
) {
    match value {
        serde_json::Value::String(raw) if scope.references_file(key, raw) => {
            // An ID that cannot be normalized is kept: it is unknown, not absent.
            let id = normalize_codex_file_id(raw).unwrap_or(raw.trim());
            if !out.iter().any(|seen| seen == id) {
                out.push(id.to_owned());
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_file_ids(key, item, scope, out);
            }
        }
        serde_json::Value::Object(map) => {
            collect_object_file_ids(map, scope, out);
        }
        _ => {}
    }
}

fn collect_object_file_ids(
    body: &serde_json::Map<String, serde_json::Value>,
    scope: CodexFileScope,
    out: &mut Vec<String>,
) {
    let past_search =
        body.get("type").and_then(serde_json::Value::as_str) == Some("file_search_call");
    for (key, value) in body {
        let child = scope.field(key, past_search);
        if child != CodexFileScope::Mention {
            collect_file_ids(key, value, child, out);
        }
    }
}

fn body_file_ids(body: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    let mut out = Vec::new();
    collect_object_file_ids(body, CodexFileScope::Body, &mut out);
    out
}

/// Files referenced by a Responses, Chat, Messages or account operation body.
pub fn extract_referenced_file_ids(body: &serde_json::Value) -> Vec<String> {
    body.as_object().map(body_file_ids).unwrap_or_default()
}

/// Files referenced by the Responses body about to be sent to a Codex account.
pub(crate) fn outbound_file_ids(payload: &CodexOAuthPayload) -> Vec<String> {
    if let Some(raw) = &payload.raw_passthrough {
        return body_file_ids(raw);
    }
    let mut out = Vec::new();
    for value in payload.input.iter().chain(&payload.tools) {
        collect_file_ids("", value, CodexFileScope::Content, &mut out);
    }
    out
}

/// Ownership record for a Codex uploaded `file_id`, enforcing same-tenant access and
/// same-account scheduling stickiness.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CodexFileOwnership {
    pub api_key_id: CompactString,
    pub node_key: NodeKey,
    pub node_id: CompactString,
    pub account_ref: CompactString,
    /// Upstream ChatGPT account, so a slot re-bound to another login cannot reuse the file.
    pub account_id: Option<CompactString>,
    pub env_generation: u64,
    /// Kernel login binding at upload time, without which the file is unusable. Unlike
    /// `env_generation` it only changes when the slot switches accounts, and the kernel sees
    /// that before the fleet snapshot does.
    pub binding_generation: Option<u64>,
    /// Present only for files created through the direct video and Sound upload route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<CodexVideoFile>,
    /// Present only when the record stands for a Sound task instead of a file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound_task: Option<CodexSoundTask>,
}

/// Which tools a directly uploaded file is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexMediaKind {
    /// Also every record written before Sound existed.
    #[default]
    Video,
    Sound,
}

/// Direct upload state. The signed URLs and the file itself are never stored.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CodexVideoFile {
    #[serde(default)]
    pub kind: CodexMediaKind,
    pub model: CompactString,
    /// SHA-256 of the confirmed `download_url`; `None` until the upload is confirmed.
    pub download_hash: Option<String>,
}

/// A generate or extend task the key may poll or retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CodexSoundTask {
    /// The key has paid for this task, so a retry that returns it again is free.
    pub charged: bool,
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

/// The shared ownership store cannot answer. Callers must reject the request: guessing would
/// either leak another tenant's file or send it to an account that does not hold it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodexFileRegistryUnavailable;

/// TTL registry mapping `file_id -> (api_key_id, node_key/account_ref)`.
///
/// Uses state Redis when it is configured, so records survive a restart and are shared by all
/// gateway instances. Without Redis it falls back to a bounded in-memory table.
pub struct CodexFileOwnershipRegistry {
    ttl: Duration,
    max_entries: usize,
    entries: Mutex<HashMap<String, StoredFileOwnership>>,
    cache: Option<Arc<GatewayCache>>,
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
            cache: None,
        }
    }

    pub fn with_cache(mut self, cache: Arc<GatewayCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    fn shared(&self) -> Option<&Arc<GatewayCache>> {
        self.cache
            .as_ref()
            .filter(|cache| cache.is_state_redis_configured())
    }

    /// Insert or replace a record and restart its TTL.
    pub async fn record(
        &self,
        file_id: &str,
        record: CodexFileOwnership,
    ) -> Result<(), CodexFileRegistryUnavailable> {
        let Some(norm_id) = normalize_codex_file_id(file_id) else {
            return Ok(());
        };
        if let Some(cache) = self.shared() {
            let value = serde_json::to_string(&record).map_err(|_| CodexFileRegistryUnavailable)?;
            return cache
                .codex_file_put(norm_id, &value, self.ttl)
                .await
                .ok_or(CodexFileRegistryUnavailable);
        }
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
        Ok(())
    }

    /// Resolve a record for the calling key. A hit by its owner restarts the TTL.
    pub async fn lookup_checked(
        &self,
        file_id: &str,
        caller_api_key_id: &str,
    ) -> Result<CodexFileLookupResult, CodexFileRegistryUnavailable> {
        let Some(norm_id) = normalize_codex_file_id(file_id) else {
            return Ok(CodexFileLookupResult::NotTracked);
        };
        if let Some(cache) = self.shared() {
            let Some(raw) = cache
                .codex_file_get(norm_id)
                .await
                .ok_or(CodexFileRegistryUnavailable)?
            else {
                return Ok(CodexFileLookupResult::NotTracked);
            };
            let record: CodexFileOwnership =
                serde_json::from_str(&raw).map_err(|_| CodexFileRegistryUnavailable)?;
            if record.api_key_id.as_str() != caller_api_key_id {
                return Ok(CodexFileLookupResult::ForbiddenOwner);
            }
            let alive = cache
                .codex_file_touch(norm_id, self.ttl)
                .await
                .ok_or(CodexFileRegistryUnavailable)?;
            return Ok(if alive {
                CodexFileLookupResult::Owned(record)
            } else {
                CodexFileLookupResult::NotTracked
            });
        }
        let now = Instant::now();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get_mut(norm_id) else {
            return Ok(CodexFileLookupResult::NotTracked);
        };
        if entry.expires_at <= now {
            map.remove(norm_id);
            return Ok(CodexFileLookupResult::NotTracked);
        }
        if entry.record.api_key_id.as_str() != caller_api_key_id {
            return Ok(CodexFileLookupResult::ForbiddenOwner);
        }
        entry.expires_at = now + self.ttl;
        Ok(CodexFileLookupResult::Owned(entry.record.clone()))
    }

    /// Finds the account holding all `file_ids`, or the reason they cannot be used together.
    ///
    /// Several keys share an upstream account, so an unknown ID may be another key's file whose
    /// record was lost. Only pass `allow_unknown` while the request may still go elsewhere.
    pub async fn resolve_owner(
        &self,
        file_ids: &[String],
        caller_api_key_id: &str,
        allow_unknown: bool,
    ) -> Result<Option<CodexFileOwnership>, GatewayError> {
        let blocked = |http_status, code: &str, message: String| GatewayError::Blocked {
            http_status,
            code: code.into(),
            message,
        };
        let mut owner: Option<CodexFileOwnership> = None;
        for id in file_ids {
            let found = self
                .lookup_checked(id, caller_api_key_id)
                .await
                .map_err(|_| {
                    blocked(
                        503,
                        "file_registry_unavailable",
                        "File ownership cannot be verified right now; please retry".to_owned(),
                    )
                })?;
            let record = match found {
                CodexFileLookupResult::Owned(record) => record,
                CodexFileLookupResult::NotTracked if allow_unknown => continue,
                CodexFileLookupResult::NotTracked => return Err(stale_file_owner()),
                CodexFileLookupResult::ForbiddenOwner => {
                    return Err(blocked(
                        403,
                        "file_access_denied",
                        format!("Referenced file_id '{id}' does not belong to this API key"),
                    ));
                }
            };
            if owner.as_ref().is_some_and(|first| {
                first.node_key != record.node_key
                    || first.account_id != record.account_id
                    || first.binding_generation != record.binding_generation
            }) {
                return Err(blocked(
                    400,
                    "conflicting_file_accounts",
                    "Referenced file_ids belong to different Codex accounts and cannot be combined in one request".to_owned(),
                ));
            }
            owner.get_or_insert(record);
        }
        Ok(owner)
    }
}

/// Ownership and routing binding for an active Codex Realtime `call_id`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CodexRealtimeCallBinding {
    pub grant: scheduler_proto::CodexGrant,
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

/// Bounded 1-hour TTL registry mapping
/// `call_id -> (api_key_id, node_id/account_ref, env_generation, binding_generation)`.
///
/// Uses state Redis when configured so active call bindings survive restarts, blue-green
/// cutovers, and multi-instance deployments. Falls back to the bounded in-memory table otherwise.
pub struct CodexRealtimeCallRegistry {
    ttl: Duration,
    max_entries: usize,
    seq: AtomicU64,
    entries: Mutex<HashMap<String, StoredRealtimeCall>>,
    cache: Option<Arc<GatewayCache>>,
}

impl std::fmt::Debug for CodexRealtimeCallRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexRealtimeCallRegistry")
            .field("ttl", &self.ttl)
            .field("max_entries", &self.max_entries)
            .field("redis_enabled", &self.shared().is_some())
            .finish()
    }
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
            cache: None,
        }
    }

    pub fn with_cache(mut self, cache: Arc<GatewayCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    fn shared(&self) -> Option<&Arc<GatewayCache>> {
        self.cache
            .as_ref()
            .filter(|cache| cache.is_state_redis_configured())
    }

    fn next_registration_seq(&self) -> u64 {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let counter = self.seq.fetch_add(1, Ordering::Relaxed) & 0xFFFF;
        ((now_ms & 0xFFFF_FFFF_FFFF) << 16) | counter
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn register(
        &self,
        call_id: &str,
        api_key_id: CompactString,
        node_key: NodeKey,
        node_id: CompactString,
        account_ref: CompactString,
        env_generation: u64,
        binding_generation: Option<u64>,
        grant: scheduler_proto::CodexGrant,
    ) -> Option<u64> {
        if !is_valid_realtime_call_id(call_id) {
            return None;
        }
        let now = Instant::now();
        let registration_seq = self.next_registration_seq();
        let binding = CodexRealtimeCallBinding {
            grant,
            api_key_id,
            node_key,
            node_id,
            account_ref,
            env_generation,
            binding_generation,
            registration_seq,
        };
        {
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
                    binding: binding.clone(),
                    expires_at: now + self.ttl,
                },
            );
        }
        if let Some(cache) = self.shared() {
            if let Ok(value) = serde_json::to_string(&binding) {
                let _ = cache.codex_realtime_put(call_id, &value, self.ttl).await;
            }
        }
        Some(registration_seq)
    }

    pub async fn lookup_checked(
        &self,
        call_id: &str,
        caller_api_key_id: &str,
    ) -> CodexRealtimeLookupResult {
        if !is_valid_realtime_call_id(call_id) {
            return CodexRealtimeLookupResult::NotFound;
        }
        if let Some(cache) = self.shared() {
            if let Some(maybe_raw) = cache.codex_realtime_get(call_id).await {
                let Some(raw) = maybe_raw else {
                    return CodexRealtimeLookupResult::NotFound;
                };
                if let Ok(binding) = serde_json::from_str::<CodexRealtimeCallBinding>(&raw) {
                    if binding.api_key_id.as_str() != caller_api_key_id {
                        return CodexRealtimeLookupResult::ForbiddenOwner;
                    }
                    let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
                    map.insert(
                        call_id.to_owned(),
                        StoredRealtimeCall {
                            binding: binding.clone(),
                            expires_at: Instant::now() + self.ttl,
                        },
                    );
                    return CodexRealtimeLookupResult::Owned(binding);
                }
            }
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
    pub async fn remove_if_seq(&self, call_id: &str, expected_seq: u64) -> bool {
        let mut removed_local = false;
        {
            let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if map
                .get(call_id)
                .is_some_and(|e| e.binding.registration_seq == expected_seq)
            {
                map.remove(call_id);
                removed_local = true;
            }
        }
        if let Some(cache) = self.shared() {
            if let Some(Some(raw)) = cache.codex_realtime_get(call_id).await {
                if let Ok(binding) = serde_json::from_str::<CodexRealtimeCallBinding>(&raw) {
                    if binding.registration_seq == expected_seq {
                        let _ = cache.codex_realtime_del(call_id).await;
                        return true;
                    }
                    return false;
                }
            }
        }
        removed_local
    }

    /// Atomically claims a usage-report idempotency key in state Redis if configured.
    /// Returns `None` when Redis is unconfigured or unavailable so callers fall back locally.
    pub async fn claim_usage_idempotency(
        &self,
        composite_key: &str,
        ttl: Duration,
    ) -> Option<bool> {
        self.shared()?
            .claim_skydive_usage_idempotency(composite_key, ttl)
            .await
    }

    /// Refreshes the TTL for an active call when a sideband disconnects cleanly (reconnection support).
    pub async fn touch_if_seq(&self, call_id: &str, expected_seq: u64) {
        {
            let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get_mut(call_id) {
                if entry.binding.registration_seq == expected_seq {
                    entry.expires_at = Instant::now() + self.ttl;
                }
            }
        }
        if let Some(cache) = self.shared() {
            if let Some(Some(raw)) = cache.codex_realtime_get(call_id).await {
                if let Ok(binding) = serde_json::from_str::<CodexRealtimeCallBinding>(&raw) {
                    if binding.registration_seq == expected_seq {
                        let _ = cache.codex_realtime_touch(call_id, self.ttl).await;
                    }
                }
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

const UDS_NOT_LISTENING_PREFIX: &str = "uds connect failed (not_listening):";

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

    pub fn not_listening_err(msg: impl std::fmt::Display) -> Self {
        Self::transport_err(format!("{UDS_NOT_LISTENING_PREFIX} {msg}"))
    }

    /// True only when `UnixStream::connect` failed with `ENOENT` / `ECONNREFUSED` / non-socket
    /// file, proving no live process is listening on the socket path.
    pub fn is_not_listening(&self) -> bool {
        self.status == 0
            && self
                .error
                .as_deref()
                .is_some_and(|e| e.starts_with(UDS_NOT_LISTENING_PREFIX))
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
            use std::os::unix::fs::FileTypeExt;
            let not_socket_file =
                std::fs::symlink_metadata(sock_path).is_ok_and(|m| !m.file_type().is_socket());
            let not_listening = matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) || not_socket_file;
            if not_listening {
                return CodexUdsJsonResponse::not_listening_err(e);
            }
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
    let (json, invalid_json) = if raw.trim().is_empty() {
        (None, false)
    } else {
        match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(v) => (Some(v), false),
            Err(_) => (None, true),
        }
    };
    let is_2xx = (200..300).contains(&status);
    CodexUdsJsonResponse {
        status,
        ok: is_2xx && !invalid_json,
        json,
        raw,
        error: if is_2xx && invalid_json {
            Some("invalid_json".to_owned())
        } else {
            None
        },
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

fn body_has_account_error(body: &[u8], codes: &[&str]) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let code = val
        .get("error")
        .and_then(|e| e.get("code"))
        .or_else(|| val.get("code"))
        .and_then(|v| v.as_str())
        .map(str::trim);
    code.is_some_and(|code| codes.contains(&code))
}

fn body_is_account_generation_mismatch(body: &[u8]) -> bool {
    body_has_account_error(body, &["account_generation_mismatch"])
}

/// The slot now holds another login than the pinned `binding_generation`.
pub fn body_is_account_binding_changed(body: &[u8]) -> bool {
    body_has_account_error(body, &["account_binding_changed"])
}

fn body_is_shared_account_unregistered(body: &[u8]) -> bool {
    body_has_account_error(body, &["account_not_found", "account_unknown"])
}

fn stale_response_owner() -> GatewayError {
    GatewayError::Blocked {
        http_status: 400,
        code: "previous_response_not_found".into(),
        message: "Cannot resume the previous response on this slot.".into(),
    }
}

fn stale_file_owner() -> GatewayError {
    GatewayError::Blocked {
        http_status: 404,
        code: "file_unavailable".into(),
        message:
            "A referenced file is unknown, expired or no longer on its account; upload it again."
                .into(),
    }
}

/// Reports a slot that moved to another node mid-request like one that never was shared.
fn slot_left_shared_kernel(capability: &'static str, err: GatewayError) -> CodexKernelFeatureError {
    if !err.is_blocked() {
        return err.into();
    }
    CodexKernelFeatureError::UnsupportedCapability {
        capability,
        detail: "the slot is no longer on the shared kernel".to_owned(),
    }
}

fn shared_account_unregistered(account_ref: &str) -> GatewayError {
    GatewayError::from(UpstreamStreamError::new(
        UpstreamTransportKind::Connect,
        format!("shared codex kernel account '{account_ref}' not registered yet (pre-send)"),
    ))
}

fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers
}

/// `/responses` headers. They ask the kernel to end a broken stream with an error trailer that
/// names the cause. A kernel without that support still breaks the body.
fn responses_headers() -> HeaderMap {
    let mut headers = json_headers();
    headers.insert(TE, HeaderValue::from_static("trailers"));
    headers.insert(HEADER_KIN_STREAM_ERROR, HeaderValue::from_static("v1"));
    headers
}

/// The failure named by the kernel's stream-error trailer. The body itself ends cleanly then, so
/// a missed trailer would look like a normal end of stream.
fn kernel_stream_error(trailers: &HeaderMap) -> Option<UpstreamStreamError> {
    let code = trailers.get(HEADER_KIN_STREAM_ERROR)?.as_bytes();
    if code.is_empty() {
        return None;
    }
    let kind = match code {
        b"ws_read_idle_timeout" | b"http_read_idle_timeout" => UpstreamTransportKind::IdleTimeout,
        _ => UpstreamTransportKind::StreamReset,
    };
    Some(UpstreamStreamError::new(
        kind,
        format!(
            "codex-kernel stream error: {}",
            String::from_utf8_lossy(code)
        ),
    ))
}

struct PooledUdsSender {
    sender: http1::SendRequest<Full<Bytes>>,
    returned_at: Instant,
}

pub struct CodexUdsClient {
    shared_run_dir: Option<PathBuf>,
    project_root: PathBuf,
    fleet_store: Arc<dyn FleetSnapshotStore>,
    http_bridge: Arc<ApiDirectClient>,
    direct_ws_http: Arc<crate::codex_ws::CodexDirectWsHttpTransport>,
    pool: DashMap<PathBuf, VecDeque<PooledUdsSender>>,
    shared_account_gens: DashMap<(PathBuf, String), (u64, Option<u64>, Instant)>,
    shared_account_gen_inflight: DashMap<PathBuf, Arc<tokio::sync::Notify>>,
    kernel_capabilities: DashMap<String, (HashSet<String>, Instant)>,
    shared_takeover: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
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
            shared_run_dir: None,
            project_root,
            fleet_store,
            http_bridge,
            direct_ws_http: Arc::new(crate::codex_ws::CodexDirectWsHttpTransport::default()),
            pool: DashMap::new(),
            shared_account_gens: DashMap::new(),
            shared_account_gen_inflight: DashMap::new(),
            kernel_capabilities: DashMap::new(),
            shared_takeover: None,
            connect_timeout: Duration::from_secs(10),
            idle_ttl: Duration::from_secs(60),
            direct_dialer: None,
        }
    }

    pub fn with_shared_run_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.shared_run_dir = dir;
        self
    }

    pub fn with_shared_takeover_check(
        mut self,
        pending: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.shared_takeover = Some(Arc::new(pending));
        self
    }

    // Retry only the local connect syscall. No handshake, request bytes, or
    // upgrade have been sent. Both HTTP and WS retain one outer connect budget.
    async fn connect_local(&self, sock_path: &Path) -> std::io::Result<UnixStream> {
        loop {
            match UnixStream::connect(sock_path).await {
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) && self
                        .shared_takeover
                        .as_ref()
                        .is_some_and(|pending| pending())
                        && !is_codex_per_slot_mode()
                        && self.resolve_shared_daemon_info().0 == sock_path =>
                {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                other => return other,
            }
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
        let run_dir = self
            .shared_run_dir
            .clone()
            .unwrap_or_else(|| self.project_root.join("vms/run"));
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
                    if self.shared_run_dir.is_none()
                        && let Some(sp) = val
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
            // A persisted shared socket can still point at the previous color during drain.
            if allow_shared
                && (*explicit_sock == shared_sock
                    || (self.shared_run_dir.is_some()
                        && explicit_sock
                            .file_name()
                            .is_some_and(|name| name == "codex-shared-kernel.sock")))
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
                if (!force_refresh || fetched_at >= now)
                    && Instant::now().duration_since(fetched_at) <= SHARED_ACCOUNT_GEN_TTL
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
        self.dispatch_responses_in_place(
            vm,
            &mut envelope.clone(),
            None,
            None,
            use_packed,
            first_byte_timeout,
            stream_idle_timeout,
            cancel,
        )
        .await
    }

    fn verify_response_owner(
        &self,
        vm: &VmRuntimeRecord,
        owner: Option<&CodexResponseOwner>,
        account: Option<&CodexKernelAccount>,
    ) -> Result<(), GatewayError> {
        let Some(owner) = owner else { return Ok(()) };
        let active = self
            .fleet_store
            .get_vm(&vm.vm_id)
            .ok_or_else(stale_response_owner)?;
        let workspace = active
            .account_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let same_account = match (owner.kernel_account.as_ref(), account) {
            (None, None) => true,
            (Some(expected), Some(actual)) => {
                expected.account_ref == actual.account_ref
                    && expected.env_generation == actual.env_generation
                    && matches!((expected.binding_generation, actual.binding_generation),
                        (Some(a), Some(b)) if a == b)
            }
            _ => false,
        };
        if active.node_key != owner.node_key
            || workspace.is_none()
            || workspace != owner.account_id.as_deref()
            || !same_account
        {
            return Err(stale_response_owner());
        }
        Ok(())
    }

    /// A file only exists on the account that received it, so its slot must still hold that login.
    /// `binding` is what the kernel will enforce. Dedicated kernels have none: they only expose
    /// the workspace, which two logins can share.
    fn verify_file_owner(
        &self,
        vm: &VmRuntimeRecord,
        file: Option<&CodexFileOwnership>,
        binding: Option<u64>,
    ) -> Result<(), GatewayError> {
        let Some(file) = file else { return Ok(()) };
        let active = self
            .fleet_store
            .get_vm(&vm.vm_id)
            .ok_or_else(stale_file_owner)?;
        if active.node_key != file.node_key
            || active.account_id != file.account_id
            || binding.is_none_or(|b| b == 0)
            || binding != file.binding_generation
        {
            return Err(stale_file_owner());
        }
        Ok(())
    }

    async fn dedicated_credential_workspace(
        &self,
        vm: &VmRuntimeRecord,
    ) -> Result<Option<CompactString>, GatewayError> {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

        let path = self
            .project_root
            .join("vms")
            .join(&vm.vm_id)
            .join("codex-credentials.json");
        // Remote slots can keep credentials exclusively on the node. Where a local
        // copy exists, bypass the fleet cache: its watcher can lag a credential swap.
        let bytes = match tokio::fs::read(path).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(stale_response_owner()),
        };
        let file: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| stale_response_owner())?;
        // Match the dedicated kernel's first usable account and workspace precedence.
        let account = file["accounts"]
            .as_array()
            .ok_or_else(stale_response_owner)?
            .iter()
            .find(|account| {
                account["access_token"]
                    .as_str()
                    .is_some_and(|token| !token.trim().is_empty())
            })
            .ok_or_else(stale_response_owner)?;
        let workspace = |value: &serde_json::Value| {
            value["chatgpt_account_id"]
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(CompactString::from)
        };
        let id = workspace(account).or_else(|| {
            ["id_token", "access_token"].into_iter().find_map(|key| {
                let payload = account[key].as_str()?.split('.').nth(1)?;
                let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
                let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
                workspace(&claims["https://api.openai.com/auth"])
            })
        });
        id.map(Some).ok_or_else(stale_response_owner)
    }

    /// Keep the actual account generation visible to the caller, including after a safe retry.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn dispatch_responses_in_place(
        &self,
        vm: &VmRuntimeRecord,
        prepared_envelope: &mut CodexKernelEnvelope,
        owner: Option<&CodexResponseOwner>,
        file: Option<&CodexFileOwnership>,
        use_packed: bool,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
        cancel: Option<crate::codex_ws::CancelToken>,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        let account_ref = prepared_envelope
            .account
            .as_ref()
            .map(|a| a.account_ref.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| vm.vm_id.trim())
            .to_owned();
        // Resolve once for this attempt, before either direct HTTP/WS or kernel dispatch.
        if let Some(identity) = resolve_codex_slot_identity(&self.project_root, &account_ref) {
            inject_codex_identity_options(prepared_envelope, &identity);
        }

        // Optional direct/mock WS+HTTP bridge (e.g. `cli-replay serve` or direct Codex endpoint):
        // uses WS-first with 800ms fast-path budget, pre-send HTTP SSE fallback, 5m cooldown, and
        // `CancelToken` propagation.
        if let Some(mock_base) = self.resolve_http_mock_url(vm) {
            self.verify_response_owner(vm, owner, None)?;
            self.verify_file_owner(vm, file, None)?;
            if vm.dataplane.eq_ignore_ascii_case("http_mock")
                && prepared_envelope
                    .options
                    .as_ref()
                    .and_then(|o| o.upstream_transport.as_deref())
                    .is_none_or(|t| t.eq_ignore_ascii_case("prefer_websocket"))
            {
                prepared_envelope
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
                    prepared_envelope,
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

        let shared = target.is_shared && !account_ref.is_empty();
        if owner.is_some_and(|o| {
            shared != o.kernel_account.is_some() || account_ref != vm.vm_id.as_str()
        }) {
            return Err(stale_response_owner());
        }
        let lookup_account = async |refresh| {
            let (env_generation, binding_generation) = self
                .resolve_shared_account_generations(
                    &target.socket_path,
                    target.token.as_deref(),
                    &account_ref,
                    refresh,
                )
                .await?;
            Some(CodexKernelAccount {
                account_ref: account_ref.clone(),
                env_generation,
                binding_generation,
            })
        };
        let pinned = owner.is_some() || file.is_some();
        if shared && (pinned || prepared_envelope.account.is_none()) {
            prepared_envelope.account = match lookup_account(pinned).await {
                Some(account) => Some(account),
                None if owner.is_some() => return Err(stale_response_owner()),
                None if file.is_some() => return Err(shared_account_unregistered(&account_ref)),
                None => Some(CodexKernelAccount {
                    account_ref: account_ref.clone(),
                    env_generation: 1,
                    binding_generation: None,
                }),
            };
        }
        let mut retried = false;
        loop {
            // Never rebase a continuation onto a newly discovered generation. Verify both
            // the live fleet workspace and ABI2 binding after the asynchronous lookup.
            let payload = serde_json::to_vec(prepared_envelope)
                .map_err(|e| GatewayError::Upstream(format!("serialize codex envelope: {e}")))?;
            let binding = prepared_envelope
                .account
                .as_ref()
                .filter(|_| shared)
                .and_then(|account| account.binding_generation);
            self.verify_response_owner(vm, owner, prepared_envelope.account.as_ref())?;
            self.verify_file_owner(vm, file, binding)?;
            let dedicated = owner.filter(|_| !shared);
            let credential = if let Some(owner) = dedicated {
                let credential = self.dedicated_credential_workspace(vm).await?;
                if credential.is_some() && credential != owner.account_id {
                    return Err(stale_response_owner());
                }
                credential
            } else {
                None
            };
            let remote_workspace = dedicated
                .filter(|_| credential.is_none())
                .and_then(|owner| owner.account_id.as_deref());
            let connection = if file.is_some() {
                self.checkout_shared_kernel(vm, &target).await?
            } else {
                self.checkout_or_dial_vm(vm, &target.socket_path, remote_workspace)
                    .await?
            };
            if dedicated.is_some() && self.dedicated_credential_workspace(vm).await? != credential {
                return Err(stale_response_owner());
            }
            // A gate handshake or pooled sender checkout can outlive the slot binding.
            // Keep the original target/token and leave no await before send_request.
            self.verify_response_owner(vm, owner, prepared_envelope.account.as_ref())?;
            self.verify_file_owner(vm, file, binding)?;
            let mut resp = self
                .send_uds_request_on_connection(
                    connection,
                    &target,
                    Method::POST,
                    path,
                    responses_headers(),
                    Bytes::from(payload),
                    first_byte_timeout,
                    stream_idle_timeout,
                )
                .await?;
            if !shared
                || !header_upstream_sent_is_zero(&resp.headers)
                || !matches!(resp.status, StatusCode::CONFLICT | StatusCode::NOT_FOUND)
            {
                return Ok(resp);
            }
            let err_bytes = resp
                .body
                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                .await
                .unwrap_or_default();
            // A kernel rejection invalidates the pinned generation even if the fleet
            // snapshot has not yet observed the account swap.
            if owner.is_some()
                && resp.status == StatusCode::CONFLICT
                && body_has_account_error(
                    &err_bytes,
                    &["account_generation_mismatch", "account_binding_changed"],
                )
            {
                return Err(stale_response_owner());
            }
            if file.is_some()
                && resp.status == StatusCode::CONFLICT
                && body_is_account_binding_changed(&err_bytes)
            {
                return Err(stale_file_owner());
            }
            let mismatch = resp.status == StatusCode::CONFLICT
                && body_is_account_generation_mismatch(&err_bytes);
            let unregistered = resp.status == StatusCode::NOT_FOUND
                && body_is_shared_account_unregistered(&err_bytes);
            resp.body = CodexBodyStream::Buffered(Some(err_bytes));
            if !mismatch && !unregistered {
                return Ok(resp);
            }
            if unregistered {
                if retried {
                    break;
                }
                self.shared_account_gens
                    .remove(&(target.socket_path.clone(), account_ref.clone()));
                tokio::time::sleep(Duration::from_millis(150).min(first_byte_timeout / 4)).await;
            } else if retried {
                return Ok(resp);
            }
            let Some(next) = lookup_account(true).await else {
                if mismatch {
                    return Ok(resp);
                }
                break;
            };
            if mismatch
                && prepared_envelope
                    .account
                    .as_ref()
                    .is_some_and(|a| a.env_generation == next.env_generation)
            {
                return Ok(resp);
            }
            prepared_envelope.account = Some(next);
            retried = true;
        }
        if owner.is_some() {
            return Err(stale_response_owner());
        }
        Err(shared_account_unregistered(&account_ref))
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
        file: Option<&CodexFileOwnership>,
        headers: &BTreeMap<String, String>,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        let binding = file
            .filter(|_| self.is_shared_target(vm) && self.resolve_http_mock_url(vm).is_none())
            .and_then(|file| file.binding_generation);
        self.verify_file_owner(vm, file, binding)?;
        let mut resp = self
            .dispatch_bound_account_op(
                vm,
                account_ref,
                op,
                env_generation,
                binding,
                request_id,
                body,
                headers,
                first_byte_timeout,
                stream_idle_timeout,
            )
            .await?;
        if binding.is_some() && resp.status == StatusCode::CONFLICT {
            let raw = resp
                .body
                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                .await
                .unwrap_or_default();
            if body_is_account_binding_changed(&raw) {
                return Err(stale_file_owner());
            }
            resp.body = CodexBodyStream::Buffered(Some(raw));
        }
        Ok(resp)
    }

    /// `binding_generation` survives the `env_generation` retries below, so the kernel refuses
    /// the operation once the slot holds another login.
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_bound_account_op(
        &self,
        vm: &VmRuntimeRecord,
        account_ref: &str,
        op: &str,
        env_generation: u64,
        binding_generation: Option<u64>,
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
        if let Some(binding) = binding_generation {
            env_obj.insert(
                "binding_generation".to_owned(),
                serde_json::Value::from(binding),
            );
        }
        if let Some(rid) = request_id.map(str::trim).filter(|s| !s.is_empty()) {
            env_obj.insert(
                "request_id".to_owned(),
                serde_json::Value::String(rid.to_owned()),
            );
        }
        if let Some(b) = body {
            let mut payload = b.clone();
            gateway_platform::codex_oauth::strip_codex_account_op_identity(&mut payload);
            env_obj.insert("body".to_owned(), payload);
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

        let send = async |payload: Bytes| {
            let connection = if binding_generation.is_some() {
                self.checkout_shared_kernel(vm, &target).await?
            } else {
                self.checkout_or_dial_vm(vm, &target.socket_path, None)
                    .await?
            };
            self.send_uds_request_on_connection(
                connection,
                &target,
                Method::POST,
                &path,
                json_headers(),
                payload,
                first_byte_timeout,
                stream_idle_timeout,
            )
            .await
        };
        let mut resp = send(envelope_bytes).await?;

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
                        return send(retry_bytes).await;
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
                        let mut retry_resp = send(retry_bytes).await?;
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

    /// [`Self::dispatch_account_op`] for the video and Sound operations, which older kernels lack.
    /// Runs on the login `binding_generation` names, or on the slot's current one, and returns
    /// the binding it used.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_video_op(
        &self,
        vm: &VmRuntimeRecord,
        account_ref: &str,
        op: &str,
        capability: &'static str,
        env_generation: u64,
        binding_generation: Option<u64>,
        request_id: &str,
        body: &serde_json::Value,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<(CodexUpstreamResponse, u64), CodexKernelFeatureError> {
        let target = self.resolve_codex_target(vm);
        self.ensure_capability(vm, &target, capability, first_byte_timeout)
            .await?;
        // Dedicated kernels have neither account operations nor binding generations.
        if !target.is_shared {
            return Err(CodexKernelFeatureError::UnsupportedCapability {
                capability,
                detail: "video and Sound operations require the shared kernel".to_owned(),
            });
        }
        let binding = match binding_generation {
            Some(binding) => binding,
            None => self
                .resolve_shared_account_generations(
                    &target.socket_path,
                    target.token.as_deref(),
                    account_ref,
                    true,
                )
                .await
                .and_then(|(_, binding)| binding.filter(|&b| b >= 1))
                .ok_or_else(|| CodexKernelFeatureError::KernelUnavailable {
                    detail: "the kernel did not report the account binding".to_owned(),
                })?,
        };
        let resp = self
            .dispatch_bound_account_op(
                vm,
                account_ref,
                op,
                env_generation,
                Some(binding),
                Some(request_id),
                Some(body),
                &BTreeMap::new(),
                first_byte_timeout,
                stream_idle_timeout,
            )
            .await
            .map_err(|e| slot_left_shared_kernel(capability, e))?;
        Ok((resp, binding))
    }

    /// Forward a Codex 3-stage file upload to `POST /internal/v1/accounts/{ref}/files`, checking
    /// the kernel `files_upload` capability before dispatch.
    pub async fn dispatch_file_upload(
        &self,
        vm: &VmRuntimeRecord,
        req: CodexFileUploadRequest,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexFileUploadOutcome, CodexKernelFeatureError> {
        let target = self.resolve_codex_target(vm);
        // A dedicated kernel cannot tell which login received the file, so nothing could safely
        // reference it afterwards.
        if !target.is_shared {
            return Err(CodexKernelFeatureError::UnsupportedCapability {
                capability: CODEX_CAP_FILES_UPLOAD,
                detail: "file uploads require the shared kernel".to_owned(),
            });
        }
        self.ensure_capability(vm, &target, CODEX_CAP_FILES_UPLOAD, first_byte_timeout)
            .await?;

        let acct_clean = req.account_ref.trim();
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
                true,
            )
            .await;
        let binding_gen = req
            .binding_generation
            .or_else(|| fetched.and_then(|(_, binding)| binding))
            .filter(|&b| b >= 1)
            .ok_or_else(|| CodexKernelFeatureError::KernelUnavailable {
                detail: "the kernel did not report the account binding".to_owned(),
            })?;
        let mut env_gen = req
            .env_generation
            .filter(|&g| g >= 1)
            .or_else(|| fetched.map(|(g, _)| g))
            .unwrap_or(1);
        let path = format!("/internal/v1/accounts/{acct_clean}/files");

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
                        HeaderValue::from(cur_env_gen),
                    );
                    hdrs.insert(
                        HeaderName::from_static("x-kin-binding-generation"),
                        HeaderValue::from(binding_gen),
                    );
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
                    obj.insert(
                        "account".to_owned(),
                        serde_json::json!({
                            "ref": acct_clean,
                            "env_generation": cur_env_gen,
                            "binding_generation": binding_gen,
                        }),
                    );
                    obj.remove("env_generation");
                    obj.remove("binding_generation");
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

        let send = async |hdrs: HeaderMap, payload: Bytes| {
            let connection = self
                .checkout_shared_kernel(vm, &target)
                .await
                .map_err(|e| slot_left_shared_kernel(CODEX_CAP_FILES_UPLOAD, e))?;
            self.send_uds_request_on_connection(
                connection,
                &target,
                Method::POST,
                &path,
                hdrs,
                payload,
                first_byte_timeout,
                stream_idle_timeout,
            )
            .await
            .map_err(CodexKernelFeatureError::from)
        };
        let (hdrs, body_bytes) = build_req(env_gen)?;
        let mut resp = send(hdrs, body_bytes).await?;

        if resp.status == StatusCode::CONFLICT && header_upstream_sent_is_zero(&resp.headers) {
            let err_bytes = resp
                .body
                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                .await
                .unwrap_or_default();
            if body_is_account_generation_mismatch(&err_bytes) {
                if let Some((next_gen, _)) = self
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
                        let retry_resp = send(retry_hdrs, retry_bytes).await?;
                        return Ok(CodexFileUploadOutcome {
                            response: retry_resp,
                            env_generation: env_gen,
                            binding_generation: Some(binding_gen),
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
                binding_generation: Some(binding_gen),
            });
        }

        Ok(CodexFileUploadOutcome {
            response: resp,
            env_generation: env_gen,
            binding_generation: Some(binding_gen),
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
        self.send_uds_request_resolved(
            vm,
            target,
            Method::POST,
            path,
            json_headers(),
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
        let connection = self
            .checkout_or_dial_vm(vm, &target.socket_path, None)
            .await?;
        self.send_uds_request_on_connection(
            connection,
            target,
            method,
            path,
            extra_headers,
            payload_bytes,
            first_byte_timeout,
            stream_idle_timeout,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_uds_request_on_connection(
        &self,
        (mut sender, via_direct_gate): (http1::SendRequest<Full<Bytes>>, bool),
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

        let stream =
            match tokio::time::timeout(self.connect_timeout, self.connect_local(sock_path)).await {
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
        remote_workspace: Option<&str>,
    ) -> Result<(http1::SendRequest<Full<Bytes>>, bool), GatewayError> {
        if let Some(ref dialer) = self.direct_dialer {
            let kind = if remote_workspace.is_some() {
                GateSocketKind::CodexContinuation
            } else {
                GateSocketKind::Kernel
            };
            let gate_timeout = self
                .connect_timeout
                .min(Duration::from_millis(GATE_DIAL_TIMEOUT_MS))
                .max(Duration::from_millis(200));
            match dialer
                .try_dial_vm_slot(&self.project_root, vm, kind, gate_timeout)
                .await
            {
                DirectSlotDialOutcome::FallbackLocalUds { .. } if remote_workspace.is_some() => {
                    return Err(stale_response_owner());
                }
                DirectSlotDialOutcome::LocalOnly
                | DirectSlotDialOutcome::FallbackLocalUds { .. } => {}
                DirectSlotDialOutcome::Connected {
                    node_id,
                    mut stream,
                } => {
                    // ABI 1 health only reports an account count. The node reads the
                    // kernel's credentials after connecting, on this very tunnel.
                    if let Some(workspace) = remote_workspace {
                        use sha2::{Digest, Sha256};
                        use tokio::io::AsyncReadExt;

                        let mut actual = [0u8; 32];
                        let expected: [u8; 32] = Sha256::digest(workspace).into();
                        tokio::time::timeout(gate_timeout, stream.read_exact(&mut actual))
                            .await
                            .map_err(|_| stale_response_owner())?
                            .map_err(|_| stale_response_owner())?;
                        if actual != expected {
                            return Err(stale_response_owner());
                        }
                    }
                    match http1::Builder::new().handshake(TokioIo::new(stream)).await {
                        Ok((sender, conn)) => {
                            tokio::spawn(async move {
                                let _ = conn.await;
                            });
                            return Ok((sender, true));
                        }
                        Err(_) if remote_workspace.is_some() => return Err(stale_response_owner()),
                        Err(e) => {
                            let hs_err = GateDialError::Unreachable(format!(
                                "codex gate handshake failed: {e}"
                            ));
                            dialer.record_failure(
                                node_id.as_str(),
                                &hs_err,
                                crate::cluster_direct::current_unix_ms(),
                            );
                        }
                    }
                }
            }
        }
        self.checkout_or_dial(sock_path).await.map(|s| (s, false))
    }

    /// Connection for a request carrying a file, which must stay on this machine's shared kernel.
    /// The slot can move to another node while the request waits, so it is checked again last:
    /// callers must not await anything between this and sending.
    async fn checkout_shared_kernel(
        &self,
        vm: &VmRuntimeRecord,
        target: &ResolvedCodexTarget,
    ) -> Result<(http1::SendRequest<Full<Bytes>>, bool), GatewayError> {
        if target.is_shared {
            let sender = self.checkout_or_dial(&target.socket_path).await?;
            if self.is_shared_target(vm) {
                return Ok((sender, false));
            }
        }
        Err(stale_file_owner())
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

        let connect_fut = self.connect_local(sock_path);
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
mod tests;
