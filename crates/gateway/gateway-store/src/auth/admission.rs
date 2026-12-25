//! One Redis decision for RPM and the configured concurrency scopes.
//! No execution slot or PG quota is granted here.
use super::{
    ApiKeyAuthRecord, ConcurrencyPermit, GatewayAuthStore, RpmCheckResult, RpmReservation,
    StoreError, request_quota, slot_lease::SlotLease,
};
use crate::models::RpmChargeBackend;
use std::{
    future::{Future, poll_fn},
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Wake, Waker},
    time::{Duration, Instant},
};

// Redis determines the bucket. Only -1 (before any write) permits replay.
// Status 2 spends RPM once, leaving the existing bounded slot wait and refund
// logic responsible for a busy key or owner. Neither scope is partially held.
const ADMIT: &str = r#"
local clock = redis.call('TIME')
local now = tonumber(clock[1])
local function reply(status, count, clear)
  return {status, count, now, clear, tonumber(clock[2])}
end
-- A queued command can cross a minute. Both possible keys are declared
-- by the caller. Larger clock skew still returns before any writes.
local delta = math.floor(now / 60) - tonumber(ARGV[1])
if delta ~= 0 and delta ~= 1 then return reply(-1,0,0) end
-- The caller voided this nonce and may already hold another permit.
if redis.call('EXISTS', KEYS[2]..':void:'..ARGV[6]) == 1 then return reply(-1,0,0) end
local rpm_key = delta == 0 and KEYS[1] or KEYS[#KEYS]
local rpm = tonumber(redis.call('GET', rpm_key) or '0')
if rpm >= tonumber(ARGV[2]) then return reply(0,rpm,0) end
local ttl = tonumber(ARGV[3])
local function available(i)
  redis.call('ZREMRANGEBYSCORE', KEYS[i], '-inf', now-ttl)
  return redis.call('ZCARD', KEYS[i]) < tonumber(ARGV[i+2])
end
-- RPM bucket, one or two slots, active index, quota hint, next bucket.
local last_slot = #KEYS - 3
local room = available(2) and (last_slot == 2 or available(3))
local clear = 1 - redis.call('EXISTS', KEYS[#KEYS-1])
local count = redis.call('INCR', rpm_key)
-- All writers share a server-minute bucket. Keep at least 120 seconds
-- after its last possible charge without journalling an expiry per request.
if redis.call('TTL',rpm_key) < 120 then
  redis.call('EXPIRE',rpm_key,180 - now % 60)
end
if not room then return reply(2,count,0) end
for i = 2,last_slot do
  redis.call('ZADD', KEYS[i], now, ARGV[6])
  -- ZSET scores, not container TTLs, fence individual leases. Coalesce
  -- expiry writes without shortening the existing ttl+60 safety margin.
  if redis.call('TTL',KEYS[i]) < ttl+61 then
    redis.call('EXPIRE', KEYS[i], ttl+90)
  end
end
redis.call('SADD', KEYS[#KEYS-2], unpack(ARGV,7))
return reply(1,count,clear)
"#;

// The first EVAL primes Redis without a separate SCRIPT LOAD. This flag
// is only a transport hint: a replacement server may have an empty cache.
pub(super) static ADMIT_SCRIPT: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(ADMIT));
static ADMIT_WARM: AtomicBool = AtomicBool::new(false);
type AdmissionReply = (i32, u32, u64, i32, u64);

// A fresh nonce appears in all scopes only after the same Lua invocation
// charged RPM. A bucket count alone can belong to another caller. Return
// the grant's minute, not the verification minute, for a later refund.
//
// With ARGV[4]=1 a missing grant also voids the nonce in the same step. An
// original script still queued on an old socket then refuses before writing.
// ADMIT only accepts its own minute or the next, so 180 seconds outlive it.
// "Missing" includes a partial, mismatched or expired pair. Remove whatever is
// left of this nonce first, or -3 would hide a slot that is still occupied.
const READ_ADMISSION: &str = r#"
local now = tonumber(redis.call('TIME')[1])
local function grant()
  local stamp = tonumber(redis.call('ZSCORE', KEYS[3], ARGV[1]) or '')
  if not stamp or stamp > now or stamp <= now-tonumber(ARGV[2]) then return nil end
  for i=4,#KEYS do
    if tonumber(redis.call('ZSCORE', KEYS[i], ARGV[1]) or '') ~= stamp then return nil end
  end
  local delta = math.floor(stamp/60) - tonumber(ARGV[3])
  if delta ~= 0 and delta ~= 1 then return nil end
  local rpm = tonumber(redis.call('GET', KEYS[1+delta]) or '')
  if not rpm or rpm < 1 then return nil end
  return {1,rpm,stamp,0,0}
end
local found = grant()
if found or ARGV[4] ~= '1' then return found end
for i=3,#KEYS do redis.call('ZREM', KEYS[i], ARGV[1]) end
redis.call('SET', KEYS[3]..':void:'..ARGV[1], 1, 'EX', 180)
return {-3,0,now,0,0}
"#;

fn read_admission(
    buckets: &[String; 2],
    slots: &[String],
    token: &str,
    ttl: u64,
    bucket: u64,
    void: bool,
) -> redis::Cmd {
    let mut cmd = redis::cmd("EVAL");
    cmd.arg(READ_ADMISSION)
        .arg(2 + slots.len())
        .arg(&buckets[..])
        .arg(slots)
        .arg(token)
        .arg(ttl)
        .arg(bucket)
        .arg(i32::from(void));
    cmd
}

pub(super) async fn recover_admission(
    conn: &mut redis::aio::ConnectionManager,
    buckets: &[String; 2],
    slots: &[String],
    token: &str,
    ttl: u64,
    bucket: u64,
) -> redis::RedisResult<Option<AdmissionReply>> {
    read_admission(buckets, slots, token, ttl, bucket, false)
        .query_async(conn)
        .await
}

// Settle an unconfirmed admission: status 1 returns the original grant, -3
// means this nonce now holds no slot and never will. An RPM charge it may have
// made is kept. It can't grant or charge. No reply leaves the fate unknown.
pub(super) async fn resolve_admission(
    conn: &mut redis::aio::ConnectionManager,
    buckets: &[String; 2],
    slots: &[String],
    token: &str,
    ttl: u64,
    bucket: u64,
) -> redis::RedisResult<AdmissionReply> {
    read_admission(buckets, slots, token, ttl, bucket, true)
        .query_async(conn)
        .await
}

pub(super) async fn admission_command(
    conn: &mut redis::aio::ConnectionManager,
    build: impl Fn(bool) -> redis::Cmd,
    missed: &mut bool,
) -> redis::RedisResult<AdmissionReply> {
    cached_command(conn, build, missed, &ADMIT_WARM).await
}

// Prime each script in the first real command. A cold server must not turn a
// lease release into EVALSHA + SCRIPT LOAD + EVALSHA on the admission socket.
pub(super) async fn cached_command<T: redis::FromRedisValue>(
    conn: &mut redis::aio::ConnectionManager,
    build: impl Fn(bool) -> redis::Cmd,
    missed: &mut bool,
    warm: &AtomicBool,
) -> redis::RedisResult<T> {
    if warm.load(Ordering::Relaxed) {
        match build(true).query_async(conn).await {
            // NOSCRIPT proves no Lua code ran. Never repeat an ambiguous
            // timeout, connection failure, or an error from inside the script.
            Err(e) if e.kind() == redis::ErrorKind::NoScriptError => *missed = true,
            result => return result,
        }
    }
    let decision = build(false).query_async(conn).await?;
    warm.store(true, Ordering::Relaxed);
    Ok(decision)
}

// This measures wake-to-repoll on the requesting task. Redis and PG drivers
// run separately, so time before wake is not pure server CPU or wire time.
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

pub(super) async fn measured<T>(f: impl Future<Output = T>) -> (T, Duration, Duration, Duration) {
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
        let owner = owner.filter(|_| user_max > 0);
        let combined = limit > 0 && !key.id.is_empty() && (key_max > 0 || owner.is_some());
        let route = combined
            .then(|| self.cache.state_redis_connection())
            .flatten();
        let Some(conn) = route else {
            if combined {
                // No script was sent, so there is no lease digest to look for.
                tracing::debug!(target:"gateway_dispatch::admission_bypass", %request_id, "state Redis unavailable");
            }
            return Ok((
                self.check_and_incr_rpm_impl(&key.id, limit, now_ms).await?,
                None,
            ));
        };
        match owner {
            Some(uid) if key_max > 0 => {
                self.admit_scopes(
                    key,
                    now_ms,
                    request_id,
                    conn,
                    [format!("key:{}", key.id), format!("user:{uid}")],
                    [key_max, user_max],
                )
                .await
            }
            Some(uid) => {
                self.admit_scopes(
                    key,
                    now_ms,
                    request_id,
                    conn,
                    [format!("user:{uid}")],
                    [user_max, 0],
                )
                .await
            }
            None => {
                self.admit_scopes(
                    key,
                    now_ms,
                    request_id,
                    conn,
                    [format!("key:{}", key.id)],
                    [key_max, 0],
                )
                .await
            }
        }
    }

    async fn admit_scopes<const N: usize>(
        &self,
        key: &ApiKeyAuthRecord,
        now_ms: u64,
        request_id: &str,
        mut conn: redis::aio::ConnectionManager,
        scopes: [String; N],
        limits: [u32; 2],
    ) -> Result<(RpmCheckResult, Option<ConcurrencyPermit>), StoreError> {
        let limit = key.effective_rpm();
        let token = uuid::Uuid::new_v4().simple().to_string();
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| StoreError::Redis("ingress requires Tokio".into()))?;
        let mut guard = SlotLease::pending(&self.cache, conn.clone(), &token, scopes, runtime);
        let marker = request_quota::hint(&self.cache, &key.id);
        let mut bucket = now_ms / 60000;
        for attempt in 0..3 {
            let build = |cached| {
                let mut cmd = redis::Cmd::with_capacity(
                    13 + N * 2,
                    if cached { 384 } else { ADMIT.len() + 384 },
                );
                cmd.arg(if cached { "EVALSHA" } else { "EVAL" });
                cmd.arg(if cached {
                    ADMIT_SCRIPT.get_hash()
                } else {
                    ADMIT
                })
                .arg(N + 4)
                .arg(
                    self.cache
                        .redis_key(&format!("rpm:key:{}:{bucket}", key.id)),
                )
                .arg(&guard.keys[..])
                .arg(&guard.active)
                .arg(&marker)
                .arg(
                    self.cache
                        .redis_key(&format!("rpm:key:{}:{}", key.id, bucket + 1)),
                )
                .arg(bucket)
                .arg(limit)
                .arg(self.slot_ttl_sec)
                .arg(limits[0])
                .arg(limits[1])
                .arg(&token)
                .arg(&guard.scopes[..]);
                cmd
            };
            let mut missed = false;
            let mut recovered = false;
            let op = self.cache.state_redis_op(async {
                let mut reader = conn.clone();
                let verify = async {
                    let keys = [bucket, bucket + 1]
                        .map(|b| self.cache.redis_key(&format!("rpm:key:{}:{b}", key.id)));
                    recover_admission(
                        &mut reader,
                        &keys,
                        &guard.keys,
                        &token,
                        self.slot_ttl_sec,
                        bucket,
                    )
                    .await
                };
                let (reply, confirmed) = crate::cache::confirm_redis_write(
                    self.cache.command_timeout(),
                    admission_command(&mut conn, build, &mut missed),
                    verify,
                )
                .await?;
                recovered = confirmed;
                Ok(reply)
            });
            // Redis TIME can be frozen during a script. Sample server-side
            // commandstats outside the client request for isolated diagnostics.
            let response = if tracing::enabled!(target:"gateway_dispatch::admission",tracing::Level::DEBUG)
            {
                let start = Instant::now();
                let wall = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok();
                let (res, wait, runnable, polling) = measured(op).await;
                // Only meaningful on a shared clock. Preserve signed skew so
                // off-host observations cannot silently look like zero latency.
                let to_script_us = res
                    .filter(|_| !recovered)
                    .zip(wall)
                    .map(|(r, t)| (r.2 * 1_000_000 + r.4) as i64 - t.as_micros() as i64);
                let elapsed_us = start.elapsed().as_micros() as u64;
                // A digest joins the AOF to this request without publishing a
                // usable release token or relying on concurrent arrival order.
                let lease_digest = crate::crypto::sha256_hex(token.as_bytes());
                tracing::debug!(target:"gateway_dispatch::admission",%request_id,attempt,script_miss=missed,%lease_digest,
                    to_script_us,
                    elapsed_us,
                    wait_us=wait.as_micros() as u64,runnable_us=runnable.as_micros() as u64,
                    poll_us=polling.as_micros() as u64,
                    status=res.map_or(-2,|r|r.0),clear=res.map_or(0,|r|r.3), recovered);
                res
            } else {
                op.await
            };
            let (status, count, now, clear, _) = match response {
                Some(reply) => reply,
                None => {
                    // Ask for the fate of this nonce before anyone issues another
                    // one. The fallback used to spend this wait on a new permit.
                    // Not a new breaker failure: the original was counted above.
                    let keys = [bucket, bucket + 1]
                        .map(|b| self.cache.redis_key(&format!("rpm:key:{}:{b}", key.id)));
                    let fate = tokio::time::timeout(
                        self.cache.command_timeout(),
                        resolve_admission(
                            &mut conn,
                            &keys,
                            &guard.keys,
                            &token,
                            self.slot_ttl_sec,
                            bucket,
                        ),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok);
                    if fate.is_some() {
                        self.cache.record_state_l2_success();
                    }
                    if tracing::enabled!(target:"gateway_dispatch::admission_resolved",tracing::Level::DEBUG)
                    {
                        let lease_digest = crate::crypto::sha256_hex(token.as_bytes());
                        let outcome = match fate.map(|r| r.0) {
                            Some(1) => "granted",
                            Some(-3) => "voided",
                            _ => "unknown",
                        };
                        tracing::debug!(target:"gateway_dispatch::admission_resolved",%request_id,%lease_digest,outcome);
                    }
                    match fate {
                        Some(grant) if grant.0 == 1 => grant,
                        // This nonce holds nothing, so the ordinary concurrency
                        // step may issue another. Never refund the Redis charge.
                        Some(void) if void.0 == -3 => {
                            return Ok((
                                self.check_and_incr_local_rpm(&key.id, limit, now_ms),
                                None,
                            ));
                        }
                        _ => {
                            return self
                                .hold_unconfirmed(key, now_ms, token, guard, limits)
                                .await;
                        }
                    }
                }
            };
            if status == -1 {
                bucket = now / 60;
                continue;
            }
            if !matches!(status, 0..=2) || !(bucket..=bucket + 1).contains(&(now / 60)) {
                return Err(StoreError::Redis("invalid ingress decision".into()));
            }
            // Refund and reset must use the actual bucket selected by Redis.
            bucket = now / 60;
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
                guard.disarm();
                return Ok((rpm, None));
            }
            guard.activate(self.slot_ttl_sec);
            let mut permit =
                ConcurrencyPermit::new(key.id.clone(), token, Some(Box::new(move || drop(guard))));
            permit.quota_hint_clear = clear == 1;
            return Ok((rpm, Some(permit)));
        }
        guard.disarm();
        Err(StoreError::Redis(
            "RPM window could not be confirmed".into(),
        ))
    }

    // Redis may have granted this nonce, or may still do so. Returning no permit
    // would make the gateway issue a second one. Degrade to the local limits
    // under the same token instead. The permit also keeps the Redis lease, so a
    // late grant belongs to this request and is released with it.
    async fn hold_unconfirmed<const N: usize>(
        &self,
        key: &ApiKeyAuthRecord,
        now_ms: u64,
        token: String,
        mut guard: SlotLease<N>,
        limits: [u32; 2],
    ) -> Result<(RpmCheckResult, Option<ConcurrencyPermit>), StoreError> {
        let rpm = self.check_and_incr_local_rpm(&key.id, key.effective_rpm(), now_ms);
        if !rpm.allowed {
            return Ok((rpm, None));
        }
        let held = match self
            .acquire_local_scopes(&guard.scopes, limits, &token)
            .await
        {
            Ok(held) => held,
            Err(full) => {
                // The error carries no reservation for the gateway to refund.
                if let Some(charge) = &rpm.reservation {
                    self.rollback_local_rpm_bucket(&key.id, charge.bucket);
                }
                let max = limits[full];
                return Err(match guard.scopes[full].strip_prefix("user:") {
                    Some(uid) => StoreError::UserConcurrencyLimitExceeded {
                        user_id: uid.to_string(),
                        max,
                    },
                    None => StoreError::ConcurrencyLimitExceeded {
                        key_id: key.id.to_string(),
                        max,
                    },
                });
            }
        };
        // Renewal only refreshes a grant that did land. It never creates one.
        guard.activate(self.slot_ttl_sec);
        let release = move || {
            drop(held);
            drop(guard);
        };
        let permit = ConcurrencyPermit::new(key.id.clone(), token, Some(Box::new(release)));
        Ok((rpm, Some(permit)))
    }
}
