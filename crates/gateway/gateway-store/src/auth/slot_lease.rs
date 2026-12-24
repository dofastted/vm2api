//! Redis admission leases follow the lifetime of the response, including quiet streams.
//! These keys never authorize an outbound execution or reserve PG quota.
use super::concurrency_rpm::release_redis_slot;
use super::{GatewayCache, admission::cached_command};
use redis::aio::ConnectionManager;
use std::{
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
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
  -- Admission and renewal share the container. Resetting this to ttl+60
  -- on every heartbeat would also force the next admission to extend it.
  if redis.call('TTL',KEYS[i]) < ttl+61 then
    redis.call('EXPIRE', KEYS[i], ttl+90)
  end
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

static RENEW_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| redis::Script::new(RENEW));
static RELEASE_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| redis::Script::new(RELEASE));

static RENEW_WARM: AtomicBool = AtomicBool::new(false);
static RELEASE_WARM: AtomicBool = AtomicBool::new(false);

fn lease_cmd(cached: bool, script: &redis::Script, source: &str, keys: usize) -> redis::Cmd {
    let mut cmd = redis::Cmd::with_capacity(10, if cached { 256 } else { source.len() + 256 });
    cmd.arg(if cached { "EVALSHA" } else { "EVAL" })
        .arg(if cached { script.get_hash() } else { source })
        .arg(keys);
    cmd
}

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
        let keys = self.keys.clone();
        let token = self.token.clone();
        let build = move |cached| {
            let mut cmd = lease_cmd(cached, &RENEW_SCRIPT, RENEW, N);
            cmd.arg(&keys[..]).arg(&token).arg(ttl);
            cmd
        };
        // No self-reference: dropping the permit always stops the timer. One timer
        // per live permit, not per frame. Sleep after each reply to avoid catch-up bursts.
        self.heartbeat = Some(self.runtime.spawn(async move {
            let period = Duration::from_secs(ttl / 3);
            let mut delay = period;
            loop {
                tokio::time::sleep(delay).await;
                let status: Option<i32> = cache.state_redis_op(
                    cached_command(&mut conn, &build, &mut false, &RENEW_WARM)
                ).await;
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
        let Some(conn) = self.conn.take() else {
            return;
        };
        let keys = self.keys.each_mut().map(std::mem::take);
        let scopes = self.scopes.each_mut().map(std::mem::take);
        let active = std::mem::take(&mut self.active);
        let token = std::mem::take(&mut self.token);
        // Same digest as admission, so an unconfirmed grant can be matched to
        // its release. Never log the token itself.
        let lease_digest =
            tracing::enabled!(target:"gateway_dispatch::lease_release", tracing::Level::DEBUG)
                .then(|| crate::crypto::sha256_hex(token.as_bytes()));
        let build = move |cached| {
            let mut cmd = lease_cmd(cached, &RELEASE_SCRIPT, RELEASE, N + 1);
            cmd.arg(&keys[..]).arg(&active).arg(&token).arg(&scopes[..]);
            cmd
        };
        let cache = self.cache.clone();
        // Capture the original runtime since response disposal may occur off-thread.
        self.runtime.spawn(async move {
            let replied = AtomicBool::new(false);
            release_redis_slot(&cache, || async {
                let reply: redis::RedisResult<i32> =
                    cached_command(&mut conn.clone(), &build, &mut false, &RELEASE_WARM).await;
                if matches!(reply, Ok(1)) {
                    replied.store(true, Ordering::Relaxed);
                }
                reply
            })
            .await;
            if let Some(lease_digest) = lease_digest {
                let confirmed = replied.load(Ordering::Relaxed);
                tracing::debug!(target:"gateway_dispatch::lease_release", %lease_digest, scopes=N, confirmed);
            }
        });
    }
}
