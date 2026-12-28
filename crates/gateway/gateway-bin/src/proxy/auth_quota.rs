use super::{
    GatewayDataPlane, KeyOperation, authorize_key_operation, image_forbidden,
    localized_error_response,
};
use crate::handover::HandoverCoordinator;
use axum::http::Uri;
use axum::http::header::{self, HeaderValue};
use axum::response::Response;
use compact_str::CompactString;
use futures_util::{FutureExt, future::BoxFuture};
use gateway_ir::WireProtocol;
use gateway_proto::StrictOfficialUserId;
use gateway_store::{
    ApiKeyAuthRecord, AuthStore, ConcurrencyPermit, MASTER_API_KEY_ID, PANEL_SESSION_KEY_PREFIX,
    QuotaCheckVerdict, RpmCheckResult, RpmReservation, StoreError, check_api_key_quota,
};
use gateway_upstream::CodexRealtimeLookupResult;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tracing::warn;

const RATE_LIMITER_MAX_BUCKETS: usize = 10_000;

#[derive(Clone, Debug)]
struct RateBucket {
    tokens: f64,
    last: Instant,
}

/// Global token-bucket rate limiter matching `src/lib/core/security.mjs:61-94` (`createRateLimiter`)
/// and `src/server.mjs` (`requireAuthAsync`):
/// - `capacity <= 0 || refill_per_sec <= 0` disables limiting.
/// - Bounded to `10_000` buckets (sweeps refilled buckets first, then evicts oldest).
/// - Panel sessions (`__panel:<user>__`) are always bucketed under `panel:<user>`.
/// - Master Key (`__master__`) is unlimited unless `rate_capacity_explicit == true` (`KIN_RATE_CAP` set).
/// - Managed API keys follow their own panel limits (quota/window/concurrency).
#[derive(Clone, Debug)]
pub struct GatewayRateLimiter {
    capacity: f64,
    refill_per_sec: f64,
    rate_capacity_explicit: bool,
    buckets: Arc<Mutex<HashMap<String, RateBucket>>>,
}

impl GatewayRateLimiter {
    pub fn new(capacity: f64, refill_per_sec: f64, rate_capacity_explicit: bool) -> Self {
        Self {
            capacity,
            refill_per_sec,
            rate_capacity_explicit,
            buckets: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.capacity.is_finite()
            && self.refill_per_sec.is_finite()
            && self.capacity > 0.0
            && self.refill_per_sec > 0.0
    }

    /// Consume 1 token for `bucket_key`; returns `Err(retry_after_sec)` when rate-limited.
    pub fn allow(&self, bucket_key: &str) -> Result<(), u64> {
        if !self.is_enabled() {
            return Ok(());
        }
        let now = Instant::now();
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(bucket) = guard.get_mut(bucket_key) {
            let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
            bucket.tokens = (bucket.tokens + elapsed * self.refill_per_sec).min(self.capacity);
            bucket.last = now;
            if bucket.tokens < 1.0 {
                let deficit = (1.0 - bucket.tokens).max(0.0);
                let retry_after = (deficit / self.refill_per_sec).ceil().max(1.0) as u64;
                return Err(retry_after);
            }
            bucket.tokens -= 1.0;
            return Ok(());
        }

        if guard.len() >= RATE_LIMITER_MAX_BUCKETS {
            let cap = self.capacity;
            let refill = self.refill_per_sec;
            guard.retain(|_, b| {
                let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
                b.tokens + elapsed * refill < cap
            });
            if guard.len() >= RATE_LIMITER_MAX_BUCKETS {
                if let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, b)| b.last)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_key);
                }
            }
        }

        if self.capacity < 1.0 {
            let deficit = (1.0 - self.capacity).max(0.0);
            let retry_after = (deficit / self.refill_per_sec).ceil().max(1.0) as u64;
            return Err(retry_after);
        }
        guard.insert(
            bucket_key.to_owned(),
            RateBucket {
                tokens: self.capacity - 1.0,
                last: now,
            },
        );
        Ok(())
    }

    /// Apply Node `requireAuthAsync` rate-limit semantics to an authenticated key record.
    pub fn check_authenticated(&self, api_key: &ApiKeyAuthRecord) -> Result<(), u64> {
        if !self.is_enabled() {
            return Ok(());
        }
        if api_key.id == MASTER_API_KEY_ID {
            if self.rate_capacity_explicit {
                let key = format!("master:{}", api_key.key_hash);
                return self.allow(&key);
            }
            return Ok(());
        }
        if let Some(user) = api_key
            .id
            .strip_prefix(PANEL_SESSION_KEY_PREFIX)
            .and_then(|s| s.strip_suffix("__"))
        {
            let key = format!("panel:{user}");
            return self.allow(&key);
        }
        Ok(())
    }
}

fn extract_panel_token(headers: &http::HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-panel-token").and_then(|v| v.to_str().ok()) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            let trimmed = part.trim();
            if let Some(val) = trimmed.strip_prefix("kin_panel_token=") {
                let tok = val.trim();
                if !tok.is_empty() {
                    return Some(tok.to_owned());
                }
            }
        }
    }
    None
}

pub(crate) fn extract_api_key_token_with_uri(
    headers: &http::HeaderMap,
    uri: Option<&Uri>,
) -> Option<String> {
    if let Some(panel_tok) = extract_panel_token(headers) {
        return Some(panel_tok);
    }
    for hdr_name in ["x-api-key", "x-goog-api-key"] {
        if let Some(v) = headers.get(hdr_name).and_then(|v| v.to_str().ok()) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = auth.trim();
        if let Some((scheme, rest)) = trimmed.split_once(char::is_whitespace) {
            if scheme.eq_ignore_ascii_case("bearer") {
                let token = rest.trim();
                if !token.is_empty() {
                    return Some(token.to_owned());
                }
            }
        }
    }
    if let Some(q) = uri.and_then(|u| u.query()) {
        for pair in q.split('&') {
            if let Some(val) = pair.strip_prefix("key=") {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

pub(crate) fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn extract_client_ip(headers: &http::HeaderMap) -> Option<CompactString> {
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(first) = xff
            .split(',')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(CompactString::from(first));
        }
    }
    headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from)
}

pub(crate) fn extract_device_id(
    headers: &http::HeaderMap,
    user_id: Option<&StrictOfficialUserId>,
) -> Option<CompactString> {
    if let Some(uid) = user_id {
        if !uid.device_id.is_empty() {
            return Some(CompactString::from(uid.device_id.as_str()));
        }
    }
    headers
        .get("x-device-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from)
}

/// Resolve `origin_pool_id` for `/v1/agent/sessions`:
/// Only master/admin-panel sessions (`api_key.is_master_session()`) may pick an arbitrary pool via
/// `x-vm2api-pool` when unbound; managed keys may ONLY select pools explicitly authorized in
/// `allowed_pool_ids` / `default_pool_id`, falling back to their bound default or `__virtual_claude__`.
pub fn resolve_origin_pool_id(
    headers: &http::HeaderMap,
    api_key: &ApiKeyAuthRecord,
) -> CompactString {
    let requested = headers
        .get("x-vm2api-pool")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    api_key
        .resolve_requested_pool_id(requested)
        .unwrap_or_else(|| CompactString::const_new("__virtual_claude__"))
}

pub(crate) fn flatten_headers_lowercase(headers: &http::HeaderMap) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            out.insert(k.as_str().to_ascii_lowercase(), s.to_owned());
        }
    }
    out
}

impl GatewayDataPlane {
    /// Bind the final billing handle before the first scheduler attempt. Retries and
    /// streaming tails must clone this handle, never reserve another unit.
    pub(crate) async fn for_billable_dispatch(
        &self,
        key: &ApiKeyAuthRecord,
        request_id: &str,
        proto: WireProtocol,
        deadline: tokio::time::Instant,
    ) -> Result<Self, Response> {
        if !self.auth_store.requires_request_reservation(key) {
            return Ok(self.clone());
        }
        let auth_store = match tokio::time::timeout_at(
            deadline,
            self.auth_store
                .reserve_for_dispatch(&key.id, request_id, request_id, false),
        )
        .await
        {
            Ok(Ok(Some(store))) => store,
            Ok(Ok(None)) => {
                return Err(localized_error_response(
                    proto,
                    429,
                    "api_key_quota_exhausted",
                    "API key request quota exhausted",
                ));
            }
            Ok(Err(_)) | Err(_) => {
                warn!("request quota reservation unavailable before dispatch");
                return Err(localized_error_response(
                    proto,
                    503,
                    "quota_unavailable",
                    "Request quota temporarily unavailable",
                ));
            }
        };
        Ok(Self {
            auth_store,
            ..self.clone()
        })
    }
}

pub(crate) async fn authenticate_and_check_quota(
    dp: &GatewayDataPlane,
    rate_limiter: Option<&GatewayRateLimiter>,
    headers: &http::HeaderMap,
    uri: &Uri,
    proto: WireProtocol,
) -> Result<ApiKeyAuthRecord, Response> {
    authenticate_and_gate_quota(dp, rate_limiter, headers, uri, proto, true)
        .await
        .map(|(rec, _)| rec)
}

pub(crate) async fn authenticate_and_peek_quota(
    dp: &GatewayDataPlane,
    rate_limiter: Option<&GatewayRateLimiter>,
    headers: &http::HeaderMap,
    uri: &Uri,
    proto: WireProtocol,
) -> Result<ApiKeyAuthRecord, Response> {
    let operation = if matches!(uri.path(), "/v1/models" | "/v1beta/models")
        || ((uri.path().starts_with("/v1/models/") || uri.path().starts_with("/v1beta/models/"))
            && !uri.path().contains('%')
            && crate::p2_routes::parse_models_route(uri.path()).is_some())
    {
        KeyOperation::Models
    } else {
        KeyOperation::Other
    };
    authenticate_and_gate_quota_inner(
        dp,
        rate_limiter,
        headers,
        uri,
        proto,
        false,
        None,
        None,
        operation,
        None,
        None,
    )
    .await
    .map(|(rec, _, _)| rec)
}

/// Admits a request that steers the open Live call `call_id`. The call was paid for when it
/// started, so its own key may still join it and hang up after that used up the quota. Every other
/// check stays, and so does the quota for any call this key did not start.
pub(crate) async fn authenticate_call_control(
    dp: &GatewayDataPlane,
    rate_limiter: Option<&GatewayRateLimiter>,
    headers: &http::HeaderMap,
    uri: &Uri,
    proto: WireProtocol,
    call_id: &str,
) -> Result<ApiKeyAuthRecord, Response> {
    authenticate_and_gate_quota_inner(
        dp,
        rate_limiter,
        headers,
        uri,
        proto,
        false,
        None,
        None,
        KeyOperation::Other,
        None,
        Some(PaidWork::Call(call_id)),
    )
    .await
    .map(|(rec, _, _)| rec)
}

/// What a key that used up its quota may still be let in for.
#[derive(Clone, Copy)]
pub(crate) enum PaidWork<'a> {
    /// Steering this Live call, if the key started it.
    Call(&'a str),
    /// Only the body tells. The caller must ask [`used_up_refusal`] once it has read that.
    Unread,
}

/// The refusal [`PaidWork::Unread`] put off.
pub(crate) fn used_up_refusal(api_key: &ApiKeyAuthRecord, proto: WireProtocol) -> Option<Response> {
    let now_ms = current_time_ms();
    quota_refusal(proto, check_api_key_quota(api_key, now_ms), now_ms)
}

/// The quota verdict on a key that is let in for work it already paid for. A used-up key is
/// reported as such before its expiry is looked at, so that is checked here.
fn paid_work_verdict(
    api_key: &ApiKeyAuthRecord,
    verdict: QuotaCheckVerdict,
    now_ms: u64,
) -> QuotaCheckVerdict {
    match verdict {
        QuotaCheckVerdict::RequestsQuotaExhausted { .. }
        | QuotaCheckVerdict::UsdQuotaExhausted { .. }
        | QuotaCheckVerdict::WindowExceeded { .. } => {
            if api_key.is_expired(now_ms) {
                QuotaCheckVerdict::Expired {
                    expires_at: api_key
                        .effective_expires_at()
                        .unwrap_or_default()
                        .to_owned(),
                }
            } else {
                QuotaCheckVerdict::Allowed
            }
        }
        other => other,
    }
}

pub(crate) async fn rollback_rpm_bounded(
    dp: &GatewayDataPlane,
    handover: &Arc<HandoverCoordinator>,
    key_id: &str,
    reservation: RpmReservation,
    deadline: tokio::time::Instant,
) {
    let auth_store = Arc::clone(&dp.auth_store);
    let key_id = key_id.to_owned();
    let inflight_rb = handover.track_request();
    let mut rb_task = tokio::spawn(async move {
        let _inflight = inflight_rb;
        auth_store
            .rollback_rpm_reservation(key_id.as_str(), reservation)
            .await;
    });
    let wait_until = std::cmp::min(
        deadline,
        tokio::time::Instant::now() + std::time::Duration::from_millis(500),
    );
    if tokio::time::Instant::now() < wait_until {
        let _ = tokio::time::timeout_at(wait_until, &mut rb_task).await;
    }
}

type AdmissionResult = Result<(RpmCheckResult, Option<ConcurrencyPermit>), StoreError>;
type AdmissionTask = BoxFuture<'static, std::thread::Result<(AdmissionResult, Instant)>>;

struct PendingRpmChargeGuard {
    handover: Arc<HandoverCoordinator>,
    auth_store: Arc<dyn AuthStore>,
    key_id: CompactString,
    task: Option<AdmissionTask>,
    runtime: tokio::runtime::Handle,
}

impl PendingRpmChargeGuard {
    fn disarm(&mut self) {
        self.task = None;
    }
}

impl Drop for PendingRpmChargeGuard {
    fn drop(&mut self) {
        let Some(task) = self.task.take() else {
            return;
        };
        let inflight = self.handover.track_request();
        let auth_store = Arc::clone(&self.auth_store);
        let key_id = self.key_id.clone();
        // Cancellation transfers the already-polled future, never a fresh
        // admission. Keep the handover guard until rollback has finished.
        self.runtime.spawn(async move {
            let _inflight = inflight;
            if let Ok((Ok((res, permit)), _)) = task.await {
                drop(permit);
                if let Some(reservation) = res.reservation_for_rollback() {
                    auth_store
                        .rollback_rpm_reservation(key_id.as_str(), reservation)
                        .await;
                }
            }
        });
    }
}

pub(crate) async fn authenticate_and_gate_quota(
    dp: &GatewayDataPlane,
    rate_limiter: Option<&GatewayRateLimiter>,
    headers: &http::HeaderMap,
    uri: &Uri,
    proto: WireProtocol,
    consume_rpm: bool,
) -> Result<(ApiKeyAuthRecord, Option<RpmReservation>), Response> {
    authenticate_and_gate_quota_inner(
        dp,
        rate_limiter,
        headers,
        uri,
        proto,
        consume_rpm,
        None,
        None,
        KeyOperation::Other,
        None,
        None,
    )
    .await
    .map(|(key, rpm, _)| (key, rpm))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn authenticate_and_gate_quota_bounded(
    dp: &GatewayDataPlane,
    handover: &Arc<HandoverCoordinator>,
    rate_limiter: Option<&GatewayRateLimiter>,
    headers: &http::HeaderMap,
    uri: &Uri,
    proto: WireProtocol,
    consume_rpm: bool,
    deadline: tokio::time::Instant,
    timeout_msg: String,
    paid_work: Option<PaidWork<'_>>,
) -> Result<(ApiKeyAuthRecord, Option<RpmReservation>), Response> {
    authenticate_and_gate_quota_inner(
        dp,
        rate_limiter,
        headers,
        uri,
        proto,
        consume_rpm,
        Some((handover, deadline, timeout_msg)),
        None,
        KeyOperation::Other,
        None,
        paid_work,
    )
    .await
    .map(|(key, rpm, _)| (key, rpm))
}

/// `None` when the key may go on.
fn quota_refusal(proto: WireProtocol, verdict: QuotaCheckVerdict, now_ms: u64) -> Option<Response> {
    let (status, code, message) = match verdict {
        QuotaCheckVerdict::Allowed => return None,
        QuotaCheckVerdict::StatusDisabled { status } => (
            403,
            "api_key_disabled",
            format!("API key status is {status}"),
        ),
        QuotaCheckVerdict::Expired { expires_at } => (
            403,
            "api_key_expired",
            format!("API key expired at {expires_at}"),
        ),
        QuotaCheckVerdict::RequestsQuotaExhausted { limit, used } => (
            429,
            "api_key_quota_exhausted",
            format!("API key request quota exhausted ({used}/{limit})"),
        ),
        QuotaCheckVerdict::UsdQuotaExhausted { .. } => {
            (429, "quota_exhausted", "API key quota exhausted".to_owned())
        }
        QuotaCheckVerdict::WindowExceeded {
            window,
            reset_at_ms,
            ..
        } => {
            let retry_after = reset_at_ms.saturating_sub(now_ms).div_ceil(1_000).max(1);
            let mut resp = localized_error_response(
                proto,
                429,
                "rate_limit_exceeded",
                format!("API key {window} spend limit exceeded"),
            );
            if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            return Some(resp);
        }
    };
    Some(localized_error_response(proto, status, code, message))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn authenticate_and_gate_quota_inner(
    dp: &GatewayDataPlane,
    rate_limiter: Option<&GatewayRateLimiter>,
    headers: &http::HeaderMap,
    uri: &Uri,
    proto: WireProtocol,
    consume_rpm: bool,
    bound: Option<(&Arc<HandoverCoordinator>, tokio::time::Instant, String)>,
    pre_verified_api_key: Option<ApiKeyAuthRecord>,
    operation: KeyOperation,
    ingress: Option<&str>,
    paid_work: Option<PaidWork<'_>>,
) -> Result<
    (
        ApiKeyAuthRecord,
        Option<RpmReservation>,
        Option<ConcurrencyPermit>,
    ),
    Response,
> {
    if let Some((_, deadline, timeout_msg)) = &bound {
        if tokio::time::Instant::now() >= *deadline {
            return Err(localized_error_response(
                proto,
                504,
                "gateway_timeout",
                timeout_msg.clone(),
            ));
        }
    }
    let api_key = if let Some(rec) = pre_verified_api_key {
        rec
    } else {
        let Some(raw_key) = extract_api_key_token_with_uri(headers, Some(uri)) else {
            return Err(localized_error_response(
                proto,
                401,
                "authentication_error",
                "Missing API key",
            ));
        };

        let auth_res = match &bound {
            Some((_, deadline, timeout_msg)) => {
                if tokio::time::Instant::now() >= *deadline {
                    return Err(localized_error_response(
                        proto,
                        504,
                        "gateway_timeout",
                        timeout_msg.clone(),
                    ));
                }
                match tokio::time::timeout_at(
                    *deadline,
                    dp.auth_store.authenticate_api_key(&raw_key),
                )
                .await
                {
                    Ok(r) => r,
                    Err(_) => {
                        return Err(localized_error_response(
                            proto,
                            504,
                            "gateway_timeout",
                            timeout_msg.clone(),
                        ));
                    }
                }
            }
            None => dp.auth_store.authenticate_api_key(&raw_key).await,
        };

        match auth_res {
            Ok(Some(rec)) => rec,
            Ok(None) => {
                return Err(localized_error_response(
                    proto,
                    401,
                    "authentication_error",
                    "Invalid API key",
                ));
            }
            Err(e) => {
                warn!(error = %e, "AuthStore error on unified dataplane");
                return Err(localized_error_response(
                    proto,
                    503,
                    "auth_store_unavailable",
                    "Auth store unavailable",
                ));
            }
        }
    };

    if let Some(request_id) = ingress {
        tracing::debug!(target: "gateway_dispatch::authenticated", %request_id);
    }
    if !authorize_key_operation(&api_key, operation) {
        return Err(image_forbidden());
    }
    if api_key.has_resource_scope() {
        let mut requested = headers.get_all("x-vm2api-pool").iter();
        let pool = requested
            .next()
            .map(|v| v.to_str().unwrap_or_default().trim());
        if requested.next().is_some()
            || pool == Some("")
            || api_key
                .resource_routes(&dp.engine.config_snapshot().raw, pool, None, false)
                .is_empty()
        {
            return Err(localized_error_response(
                proto,
                403,
                "pool_forbidden",
                "No authorized resources for this request",
            ));
        }
    }
    if let Some(limiter) = rate_limiter {
        if let Err(retry_after) = limiter.check_authenticated(&api_key) {
            let mut resp = localized_error_response(
                proto,
                429,
                "gateway_rate_limit",
                "Gateway rate limit exceeded. Retry later.",
            );
            if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            return Err(resp);
        }
    }

    let now_ms = current_time_ms();
    let mut verdict = check_api_key_quota(&api_key, now_ms);
    if verdict != QuotaCheckVerdict::Allowed
        && let Some(work) = paid_work
        && match work {
            PaidWork::Call(call_id) => matches!(
                dp.failover
                    .codex_realtime_registry()
                    .lookup_checked(call_id, &api_key.id)
                    .await,
                CodexRealtimeLookupResult::Owned(_)
            ),
            PaidWork::Unread => true,
        }
    {
        verdict = paid_work_verdict(&api_key, verdict, now_ms);
    }
    if let Some(resp) = quota_refusal(proto, verdict, now_ms) {
        return Err(resp);
    }

    if let Some(request_id) = ingress {
        tracing::debug!(target: "gateway_dispatch::rpm_start", %request_id);
    }
    let rpm_limit = api_key.effective_rpm();
    let mut rpm_reservation = None;
    let mut ingress_permit = None;
    if rpm_limit > 0 {
        let rpm_check = if consume_rpm {
            if let Some((handover, deadline, timeout_msg)) = bound {
                if tokio::time::Instant::now() >= deadline {
                    return Err(localized_error_response(
                        proto,
                        504,
                        "gateway_timeout",
                        timeout_msg,
                    ));
                }
                let auth_store = Arc::clone(&dp.auth_store);
                let key_id = api_key.id.clone();
                let ordinary = ingress.map(|id| {
                    // A lost Redis reply can leave the original permit in use. Apply the
                    // watermark before issuing it, keeping the authenticated record intact.
                    let mut key = api_key.clone();
                    key.max_concurrency = effective_key_concurrency(
                        &dp.fleet_store.routing().raw,
                        &dp.engine,
                        &api_key,
                        proto,
                    );
                    (key, id.to_owned())
                });
                let submitted = Instant::now();
                // Drive Redis in the ingress task. Only cancellation needs a
                // separate drain task, so success has no spawn/join queue.
                let rpm_task = std::panic::AssertUnwindSafe(async move {
                    let result = if let Some((key, request_id)) = ordinary {
                        tracing::debug!(target:"gateway_dispatch::admission_task", %request_id,
                            spawn_us=submitted.elapsed().as_micros() as u64);
                        auth_store.admit_ingress(&key, now_ms, &request_id).await
                    } else {
                        auth_store
                            .check_and_incr_rpm(key_id.as_str(), rpm_limit, now_ms)
                            .await
                            .map(|rpm| (rpm, None))
                    };
                    (result, Instant::now())
                })
                .catch_unwind()
                .boxed();
                let mut rpm_guard = PendingRpmChargeGuard {
                    runtime: tokio::runtime::Handle::current(),
                    handover: Arc::clone(handover),
                    auth_store: Arc::clone(&dp.auth_store),
                    key_id: api_key.id.clone(),
                    task: Some(rpm_task),
                };
                match tokio::time::timeout_at(
                    deadline,
                    rpm_guard.task.as_mut().expect("rpm_task set"),
                )
                .await
                {
                    Ok(Ok((res, finished))) => {
                        rpm_guard.disarm();
                        if let Some(request_id) = ingress {
                            tracing::debug!(target:"gateway_dispatch::admission_join", %request_id,
                                join_us=finished.elapsed().as_micros() as u64);
                        }
                        res.map(|(rpm, permit)| {
                            ingress_permit = permit;
                            rpm
                        })
                    }
                    Ok(Err(_)) => {
                        rpm_guard.disarm();
                        warn!("AuthStore RPM check panicked");
                        return Err(localized_error_response(
                            proto,
                            503,
                            "rate_limiter_unavailable",
                            "Rate limiter unavailable",
                        ));
                    }
                    Err(_) => {
                        drop(rpm_guard);
                        return Err(localized_error_response(
                            proto,
                            504,
                            "gateway_timeout",
                            timeout_msg,
                        ));
                    }
                }
            } else {
                dp.auth_store
                    .check_and_incr_rpm(api_key.id.as_str(), rpm_limit, now_ms)
                    .await
            }
        } else if let Some((_, deadline, timeout_msg)) = bound {
            if tokio::time::Instant::now() >= deadline {
                return Err(localized_error_response(
                    proto,
                    504,
                    "gateway_timeout",
                    timeout_msg,
                ));
            }
            match tokio::time::timeout_at(
                deadline,
                dp.auth_store
                    .check_rpm_peek(api_key.id.as_str(), rpm_limit, now_ms),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => {
                    return Err(localized_error_response(
                        proto,
                        504,
                        "gateway_timeout",
                        timeout_msg,
                    ));
                }
            }
        } else {
            dp.auth_store
                .check_rpm_peek(api_key.id.as_str(), rpm_limit, now_ms)
                .await
        };
        match rpm_check {
            Ok(res) if res.allowed => {
                if consume_rpm {
                    rpm_reservation = res.reservation_for_rollback();
                }
            }
            Ok(res) => {
                let retry_after = res.retry_after_sec.max(1);
                let mut resp = localized_error_response(
                    proto,
                    429,
                    "api_key_rate_limit",
                    format!("API key rate limit exceeded ({}/min)", res.limit),
                );
                if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
                    resp.headers_mut().insert(header::RETRY_AFTER, val);
                }
                return Err(resp);
            }
            Err(e) => {
                // Unconfirmed admission already did its bounded slot wait.
                if let Some(resp) = concurrency_refusal(proto, &e) {
                    return Err(resp);
                }
                warn!(error = %e, "AuthStore RPM check error");
                return Err(localized_error_response(
                    proto,
                    503,
                    "rate_limiter_unavailable",
                    "Rate limiter unavailable",
                ));
            }
        }
    }

    Ok((api_key, rpm_reservation, ingress_permit))
}

/// The 429 for a full key or user scope. Any other store error is not a refusal.
fn concurrency_refusal(proto: WireProtocol, err: &StoreError) -> Option<Response> {
    let (code, message) = match err {
        StoreError::ConcurrencyLimitExceeded { max, .. } => (
            "concurrency_limit_exceeded",
            format!("API key max concurrency ({max}) exceeded"),
        ),
        StoreError::UserConcurrencyLimitExceeded { max, .. } => (
            "user_concurrency_limit",
            format!("User max concurrency ({max}) exceeded"),
        ),
        _ => return None,
    };
    let mut resp = localized_error_response(proto, 429, code, message);
    resp.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    Some(resp)
}

/// `concurrency.small_pool_key_cap` (off by default) shrinks a key's concurrency while its bound
/// Claude pools are short of usable accounts.
fn effective_key_concurrency(
    routing: &serde_json::Value,
    engine: &scheduler_core::SchedulerEngine,
    api_key: &ApiKeyAuthRecord,
    proto: WireProtocol,
) -> Option<u32> {
    let base_max: u32 = api_key.max_concurrency.unwrap_or(0);
    let enabled =
        routing.pointer("/concurrency/small_pool_key_cap") == Some(&serde_json::Value::Bool(true));
    let effective_max: u32 = if enabled && proto == WireProtocol::Anthropic {
        let mut pool_ids: Vec<String> = api_key
            .allowed_pool_ids
            .iter()
            .map(|p| p.to_string())
            .collect();
        if let Some(def_pid) = api_key.default_bound_pool_id() {
            let def_s = def_pid.to_string();
            if !def_s.is_empty() && !pool_ids.iter().any(|p| p == &def_s) {
                pool_ids.push(def_s);
            }
        }
        engine
            .dynamic_key_concurrency_cap(
                &pool_ids,
                i64::from(base_max),
                None,
                None,
                current_time_ms(),
            )
            .map(|c| c.clamp(1, u32::MAX as i64) as u32)
            .unwrap_or(base_max)
    } else {
        base_max
    };
    if effective_max != base_max {
        warn!(
            api_key_id = %api_key.id,
            base_max,
            effective_max,
            "dynamic watermark concurrency cap applied"
        );
        return Some(effective_max);
    }
    api_key.max_concurrency
}

pub(crate) async fn acquire_key_and_user_conc_or_429(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    proto: WireProtocol,
) -> Result<ConcurrencyPermit, Response> {
    let effective_max =
        effective_key_concurrency(&dp.fleet_store.routing().raw, &dp.engine, api_key, proto)
            .unwrap_or(0);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(3_000);
    loop {
        match dp
            .auth_store
            .acquire_key_and_user_concurrency(
                api_key.id.as_str(),
                effective_max,
                api_key.owner_id.as_deref(),
                api_key.effective_owner_max_concurrency(),
            )
            .await
        {
            Ok(permit) => return Ok(permit),
            Err(
                StoreError::ConcurrencyLimitExceeded { .. }
                | StoreError::UserConcurrencyLimitExceeded { .. },
            ) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Err(e) => {
                if let Some(resp) = concurrency_refusal(proto, &e) {
                    return Err(resp);
                }
                warn!(error = %e, "AuthStore concurrency check error");
                return Err(localized_error_response(
                    proto,
                    503,
                    "concurrency_limiter_unavailable",
                    "Concurrency limiter unavailable",
                ));
            }
        }
    }
}

pub(crate) fn is_model_allowed_by_key(allowed_models: &[CompactString], requested: &str) -> bool {
    if allowed_models.is_empty() || requested.trim().is_empty() {
        return true;
    }
    let req_lower = requested.trim().to_ascii_lowercase();
    allowed_models.iter().any(|pattern| {
        let pat = pattern.trim().to_ascii_lowercase();
        if pat == "*" || pat == req_lower {
            true
        } else if let Some(prefix) = pat.strip_suffix('*') {
            req_lower.starts_with(prefix)
        } else {
            false
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_pool_key_cap_needs_the_switch_and_a_bound_pool() {
        let engine = scheduler_core::SchedulerEngine::new(scheduler_core::EngineOptions::default());
        let snapshot = serde_json::from_value(serde_json::json!({
            "config_version": 1,
            "nodes": [{
                "node_key": "claude_vm:vm1", "node_type": "claude_vm", "node_id": "vm1",
                "provider": "anthropic", "enabled": true, "weight_tier": 5, "sub_weight": 10,
                "capacity": { "max_concurrency": 4 }
            }],
            "pools": [{
                "id": "small",
                "members": [{
                    "node_key": "claude_vm:vm1", "node_type": "claude_vm", "node_id": "vm1",
                    "enabled": true, "member_order": 1
                }]
            }]
        }))
        .unwrap();
        engine.bootstrap(scheduler_proto::BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-key-cap"),
            role: scheduler_proto::Role::Leader,
            config_version: Some(1),
            config_snapshot: snapshot,
            ..Default::default()
        });
        let key = |pools: &[&str]| ApiKeyAuthRecord {
            max_concurrency: Some(128),
            allowed_pool_ids: pools.iter().map(|p| CompactString::from(*p)).collect(),
            ..Default::default()
        };
        let cap = |routing: serde_json::Value, key: &ApiKeyAuthRecord| {
            effective_key_concurrency(&routing, &engine, key, WireProtocol::Anthropic).unwrap()
        };
        let on = serde_json::json!({ "concurrency": { "small_pool_key_cap": true } });
        let off = serde_json::json!({ "concurrency": { "small_pool_key_cap": false } });

        assert_eq!(cap(serde_json::json!({}), &key(&["small"])), 128);
        assert_eq!(cap(off, &key(&["small"])), 128);
        assert!(cap(on.clone(), &key(&["small"])) < 128);
        assert_eq!(cap(on, &key(&[])), 128, "a key bound to no pool");
    }

    #[test]
    fn only_a_full_scope_is_a_concurrency_refusal() {
        let key = StoreError::ConcurrencyLimitExceeded {
            key_id: "a".into(),
            max: 1,
        };
        let user = StoreError::UserConcurrencyLimitExceeded {
            user_id: "u".into(),
            max: 1,
        };
        for full in [key, user] {
            let resp = concurrency_refusal(WireProtocol::OpenAiChat, &full).unwrap();
            assert_eq!(resp.status().as_u16(), 429);
            assert_eq!(resp.headers()[header::RETRY_AFTER], "1");
        }
        let outage = StoreError::Redis("down".into());
        assert!(concurrency_refusal(WireProtocol::OpenAiChat, &outage).is_none());
    }
}
