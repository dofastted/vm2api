use crate::codex_uds::CodexBodyStream;
use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use bytes::Bytes;
use gateway_store::{GatewayCache, TurnLeaseClaim, TurnLeaseOp};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep_until, timeout, timeout_at};
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(90);
pub(crate) const CANCEL_LIMIT: Duration = Duration::from_secs(2);
const QUARANTINE_MARK_TIMEOUT: Duration = Duration::from_millis(500);

pub(crate) fn ceil_secs_at_least_one(d: Duration) -> u64 {
    let secs = d.as_secs();
    let rounded = if d.subsec_nanos() > 0 {
        secs.saturating_add(1)
    } else {
        secs
    };
    rounded.max(1)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct TurnAbortOutcome {
    /// True when the worker explicitly confirmed cancellation (`HTTP 200 {"cancelled": true}`)
    /// or no submission was armed.
    pub confirmed: bool,
    /// True when the cancellation RPC timed out at `CANCEL_LIMIT`.
    pub timed_out: bool,
    /// True when one or more shared session/turn lease keys remain held until TTL expiry.
    pub lease_retained: bool,
    /// Remaining lease quarantine duration when `lease_retained` is true.
    pub remaining_ttl: Option<Duration>,
}

impl TurnAbortOutcome {
    /// True when failover / same-account retry MUST stop on this hop:
    /// - Cancellation was not confirmed (`!confirmed`): upstream may still be executing the
    ///   submitted turn, so switching accounts or retrying risks duplicate inference/billing
    ///   even when no session lease is retained (stateless requests or expired/lost lease).
    /// - Or a shared session lease remains retained (`lease_retained`, including
    ///   `release_unconfirmed`), so a next hop on the same session would collide with the lock.
    pub(crate) fn must_stop_failover(&self) -> bool {
        !self.confirmed || self.lease_retained
    }

    pub(crate) fn retry_after_sec(&self) -> Option<u64> {
        self.lease_retained
            .then(|| self.remaining_ttl.map(ceil_secs_at_least_one).unwrap_or(1))
    }

    pub(crate) fn lock_reason(&self) -> Option<&'static str> {
        if !self.lease_retained {
            None
        } else if self.confirmed {
            Some("release_unconfirmed")
        } else {
            Some("unconfirmed_cancel_quarantine")
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct TurnSessionBusyInfo {
    /// True when at least one conflicting session lock key is in unconfirmed-cancel quarantine
    /// rather than held by an active in-flight turn.
    pub quarantined: bool,
    /// Remaining quarantine duration when `quarantined` is true.
    pub remaining_ttl: Option<Duration>,
}

impl TurnSessionBusyInfo {
    pub(crate) fn retry_after_sec(&self) -> u64 {
        if self.quarantined {
            self.remaining_ttl.map(ceil_secs_at_least_one).unwrap_or(1)
        } else {
            1
        }
    }

    pub(crate) fn lock_reason(&self) -> &'static str {
        if self.quarantined {
            "unconfirmed_cancel_quarantine"
        } else {
            "session_turn_active"
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum LocalLeaseState {
    Active,
    Quarantined { expires_at: Instant },
}

pub(crate) fn blocked(code: &'static str) -> GatewayError {
    GatewayError::Blocked {
        http_status: 503,
        code: code.into(),
        message: "Gemini turn unavailable".to_owned(),
    }
}

pub(crate) fn digest(resource: &str) -> String {
    hex::encode(Sha256::digest(resource.as_bytes()))
}

#[derive(Default)]
pub(crate) struct TurnPool {
    pub cache: Option<Arc<GatewayCache>>,
    local: Arc<Mutex<HashMap<String, LocalLeaseState>>>,
    #[cfg(test)]
    ttl_override: Arc<Mutex<Option<Duration>>>,
    #[cfg(test)]
    force_local_lease_loss_after: Arc<Mutex<Option<Duration>>>,
}

enum Lease {
    None,
    Local(Arc<Mutex<HashMap<String, LocalLeaseState>>>),
    Shared(Arc<GatewayCache>, String),
}

impl Lease {
    async fn keep_alive(
        &self,
        keys: &[String],
        ttl: Duration,
        mut since: Instant,
        last_renewed_at: &Mutex<Instant>,
        #[cfg(test)] force_local_loss_after: Option<Duration>,
    ) {
        #[cfg(test)]
        if let (Self::Local(active), Some(loss_after)) = (self, force_local_loss_after)
            && !keys.is_empty()
        {
            tokio::time::sleep(loss_after).await;
            let mut active = active.lock();
            for key in keys {
                active.remove(key);
            }
            return;
        }
        let Self::Shared(cache, owner) = self else {
            return std::future::pending().await;
        };
        loop {
            sleep_until(since + ttl / 3).await;
            let deadline = since + ttl * 4 / 5;
            since = Instant::now();
            if since >= deadline {
                return;
            }
            let renew = cache.gemini_turn_lease(TurnLeaseOp::Renew, keys, owner, ttl);
            if !matches!(timeout_at(deadline, renew).await, Ok(Some(true)))
                || since.elapsed() >= ttl / 2
                || Instant::now() >= deadline
            {
                return;
            }
            *last_renewed_at.lock() = since;
        }
    }

    async fn release_confirmed(&self, keys: &[String], ttl: Duration) -> bool {
        if keys.is_empty() {
            return true;
        }
        match self {
            Self::Local(active) => {
                let mut active = active.lock();
                for key in keys {
                    if matches!(active.get(key), Some(LocalLeaseState::Active)) {
                        active.remove(key);
                    }
                }
                true
            }
            Self::Shared(cache, owner) => {
                if cache
                    .gemini_turn_lease(TurnLeaseOp::Release, keys, owner, ttl)
                    .await
                    == Some(true)
                {
                    true
                } else {
                    tracing::warn!("Gemini turn release unconfirmed; waiting for expiry");
                    false
                }
            }
            Self::None => true,
        }
    }

    /// Mark an unconfirmed cancellation's lease keys as quarantined before unblocking the
    /// caller. Returns `(lease_retained, remaining_ttl, local_expiry_deadline)`.
    async fn begin_quarantine(
        &self,
        keys: &[String],
        ttl: Duration,
        last_renewed_at: Instant,
    ) -> (bool, Option<Duration>, Option<Instant>) {
        if keys.is_empty() {
            return (false, None, None);
        }
        match self {
            Self::None => (false, None, None),
            Self::Local(active) => {
                let expires_at = Instant::now() + ttl;
                let mut any_retained = false;
                {
                    let mut active = active.lock();
                    for key in keys {
                        if matches!(active.get(key), Some(LocalLeaseState::Active)) {
                            active.insert(key.clone(), LocalLeaseState::Quarantined { expires_at });
                            any_retained = true;
                        }
                    }
                }
                if any_retained {
                    (true, Some(ttl), Some(expires_at))
                } else {
                    (false, None, None)
                }
            }
            Self::Shared(cache, owner) => {
                let mark = cache.gemini_turn_quarantine_lease(keys, owner);
                match timeout(QUARANTINE_MARK_TIMEOUT, mark).await {
                    Ok(Some(0)) => (false, None, None),
                    Ok(Some(ms)) => (true, Some(Duration::from_millis(ms)), None),
                    _ => {
                        let remaining = ttl.saturating_sub(last_renewed_at.elapsed());
                        if remaining.is_zero() {
                            (false, None, None)
                        } else {
                            (true, Some(remaining), None)
                        }
                    }
                }
            }
        }
    }

    async fn finish_local_quarantine(&self, keys: &[String], expires_at: Option<Instant>) {
        let (Self::Local(active), Some(deadline)) = (self, expires_at) else {
            return;
        };
        sleep_until(deadline).await;
        let mut active = active.lock();
        for key in keys {
            if matches!(
                active.get(key),
                Some(LocalLeaseState::Quarantined { expires_at }) if *expires_at == deadline
            ) {
                active.remove(key);
            }
        }
    }
}

type Cancel = Pin<Box<dyn Future<Output = bool> + Send>>;

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum SubmissionPhase {
    #[default]
    Open,
    Cancelling,
    Done,
}

#[derive(Default)]
struct Submission {
    cancel: Option<Cancel>,
    armed: bool,
    phase: SubmissionPhase,
    deferred_drops: Vec<Box<dyn Send>>,
}

#[derive(Clone, Default)]
pub(crate) struct TurnTarget(Arc<Mutex<Submission>>);

impl TurnTarget {
    pub fn arm(
        &self,
        cancel: impl Future<Output = bool> + Send + 'static,
    ) -> Result<(), GatewayError> {
        let previous = {
            let mut state = self.0.lock();
            if state.phase != SubmissionPhase::Open {
                return Err(blocked("gemini_turn_state_unavailable"));
            }
            state.armed = true;
            state.cancel.replace(Box::pin(cancel))
        };
        drop(previous);
        Ok(())
    }

    pub fn submitted(&self) -> bool {
        self.0.lock().armed
    }

    pub fn rejected(&self) {
        let dropped = {
            let mut state = self.0.lock();
            state.armed = false;
            (
                state.cancel.take(),
                std::mem::take(&mut state.deferred_drops),
            )
        };
        drop(dropped);
    }

    /// Keep an in-flight transport handle (e.g. UDS `/messages` request future or response body)
    /// alive until the supervisor finishes or times out its `/cancel` request, preventing EOF
    /// from racing ahead of explicit cancellation and causing `{"cancelled": false}` quarantines.
    pub fn defer_drop_until_cancelled<T: Send + 'static>(&self, resource: T) {
        let boxed: Box<dyn Send> = Box::new(resource);
        let rejected = {
            let mut state = self.0.lock();
            if state.phase == SubmissionPhase::Done {
                Some(boxed)
            } else {
                state.deferred_drops.push(boxed);
                None
            }
        };
        drop(rejected);
    }
}

pub(crate) struct TurnGuard {
    pub target: TurnTarget,
    pub lost: oneshot::Receiver<()>,
    finish: oneshot::Sender<()>,
    session_released: oneshot::Receiver<TurnAbortOutcome>,
    task: tokio::task::JoinHandle<()>,
}

impl TurnGuard {
    pub async fn complete(self) {
        let _ = self.finish.send(());
        if self.task.await.is_err() {
            tracing::warn!("Gemini turn supervisor exited unexpectedly");
        }
    }

    /// Abort this attempt and wait for cancellation to finish. When cancellation is confirmed,
    /// the supervisor releases the lease before unblocking failover so the next hop cannot race
    /// ahead of the unlock; when unconfirmed, the supervisor marks the lease quarantined and
    /// returns `TurnAbortOutcome { lease_retained: true, .. }` so failover can skip a doomed
    /// colliding hop while the lease remains held until TTL expiry to block replay.
    pub async fn abort_for_failover(self) -> TurnAbortOutcome {
        drop(self.finish);
        self.session_released.await.unwrap_or_default()
    }
}

fn dedup_keys(keys: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::with_capacity(keys.len());
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        if seen.insert(key.clone()) {
            out.push(key);
        }
    }
    out
}

impl TurnPool {
    #[cfg(test)]
    pub(crate) fn set_ttl_for_test(&self, ttl: Duration) {
        *self.ttl_override.lock() = Some(ttl);
    }

    #[cfg(test)]
    pub(crate) fn set_local_lease_loss_after_for_test(&self, after: Option<Duration>) {
        *self.force_local_lease_loss_after.lock() = after;
    }

    fn effective_ttl(&self) -> Duration {
        #[cfg(test)]
        if let Some(ttl) = *self.ttl_override.lock() {
            return ttl;
        }
        TTL
    }

    #[cfg(test)]
    pub async fn claim(&self, keys: Vec<String>) -> Result<TurnGuard, GatewayError> {
        self.claim_with_ttl_and_info(keys, None, self.effective_ttl(), None)
            .await
    }

    #[cfg(test)]
    pub async fn claim_scoped(
        &self,
        account_keys: Vec<String>,
        session_key: Option<String>,
    ) -> Result<TurnGuard, GatewayError> {
        self.claim_with_ttl_and_info(account_keys, session_key, self.effective_ttl(), None)
            .await
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn claim_session_keys(
        &self,
        session_keys: Vec<String>,
    ) -> Result<TurnGuard, GatewayError> {
        self.claim_session_keys_with_info(session_keys, None).await
    }

    pub async fn claim_session_keys_with_info(
        &self,
        session_keys: Vec<String>,
        busy_info: Option<&mut Option<TurnSessionBusyInfo>>,
    ) -> Result<TurnGuard, GatewayError> {
        self.claim_with_ttl_and_info(session_keys, None, self.effective_ttl(), busy_info)
            .await
    }

    #[cfg(test)]
    async fn claim_with_ttl(
        &self,
        account_keys: Vec<String>,
        session_key: Option<String>,
        ttl: Duration,
    ) -> Result<TurnGuard, GatewayError> {
        self.claim_with_ttl_and_info(account_keys, session_key, ttl, None)
            .await
    }

    async fn claim_with_ttl_and_info(
        &self,
        account_keys: Vec<String>,
        session_key: Option<String>,
        ttl: Duration,
        mut busy_info: Option<&mut Option<TurnSessionBusyInfo>>,
    ) -> Result<TurnGuard, GatewayError> {
        if let Some(info) = busy_info.as_deref_mut() {
            *info = None;
        }
        let account_keys = dedup_keys(account_keys);
        let session_key = session_key.filter(|sk| !account_keys.contains(sk));
        let mut all_keys = account_keys.clone();
        if let Some(ref sk) = session_key {
            all_keys.push(sk.clone());
        }
        let since = Instant::now();
        let lease = if all_keys.is_empty() {
            Lease::None
        } else if let Some(cache) = self
            .cache
            .as_ref()
            .filter(|cache| cache.is_state_redis_configured())
        {
            let owner = Uuid::new_v4().to_string();
            match cache.gemini_turn_claim_lease(&all_keys, &owner, ttl).await {
                Some(TurnLeaseClaim::Busy {
                    quarantined,
                    remaining_ms,
                }) => {
                    if let Some(info) = busy_info {
                        *info = Some(TurnSessionBusyInfo {
                            quarantined,
                            remaining_ttl: remaining_ms.map(Duration::from_millis),
                        });
                    }
                    return Err(blocked("gemini_operation_busy"));
                }
                Some(TurnLeaseClaim::Acquired) if since.elapsed() < ttl / 2 => {
                    Lease::Shared(Arc::clone(cache), owner)
                }
                _ => return Err(blocked("gemini_turn_state_unavailable")),
            }
        } else {
            let now = Instant::now();
            let mut active = self.local.lock();
            active.retain(|_, state| {
                !matches!(state, LocalLeaseState::Quarantined { expires_at } if *expires_at <= now)
            });
            let mut conflict = false;
            let mut quarantined = false;
            let mut max_remaining: Option<Duration> = None;
            for key in &all_keys {
                if let Some(state) = active.get(key) {
                    conflict = true;
                    if let LocalLeaseState::Quarantined { expires_at } = state {
                        quarantined = true;
                        let rem = expires_at.saturating_duration_since(now);
                        max_remaining = Some(max_remaining.map_or(rem, |prev| prev.max(rem)));
                    }
                }
            }
            if conflict {
                if let Some(info) = busy_info {
                    *info = Some(TurnSessionBusyInfo {
                        quarantined,
                        remaining_ttl: max_remaining.filter(|d| !d.is_zero()),
                    });
                }
                return Err(blocked("gemini_operation_busy"));
            }
            for key in &all_keys {
                active.insert(key.clone(), LocalLeaseState::Active);
            }
            Lease::Local(Arc::clone(&self.local))
        };
        let (finish, finished) = oneshot::channel();
        let (notify, lost) = oneshot::channel();
        let (session_done_tx, session_released) = oneshot::channel();
        let target = TurnTarget::default();
        let submission = target.clone();
        #[cfg(test)]
        let force_local_loss_after = *self.force_local_lease_loss_after.lock();
        let task = tokio::spawn(async move {
            let last_renewed_at = Mutex::new(since);
            let complete = tokio::select! {
                biased;
                result = finished => result.is_ok(),
                () = lease.keep_alive(
                    &all_keys,
                    ttl,
                    since,
                    &last_renewed_at,
                    #[cfg(test)]
                    force_local_loss_after,
                ) => {
                    let _ = notify.send(());
                    false
                }
            };
            if complete {
                let dropped = {
                    let mut state = submission.0.lock();
                    state.phase = SubmissionPhase::Done;
                    (
                        state.cancel.take(),
                        std::mem::take(&mut state.deferred_drops),
                    )
                };
                drop(dropped);
                lease.release_confirmed(&all_keys, ttl).await;
                let _ = session_done_tx.send(TurnAbortOutcome {
                    confirmed: true,
                    timed_out: false,
                    lease_retained: false,
                    remaining_ttl: None,
                });
                return;
            }
            let cancel = {
                let mut state = submission.0.lock();
                state.phase = SubmissionPhase::Cancelling;
                state.cancel.take()
            };
            let (confirmed, timed_out) = match cancel {
                Some(cancel) => match timeout(CANCEL_LIMIT, cancel).await {
                    Ok(true) => (true, false),
                    Ok(false) => (false, false),
                    Err(_) => (false, true),
                },
                None => (true, false),
            };
            // Drop deferred transport handles outside the lock right after cancellation
            // finishes or times out so sockets never linger across a TTL quarantine.
            let deferred = {
                let mut state = submission.0.lock();
                state.phase = SubmissionPhase::Done;
                std::mem::take(&mut state.deferred_drops)
            };
            drop(deferred);
            if !confirmed {
                tracing::warn!(
                    timed_out,
                    "Gemini cancellation unconfirmed; waiting for turn expiry"
                );
            }
            if confirmed {
                // Release before notifying failover so the next hop cannot race ahead of
                // Redis `DEL` / local unlock and hit a spurious `gemini_operation_busy`.
                let released = lease.release_confirmed(&all_keys, ttl).await;
                let (lease_retained, remaining_ttl) = if released {
                    (false, None)
                } else {
                    let remaining = ttl.saturating_sub(last_renewed_at.lock().elapsed());
                    if remaining.is_zero() {
                        (false, None)
                    } else {
                        (true, Some(remaining))
                    }
                };
                let _ = session_done_tx.send(TurnAbortOutcome {
                    confirmed: true,
                    timed_out: false,
                    lease_retained,
                    remaining_ttl,
                });
            } else {
                let renewed = *last_renewed_at.lock();
                let (lease_retained, remaining_ttl, local_deadline) =
                    lease.begin_quarantine(&all_keys, ttl, renewed).await;
                // Unblock caller immediately after marking quarantine (critical when
                // `Lease::Local` sleeps for the full TTL) while keeping the unconfirmed
                // lease held until expiry.
                let _ = session_done_tx.send(TurnAbortOutcome {
                    confirmed: false,
                    timed_out,
                    lease_retained,
                    remaining_ttl,
                });
                lease
                    .finish_local_quarantine(&all_keys, local_deadline)
                    .await;
            }
        });
        Ok(TurnGuard {
            target,
            lost,
            finish,
            session_released,
            task,
        })
    }
}

pub struct GeminiBody {
    inner: Option<CodexBodyStream>,
    pub(crate) turn: Option<TurnGuard>,
    received: bool,
    finished: bool,
}

impl GeminiBody {
    pub(crate) fn new(inner: CodexBodyStream, turn: Option<TurnGuard>) -> Self {
        Self {
            inner: Some(inner),
            turn,
            received: false,
            finished: false,
        }
    }

    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, UpstreamStreamError>> {
        if self.finished {
            return None;
        }
        let inner = self.inner.as_mut()?;
        let Some(turn) = self.turn.as_mut() else {
            return inner.next_chunk().await;
        };
        let result = tokio::select! {
            biased;
            _ = &mut turn.lost => Some(Err(UpstreamStreamError::new(
                UpstreamTransportKind::StreamReset, "Gemini turn ownership lost",
            ))),
            chunk = inner.next_chunk() => chunk,
        };
        match &result {
            Some(Ok(_)) => self.received = true,
            Some(Err(_)) => self.finished = true,
            None if self.received => self.complete().await,
            None => {
                self.finished = true;
                return Some(Err(UpstreamStreamError::new(
                    UpstreamTransportKind::InvalidResponse,
                    "Gemini turn closed without a response",
                )));
            }
        }
        result
    }

    pub(crate) async fn complete(&mut self) {
        self.finished = true;
        if let Some(turn) = self.turn.take() {
            turn.complete().await;
        }
    }

    pub(crate) async fn abort_for_failover(&mut self) -> Option<TurnAbortOutcome> {
        self.finished = true;
        if let Some(turn) = self.turn.take() {
            if let Some(inner) = self.inner.take()
                && turn.target.submitted()
            {
                turn.target.defer_drop_until_cancelled(inner);
            }
            Some(turn.abort_for_failover().await)
        } else {
            self.inner.take();
            None
        }
    }

    pub async fn collect_bounded(
        &mut self,
        max_bytes: usize,
    ) -> Result<Bytes, UpstreamStreamError> {
        let mut output = Vec::new();
        while let Some(result) = self.next_chunk().await {
            let chunk = result?;
            if chunk.len() > max_bytes.saturating_sub(output.len()) {
                return Err(UpstreamStreamError::new(
                    UpstreamTransportKind::InvalidResponse,
                    "Gemini response exceeds size limit",
                ));
            }
            output.extend_from_slice(&chunk);
        }
        Ok(Bytes::from(output))
    }
}

impl Drop for GeminiBody {
    fn drop(&mut self) {
        if let Some(turn) = self.turn.take() {
            if let Some(inner) = self.inner.take()
                && turn.target.submitted()
            {
                turn.target.defer_drop_until_cancelled(inner);
            }
            drop(turn);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_store::GatewayCacheConfig;

    fn keys(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| digest(name)).collect()
    }

    #[tokio::test]
    async fn empty_success_requires_cancellation_instead_of_releasing_on_eof() {
        let pool = TurnPool::default();
        let guard = pool.claim(keys(&["env:empty"])).await.unwrap();
        let (cancel, cancelled) = oneshot::channel();
        guard
            .target
            .arm(async move { cancel.send(()).is_ok() })
            .unwrap();
        let mut body = GeminiBody::new(CodexBodyStream::Buffered(None), Some(guard));
        assert!(matches!(body.next_chunk().await, Some(Err(_))));
        assert!(body.next_chunk().await.is_none());
        assert!(pool.claim(keys(&["env:empty"])).await.is_err());
        drop(body);
        timeout(CANCEL_LIMIT, cancelled).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn local_turn_blocks_each_resource_without_partial_claims() {
        let pool = TurnPool::default();
        let resources = [
            "env:one",
            "proxy:test",
            "ip:192.0.2.2",
            "principal:test",
            "cs_one",
        ];
        let first = pool.claim(keys(&resources)).await.unwrap();
        for shared in resources {
            assert!(matches!(pool.claim(keys(&["env:free", shared])).await,
                Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"));
        }
        let second = pool.claim(keys(&["env:free"])).await.unwrap();
        first.complete().await;
        assert!(pool.claim(keys(&["env:free"])).await.is_err());
        second.complete().await;
        assert!(pool.local.lock().is_empty());
    }

    #[tokio::test]
    async fn cancellation_must_be_confirmed_before_reuse() {
        let pool = TurnPool::default();
        let resources = keys(&["env:one"]);
        let guard = pool.claim(resources.clone()).await.unwrap();
        let (reply, reply_rx) = oneshot::channel();
        guard
            .target
            .arm(async move { reply_rx.await.unwrap() })
            .unwrap();
        drop(guard.finish);
        assert!(pool.claim(resources.clone()).await.is_err());
        reply.send(true).unwrap();
        guard.task.await.unwrap();
        let ttl = Duration::from_millis(120);
        let guard = pool
            .claim_with_ttl(resources.clone(), None, ttl)
            .await
            .unwrap();
        guard.target.arm(async { false }).unwrap();
        let started = Instant::now();
        drop(guard.finish);
        tokio::task::yield_now().await;
        assert!(pool.claim(resources.clone()).await.is_err());
        guard.task.await.unwrap();
        assert!(started.elapsed() >= ttl);
        pool.claim(resources).await.unwrap().complete().await;
    }

    #[tokio::test]
    async fn cancelled_turn_times_out_and_quarantines() {
        let pool = TurnPool::default();
        let resources = keys(&["env:one"]);
        let ttl = Duration::from_millis(100);
        let guard = pool
            .claim_with_ttl(resources.clone(), None, ttl)
            .await
            .unwrap();
        guard.target.arm(std::future::pending()).unwrap();
        let started = Instant::now();
        drop(guard.finish);
        timeout(CANCEL_LIMIT + Duration::from_secs(2), guard.task)
            .await
            .unwrap()
            .unwrap();
        assert!(started.elapsed() >= CANCEL_LIMIT + ttl);
        pool.claim(resources).await.unwrap().complete().await;
    }

    #[tokio::test]
    async fn configured_but_unavailable_redis_never_uses_local_admission() {
        let pool = TurnPool {
            cache: Some(Arc::new(GatewayCache::new(GatewayCacheConfig {
                redis_state_url: Some("redis://127.0.0.1:1".to_owned()),
                ..Default::default()
            }))),
            ..Default::default()
        };
        assert!(matches!(pool.claim(keys(&["env:one"])).await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_turn_state_unavailable"));
        assert!(pool.local.lock().is_empty());
    }

    #[tokio::test]
    async fn sessionless_claim_skips_redis_lease_even_when_state_redis_is_configured() {
        let pool = TurnPool {
            cache: Some(Arc::new(GatewayCache::new(GatewayCacheConfig {
                redis_state_url: Some("redis://127.0.0.1:1".to_owned()),
                ..Default::default()
            }))),
            ..Default::default()
        };
        let first = pool.claim_scoped(Vec::new(), None).await.unwrap();
        let second = pool.claim_scoped(Vec::new(), None).await.unwrap();
        first.target.arm(async { true }).unwrap();
        second.target.arm(async { true }).unwrap();
        first.complete().await;
        second.complete().await;

        assert!(matches!(
            pool.claim_scoped(Vec::new(), Some(digest("session:alpha"))).await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_turn_state_unavailable"
        ));
    }

    #[tokio::test]
    #[ignore = "requires isolated loopback VM2API_TEST_REDIS_STATE_URL"]
    async fn redis_owners_exclude_renew_and_fence_late_release() {
        let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
        assert!(url.starts_with("redis://127.0.0.1:"));
        let config = GatewayCacheConfig {
            key_prefix: format!("test:{}:", Uuid::new_v4()),
            redis_state_url: Some(url),
            ..Default::default()
        };
        let first = TurnPool {
            cache: Some(Arc::new(GatewayCache::connect(config.clone()).await)),
            ..Default::default()
        };
        let second = TurnPool {
            cache: Some(Arc::new(GatewayCache::connect(config).await)),
            ..Default::default()
        };
        let ttl = Duration::from_millis(900);
        let resources = keys(&["env:test", "cs_example"]);
        let guard = first
            .claim_with_ttl(resources.clone(), None, ttl)
            .await
            .unwrap();
        tokio::time::sleep(ttl + ttl / 3).await;
        assert!(
            matches!(second.claim(keys(&["env:free", "cs_example"])).await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy")
        );
        second
            .claim(keys(&["env:free"]))
            .await
            .unwrap()
            .complete()
            .await;
        guard.complete().await;
        let cache = second.cache.as_ref().unwrap();
        assert_eq!(
            cache
                .gemini_turn_lease(
                    TurnLeaseOp::Claim,
                    &resources,
                    "old",
                    Duration::from_millis(80)
                )
                .await,
            Some(true)
        );
        tokio::time::sleep(Duration::from_millis(125)).await;
        let current = second.claim(resources.clone()).await.unwrap();
        let stale = Lease::Shared(Arc::clone(cache), "old".to_owned());
        let stale_renewed = Mutex::new(Instant::now());
        timeout(
            ttl,
            stale.keep_alive(&resources, ttl, Instant::now(), &stale_renewed, None),
        )
        .await
        .unwrap();
        stale.release_confirmed(&resources, ttl).await;
        assert!(first.claim(resources.clone()).await.is_err());
        current.complete().await;
        first.claim(resources).await.unwrap().complete().await;

        // Verify #5501 Redis quarantine marking, exact PTTL reporting, and recovery after expiry.
        let q_ttl = Duration::from_millis(900);
        first.set_ttl_for_test(q_ttl);
        second.set_ttl_for_test(q_ttl);
        let q_keys = keys(&["cs_redis_quarantine"]);
        let q_guard = first.claim_session_keys(q_keys.clone()).await.unwrap();
        let mut active_busy = None;
        assert!(matches!(
            second
                .claim_session_keys_with_info(q_keys.clone(), Some(&mut active_busy))
                .await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));
        let active_busy = active_busy.expect("active Redis conflict must report busy info");
        assert!(!active_busy.quarantined);
        assert_eq!(active_busy.retry_after_sec(), 1);

        // Sleep ~250ms before unconfirmed cancel so remaining PTTL is noticeably less than full TTL.
        tokio::time::sleep(Duration::from_millis(250)).await;
        q_guard.target.arm(async { false }).unwrap();
        let abort_out = q_guard.abort_for_failover().await;
        assert!(!abort_out.confirmed);
        assert!(abort_out.lease_retained);
        let rem = abort_out
            .remaining_ttl
            .expect("Redis quarantine must report remaining PTTL");
        assert!(
            rem > Duration::from_millis(100) && rem <= q_ttl,
            "remaining PTTL must preserve existing TTL without extending: {rem:?}"
        );

        let mut quar_busy = None;
        assert!(matches!(
            second
                .claim_session_keys_with_info(q_keys.clone(), Some(&mut quar_busy))
                .await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));
        let quar_busy = quar_busy.expect("quarantined Redis conflict must report busy info");
        assert!(quar_busy.quarantined);
        assert!(quar_busy.remaining_ttl.is_some());
        assert_eq!(quar_busy.lock_reason(), "unconfirmed_cancel_quarantine");

        // After remaining TTL elapses, second instance claims cleanly.
        tokio::time::sleep(rem + Duration::from_millis(150)).await;
        second
            .claim_session_keys(q_keys)
            .await
            .unwrap()
            .complete()
            .await;
    }

    #[tokio::test]
    async fn abort_for_failover_retains_session_and_account_keys_until_ttl_when_cancel_is_unconfirmed()
     {
        let pool = TurnPool::default();
        let account_a = keys(&["env:slot-a", "proxy:p-a"]);
        let account_b = keys(&["env:slot-b", "proxy:p-b"]);
        let session = digest("cs_failover_session");
        let ttl = Duration::from_millis(200);

        let guard_a = pool
            .claim_with_ttl(account_a.clone(), Some(session.clone()), ttl)
            .await
            .unwrap();
        guard_a.target.arm(async { false }).unwrap();

        // While active on account A, neither account A nor the same session on account B can run.
        assert!(matches!(
            pool.claim_scoped(account_b.clone(), Some(session.clone())).await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));

        // An unconfirmed cancellation retains both the session and account lease until expiry.
        let aborted_at = Instant::now();
        guard_a.abort_for_failover().await;
        assert!(matches!(
            pool.claim_scoped(account_a.clone(), None).await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));
        assert!(matches!(
            pool.claim_scoped(account_b.clone(), Some(session.clone())).await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));

        // Account A remains quarantined until TTL elapses, then recovers.
        assert!(aborted_at.elapsed() < ttl);
        assert!(matches!(
            pool.claim_scoped(account_a.clone(), None).await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));
        tokio::time::sleep(ttl + Duration::from_millis(40)).await;
        pool.claim_scoped(account_a, Some(session))
            .await
            .unwrap()
            .complete()
            .await;
    }

    #[tokio::test]
    async fn session_only_claims_serialize_the_same_session_but_allow_other_sessions() {
        let pool = TurnPool::default();
        let first = pool
            .claim_scoped(Vec::new(), Some(digest("session-a")))
            .await
            .unwrap();
        let other_session = pool
            .claim_scoped(Vec::new(), Some(digest("session-b")))
            .await
            .unwrap();
        assert!(matches!(
            pool.claim_scoped(Vec::new(), Some(digest("session-a"))).await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));
        other_session.complete().await;
        first.complete().await;
    }

    #[tokio::test]
    async fn deferred_drop_stays_alive_until_cancel_finishes_and_releases_before_failover_returns()
    {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let pool = TurnPool::default();
        let key = digest("session:defer-order");
        let guard = pool.claim_session_keys(vec![key.clone()]).await.unwrap();

        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_in_cancel = Arc::clone(&dropped);
        let (cancel_started_tx, cancel_started_rx) = oneshot::channel();
        let (finish_cancel_tx, finish_cancel_rx) = oneshot::channel();

        guard
            .target
            .arm(async move {
                // Resource MUST still be alive when `/cancel` begins.
                assert!(
                    !dropped_in_cancel.load(Ordering::SeqCst),
                    "deferred transport resource dropped before cancel started"
                );
                let _ = cancel_started_tx.send(());
                let confirmed = finish_cancel_rx.await.unwrap();
                // Resource MUST still be alive right up until `/cancel` completes.
                assert!(
                    !dropped_in_cancel.load(Ordering::SeqCst),
                    "deferred transport resource dropped before cancel finished"
                );
                confirmed
            })
            .unwrap();

        guard
            .target
            .defer_drop_until_cancelled(DropFlag(Arc::clone(&dropped)));
        let abort_task = tokio::spawn(guard.abort_for_failover());
        cancel_started_rx.await.unwrap();
        assert!(
            !dropped.load(Ordering::SeqCst),
            "resource must stay alive while cancel is in flight"
        );
        finish_cancel_tx.send(true).unwrap();
        abort_task.await.unwrap();

        assert!(
            dropped.load(Ordering::SeqCst),
            "deferred resource must drop promptly after cancel finishes"
        );
        // Confirmed cancellation MUST have released the lease BEFORE `abort_for_failover`
        // returned, so an immediate failover re-claim succeeds without a spurious busy 503.
        pool.claim_session_keys(vec![key])
            .await
            .expect("confirmed cancel must release session lease before failover returns")
            .complete()
            .await;
    }

    #[tokio::test]
    async fn unconfirmed_cancel_drops_deferred_resource_before_quarantine_ttl() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let pool = TurnPool::default();
        let key = digest("session:unconfirmed-drop");
        let ttl = Duration::from_millis(250);
        let guard = pool
            .claim_with_ttl(Vec::new(), Some(key.clone()), ttl)
            .await
            .unwrap();
        let dropped = Arc::new(AtomicBool::new(false));
        guard.target.arm(async { false }).unwrap();
        guard
            .target
            .defer_drop_until_cancelled(DropFlag(Arc::clone(&dropped)));

        let started = Instant::now();
        guard.abort_for_failover().await;
        assert!(
            dropped.load(Ordering::SeqCst),
            "deferred handle must drop right after unconfirmed cancel instead of waiting for TTL"
        );
        assert!(
            started.elapsed() < ttl,
            "abort_for_failover must not block on the local quarantine TTL sleep"
        );
        assert!(matches!(
            pool.claim_session_keys(vec![key.clone()]).await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));
        tokio::time::sleep(ttl + Duration::from_millis(40)).await;
        pool.claim_session_keys(vec![key])
            .await
            .unwrap()
            .complete()
            .await;
    }

    #[tokio::test]
    async fn claim_session_keys_serializes_mixed_explicit_and_derived_continuation_keys() {
        let pool = TurnPool::default();
        let explicit_sid = digest("explicit:sess-1");
        let branch_a = digest("conv:cs_aaa");
        let branch_b = digest("conv:cs_bbb");

        // Derived Branch A and Branch B run concurrently.
        let guard_a = pool
            .claim_session_keys(vec![branch_a.clone()])
            .await
            .unwrap();
        let guard_b = pool
            .claim_session_keys(vec![branch_b.clone()])
            .await
            .unwrap();

        // Explicit request targeting Branch A locks `[explicit_sid, branch_a]` and MUST collide
        // with derived Branch A without leaking `explicit_sid`.
        assert!(matches!(
            pool.claim_session_keys(vec![explicit_sid.clone(), branch_a.clone()]).await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));
        // `explicit_sid` was NOT leaked by the rejected partial claim above.
        let explicit_only = pool
            .claim_session_keys(vec![explicit_sid.clone()])
            .await
            .unwrap();

        explicit_only.complete().await;
        guard_b.complete().await;
        guard_a.complete().await;
        assert!(pool.local.lock().is_empty());
    }

    #[tokio::test]
    async fn late_deferred_drop_during_cancelling_phase_still_waits_for_cancel() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let pool = TurnPool::default();
        let key = digest("session:late-defer-cancelling");
        let guard = pool.claim_session_keys(vec![key]).await.unwrap();
        let target = guard.target.clone();
        let (cancel_started_tx, cancel_started_rx) = oneshot::channel();
        let (finish_cancel_tx, finish_cancel_rx) = oneshot::channel();

        target
            .arm(async move {
                let _ = cancel_started_tx.send(());
                finish_cancel_rx.await.unwrap()
            })
            .unwrap();

        let abort_task = tokio::spawn(guard.abort_for_failover());
        cancel_started_rx.await.unwrap();

        // Even after cancellation has entered `SubmissionPhase::Cancelling`, `submitted()` must
        // remain true and a late-arriving deferred resource (e.g. after `turn.lost`) must still
        // be retained until `/cancel` finishes.
        assert!(target.submitted());
        let dropped = Arc::new(AtomicBool::new(false));
        target.defer_drop_until_cancelled(DropFlag(Arc::clone(&dropped)));
        assert!(
            !dropped.load(Ordering::SeqCst),
            "late deferred drop must wait while cancel is still in flight"
        );

        finish_cancel_tx.send(true).unwrap();
        abort_task.await.unwrap();
        assert!(
            dropped.load(Ordering::SeqCst),
            "late deferred drop must be released once cancel finishes"
        );

        // Once `SubmissionPhase::Done` is reached, subsequent deferred drops release immediately.
        let immediate_dropped = Arc::new(AtomicBool::new(false));
        target.defer_drop_until_cancelled(DropFlag(Arc::clone(&immediate_dropped)));
        assert!(immediate_dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn abort_outcome_and_busy_info_distinguish_active_quarantined_confirmed_and_stateless() {
        let pool = TurnPool::default();
        let ttl = Duration::from_millis(250);
        pool.set_ttl_for_test(ttl);

        // 1) Confirmed cancellation releases immediately with `lease_retained = false`.
        let key_confirmed = digest("session:outcome-confirmed");
        let guard = pool
            .claim_session_keys(vec![key_confirmed.clone()])
            .await
            .unwrap();
        guard.target.arm(async { true }).unwrap();
        let confirmed_out = guard.abort_for_failover().await;
        assert!(confirmed_out.confirmed);
        assert!(!confirmed_out.timed_out);
        assert!(!confirmed_out.lease_retained);
        assert!(!confirmed_out.must_stop_failover());
        assert_eq!(confirmed_out.retry_after_sec(), None);
        assert_eq!(confirmed_out.lock_reason(), None);

        // 2) Active turn conflict reports `quarantined = false`, `Retry-After: 1`.
        let key_active = digest("session:outcome-active");
        let active_guard = pool
            .claim_session_keys(vec![key_active.clone()])
            .await
            .unwrap();
        let mut active_busy = None;
        assert!(matches!(
            pool.claim_session_keys_with_info(vec![key_active.clone()], Some(&mut active_busy))
                .await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));
        let active_busy = active_busy.expect("active conflict must populate busy info");
        assert!(!active_busy.quarantined);
        assert_eq!(active_busy.retry_after_sec(), 1);
        assert_eq!(active_busy.lock_reason(), "session_turn_active");

        // 3) Unconfirmed cancel on the active key retains the lock as quarantined with TTL.
        active_guard.target.arm(async { false }).unwrap();
        let unconfirmed_out = active_guard.abort_for_failover().await;
        assert!(!unconfirmed_out.confirmed);
        assert!(!unconfirmed_out.timed_out);
        assert!(unconfirmed_out.lease_retained);
        assert!(unconfirmed_out.must_stop_failover());
        assert!(unconfirmed_out.remaining_ttl.is_some());
        assert_eq!(unconfirmed_out.retry_after_sec(), Some(1));
        assert_eq!(
            unconfirmed_out.lock_reason(),
            Some("unconfirmed_cancel_quarantine")
        );

        let mut quar_busy = None;
        assert!(matches!(
            pool.claim_session_keys_with_info(vec![key_active.clone()], Some(&mut quar_busy))
                .await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_operation_busy"
        ));
        let quar_busy = quar_busy.expect("quarantined conflict must populate busy info");
        assert!(quar_busy.quarantined);
        assert!(quar_busy.remaining_ttl.is_some());
        assert_eq!(quar_busy.lock_reason(), "unconfirmed_cancel_quarantine");

        // After expiry, the same key can be re-claimed cleanly.
        tokio::time::sleep(ttl + Duration::from_millis(50)).await;
        pool.claim_session_keys(vec![key_active])
            .await
            .unwrap()
            .complete()
            .await;

        // 4) Stateless (empty session keys) unconfirmed cancel reports `lease_retained = false`
        //    and `retry_after_sec() = None`, yet MUST still stop failover (`!confirmed`).
        let stateless_guard = pool.claim_session_keys(Vec::new()).await.unwrap();
        stateless_guard.target.arm(async { false }).unwrap();
        let stateless_out = stateless_guard.abort_for_failover().await;
        assert!(!stateless_out.confirmed);
        assert!(!stateless_out.lease_retained);
        assert!(stateless_out.must_stop_failover());
        assert_eq!(stateless_out.retry_after_sec(), None);
        assert_eq!(stateless_out.lock_reason(), None);

        // 5) Confirmed cancel whose Redis `DEL` fails must report `lease_retained = true` with
        //    `lock_reason() == Some("release_unconfirmed")`.
        let unavailable_cache = Arc::new(GatewayCache::new(GatewayCacheConfig {
            redis_state_url: Some("redis://127.0.0.1:1".to_owned()),
            ..Default::default()
        }));
        let broken_shared = Lease::Shared(unavailable_cache, "owner-1".to_owned());
        assert!(
            !broken_shared
                .release_confirmed(&[digest("session:release-fail")], ttl)
                .await,
            "unreachable Redis release must report false so failover does not slam into a retained lock"
        );
        let release_unconf = TurnAbortOutcome {
            confirmed: true,
            timed_out: false,
            lease_retained: true,
            remaining_ttl: Some(Duration::from_secs(42)),
        };
        assert!(release_unconf.must_stop_failover());
        assert_eq!(release_unconf.lock_reason(), Some("release_unconfirmed"));
        assert_eq!(release_unconf.retry_after_sec(), Some(42));
    }
}
