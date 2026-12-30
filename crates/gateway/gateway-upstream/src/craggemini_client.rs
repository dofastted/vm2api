//! `CragGeminiClient` — UDS and HTTP client for `CRAGGemini` (`/internal/v1/messages` &
//! `/internal/v1/accounts/<id>/messages`), plus optional raw Gemini HTTP mock bridge.

use crate::api_direct::{ApiDirectClient, UpstreamTlsMode};
use crate::cluster_direct::{
    ClusterDirectDialer, DirectSlotDialOutcome, GATE_DIAL_TIMEOUT_MS, GateDialError, GateSocketKind,
};
use crate::codex_uds::CodexBodyStream;
use crate::crag_uds::{HEADER_INTERNAL_TOKEN, HEADER_KIN_INTERNAL_TOKEN, HEADER_MAX_REQUEST_BYTES};
use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use crate::gemini_turn::{
    CANCEL_LIMIT, GeminiBody, TurnAbortOutcome, TurnPool, TurnSessionBusyInfo, TurnTarget, blocked,
    digest,
};
use bytes::Bytes;
use compact_str::CompactString;
use gateway_platform::OutboundRequest;
use gateway_platform::gemini_native::GeminiNativePayload;
use gateway_store::{ApiEndpointRecord, FleetSnapshotStore, VmRuntimeRecord};
use http::header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::UnixStream;

/// Node SSOT default Gemini host control Unix socket (`src/lib/gemini/host-client.mjs`).
pub const DEFAULT_GEMINI_HOST_SOCKET: &str = "/run/vm2api-gemini/control.sock";
/// Fallback native worker runtime root when `socket_path.parent()/d` exceeds 96-byte sun_path
/// (`scripts/gemini-host.py::NATIVE_RUNTIME_ROOT`).
const NATIVE_RUNTIME_ROOT: &str = "/run/vm2api-gemini-native";
const HEADER_ACCOUNT_ID: HeaderName = HeaderName::from_static("x-account-id");
const DIRECT_SCAN_CACHE_TTL: Duration = Duration::from_secs(5);
const DEFAULT_INFER_TARGET_TTL_MS: u64 = 30_000;
const MAX_CACHED_TARGETS: usize = 1_024;
const MAX_DIRECT_SCAN_ENTRIES: usize = 256;
const MAX_KERNEL_JSON_BYTES: u64 = 512 * 1024;
const MAX_INFER_TARGET_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_MAINTENANCE_BODY_SNIFF_BYTES: usize = 8 * 1024;
const DEFAULT_MAINTENANCE_RETRY_WINDOW: Duration = Duration::from_secs(18);
const SINGLE_ENV_COLD_RETRY_WINDOW: Duration = Duration::from_secs(3);
const MAX_MAINTENANCE_RETRY_WINDOW_MS: u64 = 30_000;
const DEFAULT_MAINTENANCE_RETRY_DELAYS_MS: &[u64] = &[300, 500, 800, 1200, 1500];
const MAX_MAINTENANCE_RETRY_ATTEMPTS: usize = 30;

/// TTL for worker `/internal/health` capability probes on non-`/infer-target` paths.
const WORKER_CAPS_TTL: Duration = Duration::from_secs(30);
/// Short negative-cache TTL after a failed capability probe (avoid probing on every request).
const WORKER_CAPS_NEGATIVE_TTL: Duration = Duration::from_secs(5);
const WORKER_CAPS_PROBE_TIMEOUT: Duration = Duration::from_millis(1_500);
const MAX_WORKER_HEALTH_BYTES: usize = 256 * 1024;
const MAX_CACHED_WORKER_CAPS: usize = 256;

/// Whitelisted ACP capabilities advertised by the target CRAGGemini worker (`/infer-target`
/// `capabilities` / `protocol_capabilities`, or worker `/internal/health`). `None` means the
/// worker did not declare the flag; mirrors Node `normalizeTargetCapabilities`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkerAcpCapabilities {
    pub acp_admission_v1: Option<bool>,
    pub acp_custom_agent_v1: Option<bool>,
    pub native_pdf_v1: Option<bool>,
    pub native_pdf_runtime_ready: Option<bool>,
    pub native_office_documents_v1: Option<bool>,
    pub native_office_documents_runtime_ready: Option<bool>,
    pub native_media_options_v1: Option<bool>,
    pub native_media_options_runtime_ready: Option<bool>,
}

impl WorkerAcpCapabilities {
    /// Parse `capabilities: [..]` + `protocol_capabilities: {..}` exactly like Node
    /// `normalizeTargetCapabilities` (`pc.X === true || capabilities.includes(X)`).
    pub fn from_worker_json(capabilities: Option<&Value>, protocol: Option<&Value>) -> Self {
        let list_has = |name: &str| {
            capabilities
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|v| v.as_str().map(str::trim) == Some(name)))
        };
        let flag = |name: &str| -> Option<bool> {
            let pc = protocol.and_then(|p| p.get(name)).and_then(Value::as_bool);
            if pc == Some(true) || list_has(name) {
                Some(true)
            } else {
                pc
            }
        };
        Self {
            acp_admission_v1: flag("acp_admission_v1"),
            acp_custom_agent_v1: flag("acp_custom_agent_v1"),
            native_pdf_v1: flag("native_pdf_v1"),
            native_pdf_runtime_ready: flag("native_pdf_runtime_ready"),
            native_office_documents_v1: flag("native_office_documents_v1")
                .or_else(|| flag("supports_office_documents")),
            native_office_documents_runtime_ready: flag("native_office_documents_runtime_ready"),
            native_media_options_v1: flag("native_media_options_v1")
                .or_else(|| flag("supports_media_options")),
            native_media_options_runtime_ready: flag("native_media_options_runtime_ready"),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.acp_admission_v1.is_none()
            && self.acp_custom_agent_v1.is_none()
            && self.native_pdf_v1.is_none()
            && self.native_pdf_runtime_ready.is_none()
            && self.native_office_documents_v1.is_none()
            && self.native_office_documents_runtime_ready.is_none()
            && self.native_media_options_v1.is_none()
            && self.native_media_options_runtime_ready.is_none()
    }
}

#[derive(Clone, Debug)]
struct CachedWorkerCaps {
    caps: Option<WorkerAcpCapabilities>,
    expires_at: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedDirectTarget {
    socket_path: PathBuf,
    token: Option<Arc<str>>,
    message_path: String,
    account_id: Option<String>,
    ttl: Duration,
    caps: Option<WorkerAcpCapabilities>,
}

#[derive(Clone, Debug)]
struct CachedDirectTarget {
    target: ResolvedDirectTarget,
    expires_at: Instant,
}

#[derive(Debug)]
struct UdsDispatchPlan {
    sock_path: PathBuf,
    endpoint_path: String,
    token: Option<Arc<str>>,
    account_id: Option<String>,
    cache_key: Option<(PathBuf, String)>,
    from_cache: bool,
    from_host_daemon: bool,
    maintenance_draining: bool,
    single_env_cold: bool,
    /// Worker capabilities carried by `/infer-target` (None for other resolution paths).
    caps: Option<WorkerAcpCapabilities>,
}

#[derive(Debug)]
enum InferTargetOutcome {
    Resolved(ResolvedDirectTarget),
    MaintenanceDraining,
    Warming,
    Unavailable,
}

#[derive(Debug, Deserialize)]
struct KernelJsonAccount {
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    env_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct KernelJsonFile {
    #[serde(default)]
    internal_token: Option<String>,
    #[serde(default)]
    vm_id: Option<String>,
    #[serde(default)]
    accounts: Vec<KernelJsonAccount>,
}

#[derive(Debug)]
struct KernelJsonMeta {
    internal_token: Option<Arc<str>>,
    vm_id: Option<String>,
    account_ids: Vec<String>,
    is_pool_mode: bool,
}

#[derive(Debug, Deserialize)]
struct InferTargetResponse {
    #[serde(default)]
    direct: bool,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    socket_path: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    message_path: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    ttl_ms: Option<u64>,
    #[serde(default)]
    capabilities: Option<Value>,
    #[serde(default)]
    protocol_capabilities: Option<Value>,
}

/// Blocked code for a submitted CRAGGemini turn that produced no first byte in time (local UDS
/// first-byte timeout or the kernel's own `504 first_byte_timeout`). The turn is cancelled and
/// the account is excluded for the rest of this request, but unlike `gemini_submission_uncertain`
/// this is not an account fault: it carries no transient ban or cooldown.
pub const GEMINI_FIRST_BYTE_TIMEOUT_CODE: &str = "first_byte_timeout";

fn gemini_first_byte_timeout(message: String) -> GatewayError {
    GatewayError::Blocked {
        http_status: 504,
        code: GEMINI_FIRST_BYTE_TIMEOUT_CODE.into(),
        message,
    }
}

/// Whether a dispatch error is the local first-byte timer firing.
fn is_local_first_byte_timeout(err: &GatewayError) -> bool {
    matches!(err, GatewayError::UpstreamTimeout(msg) if msg.contains("first-byte timeout"))
}

/// Whether a kernel error body says its own first-byte deadline elapsed.
fn is_kernel_first_byte_timeout_body(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    text.contains("\"first_byte_timeout\"") || text.contains("native first byte timed out")
}

/// Original upstream failure captured before `gemini_submission_uncertain` replaces the
/// dispatch error, so callers that stop failover (because the session lock is retained after an
/// unconfirmed cancel) can return the first real error instead of masking it with busy 503.
#[derive(Clone, Debug)]
pub(crate) struct GeminiUncertainOriginError {
    pub http_status: u16,
    pub code: CompactString,
    pub message: String,
    pub is_timeout: bool,
}

/// Turn-isolation telemetry returned alongside `dispatch_turn_with_maintenance` so retry
/// classification distinguishes host admission busy, active session turn busy, and an
/// unconfirmed cancellation whose session lock remains quarantined until TTL expiry.
#[derive(Clone, Debug, Default)]
pub(crate) struct GeminiTurnDispatchMeta {
    pub session_turn_busy: Option<TurnSessionBusyInfo>,
    pub abort_outcome: Option<TurnAbortOutcome>,
    pub original_error: Option<GeminiUncertainOriginError>,
}

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

async fn extract_uncertain_origin_error(
    result: Result<CragGeminiResponse, GatewayError>,
) -> GeminiUncertainOriginError {
    match result {
        Ok(mut resp) => {
            let status = resp.status;
            let status_u16 = status.as_u16();
            let default_code = match status_u16 {
                408 | 504 => "upstream_timeout",
                502 => "upstream_bad_gateway",
                _ => "upstream_error",
            };
            let default_msg = format!(
                "CRAGGemini returned HTTP {status_u16}{}",
                status
                    .canonical_reason()
                    .map(|r| format!(" {r}"))
                    .unwrap_or_default()
            );
            let bytes = match tokio::time::timeout(
                Duration::from_millis(250),
                resp.body.collect_bounded(MAX_MAINTENANCE_BODY_SNIFF_BYTES),
            )
            .await
            {
                Ok(Ok(b)) => b,
                _ => Bytes::new(),
            };
            let (code, message) = if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                let err_obj = val.get("error");
                let extracted_code = err_obj
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty() && !s.chars().all(|c| c.is_ascii_digit()))
                    .or_else(|| {
                        err_obj
                            .and_then(|e| e.get("type"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .or_else(|| {
                        val.get("code").and_then(Value::as_str).filter(|s| {
                            !s.trim().is_empty() && !s.chars().all(|c| c.is_ascii_digit())
                        })
                    })
                    .or_else(|| {
                        err_obj
                            .and_then(|e| e.get("status"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .unwrap_or(default_code);
                let extracted_msg = err_obj
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        val.get("message")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .or_else(|| {
                        err_obj
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .map(|s| truncate_utf8_prefix(s.trim(), 512))
                    .unwrap_or(default_msg);
                (CompactString::new(extracted_code.trim()), extracted_msg)
            } else {
                let text = String::from_utf8_lossy(&bytes);
                let trimmed = text.trim();
                let msg = if trimmed.is_empty() {
                    default_msg
                } else {
                    truncate_utf8_prefix(trimmed, 512)
                };
                (CompactString::const_new(default_code), msg)
            };
            GeminiUncertainOriginError {
                http_status: status_u16,
                code,
                message,
                is_timeout: matches!(status_u16, 408 | 504),
            }
        }
        Err(GatewayError::UpstreamTimeout(msg)) => GeminiUncertainOriginError {
            http_status: 504,
            code: CompactString::const_new("upstream_timeout"),
            message: truncate_utf8_prefix(&msg, 512),
            is_timeout: true,
        },
        Err(GatewayError::Upstream(msg)) => GeminiUncertainOriginError {
            http_status: 502,
            code: CompactString::const_new("upstream_connect_error"),
            message: truncate_utf8_prefix(&msg, 512),
            is_timeout: false,
        },
        Err(GatewayError::Blocked {
            http_status,
            code,
            message,
        }) => GeminiUncertainOriginError {
            http_status,
            code,
            message: truncate_utf8_prefix(&message, 512),
            is_timeout: matches!(http_status, 408 | 504),
        },
        Err(err) => GeminiUncertainOriginError {
            http_status: err.http_status(),
            code: CompactString::const_new("upstream_error"),
            message: truncate_utf8_prefix(&err.to_string(), 512),
            is_timeout: err.is_timeout(),
        },
    }
}

pub struct CragGeminiResponse<Body = CodexBodyStream> {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Body,
}

struct InFlightUdsRequest<F> {
    _sender: http1::SendRequest<Full<Bytes>>,
    response: Pin<Box<F>>,
}

struct DeferDropOnAbort<T: Send + 'static> {
    target: Option<TurnTarget>,
    resource: Option<T>,
}

impl<T: Send + 'static> DeferDropOnAbort<T> {
    fn new(target: Option<TurnTarget>, resource: T) -> Self {
        Self {
            target,
            resource: Some(resource),
        }
    }

    fn disarm(&mut self) {
        self.target = None;
    }
}

impl<T: Send + 'static> Drop for DeferDropOnAbort<T> {
    fn drop(&mut self) {
        if let (Some(target), Some(resource)) = (self.target.take(), self.resource.take())
            && target.submitted()
        {
            target.defer_drop_until_cancelled(resource);
        }
    }
}

#[derive(Default)]
struct AdmissionBackoff {
    generation: u64,
    last_failure: Option<Instant>,
    blocked_until: Option<Instant>,
    probe_after: Option<Instant>,
}

impl AdmissionBackoff {
    fn allow(&mut self, now: Instant) -> bool {
        if self.blocked_until.is_none_or(|until| now >= until) {
            return true;
        }
        // Allow one recovery check halfway through the window. A cancelled
        // check cannot extend the original deadline.
        if self.probe_after.is_some_and(|at| now >= at) {
            self.probe_after = None;
            return true;
        }
        false
    }

    fn recovered(&mut self) {
        *self = Self {
            generation: self.generation.wrapping_add(1),
            ..Self::default()
        };
    }

    fn record(&mut self, generation: u64, started: Instant, timeout: bool) {
        let now = Instant::now();
        // A check that began before a valid reply cannot reopen the recovered host.
        if self.generation != generation || self.blocked_until.is_some_and(|until| until > now) {
            return;
        }
        // Allow a second full admission budget plus scheduling before suppressing checks.
        let repeated = self
            .last_failure
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(3));
        if repeated {
            self.last_failure = None;
            self.blocked_until = Some(now + Duration::from_millis(500));
            self.probe_after = Some(now + Duration::from_millis(250));
        } else {
            self.last_failure = Some(now);
        }
        if timeout || repeated {
            tracing::warn!(
                op = "infer-admit",
                reason = if timeout { "timeout" } else { "unavailable" },
                elapsed_ms = started.elapsed().as_millis() as u64,
                backoff_ms = if repeated { 500 } else { 0 },
                "Gemini host admission failed"
            );
        }
    }
}

pub const INVENTORY_UNAVAILABLE: &str = "gemini_inventory_unavailable";
pub const GEMINI_ENV_COLD: &str = "gemini_environment_warming";

pub fn is_host_block(code: &str) -> bool {
    matches!(
        code,
        "gemini_admission_unavailable" | "gemini_maintenance_draining"
    )
}

pub fn inventory_withdrawn(
    engine: &scheduler_core::SchedulerEngine,
    err: &scheduler_proto::ScheduleError,
) -> bool {
    matches!(err, scheduler_proto::ScheduleError::PoolExhausted { explain, .. }
        if explain.order.is_empty() && explain.excluded.is_empty())
        && engine.config_snapshot().raw.gemini_inventory_unavailable
}

/// One budget across inventory loss, maintenance and admission retries. Leave
/// time to render the actual 503 before the outer ingress timeout fires.
#[derive(Default)]
pub struct GeminiHostWait {
    until: Option<Instant>,
    reselections: u32,
}

impl GeminiHostWait {
    // A released lease cannot be reused under its old scheduler idempotency key.
    pub fn scheduler_attempt(&self, account_attempt: u32) -> u32 {
        account_attempt + self.reselections
    }

    pub async fn recovered(
        &mut self,
        client: &CragGeminiClient,
        engine: &scheduler_core::SchedulerEngine,
        reason: &str,
        admission: Option<(&str, Option<&str>)>,
        deadline: Instant,
    ) -> bool {
        let started = Instant::now();
        let until = *self.until.get_or_insert_with(|| {
            let remaining = deadline.saturating_duration_since(started);
            started
                + remaining
                    .saturating_sub(Duration::from_millis(100))
                    .min(Duration::from_secs(55))
        });
        let mut attempt = self.reselections as usize;
        let wait = async {
            let mut last_probe = client.host_recovery.lock().await;
            loop {
                let delay = DEFAULT_MAINTENANCE_RETRY_DELAYS_MS
                    [attempt.min(DEFAULT_MAINTENANCE_RETRY_DELAYS_MS.len() - 1)];
                if engine.config_snapshot().raw.gemini_inventory_unavailable {
                    // Only the topology owner may republish authorized members.
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    attempt += 1;
                    continue;
                }
                let Some((id, generation)) = admission else {
                    break;
                };
                if last_probe.is_some_and(|at| at >= started) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(delay)).await;
                attempt += 1;
                let probe = client.host_admission(Some(id), generation).await;
                if probe.is_err_and(is_host_block) {
                    continue;
                }
                // Even an account refusal proves the host answered. The next
                // scheduled dispatch must still perform its own admission check.
                *last_probe = Some(Instant::now());
                break;
            }
            // Pace the backlog instead of waking all waiters against one socket.
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let recovered =
            started < until && tokio::time::timeout_at(until.into(), wait).await.is_ok();
        tracing::info!(
            reason,
            wait_ms = started.elapsed().as_millis() as u64,
            outcome = if recovered { "recovered" } else { "timeout" },
            "Gemini host wait finished"
        );
        if recovered {
            self.reselections += 1;
        }
        recovered
    }
}

pub struct CragGeminiClient {
    project_root: PathBuf,
    fleet_store: Arc<dyn FleetSnapshotStore>,
    http_bridge: Arc<ApiDirectClient>,
    connect_timeout: Duration,
    direct_dialer: Option<Arc<ClusterDirectDialer>>,
    host_socket_override: Option<PathBuf>,
    craggemini_socket_override: Option<PathBuf>,
    direct_target_cache: Mutex<HashMap<(PathBuf, String), CachedDirectTarget>>,
    worker_caps_cache: Mutex<HashMap<String, CachedWorkerCaps>>,
    maintenance_retry_window: Option<Duration>,
    maintenance_retry_delays_ms: Option<Vec<u64>>,
    maintenance_observed_until: Mutex<Option<Instant>>,
    admission_backoff: Mutex<AdmissionBackoff>,
    // One FIFO of request-owned probes per control socket. Dropping the waiting
    // request also drops its probe and immediately lets the next waiter lead.
    host_recovery: tokio::sync::Mutex<Option<Instant>>,
    turns: TurnPool,
}

impl CragGeminiClient {
    pub fn new(
        project_root: PathBuf,
        fleet_store: Arc<dyn FleetSnapshotStore>,
        http_bridge: Arc<ApiDirectClient>,
    ) -> Self {
        Self {
            project_root,
            fleet_store,
            http_bridge,
            connect_timeout: Duration::from_secs(10),
            direct_dialer: None,
            host_socket_override: None,
            craggemini_socket_override: None,
            direct_target_cache: Mutex::new(HashMap::new()),
            worker_caps_cache: Mutex::new(HashMap::new()),
            maintenance_retry_window: None,
            maintenance_retry_delays_ms: None,
            maintenance_observed_until: Mutex::new(None),
            admission_backoff: Mutex::default(),
            host_recovery: Default::default(),
            turns: TurnPool::default(),
        }
    }

    pub fn with_maintenance_retry_window(mut self, window: Duration) -> Self {
        self.maintenance_retry_window = Some(window);
        self
    }

    pub fn with_maintenance_retry_delays_ms(mut self, delays_ms: Vec<u64>) -> Self {
        self.maintenance_retry_delays_ms = Some(delays_ms);
        self
    }

    fn effective_maintenance_retry_window(&self) -> Duration {
        if let Some(window) = self.maintenance_retry_window {
            return window.min(Duration::from_millis(MAX_MAINTENANCE_RETRY_WINDOW_MS));
        }
        if let Ok(raw) = std::env::var("KIN_GEMINI_MAINTENANCE_RETRY_WINDOW_MS") {
            if let Ok(ms) = raw.trim().parse::<u64>() {
                return Duration::from_millis(ms.min(MAX_MAINTENANCE_RETRY_WINDOW_MS));
            }
        }
        DEFAULT_MAINTENANCE_RETRY_WINDOW
    }

    fn maintenance_retry_delay(&self, attempt: usize) -> Duration {
        let ms = if let Some(ref custom) = self.maintenance_retry_delays_ms {
            if custom.is_empty() {
                0
            } else {
                custom[attempt.min(custom.len() - 1)]
            }
        } else {
            DEFAULT_MAINTENANCE_RETRY_DELAYS_MS
                [attempt.min(DEFAULT_MAINTENANCE_RETRY_DELAYS_MS.len() - 1)]
        };
        Duration::from_millis(ms)
    }

    fn note_maintenance_observed(&self, window: Duration) {
        if window.is_zero() {
            return;
        }
        let until = Instant::now() + window;
        let mut guard = self.maintenance_observed_until.lock();
        if guard.is_none_or(|prev| until > prev) {
            *guard = Some(until);
        }
    }

    fn in_observed_maintenance_window(&self) -> bool {
        let guard = self.maintenance_observed_until.lock();
        guard.is_some_and(|until| Instant::now() < until)
    }

    pub fn with_direct_dialer(mut self, dialer: Arc<ClusterDirectDialer>) -> Self {
        self.direct_dialer = Some(dialer);
        self
    }

    pub fn with_turn_cache(mut self, cache: Arc<gateway_store::GatewayCache>) -> Self {
        self.turns.cache = Some(cache);
        self
    }

    pub fn with_host_socket(mut self, host_socket: PathBuf) -> Self {
        self.host_socket_override = Some(host_socket);
        self
    }

    pub fn with_craggemini_socket(mut self, socket_path: PathBuf) -> Self {
        self.craggemini_socket_override = Some(socket_path);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_turn_ttl_for_test(self, ttl: Duration) -> Self {
        self.turns.set_ttl_for_test(ttl);
        self
    }

    #[cfg(test)]
    pub(crate) fn set_local_lease_loss_after_for_test(&self, after: Option<Duration>) {
        self.turns.set_local_lease_loss_after_for_test(after);
    }

    pub fn direct_dialer(&self) -> Option<&Arc<ClusterDirectDialer>> {
        self.direct_dialer.as_ref()
    }

    /// Automatic ACP capability negotiation for the worker this request will be dispatched to
    /// (matching Node `targetSupportsAcpCustomAgent` / `targetSupportsAcpAdmission`):
    /// 1. host-managed `/infer-target` targets carry `capabilities` / `protocol_capabilities`;
    /// 2. every other path (`KIN_CRAGGEMINI_URL`, HTTP dataplane, explicit/legacy/kernel.json
    ///    sockets) probes the worker `GET /internal/health` with a TTL cache.
    ///
    /// Returns `None` when the worker cannot be probed or declares no ACP flags, so callers
    /// must never emit `custom_agent_profile` in that case.
    pub async fn resolve_target_capabilities(
        &self,
        vm: Option<&VmRuntimeRecord>,
        endpoint_path: &str,
        model: &str,
    ) -> Option<WorkerAcpCapabilities> {
        if std::env::var("KIN_GEMINI_MOCK_HTTP_URL").is_ok_and(|v| !v.trim().is_empty()) {
            return None;
        }
        let internal_token = vm
            .and_then(|v| v.worker_token_file.as_deref())
            .and_then(|p| self.fleet_store.read_token_cached(p).ok())
            .or_else(|| {
                std::env::var("KIN_CRAGGEMINI_INTERNAL_TOKEN")
                    .or_else(|_| std::env::var("KIN_INTERNAL_TOKEN"))
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| Arc::from(s.trim()))
            });

        let http_env_url = std::env::var("KIN_CRAGGEMINI_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                vm.and_then(|v| v.proxy_url.clone())
                    .filter(|u| v_is_http_dataplane(vm, u))
            });
        if let Some(base_url) = http_env_url {
            let key = format!("http:{}", base_url.trim_end_matches('/'));
            if let Some(hit) = self.cached_worker_caps(&key) {
                return hit;
            }
            let caps = probe_worker_health_http(&base_url, internal_token.as_deref()).await;
            return self.store_worker_caps(key, caps);
        }

        let plan = self
            .resolve_uds_dispatch_plan(vm, endpoint_path, model, &HeaderMap::new(), false, false)
            .await;
        if plan.maintenance_draining {
            return None;
        }
        if let Some(caps) = plan.caps {
            return (!caps.is_empty()).then_some(caps);
        }
        let key = format!("uds:{}", plan.sock_path.display());
        if let Some(hit) = self.cached_worker_caps(&key) {
            return hit;
        }
        let token = if plan.from_host_daemon {
            plan.token.as_deref().or(internal_token.as_deref())
        } else {
            internal_token.as_deref().or(plan.token.as_deref())
        };
        let caps = match self.dial_gemini_http1_sender(vm, &plan.sock_path).await {
            Ok((sender, _)) => probe_worker_health_uds(sender, token).await,
            Err(_) => None,
        };
        self.store_worker_caps(key, caps)
    }

    fn cached_worker_caps(&self, key: &str) -> Option<Option<WorkerAcpCapabilities>> {
        let cache = self.worker_caps_cache.lock();
        cache
            .get(key)
            .filter(|e| Instant::now() < e.expires_at)
            .map(|e| e.caps)
    }

    fn store_worker_caps(
        &self,
        key: String,
        caps: Option<WorkerAcpCapabilities>,
    ) -> Option<WorkerAcpCapabilities> {
        let caps = caps.filter(|c| !c.is_empty());
        let ttl = if caps.is_some() {
            WORKER_CAPS_TTL
        } else {
            WORKER_CAPS_NEGATIVE_TTL
        };
        let mut cache = self.worker_caps_cache.lock();
        if cache.len() >= MAX_CACHED_WORKER_CAPS {
            cache.clear();
        }
        cache.insert(
            key,
            CachedWorkerCaps {
                caps,
                expires_at: Instant::now() + ttl,
            },
        );
        caps
    }

    /// Test hook: forget every TTL-cached worker capability probe result.
    #[cfg(test)]
    pub(crate) fn clear_worker_caps_cache(&self) {
        self.worker_caps_cache.lock().clear();
    }

    pub fn invalidate_target_cache(&self, env_id: Option<&str>) {
        let mut cache = self.direct_target_cache.lock();
        match env_id {
            Some(id) => cache.retain(|(_, key_id), _| key_id != id),
            None => cache.clear(),
        }
    }

    pub async fn dispatch_gemini(
        &self,
        vm: Option<&VmRuntimeRecord>,
        outbound: &OutboundRequest<GeminiNativePayload>,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CragGeminiResponse<GeminiBody>, GatewayError> {
        self.dispatch_turn(
            vm,
            &mut outbound.clone(),
            first_byte_timeout,
            stream_idle_timeout,
            None,
            None,
        )
        .await
    }

    pub(crate) async fn dispatch_turn(
        &self,
        vm: Option<&VmRuntimeRecord>,
        outbound: &mut OutboundRequest<GeminiNativePayload>,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
        binding: Option<&scheduler_proto::GeminiTurnBinding>,
        session: Option<&str>,
    ) -> Result<CragGeminiResponse<GeminiBody>, GatewayError> {
        let sessions: Vec<String> = session.into_iter().map(str::to_owned).collect();
        self.dispatch_turn_with_maintenance(
            vm,
            outbound,
            first_byte_timeout,
            stream_idle_timeout,
            binding,
            &sessions,
            false,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn dispatch_turn_with_maintenance(
        &self,
        vm: Option<&VmRuntimeRecord>,
        outbound: &mut OutboundRequest<GeminiNativePayload>,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
        binding: Option<&scheduler_proto::GeminiTurnBinding>,
        sessions: &[String],
        defer_maintenance: bool,
        mut turn_meta: Option<&mut GeminiTurnDispatchMeta>,
    ) -> Result<CragGeminiResponse<GeminiBody>, GatewayError> {
        if let Some(meta) = turn_meta.as_deref_mut() {
            *meta = GeminiTurnDispatchMeta::default();
        }
        let mut turn = if binding.is_some_and(|entry| entry.api_key) {
            None
        } else {
            extract_target_env_id(vm, &outbound.endpoint_path, &outbound.headers)
                .ok_or_else(|| blocked("gemini_environment_required"))?;
            let session_keys: Vec<String> = sessions.iter().map(|s| digest(s)).collect();
            let mut busy_info = None;
            match self
                .turns
                .claim_session_keys_with_info(session_keys, Some(&mut busy_info))
                .await
            {
                Ok(guard) => Some(guard),
                Err(err) => {
                    if matches!(&err, GatewayError::Blocked { code, .. } if code == "gemini_operation_busy")
                        && let Some(meta) = turn_meta
                    {
                        meta.session_turn_busy = Some(busy_info.unwrap_or_default());
                    }
                    return Err(err);
                }
            }
        };
        let request_id = format!("gem_{}", uuid::Uuid::new_v4().simple());
        if let Some(envelope) = outbound
            .transport_envelope
            .as_mut()
            .and_then(serde_json::Value::as_object_mut)
        {
            envelope.insert(
                "request_id".to_owned(),
                serde_json::Value::String(request_id.clone()),
            );
        } else if let Some(guard) = turn.take() {
            guard.complete().await;
            return Err(blocked("gemini_turn_envelope_required"));
        }
        let target = turn
            .as_ref()
            .map(|guard| (guard.target.clone(), request_id.as_str()));
        let dispatch = self.dispatch_inner(
            vm,
            outbound,
            first_byte_timeout,
            stream_idle_timeout,
            target.as_ref(),
            binding,
            defer_maintenance,
        );
        let result = match turn.as_mut() {
            Some(guard) => tokio::select! {
                biased;
                _ = &mut guard.lost => {
                    if let Some(guard) = turn.take() {
                        let outcome = guard.abort_for_failover().await;
                        if let Some(meta) = turn_meta {
                            meta.abort_outcome = Some(outcome);
                        }
                    }
                    return Err(blocked("gemini_turn_state_unavailable"));
                }
                response = dispatch => response,
            },
            None => dispatch.await,
        };
        let mut result = result;
        if turn.as_ref().is_some_and(|guard| guard.target.submitted()) {
            // An explicit first-byte timeout (local timer, or the kernel's `504
            // first_byte_timeout`) is a slow turn, not an uncertain submission: cancel it and keep
            // the account out of this request, without the 5xx transient ban.
            // `(message, kernel_ended_turn)`: the kernel's own `504 first_byte_timeout` reply
            // proves its turn is over (it already cancelled it), so the session is released at
            // once; after a local timer the turn may still be running and must be cancelled and
            // confirmed first.
            let first_byte_timeout = match &mut result {
                Err(err) if is_local_first_byte_timeout(err) => Some((err.to_string(), false)),
                Ok(response) if response.status == StatusCode::GATEWAY_TIMEOUT => {
                    match tokio::time::timeout(
                        Duration::from_millis(250),
                        response.body.collect_bounded(64 * 1024),
                    )
                    .await
                    {
                        Ok(Ok(bytes)) => {
                            if is_kernel_first_byte_timeout_body(&bytes) {
                                Some((String::from_utf8_lossy(&bytes).into_owned(), true))
                            } else {
                                response.body = CodexBodyStream::Buffered(Some(bytes));
                                None
                            }
                        }
                        Ok(Err(_)) => {
                            response.body = CodexBodyStream::Buffered(None);
                            None
                        }
                        Err(_) => {
                            // Stalled/slow 504 body: keep `response.body` alive until `/cancel`
                            // finishes (#5444), then fall through to uncertain submission.
                            None
                        }
                    }
                }
                _ => None,
            };
            if let Some((message, kernel_ended_turn)) = first_byte_timeout {
                if let Some(guard) = turn.take() {
                    if kernel_ended_turn {
                        guard.complete().await;
                    } else {
                        let outcome = guard.abort_for_failover().await;
                        if let Some(meta) = turn_meta {
                            meta.abort_outcome = Some(outcome);
                        }
                    }
                }
                return Err(gemini_first_byte_timeout(message));
            }
            if result.is_err()
                || result
                    .as_ref()
                    .is_ok_and(|response| matches!(response.status.as_u16(), 408 | 502 | 504))
            {
                let env_id = extract_target_env_id(vm, &outbound.endpoint_path, &outbound.headers)
                    .unwrap_or_else(|| "unknown".to_owned());
                match &result {
                    Ok(resp) => {
                        tracing::warn!(
                            target: "gemini_submission_uncertain",
                            request_id = %request_id,
                            env_id = %env_id,
                            upstream_status = resp.status.as_u16(),
                            "craggemini returned ambiguous status after submit; aborting turn for failover"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            target: "gemini_submission_uncertain",
                            request_id = %request_id,
                            env_id = %env_id,
                            error = %err,
                            "craggemini transport error after submit; aborting turn for failover"
                        );
                    }
                }
                // Keep `result` (including any open response stream) alive until `/cancel`
                // finishes so EOF never races ahead of explicit cancellation (#5444).
                let abort_outcome = if let Some(guard) = turn.take() {
                    Some(guard.abort_for_failover().await)
                } else {
                    None
                };
                if let Some(meta) = turn_meta {
                    meta.abort_outcome = abort_outcome;
                    meta.original_error = Some(extract_uncertain_origin_error(result).await);
                }
                return Err(blocked("gemini_submission_uncertain"));
            }
        }
        if !result
            .as_ref()
            .is_ok_and(|response| response.status.is_success())
        {
            if let Some(guard) = turn.take() {
                guard.complete().await;
            }
        }
        let response = result?;
        Ok(CragGeminiResponse {
            status: response.status,
            headers: response.headers,
            body: GeminiBody::new(response.body, turn),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_inner(
        &self,
        vm: Option<&VmRuntimeRecord>,
        outbound: &OutboundRequest<GeminiNativePayload>,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
        target: Option<&(TurnTarget, &str)>,
        binding: Option<&scheduler_proto::GeminiTurnBinding>,
        defer_maintenance: bool,
    ) -> Result<CragGeminiResponse, GatewayError> {
        let model = outbound
            .payload
            .model
            .clone()
            .unwrap_or_else(|| "gemini-2.5-pro".to_owned());

        // 1. Optional raw Gemini HTTP mock URL (`KIN_GEMINI_MOCK_HTTP_URL`), e.g. `cli-replay serve`
        //    capturing sanitized `GeminiNativePayload` on `/v1beta/models/<model>:streamGenerateContent?alt=sse`.
        if let Ok(raw_mock) = std::env::var("KIN_GEMINI_MOCK_HTTP_URL") {
            let trimmed = raw_mock.trim();
            if !trimmed.is_empty() {
                let body_bytes =
                    Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                        GatewayError::Upstream(format!("serialize gemini payload: {e}"))
                    })?);
                let ep = ApiEndpointRecord {
                    id: vm
                        .map(|v| v.vm_id.clone())
                        .unwrap_or_else(|| "gemini_mock".into()),
                    node_key: vm
                        .map(|v| v.node_key.clone())
                        .unwrap_or_else(|| "gemini_env:mock".into()),
                    base_url: trimmed.to_owned(),
                    api_key: String::new(),
                    protocol: "gemini".into(),
                    proxy_url: None,
                    headers: BTreeMap::new(),
                    body_policy: None,
                    model_map: BTreeMap::new(),
                    enabled: true,
                    ..Default::default()
                };
                let path = format!("/v1beta/models/{model}:streamGenerateContent?alt=sse");
                if let Some((submission, _)) = target {
                    submission.arm(async { false })?;
                }
                let mut resp = self
                    .http_bridge
                    .dispatch_typed_http(
                        &ep,
                        &path,
                        model,
                        body_bytes,
                        HeaderMap::new(),
                        UpstreamTlsMode::Default,
                        first_byte_timeout,
                        stream_idle_timeout,
                    )
                    .await?;
                // The raw Google mock never receives an authenticated kernel request.
                resp.headers
                    .remove(gateway_platform::gemini_native::KERNEL_PROMPT_MASK_HEADER);
                return Ok(CragGeminiResponse {
                    status: resp.status,
                    headers: resp.headers,
                    body: CodexBodyStream::Http(resp.body),
                });
            }
        }

        let envelope_bytes =
            match &outbound.transport_envelope {
                Some(env) => Bytes::from(serde_json::to_vec(env).map_err(|e| {
                    GatewayError::Upstream(format!("serialize craggemini envelope: {e}"))
                })?),
                None => Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                    GatewayError::Upstream(format!("serialize gemini payload: {e}"))
                })?),
            };

        self.dispatch_raw_json(
            vm,
            outbound.endpoint_path.as_str(),
            &model,
            envelope_bytes,
            &outbound.headers,
            first_byte_timeout,
            stream_idle_timeout,
            target,
            binding,
            defer_maintenance,
        )
        .await
    }

    /// Dispatch Gemini / Antigravity Images (`POST /internal/v1/accounts/<id>/images/{generations,edits}`)
    /// matching `CragGemini` & `src/lib/gemini/handle-images.mjs`.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_images(
        &self,
        vm: Option<&VmRuntimeRecord>,
        kind: &str,
        payload: &serde_json::Value,
        headers: &HeaderMap,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
        binding: Option<&scheduler_proto::GeminiTurnBinding>,
    ) -> Result<CragGeminiResponse, GatewayError> {
        let op = if kind == "edits" {
            "edits"
        } else {
            "generations"
        };
        let acct = vm
            .and_then(|v| v.account_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let endpoint_path = match acct {
            Some(id) => format!("/internal/v1/accounts/{id}/images/{op}"),
            None => format!("/internal/v1/images/{op}"),
        };
        let model = payload
            .get("model")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("gemini-3.1-flash-image");
        let body_bytes = Bytes::from(serde_json::to_vec(payload).map_err(|e| {
            GatewayError::Upstream(format!("serialize gemini images payload: {e}"))
        })?);
        self.dispatch_raw_json(
            vm,
            &endpoint_path,
            model,
            body_bytes,
            headers,
            first_byte_timeout,
            stream_idle_timeout,
            None,
            binding,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_raw_json(
        &self,
        vm: Option<&VmRuntimeRecord>,
        endpoint_path: &str,
        model: &str,
        envelope_bytes: Bytes,
        extra_headers: &HeaderMap,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
        target: Option<&(TurnTarget, &str)>,
        binding: Option<&scheduler_proto::GeminiTurnBinding>,
        defer_maintenance: bool,
    ) -> Result<CragGeminiResponse, GatewayError> {
        let internal_token = vm
            .and_then(|v| v.worker_token_file.as_deref())
            .and_then(|p| self.fleet_store.read_token_cached(p).ok())
            .or_else(|| {
                std::env::var("KIN_CRAGGEMINI_INTERNAL_TOKEN")
                    .or_else(|_| std::env::var("KIN_INTERNAL_TOKEN"))
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| Arc::from(s.trim()))
            });

        // 2. Check if `CRAGGemini` (or `cli-replay acp-mock`) is configured over HTTP URL.
        let http_env_url = std::env::var("KIN_CRAGGEMINI_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                vm.and_then(|v| v.proxy_url.clone())
                    .filter(|u| v_is_http_dataplane(vm, u))
            });

        if let Some(base_url) = http_env_url {
            let mut hdrs = extra_headers.clone();
            hdrs.remove(HEADER_MAX_REQUEST_BYTES);
            if let Some(limit) = self
                .fleet_store
                .routing()
                .kernel_request_limit(envelope_bytes.len())
            {
                hdrs.insert(HEADER_MAX_REQUEST_BYTES, HeaderValue::from(limit));
            }
            if let Some(tok) = internal_token.as_deref() {
                if let Ok(hv) = HeaderValue::from_str(tok.trim()) {
                    hdrs.insert(HEADER_KIN_INTERNAL_TOKEN, hv.clone());
                    hdrs.insert(HEADER_INTERNAL_TOKEN, hv);
                }
            }
            let ep = ApiEndpointRecord {
                id: vm
                    .map(|v| v.vm_id.clone())
                    .unwrap_or_else(|| "craggemini".into()),
                node_key: vm
                    .map(|v| v.node_key.clone())
                    .unwrap_or_else(|| "gemini_env:http".into()),
                base_url,
                api_key: String::new(),
                protocol: "craggemini_internal".into(),
                proxy_url: None,
                headers: BTreeMap::new(),
                body_policy: None,
                model_map: BTreeMap::new(),
                enabled: true,
                ..Default::default()
            };
            if let Some((submission, request_id)) = target {
                let bridge = Arc::clone(&self.http_bridge);
                let endpoint = ep.clone();
                let path = cancel_path(endpoint_path)?;
                let body = cancel_payload(request_id)?;
                let mut headers = HeaderMap::new();
                for name in [HEADER_KIN_INTERNAL_TOKEN, HEADER_INTERNAL_TOKEN] {
                    if let Some(value) = hdrs.get(name) {
                        headers.insert(name, value.clone());
                    }
                }
                submission.arm(async move {
                    let Ok(response) = bridge
                        .dispatch_typed_http(
                            &endpoint,
                            &path,
                            String::new(),
                            body,
                            headers,
                            UpstreamTlsMode::Default,
                            CANCEL_LIMIT,
                            CANCEL_LIMIT,
                        )
                        .await
                    else {
                        return false;
                    };
                    confirmed_cancel(response.status, CodexBodyStream::Http(response.body)).await
                })?;
            }
            let resp = self
                .http_bridge
                .dispatch_typed_http(
                    &ep,
                    endpoint_path,
                    model.to_owned(),
                    envelope_bytes,
                    hdrs,
                    UpstreamTlsMode::Default,
                    first_byte_timeout,
                    stream_idle_timeout,
                )
                .await?;
            return Ok(CragGeminiResponse {
                status: resp.status,
                headers: resp.headers,
                body: CodexBodyStream::Http(resp.body),
            });
        }

        // 3. Default UDS dispatch to `CRAGGemini` socket (resolving explicit overrides,
        //    Node SSOT `KIN_GEMINI_HOST_SOCKET` / `/run/vm2api-gemini/control.sock` +
        //    `/run/vm2api-gemini/d/<slot>/kernel.sock` + `POST /infer-target`, and legacy
        //    `data/run/craggemini.sock` fallback), with bounded pre-TTFB maintenance wait-and-retry.
        // The caller waits for host recovery without a lease. Keep the observation
        // window and the shorter single-worker warmup independent of that handoff.
        let credential_generation = binding.and_then(|b| b.credential_generation.as_deref());
        let scheduled_host = defer_maintenance && binding.is_some();
        let observation_window = self.effective_maintenance_retry_window();
        let maintenance_window = if defer_maintenance {
            Duration::ZERO
        } else {
            observation_window
        };
        let mut maintenance_deadline: Option<Instant> = None;
        let mut maintenance_attempts: usize = 0;
        let mut saw_maintenance = false;
        let mut bypass_cache = false;

        loop {
            let mut plan = self
                .resolve_uds_dispatch_plan(
                    vm,
                    endpoint_path,
                    model,
                    extra_headers,
                    bypass_cache,
                    scheduled_host,
                )
                .await;

            if plan.maintenance_draining {
                let effective_window = if plan.single_env_cold {
                    // A sibling socket can survive a host restart. Verify the control
                    // plane before attributing the missing worker to this account.
                    if scheduled_host
                        && maintenance_attempts == 0
                        && let Err(code) = self
                            .host_admission(plan.account_id.as_deref(), credential_generation)
                            .await
                    {
                        if is_host_block(code) {
                            self.note_maintenance_observed(observation_window);
                        }
                        return Err(blocked(code));
                    }
                    observation_window.min(SINGLE_ENV_COLD_RETRY_WINDOW)
                } else {
                    saw_maintenance = true;
                    self.note_maintenance_observed(observation_window);
                    maintenance_window
                };
                if let Some((submission, _)) = target {
                    submission.rejected();
                }
                if let Some(wait) = self.next_maintenance_wait(
                    effective_window,
                    first_byte_timeout,
                    &mut maintenance_deadline,
                    &mut maintenance_attempts,
                ) {
                    self.invalidate_target_cache(plan.account_id.as_deref());
                    if !wait.is_zero() {
                        tokio::time::sleep(wait).await;
                    }
                    bypass_cache = true;
                    continue;
                }
                return Err(blocked(if plan.single_env_cold && defer_maintenance {
                    GEMINI_ENV_COLD
                } else {
                    "gemini_maintenance_draining"
                }));
            }

            let mut attempt = self
                .send_uds_request(
                    vm,
                    &plan,
                    internal_token.as_deref(),
                    &envelope_bytes,
                    extra_headers,
                    first_byte_timeout,
                    stream_idle_timeout,
                    target,
                    credential_generation,
                )
                .await;

            // If a cached host-daemon target failed pre-connect (worker restarted/rotated dir) or
            // rejected auth with 401 (rotated `internal_token`), invalidate cache and re-resolve once.
            let should_retry_fresh = plan.from_cache
                && match &attempt {
                    Err((_, pre_connect_failed)) if *pre_connect_failed => true,
                    Ok(resp) if resp.status == StatusCode::UNAUTHORIZED => true,
                    _ => false,
                };

            if should_retry_fresh {
                if let Some((submission, _)) = target {
                    submission.rejected();
                }
                if let Some((ref root, ref eid)) = plan.cache_key {
                    self.direct_target_cache
                        .lock()
                        .remove(&(root.clone(), eid.clone()));
                }
                let refreshed = self
                    .resolve_uds_dispatch_plan(
                        vm,
                        endpoint_path,
                        model,
                        extra_headers,
                        true,
                        scheduled_host,
                    )
                    .await;
                if refreshed.maintenance_draining {
                    // Re-enter the same cold-account / host decision without the stale target.
                    bypass_cache = true;
                    continue;
                }
                let target_changed = refreshed.sock_path != plan.sock_path
                    || refreshed.token.as_deref() != plan.token.as_deref()
                    || refreshed.endpoint_path != plan.endpoint_path;
                if target_changed {
                    plan = refreshed;
                    attempt = self
                        .send_uds_request(
                            vm,
                            &plan,
                            internal_token.as_deref(),
                            &envelope_bytes,
                            extra_headers,
                            first_byte_timeout,
                            stream_idle_timeout,
                            target,
                            credential_generation,
                        )
                        .await;
                }
            }

            match attempt {
                Ok(mut resp) => {
                    if resp.status == StatusCode::SERVICE_UNAVAILABLE {
                        if let Ok(bytes) = resp
                            .body
                            .collect_bounded(MAX_MAINTENANCE_BODY_SNIFF_BYTES)
                            .await
                        {
                            let body_text = String::from_utf8_lossy(&bytes);
                            if is_maintenance_draining_body(&body_text) {
                                saw_maintenance = true;
                                self.note_maintenance_observed(observation_window);
                                if let Some((submission, _)) = target {
                                    submission.rejected();
                                }
                                self.invalidate_target_cache(plan.account_id.as_deref());
                                if let Some(wait) = self.next_maintenance_wait(
                                    maintenance_window,
                                    first_byte_timeout,
                                    &mut maintenance_deadline,
                                    &mut maintenance_attempts,
                                ) {
                                    if !wait.is_zero() {
                                        tokio::time::sleep(wait).await;
                                    }
                                    bypass_cache = true;
                                    continue;
                                }
                                return Err(blocked("gemini_maintenance_draining"));
                            }
                            resp.body = CodexBodyStream::Buffered(Some(bytes));
                        }
                    }
                    return Ok(resp);
                }
                Err((err, pre_connect_failed)) => {
                    // A stale worker socket can still be discoverable during a restart.
                    // Only probe before submission, never on an ambiguous send/reset.
                    if scheduled_host && plan.from_host_daemon && pre_connect_failed {
                        self.invalidate_target_cache(plan.account_id.as_deref());
                        let id = extract_target_env_id(vm, endpoint_path, extra_headers);
                        if let Err(code) = self
                            .host_admission(id.as_deref(), credential_generation)
                            .await
                        {
                            if is_host_block(code) {
                                self.note_maintenance_observed(observation_window);
                            }
                            return Err(blocked(code));
                        }
                        return Err(blocked(GEMINI_ENV_COLD));
                    }
                    let is_connect_or_reset = matches!(&err, GatewayError::Upstream(_));
                    let in_maint = saw_maintenance || self.in_observed_maintenance_window();
                    if is_connect_or_reset && in_maint && !maintenance_window.is_zero() {
                        if let Some((submission, _)) = target {
                            submission.rejected();
                        }
                        self.invalidate_target_cache(plan.account_id.as_deref());
                        if let Some(wait) = self.next_maintenance_wait(
                            maintenance_window,
                            first_byte_timeout,
                            &mut maintenance_deadline,
                            &mut maintenance_attempts,
                        ) {
                            if !wait.is_zero() {
                                tokio::time::sleep(wait).await;
                            }
                            bypass_cache = true;
                            continue;
                        }
                        return Err(blocked("gemini_maintenance_draining"));
                    }
                    if pre_connect_failed && saw_maintenance {
                        if let Some((submission, _)) = target {
                            submission.rejected();
                        }
                        return Err(blocked("gemini_maintenance_draining"));
                    }
                    // The host admission check reported draining: wait out the same window.
                    if matches!(&err, GatewayError::Blocked { code, .. }
                        if code == "gemini_maintenance_draining")
                    {
                        saw_maintenance = true;
                        self.note_maintenance_observed(observation_window);
                        if let Some(wait) = self.next_maintenance_wait(
                            maintenance_window,
                            first_byte_timeout,
                            &mut maintenance_deadline,
                            &mut maintenance_attempts,
                        ) {
                            if !wait.is_zero() {
                                tokio::time::sleep(wait).await;
                            }
                            bypass_cache = true;
                            continue;
                        }
                    }
                    return Err(err);
                }
            }
        }
    }

    fn next_maintenance_wait(
        &self,
        maintenance_window: Duration,
        first_byte_timeout: Duration,
        deadline: &mut Option<Instant>,
        attempts: &mut usize,
    ) -> Option<Duration> {
        if maintenance_window.is_zero() || *attempts >= MAX_MAINTENANCE_RETRY_ATTEMPTS {
            return None;
        }
        let now = Instant::now();
        let effective_window = if first_byte_timeout.is_zero() {
            maintenance_window
        } else {
            maintenance_window.min(first_byte_timeout)
        };
        let end = *deadline.get_or_insert_with(|| now + effective_window);
        if now >= end {
            return None;
        }
        let step = self.maintenance_retry_delay(*attempts);
        *attempts += 1;
        Some(step.min(end.saturating_duration_since(now)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_uds_request(
        &self,
        vm: Option<&VmRuntimeRecord>,
        plan: &UdsDispatchPlan,
        fallback_token: Option<&str>,
        envelope_bytes: &Bytes,
        extra_headers: &HeaderMap,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
        target: Option<&(TurnTarget, &str)>,
        credential_generation: Option<&str>,
    ) -> Result<CragGeminiResponse, (GatewayError, bool)> {
        let (mut sender, gate_node) = self
            .dial_gemini_http1_sender(vm, &plan.sock_path)
            .await
            .map_err(|e| (e, true))?;

        // For host-managed CRAGGemini daemons (`d/<slot>/kernel.json` or `/infer-target`), each
        // worker has its own per-process `internal_token`, which must take precedence over any
        // global fallback token.
        let effective_token = if plan.from_host_daemon {
            plan.token.as_deref().or(fallback_token)
        } else {
            fallback_token.or(plan.token.as_deref())
        };

        let mut req_builder = Request::builder()
            .method(Method::POST)
            .uri(plan.endpoint_path.as_str())
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, envelope_bytes.len().to_string())
            .header(CONNECTION, "close");

        let is_images_route = plan.endpoint_path.contains("/images/");
        if let Some(limit) = self
            .fleet_store
            .routing()
            .kernel_request_limit(envelope_bytes.len())
        {
            req_builder = req_builder.header(HEADER_MAX_REQUEST_BYTES, limit);
        }
        let mut saw_account_id_hdr = false;
        for (k, v) in extra_headers {
            if k == HOST
                || k == CONTENT_TYPE
                || k == CONTENT_LENGTH
                || k == CONNECTION
                || k == HEADER_MAX_REQUEST_BYTES
                || k == HEADER_KIN_INTERNAL_TOKEN
                || k == HEADER_INTERNAL_TOKEN
            {
                continue;
            }
            if k == HEADER_ACCOUNT_ID {
                saw_account_id_hdr = true;
            }
            req_builder = req_builder.header(k, v);
        }
        if is_images_route && !saw_account_id_hdr {
            if let Some(acct_id) = plan.account_id.as_deref() {
                if let Ok(hv) = HeaderValue::from_str(acct_id) {
                    req_builder = req_builder.header(HEADER_ACCOUNT_ID, hv);
                }
            }
        }
        if let Some(tok) = effective_token.map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(hv) = HeaderValue::from_str(tok) {
                req_builder = req_builder
                    .header(HEADER_KIN_INTERNAL_TOKEN, hv.clone())
                    .header(HEADER_INTERNAL_TOKEN, hv);
            }
        }

        let http_req = req_builder
            .body(Full::new(envelope_bytes.clone()))
            .map_err(|e| {
                (
                    GatewayError::Upstream(format!("build craggemini UDS request: {e}")),
                    false,
                )
            })?;

        let prepared_cancel = if let Some((submission, request_id)) = target {
            let path = cancel_path(&plan.endpoint_path).map_err(|err| (err, false))?;
            let payload = cancel_payload(request_id).map_err(|err| (err, false))?;
            let mut request = Request::builder()
                .method(Method::POST)
                .uri(path)
                .header(HOST, "localhost")
                .header(CONTENT_TYPE, "application/json")
                .header(CONTENT_LENGTH, payload.len())
                .header(CONNECTION, "close");
            for name in [HEADER_KIN_INTERNAL_TOKEN, HEADER_INTERNAL_TOKEN] {
                if let Some(value) = http_req.headers().get(name) {
                    request = request.header(name, value);
                }
            }
            let cancel = request
                .body(Full::new(payload))
                .map_err(|_| (blocked("gemini_cancel_target_invalid"), false))?;
            let socket = plan.sock_path.clone();
            let remote = gate_node.map(|node| {
                (
                    node,
                    self.direct_dialer.clone(),
                    self.project_root.clone(),
                    vm.cloned(),
                )
            });
            Some((submission, cancel, socket, remote))
        } else {
            None
        };
        // Discovery and cached sockets identify a worker, never an authorization. Check
        // after dialing (including retries) so a stale scheduler snapshot cannot admit it.
        // Arm cancellation only AFTER admission succeeds so a client disconnect during
        // admission never triggers a spurious `/cancel` for an unsent turn.
        if credential_generation.is_some()
            || plan.from_host_daemon
            || vm.is_some_and(|v| v.node_key.starts_with("gemini_env:"))
        {
            let id = extract_target_env_id(vm, &plan.endpoint_path, extra_headers)
                .or_else(|| plan.account_id.clone());
            if let Err(code) = self
                .host_admission(id.as_deref(), credential_generation)
                .await
            {
                self.invalidate_target_cache(id.as_deref());
                return Err((blocked(code), false));
            }
        }
        if let Some((submission, cancel, socket, remote)) = prepared_cancel {
            submission
                .arm(async move {
                    match remote {
                        Some((node, Some(dialer), root, Some(record))) => {
                            match dialer
                                .try_dial_vm_slot(
                                    &root,
                                    &record,
                                    GateSocketKind::Kernel,
                                    CANCEL_LIMIT,
                                )
                                .await
                            {
                                DirectSlotDialOutcome::Connected { node_id, stream }
                                    if node_id == node =>
                                {
                                    send_cancel(stream, cancel).await
                                }
                                _ => {
                                    tracing::debug!(
                                        "Gemini remote kernel cancel dial did not connect to target node"
                                    );
                                    false
                                }
                            }
                        }
                        Some(_) => false,
                        None => match UnixStream::connect(&socket).await {
                            Ok(stream) => send_cancel(stream, cancel).await,
                            Err(err) => {
                                tracing::debug!(
                                    socket = %socket.display(),
                                    error_kind = ?err.kind(),
                                    "Gemini cancel UDS connect failed"
                                );
                                false
                            }
                        },
                    }
                })
                .map_err(|err| (err, false))?;
        }
        let send_fut = sender.send_request(http_req);
        let mut in_flight = DeferDropOnAbort::new(
            target.map(|(submission, _)| submission.clone()),
            InFlightUdsRequest {
                _sender: sender,
                response: Box::pin(send_fut),
            },
        );
        let response_fut = in_flight
            .resource
            .as_mut()
            .expect("in_flight initialized")
            .response
            .as_mut();
        let resp = if first_byte_timeout.is_zero() {
            response_fut.await.map_err(|e| {
                (
                    GatewayError::from(UpstreamStreamError::new(
                        UpstreamTransportKind::Connect,
                        format!("craggemini UDS send failed: {e}"),
                    )),
                    false,
                )
            })?
        } else {
            match tokio::time::timeout(first_byte_timeout, response_fut).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    return Err((
                        GatewayError::from(UpstreamStreamError::new(
                            UpstreamTransportKind::Connect,
                            format!("craggemini UDS send failed: {e}"),
                        )),
                        false,
                    ));
                }
                Err(_) => {
                    return Err((
                        GatewayError::from(UpstreamStreamError::new(
                            UpstreamTransportKind::Timeout,
                            format!(
                                "craggemini UDS first-byte timeout after {}ms",
                                first_byte_timeout.as_millis()
                            ),
                        )),
                        false,
                    ));
                }
            }
        };
        in_flight.disarm();

        let (parts, incoming) = resp.into_parts();
        Ok(CragGeminiResponse {
            status: parts.status,
            headers: parts.headers,
            body: CodexBodyStream::Uds {
                incoming,
                idle_timeout: stream_idle_timeout,
                finished: false,
            },
        })
    }

    async fn resolve_uds_dispatch_plan(
        &self,
        vm: Option<&VmRuntimeRecord>,
        endpoint_path: &str,
        model: &str,
        extra_headers: &HeaderMap,
        bypass_cache: bool,
        scheduled_host: bool,
    ) -> UdsDispatchPlan {
        let host_socket_env = std::env::var("KIN_GEMINI_HOST_SOCKET").ok();
        let craggemini_socket_env = std::env::var("KIN_CRAGGEMINI_SOCKET").ok();
        self.resolve_uds_dispatch_plan_with_env(
            vm,
            endpoint_path,
            model,
            extra_headers,
            bypass_cache,
            scheduled_host,
            host_socket_env.as_deref(),
            craggemini_socket_env.as_deref(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_uds_dispatch_plan_with_env(
        &self,
        vm: Option<&VmRuntimeRecord>,
        endpoint_path: &str,
        model: &str,
        extra_headers: &HeaderMap,
        bypass_cache: bool,
        scheduled_host: bool,
        host_socket_env: Option<&str>,
        craggemini_socket_env: Option<&str>,
    ) -> UdsDispatchPlan {
        // 1. Explicit local `vm.kernel_socket` if it actually exists on disk.
        //    Synthesized non-existent `vms/<id>/run/kernel.sock` paths from `runtime_view`
        //    are skipped so host-managed Gemini daemons still resolve cleanly.
        if let Some(sock) = vm.and_then(|v| v.kernel_socket.as_ref()) {
            if is_existing_uds_socket(sock) {
                let sibling_token = read_sibling_kernel_json_token(sock);
                return UdsDispatchPlan {
                    sock_path: sock.clone(),
                    endpoint_path: endpoint_path.to_owned(),
                    token: sibling_token,
                    account_id: vm.and_then(|v| v.account_id.as_deref().map(str::to_owned)),
                    cache_key: None,
                    from_cache: false,
                    from_host_daemon: false,
                    maintenance_draining: false,
                    single_env_cold: false,
                    caps: None,
                };
            }
        }

        // 2. Explicit `KIN_CRAGGEMINI_SOCKET` override.
        let explicit_craggemini_sock = self.craggemini_socket_override.clone().or_else(|| {
            craggemini_socket_env
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        });
        if let Some(sock) = explicit_craggemini_sock {
            let sibling_token = read_sibling_kernel_json_token(&sock);
            return UdsDispatchPlan {
                sock_path: sock,
                endpoint_path: endpoint_path.to_owned(),
                token: sibling_token,
                account_id: vm.and_then(|v| v.account_id.as_deref().map(str::to_owned)),
                cache_key: None,
                from_cache: false,
                from_host_daemon: false,
                maintenance_draining: false,
                single_env_cold: false,
                caps: None,
            };
        }

        let legacy_sock = self
            .project_root
            .join("data")
            .join("run")
            .join("craggemini.sock");
        let legacy_exists = is_existing_uds_socket(&legacy_sock);

        // 3. Node SSOT Gemini host socket resolution (`KIN_GEMINI_HOST_SOCKET` or default
        //    `/run/vm2api-gemini/control.sock`):
        //    a) Per-slot / sharded daemon discovery under `<host_socket_dir>/d/*/kernel.json`
        //       + `kernel.sock` (and fallback `/run/vm2api-gemini-native` when unset).
        //    b) `POST /infer-target` on `<host_socket>` when `vm` supplies `proxy_id` + `proxy_url`
        //       (covers cold workers or non-root `0711`/`0600` directories).
        let (host_socket, is_explicit_host) =
            resolve_gemini_host_socket_path(self.host_socket_override.as_deref(), host_socket_env);
        let direct_root = direct_runtime_root_for_host_socket(&host_socket);
        let target_env_id = extract_target_env_id(vm, endpoint_path, extra_headers);

        if let Some(ref root) = direct_root {
            let cache_id = target_env_id.as_deref().unwrap_or("");
            if !bypass_cache && !cache_id.is_empty() {
                let cached = {
                    let mut cache = self.direct_target_cache.lock();
                    let key = (root.clone(), cache_id.to_owned());
                    match cache.get(&key) {
                        Some(entry)
                            if Instant::now() < entry.expires_at
                                && is_existing_uds_socket(&entry.target.socket_path) =>
                        {
                            Some(entry.target.clone())
                        }
                        Some(_) => {
                            cache.remove(&key);
                            None
                        }
                        None => None,
                    }
                };
                if let Some(target) = cached {
                    let adapted_path = adapt_target_endpoint_path(endpoint_path, &target);
                    return UdsDispatchPlan {
                        sock_path: target.socket_path,
                        endpoint_path: adapted_path,
                        token: target.token,
                        account_id: target.account_id,
                        cache_key: Some((root.clone(), cache_id.to_owned())),
                        from_cache: true,
                        from_host_daemon: true,
                        maintenance_draining: false,
                        single_env_cold: false,
                        caps: target.caps,
                    };
                }
            }

            let allow_unqualified_scan = target_env_id.is_some() || !legacy_exists;
            let mut resolved = if allow_unqualified_scan {
                scan_direct_runtime_root(root, target_env_id.as_deref())
            } else {
                None
            };

            if resolved.is_none() && !is_explicit_host && allow_unqualified_scan {
                resolved = scan_direct_runtime_root(
                    Path::new(NATIVE_RUNTIME_ROOT),
                    target_env_id.as_deref(),
                );
            }

            let remote = resolved.is_none()
                && vm
                    .zip(self.direct_dialer.as_ref())
                    .is_some_and(|(vm, dialer)| {
                        dialer.resolve_vm_node_id(&self.project_root, vm).is_some()
                    });
            let mut host_draining = false;
            let mut warming = false;
            if resolved.is_none() && !remote {
                if let (Some(eid), Some(proxy_id), Some(proxy_url)) = (
                    target_env_id.as_deref(),
                    vm.and_then(|v| v.proxy_id.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                    vm.and_then(|v| v.proxy_url.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !v_is_http_dataplane(vm, s)),
                ) {
                    if is_existing_uds_socket(&host_socket) {
                        match self
                            .request_infer_target_via_host_socket(
                                &host_socket,
                                eid,
                                proxy_id,
                                proxy_url,
                                model,
                            )
                            .await
                        {
                            InferTargetOutcome::Resolved(t) => resolved = Some(t),
                            InferTargetOutcome::MaintenanceDraining => host_draining = true,
                            InferTargetOutcome::Warming => warming = true,
                            InferTargetOutcome::Unavailable => {}
                        }
                    }
                } else if is_existing_uds_socket(&host_socket)
                    && !legacy_exists
                    && target_env_id.is_some()
                {
                    warming = true;
                }
                // A scheduled host binding survives the control socket during a restart.
                // Do not require a prior drain observation or infer ownership from a path.
                if resolved.is_none() && !legacy_exists && target_env_id.is_some() {
                    let bound =
                        scheduled_host && vm.is_none_or(|v| v.node_key.starts_with("gemini_env:"));
                    host_draining |= bound
                        || (!is_existing_uds_socket(&host_socket)
                            && self.in_observed_maintenance_window());
                }
            }

            if host_draining || warming {
                let single_env_cold = warming
                    && (has_any_direct_worker_socket(root)
                        || (!is_explicit_host
                            && has_any_direct_worker_socket(Path::new(NATIVE_RUNTIME_ROOT))));
                return UdsDispatchPlan {
                    sock_path: host_socket,
                    endpoint_path: endpoint_path.to_owned(),
                    token: None,
                    account_id: target_env_id,
                    cache_key: None,
                    from_cache: false,
                    from_host_daemon: true,
                    maintenance_draining: true,
                    single_env_cold,
                    caps: None,
                };
            }

            if let Some(target) = resolved {
                let effective_cache_id = target_env_id
                    .as_deref()
                    .or(target.account_id.as_deref())
                    .map(str::to_owned);
                let cache_key = effective_cache_id.map(|id| (root.clone(), id));
                if let Some(ref key) = cache_key {
                    let mut cache = self.direct_target_cache.lock();
                    if cache.len() >= MAX_CACHED_TARGETS {
                        cache.clear();
                    }
                    cache.insert(
                        key.clone(),
                        CachedDirectTarget {
                            expires_at: Instant::now() + target.ttl,
                            target: target.clone(),
                        },
                    );
                }
                let adapted_path = adapt_target_endpoint_path(endpoint_path, &target);
                return UdsDispatchPlan {
                    sock_path: target.socket_path,
                    endpoint_path: adapted_path,
                    token: target.token,
                    account_id: target.account_id,
                    cache_key,
                    from_cache: false,
                    from_host_daemon: true,
                    maintenance_draining: false,
                    single_env_cold: false,
                    caps: target.caps,
                };
            }
        }

        // 4. Legacy `data/run/craggemini.sock` fallback (or remote cluster direct-gate path).
        if legacy_exists {
            return UdsDispatchPlan {
                sock_path: legacy_sock,
                endpoint_path: endpoint_path.to_owned(),
                token: None,
                account_id: vm.and_then(|v| v.account_id.as_deref().map(str::to_owned)),
                cache_key: None,
                from_cache: false,
                from_host_daemon: false,
                maintenance_draining: false,
                single_env_cold: false,
                caps: None,
            };
        }

        if self.direct_dialer.is_some() {
            if let Some(sock) = vm.and_then(|v| v.kernel_socket.clone()) {
                return UdsDispatchPlan {
                    sock_path: sock,
                    endpoint_path: endpoint_path.to_owned(),
                    token: None,
                    account_id: vm.and_then(|v| v.account_id.as_deref().map(str::to_owned)),
                    cache_key: None,
                    from_cache: false,
                    from_host_daemon: false,
                    maintenance_draining: false,
                    single_env_cold: false,
                    caps: None,
                };
            }
        }

        if is_existing_uds_socket(&host_socket) {
            tracing::warn!(
                env_id = target_env_id.as_deref().unwrap_or("<none>"),
                host_socket = %host_socket.display(),
                direct_root = direct_root.as_deref().map(|p| p.display().to_string()).unwrap_or_default(),
                legacy_sock = %legacy_sock.display(),
                "no live CRAGGemini daemon matched under Gemini host direct root; falling back to legacy socket"
            );
        }

        UdsDispatchPlan {
            sock_path: legacy_sock,
            endpoint_path: endpoint_path.to_owned(),
            token: None,
            account_id: vm.and_then(|v| v.account_id.as_deref().map(str::to_owned)),
            cache_key: None,
            from_cache: false,
            from_host_daemon: false,
            maintenance_draining: false,
            single_env_cold: false,
            caps: None,
        }
    }

    /// Asks the Gemini host whether `id` may start a turn; `Err` is the blocked code. Only the
    /// host's own refusal is `gemini_environment_conflict`. A draining or busy host keeps its
    /// code, and a host with no usable answer within the budget is `gemini_admission_unavailable`:
    /// neither is a verdict on the account.
    async fn host_admission(
        &self,
        id: Option<&str>,
        credential_generation: Option<&str>,
    ) -> Result<(), &'static str> {
        const DENIED: &str = "gemini_environment_conflict";
        const UNAVAILABLE: &str = "gemini_admission_unavailable";
        let Some(id) = id.filter(|id| !id.is_empty()) else {
            return Err(DENIED);
        };
        let generation = {
            let mut backoff = self.admission_backoff.lock();
            if !backoff.allow(Instant::now()) {
                return Err(UNAVAILABLE);
            }
            backoff.generation
        };
        let (socket, _) = resolve_gemini_host_socket_path(
            self.host_socket_override.as_deref(),
            std::env::var("KIN_GEMINI_HOST_SOCKET").ok().as_deref(),
        );
        let host_failure = |status: StatusCode, reply: &Value| {
            match (status, reply.get("code").and_then(Value::as_str)) {
                (StatusCode::SERVICE_UNAVAILABLE, Some("gemini_maintenance_draining")) => {
                    "gemini_maintenance_draining"
                }
                (StatusCode::CONFLICT, Some("gemini_operation_busy")) => "gemini_operation_busy",
                // Unknown or unauthorized environment.
                (StatusCode::CONFLICT | StatusCode::NOT_FOUND, _) => DENIED,
                _ => UNAVAILABLE,
            }
        };
        let check = async {
            let data = Bytes::from(
                serde_json::to_vec(&serde_json::json!({"id": id})).map_err(|_| UNAVAILABLE)?,
            );
            let read = |path| Self::admission_read(&socket, path, data.clone());
            let (status, reply) = read("/infer-admit").await.ok_or(UNAVAILABLE)?;
            match status {
                StatusCode::OK => {
                    // A host replacement can commit before the next topology refresh.
                    if reply["credential_generation"].as_str() != credential_generation {
                        return Err(DENIED);
                    }
                    return match reply.get("allowed").and_then(Value::as_bool) {
                        Some(true) => Ok(()),
                        Some(false) => Err(DENIED),
                        None => Err(UNAVAILABLE),
                    };
                }
                // Only the legacy control socket's unknown-operation reply permits fallback.
                StatusCode::NOT_FOUND if reply.as_object().is_some_and(|o| o.is_empty()) => {}
                _ => return Err(host_failure(status, &reply)),
            }

            let (status, env) = read("/get").await.ok_or(UNAVAILABLE)?;
            if status != StatusCode::OK {
                return Err(host_failure(status, &env));
            }
            if env.get("id").and_then(Value::as_str) != Some(id)
                || env["credential_generation"].as_str() != credential_generation
                || env.get("auth_state").and_then(Value::as_str) != Some("authorized")
            {
                return Err(DENIED);
            }
            // /get bypasses draining. This read-only lookup runs under the legacy host's
            // maintenance lock and checks maintenance.pending without releasing a seat.
            let (status, candidate) = read("/license-release-candidate")
                .await
                .ok_or(UNAVAILABLE)?;
            if status != StatusCode::OK {
                return Err(host_failure(status, &candidate));
            }
            let seat_required = candidate
                .get("seat_required")
                .and_then(Value::as_bool)
                .ok_or(UNAVAILABLE)?;
            match candidate.get("permit_sha256") {
                Some(Value::Null) => Ok(()),
                Some(Value::String(hash))
                    if seat_required
                        && hash.len() == 64
                        && hash.bytes().all(|b| b.is_ascii_hexdigit()) =>
                {
                    Ok(())
                }
                _ => Err(DENIED),
            }
        };
        let budget = self.connect_timeout.min(Duration::from_secs(2));
        let started = Instant::now();
        let result = tokio::time::timeout(budget, check).await;
        if matches!(result, Err(_) | Ok(Err(UNAVAILABLE))) {
            self.admission_backoff
                .lock()
                .record(generation, started, result.is_err());
        } else {
            // A valid response (including an explicit refusal) proves the host
            // is responsive, even when another in-flight check opened backoff.
            self.admission_backoff.lock().recovered();
        }
        result.unwrap_or(Err(UNAVAILABLE))
    }

    async fn admission_read(
        socket: &Path,
        path: &'static str,
        data: Bytes,
    ) -> Option<(StatusCode, Value)> {
        let stream = UnixStream::connect(socket).await.ok()?;
        let (mut sender, connection) = http1::Builder::new()
            .handshake(TokioIo::new(stream))
            .await
            .ok()?;
        let request = Request::post(path)
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, data.len())
            .header(CONNECTION, "close")
            .body(Full::new(data))
            .ok()?;
        let read = async move {
            let response = sender.send_request(request).await.ok()?;
            let status = response.status();
            let mut body = CodexBodyStream::Uds {
                incoming: response.into_body(),
                idle_timeout: Duration::ZERO,
                finished: false,
            };
            let bytes = body
                .collect_bounded(MAX_INFER_TARGET_RESPONSE_BYTES + 1)
                .await
                .ok()?;
            if bytes.len() > MAX_INFER_TARGET_RESPONSE_BYTES {
                return None;
            }
            Some((status, serde_json::from_slice(&bytes).ok()?))
        };
        tokio::pin!(read);
        tokio::select! {
            _ = connection => read.await,
            reply = &mut read => reply,
        }
    }

    async fn request_infer_target_via_host_socket(
        &self,
        host_socket: &Path,
        env_id: &str,
        proxy_id: &str,
        proxy_url: &str,
        model: &str,
    ) -> InferTargetOutcome {
        let proxy_sha256 = hex::encode(Sha256::digest(proxy_url.as_bytes()));
        let payload = serde_json::json!({
            "id": env_id,
            "proxy_id": proxy_id,
            "proxy_url": proxy_url,
            "proxy_sha256": proxy_sha256,
            "model": model,
        });
        let Ok(vec_bytes) = serde_json::to_vec(&payload) else {
            return InferTargetOutcome::Unavailable;
        };
        let body_bytes = Bytes::from(vec_bytes);
        let timeout = self.connect_timeout.min(Duration::from_secs(5));

        let stream = match tokio::time::timeout(timeout, UnixStream::connect(host_socket)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) && self.in_observed_maintenance_window() =>
            {
                return InferTargetOutcome::MaintenanceDraining;
            }
            _ => return InferTargetOutcome::Unavailable,
        };
        let Ok((mut sender, conn)) = http1::Builder::new().handshake(TokioIo::new(stream)).await
        else {
            return if self.in_observed_maintenance_window() {
                InferTargetOutcome::MaintenanceDraining
            } else {
                InferTargetOutcome::Unavailable
            };
        };
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let Ok(req) = Request::builder()
            .method(Method::POST)
            .uri("/infer-target")
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, body_bytes.len().to_string())
            .header(CONNECTION, "close")
            .body(Full::new(body_bytes))
        else {
            return InferTargetOutcome::Unavailable;
        };

        let Ok(Ok(resp)) = tokio::time::timeout(timeout, sender.send_request(req)).await else {
            return if self.in_observed_maintenance_window() {
                InferTargetOutcome::MaintenanceDraining
            } else {
                InferTargetOutcome::Unavailable
            };
        };
        let status = resp.status();
        let Ok(Ok(collected_body)) =
            tokio::time::timeout(timeout, resp.into_body().collect()).await
        else {
            return if self.in_observed_maintenance_window() {
                InferTargetOutcome::MaintenanceDraining
            } else {
                InferTargetOutcome::Unavailable
            };
        };
        let collected = collected_body.to_bytes();
        if matches!(
            status,
            StatusCode::SERVICE_UNAVAILABLE | StatusCode::CONFLICT
        ) {
            let text = String::from_utf8_lossy(&collected);
            if is_maintenance_draining_body(&text) {
                return InferTargetOutcome::MaintenanceDraining;
            }
            if text.to_ascii_lowercase().contains("gemini_operation_busy") {
                return InferTargetOutcome::Warming;
            }
            return InferTargetOutcome::Unavailable;
        }
        if status != StatusCode::OK || collected.len() > MAX_INFER_TARGET_RESPONSE_BYTES {
            return InferTargetOutcome::Unavailable;
        }
        let Ok(raw) = serde_json::from_slice::<InferTargetResponse>(&collected) else {
            return InferTargetOutcome::Unavailable;
        };
        if !raw.direct {
            return match raw.reason.as_deref().map(str::trim) {
                Some("warming" | "starting") => InferTargetOutcome::Warming,
                Some("draining") => InferTargetOutcome::MaintenanceDraining,
                _ => InferTargetOutcome::Unavailable,
            };
        }
        match parse_valid_infer_target(raw) {
            Some(target) => InferTargetOutcome::Resolved(target),
            None => InferTargetOutcome::Unavailable,
        }
    }

    async fn dial_gemini_http1_sender(
        &self,
        vm: Option<&VmRuntimeRecord>,
        sock_path: &std::path::Path,
    ) -> Result<
        (
            http1::SendRequest<Full<Bytes>>,
            Option<compact_str::CompactString>,
        ),
        GatewayError,
    > {
        if let (Some(vm_rec), Some(dialer)) = (vm, &self.direct_dialer) {
            let gate_timeout = self
                .connect_timeout
                .min(Duration::from_millis(GATE_DIAL_TIMEOUT_MS))
                .max(Duration::from_millis(200));
            match dialer
                .try_dial_vm_slot(
                    &self.project_root,
                    vm_rec,
                    GateSocketKind::Kernel,
                    gate_timeout,
                )
                .await
            {
                DirectSlotDialOutcome::LocalOnly => {}
                DirectSlotDialOutcome::Connected { node_id, stream } => {
                    match http1::Builder::new().handshake(TokioIo::new(stream)).await {
                        Ok((sender, conn)) => {
                            tokio::spawn(async move {
                                let _ = conn.await;
                            });
                            return Ok((sender, Some(node_id)));
                        }
                        Err(e) => {
                            let hs_err = GateDialError::Unreachable(format!(
                                "craggemini gate handshake failed: {e}"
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
                    format!("connect craggemini UDS {} failed: {e}", sock_path.display()),
                )));
            }
            Err(_) => {
                return Err(GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Timeout,
                    format!("connect craggemini UDS {} timed out", sock_path.display()),
                )));
            }
        };

        let (sender, conn) = http1::Builder::new()
            .handshake(TokioIo::new(stream))
            .await
            .map_err(|e| {
                GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("craggemini UDS handshake failed: {e}"),
                ))
            })?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok((sender, None))
    }
}

fn parse_worker_health_caps(bytes: &[u8]) -> Option<WorkerAcpCapabilities> {
    if bytes.len() > MAX_WORKER_HEALTH_BYTES {
        return None;
    }
    let health: Value = serde_json::from_slice(bytes).ok()?;
    let caps = WorkerAcpCapabilities::from_worker_json(
        health.get("capabilities"),
        health.get("protocol_capabilities"),
    );
    (!caps.is_empty()).then_some(caps)
}

async fn probe_worker_health_uds(
    mut sender: http1::SendRequest<Full<Bytes>>,
    token: Option<&str>,
) -> Option<WorkerAcpCapabilities> {
    let mut builder = Request::builder()
        .method(Method::GET)
        .uri("/internal/health")
        .header(HOST, "localhost")
        .header(CONNECTION, "close");
    if let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) {
        builder = builder.header(HEADER_KIN_INTERNAL_TOKEN, tok);
    }
    let req = builder.body(Full::new(Bytes::new())).ok()?;
    let resp = tokio::time::timeout(WORKER_CAPS_PROBE_TIMEOUT, sender.send_request(req))
        .await
        .ok()?
        .ok()?;
    if resp.status() != StatusCode::OK {
        return None;
    }
    let body = tokio::time::timeout(WORKER_CAPS_PROBE_TIMEOUT, resp.into_body().collect())
        .await
        .ok()?
        .ok()?
        .to_bytes();
    parse_worker_health_caps(&body)
}

async fn probe_worker_health_http(
    base_url: &str,
    token: Option<&str>,
) -> Option<WorkerAcpCapabilities> {
    let client = reqwest::Client::builder()
        .timeout(WORKER_CAPS_PROBE_TIMEOUT)
        .no_proxy()
        .build()
        .ok()?;
    let url = format!("{}/internal/health", base_url.trim_end_matches('/'));
    let mut req = client.get(url);
    if let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header(HEADER_KIN_INTERNAL_TOKEN, tok);
    }
    let resp = req.send().await.ok()?;
    if resp.status() != reqwest::StatusCode::OK {
        return None;
    }
    let body = resp.bytes().await.ok()?;
    parse_worker_health_caps(&body)
}

fn is_maintenance_draining_body(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("gemini_maintenance_draining")
        || lower.contains("acp_worker_draining")
        || lower.contains("kernel_stopping")
}

fn cancel_path(path: &str) -> Result<String, GatewayError> {
    let prefix = path
        .strip_suffix("/messages")
        .or_else(|| path.strip_suffix("/responses/compact"))
        .ok_or_else(|| blocked("gemini_cancel_target_invalid"))?;
    Ok(format!("{prefix}/cancel"))
}

fn cancel_payload(request_id: &str) -> Result<Bytes, GatewayError> {
    if request_id.is_empty()
        || request_id.len() > 128
        || !request_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(blocked("gemini_cancel_target_invalid"));
    }
    Ok(Bytes::from(
        serde_json::json!({"request_id": request_id}).to_string(),
    ))
}

async fn send_cancel<Stream>(stream: Stream, request: Request<Full<Bytes>>) -> bool
where
    Stream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = match http1::Builder::new().handshake(TokioIo::new(stream)).await
    {
        Ok(pair) => pair,
        Err(err) => {
            tracing::debug!(error = %err, "Gemini cancel HTTP/1 handshake failed");
            return false;
        }
    };
    let read = async move {
        let response = match sender.send_request(request).await {
            Ok(resp) => resp,
            Err(err) => {
                tracing::debug!(error = %err, "Gemini cancel HTTP/1 request failed");
                return false;
            }
        };
        confirmed_cancel(
            response.status(),
            CodexBodyStream::Uds {
                incoming: response.into_body(),
                idle_timeout: CANCEL_LIMIT,
                finished: false,
            },
        )
        .await
    };
    tokio::pin!(read);
    tokio::select! {
        _ = connection => read.await,
        confirmed = &mut read => confirmed,
    }
}

async fn confirmed_cancel(status: StatusCode, mut body: CodexBodyStream) -> bool {
    if status != StatusCode::OK {
        tracing::debug!(
            status = status.as_u16(),
            "Gemini cancel returned non-200 status"
        );
        return false;
    }
    let bytes = match body.collect_bounded(4097).await {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::debug!(error = %err, "Gemini cancel response body read failed");
            return false;
        }
    };
    if bytes.len() > 4096 {
        tracing::debug!("Gemini cancel response exceeded size limit");
        return false;
    }
    let confirmed = serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|value| {
        value.get("cancelled").and_then(serde_json::Value::as_bool) == Some(true)
    });
    if !confirmed {
        let cancelled = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|value| value.get("cancelled").cloned());
        tracing::debug!(
            ?cancelled,
            "Gemini cancel response did not confirm cancellation"
        );
    }
    confirmed
}

fn v_is_http_dataplane(vm: Option<&VmRuntimeRecord>, url: &str) -> bool {
    (url.starts_with("http://") || url.starts_with("https://"))
        && vm.is_some_and(|v| {
            v.dataplane.eq_ignore_ascii_case("http")
                || v.dataplane.eq_ignore_ascii_case("http_mock")
                || v.dataplane.eq_ignore_ascii_case("acp_http")
        })
}

/// Resolve the Gemini host control socket matching Node SSOT (`src/lib/gemini/host-client.mjs`):
/// explicit override -> `KIN_GEMINI_HOST_SOCKET` -> `/run/vm2api-gemini/control.sock`.
/// Returns `(socket_path, is_explicit)`.
pub(crate) fn resolve_gemini_host_socket_path(
    override_path: Option<&Path>,
    env_val: Option<&str>,
) -> (PathBuf, bool) {
    if let Some(p) = override_path.filter(|p| !p.as_os_str().is_empty()) {
        return (p.to_path_buf(), true);
    }
    if let Some(trimmed) = env_val.map(str::trim).filter(|s| !s.is_empty()) {
        return (PathBuf::from(trimmed), true);
    }
    (PathBuf::from(DEFAULT_GEMINI_HOST_SOCKET), false)
}

/// Derive the per-slot / sharded direct daemon root `<host_socket_dir>/d` matching
/// `scripts/gemini-host.py::_direct_runtime_root()`.
pub(crate) fn direct_runtime_root_for_host_socket(host_socket: &Path) -> Option<PathBuf> {
    host_socket
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("d"))
}

fn extract_account_id_from_path(endpoint_path: &str) -> Option<&str> {
    let rest = endpoint_path.strip_prefix("/internal/v1/accounts/")?;
    let id = rest.split('/').next()?.trim();
    if id.is_empty() { None } else { Some(id) }
}

fn extract_target_env_id(
    vm: Option<&VmRuntimeRecord>,
    endpoint_path: &str,
    extra_headers: &HeaderMap,
) -> Option<String> {
    if let Some(id) = extract_account_id_from_path(endpoint_path) {
        return Some(id.to_owned());
    }
    if let Some(id) = vm
        .and_then(|v| v.account_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(id.to_owned());
    }
    if let Some(id) = vm
        .and_then(|v| v.node_key.strip_prefix("gemini_env:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(id.to_owned());
    }
    if let Some(id) = vm
        .map(|v| v.vm_id.as_str().trim())
        .filter(|s| !s.is_empty())
    {
        return Some(id.to_owned());
    }
    extra_headers
        .get(HEADER_ACCOUNT_ID)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn is_existing_uds_socket(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        meta.file_type().is_socket()
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn read_kernel_json_meta(kernel_json: &Path) -> Option<KernelJsonMeta> {
    let meta = std::fs::metadata(kernel_json).ok()?;
    if !meta.is_file() || meta.len() > MAX_KERNEL_JSON_BYTES {
        return None;
    }
    let raw = std::fs::read_to_string(kernel_json).ok()?;
    let parsed: KernelJsonFile = serde_json::from_str(&raw).ok()?;
    let internal_token = parsed
        .internal_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Arc::from);
    let vm_id = parsed
        .vm_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let is_pool_mode = !parsed.accounts.is_empty();
    let mut account_ids = Vec::with_capacity(parsed.accounts.len());
    for acc in parsed.accounts {
        if let Some(id) = acc
            .account_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !account_ids.iter().any(|existing| existing == id) {
                account_ids.push(id.to_owned());
            }
        }
        if let Some(id) = acc
            .env_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !account_ids.iter().any(|existing| existing == id) {
                account_ids.push(id.to_owned());
            }
        }
    }
    Some(KernelJsonMeta {
        internal_token,
        vm_id,
        account_ids,
        is_pool_mode,
    })
}

fn read_sibling_kernel_json_token(sock_path: &Path) -> Option<Arc<str>> {
    let cfg_path = sock_path.parent()?.join("kernel.json");
    read_kernel_json_meta(&cfg_path)?.internal_token
}

fn file_mtime_or_epoch(path: &Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(UNIX_EPOCH)
}

fn has_any_direct_worker_socket(direct_root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(direct_root) else {
        return false;
    };
    for entry in entries.take(MAX_DIRECT_SCAN_ENTRIES).flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let sock = dir.join("kernel.sock");
        if is_existing_uds_socket(&sock) {
            return true;
        }
    }
    false
}

fn scan_direct_runtime_root(
    direct_root: &Path,
    env_id: Option<&str>,
) -> Option<ResolvedDirectTarget> {
    let entries = std::fs::read_dir(direct_root).ok()?;
    let mut best: Option<(SystemTime, PathBuf, ResolvedDirectTarget)> = None;

    for entry in entries.take(MAX_DIRECT_SCAN_ENTRIES).flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let sock = dir.join("kernel.sock");
        if !is_existing_uds_socket(&sock) {
            continue;
        }
        let cfg_path = dir.join("kernel.json");
        let Some(meta) = read_kernel_json_meta(&cfg_path) else {
            continue;
        };

        let matched = match env_id {
            Some(eid) => {
                meta.account_ids.iter().any(|id| id == eid) || meta.vm_id.as_deref() == Some(eid)
            }
            None => true,
        };
        if !matched {
            continue;
        }

        let mtime = std::fs::metadata(&sock)
            .and_then(|m| m.modified())
            .unwrap_or_else(|_| file_mtime_or_epoch(&cfg_path));
        let matched_id = env_id
            .map(str::to_owned)
            .or_else(|| meta.account_ids.first().cloned())
            .or(meta.vm_id);
        let message_path = if meta.is_pool_mode {
            match matched_id.as_deref() {
                Some(id) => format!("/internal/v1/accounts/{id}/messages"),
                None => "/internal/v1/messages".to_owned(),
            }
        } else {
            "/internal/v1/messages".to_owned()
        };
        let account_id = if meta.is_pool_mode { matched_id } else { None };
        let candidate = ResolvedDirectTarget {
            socket_path: sock,
            token: meta.internal_token,
            message_path,
            account_id,
            ttl: DIRECT_SCAN_CACHE_TTL,
            caps: None,
        };

        let replace = match &best {
            None => true,
            Some((best_mtime, best_dir, _)) => {
                mtime > *best_mtime || (mtime == *best_mtime && dir > *best_dir)
            }
        };
        if replace {
            best = Some((mtime, dir, candidate));
        }
    }

    best.map(|(_, _, target)| target)
}

fn parse_valid_infer_target(raw: InferTargetResponse) -> Option<ResolvedDirectTarget> {
    if !raw.direct {
        return None;
    }
    let sock_str = raw.socket_path.as_deref()?.trim();
    let sock_path = PathBuf::from(sock_str);
    if !sock_path.is_absolute() {
        return None;
    }
    let token = raw
        .token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Arc::from)?;
    let message_path = raw
        .message_path
        .as_deref()
        .map(str::trim)
        .filter(|s| s.starts_with("/internal/"))?
        .to_owned();
    let account_id = raw
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let ttl_ms = raw
        .ttl_ms
        .filter(|&ms| (1_000..=120_000).contains(&ms))
        .unwrap_or(DEFAULT_INFER_TARGET_TTL_MS);
    let caps = WorkerAcpCapabilities::from_worker_json(
        raw.capabilities.as_ref(),
        raw.protocol_capabilities.as_ref(),
    );
    Some(ResolvedDirectTarget {
        socket_path: sock_path,
        token: Some(token),
        message_path,
        account_id,
        ttl: Duration::from_millis(ttl_ms),
        caps: Some(caps),
    })
}

fn adapt_target_endpoint_path(requested_path: &str, target: &ResolvedDirectTarget) -> String {
    if requested_path.ends_with("/responses/compact") {
        if let Some(prefix) = target.message_path.strip_suffix("/messages") {
            return format!("{prefix}/responses/compact");
        }
        return requested_path.to_owned();
    }
    if requested_path.ends_with("/images/edits") || requested_path.ends_with("/images/generations")
    {
        let subpath = if requested_path.ends_with("/images/edits") {
            "/images/edits"
        } else {
            "/images/generations"
        };
        if let Some(prefix) = target.message_path.strip_suffix("/messages") {
            return format!("{prefix}{subpath}");
        }
        if let Some(acct_id) = target.account_id.as_deref() {
            return format!("/internal/v1/accounts/{acct_id}{subpath}");
        }
        return format!("/internal/v1{subpath}");
    }
    if requested_path.ends_with("/messages") {
        return target.message_path.clone();
    }
    requested_path.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster_direct::ClusterDirectLinkConfig;
    use crate::cluster_direct::tests::{build_mock_gate_acceptor, make_mock_gate_tls_identity};
    use compact_str::CompactString;
    use gateway_store::{RoutingSnapshot, StoreError};
    use http::Response;
    use hyper::body::Incoming;
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use std::convert::Infallible;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct DummyFleet;
    impl FleetSnapshotStore for DummyFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot {
                raw: serde_json::json!({"failover":{"max_request_mib":96}}),
                ..Default::default()
            })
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
            Ok(Arc::from("gemini-slot-tok"))
        }
    }

    #[tokio::test]
    async fn craggemini_client_dispatches_remote_slot_via_tls13_direct_gate() {
        let (cert, key, pin) = make_mock_gate_tls_identity(9001);
        let acceptor = build_mock_gate_acceptor(cert, key);
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gate_addr = tcp_listener.local_addr().unwrap();
        let gate_hits = Arc::new(AtomicUsize::new(0));

        let gate_tok = "m".repeat(64);
        let srv_tok = gate_tok.clone();
        let srv_hits = Arc::clone(&gate_hits);
        let gate_task = tokio::spawn(async move {
            if let Ok((tcp, _)) = tcp_listener.accept().await {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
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
                if parts.len() != 4 || parts[0] != "KSG1" || parts[1] != srv_tok {
                    let _ = tls.write_all(b"ERR auth\n").await;
                    return;
                }
                srv_hits.fetch_add(1, Ordering::SeqCst);
                let _ = tls.write_all(b"OK\n").await;
                let _ = tls.flush().await;
                let svc = service_fn(|_req: Request<Incoming>| async move {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("x-gemini-via", "gate")
                            .body(Full::new(Bytes::from_static(
                                b"data: {\"candidates\":[]}\n\n",
                            )))
                            .unwrap(),
                    )
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), svc)
                    .await;
            }
        });

        let dialer = Arc::new(ClusterDirectDialer::new());
        dialer.upsert_link(ClusterDirectLinkConfig {
            node_id: CompactString::const_new("node-gem-1"),
            address: gate_addr.ip().to_string(),
            port: gate_addr.port(),
            token: gate_tok,
            cert_sha256: pin,
        });

        // Relay socket path `<socket_dir>/<node_id>/slots/<vm_id>/kernel.sock` resolves `node-gem-1`!
        let relay_sock_path =
            PathBuf::from("/virtual/cluster/node-gem-1/slots/gem-vm-1/kernel.sock");
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("gem-vm-1"),
            node_key: CompactString::const_new("claude_vm:gem-vm-1"),
            kernel_socket: Some(relay_sock_path),
            ..Default::default()
        };

        let client = CragGeminiClient::new(
            std::env::temp_dir(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_direct_dialer(dialer);

        let outbound = OutboundRequest {
            endpoint_path: CompactString::const_new("/internal/v1/messages"),
            headers: HeaderMap::new(),
            payload: GeminiNativePayload {
                model: Some("gemini-2.5-pro".to_owned()),
                contents: vec![serde_json::json!({"role":"user","parts":[{"text":"hi"}]})],
                ..Default::default()
            },
            transport_envelope: Some(serde_json::json!({"model":"gemini-2.5-pro"})),
        };

        let mut resp = client
            .dispatch_gemini(
                Some(&vm),
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("gemini direct gate dispatch should succeed");
        assert_eq!(resp.headers.get("x-gemini-via").unwrap(), "gate");
        let body = resp.body.collect_bounded(4096).await.unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("candidates"));
        assert_eq!(gate_hits.load(Ordering::SeqCst), 1);

        gate_task.abort();
    }

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(prefix: &str) -> Self {
            let short = &uuid::Uuid::new_v4().simple().to_string()[..10];
            let path = std::env::temp_dir().join(format!("{prefix}-{short}"));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[derive(Clone, Debug)]
    struct CapturedUdsReq {
        path: String,
        limits: Vec<HeaderValue>,
        body: serde_json::Value,
        token: Option<String>,
        account_id: Option<String>,
        connection: Option<String>,
        content_type_count: usize,
    }

    async fn spawn_mock_craggemini_uds(
        sock_path: &Path,
        status: StatusCode,
        resp_body: &'static [u8],
    ) -> (Arc<Mutex<Vec<CapturedUdsReq>>>, tokio::task::JoinHandle<()>) {
        if let Some(parent) = sock_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let listener = tokio::net::UnixListener::bind(sock_path).unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let cap_srv = Arc::clone(&captured);
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let cap_conn = Arc::clone(&cap_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let cap_req = Arc::clone(&cap_conn);
                        async move {
                            let path = req.uri().path().to_owned();
                            let token = req
                                .headers()
                                .get(HEADER_KIN_INTERNAL_TOKEN)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned);
                            let account_id = req
                                .headers()
                                .get(HEADER_ACCOUNT_ID)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned);
                            let connection = req
                                .headers()
                                .get(CONNECTION)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned);
                            let content_type_count =
                                req.headers().get_all(CONTENT_TYPE).iter().count();
                            let limits = req
                                .headers()
                                .get_all(HEADER_MAX_REQUEST_BYTES)
                                .iter()
                                .cloned()
                                .collect();
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            cap_req.lock().push(CapturedUdsReq {
                                path,
                                limits,
                                body: serde_json::from_slice(&raw).unwrap(),
                                token,
                                account_id,
                                connection,
                                content_type_count,
                            });
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header(CONTENT_TYPE, "text/event-stream")
                                    .body(Full::new(Bytes::from_static(resp_body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        (captured, handle)
    }

    fn sample_gemini_outbound(endpoint_path: &str) -> OutboundRequest<GeminiNativePayload> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            "x-craggemini-wire-protocol",
            HeaderValue::from_static("gemini"),
        );
        OutboundRequest {
            endpoint_path: CompactString::new(endpoint_path),
            headers,
            payload: GeminiNativePayload {
                model: Some("gemini-2.5-pro".to_owned()),
                contents: vec![serde_json::json!({"role":"user","parts":[{"text":"hi"}]})],
                ..Default::default()
            },
            transport_envelope: Some(serde_json::json!({
                "request_id": "req_1",
                "stream": true,
                "body": {"model": "gemini-2.5-pro"}
            })),
        }
    }

    #[test]
    fn default_host_socket_matches_node_ssot_when_env_unset_or_blank() {
        let (path_unset, explicit_unset) = resolve_gemini_host_socket_path(None, None);
        assert_eq!(path_unset, PathBuf::from("/run/vm2api-gemini/control.sock"));
        assert!(!explicit_unset);
        assert_eq!(
            direct_runtime_root_for_host_socket(&path_unset),
            Some(PathBuf::from("/run/vm2api-gemini/d"))
        );

        let (path_blank, explicit_blank) = resolve_gemini_host_socket_path(None, Some("   "));
        assert_eq!(path_blank, PathBuf::from(DEFAULT_GEMINI_HOST_SOCKET));
        assert!(!explicit_blank);

        let (path_env, explicit_env) =
            resolve_gemini_host_socket_path(None, Some(" /custom/gemini/control.sock "));
        assert_eq!(path_env, PathBuf::from("/custom/gemini/control.sock"));
        assert!(explicit_env);
        assert_eq!(
            direct_runtime_root_for_host_socket(&path_env),
            Some(PathBuf::from("/custom/gemini/d"))
        );
    }

    #[tokio::test]
    async fn gemini_overlap_does_not_interrupt_active_body() {
        let tmp = TestTempDir::new("cg-busy");
        let socket = tmp.path.join("mock.sock");
        let (hits, server) = spawn_mock_craggemini_uds(&socket, StatusCode::OK, b"ok").await;
        let client = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_craggemini_socket(socket);
        let outbound = sample_gemini_outbound("/internal/v1/accounts/slot-a/messages");
        let limit = Duration::from_secs(2);
        let mut first_outbound = outbound.clone();
        let mut first = client
            .dispatch_turn(
                None,
                &mut first_outbound,
                limit,
                limit,
                None,
                Some("same-session"),
            )
            .await
            .unwrap();
        let mut overlapping_outbound = outbound.clone();
        assert!(matches!(
            client
                .dispatch_turn(
                    None,
                    &mut overlapping_outbound,
                    limit,
                    limit,
                    None,
                    Some("same-session"),
                )
                .await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));
        assert_eq!(hits.lock().len(), 1);
        assert_eq!(first.body.collect_bounded(32).await.unwrap(), "ok");
        let mut next_outbound = outbound.clone();
        let mut next = client
            .dispatch_turn(
                None,
                &mut next_outbound,
                limit,
                limit,
                None,
                Some("same-session"),
            )
            .await
            .unwrap();
        assert_eq!(next.body.collect_bounded(32).await.unwrap(), "ok");
        assert_eq!(hits.lock().len(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn gemini_ambiguous_send_does_not_replay_or_reuse_after_negative_ack() {
        let tmp = TestTempDir::new("cg-uncertain");
        let socket = tmp.path.join("mock.sock");
        let (hits, server) = spawn_mock_craggemini_uds(
            &socket,
            StatusCode::GATEWAY_TIMEOUT,
            br#"{"cancelled":false}"#,
        )
        .await;
        let client = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_craggemini_socket(socket);
        let outbound = sample_gemini_outbound("/internal/v1/accounts/slot-c/messages");
        let limit = Duration::from_secs(2);
        let mut outbound = outbound.clone();
        assert!(matches!(
            client
                .dispatch_turn(
                    None,
                    &mut outbound,
                    limit,
                    limit,
                    None,
                    Some("same-session"),
                )
                .await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_submission_uncertain"
        ));
        tokio::time::timeout(limit, async {
            while hits.lock().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let mut retry_outbound = sample_gemini_outbound("/internal/v1/accounts/slot-c/messages");
        assert!(matches!(
            client
                .dispatch_turn(
                    None,
                    &mut retry_outbound,
                    limit,
                    limit,
                    None,
                    Some("same-session"),
                )
                .await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));
        let requests = hits.lock();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].path.ends_with("/messages"));
        assert!(requests[1].path.ends_with("/cancel"));
        server.abort();
    }

    #[tokio::test]
    async fn gemini_cancel_ack_requires_exact_boolean_and_http_ok() {
        for (status, payload, expected) in [
            (StatusCode::OK, r#"{"cancelled":true}"#, true),
            (StatusCode::OK, r#"{"cancelled":false}"#, false),
            (StatusCode::OK, r#"{"cancelled":"true"}"#, false),
            (StatusCode::OK, "{}", false),
            (StatusCode::OK, "invalid", false),
            (StatusCode::ACCEPTED, r#"{"cancelled":true}"#, false),
        ] {
            let body = CodexBodyStream::Buffered(Some(Bytes::from_static(payload.as_bytes())));
            assert_eq!(confirmed_cancel(status, body).await, expected);
        }
    }

    #[tokio::test]
    async fn gemini_turns_only_exclude_the_same_session() {
        let tmp = TestTempDir::new("cg-session");
        let socket = tmp.path.join("mock.sock");
        let (hits, server) = spawn_mock_craggemini_uds(&socket, StatusCode::OK, b"ok").await;
        let client = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_craggemini_socket(socket);
        let mut first = sample_gemini_outbound("/internal/v1/accounts/slot-a/messages");
        let mut other = sample_gemini_outbound("/internal/v1/accounts/slot-b/messages");
        let binding = |name: &str| scheduler_proto::GeminiTurnBinding {
            credential_generation: None,
            resources: vec![digest(name)],
            api_key: false,
        };
        let left = binding("proxy:left");
        let right = binding("proxy:left");
        let limit = Duration::from_secs(2);
        let mut active = client
            .dispatch_turn(None, &mut first, limit, limit, Some(&left), Some("cs_a"))
            .await
            .unwrap();
        assert!(matches!(
            client
                .dispatch_turn(None, &mut other, limit, limit, Some(&right), Some("cs_a"))
                .await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));
        let mut independent = client
            .dispatch_turn(None, &mut other, limit, limit, Some(&right), Some("cs_b"))
            .await
            .unwrap();
        assert_eq!(independent.body.collect_bounded(32).await.unwrap(), "ok");
        assert_eq!(active.body.collect_bounded(32).await.unwrap(), "ok");
        assert_eq!(hits.lock().len(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn gemini_dropped_body_cancels_only_the_submitted_turn() {
        let tmp = TestTempDir::new("cg-cancel");
        let socket = tmp.path.join("mock.sock");
        let (hits, server) =
            spawn_mock_craggemini_uds(&socket, StatusCode::OK, br#"{"cancelled":true}"#).await;
        let client = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_craggemini_socket(socket);
        let outbound = sample_gemini_outbound("/internal/v1/accounts/slot-b/messages");
        let limit = Duration::from_secs(2);
        drop(
            client
                .dispatch_gemini(None, &outbound, limit, limit)
                .await
                .unwrap(),
        );
        tokio::time::timeout(limit, async {
            while hits.lock().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("missing cancellation on dropped stream");
        {
            let requests = hits.lock();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[1].path, "/internal/v1/accounts/slot-b/cancel");
            assert!(requests[0].body["request_id"].is_string());
            assert_eq!(
                requests[1].body,
                serde_json::json!({"request_id": requests[0].body["request_id"]})
            );
        }
        tokio::time::timeout(limit, async {
            loop {
                match client.dispatch_gemini(None, &outbound, limit, limit).await {
                    Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy" => {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    result => {
                        result.unwrap().body.collect_bounded(64).await.unwrap();
                        break;
                    }
                }
            }
        })
        .await
        .expect("positive cancellation must allow reuse");
        server.abort();
    }

    #[tokio::test]
    async fn craggemini_client_resolves_per_slot_daemon_under_host_socket_dir_with_kernel_json_token()
     {
        let tmp = TestTempDir::new("cg-slot");
        let host_sock = tmp.path.join("control.sock");
        let (_, _host) =
            spawn_mock_craggemini_uds(&host_sock, StatusCode::OK, br#"{"allowed":true}"#).await;
        let slot0_dir = tmp.path.join("d").join("s0-4e9838cee584");
        let slot1_dir = tmp.path.join("d").join("s1-b56ef7ab8f6c");
        std::fs::create_dir_all(&slot0_dir).unwrap();
        std::fs::create_dir_all(&slot1_dir).unwrap();

        let env0 = "gemini-80cf13da3229776db60c1c91";
        let env1 = "gemini-fe8591cfb4df79b7ed996b12";
        std::fs::write(
            slot0_dir.join("kernel.json"),
            serde_json::json!({
                "internal_token": "tok-slot0-aaaaaaaaaaaaaaaaaaaaaaaa",
                "vm_id": env0,
                "accounts": [{ "account_id": env0, "env_id": env0 }]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            slot1_dir.join("kernel.json"),
            serde_json::json!({
                "internal_token": "tok-slot1-bbbbbbbbbbbbbbbbbbbbbbbb",
                "vm_id": env1,
                "accounts": [{ "account_id": env1, "env_id": env1 }]
            })
            .to_string(),
        )
        .unwrap();

        let (cap0, srv0) = spawn_mock_craggemini_uds(
            &slot0_dir.join("kernel.sock"),
            StatusCode::OK,
            b"data: {\"candidates\":[{\"slot\":0}]}\n\n",
        )
        .await;
        let (cap1, srv1) = spawn_mock_craggemini_uds(
            &slot1_dir.join("kernel.sock"),
            StatusCode::OK,
            b"data: {\"candidates\":[{\"slot\":1}]}\n\n",
        )
        .await;

        let client = CragGeminiClient::new(
            tmp.path.join("project"),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_host_socket(host_sock);

        // Live ph24 / claudeify path: `vm` is `None`, env ID is carried in `endpoint_path`.
        let mut outbound =
            sample_gemini_outbound(&format!("/internal/v1/accounts/{env1}/messages"));
        outbound
            .headers
            .insert(HEADER_MAX_REQUEST_BYTES, HeaderValue::from_static("1"));
        let mut resp = client
            .dispatch_gemini(
                None,
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("per-slot daemon dispatch should succeed");
        assert_eq!(resp.status, StatusCode::OK);
        let body = resp.body.collect_bounded(4096).await.unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("\"slot\":1"));

        // Verify strict account isolation: slot0 received 0 hits, slot1 received 1 hit with exact token & headers.
        assert!(cap0.lock().is_empty());
        let hits1 = cap1.lock().clone();
        assert_eq!(hits1.len(), 1);
        assert_eq!(
            hits1[0].path,
            format!("/internal/v1/accounts/{env1}/messages")
        );
        assert_eq!(
            hits1[0].token.as_deref(),
            Some("tok-slot1-bbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert_eq!(hits1[0].connection.as_deref(), Some("close"));
        assert_eq!(hits1[0].content_type_count, 1);
        assert_eq!(hits1[0].limits, ["100663296"]);

        // Gemini Images dispatch with `vm = None` and `x-account-id` rewrites to pool-mode account route.
        let mut img_hdrs = HeaderMap::new();
        img_hdrs.insert(HEADER_ACCOUNT_ID, HeaderValue::from_str(env0).unwrap());
        let img_payload = serde_json::json!({"model": "gemini-3.1-flash-image", "prompt": "cat"});
        let img_resp = client
            .dispatch_images(
                None,
                "generations",
                &img_payload,
                &img_hdrs,
                Duration::from_secs(3),
                Duration::from_secs(3),
                None,
            )
            .await
            .expect("images per-slot daemon dispatch should succeed");
        assert_eq!(img_resp.status, StatusCode::OK);
        let hits0 = cap0.lock().clone();
        assert_eq!(hits0.len(), 1);
        assert_eq!(
            hits0[0].path,
            format!("/internal/v1/accounts/{env0}/images/generations")
        );
        assert_eq!(hits0[0].account_id.as_deref(), Some(env0));
        assert_eq!(
            hits0[0].token.as_deref(),
            Some("tok-slot0-aaaaaaaaaaaaaaaaaaaaaaaa")
        );

        srv0.abort();
        srv1.abort();
    }

    #[tokio::test]
    async fn craggemini_client_resolves_sharded_daemon_and_recovers_on_401_token_rotation() {
        let tmp = TestTempDir::new("cg-shard");
        let host_sock = tmp.path.join("control.sock");
        let (_, _host) =
            spawn_mock_craggemini_uds(&host_sock, StatusCode::OK, br#"{"allowed":true}"#).await;
        let shard_old = tmp.path.join("d").join("sh-shard-0-111111111111");
        std::fs::create_dir_all(&shard_old).unwrap();

        let env_a = "gemini-aaaa1111bbbb2222cccc3333";
        let env_b = "gemini-dddd4444eeee5555ffff6666";
        std::fs::write(
            shard_old.join("kernel.json"),
            serde_json::json!({
                "internal_token": "tok-old-1111111111111111111111111",
                "vm_id": env_a,
                "accounts": [
                    { "account_id": env_a, "env_id": env_a },
                    { "account_id": env_b, "env_id": env_b }
                ]
            })
            .to_string(),
        )
        .unwrap();

        // Warm cache against old shard (returns 200 on first call).
        let (cap_old, srv_old) = spawn_mock_craggemini_uds(
            &shard_old.join("kernel.sock"),
            StatusCode::OK,
            b"data: {\"candidates\":[{\"ver\":\"old\"}]}\n\n",
        )
        .await;

        let client = CragGeminiClient::new(
            tmp.path.join("project"),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_host_socket(host_sock);

        let outbound = sample_gemini_outbound(&format!("/internal/v1/accounts/{env_b}/messages"));
        let mut resp1 = client
            .dispatch_gemini(
                None,
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("initial sharded dispatch should succeed");
        let body1 = resp1.body.collect_bounded(4096).await.unwrap();
        assert!(
            std::str::from_utf8(&body1)
                .unwrap()
                .contains("\"ver\":\"old\"")
        );
        assert_eq!(cap_old.lock().len(), 1);

        // Simulate worker rotation: old socket dies, new shard directory appears with fresh token.
        srv_old.abort();
        let _ = std::fs::remove_dir_all(&shard_old);
        let shard_new = tmp.path.join("d").join("sh-shard-0-222222222222");
        std::fs::create_dir_all(&shard_new).unwrap();
        std::fs::write(
            shard_new.join("kernel.json"),
            serde_json::json!({
                "internal_token": "tok-new-2222222222222222222222222",
                "vm_id": env_a,
                "accounts": [
                    { "account_id": env_a, "env_id": env_a },
                    { "account_id": env_b, "env_id": env_b }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let (cap_new, srv_new) = spawn_mock_craggemini_uds(
            &shard_new.join("kernel.sock"),
            StatusCode::OK,
            b"data: {\"candidates\":[{\"ver\":\"new\"}]}\n\n",
        )
        .await;

        let mut resp2 = client
            .dispatch_gemini(
                None,
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("rotated sharded daemon should auto-heal");
        let body2 = resp2.body.collect_bounded(4096).await.unwrap();
        assert!(
            std::str::from_utf8(&body2)
                .unwrap()
                .contains("\"ver\":\"new\"")
        );
        let new_hits = cap_new.lock().clone();
        assert_eq!(new_hits.len(), 1);
        assert_eq!(
            new_hits[0].token.as_deref(),
            Some("tok-new-2222222222222222222222222")
        );

        srv_new.abort();
    }

    #[tokio::test]
    async fn craggemini_client_resolves_via_control_sock_infer_target_when_d_dir_empty() {
        let tmp = TestTempDir::new("cg-ctrl");
        let host_sock = tmp.path.join("control.sock");
        let worker_sock = tmp.path.join("worker.sock");
        let env_id = "gemini-cold1234567890abcdef";
        let worker_tok = "tok-infer-target-999999999999999999";

        let (worker_cap, worker_srv) = spawn_mock_craggemini_uds(
            &worker_sock,
            StatusCode::OK,
            b"data: {\"candidates\":[{\"via\":\"infer-target\"}]}\n\n",
        )
        .await;

        // Mock `gemini-host.py` `/infer-target` over `control.sock`
        let ctrl_listener = tokio::net::UnixListener::bind(&host_sock).unwrap();
        let ctrl_hits = Arc::new(AtomicUsize::new(0));
        let ctrl_hits_srv = Arc::clone(&ctrl_hits);
        let admissions = Arc::new(AtomicUsize::new(0));
        let worker_sock_str = worker_sock.to_string_lossy().into_owned();
        let ctrl_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = ctrl_listener.accept().await {
                let checks = admissions.clone();
                let hits = Arc::clone(&ctrl_hits_srv);
                let sock_str = worker_sock_str.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hits_req = Arc::clone(&hits);
                        let sock_req = sock_str.clone();
                        let checks = checks.clone();
                        async move {
                            if req.uri().path() == "/infer-admit" {
                                let allowed = checks.fetch_add(1, Ordering::SeqCst) < 2;
                                return Ok(Response::new(Full::new(Bytes::from(
                                    serde_json::json!({"allowed": allowed}).to_string(),
                                ))));
                            }
                            assert_eq!(req.uri().path(), "/infer-target");
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let body: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                            assert_eq!(body["id"], env_id);
                            assert_eq!(body["proxy_id"], "px-1234abcd");
                            assert_eq!(body["proxy_url"], "socks5://1.2.3.4:1080");
                            assert_eq!(body["model"], "gemini-2.5-pro");
                            assert!(body["proxy_sha256"].as_str().unwrap().len() == 64);
                            hits_req.fetch_add(1, Ordering::SeqCst);
                            let resp_json = serde_json::json!({
                                "direct": true,
                                "socket_path": sock_req,
                                "token": worker_tok,
                                "message_path": format!("/internal/v1/accounts/{env_id}/messages"),
                                "account_id": env_id,
                                "ttl_ms": 30000
                            });
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(resp_json.to_string())))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let vm = VmRuntimeRecord {
            vm_id: CompactString::new(env_id),
            node_key: CompactString::new(format!("gemini_env:{env_id}")),
            // Synthesized non-existent `vms/<id>/run/kernel.sock` must be skipped!
            kernel_socket: Some(
                tmp.path
                    .join("vms")
                    .join(env_id)
                    .join("run")
                    .join("kernel.sock"),
            ),
            account_id: Some(CompactString::new(env_id)),
            proxy_id: Some(CompactString::const_new("px-1234abcd")),
            proxy_url: Some("socks5://1.2.3.4:1080".to_owned()),
            dataplane: CompactString::const_new("crag"),
            ..Default::default()
        };

        let client = CragGeminiClient::new(
            tmp.path.join("project"),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_host_socket(host_sock);

        let outbound =
            sample_gemini_outbound(&format!("/internal/v1/accounts/{env_id}/responses/compact"));
        let mut resp = client
            .dispatch_gemini(
                Some(&vm),
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("infer-target dispatch should succeed");
        let body = resp.body.collect_bounded(4096).await.unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("infer-target"));
        assert_eq!(ctrl_hits.load(Ordering::SeqCst), 1);

        let hits = worker_cap.lock().clone();
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].path,
            format!("/internal/v1/accounts/{env_id}/responses/compact")
        );
        assert_eq!(hits[0].token.as_deref(), Some(worker_tok));

        // Second call hits cache (no second `/infer-target` call).
        let mut cached = client
            .dispatch_gemini(
                Some(&vm),
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("cached infer-target dispatch should succeed");
        cached.body.collect_bounded(4096).await.unwrap();
        assert_eq!(ctrl_hits.load(Ordering::SeqCst), 1);
        // Reauthorization after a cache hit denies the next turn even with a live socket.
        assert!(
            client
                .dispatch_gemini(
                    Some(&vm),
                    &outbound,
                    Duration::from_secs(3),
                    Duration::from_secs(3)
                )
                .await
                .is_err()
        );
        assert_eq!(
            worker_cap
                .lock()
                .iter()
                .filter(|hit| hit.path.ends_with("/responses/compact"))
                .count(),
            2
        );

        ctrl_srv.abort();
        worker_srv.abort();
    }

    #[tokio::test]
    async fn craggemini_client_honors_explicit_socket_override_and_legacy_fallback() {
        let tmp = TestTempDir::new("cg-ovr");
        let explicit_sock = tmp.path.join("explicit.sock");
        let legacy_sock = tmp.path.join("data").join("run").join("craggemini.sock");
        let (cap_explicit, srv_explicit) = spawn_mock_craggemini_uds(
            &explicit_sock,
            StatusCode::OK,
            b"data: {\"candidates\":[{\"via\":\"explicit\"}]}\n\n",
        )
        .await;
        let (cap_legacy, srv_legacy) = spawn_mock_craggemini_uds(
            &legacy_sock,
            StatusCode::OK,
            b"data: {\"candidates\":[{\"via\":\"legacy\"}]}\n\n",
        )
        .await;

        // 1. Explicit `KIN_CRAGGEMINI_SOCKET` override wins over host socket and legacy fallback.
        let client_explicit = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_host_socket(tmp.path.join("missing-control.sock"))
        .with_craggemini_socket(explicit_sock.clone());

        let outbound = sample_gemini_outbound("/internal/v1/accounts/genv1/messages");
        let mut resp1 = client_explicit
            .dispatch_gemini(
                None,
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("explicit socket override should succeed");
        let body1 = resp1.body.collect_bounded(4096).await.unwrap();
        assert!(std::str::from_utf8(&body1).unwrap().contains("explicit"));
        assert_eq!(cap_explicit.lock().len(), 1);
        assert!(cap_legacy.lock().is_empty());

        // 2. Explicit existing `vm.kernel_socket` wins when present on disk.
        let host_sock = tmp.path.join("control.sock");
        let (_, _host) =
            spawn_mock_craggemini_uds(&host_sock, StatusCode::OK, br#"{"allowed":true}"#).await;
        let client_vm = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_host_socket(host_sock);
        let vm_existing = VmRuntimeRecord {
            vm_id: CompactString::const_new("genv1"),
            node_key: CompactString::const_new("gemini_env:genv1"),
            kernel_socket: Some(explicit_sock),
            ..Default::default()
        };
        let mut resp2 = client_vm
            .dispatch_gemini(
                Some(&vm_existing),
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("existing vm.kernel_socket should succeed");
        let body2 = resp2.body.collect_bounded(4096).await.unwrap();
        assert!(std::str::from_utf8(&body2).unwrap().contains("explicit"));
        assert_eq!(cap_explicit.lock().len(), 2);

        // 3. Legacy `data/run/craggemini.sock` fallback when no host daemon matches (both messages & images).
        let mut resp3 = client_vm
            .dispatch_gemini(
                None,
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("legacy fallback should succeed");
        let body3 = resp3.body.collect_bounded(4096).await.unwrap();
        assert!(std::str::from_utf8(&body3).unwrap().contains("legacy"));
        assert_eq!(cap_legacy.lock().len(), 1);

        let mut img_hdrs = HeaderMap::new();
        img_hdrs.insert(HEADER_ACCOUNT_ID, HeaderValue::from_static("genv1"));
        let img_payload = serde_json::json!({"model": "gemini-3.1-flash-image", "prompt": "dog"});
        let img_resp = client_vm
            .dispatch_images(
                None,
                "generations",
                &img_payload,
                &img_hdrs,
                Duration::from_secs(3),
                Duration::from_secs(3),
                None,
            )
            .await
            .expect("legacy images fallback should preserve /internal/v1/images/generations");
        assert_eq!(img_resp.status, StatusCode::OK);
        let legacy_hits = cap_legacy.lock().clone();
        assert_eq!(legacy_hits.len(), 2);
        assert_eq!(legacy_hits[1].path, "/internal/v1/images/generations");

        srv_explicit.abort();
        srv_legacy.abort();
    }

    #[tokio::test]
    async fn craggemini_client_waits_and_replays_across_maintenance_drain_window() {
        let tmp = TestTempDir::new("craggemini-maint-wait");
        let host_sock = tmp.path.join("control.sock");
        let worker_sock = tmp.path.join("worker-after-restart.sock");
        let (worker_cap, worker_srv) = spawn_mock_craggemini_uds(
            &worker_sock,
            StatusCode::OK,
            br#"{"candidates":[{"content":{"parts":[{"text":"recovered"}]}}]}"#,
        )
        .await;

        let host_calls = Arc::new(AtomicUsize::new(0));
        let host_calls_srv = Arc::clone(&host_calls);
        let worker_sock_str = worker_sock.to_string_lossy().to_string();
        let host_listener = tokio::net::UnixListener::bind(&host_sock).unwrap();
        let host_srv = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = host_listener.accept().await else {
                    break;
                };
                let calls = Arc::clone(&host_calls_srv);
                let sock = worker_sock_str.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let calls = Arc::clone(&calls);
                        let sock = sock.clone();
                        async move {
                            if req.uri().path() == "/infer-admit" {
                                return Ok(Response::new(Full::new(Bytes::from_static(
                                    br#"{"allowed":true}"#,
                                ))));
                            }
                            let n = calls.fetch_add(1, Ordering::SeqCst);
                            if n < 2 {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::SERVICE_UNAVAILABLE)
                                        .header(CONTENT_TYPE, "application/json")
                                        .body(Full::new(Bytes::from_static(
                                            br#"{"code":"gemini_maintenance_draining"}"#,
                                        )))
                                        .unwrap(),
                                );
                            }
                            let reply = serde_json::json!({
                                "direct": true,
                                "socket_path": sock,
                                "token": "tok_after_restart_1234567890abcdef",
                                "message_path": "/internal/v1/accounts/env-m1/messages",
                                "account_id": "env-m1",
                                "ttl_ms": 30000
                            });
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(reply.to_string())))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let client = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_host_socket(host_sock)
        .with_maintenance_retry_window(Duration::from_secs(2))
        .with_maintenance_retry_delays_ms(vec![15, 20, 25]);

        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("env-m1"),
            node_key: CompactString::const_new("gemini_env:env-m1"),
            account_id: Some(CompactString::const_new("env-m1")),
            proxy_id: Some(CompactString::const_new("px-1")),
            proxy_url: Some("http://127.0.0.1:8080".to_owned()),
            ..Default::default()
        };
        let outbound = sample_gemini_outbound("/internal/v1/accounts/env-m1/messages");
        let mut resp = client
            .dispatch_gemini(
                Some(&vm),
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("should recover after maintenance drain clears");
        assert_eq!(resp.status, StatusCode::OK);
        let body = resp.body.collect_bounded(4096).await.unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("recovered"));
        assert_eq!(host_calls.load(Ordering::SeqCst), 3);
        assert_eq!(worker_cap.lock().len(), 1);

        host_srv.abort();
        worker_srv.abort();
    }

    #[tokio::test]
    async fn craggemini_client_host_admission_failures_keep_their_cause() {
        let tmp = TestTempDir::new("cg-admit");
        let host_sock = tmp.path.join("control.sock");
        let worker_sock = tmp.path.join("worker.sock");
        let (worker_cap, worker_srv) = spawn_mock_craggemini_uds(
            &worker_sock,
            StatusCode::OK,
            b"data: {\"candidates\":[]}\n\n",
        )
        .await;

        // Mock `gemini-host.py` control socket: `mode` is the `/infer-admit` reply. 404 `{}` is
        // the legacy host's unknown-operation answer; its `/get` fallback never answers here.
        let mode = Arc::new(Mutex::new((StatusCode::OK, r#"{"allowed":true}"#)));
        let mode_srv = Arc::clone(&mode);
        let admits = Arc::new(AtomicUsize::new(0));
        let admits_srv = Arc::clone(&admits);
        let host_listener = tokio::net::UnixListener::bind(&host_sock).unwrap();
        let host_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = host_listener.accept().await {
                let mode = Arc::clone(&mode_srv);
                let admits = Arc::clone(&admits_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let (status, body) = *mode.lock();
                        if req.uri().path() == "/infer-admit" {
                            admits.fetch_add(1, Ordering::SeqCst);
                        }
                        async move {
                            if req.uri().path() != "/infer-admit" {
                                std::future::pending::<()>().await;
                            }
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from_static(body.as_bytes())))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let mut client = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_host_socket(host_sock)
        .with_craggemini_socket(worker_sock)
        .with_maintenance_retry_window(Duration::from_millis(100))
        .with_maintenance_retry_delays_ms(vec![20]);
        // Keep the stalled-host case short.
        client.connect_timeout = Duration::from_millis(300);
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("env-admit"),
            node_key: CompactString::const_new("gemini_env:env-admit"),
            account_id: Some(CompactString::const_new("env-admit")),
            ..Default::default()
        };
        let outbound = sample_gemini_outbound("/internal/v1/accounts/env-admit/messages");

        // A single stalled lookup must leave the next environment eligible.
        *mode.lock() = (StatusCode::NOT_FOUND, "{}");
        assert_eq!(
            client.host_admission(Some("first"), None).await,
            Err("gemini_admission_unavailable")
        );
        *mode.lock() = (StatusCode::OK, r#"{"allowed":true}"#);
        assert_eq!(client.host_admission(Some("second"), None).await, Ok(()));

        // Two older checks stall on the legacy fallback while another env recovers.
        admits.store(0, Ordering::SeqCst);
        *mode.lock() = (StatusCode::NOT_FOUND, "{}");
        let recovery = async {
            while admits.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
            *mode.lock() = (StatusCode::OK, r#"{"allowed":true}"#);
            client.host_admission(Some("live"), None).await
        };
        let (a, b, live) = tokio::join!(
            client.host_admission(Some("old-a"), None),
            client.host_admission(Some("old-b"), None),
            tokio::time::timeout(Duration::from_secs(1), recovery),
        );
        assert_eq!(live.unwrap(), Ok(()));
        assert_eq!(a, Err("gemini_admission_unavailable"));
        assert_eq!(b, Err("gemini_admission_unavailable"));
        assert_eq!(
            client.host_admission(Some("still-live"), None).await,
            Ok(())
        );

        // Cancelling the leader must release the queue without a detached probe.
        // Concurrent followers share one successful host check.
        admits.store(0, Ordering::SeqCst);
        let engine = scheduler_core::SchedulerEngine::new(Default::default());
        let deadline = Instant::now() + Duration::from_secs(2);
        let wait = async |id| {
            GeminiHostWait::default()
                .recovered(
                    &client,
                    &engine,
                    "gemini_admission_unavailable",
                    Some((id, None)),
                    deadline,
                )
                .await
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(10), wait("cancel"))
                .await
                .is_err()
        );
        assert!(client.host_recovery.try_lock().is_ok());
        assert_eq!(tokio::join!(wait("a"), wait("b")), (true, true));
        assert_eq!(admits.load(Ordering::SeqCst), 1);

        // Only the host's own refusal is `gemini_environment_conflict`; a draining, failing or
        // stalled host is not a verdict on the account.
        let cases = [
            (
                StatusCode::CONFLICT,
                r#"{"code":"gemini_environment_conflict"}"#,
                "gemini_environment_conflict",
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"code":"gemini_maintenance_draining"}"#,
                "gemini_maintenance_draining",
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "{}",
                "gemini_admission_unavailable",
            ),
            (StatusCode::NOT_FOUND, "{}", "gemini_admission_unavailable"),
        ];
        for (status, body, expected) in cases {
            *mode.lock() = (status, body);
            admits.store(0, Ordering::SeqCst);
            let err = client
                .dispatch_gemini(
                    Some(&vm),
                    &outbound,
                    Duration::from_secs(3),
                    Duration::from_secs(3),
                )
                .await
                .err()
                .unwrap_or_else(|| panic!("{status} {body} must not admit the turn"));
            assert!(
                matches!(
                    &err,
                    GatewayError::Blocked { http_status: 503, code, .. } if code == expected
                ),
                "{status} {body}: expected {expected}, got {err:?}"
            );
            // A draining host is waited out like any other maintenance answer; the rest fail fast.
            let draining = expected == "gemini_maintenance_draining";
            assert_eq!(
                admits.load(Ordering::SeqCst) > 1,
                draining,
                "{status} {body}: {} admission checks",
                admits.load(Ordering::SeqCst)
            );
            if status == StatusCode::NOT_FOUND {
                assert_eq!(
                    client.host_admission(Some("another"), None).await,
                    Err(expected)
                );
                assert_eq!(
                    admits.load(Ordering::SeqCst),
                    1,
                    "a timed-out socket must back off"
                );
                tokio::time::sleep(Duration::from_millis(260)).await;
                *mode.lock() = (StatusCode::OK, r#"{"allowed":true}"#);
                assert_eq!(client.host_admission(Some("probe"), None).await, Ok(()));
                assert!(client.admission_backoff.lock().blocked_until.is_none());
                assert_eq!(client.host_admission(Some("recovered"), None).await, Ok(()));
            }
        }
        assert!(
            worker_cap.lock().is_empty(),
            "a turn the host did not admit must not reach the worker"
        );

        *mode.lock() = (StatusCode::OK, r#"{"allowed":true}"#);
        client
            .dispatch_gemini(
                Some(&vm),
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("an admitted turn dispatches");
        assert_eq!(worker_cap.lock().len(), 1);

        host_srv.abort();
        worker_srv.abort();
    }

    #[tokio::test]
    async fn craggemini_client_returns_maintenance_draining_when_window_expires() {
        let tmp = TestTempDir::new("craggemini-maint-expire");
        let sock = tmp.path.join("worker.sock");
        let (_cap, srv) = spawn_mock_craggemini_uds(
            &sock,
            StatusCode::SERVICE_UNAVAILABLE,
            br#"{"code":"gemini_maintenance_draining"}"#,
        )
        .await;

        let client = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_craggemini_socket(sock)
        .with_maintenance_retry_window(Duration::from_millis(60))
        .with_maintenance_retry_delays_ms(vec![20]);

        let outbound = sample_gemini_outbound("/internal/v1/accounts/env-m2/messages");
        let err = client
            .dispatch_gemini(
                None,
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .err()
            .expect("should fail after maintenance window expires");
        assert!(
            matches!(
                err,
                GatewayError::Blocked {
                    http_status: 503,
                    ref code,
                    ..
                } if code == "gemini_maintenance_draining"
            ),
            "unexpected error: {err:?}"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn craggemini_client_cancels_maintenance_wait_immediately_when_caller_drops() {
        let tmp = TestTempDir::new("craggemini-maint-cancel");
        let sock = tmp.path.join("worker.sock");
        let (_cap, srv) = spawn_mock_craggemini_uds(
            &sock,
            StatusCode::SERVICE_UNAVAILABLE,
            br#"{"code":"gemini_maintenance_draining"}"#,
        )
        .await;

        let client = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_craggemini_socket(sock)
        .with_maintenance_retry_window(Duration::from_secs(18))
        .with_maintenance_retry_delays_ms(vec![5000]);

        let outbound = sample_gemini_outbound("/internal/v1/accounts/env-m3/messages");
        let started = std::time::Instant::now();
        let res = tokio::time::timeout(
            Duration::from_millis(60),
            client.dispatch_gemini(
                None,
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            ),
        )
        .await;
        assert!(
            res.is_err(),
            "expected caller timeout to drop maintenance wait"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "maintenance wait did not cancel promptly: {:?}",
            started.elapsed()
        );
        srv.abort();
    }

    #[tokio::test]
    async fn craggemini_client_waits_for_warming_infer_target_and_cold_direct_root_without_legacy_sock()
     {
        let tmp = TestTempDir::new("craggemini-warming-wait");
        let host_sock = tmp.path.join("control.sock");
        let worker_sock = tmp.path.join("worker-warmed.sock");
        let (worker_cap, worker_srv) = spawn_mock_craggemini_uds(
            &worker_sock,
            StatusCode::OK,
            br#"{"candidates":[{"content":{"parts":[{"text":"warmed-ok"}]}}]}"#,
        )
        .await;

        let host_calls = Arc::new(AtomicUsize::new(0));
        let host_calls_srv = Arc::clone(&host_calls);
        let worker_sock_str = worker_sock.to_string_lossy().to_string();
        let host_listener = tokio::net::UnixListener::bind(&host_sock).unwrap();
        let host_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = host_listener.accept().await {
                let calls = Arc::clone(&host_calls_srv);
                let sock = worker_sock_str.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let calls = Arc::clone(&calls);
                        let sock = sock.clone();
                        async move {
                            if req.uri().path() == "/infer-admit" {
                                return Ok(Response::new(Full::new(Bytes::from_static(
                                    br#"{"allowed":true}"#,
                                ))));
                            }
                            let n = calls.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header(CONTENT_TYPE, "application/json")
                                        .body(Full::new(Bytes::from_static(
                                            br#"{"direct":false,"reason":"warming"}"#,
                                        )))
                                        .unwrap(),
                                );
                            }
                            if n == 1 {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::CONFLICT)
                                        .header(CONTENT_TYPE, "application/json")
                                        .body(Full::new(Bytes::from_static(
                                            br#"{"code":"gemini_operation_busy"}"#,
                                        )))
                                        .unwrap(),
                                );
                            }
                            let reply = serde_json::json!({
                                "direct": true,
                                "socket_path": sock,
                                "token": "tok_warmed_1234567890abcdef123456",
                                "message_path": "/internal/v1/accounts/env-warm1/messages",
                                "account_id": "env-warm1",
                                "ttl_ms": 30000
                            });
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(reply.to_string())))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let client = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_host_socket(host_sock.clone())
        .with_maintenance_retry_window(Duration::from_millis(200))
        .with_maintenance_retry_delays_ms(vec![15, 20, 25]);

        // 1) `/infer-target` returning `reason="warming"` then `409 gemini_operation_busy` polls cleanly.
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("env-warm1"),
            node_key: CompactString::const_new("gemini_env:env-warm1"),
            account_id: Some(CompactString::const_new("env-warm1")),
            proxy_id: Some(CompactString::const_new("px-1")),
            proxy_url: Some("socks5://127.0.0.1:1080".to_owned()),
            ..Default::default()
        };
        let outbound = sample_gemini_outbound("/internal/v1/accounts/env-warm1/messages");
        let mut resp = client
            .dispatch_gemini(
                Some(&vm),
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("warming + operation_busy should wait and succeed once ready");
        assert_eq!(resp.status, StatusCode::OK);
        let body = resp.body.collect_bounded(4096).await.unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("warmed-ok"));
        assert_eq!(host_calls.load(Ordering::SeqCst), 3);
        assert_eq!(worker_cap.lock().len(), 1);

        // 2) Host-managed `gemini_env` (`vm == None`, no `legacy_sock`, empty `d/`) returns
        //    503 `gemini_maintenance_draining` instead of 502 ENOENT on dead `legacy_sock`.
        let cold_outbound =
            sample_gemini_outbound("/internal/v1/accounts/env-cold-unmatched/messages");
        let err = client
            .dispatch_gemini(
                None,
                &cold_outbound,
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .await
            .err()
            .expect("unwarmed host-managed env without legacy_sock must return 503 draining");
        assert!(
            matches!(
                err,
                GatewayError::Blocked {
                    http_status: 503,
                    ref code,
                    ..
                } if code == "gemini_maintenance_draining"
            ),
            "expected 503 gemini_maintenance_draining instead of 502 dead legacy_sock, got: {err:?}"
        );

        host_srv.abort();
        worker_srv.abort();
    }

    #[tokio::test]
    async fn gemini_host_gap_before_observing_drain_defers_scheduled_turn() {
        let tmp = TestTempDir::new("gem-gap");
        let control = tmp.path.join("control.sock");
        let binding = scheduler_proto::GeminiTurnBinding::default();
        let limit = Duration::from_secs(2);
        for refused in [false, true] {
            if refused {
                drop(tokio::net::UnixListener::bind(&control).unwrap());
            }
            let client = CragGeminiClient::new(
                tmp.path.clone(),
                Arc::new(DummyFleet),
                Arc::new(ApiDirectClient::default()),
            )
            .with_host_socket(control.clone());
            let mut outbound = sample_gemini_outbound("/internal/v1/accounts/env-gap/messages");
            let err = client
                .dispatch_turn_with_maintenance(
                    None,
                    &mut outbound,
                    limit,
                    limit,
                    Some(&binding),
                    &[],
                    true,
                    None,
                )
                .await
                .err()
                .expect("no worker is running");
            assert!(
                matches!(&err, GatewayError::Blocked { http_status: 503, code, .. } if is_host_block(code)),
                "{err:?}"
            );
            assert!(client.in_observed_maintenance_window());
        }
    }

    #[tokio::test]
    async fn single_cold_env_marks_single_env_cold_when_sibling_worker_exists() {
        let tmp = TestTempDir::new("craggemini-single-cold");
        let host_sock = tmp.path.join("control.sock");
        let _host_listener = tokio::net::UnixListener::bind(&host_sock).unwrap();

        let d_root = tmp.path.join("d");
        let sibling_dir = d_root.join("s0-sibling");
        std::fs::create_dir_all(&sibling_dir).unwrap();
        let sibling_sock = sibling_dir.join("kernel.sock");
        let _sibling_listener = tokio::net::UnixListener::bind(&sibling_sock).unwrap();
        std::fs::write(
            sibling_dir.join("kernel.json"),
            r#"{"internal_token":"tok_sib","accounts":[{"account_id":"env-sibling"}]}"#,
        )
        .unwrap();

        let client = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_host_socket(host_sock);

        let plan = client
            .resolve_uds_dispatch_plan(
                None,
                "/internal/v1/accounts/env-cold-other/messages",
                "gemini-4-neon",
                &HeaderMap::new(),
                true,
                true,
            )
            .await;
        assert!(plan.maintenance_draining);
        assert!(
            plan.single_env_cold,
            "cold env with live sibling workers under d/ must use short single-env cold retry window"
        );
    }

    /// Spawn a mock worker answering `GET /internal/health` with `health` (token-gated) and
    /// counting probes; every other path returns 404.
    async fn spawn_mock_worker_health_uds(
        sock_path: &Path,
        token: &'static str,
        health: serde_json::Value,
    ) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::UnixListener::bind(sock_path).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits = Arc::clone(&hits_srv);
                let health = health.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hits = Arc::clone(&hits);
                        let health = health.clone();
                        async move {
                            let authed = req
                                .headers()
                                .get(HEADER_KIN_INTERNAL_TOKEN)
                                .and_then(|v| v.to_str().ok())
                                == Some(token);
                            let (status, body) = if req.method() == Method::GET
                                && req.uri().path() == "/internal/health"
                            {
                                hits.fetch_add(1, Ordering::SeqCst);
                                if authed {
                                    (StatusCode::OK, health.to_string())
                                } else {
                                    (StatusCode::UNAUTHORIZED, "{}".to_owned())
                                }
                            } else {
                                (StatusCode::NOT_FOUND, "{}".to_owned())
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        (hits, handle)
    }

    /// Shape of craggemini 0.6.40 `/internal/health`: `acp_admission_v1` only in
    /// `protocol_capabilities`, `acp_custom_agent_v1` only in the `capabilities` array.
    fn craggemini_0640_health() -> serde_json::Value {
        serde_json::json!({
            "ok": true,
            "capabilities": ["streaming", "acp_headless_v1", "provider_result_v2", "acp_custom_agent_v1"],
            "protocol_capabilities": {
                "provider_result_v2": true,
                "acp_admission_v1": true,
                "error_failoverable_v1": true
            }
        })
    }

    #[test]
    fn worker_acp_capabilities_parse_matches_node_normalize_target_capabilities() {
        let h = craggemini_0640_health();
        let caps = WorkerAcpCapabilities::from_worker_json(
            h.get("capabilities"),
            h.get("protocol_capabilities"),
        );
        assert_eq!(caps.acp_admission_v1, Some(true));
        assert_eq!(caps.acp_custom_agent_v1, Some(true));
        assert_eq!(caps.native_pdf_v1, None);

        let native_pdf = WorkerAcpCapabilities::from_worker_json(
            Some(&serde_json::json!(["native_pdf_v1"])),
            Some(&serde_json::json!({
                "native_pdf_v1": true,
                "supports_pdf": true
            })),
        );
        assert_eq!(native_pdf.native_pdf_v1, Some(true));

        let runtime_off = WorkerAcpCapabilities::from_worker_json(
            None,
            Some(&serde_json::json!({"native_pdf_runtime_ready": false})),
        );
        assert_eq!(runtime_off.native_pdf_runtime_ready, Some(false));

        let native_office = WorkerAcpCapabilities::from_worker_json(
            Some(&serde_json::json!(["native_office_documents_v1"])),
            Some(&serde_json::json!({
                "native_office_documents_runtime_ready": true,
                "supports_office_documents": true
            })),
        );
        assert_eq!(native_office.native_office_documents_v1, Some(true));
        assert_eq!(
            native_office.native_office_documents_runtime_ready,
            Some(true)
        );
        let native_media_options = WorkerAcpCapabilities::from_worker_json(
            Some(&serde_json::json!(["supports_media_options"])),
            Some(&serde_json::json!({
                "native_media_options_runtime_ready": true,
                "native_media_options_v1": true
            })),
        );
        assert_eq!(native_media_options.native_media_options_v1, Some(true));
        assert_eq!(
            native_media_options.native_media_options_runtime_ready,
            Some(true)
        );
        let office_disabled = WorkerAcpCapabilities::from_worker_json(
            None,
            Some(&serde_json::json!({"native_office_documents_v1": false})),
        );
        assert_eq!(office_disabled.native_office_documents_v1, Some(false));

        // Older worker: no custom agent anywhere -> None (never emit custom_agent_profile).
        let old = WorkerAcpCapabilities::from_worker_json(
            Some(&serde_json::json!(["streaming"])),
            Some(&serde_json::json!({ "acp_admission_v1": true })),
        );
        assert_eq!(old.acp_admission_v1, Some(true));
        assert_eq!(old.acp_custom_agent_v1, None);

        // Explicit protocol false is preserved; array membership still wins like Node.
        let off = WorkerAcpCapabilities::from_worker_json(
            None,
            Some(&serde_json::json!({ "acp_custom_agent_v1": false })),
        );
        assert_eq!(off.acp_custom_agent_v1, Some(false));
        assert!(WorkerAcpCapabilities::from_worker_json(None, None).is_empty());

        // `/infer-target` passthrough.
        let target = parse_valid_infer_target(InferTargetResponse {
            direct: true,
            reason: None,
            socket_path: Some("/run/x/kernel.sock".to_owned()),
            token: Some("tok-0123456789abcdef".to_owned()),
            message_path: Some("/internal/v1/accounts/a1/messages".to_owned()),
            account_id: Some("a1".to_owned()),
            ttl_ms: Some(30_000),
            capabilities: h.get("capabilities").cloned(),
            protocol_capabilities: h.get("protocol_capabilities").cloned(),
        })
        .unwrap();
        assert_eq!(
            target.caps,
            Some(WorkerAcpCapabilities {
                acp_admission_v1: Some(true),
                acp_custom_agent_v1: Some(true),
                native_pdf_v1: None,
                native_pdf_runtime_ready: None,
                native_office_documents_v1: None,
                native_office_documents_runtime_ready: None,
                native_media_options_v1: None,
                native_media_options_runtime_ready: None,
            })
        );
    }

    #[tokio::test]
    async fn resolve_target_capabilities_from_infer_target_without_extra_health_probe() {
        let tmp = TestTempDir::new("cg-caps-it");
        let host_sock = tmp.path.join("control.sock");
        let worker_sock = tmp.path.join("worker.sock");
        let env_id = "gemini-capsit0123456789ab";
        let worker_tok = "tok-caps-infer-target-0000000000";
        let (worker_health_hits, worker_srv) =
            spawn_mock_worker_health_uds(&worker_sock, worker_tok, serde_json::json!({})).await;

        let ctrl_listener = tokio::net::UnixListener::bind(&host_sock).unwrap();
        let ctrl_hits = Arc::new(AtomicUsize::new(0));
        let ctrl_hits_srv = Arc::clone(&ctrl_hits);
        let worker_sock_str = worker_sock.to_string_lossy().into_owned();
        let ctrl_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = ctrl_listener.accept().await {
                let hits = Arc::clone(&ctrl_hits_srv);
                let sock_str = worker_sock_str.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hits = Arc::clone(&hits);
                        let sock_str = sock_str.clone();
                        async move {
                            assert_eq!(req.uri().path(), "/infer-target");
                            hits.fetch_add(1, Ordering::SeqCst);
                            let h = craggemini_0640_health();
                            let body = serde_json::json!({
                                "direct": true,
                                "socket_path": sock_str,
                                "token": worker_tok,
                                "message_path": format!("/internal/v1/accounts/{env_id}/messages"),
                                "account_id": env_id,
                                "capabilities": h["capabilities"],
                                "protocol_capabilities": h["protocol_capabilities"],
                                "ttl_ms": 30000
                            });
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(body.to_string())))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let vm = VmRuntimeRecord {
            vm_id: CompactString::new(env_id),
            node_key: CompactString::new(format!("gemini_env:{env_id}")),
            account_id: Some(CompactString::new(env_id)),
            proxy_id: Some(CompactString::const_new("px-caps0001")),
            proxy_url: Some("socks5://1.2.3.4:1080".to_owned()),
            dataplane: CompactString::const_new("crag"),
            ..Default::default()
        };
        let client = CragGeminiClient::new(
            tmp.path.join("project"),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_host_socket(host_sock);
        let path = format!("/internal/v1/accounts/{env_id}/messages");
        let caps = client
            .resolve_target_capabilities(Some(&vm), &path, "gemini-4-neon")
            .await;
        assert_eq!(
            caps,
            Some(WorkerAcpCapabilities {
                acp_admission_v1: Some(true),
                acp_custom_agent_v1: Some(true),
                native_pdf_v1: None,
                native_pdf_runtime_ready: None,
                native_office_documents_v1: None,
                native_office_documents_runtime_ready: None,
                native_media_options_v1: None,
                native_media_options_runtime_ready: None,
            })
        );
        assert_eq!(ctrl_hits.load(Ordering::SeqCst), 1);
        // Second resolution reuses the cached `/infer-target` target (same TTL as dispatch).
        let again = client
            .resolve_target_capabilities(Some(&vm), &path, "gemini-4-neon")
            .await;
        assert_eq!(again, caps);
        assert_eq!(ctrl_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            worker_health_hits.load(Ordering::SeqCst),
            0,
            "infer-target capabilities must not trigger a worker /internal/health probe"
        );
        ctrl_srv.abort();
        worker_srv.abort();
    }

    #[tokio::test]
    async fn resolve_target_capabilities_probes_direct_worker_health_with_ttl_cache() {
        let tmp = TestTempDir::new("cg-caps-uds");
        let sock = tmp.path.join("explicit.sock");
        let tok = "tok-caps-direct-health-00000000";
        let (hits, srv) = spawn_mock_worker_health_uds(&sock, tok, craggemini_0640_health()).await;
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("genv-direct"),
            node_key: CompactString::const_new("gemini_env:genv-direct"),
            account_id: Some(CompactString::const_new("genv-direct")),
            dataplane: CompactString::const_new("crag"),
            ..Default::default()
        };
        // 1. Direct `KIN_CRAGGEMINI_SOCKET`-style worker WITHOUT a token: 401 -> None, cached short.
        let client_no_tok = CragGeminiClient::new(
            tmp.path.join("project"),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_craggemini_socket(sock.clone());
        assert_eq!(
            client_no_tok
                .resolve_target_capabilities(
                    Some(&vm),
                    "/internal/v1/accounts/genv-direct/messages",
                    "gemini-4-neon"
                )
                .await,
            None
        );

        // 2. Same worker with sibling `kernel.json` token: auto-negotiates both ACP flags.
        std::fs::write(
            tmp.path.join("kernel.json"),
            serde_json::json!({ "internal_token": tok }).to_string(),
        )
        .unwrap();
        let client = CragGeminiClient::new(
            tmp.path.join("project"),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_craggemini_socket(sock.clone());
        let before = hits.load(Ordering::SeqCst);
        let caps = client
            .resolve_target_capabilities(
                Some(&vm),
                "/internal/v1/accounts/genv-direct/messages",
                "gemini-4-neon",
            )
            .await;
        assert_eq!(
            caps,
            Some(WorkerAcpCapabilities {
                acp_admission_v1: Some(true),
                acp_custom_agent_v1: Some(true),
                native_pdf_v1: None,
                native_pdf_runtime_ready: None,
                native_office_documents_v1: None,
                native_office_documents_runtime_ready: None,
                native_media_options_v1: None,
                native_media_options_runtime_ready: None,
            })
        );
        // TTL cache: the second resolution does not re-probe the worker.
        let _ = client
            .resolve_target_capabilities(
                Some(&vm),
                "/internal/v1/accounts/genv-direct/messages",
                "gemini-4-neon",
            )
            .await;
        assert_eq!(hits.load(Ordering::SeqCst), before + 1);
        srv.abort();
    }

    #[tokio::test]
    async fn resolve_target_capabilities_probes_http_dataplane_health() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits = Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hits = Arc::clone(&hits);
                        async move {
                            let ok = req.uri().path() == "/internal/health"
                                && req
                                    .headers()
                                    .get(HEADER_KIN_INTERNAL_TOKEN)
                                    .and_then(|v| v.to_str().ok())
                                    == Some("tok-http-caps");
                            hits.fetch_add(1, Ordering::SeqCst);
                            let body = if ok {
                                // Older worker: admission only, NO custom agent.
                                serde_json::json!({
                                    "capabilities": ["streaming"],
                                    "protocol_capabilities": { "acp_admission_v1": true }
                                })
                                .to_string()
                            } else {
                                "{}".to_owned()
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(if ok {
                                        StatusCode::OK
                                    } else {
                                        StatusCode::UNAUTHORIZED
                                    })
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        struct TokenFleet;
        impl FleetSnapshotStore for TokenFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                Vec::new()
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(&self, _path: &Path) -> Result<Arc<str>, StoreError> {
                Ok(Arc::from("tok-http-caps"))
            }
        }

        let tmp = TestTempDir::new("cg-caps-http");
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("genv-http"),
            node_key: CompactString::const_new("gemini_env:genv-http"),
            account_id: Some(CompactString::const_new("genv-http")),
            proxy_url: Some(format!("http://{addr}")),
            dataplane: CompactString::const_new("http"),
            worker_token_file: Some(tmp.path.join("token")),
            ..Default::default()
        };
        let client = CragGeminiClient::new(
            tmp.path.join("project"),
            Arc::new(TokenFleet),
            Arc::new(ApiDirectClient::default()),
        );
        let caps = client
            .resolve_target_capabilities(
                Some(&vm),
                "/internal/v1/accounts/genv-http/messages",
                "gemini-4-neon",
            )
            .await;
        assert_eq!(
            caps,
            Some(WorkerAcpCapabilities {
                acp_admission_v1: Some(true),
                acp_custom_agent_v1: None,
                native_pdf_v1: None,
                native_pdf_runtime_ready: None,
                native_office_documents_v1: None,
                native_office_documents_runtime_ready: None,
                native_media_options_v1: None,
                native_media_options_runtime_ready: None,
            })
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        srv.abort();
    }

    #[tokio::test]
    async fn send_uds_request_streams_large_403_without_truncating_or_probing_host() {
        let tmp = TestTempDir::new("craggemini-uds-403-large");
        let worker_sock = tmp.path.join("worker.sock");
        let host_sock = tmp.path.join("control.sock");
        let env_id = "gemini-uds-large";
        let large_msg = "x".repeat(72 * 1024);
        let large_body = serde_json::json!({
            "type": "error",
            "code": "permission_denied",
            "message": large_msg,
        })
        .to_string();
        let expected_len = large_body.len();

        let worker_listener = tokio::net::UnixListener::bind(&worker_sock).unwrap();
        let worker_body = large_body.clone();
        let worker_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = worker_listener.accept().await {
                let body = worker_body.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |_req: Request<Incoming>| {
                        let body = body.clone();
                        async move {
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::FORBIDDEN)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let ctrl_listener = tokio::net::UnixListener::bind(&host_sock).unwrap();
        let resolve_hits = Arc::new(AtomicUsize::new(0));
        let resolve_hits_srv = Arc::clone(&resolve_hits);
        let ctrl_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = ctrl_listener.accept().await {
                let resolve_hits = Arc::clone(&resolve_hits_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let resolve_hits = Arc::clone(&resolve_hits);
                        async move {
                            let body = match req.uri().path() {
                                "/infer-admit" => serde_json::json!({ "allowed": true }),
                                "/resolve-validation-url" => {
                                    resolve_hits.fetch_add(1, Ordering::SeqCst);
                                    serde_json::json!({})
                                }
                                other => panic!("unexpected host control path: {other}"),
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(body.to_string())))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let vm = VmRuntimeRecord {
            vm_id: CompactString::new(env_id),
            node_key: CompactString::new(format!("gemini_env:{env_id}")),
            account_id: Some(CompactString::new(env_id)),
            dataplane: CompactString::const_new("crag"),
            ..Default::default()
        };
        let client = CragGeminiClient::new(
            tmp.path.join("project"),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_host_socket(host_sock);
        let plan = UdsDispatchPlan {
            sock_path: worker_sock,
            endpoint_path: format!("/internal/v1/accounts/{env_id}/messages"),
            token: Some(Arc::from("tok-uds-403-large")),
            account_id: Some(env_id.to_owned()),
            cache_key: None,
            from_cache: false,
            from_host_daemon: true,
            maintenance_draining: false,
            single_env_cold: false,
            caps: None,
        };
        let mut resp = client
            .send_uds_request(
                Some(&vm),
                &plan,
                None,
                &Bytes::from_static(br#"{"model":"gemini-4-neon"}"#),
                &HeaderMap::new(),
                Duration::from_secs(5),
                Duration::from_secs(5),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(resp.status, StatusCode::FORBIDDEN);
        let collected = resp.body.collect_bounded(128 * 1024).await.unwrap();
        assert_eq!(collected.len(), expected_len);
        assert_eq!(resolve_hits.load(Ordering::SeqCst), 0);

        worker_srv.abort();
        ctrl_srv.abort();
    }

    /// Stateful mock UDS server simulating real CRAGGemini cancellation semantics:
    /// `/messages` registers `request_id` in an in-flight map and REMOVES it immediately when
    /// the `/messages` UDS socket closes (EOF). `/cancel` ONLY returns `{"cancelled": true}` if
    /// `request_id` is STILL present in the in-flight map when `/cancel` arrives.
    struct StatefulCragServer {
        confirmed_cancels: Arc<std::sync::atomic::AtomicUsize>,
        unconfirmed_cancels: Arc<std::sync::atomic::AtomicUsize>,
        hold_messages: Arc<std::sync::atomic::AtomicBool>,
        registered: Arc<tokio::sync::Notify>,
        in_flight_count: Arc<std::sync::atomic::AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    async fn spawn_stateful_craggemini_uds(
        sock_path: &Path,
        send_headers_first: bool,
    ) -> StatefulCragServer {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let _ = std::fs::remove_file(sock_path);
        let listener = UnixListener::bind(sock_path).unwrap();
        let in_flight: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<()>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let confirmed_cancels = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let unconfirmed_cancels = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hold_messages = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let registered = Arc::new(tokio::sync::Notify::new());
        let in_flight_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let in_flight_ref = Arc::clone(&in_flight);
        let confirmed_ref = Arc::clone(&confirmed_cancels);
        let unconfirmed_ref = Arc::clone(&unconfirmed_cancels);
        let hold_ref = Arc::clone(&hold_messages);
        let reg_ref = Arc::clone(&registered);
        let count_ref = Arc::clone(&in_flight_count);

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let in_flight = Arc::clone(&in_flight_ref);
                let confirmed = Arc::clone(&confirmed_ref);
                let unconfirmed = Arc::clone(&unconfirmed_ref);
                let hold = Arc::clone(&hold_ref);
                let reg = Arc::clone(&reg_ref);
                let count = Arc::clone(&count_ref);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(4096);
                    let mut tmp = [0u8; 2048];
                    let header_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                        match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    };
                    let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                    let path = header_str
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_owned();
                    let content_len = header_str
                        .lines()
                        .skip(1)
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    let body_start = header_end + 4;
                    while buf.len() < body_start + content_len {
                        match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let body_json: serde_json::Value =
                        serde_json::from_slice(&buf[body_start..body_start + content_len])
                            .unwrap_or_default();
                    let request_id = body_json
                        .get("request_id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_owned();

                    if path.ends_with("/cancel") {
                        let tx = in_flight.lock().remove(&request_id);
                        let payload = if let Some(tx) = tx {
                            let _ = tx.send(());
                            confirmed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            r#"{"cancelled":true}"#
                        } else {
                            unconfirmed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            r#"{"cancelled":false}"#
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.flush().await;
                        return;
                    }

                    if !hold.load(std::sync::atomic::Ordering::SeqCst) {
                        let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.flush().await;
                        return;
                    }

                    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                    in_flight.lock().insert(request_id.clone(), cancel_tx);
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    reg.notify_one();

                    if send_headers_first {
                        let chunk = "data: {\"partial\":1}\n\n";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n",
                            chunk.len(),
                            chunk
                        );
                        if stream.write_all(resp.as_bytes()).await.is_err()
                            || stream.flush().await.is_err()
                        {
                            in_flight.lock().remove(&request_id);
                            return;
                        }
                    }

                    let mut eof_buf = [0u8; 16];
                    tokio::select! {
                        _ = cancel_rx => {}
                        _ = stream.read(&mut eof_buf) => {
                            // Client closed `/messages` before `/cancel` arrived.
                            in_flight.lock().remove(&request_id);
                        }
                    }
                });
            }
        });

        StatefulCragServer {
            confirmed_cancels,
            unconfirmed_cancels,
            hold_messages,
            registered,
            in_flight_count,
            task,
        }
    }

    #[tokio::test]
    async fn gemini_dropped_stream_cancels_before_closing_uds_messages_socket() {
        let tmp = TestTempDir::new("cg-cancel-race-stream");
        let socket = tmp.path.join("mock.sock");
        let srv = spawn_stateful_craggemini_uds(&socket, true).await;
        let client = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_craggemini_socket(socket);
        let limit = Duration::from_secs(2);
        let mut first = sample_gemini_outbound("/internal/v1/accounts/slot-s/messages");
        let mut resp = client
            .dispatch_turn(None, &mut first, limit, limit, None, Some("sess-race-1"))
            .await
            .unwrap();
        let chunk = resp.body.next_chunk().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&chunk).contains("partial"));

        // Drop mid-stream (simulating client 499 disconnect): `/messages` must stay open
        // until `/cancel` completes so CRAGGemini confirms `{"cancelled": true}`.
        drop(resp);
        tokio::time::timeout(limit, async {
            while srv
                .confirmed_cancels
                .load(std::sync::atomic::Ordering::SeqCst)
                == 0
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("expected confirmed cancel while /messages UDS socket remained open");
        assert_eq!(
            srv.unconfirmed_cancels
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        srv.hold_messages
            .store(false, std::sync::atomic::Ordering::SeqCst);
        tokio::time::timeout(limit, async {
            loop {
                let mut next = sample_gemini_outbound("/internal/v1/accounts/slot-s/messages");
                match client
                    .dispatch_turn(None, &mut next, limit, limit, None, Some("sess-race-1"))
                    .await
                {
                    Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy" => {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    result => {
                        assert_eq!(
                            result.unwrap().body.collect_bounded(32).await.unwrap(),
                            "ok"
                        );
                        break;
                    }
                }
            }
        })
        .await
        .expect("confirmed cancel must release session lock promptly");
        srv.task.abort();
    }

    #[tokio::test]
    async fn gemini_local_first_byte_timeout_cancels_before_closing_uds_messages_socket() {
        let tmp = TestTempDir::new("cg-cancel-race-fb");
        let socket = tmp.path.join("mock.sock");
        let srv = spawn_stateful_craggemini_uds(&socket, false).await;
        let client = CragGeminiClient::new(
            tmp.path.clone(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_craggemini_socket(socket);
        let mut first = sample_gemini_outbound("/internal/v1/accounts/slot-fb/messages");
        let err = client
            .dispatch_turn(
                None,
                &mut first,
                Duration::from_millis(80),
                Duration::from_secs(2),
                None,
                Some("sess-race-fb"),
            )
            .await
            .err()
            .expect("expected local first-byte timeout");
        assert!(
            matches!(
                &err,
                GatewayError::Blocked {
                    http_status: 504,
                    code,
                    ..
                } if code == GEMINI_FIRST_BYTE_TIMEOUT_CODE
            ),
            "got: {err:?}"
        );
        assert_eq!(
            srv.confirmed_cancels
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "local first-byte timeout must keep /messages open until /cancel is confirmed"
        );
        assert_eq!(
            srv.unconfirmed_cancels
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        // Because `abort_for_failover` releases the confirmed lease BEFORE returning,
        // an immediate failover call on the same session must succeed with ZERO sleep!
        srv.hold_messages
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let mut next = sample_gemini_outbound("/internal/v1/accounts/slot-fb-2/messages");
        let mut next_resp = client
            .dispatch_turn(
                None,
                &mut next,
                Duration::from_secs(2),
                Duration::from_secs(2),
                None,
                Some("sess-race-fb"),
            )
            .await
            .expect("immediate retry after confirmed local first-byte timeout must not see busy");
        assert_eq!(next_resp.body.collect_bounded(32).await.unwrap(), "ok");
        srv.task.abort();
    }

    #[tokio::test]
    async fn gemini_pre_ttfb_client_cancel_keeps_uds_messages_socket_open_until_cancelled() {
        let tmp = TestTempDir::new("cg-cancel-race-pre");
        let socket = tmp.path.join("mock.sock");
        let srv = spawn_stateful_craggemini_uds(&socket, false).await;
        let client = Arc::new(
            CragGeminiClient::new(
                tmp.path.clone(),
                Arc::new(DummyFleet),
                Arc::new(ApiDirectClient::default()),
            )
            .with_craggemini_socket(socket),
        );
        let limit = Duration::from_secs(2);
        let client_clone = Arc::clone(&client);
        let dispatch_task = tokio::spawn(async move {
            let mut outbound = sample_gemini_outbound("/internal/v1/accounts/slot-pre/messages");
            let _ = client_clone
                .dispatch_turn(
                    None,
                    &mut outbound,
                    limit,
                    limit,
                    None,
                    Some("sess-race-pre"),
                )
                .await;
        });

        tokio::time::timeout(limit, async {
            while srv
                .in_flight_count
                .load(std::sync::atomic::Ordering::SeqCst)
                == 0
            {
                srv.registered.notified().await;
            }
        })
        .await
        .expect("server never observed pre-TTFB /messages request");

        // Abort the dispatch task pre-TTFB (simulating client disconnect before headers).
        dispatch_task.abort();
        let _ = dispatch_task.await;

        tokio::time::timeout(limit, async {
            while srv
                .confirmed_cancels
                .load(std::sync::atomic::Ordering::SeqCst)
                == 0
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("pre-TTFB abort must keep /messages open until /cancel is confirmed");
        assert_eq!(
            srv.unconfirmed_cancels
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        srv.hold_messages
            .store(false, std::sync::atomic::Ordering::SeqCst);
        tokio::time::timeout(limit, async {
            loop {
                let mut next = sample_gemini_outbound("/internal/v1/accounts/slot-pre/messages");
                match client
                    .dispatch_turn(None, &mut next, limit, limit, None, Some("sess-race-pre"))
                    .await
                {
                    Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy" => {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    result => {
                        assert_eq!(
                            result.unwrap().body.collect_bounded(32).await.unwrap(),
                            "ok"
                        );
                        break;
                    }
                }
            }
        })
        .await
        .expect("confirmed pre-TTFB cancel must release session lock promptly");
        srv.task.abort();
    }
}
