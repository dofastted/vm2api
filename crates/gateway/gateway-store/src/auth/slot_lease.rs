//! Redis admission leases follow the lifetime of the response, including quiet streams.
//! These keys never authorize an outbound execution or reserve PG quota.
use super::GatewayCache;
use redis::aio::ConnectionManager;
use std::{sync::Arc, time::Duration};
use tokio::runtime::Handle;

// Scores are last-confirmed Redis seconds. Check every scope before changing any.
// XX alone would incorrectly revive an expired member that hasn't been swept yet.
const RENEW: &str = r#"
local now = tonumber(redis.call('TIME')[1])
local ttl = tonumber(ARGV[2])
for i = 1,#KEYS do
  local score = redis.call('ZSCORE', KEYS[i], ARGV[1])
  if not score or tonumber(score) <= now-ttl then return 0 end
end
for i = 1,#KEYS do
  redis.call('ZADD', KEYS[i], 'XX', now, ARGV[1])
  redis.call('EXPIRE', KEYS[i], ttl+60)
end
return 1
"#;

const RELEASE: &str = r#"
for i = 1,#KEYS-1 do
  redis.call('ZREM', KEYS[i], ARGV[1])
  if redis.call('ZCARD', KEYS[i]) == 0 then
    redis.call('SREM', KEYS[#KEYS], ARGV[i+1])
  end
end
return 1
"#;

pub(super) const COUNT: &str = r#"
local now = tonumber(redis.call('TIME')[1])
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now-tonumber(ARGV[1]))
local count = redis.call('ZCARD', KEYS[1])
if count == 0 then redis.call('SREM', KEYS[2], ARGV[2]) end
return count
"#;

pub(super) struct SlotLease<const N: usize> {
    cache: Arc<GatewayCache>,
    conn: Option<ConnectionManager>,
    runtime: Handle,
    token: String,
    pub(super) keys: [String; N],
    pub(super) scopes: [String; N],
    pub(super) active: String,
    heartbeat: Option<tokio::task::JoinHandle<()>>,
}

impl<const N: usize> SlotLease<N> {
    // Arm cleanup before sending the acquire command. A timeout can race a commit.
    pub(super) fn pending(
        cache: &Arc<GatewayCache>,
        conn: ConnectionManager,
        token: &str,
        scopes: [String; N],
        runtime: Handle,
    ) -> Self {
        Self {
            keys: scopes
                .each_ref()
                .map(|s| cache.redis_key(&format!("conc:slot:{s}"))),
            active: cache.redis_key("conc:active:scopes"),
            cache: cache.clone(),
            conn: Some(conn),
            token: token.to_owned(),
            scopes,
            runtime,
            heartbeat: None,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.conn = None;
    }

    pub(super) fn activate(&mut self, ttl: u64) {
        let Some(mut conn) = self.conn.clone() else {
            return;
        };
        let cache = self.cache.clone();
        let mut cmd = redis::cmd("EVAL");
        cmd.arg(RENEW)
            .arg(N)
            .arg(&self.keys[..])
            .arg(&self.token)
            .arg(ttl);
        // No self-reference: dropping the permit always stops the timer. One timer
        // per live permit, not per frame. Sleep after each reply to avoid catch-up bursts.
        self.heartbeat = Some(self.runtime.spawn(async move {
            let period = Duration::from_secs(ttl / 3);
            let mut delay = period;
            loop {
                tokio::time::sleep(delay).await;
                let status: Option<i32> = cache.state_redis_op(cmd.query_async(&mut conn)).await;
                match status {
                    Some(1) => {
                        tracing::debug!(target:"gateway_dispatch::lease", scopes=N, "renewed");
                        delay = period;
                    }
                    Some(_) => {
                        tracing::warn!(target:"gateway_dispatch::lease", scopes=N, "lost admission lease, refusing to recreate");
                        return;
                    }
                    None => {
                        // Retrying only refreshes a still-live token. Never re-acquire.
                        tracing::warn!(target:"gateway_dispatch::lease", scopes=N, "renewal unconfirmed");
                        delay = Duration::from_secs((ttl / 12).clamp(1, 5));
                    }
                }
            }
        }));
    }
}

impl<const N: usize> Drop for SlotLease<N> {
    fn drop(&mut self) {
        if let Some(task) = self.heartbeat.take() {
            task.abort();
        }
        let Some(mut conn) = self.conn.take() else {
            return;
        };
        let mut cmd = redis::cmd("EVAL");
        cmd.arg(RELEASE)
            .arg(N + 1)
            .arg(&self.keys[..])
            .arg(&self.active)
            .arg(&self.token)
            .arg(&self.scopes[..]);
        let cache = self.cache.clone();
        // Capture the original runtime since response disposal may occur off-thread.
        self.runtime.spawn(async move {
            for ms in [0,100,500] {
                if ms>0 {tokio::time::sleep(Duration::from_millis(ms)).await;}
                let result: Option<i32> = cache.state_redis_op(cmd.query_async(&mut conn)).await;
                if result == Some(1) {return;}
            }
            tracing::warn!(target:"gateway_dispatch::lease", scopes=N, "release unconfirmed, awaiting slot TTL");
        });
    }
}
