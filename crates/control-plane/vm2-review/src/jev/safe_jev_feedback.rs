//! Safe-JEV asynchronous upstream-rejection feedback service:
//! - Opt-in only (default off), requires explicit Safe-JEV consent and a non-empty API Key allowlist.
//! - Only triggers when Safe-JEV genuinely passed the request (`safe` / `replay`) and upstream
//!   subsequently rejected it due to content policy.
//! - Strips HTTP headers, keys, tokens, account/user/device/slot IDs, `metadata.user_id`, and IPs
//!   from the user's original inbound request and upstream error body before gzip compression.
//! - Bounded in-memory queue (drops and counts on overflow), single-attempt bounded-timeout async
//!   delivery (never blocks user requests or retries infinitely), and immediate stop + queue
//!   discard when disabled.
//! - Structured logs record only counts, byte sizes, outcomes, and correlation IDs — never bodies.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use flate2::Compression;
use flate2::write::GzEncoder;
use parking_lot::Mutex;
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use vm2_jscompat::string::{lossy, w};

use super::config::{
    JevConfig, SAFE_JEV_CONSENT_VERSION, SAFE_JEV_DEFAULT_BASE_URL, SAFE_JEV_PROVIDER,
    is_safe_jev_url, safe_jev_feedback_url,
};

pub const DEFAULT_FEEDBACK_QUEUE_CAPACITY: usize = 64;
pub const FEEDBACK_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_FEEDBACK_UNCOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
const PASS_TRACKER_CAPACITY: usize = 8_192;
const PASS_TRACKER_TTL: Duration = Duration::from_secs(15 * 60);
const REPORTED_DEDUP_CAPACITY: usize = 8_192;

/// Live counters exposed to the admin panel (no bodies, no secrets).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SafeJevFeedbackStats {
    pub sent: u64,
    pub failed: u64,
    pub dropped: u64,
    pub queued: usize,
}

/// Outbound HTTP request handed to [`FeedbackTransport`].
#[derive(Clone, Debug)]
pub struct FeedbackHttpRequest {
    pub url: String,
    pub content_type: &'static str,
    pub content_encoding: &'static str,
    pub user_agent: &'static str,
    pub gzip_body: Vec<u8>,
    pub raw_bytes: usize,
    pub timeout: Duration,
    pub jev_request_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedbackSendOutcome {
    Ok { status: u16 },
    HttpError { status: u16 },
    Timeout,
    NetworkError,
}

pub type FeedbackFuture<'a> = Pin<Box<dyn Future<Output = FeedbackSendOutcome> + Send + 'a>>;

/// Transport seam for Safe-JEV `/v1/feedbacks` (mocked in tests; reqwest in production).
pub trait FeedbackTransport: Send + Sync {
    fn send(&self, req: FeedbackHttpRequest) -> FeedbackFuture<'_>;
}

/// Production HTTP transport for `/v1/feedbacks` (unauthenticated POST + gzip, bounded timeout).
#[derive(Clone)]
pub struct ReqwestFeedbackTransport {
    client: reqwest::Client,
}

impl ReqwestFeedbackTransport {
    pub fn new() -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .pool_max_idle_per_host(8)
            .tcp_keepalive(Duration::from_secs(30))
            .build()?;
        Ok(Self { client })
    }
}

impl FeedbackTransport for ReqwestFeedbackTransport {
    fn send(&self, req: FeedbackHttpRequest) -> FeedbackFuture<'_> {
        let client = self.client.clone();
        Box::pin(async move {
            let fut = client
                .post(&req.url)
                .header("content-type", req.content_type)
                .header("content-encoding", req.content_encoding)
                .header("user-agent", req.user_agent)
                .timeout(req.timeout)
                .body(req.gzip_body)
                .send();
            match tokio::time::timeout(req.timeout, fut).await {
                Err(_) => FeedbackSendOutcome::Timeout,
                Ok(Err(e)) if e.is_timeout() => FeedbackSendOutcome::Timeout,
                Ok(Err(_)) => FeedbackSendOutcome::NetworkError,
                Ok(Ok(resp)) => {
                    let status = resp.status().as_u16();
                    if resp.status().is_success() {
                        FeedbackSendOutcome::Ok { status }
                    } else {
                        FeedbackSendOutcome::HttpError { status }
                    }
                }
            }
        })
    }
}

/// Input submitted when an upstream content-policy rejection occurs after a Safe-JEV pass.
#[derive(Clone, Debug)]
pub struct SafeJevRejectionReport {
    pub gateway_request_id: String,
    pub api_key_id: String,
    pub original_protocol: String,
    pub upstream_provider: String,
    pub http_status: u16,
    pub original_request: Value,
    pub upstream_error_body: Value,
}

#[derive(Clone, Debug, Default)]
struct ActiveFeedbackConfig {
    active: bool,
    feedback_url: String,
    allowed_api_key_ids: HashSet<String>,
}

struct PassTracker {
    passed: HashMap<String, (Option<String>, Instant)>,
    passed_order: VecDeque<String>,
    reported: HashSet<String>,
    reported_order: VecDeque<String>,
}

impl PassTracker {
    fn new() -> Self {
        Self {
            passed: HashMap::new(),
            passed_order: VecDeque::new(),
            reported: HashSet::new(),
            reported_order: VecDeque::new(),
        }
    }

    fn record_pass(&mut self, gateway_request_id: &str, jev_request_id: Option<String>) {
        if gateway_request_id.is_empty() || self.reported.contains(gateway_request_id) {
            return;
        }
        let now = Instant::now();
        self.evict_expired(now);
        if self
            .passed
            .insert(gateway_request_id.to_owned(), (jev_request_id, now))
            .is_none()
        {
            self.passed_order.push_back(gateway_request_id.to_owned());
            while self.passed.len() > PASS_TRACKER_CAPACITY {
                let Some(old) = self.passed_order.pop_front() else {
                    break;
                };
                self.passed.remove(&old);
            }
        }
    }

    fn clear_pass(&mut self, gateway_request_id: &str) {
        if !gateway_request_id.is_empty() {
            self.passed.remove(gateway_request_id);
        }
    }

    /// Atomically consume a recorded Safe-JEV pass for `gateway_request_id` and mark it as
    /// reported so retries or slot switches can never send feedback more than once.
    fn take_and_claim(&mut self, gateway_request_id: &str) -> Option<Option<String>> {
        if gateway_request_id.is_empty() || self.reported.contains(gateway_request_id) {
            return None;
        }
        let now = Instant::now();
        let (jev_req_id, recorded_at) = self.passed.remove(gateway_request_id)?;
        if now.saturating_duration_since(recorded_at) > PASS_TRACKER_TTL {
            return None;
        }
        if self.reported.insert(gateway_request_id.to_owned()) {
            self.reported_order.push_back(gateway_request_id.to_owned());
            while self.reported.len() > REPORTED_DEDUP_CAPACITY {
                let Some(old) = self.reported_order.pop_front() else {
                    break;
                };
                self.reported.remove(&old);
            }
        }
        Some(jev_req_id)
    }

    fn evict_expired(&mut self, now: Instant) {
        while let Some(front) = self.passed_order.front() {
            match self.passed.get(front) {
                None => {
                    self.passed_order.pop_front();
                }
                Some((_, at)) if now.saturating_duration_since(*at) > PASS_TRACKER_TTL => {
                    let key = self.passed_order.pop_front().unwrap();
                    self.passed.remove(&key);
                }
                Some(_) => break,
            }
        }
    }
}

struct SharedState {
    config: Mutex<ActiveFeedbackConfig>,
    tracker: Mutex<PassTracker>,
    queue: Mutex<VecDeque<FeedbackHttpRequest>>,
    capacity: usize,
    active: AtomicBool,
    generation: AtomicU64,
    sent: AtomicU64,
    failed: AtomicU64,
    dropped: AtomicU64,
    wake: Notify,
    stop_notify: Notify,
    worker_spawned: AtomicBool,
    transport: Arc<dyn FeedbackTransport>,
}

/// Process-wide Safe-JEV feedback coordinator owned by `JevClient`.
pub struct SafeJevFeedbackService {
    shared: Arc<SharedState>,
}

impl SafeJevFeedbackService {
    pub fn new() -> Self {
        let transport: Arc<dyn FeedbackTransport> = match ReqwestFeedbackTransport::new() {
            Ok(t) => Arc::new(t),
            Err(e) => {
                tracing::error!(error = %e, "failed to build Safe-JEV feedback reqwest transport");
                Arc::new(NoopFeedbackTransport)
            }
        };
        Self::with_transport(transport, DEFAULT_FEEDBACK_QUEUE_CAPACITY)
    }

    pub fn with_transport(transport: Arc<dyn FeedbackTransport>, queue_capacity: usize) -> Self {
        Self {
            shared: Arc::new(SharedState {
                config: Mutex::new(ActiveFeedbackConfig::default()),
                tracker: Mutex::new(PassTracker::new()),
                queue: Mutex::new(VecDeque::new()),
                capacity: queue_capacity.max(1),
                active: AtomicBool::new(false),
                generation: AtomicU64::new(0),
                sent: AtomicU64::new(0),
                failed: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
                wake: Notify::new(),
                stop_notify: Notify::new(),
                worker_spawned: AtomicBool::new(false),
                transport,
            }),
        }
    }

    /// Reconfigure from the normalized `JevConfig`. Disabling stops in-flight sends immediately
    /// and discards any queued items (counting them in `dropped`).
    pub fn configure(&self, cfg: &JevConfig) {
        let base_str = lossy(&cfg.base_url);
        let uses_safe_jev = cfg.provider == SAFE_JEV_PROVIDER || is_safe_jev_url(&base_str);
        let consent_ok = cfg.safe_jev.consent_accepted
            && lossy(&cfg.safe_jev.consent_version) == SAFE_JEV_CONSENT_VERSION;
        let allowed_keys: HashSet<String> = cfg
            .safe_jev
            .feedback_api_key_ids
            .iter()
            .map(|id| lossy(id))
            .filter(|id| !id.is_empty())
            .collect();
        let active = cfg.enabled
            && uses_safe_jev
            && consent_ok
            && cfg.safe_jev.feedback_enabled
            && !allowed_keys.is_empty();

        let feedback_url = {
            let derived = lossy(&safe_jev_feedback_url(&cfg.base_url));
            if derived.is_empty() {
                lossy(&safe_jev_feedback_url(&w(SAFE_JEV_DEFAULT_BASE_URL)))
            } else {
                derived
            }
        };

        {
            let mut guard = self.shared.config.lock();
            guard.active = active;
            guard.feedback_url = feedback_url;
            guard.allowed_api_key_ids = allowed_keys;
        }

        let was_active = self.shared.active.swap(active, Ordering::SeqCst);
        if !active {
            // Bump generation and wake stop_notify so any in-flight HTTP call is aborted at once.
            self.shared.generation.fetch_add(1, Ordering::SeqCst);
            let discarded = {
                let mut q = self.shared.queue.lock();
                let n = q.len();
                q.clear();
                n
            };
            if discarded > 0 {
                let total_dropped = self
                    .shared
                    .dropped
                    .fetch_add(discarded as u64, Ordering::Relaxed)
                    + discarded as u64;
                tracing::info!(
                    target: "vm2_review::safe_jev_feedback",
                    result = "dropped_disabled",
                    discarded,
                    dropped = total_dropped,
                    "Safe-JEV feedback disabled; discarded queued items"
                );
            }
            if was_active || discarded > 0 {
                self.shared.stop_notify.notify_waiters();
            }
        }
    }

    /// Record that `gateway_request_id` was genuinely passed by Safe-JEV (`safe` or `replay`).
    pub fn record_safe_jev_pass(&self, gateway_request_id: &str, jev_request_id: Option<String>) {
        self.shared
            .tracker
            .lock()
            .record_pass(gateway_request_id, jev_request_id);
    }

    /// Clear any recorded Safe-JEV pass for `gateway_request_id` (e.g. if re-evaluated under
    /// another provider or fail-open).
    pub fn clear_safe_jev_pass(&self, gateway_request_id: &str) {
        self.shared.tracker.lock().clear_pass(gateway_request_id);
    }

    /// Attempt to enqueue a sanitized upstream policy-rejection feedback item.
    /// Returns `true` if enqueued; `false` if skipped or dropped. Never blocks.
    pub fn report_upstream_policy_rejection(&self, report: SafeJevRejectionReport) -> bool {
        if !self.shared.active.load(Ordering::Acquire) {
            return false;
        }
        let feedback_url = {
            let guard = self.shared.config.lock();
            if !guard.active
                || report.api_key_id.is_empty()
                || !guard.allowed_api_key_ids.contains(&report.api_key_id)
            {
                return false;
            }
            guard.feedback_url.clone()
        };
        if feedback_url.is_empty() {
            return false;
        }

        let Some(jev_request_id) = self
            .shared
            .tracker
            .lock()
            .take_and_claim(&report.gateway_request_id)
        else {
            return false;
        };

        let sanitized_request = sanitize_feedback_value(&report.original_request);
        let sanitized_error = sanitize_feedback_value(&report.upstream_error_body);
        let envelope = json!({
            "jev_request_id": jev_request_id,
            "event_type": "upstream_rejected",
            "original_protocol": report.original_protocol,
            "original_request": sanitized_request,
            "upstream_response": {
                "provider": report.upstream_provider,
                "http_status": report.http_status,
                "body": sanitized_error,
            },
            "metadata": {
                "client": "vm2api",
            }
        });

        let raw_bytes = match serde_json::to_vec(&envelope) {
            Ok(b) => b,
            Err(_) => {
                let dropped = self.shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = jev_request_id.as_deref().unwrap_or(""),
                    result = "dropped_serialize",
                    dropped,
                    "Safe-JEV feedback dropped on serialization error"
                );
                return false;
            }
        };

        if raw_bytes.len() > MAX_FEEDBACK_UNCOMPRESSED_BYTES {
            let dropped = self.shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            tracing::warn!(
                target: "vm2_review::safe_jev_feedback",
                jev_request_id = jev_request_id.as_deref().unwrap_or(""),
                raw_bytes = raw_bytes.len(),
                result = "dropped_oversize",
                dropped,
                "Safe-JEV feedback dropped: exceeded 16 MiB limit"
            );
            return false;
        }

        let gzip_body = match gzip_compress(&raw_bytes) {
            Ok(gz) => gz,
            Err(_) => {
                let dropped = self.shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = jev_request_id.as_deref().unwrap_or(""),
                    raw_bytes = raw_bytes.len(),
                    result = "dropped_gzip",
                    dropped,
                    "Safe-JEV feedback dropped on gzip error"
                );
                return false;
            }
        };

        let job = FeedbackHttpRequest {
            url: feedback_url,
            content_type: "application/json; charset=utf-8",
            content_encoding: "gzip",
            user_agent: "vm2api-feedback/1.0",
            raw_bytes: raw_bytes.len(),
            gzip_body,
            timeout: FEEDBACK_TIMEOUT,
            jev_request_id: jev_request_id.clone(),
        };

        {
            let mut q = self.shared.queue.lock();
            if !self.shared.active.load(Ordering::Acquire) {
                return false;
            }
            if q.len() >= self.shared.capacity {
                let dropped = self.shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = jev_request_id.as_deref().unwrap_or(""),
                    raw_bytes = job.raw_bytes,
                    gzip_bytes = job.gzip_body.len(),
                    result = "dropped_full",
                    dropped,
                    "Safe-JEV feedback queue full; dropped"
                );
                return false;
            }
            q.push_back(job);
        }

        self.ensure_worker_spawned();
        self.shared.wake.notify_one();
        true
    }

    /// Snapshot of current delivery counters.
    pub fn stats(&self) -> SafeJevFeedbackStats {
        SafeJevFeedbackStats {
            sent: self.shared.sent.load(Ordering::Relaxed),
            failed: self.shared.failed.load(Ordering::Relaxed),
            dropped: self.shared.dropped.load(Ordering::Relaxed),
            queued: self.shared.queue.lock().len(),
        }
    }

    fn ensure_worker_spawned(&self) {
        if self
            .shared
            .worker_spawned
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.shared.worker_spawned.store(false, Ordering::Release);
            return;
        };
        let shared = Arc::clone(&self.shared);
        handle.spawn(async move {
            worker_loop(shared).await;
        });
    }
}

impl Default for SafeJevFeedbackService {
    fn default() -> Self {
        Self::new()
    }
}

async fn worker_loop(shared: Arc<SharedState>) {
    loop {
        let next = {
            let mut q = shared.queue.lock();
            if !shared.active.load(Ordering::Acquire) {
                q.clear();
                None
            } else {
                q.pop_front()
            }
        };
        let Some(job) = next else {
            shared.wake.notified().await;
            continue;
        };
        let epoch = shared.generation.load(Ordering::Acquire);
        if !shared.active.load(Ordering::Acquire) {
            continue;
        }
        let raw_bytes = job.raw_bytes;
        let gzip_bytes = job.gzip_body.len();
        let req_id = job.jev_request_id.clone().unwrap_or_default();

        let send_fut = shared.transport.send(job);
        tokio::pin!(send_fut);

        let outcome = loop {
            tokio::select! {
                biased;
                () = shared.stop_notify.notified() => {
                    if !shared.active.load(Ordering::Acquire)
                        || shared.generation.load(Ordering::Acquire) != epoch
                    {
                        tracing::info!(
                            target: "vm2_review::safe_jev_feedback",
                            jev_request_id = %req_id,
                            raw_bytes,
                            gzip_bytes,
                            result = "cancelled_disabled",
                            "Safe-JEV feedback cancelled after disable"
                        );
                        break None;
                    }
                }
                res = &mut send_fut => break Some(res),
            }
        };

        let Some(outcome) = outcome else {
            continue;
        };

        if !shared.active.load(Ordering::Acquire)
            || shared.generation.load(Ordering::Acquire) != epoch
        {
            continue;
        }

        match outcome {
            FeedbackSendOutcome::Ok { status } => {
                let sent = shared.sent.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::info!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = %req_id,
                    http_status = status,
                    raw_bytes,
                    gzip_bytes,
                    result = "ok",
                    sent,
                    failed = shared.failed.load(Ordering::Relaxed),
                    dropped = shared.dropped.load(Ordering::Relaxed),
                    "Safe-JEV feedback sent"
                );
            }
            FeedbackSendOutcome::HttpError { status } => {
                let failed = shared.failed.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = %req_id,
                    http_status = status,
                    raw_bytes,
                    gzip_bytes,
                    result = "http_error",
                    sent = shared.sent.load(Ordering::Relaxed),
                    failed,
                    dropped = shared.dropped.load(Ordering::Relaxed),
                    "Safe-JEV feedback HTTP error"
                );
            }
            FeedbackSendOutcome::Timeout => {
                let failed = shared.failed.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = %req_id,
                    raw_bytes,
                    gzip_bytes,
                    result = "timeout",
                    sent = shared.sent.load(Ordering::Relaxed),
                    failed,
                    dropped = shared.dropped.load(Ordering::Relaxed),
                    "Safe-JEV feedback timed out"
                );
            }
            FeedbackSendOutcome::NetworkError => {
                let failed = shared.failed.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = %req_id,
                    raw_bytes,
                    gzip_bytes,
                    result = "network_error",
                    sent = shared.sent.load(Ordering::Relaxed),
                    failed,
                    dropped = shared.dropped.load(Ordering::Relaxed),
                    "Safe-JEV feedback network error"
                );
            }
        }
    }
}

struct NoopFeedbackTransport;

impl FeedbackTransport for NoopFeedbackTransport {
    fn send(&self, _req: FeedbackHttpRequest) -> FeedbackFuture<'_> {
        Box::pin(async { FeedbackSendOutcome::NetworkError })
    }
}

fn gzip_compress(raw: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::fast());
    encoder.write_all(raw)?;
    encoder.finish()
}

// ============================================================================
// Recursive payload sanitizer (headers, secrets, tokens, IDs, IPs, slots)
// ============================================================================

static RE_BEARER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{6,}").expect("bearer regex"));
static RE_API_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:sk-(?:ant|proj|sjev|live|test)-[A-Za-z0-9_-]{8,}|sk-[A-Za-z0-9_-]{16,}|AIza[0-9A-Za-z_-]{20,}|gh[pousr]_[A-Za-z0-9_]{16,}|xox[baprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16})\b",
    )
    .expect("api key regex")
});
static RE_JWT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b")
        .expect("jwt regex")
});
static RE_IPV4: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:(?:25[0-5]|2[0-4]\d|1?\d?\d)\.){3}(?:25[0-5]|2[0-4]\d|1?\d?\d)\b")
        .expect("ipv4 regex")
});
static RE_IPV6: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:(?:[0-9a-f]{1,4}:){3,7}[0-9a-f]{1,4}|(?:[0-9a-f]{1,4}:){1,6}:[0-9a-f]{1,4}(?::[0-9a-f]{1,4}){0,5}|(?:[0-9a-f]{1,4}:){1,7}:)\b",
    )
    .expect("ipv6 regex")
});

fn is_forbidden_key(raw_key: &str, value: &Value) -> bool {
    let norm: String = raw_key
        .trim()
        .chars()
        .map(|c| {
            if c == '-' {
                '_'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    if norm == "user" && value.is_string() {
        return true;
    }
    matches!(
        norm.as_str(),
        "authorization"
            | "proxy_authorization"
            | "x_api_key"
            | "api_key"
            | "apikey"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "session_token"
            | "auth_token"
            | "token"
            | "secret"
            | "client_secret"
            | "password"
            | "passwd"
            | "cookie"
            | "set_cookie"
            | "headers"
            | "request_headers"
            | "raw_headers"
            | "user_id"
            | "account_id"
            | "account_email"
            | "email"
            | "org_id"
            | "organization_id"
            | "tenant_id"
            | "api_key_id"
            | "device_id"
            | "machine_id"
            | "client_ip"
            | "remote_ip"
            | "ip"
            | "ip_address"
            | "x_forwarded_for"
            | "x_real_ip"
            | "cf_connecting_ip"
            | "slot_id"
            | "slot_name"
            | "vm_id"
            | "node_id"
            | "node_key"
            | "pool_id"
            | "lease_id"
            | "exit_id"
            | "worker_id"
            | "session_id"
    )
}

fn scrub_string(input: &str) -> String {
    let s1 = RE_BEARER.replace_all(input, "Bearer [REDACTED]");
    let s2 = RE_API_KEY.replace_all(&s1, "[REDACTED_KEY]");
    let s3 = RE_JWT.replace_all(&s2, "[REDACTED_TOKEN]");
    let s4 = RE_IPV4.replace_all(&s3, "[REDACTED_IP]");
    let s5 = RE_IPV6.replace_all(&s4, "[REDACTED_IP]");
    s5.into_owned()
}

/// Recursively strip headers, secrets, tokens, account/user/device/slot IDs, `metadata.user_id`,
/// and IP addresses from a JSON value prior to sending to Safe-JEV `/v1/feedbacks`.
pub fn sanitize_feedback_value(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(scrub_string(s)),
        Value::Array(items) => Value::Array(items.iter().map(sanitize_feedback_value).collect()),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if is_forbidden_key(k, v) {
                    continue;
                }
                let cleaned = sanitize_feedback_value(v);
                if k == "metadata" && cleaned.as_object().is_some_and(Map::is_empty) {
                    continue;
                }
                out.insert(k.clone(), cleaned);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}
