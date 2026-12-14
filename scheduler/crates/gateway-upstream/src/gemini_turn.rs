use crate::codex_uds::CodexBodyStream;
use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use bytes::Bytes;
use gateway_store::{GatewayCache, TurnLeaseOp};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep_until, timeout, timeout_at};
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(90);
pub(crate) const CANCEL_LIMIT: Duration = Duration::from_secs(2);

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
    local: Arc<Mutex<HashSet<String>>>,
}

enum Lease {
    Unleased,
    Local(Arc<Mutex<HashSet<String>>>),
    Shared(Arc<GatewayCache>, String),
}

impl Lease {
    async fn keep_alive(&self, keys: &[String], ttl: Duration, mut since: Instant) {
        if keys.is_empty() {
            return std::future::pending().await;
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
        }
    }

    async fn release(&self, keys: &[String], ttl: Duration, confirmed: bool) {
        if keys.is_empty() {
            return;
        }
        match self {
            Self::Unleased => {}
            Self::Local(active) => {
                if !confirmed {
                    tokio::time::sleep(ttl).await;
                }
                let mut active = active.lock();
                for key in keys {
                    active.remove(key);
                }
            }
            Self::Shared(cache, owner) if confirmed => {
                if cache
                    .gemini_turn_lease(TurnLeaseOp::Release, keys, owner, ttl)
                    .await
                    != Some(true)
                {
                    tracing::warn!("Gemini turn release unconfirmed; waiting for expiry");
                }
            }
            Self::Shared(..) => {}
        }
    }
}

type Cancel = Pin<Box<dyn Future<Output = bool> + Send>>;

#[derive(Default)]
struct Submission {
    cancel: Option<Cancel>,
    closed: bool,
}

#[derive(Clone, Default)]
pub(crate) struct TurnTarget(Arc<Mutex<Submission>>);

impl TurnTarget {
    pub fn arm(
        &self,
        cancel: impl Future<Output = bool> + Send + 'static,
    ) -> Result<(), GatewayError> {
        let mut state = self.0.lock();
        if state.closed {
            return Err(blocked("gemini_turn_state_unavailable"));
        }
        state.cancel = Some(Box::pin(cancel));
        Ok(())
    }

    pub fn submitted(&self) -> bool {
        self.0.lock().cancel.is_some()
    }

    pub fn rejected(&self) {
        self.0.lock().cancel = None;
    }
}

pub(crate) struct TurnGuard {
    pub target: TurnTarget,
    pub lost: oneshot::Receiver<()>,
    finish: oneshot::Sender<()>,
    session_released: oneshot::Receiver<()>,
    task: tokio::task::JoinHandle<()>,
}

impl TurnGuard {
    pub async fn complete(self) {
        let _ = self.finish.send(());
        if self.task.await.is_err() {
            tracing::warn!("Gemini turn supervisor exited unexpectedly");
        }
    }

    /// Abort this attempt so a failover hop can claim another account for the same session
    /// immediately, while the background supervisor cancels and (if unconfirmed) quarantines
    /// the failing account's resources (`env`, `proxy`, `ip`, `principal`).
    pub async fn abort_for_failover(self) {
        drop(self.finish);
        let _ = self.session_released.await;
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
    pub async fn claim(&self, keys: Vec<String>) -> Result<TurnGuard, GatewayError> {
        self.claim_with_ttl(keys, None, TTL).await
    }

    pub async fn claim_scoped(
        &self,
        account_keys: Vec<String>,
        session_key: Option<String>,
    ) -> Result<TurnGuard, GatewayError> {
        self.claim_with_ttl(account_keys, session_key, TTL).await
    }

    async fn claim_with_ttl(
        &self,
        account_keys: Vec<String>,
        session_key: Option<String>,
        ttl: Duration,
    ) -> Result<TurnGuard, GatewayError> {
        let account_keys = dedup_keys(account_keys);
        let session_key = session_key.filter(|sk| !account_keys.contains(sk));
        let mut all_keys = account_keys.clone();
        if let Some(ref sk) = session_key {
            all_keys.push(sk.clone());
        }
        let since = Instant::now();
        let lease = if all_keys.is_empty() {
            Lease::Unleased
        } else if let Some(cache) = self
            .cache
            .as_ref()
            .filter(|cache| cache.is_state_redis_configured())
        {
            let owner = Uuid::new_v4().to_string();
            match cache
                .gemini_turn_lease(TurnLeaseOp::Claim, &all_keys, &owner, ttl)
                .await
            {
                Some(false) => return Err(blocked("gemini_operation_busy")),
                Some(true) if since.elapsed() < ttl / 2 => Lease::Shared(Arc::clone(cache), owner),
                _ => return Err(blocked("gemini_turn_state_unavailable")),
            }
        } else {
            let mut active = self.local.lock();
            if all_keys.iter().any(|key| active.contains(key)) {
                return Err(blocked("gemini_operation_busy"));
            }
            active.extend(all_keys.iter().cloned());
            Lease::Local(Arc::clone(&self.local))
        };
        let (finish, finished) = oneshot::channel();
        let (notify, lost) = oneshot::channel();
        let (session_done_tx, session_released) = oneshot::channel();
        let target = TurnTarget::default();
        let submission = target.clone();
        let task = tokio::spawn(async move {
            let complete = tokio::select! {
                biased;
                result = finished => result.is_ok(),
                () = lease.keep_alive(&all_keys, ttl, since) => {
                    let _ = notify.send(());
                    false
                }
            };
            let cancel = {
                let mut state = submission.0.lock();
                state.closed = true;
                state.cancel.take()
            };
            if complete {
                lease.release(&all_keys, ttl, true).await;
                let _ = session_done_tx.send(());
                return;
            }
            let confirmed = match cancel {
                Some(cancel) => matches!(timeout(CANCEL_LIMIT, cancel).await, Ok(true)),
                None => true,
            };
            if !confirmed {
                tracing::warn!("Gemini cancellation unconfirmed; waiting for turn expiry");
            }
            let _ = session_done_tx.send(());
            lease.release(&all_keys, ttl, confirmed).await;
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
    inner: CodexBodyStream,
    pub(crate) turn: Option<TurnGuard>,
    received: bool,
    finished: bool,
}

impl GeminiBody {
    pub(crate) fn new(inner: CodexBodyStream, turn: Option<TurnGuard>) -> Self {
        Self {
            inner,
            turn,
            received: false,
            finished: false,
        }
    }

    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, UpstreamStreamError>> {
        if self.finished {
            return None;
        }
        let Some(turn) = self.turn.as_mut() else {
            return self.inner.next_chunk().await;
        };
        let result = tokio::select! {
            biased;
            _ = &mut turn.lost => Some(Err(UpstreamStreamError::new(
                UpstreamTransportKind::StreamReset, "Gemini turn ownership lost",
            ))),
            chunk = self.inner.next_chunk() => chunk,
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

    pub(crate) async fn abort_for_failover(&mut self) {
        self.finished = true;
        if let Some(turn) = self.turn.take() {
            turn.abort_for_failover().await;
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
        timeout(ttl, stale.keep_alive(&resources, ttl, Instant::now()))
            .await
            .unwrap();
        stale.release(&resources, ttl, true).await;
        assert!(first.claim(resources.clone()).await.is_err());
        current.complete().await;
        first.claim(resources).await.unwrap().complete().await;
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
    async fn unscoped_claim_with_configured_redis_skips_empty_lease_and_runs_cancel() {
        let pool = TurnPool {
            cache: Some(Arc::new(GatewayCache::new(GatewayCacheConfig {
                redis_state_url: Some("redis://127.0.0.1:1".to_owned()),
                ..Default::default()
            }))),
            ..Default::default()
        };
        let first = pool.claim_scoped(Vec::new(), None).await.unwrap();
        let second = pool.claim_scoped(Vec::new(), None).await.unwrap();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        first
            .target
            .arm(async move { cancel_tx.send(()).is_ok() })
            .unwrap();
        drop(first.finish);
        timeout(CANCEL_LIMIT, cancel_rx).await.unwrap().unwrap();
        first.task.await.unwrap();
        second.complete().await;
        assert!(matches!(
            pool.claim_scoped(Vec::new(), Some(digest("session-a"))).await,
            Err(GatewayError::Blocked { code, .. }) if code == "gemini_turn_state_unavailable"
        ));
    }
}
