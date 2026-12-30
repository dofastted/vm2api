//! Safe-JEV asynchronous upstream-rejection feedback service:
//! - Opt-in only (default off), requires explicit Safe-JEV consent (with matching version),
//!   an actual `https://jevtest.tersemind.cn` target, and a non-empty API Key allowlist.
//! - Only triggers when Safe-JEV genuinely passed the request (`safe` / `replay`) from
//!   `https://jevtest.tersemind.cn` and upstream subsequently rejected it due to content policy.
//! - Always posts exclusively to `https://jevtest.tersemind.cn/v1/feedbacks` without following
//!   redirects; never derives a feedback target from arbitrary `base_url` values.
//! - Request path performs only eligibility check, per-request deduplication, and lightweight
//!   enqueue (`Arc<Value>` / `Bytes`); all JSON parsing, recursive sanitization, serialization,
//!   and gzip compression execute in background `tokio::task::spawn_blocking`.
//! - Bounded in-memory queue (both item count and total queued bytes; drops and counts on
//!   overflow), single-attempt bounded-timeout async delivery (never blocks user requests or
//!   retries infinitely), race-free immediate stop on disable, and immediate queue purge +
//!   in-flight cancellation when an API key is removed from the allowlist.
//! - Structured logs record only counts, byte sizes, outcomes, and correlation IDs — never bodies.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use parking_lot::Mutex;
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use vm2_jscompat::string::lossy;

use super::client::jev_targets_for_provider;
use super::config::{
    JevConfig, SAFE_JEV_CONSENT_VERSION, SAFE_JEV_FEEDBACK_ENDPOINT, SAFE_JEV_PROVIDER,
    is_safe_jev_verdict_url,
};

pub const DEFAULT_FEEDBACK_QUEUE_CAPACITY: usize = 64;
pub const DEFAULT_FEEDBACK_QUEUE_MAX_BYTES: usize = 32 * 1024 * 1024;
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

/// Production HTTP transport for `/v1/feedbacks` (unauthenticated POST + gzip, bounded timeout,
/// pinned strictly to `https://jevtest.tersemind.cn/v1/feedbacks`, never follows redirects).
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
            if req.url != SAFE_JEV_FEEDBACK_ENDPOINT {
                tracing::error!(
                    target: "vm2_review::safe_jev_feedback",
                    result = "blocked_unexpected_host",
                    "refused to send Safe-JEV feedback to non-pinned URL"
                );
                return FeedbackSendOutcome::NetworkError;
            }
            let fut = client
                .post(SAFE_JEV_FEEDBACK_ENDPOINT)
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

/// Lightweight input handle handed from the request path to the background feedback worker.
/// Cloning `Parsed(Arc<Value>)` or `RawBytes(Bytes)` is O(1) so the user request path never
/// clones JSON trees, parses JSON, runs regexes, or compresses payloads synchronously.
#[derive(Clone, Debug)]
pub enum FeedbackJsonInput {
    Parsed(Arc<Value>),
    RawBytes(Bytes),
    RawErrorText { code: String, text: String },
}

impl From<Value> for FeedbackJsonInput {
    fn from(v: Value) -> Self {
        Self::Parsed(Arc::new(v))
    }
}

impl From<Arc<Value>> for FeedbackJsonInput {
    fn from(v: Arc<Value>) -> Self {
        Self::Parsed(v)
    }
}

impl From<Bytes> for FeedbackJsonInput {
    fn from(b: Bytes) -> Self {
        Self::RawBytes(b)
    }
}

impl FeedbackJsonInput {
    fn estimated_bytes(&self, cap: usize) -> usize {
        match self {
            Self::RawBytes(b) => b.len(),
            Self::RawErrorText { code, text } => code.len().saturating_add(text.len()) + 64,
            Self::Parsed(v) => estimate_json_bytes_bounded(v, cap),
        }
    }

    fn into_sanitized_value(self, fallback_error: bool) -> Option<Value> {
        match self {
            Self::Parsed(v) => Some(sanitize_feedback_value(v.as_ref())),
            Self::RawBytes(b) => {
                let parsed: Value = serde_json::from_slice(&b).ok()?;
                Some(sanitize_feedback_value(&parsed))
            }
            Self::RawErrorText { code, text } => {
                let parsed = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| {
                    if fallback_error {
                        json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "code": code,
                                "message": text,
                            }
                        })
                    } else {
                        Value::String(text)
                    }
                });
                Some(sanitize_feedback_value(&parsed))
            }
        }
    }
}

fn estimate_json_bytes_bounded(value: &Value, cap: usize) -> usize {
    fn walk(v: &Value, acc: &mut usize, cap: usize) {
        if *acc > cap {
            return;
        }
        match v {
            Value::Null => *acc = acc.saturating_add(4),
            Value::Bool(_) => *acc = acc.saturating_add(5),
            Value::Number(_) => *acc = acc.saturating_add(16),
            Value::String(s) => *acc = acc.saturating_add(s.len() + 2),
            Value::Array(items) => {
                *acc = acc.saturating_add(2);
                for item in items {
                    walk(item, acc, cap);
                    if *acc > cap {
                        return;
                    }
                }
            }
            Value::Object(map) => {
                *acc = acc.saturating_add(2);
                for (k, val) in map {
                    *acc = acc.saturating_add(k.len() + 4);
                    walk(val, acc, cap);
                    if *acc > cap {
                        return;
                    }
                }
            }
        }
    }
    let mut total = 0usize;
    walk(value, &mut total, cap);
    total
}

/// Input submitted when an upstream content-policy rejection occurs after a Safe-JEV pass.
#[derive(Clone, Debug)]
pub struct SafeJevRejectionReport {
    pub gateway_request_id: String,
    pub api_key_id: String,
    pub original_protocol: String,
    pub upstream_provider: String,
    pub http_status: u16,
    pub original_request: FeedbackJsonInput,
    pub upstream_error_body: FeedbackJsonInput,
    /// Optional O(1) wire byte hint (e.g. `raw_body.len() + err_text.len()`); when `0`, the
    /// service computes a fast bounded structural estimate without allocating or serializing.
    pub estimated_bytes: usize,
}

#[derive(Clone, Debug, Default)]
struct ActiveFeedbackConfig {
    active: bool,
    allowed_api_key_ids: HashSet<String>,
}

struct QueuedFeedbackJob {
    api_key_id: String,
    jev_request_id: Option<String>,
    original_protocol: String,
    upstream_provider: String,
    http_status: u16,
    original_request: FeedbackJsonInput,
    upstream_error_body: FeedbackJsonInput,
    estimated_bytes: usize,
}

#[derive(Default)]
struct BoundedFeedbackQueue {
    items: VecDeque<QueuedFeedbackJob>,
    queued_bytes: usize,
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
    // Strict lock ordering whenever both are held: `config` -> `queue`. Never hold `tracker`
    // together with `config` or `queue`.
    config: Mutex<ActiveFeedbackConfig>,
    tracker: Mutex<PassTracker>,
    queue: Mutex<BoundedFeedbackQueue>,
    capacity: usize,
    max_queue_bytes: usize,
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
        Self::with_transport_and_limits(
            transport,
            DEFAULT_FEEDBACK_QUEUE_CAPACITY,
            DEFAULT_FEEDBACK_QUEUE_MAX_BYTES,
        )
    }

    pub fn with_transport(transport: Arc<dyn FeedbackTransport>, queue_capacity: usize) -> Self {
        Self::with_transport_and_limits(transport, queue_capacity, DEFAULT_FEEDBACK_QUEUE_MAX_BYTES)
    }

    pub fn with_transport_and_limits(
        transport: Arc<dyn FeedbackTransport>,
        queue_capacity: usize,
        max_queue_bytes: usize,
    ) -> Self {
        Self {
            shared: Arc::new(SharedState {
                config: Mutex::new(ActiveFeedbackConfig::default()),
                tracker: Mutex::new(PassTracker::new()),
                queue: Mutex::new(BoundedFeedbackQueue::default()),
                capacity: queue_capacity.max(1),
                max_queue_bytes: max_queue_bytes.max(1),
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

    /// Reconfigure from the normalized `JevConfig`.
    /// - Activates only when an actual `https://jevtest.tersemind.cn` target is configured
    ///   (via `base_url` or any `api_keys` / `endpoints` line), consent version matches,
    ///   `feedback_enabled` is true, and `feedback_api_key_ids` is non-empty.
    /// - Disabling stops in-flight sends immediately and discards all queued items (`dropped`).
    /// - Removing an API key from `feedback_api_key_ids` immediately purges queued items for that
    ///   key (`dropped`) and cancels any in-flight job belonging to that key.
    pub fn configure(&self, cfg: &JevConfig) {
        let base_str = lossy(&cfg.base_url);
        let targets = jev_targets_for_provider(cfg.provider, &cfg.api_keys, &cfg.base_url);
        let has_safe_jev_target = cfg.provider == SAFE_JEV_PROVIDER
            && (is_safe_jev_verdict_url(&base_str)
                || targets
                    .iter()
                    .any(|t| is_safe_jev_verdict_url(&lossy(&t.url))));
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
            && cfg.provider == SAFE_JEV_PROVIDER
            && has_safe_jev_target
            && consent_ok
            && cfg.safe_jev.feedback_enabled
            && !allowed_keys.is_empty();

        // Acquire `config` -> `queue` atomically so enqueue cannot slip a removed-key or
        // post-disable item past the purge.
        let mut notify_stop = false;
        {
            let mut cfg_guard = self.shared.config.lock();
            let removed_any_key = cfg_guard
                .allowed_api_key_ids
                .iter()
                .any(|old| !allowed_keys.contains(old));
            cfg_guard.active = active;
            cfg_guard.allowed_api_key_ids = allowed_keys;

            let was_active = self.shared.active.swap(active, Ordering::SeqCst);
            if !active {
                self.shared.generation.fetch_add(1, Ordering::SeqCst);
                let discarded = {
                    let mut q = self.shared.queue.lock();
                    let n = q.items.len();
                    q.items.clear();
                    q.queued_bytes = 0;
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
                    notify_stop = true;
                }
            } else if removed_any_key {
                let purged = {
                    let mut q = self.shared.queue.lock();
                    let before = q.items.len();
                    q.items
                        .retain(|job| cfg_guard.allowed_api_key_ids.contains(&job.api_key_id));
                    q.queued_bytes = q
                        .items
                        .iter()
                        .fold(0usize, |acc, j| acc.saturating_add(j.estimated_bytes));
                    before.saturating_sub(q.items.len())
                };
                if purged > 0 {
                    let total_dropped = self
                        .shared
                        .dropped
                        .fetch_add(purged as u64, Ordering::Relaxed)
                        + purged as u64;
                    tracing::info!(
                        target: "vm2_review::safe_jev_feedback",
                        result = "dropped_key_removed",
                        purged,
                        dropped = total_dropped,
                        "Safe-JEV feedback allowlist updated; purged queued items for removed keys"
                    );
                }
                notify_stop = true;
            }
        }

        if notify_stop {
            self.shared.stop_notify.notify_waiters();
        }
    }

    /// Record that `gateway_request_id` was genuinely passed by Safe-JEV (`safe` or `replay`)
    /// from `https://jevtest.tersemind.cn`.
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

    /// Attempt to enqueue an upstream policy-rejection feedback item.
    /// Runs only eligibility, dedup, and bounded enqueue on the request path; sanitization,
    /// JSON serialization, and gzip compression execute in background `spawn_blocking`.
    /// Returns `true` if enqueued; `false` if skipped or dropped. Never blocks.
    pub fn report_upstream_policy_rejection(&self, report: SafeJevRejectionReport) -> bool {
        if !self.shared.active.load(Ordering::Acquire) || report.api_key_id.is_empty() {
            return false;
        }
        {
            let guard = self.shared.config.lock();
            if !guard.active || !guard.allowed_api_key_ids.contains(&report.api_key_id) {
                return false;
            }
        }

        let Some(jev_request_id) = self
            .shared
            .tracker
            .lock()
            .take_and_claim(&report.gateway_request_id)
        else {
            return false;
        };

        let est_cap = self
            .shared
            .max_queue_bytes
            .saturating_add(1)
            .max(MAX_FEEDBACK_UNCOMPRESSED_BYTES.saturating_add(1));
        let estimated_bytes = if report.estimated_bytes > 0 {
            report.estimated_bytes
        } else {
            report
                .original_request
                .estimated_bytes(est_cap)
                .saturating_add(report.upstream_error_body.estimated_bytes(est_cap))
                .max(1)
        };

        let job = QueuedFeedbackJob {
            api_key_id: report.api_key_id,
            jev_request_id: jev_request_id.clone(),
            original_protocol: report.original_protocol,
            upstream_provider: report.upstream_provider,
            http_status: report.http_status,
            original_request: report.original_request,
            upstream_error_body: report.upstream_error_body,
            estimated_bytes,
        };

        {
            // Lock order: `config` -> `queue` (matches `configure()`).
            let cfg_guard = self.shared.config.lock();
            if !cfg_guard.active
                || !self.shared.active.load(Ordering::Acquire)
                || !cfg_guard.allowed_api_key_ids.contains(&job.api_key_id)
            {
                return false;
            }
            let mut q = self.shared.queue.lock();
            if q.items.len() >= self.shared.capacity {
                let dropped = self.shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = jev_request_id.as_deref().unwrap_or(""),
                    estimated_bytes,
                    result = "dropped_full",
                    dropped,
                    "Safe-JEV feedback queue item limit reached; dropped"
                );
                return false;
            }
            if q.queued_bytes.saturating_add(estimated_bytes) > self.shared.max_queue_bytes {
                let dropped = self.shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = jev_request_id.as_deref().unwrap_or(""),
                    estimated_bytes,
                    queued_bytes = q.queued_bytes,
                    max_queue_bytes = self.shared.max_queue_bytes,
                    result = "dropped_bytes_limit",
                    dropped,
                    "Safe-JEV feedback queue byte limit reached; dropped"
                );
                return false;
            }
            q.queued_bytes = q.queued_bytes.saturating_add(estimated_bytes);
            q.items.push_back(job);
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
            queued: self.shared.queue.lock().items.len(),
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

enum PrepareDropReason {
    InvalidJson,
    SerializeError,
    Oversize { raw_bytes: usize },
    GzipError { raw_bytes: usize },
}

fn prepare_feedback_http_request(
    job: QueuedFeedbackJob,
) -> Result<FeedbackHttpRequest, PrepareDropReason> {
    let sanitized_request = job
        .original_request
        .into_sanitized_value(false)
        .ok_or(PrepareDropReason::InvalidJson)?;
    let sanitized_error = job
        .upstream_error_body
        .into_sanitized_value(true)
        .unwrap_or_else(|| json!({}));

    let envelope = json!({
        "jev_request_id": job.jev_request_id,
        "event_type": "upstream_rejected",
        "original_protocol": job.original_protocol,
        "original_request": sanitized_request,
        "upstream_response": {
            "provider": job.upstream_provider,
            "http_status": job.http_status,
            "body": sanitized_error,
        },
        "metadata": {
            "client": "vm2api",
        }
    });

    let raw_bytes = serde_json::to_vec(&envelope).map_err(|_| PrepareDropReason::SerializeError)?;
    if raw_bytes.len() > MAX_FEEDBACK_UNCOMPRESSED_BYTES {
        return Err(PrepareDropReason::Oversize {
            raw_bytes: raw_bytes.len(),
        });
    }
    let gzip_body = gzip_compress(&raw_bytes).map_err(|_| PrepareDropReason::GzipError {
        raw_bytes: raw_bytes.len(),
    })?;

    Ok(FeedbackHttpRequest {
        url: SAFE_JEV_FEEDBACK_ENDPOINT.to_owned(),
        content_type: "application/json; charset=utf-8",
        content_encoding: "gzip",
        user_agent: "vm2api-feedback/1.0",
        raw_bytes: raw_bytes.len(),
        gzip_body,
        timeout: FEEDBACK_TIMEOUT,
        jev_request_id: job.jev_request_id,
    })
}

fn is_job_permitted(shared: &SharedState, api_key_id: &str) -> bool {
    if !shared.active.load(Ordering::Acquire) {
        return false;
    }
    let cfg = shared.config.lock();
    cfg.active && cfg.allowed_api_key_ids.contains(api_key_id)
}

async fn worker_loop(shared: Arc<SharedState>) {
    loop {
        let next = {
            let mut q = shared.queue.lock();
            if !shared.active.load(Ordering::Acquire) {
                q.items.clear();
                q.queued_bytes = 0;
                None
            } else if let Some(job) = q.items.pop_front() {
                q.queued_bytes = q.queued_bytes.saturating_sub(job.estimated_bytes);
                Some(job)
            } else {
                None
            }
        };
        let Some(job) = next else {
            shared.wake.notified().await;
            continue;
        };

        // Register & enable stop_notify BEFORE reading generation/active/allowed_keys so a
        // concurrent `notify_waiters()` from `configure()` can never slip through the gap.
        let mut stop_fut = Box::pin(shared.stop_notify.notified());
        stop_fut.as_mut().enable();

        let epoch = shared.generation.load(Ordering::Acquire);
        let job_api_key_id = job.api_key_id.clone();
        let req_id = job.jev_request_id.clone().unwrap_or_default();

        if !is_job_permitted(&shared, &job_api_key_id) {
            tracing::info!(
                target: "vm2_review::safe_jev_feedback",
                jev_request_id = %req_id,
                result = "cancelled_before_prepare",
                "Safe-JEV feedback cancelled before preparation"
            );
            continue;
        }

        // Offload JSON parsing, recursive regex sanitization, serialization, and gzip compression
        // to the blocking pool, while racing against disable / key-removal cancellation.
        let blocking = tokio::task::spawn_blocking(move || prepare_feedback_http_request(job));
        tokio::pin!(blocking);

        let prepared = loop {
            tokio::select! {
                biased;
                () = &mut stop_fut => {
                    if shared.generation.load(Ordering::Acquire) != epoch
                        || !is_job_permitted(&shared, &job_api_key_id)
                    {
                        tracing::info!(
                            target: "vm2_review::safe_jev_feedback",
                            jev_request_id = %req_id,
                            result = "cancelled_during_prepare",
                            "Safe-JEV feedback cancelled during preparation"
                        );
                        break None;
                    }
                    stop_fut.set(shared.stop_notify.notified());
                    stop_fut.as_mut().enable();
                    if shared.generation.load(Ordering::Acquire) != epoch
                        || !is_job_permitted(&shared, &job_api_key_id)
                    {
                        break None;
                    }
                }
                res = &mut blocking => break Some(res),
            }
        };

        let Some(blocking_res) = prepared else {
            continue;
        };

        let http_req = match blocking_res {
            Ok(Ok(req)) => req,
            Ok(Err(PrepareDropReason::InvalidJson)) => {
                let dropped = shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = %req_id,
                    result = "dropped_invalid_json",
                    dropped,
                    "Safe-JEV feedback dropped on invalid request JSON"
                );
                continue;
            }
            Ok(Err(PrepareDropReason::SerializeError)) => {
                let dropped = shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = %req_id,
                    result = "dropped_serialize",
                    dropped,
                    "Safe-JEV feedback dropped on serialization error"
                );
                continue;
            }
            Ok(Err(PrepareDropReason::Oversize { raw_bytes })) => {
                let dropped = shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = %req_id,
                    raw_bytes,
                    result = "dropped_oversize",
                    dropped,
                    "Safe-JEV feedback dropped: exceeded 16 MiB limit"
                );
                continue;
            }
            Ok(Err(PrepareDropReason::GzipError { raw_bytes })) => {
                let dropped = shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = %req_id,
                    raw_bytes,
                    result = "dropped_gzip",
                    dropped,
                    "Safe-JEV feedback dropped on gzip error"
                );
                continue;
            }
            Err(_) => {
                let dropped = shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    target: "vm2_review::safe_jev_feedback",
                    jev_request_id = %req_id,
                    result = "dropped_prepare_panicked",
                    dropped,
                    "Safe-JEV feedback preparation task failed"
                );
                continue;
            }
        };

        // Re-register & enable stop_notify BEFORE re-checking active/generation/allowlist right
        // prior to handing the request to the HTTP transport.
        stop_fut.set(shared.stop_notify.notified());
        stop_fut.as_mut().enable();
        if shared.generation.load(Ordering::Acquire) != epoch
            || !is_job_permitted(&shared, &job_api_key_id)
        {
            tracing::info!(
                target: "vm2_review::safe_jev_feedback",
                jev_request_id = %req_id,
                raw_bytes = http_req.raw_bytes,
                gzip_bytes = http_req.gzip_body.len(),
                result = "cancelled_before_send",
                "Safe-JEV feedback cancelled after preparation before send"
            );
            continue;
        }

        let raw_bytes = http_req.raw_bytes;
        let gzip_bytes = http_req.gzip_body.len();
        let send_fut = shared.transport.send(http_req);
        tokio::pin!(send_fut);

        let outcome = loop {
            tokio::select! {
                biased;
                () = &mut stop_fut => {
                    if shared.generation.load(Ordering::Acquire) != epoch
                        || !is_job_permitted(&shared, &job_api_key_id)
                    {
                        tracing::info!(
                            target: "vm2_review::safe_jev_feedback",
                            jev_request_id = %req_id,
                            raw_bytes,
                            gzip_bytes,
                            result = "cancelled_disabled",
                            "Safe-JEV feedback cancelled in-flight"
                        );
                        break None;
                    }
                    stop_fut.set(shared.stop_notify.notified());
                    stop_fut.as_mut().enable();
                    if shared.generation.load(Ordering::Acquire) != epoch
                        || !is_job_permitted(&shared, &job_api_key_id)
                    {
                        break None;
                    }
                }
                res = &mut send_fut => break Some(res),
            }
        };

        let Some(outcome) = outcome else {
            continue;
        };

        if shared.generation.load(Ordering::Acquire) != epoch
            || !is_job_permitted(&shared, &job_api_key_id)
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

/// Normalize `camelCase`, `PascalCase`, `ACRONYMWord`, `kebab-case`, `dot.case`, and leading
/// underscores into canonical lowercase `snake_case` (e.g. `userId` -> `user_id`,
/// `clientIP` -> `client_ip`, `xApiKey` -> `x_api_key`, `_kinAccountId` -> `kin_account_id`).
fn normalize_key_to_snake_case(raw_key: &str) -> String {
    let trimmed = raw_key.trim().trim_start_matches('_');
    let chars: Vec<char> = trimmed.chars().collect();
    let mut out = String::with_capacity(trimmed.len() + 4);
    for (idx, &ch) in chars.iter().enumerate() {
        if ch == '-' || ch == '.' || ch == '_' || ch.is_whitespace() {
            if !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            continue;
        }
        if ch.is_ascii_uppercase() {
            let prev = idx.checked_sub(1).map(|i| chars[i]);
            let next = chars.get(idx + 1).copied();
            let boundary = match prev {
                Some(p) if p.is_ascii_lowercase() || p.is_ascii_digit() => true,
                Some(p)
                    if p.is_ascii_uppercase() && next.is_some_and(|n| n.is_ascii_lowercase()) =>
                {
                    true
                }
                _ => false,
            };
            if boundary && !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch.to_ascii_lowercase());
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

fn is_forbidden_key(raw_key: &str, value: &Value) -> bool {
    let norm = normalize_key_to_snake_case(raw_key);
    if norm == "user" && value.is_string() {
        return true;
    }
    if norm == "thread"
        && (value.is_string() || value.as_object().is_some_and(|o| o.contains_key("id")))
    {
        return true;
    }
    matches!(
        norm.as_str(),
        // HTTP headers, credentials, tokens, secrets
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
            // User / account / org / project / safety / device identity across all 4 protocols
            | "user_id"
            | "end_user_id"
            | "account_id"
            | "kin_account_id"
            | "account_email"
            | "email"
            | "org_id"
            | "organization_id"
            | "tenant_id"
            | "customer_id"
            | "client_id"
            | "project_id"
            | "api_key_id"
            | "device_id"
            | "machine_id"
            | "safety_identifier"
            // Session, conversation, cache-affinity, and response-chaining identifiers
            | "session_id"
            | "conversation"
            | "conversation_id"
            | "thread_id"
            | "prompt_cache_key"
            | "previous_response_id"
            // Client / proxy IP addresses
            | "client_ip"
            | "remote_ip"
            | "remote_addr"
            | "ip"
            | "ip_address"
            | "x_forwarded_for"
            | "x_real_ip"
            | "cf_connecting_ip"
            // Gateway slot / VM / node / lease topology
            | "slot_id"
            | "slot_name"
            | "vm_id"
            | "node_id"
            | "node_key"
            | "pool_id"
            | "lease_id"
            | "exit_id"
            | "worker_id"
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

/// Recursively strip headers, secrets, tokens, account/user/device/slot/session/conversation/
/// cache/response IDs (both snake_case and camelCase), `metadata.user_id`, and IP addresses
/// from a JSON value prior to sending to Safe-JEV `/v1/feedbacks`.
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
                let norm_k = normalize_key_to_snake_case(k);
                if matches!(norm_k.as_str(), "metadata" | "client_metadata")
                    && cleaned.as_object().is_some_and(Map::is_empty)
                {
                    continue;
                }
                out.insert(k.clone(), cleaned);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}
