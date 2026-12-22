//! One Redis decision for ordinary dual-limited HTTP ingress.
//! No execution slot or PG quota is granted here.
use super::{
    ApiKeyAuthRecord, ConcurrencyPermit, GatewayAuthStore, GatewayCache, RpmCheckResult,
    RpmReservation, StoreError, request_quota,
};
use crate::models::RpmChargeBackend;
use std::{
    future::{Future, poll_fn},
    sync::{Arc, OnceLock},
    task::{Context, Wake, Waker},
    time::{Duration, Instant},
};

// Redis determines the bucket. Only -1 (before any write) permits replay.
// Status 2 spends RPM once, leaving the existing bounded slot wait and refund
// logic responsible for a busy key or owner. Neither scope is partially held.
const ADMIT: &str = r#"
local now = tonumber(redis.call('TIME')[1])
local function reply(status, count, clear)
  return {status, count, now, clear}
end
if math.floor(now / 60) ~= tonumber(ARGV[1]) then return reply(-1,0,0) end
local rpm = tonumber(redis.call('GET', KEYS[1]) or '0')
if rpm >= tonumber(ARGV[2]) then return reply(0,rpm,0) end
local ttl = tonumber(ARGV[3])
local function available(i)
  redis.call('ZREMRANGEBYSCORE', KEYS[i], '-inf', now-ttl)
  return redis.call('ZCARD', KEYS[i]) < tonumber(ARGV[i+2])
end
local room = available(2) and available(3)
local clear = 1 - redis.call('EXISTS', KEYS[5])
local count = redis.call('INCR', KEYS[1])
redis.call('EXPIRE', KEYS[1], 120)
if not room then return reply(2,count,0) end
for i = 2,3 do
  redis.call('ZADD', KEYS[i], now, ARGV[6])
  redis.call('EXPIRE', KEYS[i], ttl+60)
  redis.call('SADD', KEYS[4], ARGV[i+5])
end
return reply(1,count,clear)
"#;

const RELEASE: &str = r#"
for i = 1,2 do
  redis.call('ZREM', KEYS[i], ARGV[1])
  if redis.call('ZCARD', KEYS[i]) == 0 then
    redis.call('SREM', KEYS[3], ARGV[i+1])
  end
end
return 1
"#;

struct PendingPair {
    cache: Arc<GatewayCache>,
    conn: Option<redis::aio::ConnectionManager>,
    runtime: tokio::runtime::Handle,
    token: String,
    keys: [String; 2],
    scopes: [String; 2],
    active: String,
}

impl Drop for PendingPair {
    fn drop(&mut self) {
        let Some(mut conn) = self.conn.take() else {
            return;
        };
        let mut cmd = redis::cmd("EVAL");
        cmd.arg(RELEASE)
            .arg(3)
            .arg(&self.keys[..])
            .arg(&self.active)
            .arg(&self.token)
            .arg(&self.scopes[..]);
        let cache = Arc::clone(&self.cache);
        // A response body can be dropped on a thread outside the runtime.
        self.runtime.spawn(async move {
            let result: Option<i32> = cache.state_redis_op(cmd.query_async(&mut conn)).await;
            if result != Some(1) {
                tracing::warn!("ingress slot release unconfirmed; bounded by slot TTL");
            }
        });
    }
}

// This measures wake-to-repoll on the requesting task. The Redis driver runs
// separately, so the interval before wake is not pure server CPU or wire time.
struct WakeStamp {
    parent: Waker,
    at: OnceLock<Instant>,
}

impl Wake for WakeStamp {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.at.get_or_init(Instant::now);
        self.parent.wake_by_ref();
    }
}

async fn measured<T>(f: impl Future<Output = T>) -> (T, Duration, Duration, Duration) {
    let mut f = std::pin::pin!(f);
    let mut previous: Option<(Instant, Arc<WakeStamp>)> = None;
    let (mut wait, mut runnable, mut polling) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
    let result = poll_fn(|cx| {
        let now = Instant::now();
        if let Some((end, stamp)) = previous.take() {
            let wake = stamp.at.get().copied().unwrap_or(now).clamp(end, now);
            wait += wake - end;
            runnable += now - wake;
        }
        let stamp = Arc::new(WakeStamp {
            parent: cx.waker().clone(),
            at: OnceLock::new(),
        });
        let waker = Waker::from(stamp.clone());
        let state = f.as_mut().poll(&mut Context::from_waker(&waker));
        let end = Instant::now();
        polling += end - now;
        previous = Some((end, stamp));
        state
    })
    .await;
    (result, wait, runnable, polling)
}

impl GatewayAuthStore {
    pub(super) async fn admit_ingress_impl(
        &self,
        key: &ApiKeyAuthRecord,
        now_ms: u64,
        request_id: &str,
    ) -> Result<(RpmCheckResult, Option<ConcurrencyPermit>), StoreError> {
        let limit = key.effective_rpm();
        let key_max = key.max_concurrency.unwrap_or(0);
        let user_max = key.effective_owner_max_concurrency();
        let owner = key
            .owner_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let route = owner
            .filter(|_| limit > 0 && !key.id.is_empty() && key_max > 0 && user_max > 0)
            .and_then(|uid| self.cache.state_redis_connection().map(|c| (uid, c)));
        let Some((uid, mut conn)) = route else {
            return Ok((
                self.check_and_incr_rpm_impl(&key.id, limit, now_ms).await?,
                None,
            ));
        };
        let scopes = [format!("key:{}", key.id), format!("user:{uid}")];
        let token = uuid::Uuid::new_v4().simple().to_string();
        let mut guard = PendingPair {
            cache: self.cache.clone(),
            conn: Some(conn.clone()),
            runtime: tokio::runtime::Handle::try_current()
                .map_err(|_| StoreError::Redis("ingress requires Tokio".into()))?,
            token: token.clone(),
            keys: scopes
                .each_ref()
                .map(|scope| self.cache.redis_key(&format!("conc:slot:{scope}"))),
            active: self.cache.redis_key("conc:active:scopes"),
            scopes,
        };
        let marker = request_quota::hint(&self.cache, &key.id);
        let mut bucket = now_ms / 60000;
        for attempt in 0..3 {
            let mut cmd = redis::cmd("EVAL");
            cmd.arg(ADMIT)
                .arg(5)
                .arg(
                    self.cache
                        .redis_key(&format!("rpm:key:{}:{bucket}", key.id)),
                )
                .arg(&guard.keys[..])
                .arg(&guard.active)
                .arg(&marker)
                .arg(bucket)
                .arg(limit)
                .arg(self.slot_ttl_sec)
                .arg(key_max)
                .arg(user_max)
                .arg(&token)
                .arg(&guard.scopes[..]);
            let op = self
                .cache
                .state_redis_op(cmd.query_async::<(i32, u32, u64, i32)>(&mut conn));
            // Redis TIME can be frozen during a script. Sample server-side
            // commandstats outside the client request for isolated diagnostics.
            let response = if tracing::enabled!(target:"gateway_dispatch::admission",tracing::Level::DEBUG)
            {
                let start = Instant::now();
                let (res, wait, runnable, polling) = measured(op).await;
                tracing::debug!(target:"gateway_dispatch::admission",%request_id,attempt,
                    elapsed_us=start.elapsed().as_micros() as u64,
                    wait_us=wait.as_micros() as u64,runnable_us=runnable.as_micros() as u64,
                    poll_us=polling.as_micros() as u64,
                    status=res.map_or(-2,|r|r.0),clear=res.map_or(0,|r|r.3));
                res
            } else {
                op.await
            };
            let Some((status, count, now, clear)) = response else {
                // Redis may have charged RPM and acquired both slots. Keep PendingPair
                // armed and count locally without replaying or refunding the Redis charge.
                return Ok((self.check_and_incr_local_rpm(&key.id, limit, now_ms), None));
            };
            if status == -1 {
                bucket = now / 60;
                continue;
            }
            if !matches!(status, 0..=2) || now / 60 != bucket {
                return Err(StoreError::Redis("invalid ingress decision".into()));
            }
            let allowed = status != 0;
            let reset = (bucket + 1) * 60;
            let rpm = RpmCheckResult {
                allowed,
                current: count,
                limit,
                retry_after_sec: if allowed {
                    0
                } else {
                    reset.saturating_sub(now).max(1)
                },
                reset_at_ms: reset * 1000,
                reservation: allowed.then_some(RpmReservation {
                    backend: RpmChargeBackend::Redis,
                    bucket,
                    reset_at_ms: reset * 1000,
                }),
            };
            if status != 1 {
                guard.conn = None;
                return Ok((rpm, None));
            }
            let mut permit =
                ConcurrencyPermit::new(key.id.clone(), token, Some(Box::new(move || drop(guard))));
            permit.quota_hint_clear = clear == 1;
            return Ok((rpm, Some(permit)));
        }
        guard.conn = None;
        Err(StoreError::Redis(
            "RPM window could not be confirmed".into(),
        ))
    }
}
