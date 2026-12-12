use crate::config::{
    DEFAULT_REDIS_COMMAND_TIMEOUT_MS, DEFAULT_REDIS_CONNECT_TIMEOUT_MS, DEFAULT_REDIS_KEY_PREFIX,
};
use crate::crypto::sha1_hex;
use crate::db::{PgMakeTlsConnect, PgPoolOptions, StoreDatabase, parse_pg_connection};
use crate::error::StoreError;
use crate::traits::CacheInvalidator;
use dashmap::DashMap;
use parking_lot::{Mutex, RwLock};
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use redis::{AsyncConnectionConfig, FromRedisValue, IntoConnectionInfo, ProtocolVersion, PushKind};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PG_NOTIFY_CHANNEL: &str = "vm2api_cache_invalidate";

pub const ALL_CACHE_PREFIXES: &[&str] = &[
    "apikey:", "billing:", "sched:", "dash:", "entity:", "risk:", "live:", "quota:",
];

const MAX_AUTO_PREFIX_DEPTH: usize = 3;
const EPOCH_SYNC_TTL_MS: u64 = 30_000;
const DEFAULT_L1_MAX_ITEMS: usize = 8_192;
const DEFAULT_NEG_MAX_ITEMS: usize = 4_096;
const DEFAULT_CIRCUIT_FAILURE_THRESHOLD: u32 = 3;
const DEFAULT_CIRCUIT_COOLDOWNS_MS: &[u64] = &[5_000, 10_000, 30_000];
const LISTENER_BACKOFF_MIN_MS: u64 = 250;
const LISTENER_BACKOFF_MAX_MS: u64 = 30_000;
const LISTENER_HEARTBEAT_SECS: u64 = 30;
const PG_NOTIFY_MAX_PAYLOAD_BYTES: usize = 7_500;
const KEY_GEN_TTL_MS: u64 = 3_600_000;
const DEFAULT_L2_SKIP_TTL: Duration = Duration::from_secs(60);
const MAX_ABORTED_WRITE_TOKENS: usize = 256;
const WRITE_TOKEN_ENVELOPE_PREFIX: &str = "\x1evm2wt:";
const WRITE_TOKEN_ENVELOPE_SEP: char = '\x1e';

const INVALIDATE_KEY_WITH_GEN_LUA: &str = r#"
local numDel = tonumber(ARGV[2]) or 0
for i = 1, (#KEYS - 1 - numDel) do
  local cur = redis.call('GET', KEYS[1 + numDel + i]) or '0'
  if cur ~= ARGV[2 + i] then
    return -1
  end
end
local g = redis.call('INCR', KEYS[1])
redis.call('PEXPIRE', KEYS[1], tonumber(ARGV[1]))
for i = 2, 1 + numDel do
  if KEYS[i] ~= '' then
    redis.call('DEL', KEYS[i])
  end
end
return g
"#;

const SET_IF_GEN_LUA: &str = r#"
for i = 2, #KEYS do
  local cur = redis.call('GET', KEYS[i]) or '0'
  if cur ~= ARGV[i + 1] then
    return 0
  end
end
redis.call('SET', KEYS[1], ARGV[1], 'PX', tonumber(ARGV[2]))
return 1
"#;

const DEL_IF_EQ_LUA: &str = r#"
if redis.call('GET', KEYS[1]) == ARGV[1] then
  return redis.call('DEL', KEYS[1])
end
return 0
"#;

#[derive(Clone, Debug)]
pub struct L2KeyVersion {
    pub rkey: String,
    pub version_keys: Vec<String>,
    pub expected_versions: Vec<String>,
}

fn invalidate_key_with_gen_script() -> &'static redis::Script {
    static SCRIPT: OnceLock<redis::Script> = OnceLock::new();
    SCRIPT.get_or_init(|| redis::Script::new(INVALIDATE_KEY_WITH_GEN_LUA))
}

fn set_if_gen_script() -> &'static redis::Script {
    static SCRIPT: OnceLock<redis::Script> = OnceLock::new();
    SCRIPT.get_or_init(|| redis::Script::new(SET_IF_GEN_LUA))
}

fn del_if_eq_script() -> &'static redis::Script {
    static SCRIPT: OnceLock<redis::Script> = OnceLock::new();
    SCRIPT.get_or_init(|| redis::Script::new(DEL_IF_EQ_LUA))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckedSetOutcome {
    Written,
    StaleGeneration,
    RedisUnavailable,
}

static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

fn generate_instance_id() -> String {
    let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("gw-{:x}-{:08x}-{seq}", std::process::id(), nanos)
}

#[derive(Clone, Debug)]
struct L1Entry {
    payload: Arc<String>,
    expires_at: Option<Instant>,
    write_seq: u64,
    write_token: Option<String>,
}

#[derive(Debug)]
struct BoundedTokenSet {
    max_items: usize,
    set: HashSet<String>,
    order: VecDeque<String>,
    evictions: u64,
}

impl BoundedTokenSet {
    fn new(max_items: usize) -> Self {
        Self {
            max_items: max_items.max(1),
            set: HashSet::new(),
            order: VecDeque::new(),
            evictions: 0,
        }
    }

    fn insert(&mut self, token: &str) {
        if token.is_empty() || self.set.contains(token) {
            return;
        }
        while self.order.len() >= self.max_items {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
                self.evictions = self.evictions.wrapping_add(1);
            }
        }
        let owned = token.to_string();
        self.set.insert(owned.clone());
        self.order.push_back(owned);
    }

    fn contains(&self, token: &str) -> bool {
        !token.is_empty() && self.set.contains(token)
    }

    fn evictions(&self) -> u64 {
        self.evictions
    }

    fn clear(&mut self) {
        if !self.set.is_empty() {
            self.evictions = self.evictions.wrapping_add(1);
        }
        self.set.clear();
        self.order.clear();
    }
}

struct ActiveSetOwnerGuard<'a> {
    owners: &'a DashMap<String, u64>,
    key: String,
    seq: u64,
}

impl Drop for ActiveSetOwnerGuard<'_> {
    fn drop(&mut self) {
        self.owners.remove_if(&self.key, |_, v| *v == self.seq);
    }
}

#[derive(Clone, Debug)]
struct NegEntry {
    expires_at: Instant,
}

#[derive(Clone, Copy, Debug)]
struct EpochEntry {
    confirmed_epoch: u64,
    speculative_epoch: Option<u64>,
    pending_redis_bump: bool,
    pending_bump_seq: u64,
    synced_at: Option<Instant>,
}

impl EpochEntry {
    fn effective_epoch(&self) -> u64 {
        self.speculative_epoch
            .unwrap_or(0)
            .max(self.confirmed_epoch)
    }
}

#[derive(Clone, Debug)]
struct RedisCircuitState {
    consecutive_failures: u32,
    trip_count: u32,
    open_until: Option<Instant>,
    failure_threshold: u32,
    cooldowns: Vec<Duration>,
    had_disconnect: bool,
}

impl RedisCircuitState {
    fn new(failure_threshold: u32, cooldowns_ms: &[u64]) -> Self {
        let cooldowns: Vec<Duration> = if cooldowns_ms.is_empty() {
            DEFAULT_CIRCUIT_COOLDOWNS_MS
                .iter()
                .map(|&ms| Duration::from_millis(ms))
                .collect()
        } else {
            cooldowns_ms
                .iter()
                .map(|&ms| Duration::from_millis(ms.max(10)))
                .collect()
        };
        Self {
            consecutive_failures: 0,
            trip_count: 0,
            open_until: None,
            failure_threshold: failure_threshold.max(1),
            cooldowns,
            had_disconnect: false,
        }
    }

    fn is_open_now(&mut self, now: Instant) -> bool {
        match self.open_until {
            Some(until) if until > now => true,
            Some(_) => {
                // Cooldown elapsed: transition to half-open.
                self.open_until = None;
                false
            }
            None => false,
        }
    }

    fn remaining_cooldown(&self, now: Instant) -> Option<Duration> {
        self.open_until.and_then(|u| u.checked_duration_since(now))
    }

    /// Returns `(tripped_now, cooldown)` if this error opened/re-opened the circuit.
    fn record_failure(&mut self, now: Instant) -> Option<Duration> {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= self.failure_threshold {
            let idx = (self.trip_count as usize).min(self.cooldowns.len().saturating_sub(1));
            let cooldown = self.cooldowns[idx];
            self.trip_count = self.trip_count.saturating_add(1);
            self.open_until = Some(now + cooldown);
            self.had_disconnect = true;
            return Some(cooldown);
        }
        None
    }

    /// Returns `true` if the circuit recovered from a prior disconnect/open state.
    fn record_success(&mut self) -> bool {
        let recovered = self.had_disconnect;
        self.consecutive_failures = 0;
        self.trip_count = 0;
        self.open_until = None;
        self.had_disconnect = false;
        recovered
    }
}

type InvalidationListener = Arc<dyn Fn(&[String], Option<&str>) + Send + Sync + 'static>;
pub type RemotePayloadListener = Arc<dyn Fn(&RemoteInvalidationPayload) + Send + Sync + 'static>;

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RemoteInvalidationPayload {
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub keys: Vec<String>,
    #[serde(default)]
    pub prefixes: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub epochs: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bypass_l2_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub bypass_all_l2: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub committed_billing_ops: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aborted_write_tokens: Vec<(String, String)>,
}

fn redis_urls_equivalent(a: &str, b: &str) -> bool {
    let ta = a.trim();
    let tb = b.trim();
    if ta == tb {
        return true;
    }
    let (Ok(ia), Ok(ib)) = (ta.into_connection_info(), tb.into_connection_info()) else {
        return false;
    };
    let addr_eq = match (&ia.addr, &ib.addr) {
        (redis::ConnectionAddr::Tcp(ha, pa), redis::ConnectionAddr::Tcp(hb, pb)) => {
            ha.eq_ignore_ascii_case(hb) && pa == pb
        }
        (redis::ConnectionAddr::Unix(pa), redis::ConnectionAddr::Unix(pb)) => pa == pb,
        (
            redis::ConnectionAddr::TcpTls {
                host: ha,
                port: pa,
                insecure: ina,
                ..
            },
            redis::ConnectionAddr::TcpTls {
                host: hb,
                port: pb,
                insecure: inb,
                ..
            },
        ) => ha.eq_ignore_ascii_case(hb) && pa == pb && ina == inb,
        _ => false,
    };
    addr_eq
        && ia.redis.db == ib.redis.db
        && ia.redis.username == ib.redis.username
        && ia.redis.password == ib.redis.password
}

fn distinct_state_url(cache_url: Option<&str>, state_url: Option<&str>) -> Option<String> {
    let state = state_url.map(str::trim).filter(|s| !s.is_empty())?;
    if let Some(cache) = cache_url.map(str::trim).filter(|s| !s.is_empty()) {
        if redis_urls_equivalent(cache, state) {
            return None;
        }
    }
    Some(state.to_string())
}

struct RedisSlot {
    label: &'static str,
    url: RwLock<Option<String>>,
    conn: RwLock<Option<ConnectionManager>>,
    circuit_open_flag: AtomicBool,
    circuit: Mutex<RedisCircuitState>,
    errors: AtomicU64,
}

impl RedisSlot {
    fn new(
        label: &'static str,
        url: Option<String>,
        failure_threshold: u32,
        cooldowns_ms: &[u64],
    ) -> Self {
        Self {
            label,
            url: RwLock::new(url),
            conn: RwLock::new(None),
            circuit_open_flag: AtomicBool::new(false),
            circuit: Mutex::new(RedisCircuitState::new(failure_threshold, cooldowns_ms)),
            errors: AtomicU64::new(0),
        }
    }

    fn configured_url(&self) -> Option<String> {
        self.url.read().clone()
    }

    fn is_configured(&self) -> bool {
        self.url.read().is_some()
    }

    fn is_raw_connected(&self) -> bool {
        self.conn.read().is_some()
    }

    fn is_circuit_open(&self) -> bool {
        if !self.circuit_open_flag.load(Ordering::Acquire) {
            return false;
        }
        let mut cb = self.circuit.lock();
        let open = cb.is_open_now(Instant::now());
        if !open {
            self.circuit_open_flag.store(false, Ordering::Release);
        }
        open
    }

    fn remaining_cooldown(&self) -> Option<Duration> {
        let cb = self.circuit.lock();
        cb.remaining_cooldown(Instant::now())
    }

    fn connection(&self) -> Option<ConnectionManager> {
        if self.is_circuit_open() {
            return None;
        }
        self.conn.read().clone()
    }

    fn raw_connection(&self) -> Option<ConnectionManager> {
        self.conn.read().clone()
    }

    fn has_connection(&self) -> bool {
        !self.is_circuit_open() && self.conn.read().is_some()
    }

    fn error_count(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    fn record_success(&self) -> bool {
        let recovered = {
            let mut cb = self.circuit.lock();
            if cb.consecutive_failures == 0 && cb.open_until.is_none() && !cb.had_disconnect {
                return false;
            }
            cb.record_success()
        };
        self.circuit_open_flag.store(false, Ordering::Release);
        recovered
    }

    fn record_error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        let tripped = {
            let mut cb = self.circuit.lock();
            cb.record_failure(Instant::now())
        };
        if let Some(cooldown) = tripped {
            self.circuit_open_flag.store(true, Ordering::Release);
            tracing::warn!(
                redis_role = self.label,
                cooldown_ms = cooldown.as_millis() as u64,
                "gateway-store redis circuit breaker opened; failing open to L1 + DB"
            );
        }
    }

    async fn connect(
        &self,
        redis_url: &str,
        connect_timeout: Duration,
        command_timeout: Duration,
    ) -> Result<bool, StoreError> {
        let trimmed = redis_url.trim().to_string();
        if trimmed.is_empty() {
            return Err(StoreError::Config("empty redis_url".to_string()));
        }
        *self.url.write() = Some(trimmed.clone());

        let client =
            redis::Client::open(trimmed.as_str()).map_err(|e| StoreError::Redis(e.to_string()))?;
        let cm_cfg = ConnectionManagerConfig::new()
            .set_connection_timeout(connect_timeout)
            .set_response_timeout(command_timeout)
            .set_number_of_retries(1);

        let mgr_res = tokio::time::timeout(
            connect_timeout,
            ConnectionManager::new_with_config(client, cm_cfg),
        )
        .await;

        match mgr_res {
            Ok(Ok(mgr)) => {
                *self.conn.write() = Some(mgr);
                let recovered = {
                    let mut cb = self.circuit.lock();
                    cb.record_success()
                };
                self.circuit_open_flag.store(false, Ordering::Release);
                Ok(recovered)
            }
            Ok(Err(e)) => {
                {
                    let mut cb = self.circuit.lock();
                    cb.had_disconnect = true;
                }
                self.record_error();
                Err(StoreError::Redis(e.to_string()))
            }
            Err(_) => {
                {
                    let mut cb = self.circuit.lock();
                    cb.had_disconnect = true;
                }
                self.record_error();
                Err(StoreError::Timeout(format!(
                    "redis ({}) connect timed out after {}ms",
                    self.label,
                    connect_timeout.as_millis()
                )))
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct GatewayCacheConfig {
    pub key_prefix: String,
    pub l1_max_items: usize,
    pub neg_max_items: usize,
    pub redis_url: Option<String>,
    /// Optional dedicated stateful Redis (`redis-state`, `noeviction` + AOF) URL.
    /// When `None`, empty, or equivalent to `redis_url`, stateful keys reuse the primary
    /// `redis_url` connection with zero extra connections.
    pub redis_state_url: Option<String>,
    pub command_timeout: Duration,
    pub connect_timeout: Duration,
    pub circuit_failure_threshold: u32,
    pub circuit_cooldowns_ms: Vec<u64>,
}

impl Default for GatewayCacheConfig {
    fn default() -> Self {
        Self {
            key_prefix: DEFAULT_REDIS_KEY_PREFIX.to_string(),
            l1_max_items: DEFAULT_L1_MAX_ITEMS,
            neg_max_items: DEFAULT_NEG_MAX_ITEMS,
            redis_url: None,
            redis_state_url: None,
            command_timeout: Duration::from_millis(DEFAULT_REDIS_COMMAND_TIMEOUT_MS),
            connect_timeout: Duration::from_millis(DEFAULT_REDIS_CONNECT_TIMEOUT_MS),
            circuit_failure_threshold: DEFAULT_CIRCUIT_FAILURE_THRESHOLD,
            circuit_cooldowns_ms: DEFAULT_CIRCUIT_COOLDOWNS_MS.to_vec(),
        }
    }
}

/// Multi-tier L1 (`DashMap`) + optional L2 Redis (`ConnectionManager`) cache runtime
/// with O(1) prefix-epoch versioning, optional dual-Redis (`redis-cache` vs `redis-state`)
/// isolation with independent fail-open circuit breakers, and cross-instance
/// PG `LISTEN`/`NOTIFY` + Redis Pub/Sub invalidation byte-compatible with Node's
/// `MultiTierCacheClient`.
pub struct GatewayCache {
    instance_id: String,
    key_prefix: String,
    l1_max_items: usize,
    neg_max_items: usize,
    command_timeout: Duration,
    connect_timeout: Duration,
    circuit_failure_threshold: u32,
    circuit_cooldowns_ms: Vec<u64>,
    l1: DashMap<String, L1Entry>,
    neg_l1: DashMap<String, NegEntry>,
    epochs: DashMap<String, EpochEntry>,
    l2_skip_keys_until: DashMap<String, Instant>,
    l2_skip_all_until: Mutex<Option<Instant>>,
    cache_slot: Arc<RedisSlot>,
    /// `Some` only when a dedicated `redis_state_url` distinct from `redis_url` is configured.
    /// `None` aliases `cache_slot` (zero extra connections in single-Redis mode).
    state_slot: RwLock<Option<Arc<RedisSlot>>>,
    listeners: RwLock<Vec<InvalidationListener>>,
    remote_payload_listeners: RwLock<Vec<RemotePayloadListener>>,
    invalidations: AtomicU64,
    invalidate_epoch: Arc<AtomicU64>,
    l1_invalidation_gate: Arc<RwLock<()>>,
    l1_write_seq: AtomicU64,
    active_set_owners: DashMap<String, u64>,
    aborted_write_tokens: Mutex<BoundedTokenSet>,
    #[cfg(test)]
    fail_next_epoch_mget: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_next_prefix_flush: std::sync::atomic::AtomicBool,
}

impl GatewayCache {
    pub fn new(config: GatewayCacheConfig) -> Self {
        let key_prefix = if config.key_prefix.trim().is_empty() {
            DEFAULT_REDIS_KEY_PREFIX.to_string()
        } else {
            config.key_prefix
        };
        let configured_url = config
            .redis_url
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty());
        let configured_state_url =
            distinct_state_url(configured_url.as_deref(), config.redis_state_url.as_deref());
        let cache_slot = Arc::new(RedisSlot::new(
            "cache",
            configured_url,
            config.circuit_failure_threshold,
            &config.circuit_cooldowns_ms,
        ));
        let state_slot = configured_state_url.map(|u| {
            Arc::new(RedisSlot::new(
                "state",
                Some(u),
                config.circuit_failure_threshold,
                &config.circuit_cooldowns_ms,
            ))
        });
        Self {
            instance_id: generate_instance_id(),
            key_prefix,
            l1_max_items: config.l1_max_items.max(64),
            neg_max_items: config.neg_max_items.max(64),
            command_timeout: config.command_timeout.max(Duration::from_millis(50)),
            connect_timeout: config.connect_timeout.max(Duration::from_millis(100)),
            circuit_failure_threshold: config.circuit_failure_threshold,
            circuit_cooldowns_ms: config.circuit_cooldowns_ms,
            l1: DashMap::new(),
            neg_l1: DashMap::new(),
            epochs: DashMap::new(),
            l2_skip_keys_until: DashMap::new(),
            l2_skip_all_until: Mutex::new(None),
            cache_slot,
            state_slot: RwLock::new(state_slot),
            listeners: RwLock::new(Vec::new()),
            remote_payload_listeners: RwLock::new(Vec::new()),
            invalidations: AtomicU64::new(0),
            invalidate_epoch: Arc::new(AtomicU64::new(0)),
            l1_invalidation_gate: Arc::new(RwLock::new(())),
            l1_write_seq: AtomicU64::new(0),
            active_set_owners: DashMap::new(),
            aborted_write_tokens: Mutex::new(BoundedTokenSet::new(MAX_ABORTED_WRITE_TOKENS)),
            #[cfg(test)]
            fail_next_epoch_mget: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_next_prefix_flush: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Build a cache instance and attempt best-effort Redis connections if `redis_url`
    /// and/or a distinct `redis_state_url` are configured.
    /// Redis is fail-open: connection errors trip the disconnect marker and L1 continues operating
    /// cleanly while the background reconnect supervisor brings Redis online once available.
    pub async fn connect(config: GatewayCacheConfig) -> Self {
        let cache = Self::new(config);
        let cache_url = cache.configured_redis_url();
        let sep_state_url = cache
            .state_slot
            .read()
            .as_ref()
            .and_then(|s| s.configured_url());
        if let Some(url) = cache_url {
            if let Err(err) = cache.connect_redis(&url).await {
                tracing::warn!(error = %err, "gateway-store redis (cache) unavailable, continuing in L1-only mode");
            }
        }
        if let Some(state_url) = sep_state_url {
            if let Err(err) = cache.connect_state_redis(&state_url).await {
                tracing::warn!(error = %err, "gateway-store redis (state) unavailable, failing open to local buffers");
            }
        }
        cache
    }

    pub async fn connect_redis(&self, redis_url: &str) -> Result<(), StoreError> {
        let recovered = self
            .cache_slot
            .connect(redis_url, self.connect_timeout, self.command_timeout)
            .await?;
        // If a separate state slot had been configured with an equivalent URL, collapse to alias.
        let should_collapse = self
            .state_slot
            .read()
            .as_ref()
            .and_then(|s| s.configured_url())
            .is_some_and(|su| redis_urls_equivalent(&su, redis_url));
        if should_collapse {
            *self.state_slot.write() = None;
        }
        if recovered {
            self.invalidate_all_after_reconnect("redis_reconnect");
        }
        Ok(())
    }

    /// Connect (or reconnect) the dedicated stateful Redis (`redis-state`).
    /// When `redis_url` is equivalent to the primary cache Redis URL, aliases the primary
    /// connection with zero extra sockets.
    pub async fn connect_state_redis(&self, redis_url: &str) -> Result<(), StoreError> {
        let trimmed = redis_url.trim();
        if trimmed.is_empty() {
            return Err(StoreError::Config("empty redis_state_url".to_string()));
        }
        if self
            .cache_slot
            .configured_url()
            .is_some_and(|cu| redis_urls_equivalent(&cu, trimmed))
        {
            *self.state_slot.write() = None;
            if !self.cache_slot.is_raw_connected() {
                return self.connect_redis(trimmed).await;
            }
            return Ok(());
        }
        let slot = {
            let mut guard = self.state_slot.write();
            match guard.as_ref() {
                Some(existing) => Arc::clone(existing),
                None => {
                    let created = Arc::new(RedisSlot::new(
                        "state",
                        Some(trimmed.to_string()),
                        self.circuit_failure_threshold,
                        &self.circuit_cooldowns_ms,
                    ));
                    *guard = Some(Arc::clone(&created));
                    created
                }
            }
        };
        let recovered = slot
            .connect(trimmed, self.connect_timeout, self.command_timeout)
            .await?;
        if recovered {
            tracing::info!("gateway-store redis (state) recovered");
        }
        Ok(())
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn key_prefix(&self) -> &str {
        &self.key_prefix
    }

    pub fn invalidation_channel(&self) -> String {
        format!("{}invalidation", self.key_prefix)
    }

    pub fn command_timeout(&self) -> Duration {
        self.command_timeout
    }

    pub fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    fn separate_state_slot(&self) -> Option<Arc<RedisSlot>> {
        self.state_slot.read().clone()
    }

    /// Returns `true` when `redis_state_url` is configured to a distinct Redis instance/db
    /// separate from the primary cache `redis_url`.
    pub fn has_separate_state_redis(&self) -> bool {
        self.state_slot.read().is_some()
    }

    pub fn configured_redis_url(&self) -> Option<String> {
        self.cache_slot.configured_url()
    }

    pub fn configured_state_redis_url(&self) -> Option<String> {
        if let Some(slot) = self.separate_state_slot() {
            slot.configured_url()
        } else {
            self.cache_slot.configured_url()
        }
    }

    pub fn is_redis_configured(&self) -> bool {
        self.cache_slot.is_configured()
    }

    pub fn is_state_redis_configured(&self) -> bool {
        if let Some(slot) = self.separate_state_slot() {
            slot.is_configured()
        } else {
            self.cache_slot.is_configured()
        }
    }

    pub fn is_redis_raw_connected(&self) -> bool {
        self.cache_slot.is_raw_connected()
    }

    pub fn is_state_redis_raw_connected(&self) -> bool {
        if let Some(slot) = self.separate_state_slot() {
            slot.is_raw_connected()
        } else {
            self.cache_slot.is_raw_connected()
        }
    }

    /// Returns `true` while the primary cache Redis fail-open circuit breaker is open.
    /// Fast path is a single atomic load (~1ns) when healthy.
    pub fn is_redis_circuit_open(&self) -> bool {
        self.cache_slot.is_circuit_open()
    }

    /// Returns `true` while the stateful Redis fail-open circuit breaker is open.
    /// Aliases `is_redis_circuit_open()` when running in single-Redis mode.
    pub fn is_state_redis_circuit_open(&self) -> bool {
        if let Some(slot) = self.separate_state_slot() {
            slot.is_circuit_open()
        } else {
            self.cache_slot.is_circuit_open()
        }
    }

    pub fn circuit_remaining_cooldown(&self) -> Option<Duration> {
        self.cache_slot.remaining_cooldown()
    }

    pub fn state_circuit_remaining_cooldown(&self) -> Option<Duration> {
        if let Some(slot) = self.separate_state_slot() {
            slot.remaining_cooldown()
        } else {
            self.cache_slot.remaining_cooldown()
        }
    }

    /// Return the primary cache Redis `ConnectionManager` for hot-path operations, or `None`
    /// immediately (0µs) when Redis is unconfigured or the fail-open circuit breaker is open.
    pub fn redis_connection(&self) -> Option<ConnectionManager> {
        self.cache_slot.connection()
    }

    /// Return the stateful Redis (`redis-state`) `ConnectionManager` for durable/stateful keys
    /// (`billing:keyusage:*`, `conc:*`, `live:sess:conc:*`). Automatically aliases the primary
    /// `redis_connection()` in single-Redis mode (zero extra connections).
    pub fn state_redis_connection(&self) -> Option<ConnectionManager> {
        if let Some(slot) = self.separate_state_slot() {
            slot.connection()
        } else {
            self.cache_slot.connection()
        }
    }

    /// Return the underlying cache `ConnectionManager` bypassing circuit-open gating (for health probes).
    pub fn raw_redis_connection(&self) -> Option<ConnectionManager> {
        self.cache_slot.raw_connection()
    }

    /// Return the underlying state `ConnectionManager` bypassing circuit-open gating (for health probes).
    pub fn raw_state_redis_connection(&self) -> Option<ConnectionManager> {
        if let Some(slot) = self.separate_state_slot() {
            slot.raw_connection()
        } else {
            self.cache_slot.raw_connection()
        }
    }

    pub fn has_redis(&self) -> bool {
        self.cache_slot.has_connection()
    }

    pub fn has_state_redis(&self) -> bool {
        if let Some(slot) = self.separate_state_slot() {
            slot.has_connection()
        } else {
            self.cache_slot.has_connection()
        }
    }

    pub fn redis_key(&self, key: &str) -> String {
        format!("{}{}", self.key_prefix, key)
    }

    pub fn epoch_redis_key(&self, prefix: &str) -> String {
        format!("{}epoch:{}", self.key_prefix, prefix)
    }

    pub fn register_listener<F>(&self, f: F)
    where
        F: Fn(&[String], Option<&str>) + Send + Sync + 'static,
    {
        self.listeners.write().push(Arc::new(f));
    }

    pub fn register_remote_payload_listener<F>(&self, f: F)
    where
        F: Fn(&RemoteInvalidationPayload) + Send + Sync + 'static,
    {
        self.remote_payload_listeners.write().push(Arc::new(f));
    }

    pub fn invalidate_epoch(&self) -> u64 {
        self.invalidate_epoch.load(Ordering::Acquire)
    }

    pub fn l1_len(&self) -> usize {
        self.l1.len()
    }

    pub fn neg_l1_len(&self) -> usize {
        self.neg_l1.len()
    }

    pub fn invalidation_count(&self) -> u64 {
        self.invalidations.load(Ordering::Relaxed)
    }

    pub fn l2_error_count(&self) -> u64 {
        self.cache_slot.error_count()
    }

    pub fn state_l2_error_count(&self) -> u64 {
        if let Some(slot) = self.separate_state_slot() {
            slot.error_count()
        } else {
            self.cache_slot.error_count()
        }
    }

    pub fn record_l2_success(&self) {
        if self.cache_slot.record_success() {
            tracing::info!("gateway-store redis (cache) recovered, closing circuit breaker");
            self.invalidate_all_after_reconnect("redis_recovered");
        }
    }

    pub fn record_l2_error(&self) {
        self.cache_slot.record_error();
    }

    pub fn record_state_l2_success(&self) {
        if let Some(slot) = self.separate_state_slot() {
            if slot.record_success() {
                tracing::info!("gateway-store redis (state) recovered, closing circuit breaker");
            }
        } else {
            self.record_l2_success();
        }
    }

    pub fn record_state_l2_error(&self) {
        if let Some(slot) = self.separate_state_slot() {
            slot.record_error();
        } else {
            self.record_l2_error();
        }
    }

    /// Execute any cache Redis async command under `self.command_timeout` with automatic
    /// circuit-breaker accounting. Returns `None` on timeout or Redis error (fail-open).
    pub async fn redis_op<T, Fut>(&self, fut: Fut) -> Option<T>
    where
        Fut: Future<Output = Result<T, redis::RedisError>>,
    {
        match tokio::time::timeout(self.command_timeout, fut).await {
            Ok(Ok(val)) => {
                self.record_l2_success();
                Some(val)
            }
            Ok(Err(_)) | Err(_) => {
                self.record_l2_error();
                None
            }
        }
    }

    /// Execute any stateful Redis (`redis-state`) async command under `self.command_timeout`
    /// with independent circuit-breaker accounting (or primary cache circuit when aliased).
    pub async fn state_redis_op<T, Fut>(&self, fut: Fut) -> Option<T>
    where
        Fut: Future<Output = Result<T, redis::RedisError>>,
    {
        match tokio::time::timeout(self.command_timeout, fut).await {
            Ok(Ok(val)) => {
                self.record_state_l2_success();
                Some(val)
            }
            Ok(Err(_)) | Err(_) => {
                self.record_state_l2_error();
                None
            }
        }
    }

    /// Clear all L1 caches, reset epoch sync timestamps, and broadcast `ALL_CACHE_PREFIXES`
    /// to local listeners after a Redis / PG-NOTIFY reconnect so no stale entries survive a partition.
    pub fn invalidate_all_after_reconnect(&self, reason: &str) -> usize {
        let mut removed = {
            let _g = self.l1_invalidation_gate.write();
            self.invalidate_epoch.fetch_add(1, Ordering::AcqRel);
            let n = self.l1.len() + self.neg_l1.len();
            self.l1.clear();
            self.neg_l1.clear();
            self.aborted_write_tokens.lock().clear();
            for mut entry in self.epochs.iter_mut() {
                entry.synced_at = None;
            }
            n
        };
        let all_prefixes: Vec<String> = ALL_CACHE_PREFIXES
            .iter()
            .map(|p| (*p).to_string())
            .collect();
        removed += self.invalidate_prefixes(&all_prefixes, Some(reason));
        removed
    }

    /// Apply a remote cross-instance invalidation message received from PG `LISTEN vm2api_cache_invalidate`
    /// or Redis Pub/Sub `{key_prefix}invalidation`.
    ///
    /// Wire format matches `src/lib/cache/cache-client.mjs`:
    /// `{"origin":"<id>","prefixes":["apikey:",...],"keys":[...],"epochs":{"apikey:":3}}`.
    /// Self-origin messages (`origin == self.instance_id`) are ignored.
    pub fn apply_remote_invalidation(&self, raw_json: &str) -> usize {
        let Ok(mut payload) = serde_json::from_str::<RemoteInvalidationPayload>(raw_json) else {
            return 0;
        };
        if payload.origin.as_deref() == Some(self.instance_id.as_str()) {
            return 0;
        }

        let clean_keys: Vec<String> = payload
            .keys
            .drain(..)
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        let clean_prefixes: Vec<String> = payload
            .prefixes
            .drain(..)
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        let clean_bypass_keys: Vec<String> = payload
            .bypass_l2_keys
            .drain(..)
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        let clean_aborted_tokens: Vec<(String, String)> = payload
            .aborted_write_tokens
            .drain(..)
            .filter_map(|(k, tok)| {
                let ck = k.trim().to_string();
                let ctok = tok.trim().to_string();
                (!ck.is_empty() && !ctok.is_empty()).then_some((ck, ctok))
            })
            .collect();
        payload.keys = clean_keys.clone();
        payload.prefixes = clean_prefixes.clone();
        payload.bypass_l2_keys = clean_bypass_keys.clone();
        payload.aborted_write_tokens = clean_aborted_tokens.clone();

        if clean_keys.is_empty()
            && clean_prefixes.is_empty()
            && payload.epochs.is_empty()
            && clean_bypass_keys.is_empty()
            && !payload.bypass_all_l2
            && payload.committed_billing_ops.is_empty()
            && clean_aborted_tokens.is_empty()
        {
            return 0;
        }

        if clean_keys.is_empty()
            && clean_prefixes.is_empty()
            && payload.epochs.is_empty()
            && clean_bypass_keys.is_empty()
            && !payload.bypass_all_l2
            && payload.committed_billing_ops.is_empty()
        {
            let mut removed = 0usize;
            {
                let _g = self.l1_invalidation_gate.write();
                for (k, tok) in &clean_aborted_tokens {
                    self.record_aborted_write_token(tok);
                    if self
                        .l1
                        .remove_if(k, |_, cur| cur.write_token.as_deref() == Some(tok.as_str()))
                        .is_some()
                    {
                        removed += 1;
                    }
                }
            }
            let payload_listeners = self.remote_payload_listeners.read().clone();
            for listener in payload_listeners {
                listener(&payload);
            }
            return removed;
        }

        let mut removed = 0usize;
        {
            let _g = self.l1_invalidation_gate.write();
            self.invalidate_epoch.fetch_add(1, Ordering::AcqRel);
            for (k, tok) in &clean_aborted_tokens {
                self.record_aborted_write_token(tok);
                if self
                    .l1
                    .remove_if(k, |_, cur| cur.write_token.as_deref() == Some(tok.as_str()))
                    .is_some()
                {
                    removed += 1;
                }
            }
            for k in clean_keys.iter().chain(clean_bypass_keys.iter()) {
                if self.l1.remove(k).is_some() {
                    removed += 1;
                }
                if self.neg_l1.remove(k).is_some() {
                    removed += 1;
                }
                if let Some(hash) = k.strip_prefix("apikey:auth:") {
                    if self.neg_l1.remove(hash).is_some() {
                        removed += 1;
                    }
                }
            }
            for p in &clean_prefixes {
                removed += self.evict_l1_by_prefix(p);
            }
            if payload.bypass_all_l2 {
                removed += self.evict_l1_by_prefix("apikey:");
            }

            let now = Instant::now();
            for k in &clean_bypass_keys {
                self.mark_key_l2_skipped(k, DEFAULT_L2_SKIP_TTL);
            }
            let mut applied_epoch_prefixes: BTreeSet<&str> = BTreeSet::new();
            if !payload.epochs.is_empty() {
                for (p, &ep) in &payload.epochs {
                    if p.is_empty() {
                        continue;
                    }
                    if ep > 0 {
                        applied_epoch_prefixes.insert(p.as_str());
                    }
                    self.epochs
                        .entry(p.clone())
                        .and_modify(|cur| {
                            if ep > cur.confirmed_epoch {
                                cur.confirmed_epoch = ep;
                                if !cur.pending_redis_bump {
                                    cur.speculative_epoch = None;
                                    cur.synced_at = Some(now);
                                }
                            } else if ep == cur.confirmed_epoch
                                && !cur.pending_redis_bump
                                && cur.speculative_epoch.is_none()
                                && cur.synced_at.is_some()
                            {
                                cur.synced_at = Some(now);
                            }
                        })
                        .or_insert(EpochEntry {
                            confirmed_epoch: ep,
                            speculative_epoch: None,
                            pending_redis_bump: false,
                            pending_bump_seq: 0,
                            synced_at: Some(now),
                        });
                }
            }
            for p in &clean_prefixes {
                if applied_epoch_prefixes.contains(p.as_str()) {
                    continue;
                }
                if let Some(mut entry) = self.epochs.get_mut(p) {
                    entry.synced_at = None;
                }
            }
            if payload.bypass_all_l2 && self.is_redis_configured() {
                if clean_prefixes.is_empty() {
                    *self.l2_skip_all_until.lock() = Some(now + DEFAULT_L2_SKIP_TTL);
                } else {
                    for p in &clean_prefixes {
                        let (evicted, _) = self.invalidate_prefix_local(p, true);
                        removed += evicted;
                    }
                }
            }
        }

        let mut listener_prefixes: BTreeSet<String> = clean_prefixes.into_iter().collect();
        for k in clean_keys.iter().chain(clean_bypass_keys.iter()) {
            for auto_p in Self::extract_key_prefixes(k, &[]) {
                listener_prefixes.insert(auto_p);
            }
        }
        let notify_list: Vec<String> = listener_prefixes.into_iter().collect();

        self.invalidations.fetch_add(1, Ordering::Relaxed);
        if !notify_list.is_empty() {
            let listeners = self.listeners.read().clone();
            for listener in listeners {
                listener(&notify_list, Some("remote_invalidation"));
            }
        }
        let payload_listeners = self.remote_payload_listeners.read().clone();
        for listener in payload_listeners {
            listener(&payload);
        }
        removed
    }

    /// Broadcast an invalidation event to peer instances (including Node control plane):
    /// publishes to Redis `{key_prefix}invalidation` when Redis is available, or falls back
    /// to PostgreSQL `SELECT pg_notify('vm2api_cache_invalidate', $1)` when PG is configured.
    pub async fn publish_invalidation(&self, prefixes: &[String], db: Option<&StoreDatabase>) {
        self.publish_invalidation_with_keys(&[], prefixes, db).await;
    }

    pub async fn publish_invalidation_with_keys(
        &self,
        keys: &[String],
        prefixes: &[String],
        db: Option<&StoreDatabase>,
    ) {
        self.publish_invalidation_payload(keys, prefixes, &[], false, &[], db)
            .await;
    }

    pub async fn publish_invalidation_payload(
        &self,
        keys: &[String],
        prefixes: &[String],
        bypass_l2_keys: &[String],
        bypass_all_l2: bool,
        committed_billing_ops: &[(String, String)],
        db: Option<&StoreDatabase>,
    ) {
        let clean_keys: Vec<String> = keys
            .iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        let clean_prefixes: Vec<String> = prefixes
            .iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        let clean_bypass_keys: Vec<String> = bypass_l2_keys
            .iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        if clean_keys.is_empty()
            && clean_prefixes.is_empty()
            && clean_bypass_keys.is_empty()
            && !bypass_all_l2
            && committed_billing_ops.is_empty()
        {
            return;
        }

        let mut epochs = BTreeMap::new();
        for p in &clean_prefixes {
            if let Some(entry) = self.epochs.get(p) {
                if entry.confirmed_epoch > 0
                    && !entry.pending_redis_bump
                    && entry.speculative_epoch.is_none()
                {
                    epochs.insert(p.clone(), entry.confirmed_epoch);
                }
            }
        }

        let mut payload = RemoteInvalidationPayload {
            origin: Some(self.instance_id.clone()),
            keys: clean_keys,
            prefixes: clean_prefixes,
            epochs,
            bypass_l2_keys: clean_bypass_keys.clone(),
            bypass_all_l2,
            committed_billing_ops: committed_billing_ops.to_vec(),
            aborted_write_tokens: Vec::new(),
        };
        let Ok(msg) = serde_json::to_string(&payload) else {
            return;
        };

        let mut published_redis = false;
        if let Some(mut conn) = self.redis_connection() {
            let channel = self.invalidation_channel();
            let pub_res: Option<i64> = self
                .redis_op(async {
                    redis::cmd("PUBLISH")
                        .arg(&channel)
                        .arg(&msg)
                        .query_async(&mut conn)
                        .await
                })
                .await;
            published_redis = pub_res.is_some();
        }
        // Only skip PG NOTIFY when Redis PUBLISH succeeded AND no L2 bypass needs reliable cross-worker propagation.
        if published_redis && clean_bypass_keys.is_empty() && !bypass_all_l2 {
            return;
        }

        if let Some(StoreDatabase::Postgres(pool)) = db {
            let pg_msg = if msg.len() < PG_NOTIFY_MAX_PAYLOAD_BYTES {
                Some(msg)
            } else {
                payload.committed_billing_ops.clear();
                serde_json::to_string(&payload)
                    .ok()
                    .filter(|s| s.len() < PG_NOTIFY_MAX_PAYLOAD_BYTES)
                    .or_else(|| {
                        let compact = RemoteInvalidationPayload {
                            origin: Some(self.instance_id.clone()),
                            keys: Vec::new(),
                            prefixes: if payload.prefixes.is_empty() {
                                vec!["apikey:".to_string(), "apikey:auth:".to_string()]
                            } else {
                                payload.prefixes.clone()
                            },
                            epochs: BTreeMap::new(),
                            bypass_l2_keys: Vec::new(),
                            bypass_all_l2: bypass_all_l2 || !clean_bypass_keys.is_empty(),
                            committed_billing_ops: Vec::new(),
                            aborted_write_tokens: Vec::new(),
                        };
                        serde_json::to_string(&compact)
                            .ok()
                            .filter(|s| s.len() < PG_NOTIFY_MAX_PAYLOAD_BYTES)
                    })
            };
            if let Some(pg_msg) = pg_msg {
                if let Ok(client) = pool.get().await {
                    let _ = client
                        .execute("SELECT pg_notify($1, $2)", &[&PG_NOTIFY_CHANNEL, &pg_msg])
                        .await;
                }
            }
        }
    }

    /// Extract hierarchical colon-delimited prefixes (up to depth 3) plus explicit prefixes.
    /// Matches `MultiTierCacheClient._extractKeyPrefixes`.
    pub fn extract_key_prefixes(key: &str, extra_prefixes: &[&str]) -> Vec<String> {
        let mut out = BTreeSet::new();
        let bytes = key.as_bytes();
        let mut depth = 0usize;
        for (i, &b) in bytes.iter().enumerate() {
            if b == b':' {
                out.insert(key[..=i].to_string());
                depth += 1;
                if depth >= MAX_AUTO_PREFIX_DEPTH {
                    break;
                }
            }
        }
        for p in extra_prefixes {
            if !p.is_empty() {
                out.insert((*p).to_string());
            }
        }
        out.into_iter().collect()
    }

    /// Compute the 10-hex-char SHA-1 prefix-epoch tag for `key`, matching Node's
    /// `_computeEpochTag`.
    pub fn compute_epoch_tag_local(&self, key: &str, extra_prefixes: &[&str]) -> String {
        let prefixes = Self::extract_key_prefixes(key, extra_prefixes);
        if prefixes.is_empty() {
            return String::new();
        }
        let mut active = Vec::new();
        for p in prefixes {
            let ep = self
                .epochs
                .get(&p)
                .map(|e| e.effective_epoch())
                .unwrap_or(0);
            if ep > 0 {
                active.push(format!("{p}={ep}"));
            }
        }
        if active.is_empty() {
            return String::new();
        }
        let joined = active.join("|");
        sha1_hex(joined.as_bytes())[..10].to_string()
    }

    fn merge_synced_epochs(
        &self,
        updates: impl IntoIterator<Item = (String, u64)>,
        inv_ep_before: u64,
        fetched_at: Instant,
    ) {
        let _g = self.l1_invalidation_gate.write();
        let same_inv_epoch = self.invalidate_epoch.load(Ordering::Acquire) == inv_ep_before;
        let synced_at = same_inv_epoch.then_some(fetched_at);
        for (prefix, ep) in updates {
            self.epochs
                .entry(prefix)
                .and_modify(|cur| {
                    if ep > cur.confirmed_epoch {
                        cur.confirmed_epoch = ep;
                        if !cur.pending_redis_bump {
                            cur.speculative_epoch = None;
                            cur.synced_at = synced_at;
                        } else {
                            cur.synced_at = None;
                        }
                    } else if ep == cur.confirmed_epoch && same_inv_epoch && !cur.pending_redis_bump
                    {
                        cur.speculative_epoch = None;
                        cur.synced_at = Some(fetched_at);
                    }
                })
                .or_insert(EpochEntry {
                    confirmed_epoch: ep,
                    speculative_epoch: None,
                    pending_redis_bump: false,
                    pending_bump_seq: 0,
                    synced_at,
                });
        }
    }

    fn mark_key_l2_skipped(&self, key: &str, ttl: Duration) {
        if !key.is_empty() && !ttl.is_zero() {
            self.l2_skip_keys_until
                .insert(key.to_string(), Instant::now() + ttl);
        }
    }

    fn is_key_l2_skipped(&self, key: &str) -> bool {
        self.is_key_l2_skipped_with_before_cleanup_hook(key, || {})
    }

    fn is_key_l2_skipped_with_before_cleanup_hook<F: FnOnce()>(
        &self,
        key: &str,
        before_cleanup: F,
    ) -> bool {
        let now = Instant::now();
        {
            let mut global = self.l2_skip_all_until.lock();
            if let Some(exp) = *global {
                if exp > now {
                    return true;
                }
                *global = None;
            }
        }
        if let Some(exp) = self.l2_skip_keys_until.get(key) {
            if *exp > now {
                return true;
            }
            drop(exp);
            before_cleanup();
            let removed = self
                .l2_skip_keys_until
                .remove_if(key, |_, current_exp| *current_exp <= Instant::now());
            if removed.is_none()
                && self
                    .l2_skip_keys_until
                    .get(key)
                    .is_some_and(|e| *e > Instant::now())
            {
                return true;
            }
        }
        false
    }

    /// Caller must hold `l1_invalidation_gate` write guard.
    fn complete_pending_prefix_bump(
        &self,
        prefix: &str,
        ep_u64: u64,
        now: Instant,
        seq_before: u64,
        same_inv_epoch: bool,
    ) -> (bool, bool) {
        let mut res = (true, true);
        self.epochs
            .entry(prefix.to_string())
            .and_modify(|cur| {
                if cur.pending_redis_bump && cur.pending_bump_seq == seq_before {
                    cur.confirmed_epoch = cur.confirmed_epoch.max(ep_u64);
                    cur.speculative_epoch = None;
                    cur.pending_redis_bump = false;
                    cur.synced_at = same_inv_epoch.then_some(now);
                    res = (true, true);
                } else if cur.pending_redis_bump {
                    cur.confirmed_epoch = cur.confirmed_epoch.max(ep_u64);
                    cur.speculative_epoch =
                        Some(cur.effective_epoch().max(ep_u64.saturating_add(1)));
                    cur.synced_at = None;
                    res = (false, true);
                } else {
                    let prev_confirmed = cur.confirmed_epoch;
                    let next_confirmed = prev_confirmed.max(ep_u64);
                    let advanced = next_confirmed > prev_confirmed;
                    cur.confirmed_epoch = next_confirmed;
                    cur.speculative_epoch = None;
                    cur.pending_redis_bump = false;
                    if advanced && same_inv_epoch && cur.synced_at.is_some() {
                        cur.synced_at = Some(now);
                    }
                    res = (true, advanced);
                }
            })
            .or_insert(EpochEntry {
                confirmed_epoch: ep_u64,
                speculative_epoch: None,
                pending_redis_bump: false,
                pending_bump_seq: seq_before,
                synced_at: same_inv_epoch.then_some(now),
            });
        res
    }

    async fn flush_pending_prefix_bumps(&self, prefixes: &[String]) -> bool {
        self.flush_pending_prefix_bumps_with_hook(prefixes, || async {})
            .await
            .0
    }

    async fn flush_pending_prefix_bumps_counting(&self, prefixes: &[String]) -> (bool, u64) {
        self.flush_pending_prefix_bumps_with_hook(prefixes, || async {})
            .await
    }

    async fn flush_pending_prefix_bumps_with_hook<F, Fut>(
        &self,
        prefixes: &[String],
        before_state_update: F,
    ) -> (bool, u64)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        if !self.is_redis_configured() || prefixes.is_empty() {
            return (true, 0);
        }
        let (pending, inv_ep_before): (Vec<(String, u64)>, u64) = {
            let _g = self.l1_invalidation_gate.read();
            let mut seen = BTreeSet::new();
            let list = prefixes
                .iter()
                .filter(|p| !p.is_empty() && seen.insert((*p).clone()))
                .filter_map(|p| {
                    self.epochs
                        .get(p.as_str())
                        .filter(|e| e.pending_redis_bump)
                        .map(|e| (p.clone(), e.pending_bump_seq))
                })
                .collect();
            (list, self.invalidate_epoch.load(Ordering::Acquire))
        };
        if pending.is_empty() {
            return (true, 0);
        }
        #[cfg(test)]
        if self.fail_next_prefix_flush.swap(false, Ordering::AcqRel) {
            return (false, 0);
        }
        let Some(mut conn) = self.redis_connection() else {
            return (false, 0);
        };
        let mut pipe = redis::pipe();
        for (p, _) in &pending {
            pipe.cmd("INCR").arg(self.epoch_redis_key(p));
        }
        let vals: Option<Vec<i64>> = self
            .redis_op(async { pipe.query_async(&mut conn).await })
            .await;
        let Some(vals) = vals.filter(|v| v.len() == pending.len()) else {
            return (false, 0);
        };
        before_state_update().await;
        let now = Instant::now();
        let _g = self.l1_invalidation_gate.write();
        let same_inv_epoch = self.invalidate_epoch.load(Ordering::Acquire) == inv_ep_before;
        let mut all_cleared = true;
        let mut any_evict = false;
        for ((p, seq_before), ep) in pending.into_iter().zip(vals.into_iter()) {
            let ep_u64 = ep.max(1) as u64;
            let (cleared, should_evict) =
                self.complete_pending_prefix_bump(&p, ep_u64, now, seq_before, same_inv_epoch);
            if !cleared {
                all_cleared = false;
            }
            if should_evict {
                any_evict = true;
                let _ = self.evict_l1_by_prefix(&p);
            }
        }
        let self_bumps = if any_evict {
            self.invalidate_epoch.fetch_add(1, Ordering::AcqRel);
            1
        } else {
            0
        };
        (all_cleared, self_bumps)
    }

    async fn sync_epochs_from_redis(&self, prefixes: &[String]) -> bool {
        if !self.is_redis_configured() {
            return true;
        }
        if !self.flush_pending_prefix_bumps(prefixes).await {
            return false;
        }
        if prefixes.is_empty() {
            return true;
        }
        let now = Instant::now();
        let ttl = Duration::from_millis(EPOCH_SYNC_TTL_MS);
        let stale: Vec<String> = prefixes
            .iter()
            .filter(|p| {
                self.epochs
                    .get(p.as_str())
                    .and_then(|e| e.synced_at)
                    .map(|synced| now.saturating_duration_since(synced) >= ttl)
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        if stale.is_empty() {
            return true;
        }
        let Some(mut conn) = self.redis_connection() else {
            return false;
        };
        #[cfg(test)]
        if self.fail_next_epoch_mget.swap(false, Ordering::AcqRel) {
            return false;
        }
        let inv_ep_before = self.invalidate_epoch.load(Ordering::Acquire);
        let redis_keys: Vec<String> = stale.iter().map(|p| self.epoch_redis_key(p)).collect();
        let vals: Option<Vec<Option<String>>> = self
            .redis_op(async {
                redis::cmd("MGET")
                    .arg(&redis_keys)
                    .query_async(&mut conn)
                    .await
            })
            .await;
        let Some(vals) = vals.filter(|v| v.len() == stale.len()) else {
            return false;
        };
        let fetched_at = Instant::now();
        self.merge_synced_epochs(
            stale.into_iter().zip(vals.into_iter().map(|raw| {
                raw.as_deref()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0)
            })),
            inv_ep_before,
            fetched_at,
        );
        true
    }

    async fn resolve_redis_key_checked(
        &self,
        key: &str,
        extra_prefixes: &[&str],
    ) -> Option<String> {
        let prefixes = Self::extract_key_prefixes(key, extra_prefixes);
        if !self.sync_epochs_from_redis(&prefixes).await {
            return None;
        }
        let tag = self.compute_epoch_tag_local(key, extra_prefixes);
        Some(if tag.is_empty() {
            format!("{}{}", self.key_prefix, key)
        } else {
            format!("{}v:{}:{}", self.key_prefix, tag, key)
        })
    }

    pub async fn resolve_redis_key(&self, key: &str, extra_prefixes: &[&str]) -> String {
        let prefixes = Self::extract_key_prefixes(key, extra_prefixes);
        let _ = self.sync_epochs_from_redis(&prefixes).await;
        let tag = self.compute_epoch_tag_local(key, extra_prefixes);
        if tag.is_empty() {
            format!("{}{}", self.key_prefix, key)
        } else {
            format!("{}v:{}:{}", self.key_prefix, tag, key)
        }
    }

    /// Local L1 lookup returning raw JSON string.
    pub fn get_l1_raw(&self, key: &str) -> Option<Arc<String>> {
        self.get_l1_raw_with_hook(key, || {})
    }

    fn get_l1_raw_with_hook<F: FnOnce()>(
        &self,
        key: &str,
        before_lookup: F,
    ) -> Option<Arc<String>> {
        let _g = self.l1_invalidation_gate.read();
        if self.is_key_l2_skipped(key) {
            return None;
        }
        before_lookup();
        let now = Instant::now();
        if let Some(entry) = self.l1.get(key) {
            if let Some(exp) = entry.expires_at {
                if exp <= now {
                    drop(entry);
                    self.l1.remove_if(key, |_, cur| {
                        cur.expires_at.is_some_and(|e| e <= Instant::now())
                    });
                    return None;
                }
            }
            return Some(Arc::clone(&entry.payload));
        }
        None
    }

    pub fn get_l1<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let raw = self.get_l1_raw(key)?;
        serde_json::from_str(&raw).ok()
    }

    fn wrap_redis_envelope(write_token: &str, json: &str) -> String {
        format!("{WRITE_TOKEN_ENVELOPE_PREFIX}{write_token}{WRITE_TOKEN_ENVELOPE_SEP}{json}")
    }

    fn unwrap_redis_envelope(raw: &str) -> Result<(Option<String>, &str), ()> {
        if let Some(rest) = raw.strip_prefix(WRITE_TOKEN_ENVELOPE_PREFIX) {
            let sep = rest.find(WRITE_TOKEN_ENVELOPE_SEP).ok_or(())?;
            let tok = &rest[..sep];
            let write_token = (!tok.is_empty()).then(|| tok.to_string());
            return Ok((write_token, &rest[sep + 1..]));
        }
        Ok((None, raw))
    }

    fn format_write_token(&self, seq: u64) -> String {
        format!("{}:{seq}", self.instance_id)
    }

    fn record_aborted_write_token(&self, token: &str) {
        self.aborted_write_tokens.lock().insert(token);
    }

    fn next_l1_write_seq(&self) -> u64 {
        self.l1_write_seq
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    /// Caller must hold `l1_invalidation_gate` write guard.
    fn set_l1_raw_locked(
        &self,
        key: String,
        payload: String,
        ttl: Duration,
        owner_seq: Option<u64>,
        write_token: Option<String>,
    ) {
        if !self.l1.contains_key(&key) && self.l1.len() >= self.l1_max_items {
            self.evict_l1_if_full();
        }
        let expires_at = if ttl.is_zero() {
            None
        } else {
            Some(Instant::now() + ttl)
        };
        let write_seq = owner_seq.unwrap_or_else(|| self.next_l1_write_seq());
        if owner_seq.is_some() {
            self.active_set_owners.insert(key.clone(), write_seq);
        } else {
            self.active_set_owners.remove(&key);
        }
        self.l1.insert(
            key,
            L1Entry {
                payload: Arc::new(payload),
                expires_at,
                write_seq,
                write_token,
            },
        );
    }

    /// Caller must hold `l1_invalidation_gate` write guard.
    fn remove_owned_l1_locked(&self, key: &str, my_seq: Option<u64>, write_token: Option<&str>) {
        self.l1.remove_if(key, |_, cur| {
            my_seq.is_some_and(|seq| cur.write_seq == seq)
                || write_token.is_some_and(|tok| cur.write_token.as_deref() == Some(tok))
        });
        if let Some(seq) = my_seq {
            self.active_set_owners.remove_if(key, |_, v| *v == seq);
        }
    }

    pub fn set_l1_raw(&self, key: impl Into<String>, payload: String, ttl: Duration) {
        let _g = self.l1_invalidation_gate.write();
        self.set_l1_raw_locked(key.into(), payload, ttl, None, None);
    }

    pub fn set_l1<T: Serialize>(&self, key: impl Into<String>, value: &T, ttl: Duration) {
        if let Ok(json) = serde_json::to_string(value) {
            self.set_l1_raw(key, json, ttl);
        }
    }

    pub fn delete_l1(&self, key: &str) -> bool {
        let _g = self.l1_invalidation_gate.write();
        self.invalidate_epoch.fetch_add(1, Ordering::AcqRel);
        self.l1.remove(key).is_some()
    }

    pub fn is_neg_cached(&self, key: &str) -> bool {
        let now = Instant::now();
        if let Some(entry) = self.neg_l1.get(key) {
            if entry.expires_at > now {
                return true;
            }
            drop(entry);
            self.neg_l1.remove(key);
        }
        false
    }

    pub fn set_neg_cached(&self, key: impl Into<String>, ttl: Duration) {
        let key = key.into();
        if !self.neg_l1.contains_key(&key) && self.neg_l1.len() >= self.neg_max_items {
            let now = Instant::now();
            let expired: Vec<String> = self
                .neg_l1
                .iter()
                .filter(|e| e.value().expires_at <= now)
                .map(|e| e.key().clone())
                .collect();
            for k in expired {
                self.neg_l1.remove(&k);
            }
            if self.neg_l1.len() >= self.neg_max_items {
                if let Some(first) = self.neg_l1.iter().next().map(|e| e.key().clone()) {
                    self.neg_l1.remove(&first);
                }
            }
        }
        self.neg_l1.insert(
            key,
            NegEntry {
                expires_at: Instant::now() + ttl,
            },
        );
    }

    pub fn delete_neg_cached(&self, key: &str) -> bool {
        self.neg_l1.remove(key).is_some()
    }

    fn evict_l1_if_full(&self) {
        let now = Instant::now();
        let expired: Vec<String> = self
            .l1
            .iter()
            .filter(|e| e.value().expires_at.map(|t| t <= now).unwrap_or(false))
            .map(|e| e.key().clone())
            .collect();
        for k in expired {
            self.l1.remove(&k);
        }
        if self.l1.len() >= self.l1_max_items {
            // Bounded drop of ~1/16th of entries to amortize eviction under load.
            let drop_count = (self.l1_max_items / 16).max(1);
            let victims: Vec<String> = self
                .l1
                .iter()
                .take(drop_count)
                .map(|e| e.key().clone())
                .collect();
            for k in victims {
                self.l1.remove(&k);
            }
        }
    }

    /// Read from L1, falling back to epoch-versioned L2 Redis with remaining PTTL backfill.
    pub async fn get<T: DeserializeOwned>(
        &self,
        key: &str,
        extra_prefixes: &[&str],
        max_l1_ttl: Duration,
    ) -> Option<T> {
        self.get_with_after_flush_hook(key, extra_prefixes, max_l1_ttl, || async {})
            .await
    }

    async fn get_with_after_flush_hook<T: DeserializeOwned, F, Fut>(
        &self,
        key: &str,
        extra_prefixes: &[&str],
        max_l1_ttl: Duration,
        after_flush: F,
    ) -> Option<T>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        self.get_with_hooks(key, extra_prefixes, max_l1_ttl, after_flush, |_, _| async {
        })
        .await
    }

    async fn get_with_hooks<T: DeserializeOwned, F1, Fut1, F2, Fut2>(
        &self,
        key: &str,
        extra_prefixes: &[&str],
        max_l1_ttl: Duration,
        after_flush: F1,
        before_l1_backfill: F2,
    ) -> Option<T>
    where
        F1: FnOnce() -> Fut1,
        Fut1: std::future::Future<Output = ()>,
        F2: FnOnce(&str, Option<&str>) -> Fut2,
        Fut2: std::future::Future<Output = ()>,
    {
        if self.is_key_l2_skipped(key) {
            return None;
        }
        if let Some(val) = self.get_l1::<T>(key) {
            return Some(val);
        }
        let prefixes = Self::extract_key_prefixes(key, extra_prefixes);
        if !self.flush_pending_prefix_bumps(&prefixes).await {
            return None;
        }
        after_flush().await;
        if self.is_key_l2_skipped(key) {
            return None;
        }
        let ep_before = self.invalidate_epoch.load(Ordering::Acquire);
        let aborted_evictions_before = self.aborted_write_tokens.lock().evictions();
        let mut conn = self.redis_connection()?;
        let rkey = self.resolve_redis_key_checked(key, extra_prefixes).await?;
        if self.invalidate_epoch.load(Ordering::Acquire) != ep_before || self.is_key_l2_skipped(key)
        {
            return None;
        }
        let pipe_res: Option<(Option<String>, i64)> = self
            .redis_op(async {
                redis::pipe()
                    .cmd("GET")
                    .arg(&rkey)
                    .cmd("PTTL")
                    .arg(&rkey)
                    .query_async(&mut conn)
                    .await
            })
            .await;
        let Some((Some(raw), pttl)) = pipe_res else {
            return None;
        };
        let Ok((write_token, payload_str)) = Self::unwrap_redis_envelope(&raw) else {
            self.record_l2_error();
            let _: Option<()> = self
                .redis_op(async { redis::cmd("DEL").arg(&rkey).query_async(&mut conn).await })
                .await;
            return None;
        };
        before_l1_backfill(payload_str, write_token.as_deref()).await;
        match serde_json::from_str::<T>(payload_str) {
            Ok(parsed) => {
                let _g = self.l1_invalidation_gate.write();
                let tokens = self.aborted_write_tokens.lock();
                if self.invalidate_epoch.load(Ordering::Acquire) != ep_before
                    || self.is_key_l2_skipped(key)
                    || tokens.evictions() != aborted_evictions_before
                    || write_token
                        .as_deref()
                        .is_some_and(|tok| tokens.contains(tok))
                {
                    return None;
                }
                drop(tokens);
                if pttl != -2 {
                    let backfill_ttl = if pttl > 0 {
                        Duration::from_millis(pttl as u64).min(max_l1_ttl)
                    } else {
                        max_l1_ttl
                    };
                    self.set_l1_raw_locked(
                        key.to_string(),
                        payload_str.to_string(),
                        backfill_ttl,
                        None,
                        write_token,
                    );
                }
                Some(parsed)
            }
            Err(_) => {
                self.record_l2_error();
                let _: Option<()> = self
                    .redis_op(async { redis::cmd("DEL").arg(&rkey).query_async(&mut conn).await })
                    .await;
                None
            }
        }
    }

    /// Write to L1 and epoch-versioned L2 Redis (if connected and circuit closed).
    pub async fn set<T: Serialize>(
        &self,
        key: &str,
        value: &T,
        l1_ttl: Duration,
        l2_ttl: Duration,
        extra_prefixes: &[&str],
    ) {
        let _ = self
            .set_checked(key, value, l1_ttl, l2_ttl, extra_prefixes)
            .await;
    }

    /// Write to L1 and epoch-versioned L2 Redis, returning `false` when L2 is configured but unreachable/errors.
    pub async fn set_checked<T: Serialize>(
        &self,
        key: &str,
        value: &T,
        l1_ttl: Duration,
        l2_ttl: Duration,
        extra_prefixes: &[&str],
    ) -> bool {
        self.set_checked_with_after_flush_hook(
            key,
            value,
            l1_ttl,
            l2_ttl,
            extra_prefixes,
            || async {},
        )
        .await
    }

    async fn set_checked_with_after_flush_hook<T: Serialize, F, Fut>(
        &self,
        key: &str,
        value: &T,
        l1_ttl: Duration,
        l2_ttl: Duration,
        extra_prefixes: &[&str],
        after_flush: F,
    ) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        self.set_checked_with_hooks(
            key,
            value,
            l1_ttl,
            l2_ttl,
            extra_prefixes,
            after_flush,
            || async {},
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn set_checked_with_hooks<T: Serialize, F1, Fut1, F2, Fut2>(
        &self,
        key: &str,
        value: &T,
        l1_ttl: Duration,
        l2_ttl: Duration,
        extra_prefixes: &[&str],
        after_flush: F1,
        after_redis_set: F2,
    ) -> bool
    where
        F1: FnOnce() -> Fut1,
        Fut1: std::future::Future<Output = ()>,
        F2: FnOnce() -> Fut2,
        Fut2: std::future::Future<Output = ()>,
    {
        let Ok(json) = serde_json::to_string(value) else {
            return false;
        };
        let my_seq = self.next_l1_write_seq();
        let write_token = self.format_write_token(my_seq);
        let _owner_guard = ActiveSetOwnerGuard {
            owners: &self.active_set_owners,
            key: key.to_string(),
            seq: my_seq,
        };
        let ep_start = {
            let _g = self.l1_invalidation_gate.write();
            if self.is_key_l2_skipped(key) {
                return false;
            }
            let ep = self.invalidate_epoch.load(Ordering::Acquire);
            self.set_l1_raw_locked(
                key.to_string(),
                json.clone(),
                l1_ttl,
                Some(my_seq),
                Some(write_token.clone()),
            );
            ep
        };
        if l2_ttl.is_zero() || !self.is_redis_configured() {
            return true;
        }
        let Some(mut conn) = self.redis_connection() else {
            return false;
        };
        let prefixes = Self::extract_key_prefixes(key, extra_prefixes);
        let (flushed_ok, self_bumps) = self.flush_pending_prefix_bumps_counting(&prefixes).await;
        after_flush().await;
        let expected_ep = ep_start.wrapping_add(self_bumps);
        if !flushed_ok {
            let _g = self.l1_invalidation_gate.write();
            if self.invalidate_epoch.load(Ordering::Acquire) != expected_ep
                || self.is_key_l2_skipped(key)
            {
                self.remove_owned_l1_locked(key, Some(my_seq), Some(&write_token));
            }
            return false;
        }
        if self.invalidate_epoch.load(Ordering::Acquire) != expected_ep
            || self.is_key_l2_skipped(key)
        {
            let _g = self.l1_invalidation_gate.write();
            self.remove_owned_l1_locked(key, Some(my_seq), Some(&write_token));
            return false;
        }
        let Some(rkey) = self.resolve_redis_key_checked(key, extra_prefixes).await else {
            let _g = self.l1_invalidation_gate.write();
            if self.invalidate_epoch.load(Ordering::Acquire) != expected_ep
                || self.is_key_l2_skipped(key)
            {
                self.remove_owned_l1_locked(key, Some(my_seq), Some(&write_token));
            }
            return false;
        };
        if self.invalidate_epoch.load(Ordering::Acquire) != expected_ep
            || self.is_key_l2_skipped(key)
        {
            let _g = self.l1_invalidation_gate.write();
            self.remove_owned_l1_locked(key, Some(my_seq), Some(&write_token));
            return false;
        }
        let px = l2_ttl.as_millis().max(1) as u64;
        let envelope = Self::wrap_redis_envelope(&write_token, &json);
        let set_res: Option<()> = self
            .redis_op(async {
                redis::cmd("SET")
                    .arg(&rkey)
                    .arg(&envelope)
                    .arg("PX")
                    .arg(px)
                    .query_async(&mut conn)
                    .await
            })
            .await;
        if set_res.is_none() {
            if self.invalidate_epoch.load(Ordering::Acquire) != expected_ep
                || self.is_key_l2_skipped(key)
            {
                self.cleanup_aborted_set_write(key, &rkey, &envelope, Some(my_seq), &write_token)
                    .await;
            }
            return false;
        }
        after_redis_set().await;
        if self.invalidate_epoch.load(Ordering::Acquire) != expected_ep
            || self.is_key_l2_skipped(key)
        {
            self.cleanup_aborted_set_write(key, &rkey, &envelope, Some(my_seq), &write_token)
                .await;
            return false;
        }
        if self_bumps > 0 {
            let need_inv = {
                let _g = self.l1_invalidation_gate.write();
                if self.invalidate_epoch.load(Ordering::Acquire) == expected_ep
                    && !self.is_key_l2_skipped(key)
                {
                    if self
                        .active_set_owners
                        .get(key)
                        .is_some_and(|v| *v == my_seq)
                    {
                        self.set_l1_raw_locked(
                            key.to_string(),
                            json.clone(),
                            l1_ttl,
                            Some(my_seq),
                            Some(write_token.clone()),
                        );
                    }
                    false
                } else {
                    true
                }
            };
            if need_inv {
                self.cleanup_aborted_set_write(key, &rkey, &envelope, Some(my_seq), &write_token)
                    .await;
                return false;
            }
        }
        true
    }

    async fn cleanup_aborted_set_write(
        &self,
        key: &str,
        rkey: &str,
        expected_envelope: &str,
        owner_seq: Option<u64>,
        write_token: &str,
    ) {
        {
            let _g = self.l1_invalidation_gate.write();
            self.record_aborted_write_token(write_token);
            self.remove_owned_l1_locked(key, owner_seq, Some(write_token));
        }
        if !rkey.is_empty() {
            if let Some(mut conn) = self.redis_connection() {
                let script = del_if_eq_script();
                let _: Option<i32> = self
                    .redis_op(async {
                        script
                            .key(rkey)
                            .arg(expected_envelope)
                            .invoke_async(&mut conn)
                            .await
                    })
                    .await;
            }
        }
        if !write_token.is_empty() {
            let abort_payload = RemoteInvalidationPayload {
                origin: Some(self.instance_id.clone()),
                keys: Vec::new(),
                prefixes: Vec::new(),
                epochs: BTreeMap::new(),
                bypass_l2_keys: Vec::new(),
                bypass_all_l2: false,
                committed_billing_ops: Vec::new(),
                aborted_write_tokens: vec![(key.to_string(), write_token.to_string())],
            };
            if let Ok(msg) = serde_json::to_string(&abort_payload) {
                if let Some(mut conn) = self.redis_connection() {
                    let channel = self.invalidation_channel();
                    let _: Option<i64> = self
                        .redis_op(async {
                            redis::cmd("PUBLISH")
                                .arg(&channel)
                                .arg(&msg)
                                .query_async(&mut conn)
                                .await
                        })
                        .await;
                }
            }
        }
        let _g = self.l1_invalidation_gate.write();
        self.remove_owned_l1_locked(key, owner_seq, Some(write_token));
    }

    fn gen_redis_key(&self, key: &str) -> String {
        format!("{}gen:{}", self.key_prefix, key)
    }

    pub async fn read_key_gen(&self, key: &str) -> Option<u64> {
        if !self.is_redis_configured() {
            return Some(0);
        }
        let Some(mut conn) = self.redis_connection() else {
            return None;
        };
        let gen_key = self.gen_redis_key(key);
        let val: Option<Option<String>> = self
            .redis_op(async { redis::cmd("GET").arg(&gen_key).query_async(&mut conn).await })
            .await;
        val.map(|opt| opt.and_then(|s| s.parse::<u64>().ok()).unwrap_or(0))
    }

    pub async fn read_key_version(
        &self,
        key: &str,
        extra_prefixes: &[&str],
    ) -> Option<L2KeyVersion> {
        self.read_key_version_with_hook(key, extra_prefixes, || async {})
            .await
    }

    async fn read_key_version_with_hook<F, Fut>(
        &self,
        key: &str,
        extra_prefixes: &[&str],
        after_mget: F,
    ) -> Option<L2KeyVersion>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        if !self.is_redis_configured() {
            return Some(L2KeyVersion {
                rkey: self.redis_key(key),
                version_keys: Vec::new(),
                expected_versions: Vec::new(),
            });
        }
        let prefixes = Self::extract_key_prefixes(key, extra_prefixes);
        if !self.flush_pending_prefix_bumps(&prefixes).await {
            return None;
        }
        let Some(mut conn) = self.redis_connection() else {
            return None;
        };
        let mut version_keys = Vec::with_capacity(1 + prefixes.len());
        version_keys.push(self.gen_redis_key(key));
        for p in &prefixes {
            version_keys.push(self.epoch_redis_key(p));
        }
        let inv_ep_before = self.invalidate_epoch.load(Ordering::Acquire);
        let vals: Option<Vec<Option<String>>> = self
            .redis_op(async {
                redis::cmd("MGET")
                    .arg(&version_keys)
                    .query_async(&mut conn)
                    .await
            })
            .await;
        let vals = vals?;
        if vals.len() != version_keys.len() {
            return None;
        }
        after_mget().await;
        let mut expected_versions = Vec::with_capacity(vals.len());
        let mut parsed_nums = Vec::with_capacity(vals.len());
        for raw in vals {
            let n = raw.and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            parsed_nums.push(n);
            expected_versions.push(n.to_string());
        }
        let fetched_at = Instant::now();
        self.merge_synced_epochs(
            prefixes
                .iter()
                .cloned()
                .zip(parsed_nums.iter().skip(1).copied()),
            inv_ep_before,
            fetched_at,
        );
        let mut active = Vec::new();
        for (p, &ep) in prefixes.iter().zip(parsed_nums.iter().skip(1)) {
            if ep > 0 {
                active.push(format!("{p}={ep}"));
            }
        }
        let rkey = if active.is_empty() {
            format!("{}{}", self.key_prefix, key)
        } else {
            let tag = &sha1_hex(active.join("|").as_bytes())[..10];
            format!("{}v:{}:{}", self.key_prefix, tag, key)
        };
        Some(L2KeyVersion {
            rkey,
            version_keys,
            expected_versions,
        })
    }

    /// Write to L1 and L2 Redis only while `invalidate_epoch` still equals `expected_epoch`.
    pub async fn set_checked_if_epoch<T: Serialize>(
        &self,
        key: &str,
        value: &T,
        l1_ttl: Duration,
        l2_ttl: Duration,
        extra_prefixes: &[&str],
        expected_epoch: u64,
    ) -> bool {
        let ver_before = self.read_key_version(key, extra_prefixes).await;
        matches!(
            self.set_checked_if_epoch_and_gen(
                key,
                value,
                l1_ttl,
                l2_ttl,
                extra_prefixes,
                expected_epoch,
                ver_before.as_ref(),
            )
            .await,
            CheckedSetOutcome::Written
        )
    }

    /// Write to L1 and L2 Redis only while local `invalidate_epoch` and Redis key/prefix generations match.
    pub async fn set_checked_if_epoch_and_gen<T: Serialize>(
        &self,
        key: &str,
        value: &T,
        l1_ttl: Duration,
        l2_ttl: Duration,
        extra_prefixes: &[&str],
        expected_epoch: u64,
        expected_version: Option<&L2KeyVersion>,
    ) -> CheckedSetOutcome {
        self.set_checked_if_epoch_and_gen_with_hook(
            key,
            value,
            l1_ttl,
            l2_ttl,
            extra_prefixes,
            expected_epoch,
            expected_version,
            || async {},
            || async {},
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn set_checked_if_epoch_and_gen_with_hook<T: Serialize, F1, Fut1, F2, Fut2>(
        &self,
        key: &str,
        value: &T,
        l1_ttl: Duration,
        l2_ttl: Duration,
        _extra_prefixes: &[&str],
        expected_epoch: u64,
        expected_version: Option<&L2KeyVersion>,
        before_eval: F1,
        after_eval: F2,
    ) -> CheckedSetOutcome
    where
        F1: FnOnce() -> Fut1,
        Fut1: std::future::Future<Output = ()>,
        F2: FnOnce() -> Fut2,
        Fut2: std::future::Future<Output = ()>,
    {
        let Ok(json) = serde_json::to_string(value) else {
            return CheckedSetOutcome::RedisUnavailable;
        };
        if l2_ttl.is_zero() || !self.has_redis() {
            let is_fresh = {
                let _g = self.l1_invalidation_gate.write();
                if self.invalidate_epoch.load(Ordering::Acquire) == expected_epoch {
                    self.set_l1_raw_locked(key.to_string(), json, l1_ttl, None, None);
                    true
                } else {
                    false
                }
            };
            if !is_fresh {
                return CheckedSetOutcome::StaleGeneration;
            }
            return if !l2_ttl.is_zero() && self.is_redis_configured() {
                CheckedSetOutcome::RedisUnavailable
            } else {
                CheckedSetOutcome::Written
            };
        }
        let Some(ver) = expected_version else {
            return CheckedSetOutcome::RedisUnavailable;
        };
        if self.invalidate_epoch.load(Ordering::Acquire) != expected_epoch {
            return CheckedSetOutcome::StaleGeneration;
        }
        let Some(mut conn) = self.redis_connection() else {
            return CheckedSetOutcome::RedisUnavailable;
        };
        before_eval().await;
        let px = l2_ttl.as_millis().max(1) as u64;
        let write_token = self.format_write_token(self.next_l1_write_seq());
        let envelope = Self::wrap_redis_envelope(&write_token, &json);
        let script = set_if_gen_script();
        let set_res: Option<i32> = self
            .redis_op(async {
                let mut inv = script.key(&ver.rkey);
                for vk in &ver.version_keys {
                    inv.key(vk);
                }
                inv.arg(&envelope).arg(px);
                for ev in &ver.expected_versions {
                    inv.arg(ev);
                }
                inv.invoke_async(&mut conn).await
            })
            .await;
        match set_res {
            Some(0) => CheckedSetOutcome::StaleGeneration,
            None => {
                if self.invalidate_epoch.load(Ordering::Acquire) != expected_epoch {
                    self.cleanup_aborted_set_write(key, &ver.rkey, &envelope, None, &write_token)
                        .await;
                }
                CheckedSetOutcome::RedisUnavailable
            }
            Some(_) => {
                after_eval().await;
                let is_fresh = {
                    let _g = self.l1_invalidation_gate.write();
                    if self.invalidate_epoch.load(Ordering::Acquire) == expected_epoch {
                        self.l2_skip_keys_until.remove(key);
                        self.set_l1_raw_locked(
                            key.to_string(),
                            json.clone(),
                            l1_ttl,
                            None,
                            Some(write_token.clone()),
                        );
                        true
                    } else {
                        false
                    }
                };
                if is_fresh {
                    CheckedSetOutcome::Written
                } else {
                    self.cleanup_aborted_set_write(key, &ver.rkey, &envelope, None, &write_token)
                        .await;
                    CheckedSetOutcome::StaleGeneration
                }
            }
        }
    }

    /// Invalidate a single exact key in L1 (positive + negative) and best-effort delete in L2 Redis.
    pub async fn invalidate_key(&self, key: &str, extra_prefixes: &[&str]) {
        let _ = self.invalidate_key_checked(key, extra_prefixes).await;
    }

    /// Invalidate a single exact key in L1 and delete in L2 Redis with generation bump,
    /// re-evicting L1 after Redis DEL so concurrent L2->L1 backfills during the DEL window cannot survive.
    pub async fn invalidate_key_checked(&self, key: &str, extra_prefixes: &[&str]) -> bool {
        self.invalidate_key_checked_with_hook(key, extra_prefixes, |_attempt| async {})
            .await
    }

    async fn invalidate_key_checked_with_hook<F, Fut>(
        &self,
        key: &str,
        extra_prefixes: &[&str],
        mut before_eval: F,
    ) -> bool
    where
        F: FnMut(usize) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        self.delete_l1(key);
        self.delete_neg_cached(key);
        if let Some(hash) = key.strip_prefix("apikey:auth:") {
            self.delete_neg_cached(hash);
        }
        let l2_ok = if !self.is_redis_configured() {
            true
        } else {
            let raw_rkey = self.redis_key(key);
            let local_tag = self.compute_epoch_tag_local(key, extra_prefixes);
            let local_rkey = if local_tag.is_empty() {
                raw_rkey.clone()
            } else {
                format!("{}v:{}:{}", self.key_prefix, local_tag, key)
            };
            let gen_key = self.gen_redis_key(key);
            let script = invalidate_key_with_gen_script();
            let mut ok = false;
            for attempt in 0..3 {
                let Some(mut conn) = self.redis_connection() else {
                    break;
                };
                let Some(ver) = self.read_key_version(key, extra_prefixes).await else {
                    break;
                };
                before_eval(attempt).await;
                let mut del_keys = Vec::with_capacity(3);
                for candidate in [&ver.rkey, &raw_rkey, &local_rkey] {
                    if !del_keys.contains(candidate) {
                        del_keys.push(candidate.clone());
                    }
                }
                let epoch_keys = &ver.version_keys[1..];
                let expected_epochs = &ver.expected_versions[1..];
                let num_del = del_keys.len();
                let inv_res: Option<i64> = self
                    .redis_op(async {
                        let mut inv = script.key(&gen_key);
                        for dk in &del_keys {
                            inv.key(dk);
                        }
                        for ek in epoch_keys {
                            inv.key(ek);
                        }
                        inv.arg(KEY_GEN_TTL_MS).arg(num_del);
                        for ee in expected_epochs {
                            inv.arg(ee);
                        }
                        inv.invoke_async(&mut conn).await
                    })
                    .await;
                match inv_res {
                    Some(g) if g >= 0 => {
                        ok = true;
                        break;
                    }
                    Some(_) => continue,
                    None => break,
                }
            }
            ok
        };
        // Second L1 eviction + skip-state update atomically under l1_invalidation_gate.
        {
            let _g = self.l1_invalidation_gate.write();
            self.invalidate_epoch.fetch_add(1, Ordering::AcqRel);
            if self.is_redis_configured() {
                if l2_ok {
                    self.l2_skip_keys_until.remove(key);
                } else {
                    self.mark_key_l2_skipped(key, DEFAULT_L2_SKIP_TTL);
                }
            }
            self.l1.remove(key);
        }
        self.delete_neg_cached(key);
        if let Some(hash) = key.strip_prefix("apikey:auth:") {
            self.delete_neg_cached(hash);
        }
        self.invalidations.fetch_add(1, Ordering::Relaxed);
        l2_ok
    }

    /// Async prefix invalidation: bumps local & Redis prefix epochs (`INCR vm2api:epoch:<prefix>`),
    /// evicts matching L1 entries, and notifies all registered listeners.
    pub async fn invalidate_prefixes_async(
        &self,
        prefixes: &[String],
        reason: Option<&str>,
    ) -> usize {
        self.invalidate_prefixes_async_checked(prefixes, reason)
            .await
            .0
    }

    /// Async prefix invalidation returning `(local_removed, l2_ok)`.
    pub async fn invalidate_prefixes_async_checked(
        &self,
        prefixes: &[String],
        reason: Option<&str>,
    ) -> (usize, bool) {
        let (mut removed, tracked, inv_ep_before) =
            self.invalidate_prefixes_internal(prefixes, reason, self.is_redis_configured());
        if tracked.is_empty() || !self.is_redis_configured() {
            return (removed, true);
        }
        let Some(mut conn) = self.redis_connection() else {
            return (removed, false);
        };
        let mut pipe = redis::pipe();
        for (p, _) in &tracked {
            pipe.cmd("INCR").arg(self.epoch_redis_key(p));
        }
        let vals: Option<Vec<i64>> = self
            .redis_op(async { pipe.query_async(&mut conn).await })
            .await;
        let l2_ok = vals.as_ref().is_some_and(|v| v.len() == tracked.len());
        {
            let _g = self.l1_invalidation_gate.write();
            let same_inv_epoch = self.invalidate_epoch.load(Ordering::Acquire) == inv_ep_before;
            let mut any_evict = !l2_ok;
            if l2_ok && let Some(vals) = vals {
                let now = Instant::now();
                for ((p, seq_before), ep) in tracked.iter().zip(vals.into_iter()) {
                    let ep_u64 = ep.max(1) as u64;
                    let (_cleared, should_evict) = self.complete_pending_prefix_bump(
                        p,
                        ep_u64,
                        now,
                        *seq_before,
                        same_inv_epoch,
                    );
                    if should_evict {
                        any_evict = true;
                        removed += self.evict_l1_by_prefix(p);
                    }
                }
            } else {
                for (p, _) in &tracked {
                    removed += self.evict_l1_by_prefix(p);
                }
            }
            if any_evict {
                self.invalidate_epoch.fetch_add(1, Ordering::AcqRel);
            }
        }
        (removed, l2_ok)
    }

    fn evict_l1_by_prefix(&self, prefix: &str) -> usize {
        if prefix.is_empty() {
            return 0;
        }
        let mut removed = 0usize;
        let l1_keys: Vec<String> = self
            .l1
            .iter()
            .filter(|e| e.key().starts_with(prefix))
            .map(|e| e.key().clone())
            .collect();
        for k in l1_keys {
            if self.l1.remove(&k).is_some() {
                removed += 1;
            }
        }
        let neg_keys: Vec<String> = self
            .neg_l1
            .iter()
            .filter(|e| e.key().starts_with(prefix) || prefix.starts_with("apikey:"))
            .map(|e| e.key().clone())
            .collect();
        for k in neg_keys {
            if self.neg_l1.remove(&k).is_some() {
                removed += 1;
            }
        }
        removed
    }

    /// Helper: delete all L1 positive and negative entries matching `prefix`
    /// and record a speculative local epoch bump without discarding `confirmed_epoch`.
    fn invalidate_prefix_local(&self, prefix: &str, pending_redis_bump: bool) -> (usize, u64) {
        let removed = self.evict_l1_by_prefix(prefix);
        if prefix.is_empty() {
            return (0, 0);
        }
        let mut seq_out = 0u64;
        self.epochs
            .entry(prefix.to_string())
            .and_modify(|cur| {
                let next_spec = cur.effective_epoch().saturating_add(1);
                cur.speculative_epoch = Some(next_spec);
                cur.synced_at = None;
                if pending_redis_bump {
                    cur.pending_redis_bump = true;
                    cur.pending_bump_seq = cur.pending_bump_seq.saturating_add(1);
                }
                seq_out = cur.pending_bump_seq;
            })
            .or_insert_with(|| {
                let init_seq = u64::from(pending_redis_bump);
                seq_out = init_seq;
                EpochEntry {
                    confirmed_epoch: 0,
                    speculative_epoch: Some(1),
                    pending_redis_bump,
                    pending_bump_seq: init_seq,
                    synced_at: None,
                }
            });
        (removed, seq_out)
    }

    fn invalidate_prefixes_internal(
        &self,
        prefixes: &[String],
        reason: Option<&str>,
        pending_redis_bump: bool,
    ) -> (usize, Vec<(String, u64)>, u64) {
        let mut removed = 0usize;
        let mut seen = BTreeSet::new();
        let clean: Vec<String> = prefixes
            .iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty() && seen.insert(p.clone()))
            .collect();
        if clean.is_empty() {
            return (0, Vec::new(), self.invalidate_epoch.load(Ordering::Acquire));
        }
        let mut tracked = Vec::with_capacity(clean.len());
        let inv_ep_after = {
            let _g = self.l1_invalidation_gate.write();
            let inv_ep = self.invalidate_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            for p in &clean {
                let (evicted, seq) = self.invalidate_prefix_local(p, pending_redis_bump);
                removed += evicted;
                tracked.push((p.clone(), seq));
            }
            inv_ep
        };
        self.invalidations.fetch_add(1, Ordering::Relaxed);
        let listeners = self.listeners.read().clone();
        for listener in listeners {
            listener(&clean, reason);
        }
        (removed, tracked, inv_ep_after)
    }
}

impl CacheInvalidator for GatewayCache {
    fn invalidate_prefixes(&self, prefixes: &[String], reason: Option<&str>) -> usize {
        self.invalidate_prefixes_internal(prefixes, reason, false).0
    }
}

async fn sleep_or_shutdown(
    delay: Duration,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(delay) => *shutdown.borrow(),
        res = shutdown.changed() => {
            res.is_err() || *shutdown.borrow()
        }
    }
}

/// Spawn a dedicated auto-reconnecting PostgreSQL `LISTEN vm2api_cache_invalidate` background task.
///
/// Uses its own `tokio-postgres` connection with TCP keepalives, periodic `SELECT 1` heartbeat,
/// and exponential backoff (`250ms..=30s`). On reconnect after any drop, purges all local L1
/// prefixes so no invalidation missed during a partition can leave stale entries behind.
pub fn spawn_pg_notify_listener(
    database_url: String,
    cache: Arc<GatewayCache>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff_ms = LISTENER_BACKOFF_MIN_MS;
        let mut had_disconnect = false;

        loop {
            if *shutdown.borrow() {
                break;
            }

            let opts = PgPoolOptions {
                application_name: "vm2api-gateway-listen".to_string(),
                ..PgPoolOptions::default()
            };
            let parsed_pg = match parse_pg_connection(&database_url, &opts) {
                Ok(p) => p,
                Err(err) => {
                    tracing::warn!(error = %err, "pg notify listener invalid database_url");
                    break;
                }
            };
            let tls = match PgMakeTlsConnect::from_parsed(&parsed_pg) {
                Ok(t) => t,
                Err(err) => {
                    tracing::warn!(error = %err, "pg notify listener invalid TLS config");
                    break;
                }
            };

            let connect_res =
                tokio::time::timeout(opts.connect_timeout, parsed_pg.pg_config.connect(tls)).await;

            let (client, mut connection) = match connect_res {
                Ok(Ok(pair)) => pair,
                Ok(Err(err)) => {
                    had_disconnect = true;
                    tracing::warn!(
                        error = %err,
                        backoff_ms,
                        "pg notify listener connect failed, retrying"
                    );
                    if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                    continue;
                }
                Err(_) => {
                    had_disconnect = true;
                    tracing::warn!(backoff_ms, "pg notify listener connect timed out, retrying");
                    if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                    continue;
                }
            };

            let (notif_tx, mut notif_rx) =
                tokio::sync::mpsc::unbounded_channel::<tokio_postgres::Notification>();
            let conn_task = tokio::spawn(async move {
                while let Some(item) = std::future::poll_fn(|cx| connection.poll_message(cx)).await
                {
                    match item {
                        Ok(tokio_postgres::AsyncMessage::Notification(n)) => {
                            if notif_tx.send(n).is_err() {
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::debug!(error = %err, "pg notify connection closed");
                            break;
                        }
                    }
                }
            });

            let listen_sql = format!("LISTEN {PG_NOTIFY_CHANNEL}");
            let listen_res =
                tokio::time::timeout(Duration::from_secs(5), client.batch_execute(&listen_sql))
                    .await;
            if !matches!(listen_res, Ok(Ok(()))) {
                conn_task.abort();
                had_disconnect = true;
                tracing::warn!(backoff_ms, "pg notify LISTEN command failed, reconnecting");
                if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                    break;
                }
                backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                continue;
            }

            backoff_ms = LISTENER_BACKOFF_MIN_MS;
            if std::mem::take(&mut had_disconnect) {
                cache.invalidate_all_after_reconnect("pg_notify_reconnect");
            }
            tracing::info!(channel = PG_NOTIFY_CHANNEL, "pg notify listener active");

            let mut heartbeat = tokio::time::interval(Duration::from_secs(LISTENER_HEARTBEAT_SECS));
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            heartbeat.tick().await; // consume immediate first tick

            let mut should_exit = false;
            loop {
                tokio::select! {
                    res = shutdown.changed() => {
                        if res.is_err() || *shutdown.borrow() {
                            should_exit = true;
                            break;
                        }
                    }
                    maybe_notif = notif_rx.recv() => {
                        match maybe_notif {
                            Some(notif) => {
                                if notif.channel() == PG_NOTIFY_CHANNEL {
                                    cache.apply_remote_invalidation(notif.payload());
                                }
                            }
                            None => {
                                // Underlying connection task exited.
                                break;
                            }
                        }
                    }
                    _ = heartbeat.tick() => {
                        let ping = tokio::time::timeout(
                            Duration::from_secs(5),
                            client.simple_query("SELECT 1"),
                        ).await;
                        if !matches!(ping, Ok(Ok(_))) {
                            tracing::warn!("pg notify heartbeat failed, reconnecting");
                            break;
                        }
                    }
                }
            }

            conn_task.abort();
            if should_exit {
                break;
            }

            had_disconnect = true;
            if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                break;
            }
            backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
        }
    })
}

fn extract_push_message_payload(data: &[redis::Value]) -> Option<String> {
    // RESP3 PubSub PushKind::Message carries [channel, payload] (or [pattern, channel, payload]).
    let val = data.last()?;
    String::from_redis_value(val).ok()
}

/// Spawn a dedicated auto-reconnecting Redis Pub/Sub subscriber on `{key_prefix}invalidation`
/// (RESP3 push channel, zero polling). Reconnects with exponential backoff (`250ms..=30s`) and
/// purges all L1 prefixes after reconnection.
pub fn spawn_redis_invalidation_subscriber(
    redis_url: String,
    cache: Arc<GatewayCache>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff_ms = LISTENER_BACKOFF_MIN_MS;
        let mut had_disconnect = false;
        let channel = cache.invalidation_channel();

        loop {
            if *shutdown.borrow() {
                break;
            }

            let mut conn_info = match redis_url.as_str().into_connection_info() {
                Ok(info) => info,
                Err(err) => {
                    tracing::warn!(error = %err, "redis pubsub invalid redis_url");
                    break;
                }
            };
            conn_info.redis.protocol = ProtocolVersion::RESP3;

            let client = match redis::Client::open(conn_info) {
                Ok(c) => c,
                Err(err) => {
                    tracing::warn!(error = %err, "redis pubsub client init failed");
                    break;
                }
            };

            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let cfg = AsyncConnectionConfig::new()
                .set_connection_timeout(cache.connect_timeout())
                .set_response_timeout(cache.command_timeout())
                .set_push_sender(tx);

            let conn_res = tokio::time::timeout(
                cache.connect_timeout(),
                client.get_multiplexed_async_connection_with_config(&cfg),
            )
            .await;

            let mut conn = match conn_res {
                Ok(Ok(c)) => c,
                Ok(Err(err)) => {
                    had_disconnect = true;
                    tracing::warn!(
                        error = %err,
                        backoff_ms,
                        "redis pubsub connect failed, retrying"
                    );
                    if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                    continue;
                }
                Err(_) => {
                    had_disconnect = true;
                    tracing::warn!(backoff_ms, "redis pubsub connect timed out, retrying");
                    if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                    continue;
                }
            };

            let sub_res =
                tokio::time::timeout(cache.command_timeout(), conn.subscribe(&channel)).await;
            if !matches!(sub_res, Ok(Ok(()))) {
                had_disconnect = true;
                tracing::warn!(channel = %channel, backoff_ms, "redis pubsub subscribe failed, retrying");
                if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                    break;
                }
                backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                continue;
            }

            backoff_ms = LISTENER_BACKOFF_MIN_MS;
            if std::mem::take(&mut had_disconnect) {
                cache.invalidate_all_after_reconnect("redis_pubsub_reconnect");
            }
            tracing::info!(channel = %channel, "redis invalidation subscriber active");

            let mut heartbeat = tokio::time::interval(Duration::from_secs(LISTENER_HEARTBEAT_SECS));
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            heartbeat.tick().await;

            let mut should_exit = false;
            loop {
                tokio::select! {
                    res = shutdown.changed() => {
                        if res.is_err() || *shutdown.borrow() {
                            should_exit = true;
                            break;
                        }
                    }
                    maybe_push = rx.recv() => {
                        match maybe_push {
                            Some(push) => match push.kind {
                                PushKind::Message => {
                                    if let Some(payload) = extract_push_message_payload(&push.data) {
                                        cache.apply_remote_invalidation(&payload);
                                    }
                                }
                                PushKind::Disconnection => {
                                    tracing::warn!("redis pubsub disconnected, reconnecting");
                                    break;
                                }
                                _ => {}
                            },
                            None => break,
                        }
                    }
                    _ = heartbeat.tick() => {
                        let ping: Result<Result<String, redis::RedisError>, _> =
                            tokio::time::timeout(
                                cache.command_timeout(),
                                redis::cmd("PING").query_async(&mut conn),
                            ).await;
                        if !matches!(ping, Ok(Ok(_))) {
                            tracing::warn!("redis pubsub heartbeat failed, reconnecting");
                            break;
                        }
                    }
                }
            }

            if should_exit {
                break;
            }

            had_disconnect = true;
            if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                break;
            }
            backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
        }
    })
}

async fn supervise_redis_role(
    cache: Arc<GatewayCache>,
    is_state: bool,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let role = if is_state { "state" } else { "cache" };
    let mut backoff_ms = 500u64;
    loop {
        if *shutdown.borrow() {
            break;
        }

        let url_opt = if is_state {
            if !cache.has_separate_state_redis() {
                break;
            }
            cache.configured_state_redis_url()
        } else {
            cache.configured_redis_url()
        };
        let Some(url) = url_opt else {
            break;
        };

        let healthy = if is_state {
            cache.is_state_redis_raw_connected() && !cache.is_state_redis_circuit_open()
        } else {
            cache.is_redis_raw_connected() && !cache.is_redis_circuit_open()
        };
        if healthy {
            backoff_ms = 500;
            if sleep_or_shutdown(Duration::from_secs(2), &mut shutdown).await {
                break;
            }
            continue;
        }

        let cooldown = if is_state {
            cache.state_circuit_remaining_cooldown()
        } else {
            cache.circuit_remaining_cooldown()
        };
        if let Some(wait) = cooldown {
            if sleep_or_shutdown(wait + Duration::from_millis(50), &mut shutdown).await {
                break;
            }
            if *shutdown.borrow() {
                break;
            }
        }

        let mut recovered = false;
        let raw_conn = if is_state {
            cache.raw_state_redis_connection()
        } else {
            cache.raw_redis_connection()
        };
        if let Some(mut conn) = raw_conn {
            let ping: Result<Result<String, redis::RedisError>, _> = tokio::time::timeout(
                cache.command_timeout(),
                redis::cmd("PING").query_async(&mut conn),
            )
            .await;
            if matches!(ping, Ok(Ok(_))) {
                if is_state {
                    cache.record_state_l2_success();
                } else {
                    cache.record_l2_success();
                }
                recovered = true;
            }
        }

        if !recovered {
            let conn_res = if is_state {
                cache.connect_state_redis(&url).await
            } else {
                cache.connect_redis(&url).await
            };
            match conn_res {
                Ok(()) => {
                    backoff_ms = 500;
                    tracing::info!(redis_role = role, "gateway-store redis reconnected");
                    continue;
                }
                Err(_) => {
                    if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                }
            }
        } else {
            backoff_ms = 500;
        }
    }
}

/// Spawn a background Redis reconnect & circuit-breaker recovery supervisor covering both
/// the primary cache Redis and (when configured separately) the stateful `redis-state` instance.
///
/// - If initial startup failed to connect to Redis, periodically reconnects with backoff (`500ms..=30s`).
/// - If the fail-open circuit breaker tripped, waits for its cooldown, probes `PING` (or rebuilds
///   `ConnectionManager`), closes the circuit on recovery, and invalidates local L1 caches (for cache Redis).
pub fn spawn_redis_reconnect_supervisor(
    cache: Arc<GatewayCache>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let cache_fut = supervise_redis_role(Arc::clone(&cache), false, shutdown.clone());
        let state_fut = supervise_redis_role(cache, true, shutdown);
        tokio::join!(cache_fut, state_fut);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_prefixes_and_epoch_tag_match_node_format() {
        assert!(
            ALL_CACHE_PREFIXES.contains(&"quota:"),
            "ALL_CACHE_PREFIXES must include quota: for reconnect invalidation parity"
        );
        let prefixes = GatewayCache::extract_key_prefixes(
            "apikey:auth:deadbeef",
            &["apikey:", "apikey:auth:"],
        );
        assert_eq!(prefixes, vec!["apikey:", "apikey:auth:"]);

        let cache = GatewayCache::new(GatewayCacheConfig::default());
        assert_eq!(cache.compute_epoch_tag_local("apikey:auth:abc", &[]), "");
        cache.invalidate_prefixes(&["apikey:".to_string()], Some("test"));
        let tag = cache.compute_epoch_tag_local("apikey:auth:abc", &[]);
        // sha1("apikey:=1")[..10]
        let expected = &sha1_hex(b"apikey:=1")[..10];
        assert_eq!(tag, expected);
    }

    #[test]
    fn remote_invalidation_ignores_self_origin_and_updates_epochs() {
        let cache = GatewayCache::new(GatewayCacheConfig::default());
        cache.set_l1_raw(
            "apikey:auth:abc",
            "{\"id\":\"k1\"}".to_string(),
            Duration::from_secs(60),
        );
        cache.set_neg_cached("badhash", Duration::from_secs(60));

        // Self-origin message must be ignored.
        let self_msg = serde_json::json!({
            "origin": cache.instance_id(),
            "prefixes": ["apikey:"],
            "keys": ["apikey:auth:abc"],
            "epochs": {"apikey:": 9},
        })
        .to_string();
        assert_eq!(cache.apply_remote_invalidation(&self_msg), 0);
        assert!(cache.get_l1_raw("apikey:auth:abc").is_some());

        // Remote message must clear L1, clear neg cache, and sync epoch.
        let remote_msg = serde_json::json!({
            "origin": "node-peer-1",
            "prefixes": ["apikey:"],
            "keys": ["apikey:auth:abc"],
            "epochs": {"apikey:": 4},
        })
        .to_string();
        assert!(cache.apply_remote_invalidation(&remote_msg) >= 1);
        assert!(cache.get_l1_raw("apikey:auth:abc").is_none());
        assert!(!cache.is_neg_cached("badhash"));
        let expected_tag = &sha1_hex(b"apikey:=4")[..10];
        assert_eq!(
            cache.compute_epoch_tag_local("apikey:auth:abc", &[]),
            expected_tag
        );
    }

    #[test]
    fn circuit_breaker_opens_on_threshold_and_closes_on_success() {
        let cache = GatewayCache::new(GatewayCacheConfig {
            circuit_failure_threshold: 3,
            circuit_cooldowns_ms: vec![50, 100, 200],
            ..GatewayCacheConfig::default()
        });
        assert!(!cache.is_redis_circuit_open());
        cache.record_l2_error();
        cache.record_l2_error();
        assert!(!cache.is_redis_circuit_open());
        cache.record_l2_error();
        assert!(cache.is_redis_circuit_open());
        assert!(cache.redis_connection().is_none());
        assert_eq!(cache.l2_error_count(), 3);

        cache.record_l2_success();
        assert!(!cache.is_redis_circuit_open());
    }

    #[test]
    fn dual_redis_aliases_when_state_unset_or_equivalent_and_isolates_circuits_when_distinct() {
        // 1. Unset / empty / equivalent state URL -> zero separate slot, shared circuit breaker.
        let unset = GatewayCache::new(GatewayCacheConfig {
            redis_url: Some("redis://127.0.0.1:6379/0".to_string()),
            redis_state_url: None,
            circuit_failure_threshold: 2,
            ..GatewayCacheConfig::default()
        });
        assert!(!unset.has_separate_state_redis());
        assert_eq!(
            unset.configured_state_redis_url().as_deref(),
            Some("redis://127.0.0.1:6379/0")
        );
        unset.record_l2_error();
        unset.record_l2_error();
        assert!(unset.is_redis_circuit_open());
        assert!(unset.is_state_redis_circuit_open());

        let equiv = GatewayCache::new(GatewayCacheConfig {
            redis_url: Some("redis://127.0.0.1:6379".to_string()),
            redis_state_url: Some("redis://127.0.0.1:6379/0".to_string()),
            ..GatewayCacheConfig::default()
        });
        assert!(!equiv.has_separate_state_redis());

        let empty_state = GatewayCache::new(GatewayCacheConfig {
            redis_url: Some("redis://127.0.0.1:6379".to_string()),
            redis_state_url: Some("   ".to_string()),
            ..GatewayCacheConfig::default()
        });
        assert!(!empty_state.has_separate_state_redis());

        // 2. Distinct port or DB index -> separate state slot with independent circuit breaker.
        let split_db = GatewayCache::new(GatewayCacheConfig {
            redis_url: Some("redis://127.0.0.1:6379/0".to_string()),
            redis_state_url: Some("redis://127.0.0.1:6379/1".to_string()),
            ..GatewayCacheConfig::default()
        });
        assert!(split_db.has_separate_state_redis());

        let split = GatewayCache::new(GatewayCacheConfig {
            redis_url: Some("redis://127.0.0.1:6379/0".to_string()),
            redis_state_url: Some("redis://127.0.0.1:6380/0".to_string()),
            circuit_failure_threshold: 2,
            circuit_cooldowns_ms: vec![1_000],
            ..GatewayCacheConfig::default()
        });
        assert!(split.has_separate_state_redis());
        split.record_l2_error();
        split.record_l2_error();
        assert!(split.is_redis_circuit_open());
        assert!(
            !split.is_state_redis_circuit_open(),
            "cache circuit trip must not open dedicated state circuit"
        );
        assert_eq!(split.l2_error_count(), 2);
        assert_eq!(split.state_l2_error_count(), 0);

        split.record_l2_success();
        split.record_state_l2_error();
        split.record_state_l2_error();
        assert!(!split.is_redis_circuit_open());
        assert!(split.is_state_redis_circuit_open());
        assert_eq!(split.state_l2_error_count(), 2);
        split.record_state_l2_success();
        assert!(!split.is_state_redis_circuit_open());

        // 3. State-only URL without primary cache URL -> cache unconfigured, state configured.
        let state_only = GatewayCache::new(GatewayCacheConfig {
            redis_url: None,
            redis_state_url: Some("redis://127.0.0.1:6380/0".to_string()),
            ..GatewayCacheConfig::default()
        });
        assert!(!state_only.is_redis_configured());
        assert!(state_only.is_state_redis_configured());
        assert!(state_only.has_separate_state_redis());
    }

    #[tokio::test]
    async fn rediss_url_equivalence_and_rustls_client_hello_handshake() {
        assert!(redis_urls_equivalent(
            "rediss://:s3cr3t@Redis.Example.COM:6380/0",
            "rediss://:s3cr3t@redis.example.com:6380/0"
        ));
        assert!(!redis_urls_equivalent(
            "rediss://:s3cr3t@redis.example.com:6380/0",
            "rediss://:s3cr3t@redis.example.com:6380/0#insecure"
        ));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_task = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut prefix = [0u8; 3];
            sock.read_exact(&mut prefix).await.unwrap();
            prefix
        });

        let client = redis::Client::open(format!("rediss://127.0.0.1:{port}/0"))
            .expect("build rediss rustls client");
        let conn_res = tokio::time::timeout(
            Duration::from_secs(2),
            client.get_multiplexed_async_connection(),
        )
        .await;
        // Peer closes after reading ClientHello so connection must fail, NOT silently downgrade to plaintext
        assert!(!matches!(conn_res, Ok(Ok(_))));
        let prefix = server_task.await.unwrap();
        // TLS record layer: ContentType=Handshake(0x16), LegacyVersion=TLS1.0+(0x03)
        assert_eq!(prefix[0], 0x16, "rediss:// must initiate TLS ClientHello");
        assert_eq!(
            prefix[1], 0x03,
            "rediss:// TLS record major version must be 0x03"
        );
    }

    #[tokio::test]
    async fn l1_invalidation_gate_blocks_stale_backfill_and_re_evicts_after_del() {
        let cache = GatewayCache::new(GatewayCacheConfig::default());
        cache.set_l1(
            "apikey:auth:h1",
            &"stale".to_string(),
            Duration::from_secs(30),
        );

        // 1. Holding `l1_invalidation_gate` during simulated remote invalidation serializes with backfill.
        let ep_before = cache.invalidate_epoch();
        let remote_msg = serde_json::json!({
            "origin": "peer-worker",
            "keys": ["apikey:auth:h1"],
            "prefixes": [],
            "epochs": {},
            "bypass_l2_keys": ["apikey:auth:h1"],
        })
        .to_string();
        assert!(cache.apply_remote_invalidation(&remote_msg) >= 1);
        assert!(cache.get_l1::<String>("apikey:auth:h1").is_none());
        // Simulated stale writer attempting `set_checked_if_epoch` with old epoch MUST NOT repopulate L1.
        assert!(
            !cache
                .set_checked_if_epoch(
                    "apikey:auth:h1",
                    &"stale-after-remote".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &[],
                    ep_before,
                )
                .await
        );
        assert!(cache.get_l1::<String>("apikey:auth:h1").is_none());

        // 2. `invalidate_key_checked` re-evicts L1 cleanly.
        cache.set_l1(
            "apikey:auth:h1",
            &"stale-again".to_string(),
            Duration::from_secs(30),
        );
        assert!(cache.invalidate_key_checked("apikey:auth:h1", &[]).await);
        assert!(cache.get_l1::<String>("apikey:auth:h1").is_none());
    }

    #[tokio::test]
    async fn redis_set_if_gen_rejects_stale_backfill_after_invalidate() {
        let Some(redis_url) = std::env::var("VM2API_TEST_REDIS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let prefix = format!("vm2test:gen:{}:", uuid::Uuid::new_v4().simple());
        let cfg = GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: prefix,
            ..GatewayCacheConfig::default()
        };
        let cache = GatewayCache::connect(cfg).await;
        let key = "apikey:auth:gen_race_1";
        let gen_before = cache.read_key_gen(key).await;
        assert!(gen_before.is_some());
        let ver_before = cache
            .read_key_version(key, &["apikey:", "apikey:auth:"])
            .await;
        assert!(ver_before.is_some());
        let ep_before = cache.invalidate_epoch();

        // 1. Exact-key invalidation bumps key gen and rejects stale backfill.
        assert!(cache.invalidate_key_checked(key, &[]).await);
        assert_ne!(cache.read_key_gen(key).await, gen_before);

        let outcome = cache
            .set_checked_if_epoch_and_gen(
                key,
                &"stale-db-value".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["apikey:", "apikey:auth:"],
                ep_before,
                ver_before.as_ref(),
            )
            .await;
        assert_eq!(outcome, CheckedSetOutcome::StaleGeneration);
        assert!(cache.get_l1::<String>(key).is_none());
        assert!(
            cache
                .get::<String>(key, &[], Duration::from_secs(30))
                .await
                .is_none()
        );

        // 2. Prefix invalidation bumps prefix epoch and rejects stale backfill even via peer worker.
        let key2 = "apikey:auth:gen_race_2";
        let ver2_before = cache
            .read_key_version(key2, &["apikey:", "apikey:auth:"])
            .await;
        assert!(ver2_before.is_some());
        let ep2_before = cache.invalidate_epoch();
        let (_removed, l2_ok) = cache
            .invalidate_prefixes_async_checked(&["apikey:".to_string()], Some("prefix_race_test"))
            .await;
        assert!(l2_ok);
        let outcome2 = cache
            .set_checked_if_epoch_and_gen(
                key2,
                &"stale-prefix-db-value".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["apikey:", "apikey:auth:"],
                ep2_before,
                ver2_before.as_ref(),
            )
            .await;
        assert_eq!(outcome2, CheckedSetOutcome::StaleGeneration);
        assert!(
            cache
                .get::<String>(key2, &["apikey:", "apikey:auth:"], Duration::from_secs(30))
                .await
                .is_none()
        );

        // 3. Stale-epoch invalidate Lua aborts (-1) and preserves current-epoch Redis entry;
        // invalidate_key_checked refreshes epochs via read_key_version so stale local epochs cannot miss current entry.
        let key3 = "apikey:auth:gen_race_3";
        let stale_ver3 = cache
            .read_key_version(key3, &["apikey:", "apikey:auth:"])
            .await
            .expect("stale_ver3");
        let (_rm3, bump_ok3) = cache
            .invalidate_prefixes_async_checked(&["apikey:".to_string()], Some("bump_for_key3"))
            .await;
        assert!(bump_ok3);
        let cur_ver3 = cache
            .read_key_version(key3, &["apikey:", "apikey:auth:"])
            .await
            .expect("cur_ver3");
        let ep3 = cache.invalidate_epoch();
        let wrote3 = cache
            .set_checked_if_epoch_and_gen(
                key3,
                &"fresh-epoch-value".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["apikey:", "apikey:auth:"],
                ep3,
                Some(&cur_ver3),
            )
            .await;
        assert_eq!(wrote3, CheckedSetOutcome::Written);

        // Attempt INVALIDATE_KEY_WITH_GEN_LUA with stale expected epochs -> must return -1 and preserve cur_ver3.rkey.
        let mut raw_conn = cache.redis_connection().expect("redis conn");
        let script = invalidate_key_with_gen_script();
        let mut inv = script.key(&cache.gen_redis_key(key3));
        inv.key(&cur_ver3.rkey);
        for ek in &stale_ver3.version_keys[1..] {
            inv.key(ek);
        }
        inv.arg(KEY_GEN_TTL_MS).arg(1usize);
        for ee in &stale_ver3.expected_versions[1..] {
            inv.arg(ee);
        }
        let lua_res: i64 = inv.invoke_async(&mut raw_conn).await.expect("lua eval");
        assert_eq!(lua_res, -1, "stale-epoch invalidate must abort with -1");
        assert_eq!(
            cache
                .get::<String>(key3, &["apikey:", "apikey:auth:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("fresh-epoch-value"),
            "current-epoch entry must remain intact after aborted stale-epoch invalidate"
        );

        // Even if local cache.epochs lags behind Redis (epoch=0), invalidate_key_checked refreshes via read_key_version and deletes current-epoch key.
        cache.epochs.clear();
        assert!(
            cache
                .invalidate_key_checked(key3, &["apikey:", "apikey:auth:"])
                .await
        );
        assert!(
            cache
                .get::<String>(key3, &["apikey:", "apikey:auth:"], Duration::from_secs(30))
                .await
                .is_none()
        );

        // 4a. Delayed MGET across epochless remote invalidation preserves `synced_at == None`.
        let _seed_ver = cache
            .read_key_version("apikey:auth:mono_seed", &["apikey:", "apikey:auth:"])
            .await
            .expect("mono_seed");
        assert!(
            cache
                .epochs
                .get("apikey:")
                .and_then(|e| e.synced_at)
                .is_some()
        );
        let cache_ref = &cache;
        let _ep_delay = cache_ref
            .read_key_version_with_hook(
                "apikey:auth:mono_delay_ep",
                &["apikey:", "apikey:auth:"],
                || async {
                    let _ = cache_ref.apply_remote_invalidation(
                        r#"{"origin":"peer-r13a","prefixes":["apikey:"]}"#,
                    );
                },
            )
            .await
            .expect("mono_delay_ep");
        assert!(
            cache_ref
                .epochs
                .get("apikey:")
                .and_then(|e| e.synced_at)
                .is_none(),
            "delayed MGET across epochless remote invalidation must keep synced_at == None"
        );

        // 4b. Delayed MGET across remote invalidation with higher epoch does not roll back `cache.epochs` or peer `synced_at`.
        let mut peer_synced_at: Option<Instant> = None;
        let mono_ver = cache_ref
            .read_key_version_with_hook("apikey:auth:mono_1", &["apikey:", "apikey:auth:"], || {
                let ps = &mut peer_synced_at;
                async move {
                    cache_ref.apply_remote_invalidation(
                        r#"{"origin":"peer-r13b","prefixes":["apikey:"],"epochs":{"apikey:":99}}"#,
                    );
                    *ps = cache_ref.epochs.get("apikey:").and_then(|e| e.synced_at);
                }
            })
            .await
            .expect("mono_ver");
        assert!(peer_synced_at.is_some());
        let apikey_idx = mono_ver
            .version_keys
            .iter()
            .position(|k| k == &cache.epoch_redis_key("apikey:"))
            .expect("apikey epoch key present");
        let live_ep: u64 = mono_ver.expected_versions[apikey_idx].parse().unwrap();
        assert!(live_ep < 99, "MGET must capture live Redis epoch (< 99)");
        assert_eq!(
            cache.epochs.get("apikey:").map(|e| (
                e.confirmed_epoch,
                e.speculative_epoch,
                e.pending_redis_bump
            )),
            Some((99, None, false)),
            "read_key_version must not roll back a higher confirmed epoch"
        );
        assert_eq!(
            cache.epochs.get("apikey:").and_then(|e| e.synced_at),
            peer_synced_at,
            "delayed MGET must preserve peer-installed synced_at untouched"
        );
        cache.epochs.remove("apikey:");

        // 4c. Speculative offline prefix bump reconciles to live Redis epoch after recovery.
        let spec_key = "apikey:auth:spec_rec_rust";
        let spec_ver = cache
            .read_key_version(spec_key, &["apikey:", "apikey:auth:"])
            .await
            .expect("spec_ver");
        let live_ep_before = cache
            .epochs
            .get("apikey:")
            .map(|e| e.confirmed_epoch)
            .unwrap_or(0);
        assert_eq!(
            cache
                .set_checked_if_epoch_and_gen(
                    spec_key,
                    &"live-epoch-val".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["apikey:", "apikey:auth:"],
                    cache.invalidate_epoch(),
                    Some(&spec_ver),
                )
                .await,
            CheckedSetOutcome::Written
        );
        cache.invalidate_prefixes(&["apikey:".to_string()], Some("offline_spec_test"));
        assert_eq!(
            cache.epochs.get("apikey:").map(|e| (
                e.confirmed_epoch,
                e.speculative_epoch,
                e.pending_redis_bump,
                e.synced_at.is_none()
            )),
            Some((live_ep_before, Some(live_ep_before + 1), false, true)),
            "local-only prefix bump must keep confirmed_epoch and store speculative_epoch with synced_at == None"
        );
        // 4d. Delayed peer notification cannot roll back confirmed_epoch while speculative bump is active.
        let _ = cache.apply_remote_invalidation(
            r#"{"origin":"late-peer-r14","prefixes":["apikey:"],"epochs":{"apikey:":1}}"#,
        );
        assert_eq!(
            cache.epochs.get("apikey:").map(|e| e.confirmed_epoch),
            Some(live_ep_before),
            "delayed epoch 1 must never overwrite previously confirmed epoch"
        );
        assert_eq!(
            cache
                .get::<String>(
                    spec_key,
                    &["apikey:", "apikey:auth:"],
                    Duration::from_secs(30)
                )
                .await
                .as_deref(),
            Some("live-epoch-val"),
            "post-recovery lookup must reconcile speculative epoch to live Redis epoch and hit L2"
        );
        assert_eq!(
            cache
                .epochs
                .get("apikey:")
                .map(|e| (e.confirmed_epoch, e.speculative_epoch)),
            Some((live_ep_before, None))
        );

        // 5. Guarded set never publishes unverified entry into L1 when Redis rejects or is unavailable.
        let guard_key = "apikey:auth:guard_l1_only_after_ok";
        let none_outcome = cache
            .set_checked_if_epoch_and_gen(
                guard_key,
                &"unverified-none".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["apikey:", "apikey:auth:"],
                cache.invalidate_epoch(),
                None,
            )
            .await;
        assert_eq!(none_outcome, CheckedSetOutcome::RedisUnavailable);
        assert!(cache.get_l1::<String>(guard_key).is_none());

        let stale_outcome = cache
            .set_checked_if_epoch_and_gen(
                key3,
                &"unverified-stale".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["apikey:", "apikey:auth:"],
                cache.invalidate_epoch(),
                Some(&stale_ver3),
            )
            .await;
        assert_eq!(stale_outcome, CheckedSetOutcome::StaleGeneration);
        assert!(cache.get_l1::<String>(key3).is_none());

        // 5b. Guarded set keeps L1 empty while SET_IF_GEN_LUA is pending, and cleans up L2 if invalidated right after EVAL.
        let pend_hook_key = "apikey:auth:pend_hook_k";
        let pend_hook_ver = cache
            .read_key_version(pend_hook_key, &["apikey:", "apikey:auth:"])
            .await
            .expect("pend_hook_ver");
        let pend_hook_ep = cache.invalidate_epoch();
        let pend_outcome = cache_ref
            .set_checked_if_epoch_and_gen_with_hook(
                pend_hook_key,
                &"should-not-stick".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["apikey:", "apikey:auth:"],
                pend_hook_ep,
                Some(&pend_hook_ver),
                || async {
                    assert!(
                        cache_ref.get_l1::<String>(pend_hook_key).is_none(),
                        "L1 must stay empty before Redis SET_IF_GEN_LUA runs"
                    );
                },
                || async {
                    cache_ref.apply_remote_invalidation(
                        r#"{"origin":"peer-r13c","keys":["apikey:auth:pend_hook_k"]}"#,
                    );
                },
            )
            .await;
        assert_eq!(pend_outcome, CheckedSetOutcome::StaleGeneration);
        assert!(cache.get_l1::<String>(pend_hook_key).is_none());
        let cleaned_l2: Option<String> = redis::cmd("GET")
            .arg(&pend_hook_ver.rkey)
            .query_async(&mut raw_conn)
            .await
            .expect("raw get pend_hook_ver");
        assert!(
            cleaned_l2.is_none(),
            "post-EVAL invalidation must clean up L2 entry"
        );

        // 6. Real Redis -1 retry success (1 mismatch -> attempt 2 succeeds) & 3-attempt exhaustion.
        let retry_ok_key = "apikey:auth:hook_retry_ok";
        let ep_key_name = cache.epoch_redis_key("apikey:");
        let mut hook_attempts_a = 0usize;
        let retry_res = cache
            .invalidate_key_checked_with_hook(
                retry_ok_key,
                &["apikey:", "apikey:auth:"],
                |attempt| {
                    hook_attempts_a += 1;
                    let ep_k = ep_key_name.clone();
                    async move {
                        if attempt == 0 {
                            if let Some(mut c) = cache_ref.redis_connection() {
                                let _: i64 = redis::cmd("INCR")
                                    .arg(&ep_k)
                                    .query_async(&mut c)
                                    .await
                                    .expect("incr on attempt 0");
                            }
                            if let Some(new_ver) = cache_ref
                                .read_key_version(retry_ok_key, &["apikey:", "apikey:auth:"])
                                .await
                                && let Some(mut c2) = cache_ref.redis_connection()
                            {
                                let _: () = redis::cmd("SET")
                                    .arg(&new_ver.rkey)
                                    .arg("\"new-epoch-stale\"")
                                    .arg("PX")
                                    .arg(30_000u64)
                                    .query_async(&mut c2)
                                    .await
                                    .expect("seed new-epoch entry");
                            }
                        }
                    }
                },
            )
            .await;
        assert!(
            retry_res,
            "invalidate must recover after a single -1 mismatch"
        );
        assert_eq!(hook_attempts_a, 2);
        assert!(
            cache
                .get::<String>(
                    retry_ok_key,
                    &["apikey:", "apikey:auth:"],
                    Duration::from_secs(30)
                )
                .await
                .is_none(),
            "retry attempt 2 must delete the new-epoch Redis entry"
        );

        let exhaust_key = "apikey:auth:hook_retry_exhaust";
        let exhaust_ver = cache
            .read_key_version(exhaust_key, &["apikey:", "apikey:auth:"])
            .await
            .expect("exhaust_ver");
        assert_eq!(
            cache
                .set_checked_if_epoch_and_gen(
                    exhaust_key,
                    &"keep-on-exhaust".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["apikey:", "apikey:auth:"],
                    cache.invalidate_epoch(),
                    Some(&exhaust_ver),
                )
                .await,
            CheckedSetOutcome::Written
        );
        let mut hook_attempts_b = 0usize;
        let exhaust_res = cache
            .invalidate_key_checked_with_hook(
                exhaust_key,
                &["apikey:", "apikey:auth:"],
                |_attempt| {
                    hook_attempts_b += 1;
                    let ep_k = ep_key_name.clone();
                    async move {
                        if let Some(mut c) = cache_ref.redis_connection() {
                            let _: i64 = redis::cmd("INCR")
                                .arg(&ep_k)
                                .query_async(&mut c)
                                .await
                                .expect("incr on every attempt");
                        }
                    }
                },
            )
            .await;
        assert!(
            !exhaust_res,
            "invalidate must fail closed (false) after 3 consecutive -1 mismatches"
        );
        assert_eq!(hook_attempts_b, 3);
        let kept_raw: Option<String> = redis::cmd("GET")
            .arg(&exhaust_ver.rkey)
            .query_async(&mut raw_conn)
            .await
            .expect("raw get after 3 mismatches");
        let kept_unwrapped = kept_raw
            .as_deref()
            .and_then(|s| GatewayCache::unwrap_redis_envelope(s).ok())
            .map(|(_tok, p)| p);
        assert_eq!(
            kept_unwrapped,
            Some("\"keep-on-exhaust\""),
            "every aborted -1 attempt must preserve the live Redis key"
        );

        // 7. Live Redis open-breaker (!has_redis() on usable connection) fails open to L1 and flushes pending offline prefix bump on recovery.
        let live_breaker = GatewayCache::connect(GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: format!("vm2test:livebrk:{}:", uuid::Uuid::new_v4().simple()),
            circuit_failure_threshold: 2,
            circuit_cooldowns_ms: vec![120],
            ..GatewayCacheConfig::default()
        })
        .await;
        assert!(live_breaker.is_redis_configured());
        assert!(live_breaker.has_redis());
        assert!(live_breaker.redis_connection().is_some());

        live_breaker
            .set(
                "dash:rust_off_r14",
                &"old-dash-r14".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await;
        live_breaker.delete_l1("dash:rust_off_r14");
        assert_eq!(
            live_breaker
                .get::<String>("dash:rust_off_r14", &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("old-dash-r14")
        );
        live_breaker.delete_l1("dash:rust_off_r14");

        // Trip breaker from usable Redis connection -> suppresses has_redis() and redis_connection().
        live_breaker.record_l2_error();
        live_breaker.record_l2_error();
        assert!(live_breaker.is_redis_circuit_open());
        assert!(!live_breaker.has_redis());
        assert!(live_breaker.redis_connection().is_none());

        let brk_ep = live_breaker.invalidate_epoch();
        let brk_ok = live_breaker
            .set_checked_if_epoch_and_gen(
                "apikey:auth:brk_ok",
                &"l1-fail-open".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["apikey:", "apikey:auth:"],
                brk_ep,
                None,
            )
            .await;
        assert_eq!(brk_ok, CheckedSetOutcome::RedisUnavailable);
        assert_eq!(
            live_breaker
                .get_l1::<String>("apikey:auth:brk_ok")
                .as_deref(),
            Some("l1-fail-open")
        );
        let brk_stale = live_breaker
            .set_checked_if_epoch_and_gen(
                "apikey:auth:brk_stale",
                &"l1-stale".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["apikey:", "apikey:auth:"],
                brk_ep.saturating_add(1),
                None,
            )
            .await;
        assert_eq!(brk_stale, CheckedSetOutcome::StaleGeneration);
        assert!(
            live_breaker
                .get_l1::<String>("apikey:auth:brk_stale")
                .is_none()
        );

        // Offline prefix invalidation records pending_redis_bump = true without bumping confirmed_epoch.
        let (_rm_off, l2_off_ok) = live_breaker
            .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("off_mut_r14"))
            .await;
        assert!(!l2_off_ok);
        assert_eq!(
            live_breaker.epochs.get("dash:").map(|e| (
                e.confirmed_epoch,
                e.speculative_epoch,
                e.pending_redis_bump
            )),
            Some((0, Some(1), true))
        );

        // Once breaker cooldown elapses, post-recovery lookup flushes INCR to Redis and does NOT revive old L2 entry.
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(live_breaker.redis_connection().is_some());
        assert!(
            live_breaker
                .get::<String>("dash:rust_off_r14", &["dash:"], Duration::from_secs(30))
                .await
                .is_none(),
            "post-recovery lookup must flush pending prefix bump and miss old dashboard L2 entry"
        );
        assert_eq!(
            live_breaker.epochs.get("dash:").map(|e| (
                e.confirmed_epoch,
                e.speculative_epoch,
                e.pending_redis_bump
            )),
            Some((1, None, false))
        );

        // 7b. Isolated exact-only bypass_l2_keys (no prefix bump) AND peer non-apikey prefix remote bypass_all_l2.
        let peer_cfg = GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: live_breaker.key_prefix.clone(),
            ..GatewayCacheConfig::default()
        };
        let peer_cache = GatewayCache::connect(peer_cfg).await;
        peer_cache
            .set(
                "dash:exact_only_r16",
                &"stale-exact-only".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await;
        peer_cache.delete_l1("dash:exact_only_r16");
        assert_eq!(
            peer_cache
                .get::<String>("dash:exact_only_r16", &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("stale-exact-only"),
            "exact_only_r16 must hit L2 before exact-only remote bypass_l2_keys invalidation"
        );
        peer_cache.delete_l1("dash:exact_only_r16");
        let exact_only_payload = RemoteInvalidationPayload {
            origin: Some("origin-down".to_string()),
            keys: vec!["dash:exact_only_r16".to_string()],
            prefixes: Vec::new(),
            epochs: BTreeMap::new(),
            bypass_l2_keys: vec!["dash:exact_only_r16".to_string()],
            bypass_all_l2: false,
            committed_billing_ops: Vec::new(),
            aborted_write_tokens: Vec::new(),
        };
        peer_cache.apply_remote_invalidation(&serde_json::to_string(&exact_only_payload).unwrap());
        assert!(
            peer_cache
                .epochs
                .get("dash:")
                .is_none_or(|e| !e.pending_redis_bump),
            "exact-only bypass must not mark dash: prefix bump pending"
        );
        assert!(
            peer_cache
                .get::<String>("dash:exact_only_r16", &["dash:"], Duration::from_secs(30))
                .await
                .is_none(),
            "exact bypass_l2_keys without prefix bump must suppress stale L2 lookup even with Redis connected"
        );
        peer_cache.set_l1(
            "dash:exact_only_r16",
            &"repopulated-l1".to_string(),
            Duration::from_secs(30),
        );
        assert!(peer_cache.get_l1_raw("dash:exact_only_r16").is_none());
        assert!(peer_cache.get_l1::<String>("dash:exact_only_r16").is_none());
        assert!(
            peer_cache
                .get::<String>("dash:exact_only_r16", &["dash:"], Duration::from_secs(30))
                .await
                .is_none(),
            "repopulated L1 must stay suppressed while exact-key skip is active"
        );
        peer_cache.set_l1(
            "dash:rwlock_hook_check",
            &"hook-ok".to_string(),
            Duration::from_secs(30),
        );
        assert!(
            peer_cache
                .get_l1_raw_with_hook("dash:rwlock_hook_check", || {
                    assert!(
                        peer_cache.l1_invalidation_gate.try_write().is_none(),
                        "get_l1_raw must hold l1_invalidation_gate read guard across skip check and L1 lookup"
                    );
                })
                .is_some()
        );
        let exact_ver = peer_cache
            .read_key_version("dash:exact_only_r16", &["dash:"])
            .await
            .expect("exact_ver");
        assert_eq!(
            peer_cache
                .set_checked_if_epoch_and_gen(
                    "dash:exact_only_r16",
                    &"fresh-exact-only".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    peer_cache.invalidate_epoch(),
                    Some(&exact_ver),
                )
                .await,
            CheckedSetOutcome::Written
        );
        assert_eq!(
            peer_cache
                .get::<String>("dash:exact_only_r16", &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("fresh-exact-only")
        );

        peer_cache
            .set(
                "dash:peer_r15",
                &"stale-peer-dash".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await;
        let peer_payload = RemoteInvalidationPayload {
            origin: Some("origin-down".to_string()),
            keys: Vec::new(),
            prefixes: vec!["dash:".to_string()],
            epochs: BTreeMap::new(),
            bypass_l2_keys: Vec::new(),
            bypass_all_l2: true,
            committed_billing_ops: Vec::new(),
            aborted_write_tokens: Vec::new(),
        };
        peer_cache.apply_remote_invalidation(&serde_json::to_string(&peer_payload).unwrap());
        assert!(peer_cache.get_l1::<String>("dash:peer_r15").is_none());
        assert!(
            peer_cache
                .epochs
                .get("dash:")
                .is_some_and(|e| e.pending_redis_bump)
        );
        assert!(
            peer_cache
                .get::<String>("dash:peer_r15", &["dash:"], Duration::from_secs(30))
                .await
                .is_none(),
            "peer bypass_all_l2 on dash: must flush INCR before L2 read"
        );
        assert!(
            peer_cache
                .epochs
                .get("dash:")
                .is_some_and(|e| !e.pending_redis_bump && e.confirmed_epoch >= 2)
        );

        // 7c. Concurrent second offline invalidation during flush INCR #1 preserves pending_redis_bump and flushes INCR #2.
        live_breaker.record_l2_error();
        live_breaker.record_l2_error();
        assert!(!live_breaker.has_redis());
        let (_rm_r15, ok_r15_off) = live_breaker
            .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("off_1"))
            .await;
        assert!(!ok_r15_off);
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(live_breaker.has_redis());

        let breaker_for_hook = &live_breaker;
        let (flushed, _) = live_breaker
            .flush_pending_prefix_bumps_with_hook(&["dash:".to_string()], || async move {
                breaker_for_hook.record_l2_error();
                breaker_for_hook.record_l2_error();
                let _ = breaker_for_hook
                    .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("off_2"))
                    .await;
            })
            .await;
        assert!(
            !flushed,
            "concurrent second invalidation must keep pending_redis_bump = true"
        );
        let ep_after_hook = live_breaker.epochs.get("dash:").map(|e| {
            (
                e.confirmed_epoch,
                e.speculative_epoch,
                e.pending_redis_bump,
                e.pending_bump_seq,
            )
        });
        assert!(ep_after_hook.is_some_and(|(conf, spec, pend, _seq)| pend
            && conf >= 3
            && spec.is_some_and(|s| s >= conf.saturating_add(1))));
        tokio::time::sleep(Duration::from_millis(160)).await;
        let ep_conf = ep_after_hook.unwrap().0;
        let seed_cache = GatewayCache::connect(GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: live_breaker.key_prefix.clone(),
            ..GatewayCacheConfig::default()
        })
        .await;
        seed_cache
            .set(
                "dash:race_r15",
                &"stale-at-conf".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await;
        assert!(
            live_breaker
                .get::<String>("dash:race_r15", &["dash:"], Duration::from_secs(30))
                .await
                .is_none(),
            "post-recovery get must flush INCR #2 past intermediate confirmed epoch"
        );
        assert!(
            live_breaker
                .epochs
                .get("dash:")
                .is_some_and(|e| !e.pending_redis_bump && e.confirmed_epoch >= ep_conf + 1)
        );

        // 7d. Exact-only bypass_l2_keys arriving between flush_pending_prefix_bumps and L2 read must miss and not backfill L1.
        peer_cache
            .set(
                "dash:inflight_skip_r16",
                &"stale-inflight-r16".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await;
        peer_cache.delete_l1("dash:inflight_skip_r16");
        assert_eq!(
            peer_cache
                .get::<String>(
                    "dash:inflight_skip_r16",
                    &["dash:"],
                    Duration::from_secs(30)
                )
                .await
                .as_deref(),
            Some("stale-inflight-r16")
        );
        peer_cache.delete_l1("dash:inflight_skip_r16");
        let peer_ref = &peer_cache;
        let inflight_res = peer_cache
            .get_with_after_flush_hook::<String, _, _>(
                "dash:inflight_skip_r16",
                &["dash:"],
                Duration::from_secs(30),
                || async move {
                    let p = RemoteInvalidationPayload {
                        origin: Some("origin-inflight".to_string()),
                        keys: vec!["dash:inflight_skip_r16".to_string()],
                        prefixes: Vec::new(),
                        epochs: BTreeMap::new(),
                        bypass_l2_keys: vec!["dash:inflight_skip_r16".to_string()],
                        bypass_all_l2: false,
                        committed_billing_ops: Vec::new(),
                        aborted_write_tokens: Vec::new(),
                    };
                    peer_ref.apply_remote_invalidation(&serde_json::to_string(&p).unwrap());
                },
            )
            .await;
        assert!(inflight_res.is_none());
        assert!(
            peer_cache
                .get_l1::<String>("dash:inflight_skip_r16")
                .is_none()
        );

        // 7e. Partial payload.epochs must reset synced_at on listed prefixes omitted from payload.epochs.
        let partial_cfg = GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: format!("vm2test:partial:{}:", uuid::Uuid::new_v4().simple()),
            ..GatewayCacheConfig::default()
        };
        let partial_peer = GatewayCache::connect(partial_cfg.clone()).await;
        let mut partial_conn = partial_peer.redis_connection().expect("partial conn");
        let _: () = redis::cmd("SET")
            .arg(partial_peer.epoch_redis_key("entity:"))
            .arg("1")
            .query_async(&mut partial_conn)
            .await
            .expect("seed entity epoch 1");
        let _: () = redis::cmd("SET")
            .arg(partial_peer.epoch_redis_key("dash:"))
            .arg("1")
            .query_async(&mut partial_conn)
            .await
            .expect("seed dash epoch 1");
        partial_peer
            .set(
                "dash:partial_r16",
                &"stale-partial-r16".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await;
        partial_peer.delete_l1("dash:partial_r16");
        let partial_now = Instant::now();
        partial_peer.epochs.insert(
            "entity:".to_string(),
            EpochEntry {
                confirmed_epoch: 1,
                speculative_epoch: None,
                pending_redis_bump: false,
                pending_bump_seq: 0,
                synced_at: Some(partial_now),
            },
        );
        partial_peer.epochs.insert(
            "dash:".to_string(),
            EpochEntry {
                confirmed_epoch: 1,
                speculative_epoch: None,
                pending_redis_bump: false,
                pending_bump_seq: 0,
                synced_at: Some(partial_now),
            },
        );
        assert_eq!(
            partial_peer
                .get::<String>("dash:partial_r16", &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("stale-partial-r16")
        );
        partial_peer.delete_l1("dash:partial_r16");
        let _: () = redis::cmd("SET")
            .arg(partial_peer.epoch_redis_key("dash:"))
            .arg("2")
            .query_async(&mut partial_conn)
            .await
            .expect("bump dash epoch to 2");
        let partial_payload = RemoteInvalidationPayload {
            origin: Some("origin-partial".to_string()),
            keys: Vec::new(),
            prefixes: vec!["entity:".to_string(), "dash:".to_string()],
            epochs: BTreeMap::from([("entity:".to_string(), 2)]),
            bypass_l2_keys: Vec::new(),
            bypass_all_l2: false,
            committed_billing_ops: Vec::new(),
            aborted_write_tokens: Vec::new(),
        };
        partial_peer.apply_remote_invalidation(&serde_json::to_string(&partial_payload).unwrap());
        assert!(
            partial_peer
                .epochs
                .get("entity:")
                .is_some_and(|e| e.confirmed_epoch == 2 && e.synced_at.is_some())
        );
        assert!(
            partial_peer
                .epochs
                .get("dash:")
                .is_some_and(|e| e.synced_at.is_none()),
            "dash: omitted from partial payload.epochs must reset synced_at to None"
        );
        assert!(
            partial_peer
                .get::<String>("dash:partial_r16", &["dash:"], Duration::from_secs(30))
                .await
                .is_none(),
            "partial_peer.get must resync dash: epoch from Redis and miss stale L2"
        );

        // 7f. Late completion of older seq 1 after seq 2 already completed must not re-arm pending_redis_bump or evict L1.
        live_breaker.record_l2_error();
        live_breaker.record_l2_error();
        let (_, ok_rev_off) = live_breaker
            .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("rev_off_1"))
            .await;
        assert!(!ok_rev_off);
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(live_breaker.has_redis());
        let breaker_for_rev = &live_breaker;
        let (flushed_rev, _) = live_breaker
            .flush_pending_prefix_bumps_with_hook(&["dash:".to_string()], || async move {
                let (_rm2, ok2) = breaker_for_rev
                    .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("rev_on_2"))
                    .await;
                assert!(ok2);
                breaker_for_rev.set_l1(
                    "dash:rev_r16",
                    &"fresh-rev-r16".to_string(),
                    Duration::from_secs(30),
                );
            })
            .await;
        assert!(
            flushed_rev,
            "late seq 1 completion after completed seq 2 must report cleared = true"
        );
        assert!(
            live_breaker
                .epochs
                .get("dash:")
                .is_some_and(|e| !e.pending_redis_bump
                    && e.speculative_epoch.is_none()
                    && e.confirmed_epoch >= 6),
            "late seq 1 must preserve seq 2 confirmed epoch and not re-arm pending_redis_bump"
        );
        assert_eq!(
            live_breaker.get_l1::<String>("dash:rev_r16").as_deref(),
            Some("fresh-rev-r16"),
            "late seq 1 must not evict fresh L1 written after seq 2 completed"
        );

        // 7f-b. Combined: late non-advancing seq 1 completion after partial-epoch synced_at = None must preserve None.
        let combo_cfg = GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: format!("vm2test:combo:{}:", uuid::Uuid::new_v4().simple()),
            circuit_failure_threshold: 2,
            circuit_cooldowns_ms: vec![120],
            ..GatewayCacheConfig::default()
        };
        let combo_peer = GatewayCache::connect(combo_cfg).await;
        let mut combo_conn = combo_peer.redis_connection().expect("combo conn");
        let _: () = redis::cmd("SET")
            .arg(combo_peer.epoch_redis_key("entity:"))
            .arg("1")
            .query_async(&mut combo_conn)
            .await
            .expect("combo entity 1");
        let _: () = redis::cmd("SET")
            .arg(combo_peer.epoch_redis_key("dash:"))
            .arg("1")
            .query_async(&mut combo_conn)
            .await
            .expect("combo dash 1");
        combo_peer.record_l2_error();
        combo_peer.record_l2_error();
        let (_, combo_off_ok) = combo_peer
            .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("combo_off_1"))
            .await;
        assert!(!combo_off_ok);
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(combo_peer.has_redis());

        let combo_ref = &combo_peer;
        let combo_key = "dash:combo_at_ep3";
        let mut combo_conn_hook = combo_peer.redis_connection().expect("combo hook conn");
        let (flushed_combo, _) = combo_peer
            .flush_pending_prefix_bumps_with_hook(&["dash:".to_string()], || async move {
                let (_rm, ok2) = combo_ref
                    .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("combo_on_2"))
                    .await;
                assert!(ok2);
                combo_ref
                    .set(
                        combo_key,
                        &"stale-at-ep3".to_string(),
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                        &["dash:"],
                    )
                    .await;
                combo_ref.delete_l1(combo_key);
                let _: i64 = redis::cmd("INCR")
                    .arg(combo_ref.epoch_redis_key("dash:"))
                    .query_async(&mut combo_conn_hook)
                    .await
                    .expect("advance dash epoch to 4");
                let partial_payload = RemoteInvalidationPayload {
                    origin: Some("origin-combo".to_string()),
                    keys: Vec::new(),
                    prefixes: vec!["entity:".to_string(), "dash:".to_string()],
                    epochs: BTreeMap::from([("entity:".to_string(), 9)]),
                    bypass_l2_keys: Vec::new(),
                    bypass_all_l2: false,
                    committed_billing_ops: Vec::new(),
                    aborted_write_tokens: Vec::new(),
                };
                combo_ref
                    .apply_remote_invalidation(&serde_json::to_string(&partial_payload).unwrap());
            })
            .await;
        assert!(flushed_combo);
        assert!(
            combo_peer
                .epochs
                .get("dash:")
                .is_some_and(|e| !e.pending_redis_bump
                    && e.confirmed_epoch == 3
                    && e.synced_at.is_none()),
            "late non-advancing seq 1 must preserve synced_at = None cleared by partial-epoch payload"
        );
        assert!(
            combo_peer
                .get::<String>(combo_key, &["dash:"], Duration::from_secs(30))
                .await
                .is_none(),
            "combo get must run MGET (to epoch 4) and miss stale epoch-3 entry"
        );

        // 7g. Atomic conditional expiry cleanup in is_key_l2_skipped AND failed epoch MGET fails closed to L2 miss.
        combo_peer
            .set(
                "dash:renew_skip_r17",
                &"stale-renew-r17".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await;
        combo_peer.delete_l1("dash:renew_skip_r17");
        combo_peer.l2_skip_keys_until.insert(
            "dash:renew_skip_r17".to_string(),
            Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
        );
        let skip_after_concurrent_renew =
            combo_peer.is_key_l2_skipped_with_before_cleanup_hook("dash:renew_skip_r17", || {
                combo_peer.mark_key_l2_skipped("dash:renew_skip_r17", Duration::from_secs(30));
            });
        assert!(
            skip_after_concurrent_renew,
            "renewed skip marker must survive expired-entry cleanup"
        );
        assert!(
            combo_peer
                .l2_skip_keys_until
                .contains_key("dash:renew_skip_r17")
        );
        assert!(
            combo_peer
                .get::<String>("dash:renew_skip_r17", &["dash:"], Duration::from_secs(30))
                .await
                .is_none()
        );

        partial_peer
            .set(
                "dash:mget_fail_r17",
                &"stale-mget-fail".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await;
        partial_peer.delete_l1("dash:mget_fail_r17");
        assert_eq!(
            partial_peer
                .get::<String>("dash:mget_fail_r17", &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("stale-mget-fail")
        );
        partial_peer.delete_l1("dash:mget_fail_r17");
        if let Some(mut e) = partial_peer.epochs.get_mut("dash:") {
            e.synced_at = None;
        }
        partial_peer
            .fail_next_epoch_mget
            .store(true, Ordering::Release);
        assert!(
            partial_peer
                .get::<String>("dash:mget_fail_r17", &["dash:"], Duration::from_secs(30))
                .await
                .is_none(),
            "failed epoch refresh MGET must fail closed to L2 miss"
        );
        assert!(
            partial_peer
                .get_l1::<String>("dash:mget_fail_r17")
                .is_none()
        );
        if let Some(mut e) = partial_peer.epochs.get_mut("dash:") {
            e.synced_at = None;
        }
        partial_peer
            .fail_next_epoch_mget
            .store(true, Ordering::Release);
        assert!(
            !partial_peer
                .set_checked(
                    "dash:mget_fail_set_r18",
                    &"v".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await,
            "failed epoch refresh MGET must fail set_checked L2 write cleanly"
        );

        // 7f-c. Concurrent flushes sharing the same pending_bump_seq: late Flush B after Flush A + partial invalidation must preserve synced_at = None.
        let same_seq_cfg = GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: format!("vm2test:sameseq:{}:", uuid::Uuid::new_v4().simple()),
            circuit_failure_threshold: 2,
            circuit_cooldowns_ms: vec![120],
            ..GatewayCacheConfig::default()
        };
        let same_seq_peer = GatewayCache::connect(same_seq_cfg).await;
        let mut same_seq_conn = same_seq_peer.redis_connection().expect("same_seq conn");
        let _: () = redis::cmd("SET")
            .arg(same_seq_peer.epoch_redis_key("entity:"))
            .arg("1")
            .query_async(&mut same_seq_conn)
            .await
            .expect("same_seq entity 1");
        let _: () = redis::cmd("SET")
            .arg(same_seq_peer.epoch_redis_key("dash:"))
            .arg("24")
            .query_async(&mut same_seq_conn)
            .await
            .expect("same_seq dash 24");
        same_seq_peer.record_l2_error();
        same_seq_peer.record_l2_error();
        let (_, same_off_ok) = same_seq_peer
            .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("same_seq_off"))
            .await;
        assert!(!same_off_ok);
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(same_seq_peer.has_redis());

        let ss_ref = &same_seq_peer;
        let ss_key = "dash:same_seq_r18";
        let mut ss_conn_hook = same_seq_peer.redis_connection().expect("ss hook conn");
        let (flushed_same_seq, _) = same_seq_peer
            .flush_pending_prefix_bumps_with_hook(&["dash:".to_string()], || async move {
                assert!(
                    ss_ref
                        .flush_pending_prefix_bumps(&["dash:".to_string()])
                        .await,
                    "Flush A capturing same pending_bump_seq must succeed"
                );
                ss_ref
                    .set(
                        ss_key,
                        &"stale-same-seq-26".to_string(),
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                        &["dash:"],
                    )
                    .await;
                ss_ref.delete_l1(ss_key);
                let _: i64 = redis::cmd("INCR")
                    .arg(ss_ref.epoch_redis_key("dash:"))
                    .query_async(&mut ss_conn_hook)
                    .await
                    .expect("advance dash epoch to 27");
                let partial_payload = RemoteInvalidationPayload {
                    origin: Some("origin-sameseq".to_string()),
                    keys: Vec::new(),
                    prefixes: vec!["entity:".to_string(), "dash:".to_string()],
                    epochs: BTreeMap::from([("entity:".to_string(), 9)]),
                    bypass_l2_keys: Vec::new(),
                    bypass_all_l2: false,
                    committed_billing_ops: Vec::new(),
                    aborted_write_tokens: Vec::new(),
                };
                ss_ref.apply_remote_invalidation(&serde_json::to_string(&partial_payload).unwrap());
            })
            .await;
        assert!(flushed_same_seq);
        assert!(
            same_seq_peer
                .epochs
                .get("dash:")
                .is_some_and(|e| !e.pending_redis_bump
                    && e.confirmed_epoch == 26
                    && e.synced_at.is_none()),
            "late same-seq Flush B after Flush A + partial invalidation must preserve synced_at = None"
        );
        assert!(
            same_seq_peer
                .get::<String>(ss_key, &["dash:"], Duration::from_secs(30))
                .await
                .is_none(),
            "same_seq_peer get must refresh epoch 27 via MGET and miss epoch-26 entry"
        );

        // 7h. set_checked rejects concurrent prefix invalidation during flush await and rejects exact-skipped keys.
        let mut hook_set_conn = same_seq_peer.redis_connection().expect("hook set conn");
        let hook_set_ref = &same_seq_peer;
        let set_aborted = same_seq_peer
            .set_checked_with_after_flush_hook(
                "dash:stale_set_r19",
                &"stale-val-r19".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async move {
                    let _: () = redis::cmd("SET")
                        .arg(hook_set_ref.epoch_redis_key("dash:"))
                        .arg("28")
                        .query_async(&mut hook_set_conn)
                        .await
                        .expect("advance dash epoch to 28");
                    let remote = RemoteInvalidationPayload {
                        origin: Some("origin-r19".to_string()),
                        keys: Vec::new(),
                        prefixes: vec!["dash:".to_string()],
                        epochs: BTreeMap::from([("dash:".to_string(), 28)]),
                        bypass_l2_keys: Vec::new(),
                        bypass_all_l2: false,
                        committed_billing_ops: Vec::new(),
                        aborted_write_tokens: Vec::new(),
                    };
                    hook_set_ref
                        .apply_remote_invalidation(&serde_json::to_string(&remote).unwrap());
                },
            )
            .await;
        assert!(
            !set_aborted,
            "set_checked must fail closed when peer invalidation arrives during flush await"
        );
        assert!(
            same_seq_peer
                .get::<String>("dash:stale_set_r19", &["dash:"], Duration::from_secs(30))
                .await
                .is_none(),
            "stale set_checked must never land in the new epoch-28 Redis namespace"
        );

        let skip_set_payload = RemoteInvalidationPayload {
            origin: Some("origin-skip-r19".to_string()),
            keys: vec!["dash:skip_set_r19".to_string()],
            prefixes: Vec::new(),
            epochs: BTreeMap::new(),
            bypass_l2_keys: vec!["dash:skip_set_r19".to_string()],
            bypass_all_l2: false,
            committed_billing_ops: Vec::new(),
            aborted_write_tokens: Vec::new(),
        };
        same_seq_peer.apply_remote_invalidation(&serde_json::to_string(&skip_set_payload).unwrap());
        assert!(
            !same_seq_peer
                .set_checked(
                    "dash:skip_set_r19",
                    &"should-not-write".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await,
            "set_checked must fail on exact-skipped key"
        );
        assert!(
            same_seq_peer
                .get::<String>("dash:skip_set_r19", &["dash:"], Duration::from_secs(30))
                .await
                .is_none()
        );

        // 7i. Round-20: per-key L1 write ownership across self-bump flush and failed flush cleanup.
        // Case 1: Concurrent newer set B completes while set A pauses after Redis SET following a self-bump flush;
        // set A must NOT overwrite B's newer L1 value when A restores L1.
        same_seq_peer.invalidate_prefix_local("dash:", true);
        let race_key = "dash:r20_owner_race";
        let peer_ref_r20 = &same_seq_peer;
        let set_a_ok = same_seq_peer
            .set_checked_with_hooks(
                race_key,
                &"older-A".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    let set_b_ok = peer_ref_r20
                        .set_checked(
                            race_key,
                            &"newer-B".to_string(),
                            Duration::from_secs(30),
                            Duration::from_secs(30),
                            &["dash:"],
                        )
                        .await;
                    assert!(set_b_ok, "concurrent set B must succeed");
                },
            )
            .await;
        assert!(set_a_ok, "set A must report success after its Redis SET");
        assert_eq!(
            same_seq_peer.get_l1::<String>(race_key),
            Some("newer-B".to_string()),
            "set A self-bump L1 restore must not overwrite newer write B"
        );
        assert!(
            same_seq_peer.active_set_owners.is_empty(),
            "active_set_owners must return to empty after concurrent sets finish"
        );

        // Case 2: Solo self-bump flush restore still repopulates L1 when uncontested.
        same_seq_peer.invalidate_prefix_local("dash:", true);
        assert!(
            same_seq_peer
                .set_checked(
                    "dash:r20_solo_restore",
                    &"solo-val".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        assert_eq!(
            same_seq_peer.get_l1::<String>("dash:r20_solo_restore"),
            Some("solo-val".to_string()),
            "solo self-bump set_checked must still restore L1"
        );
        assert!(same_seq_peer.active_set_owners.is_empty());

        // Case 3: Failed flush when a global bypass arrives during flush await must evict the rejected entry.
        same_seq_peer.invalidate_prefix_local("dash:", true);
        same_seq_peer
            .fail_next_prefix_flush
            .store(true, Ordering::Release);
        let failed_flush_key = "dash:r20_failed_flush";
        let ff_ref = &same_seq_peer;
        let failed_flush_ok = same_seq_peer
            .set_checked_with_after_flush_hook(
                failed_flush_key,
                &"rejected-val".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async move {
                    let bypass_payload = RemoteInvalidationPayload {
                        origin: Some("origin-r20-ff".to_string()),
                        keys: Vec::new(),
                        prefixes: Vec::new(),
                        epochs: BTreeMap::new(),
                        bypass_l2_keys: Vec::new(),
                        bypass_all_l2: true,
                        committed_billing_ops: Vec::new(),
                        aborted_write_tokens: Vec::new(),
                    };
                    ff_ref.apply_remote_invalidation(
                        &serde_json::to_string(&bypass_payload).unwrap(),
                    );
                },
            )
            .await;
        assert!(!failed_flush_ok, "failed flush must return false");
        *same_seq_peer.l2_skip_all_until.lock() = None;
        assert!(
            same_seq_peer.get_l1::<String>(failed_flush_key).is_none(),
            "rejected speculative L1 entry must be evicted when global bypass arrives during failed flush"
        );

        // Case 4: Failed flush cleanup must NOT evict a newer owner's L1 entry.
        same_seq_peer.invalidate_prefix_local("dash:", true);
        same_seq_peer
            .fail_next_prefix_flush
            .store(true, Ordering::Release);
        let failed_owned_key = "dash:r20_failed_flush_owned";
        let ff_owned_ref = &same_seq_peer;
        let failed_owned_ok = same_seq_peer
            .set_checked_with_after_flush_hook(
                failed_owned_key,
                &"stale-A".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async move {
                    let bypass_payload = RemoteInvalidationPayload {
                        origin: Some("origin-r20-ff2".to_string()),
                        keys: Vec::new(),
                        prefixes: Vec::new(),
                        epochs: BTreeMap::new(),
                        bypass_l2_keys: Vec::new(),
                        bypass_all_l2: true,
                        committed_billing_ops: Vec::new(),
                        aborted_write_tokens: Vec::new(),
                    };
                    ff_owned_ref.apply_remote_invalidation(
                        &serde_json::to_string(&bypass_payload).unwrap(),
                    );
                    *ff_owned_ref.l2_skip_all_until.lock() = None;
                    ff_owned_ref.set_l1(
                        failed_owned_key,
                        &"newer-after-bypass".to_string(),
                        Duration::from_secs(30),
                    );
                },
            )
            .await;
        assert!(!failed_owned_ok);
        assert_eq!(
            same_seq_peer.get_l1::<String>(failed_owned_key),
            Some("newer-after-bypass".to_string()),
            "failed flush cleanup must not delete newer writer's L1 entry"
        );
        assert!(same_seq_peer.active_set_owners.is_empty());

        // Case 5 (Round-21): Post-SET unrelated invalidation + concurrent newer write B ("newer-B" != "older-A")
        // must keep B in both L1 and Redis.
        let post_race_key = "dash:r21_post_set_race";
        let peer_r21_a = &same_seq_peer;
        let post_race_ok = same_seq_peer
            .set_checked_with_hooks(
                post_race_key,
                &"older-A".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    let entity_inv = RemoteInvalidationPayload {
                        origin: Some("origin-r21-post1".to_string()),
                        keys: Vec::new(),
                        prefixes: vec!["entity:".to_string()],
                        epochs: BTreeMap::new(),
                        bypass_l2_keys: Vec::new(),
                        bypass_all_l2: false,
                        committed_billing_ops: Vec::new(),
                        aborted_write_tokens: Vec::new(),
                    };
                    peer_r21_a
                        .apply_remote_invalidation(&serde_json::to_string(&entity_inv).unwrap());
                    let ok_b = peer_r21_a
                        .set_checked(
                            post_race_key,
                            &"newer-B".to_string(),
                            Duration::from_secs(30),
                            Duration::from_secs(30),
                            &["dash:"],
                        )
                        .await;
                    assert!(ok_b, "concurrent newer set B must succeed");
                },
            )
            .await;
        assert!(!post_race_ok, "aborted older set A must return false");
        assert_eq!(
            same_seq_peer.get_l1::<String>(post_race_key),
            Some("newer-B".to_string()),
            "aborted older set A post-SET cleanup must preserve newer B in L1"
        );
        let post_race_rkey = same_seq_peer
            .resolve_redis_key_checked(post_race_key, &["dash:"])
            .await
            .expect("resolve post_race_rkey");
        let mut r21_conn = same_seq_peer.redis_connection().expect("r21 conn");
        let post_race_redis: Option<String> = redis::cmd("GET")
            .arg(&post_race_rkey)
            .query_async(&mut r21_conn)
            .await
            .expect("redis get post_race_key");
        let post_race_unwrapped = post_race_redis
            .as_deref()
            .and_then(|s| GatewayCache::unwrap_redis_envelope(s).ok());
        assert!(
            post_race_unwrapped
                .as_ref()
                .is_some_and(|(t, p)| t.is_some() && *p == "\"newer-B\"")
        );

        // Case 6 (Round-21): Post-SET unrelated invalidation + concurrent newer write B with identical payload
        // must also keep B in both L1 and Redis.
        let post_same_key = "dash:r21_post_set_same";
        let peer_r21_same = &same_seq_peer;
        let post_same_ok = same_seq_peer
            .set_checked_with_hooks(
                post_same_key,
                &"same-val".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    let entity_inv = RemoteInvalidationPayload {
                        origin: Some("origin-r21-same".to_string()),
                        keys: Vec::new(),
                        prefixes: vec!["entity:".to_string()],
                        epochs: BTreeMap::new(),
                        bypass_l2_keys: Vec::new(),
                        bypass_all_l2: false,
                        committed_billing_ops: Vec::new(),
                        aborted_write_tokens: Vec::new(),
                    };
                    peer_r21_same
                        .apply_remote_invalidation(&serde_json::to_string(&entity_inv).unwrap());
                    let ok_b = peer_r21_same
                        .set_checked(
                            post_same_key,
                            &"same-val".to_string(),
                            Duration::from_secs(30),
                            Duration::from_secs(30),
                            &["dash:"],
                        )
                        .await;
                    assert!(ok_b, "identical-payload set B must succeed");
                },
            )
            .await;
        assert!(!post_same_ok);
        assert_eq!(
            same_seq_peer.get_l1::<String>(post_same_key),
            Some("same-val".to_string()),
            "identical-payload newer B must remain in L1"
        );
        let post_same_rkey = same_seq_peer
            .resolve_redis_key_checked(post_same_key, &["dash:"])
            .await
            .expect("resolve post_same_rkey");
        let post_same_redis: Option<String> = redis::cmd("GET")
            .arg(&post_same_rkey)
            .query_async(&mut r21_conn)
            .await
            .expect("redis get post_same_key");
        let post_same_unwrapped = post_same_redis
            .as_deref()
            .and_then(|s| GatewayCache::unwrap_redis_envelope(s).ok());
        assert!(
            post_same_unwrapped
                .as_ref()
                .is_some_and(|(t, p)| t.is_some() && *p == "\"same-val\"")
        );

        // Case 7 (Round-21): Post-SET solo invalidation (no concurrent B) must remove own stale write from L1 and Redis.
        let post_solo_key = "dash:r21_post_set_solo";
        let post_solo_rkey = same_seq_peer
            .resolve_redis_key_checked(post_solo_key, &["dash:"])
            .await
            .expect("resolve post_solo_rkey");
        let peer_r21_solo = &same_seq_peer;
        let post_solo_ok = same_seq_peer
            .set_checked_with_hooks(
                post_solo_key,
                &"stale-solo".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    let bypass_payload = RemoteInvalidationPayload {
                        origin: Some("origin-r21-solo".to_string()),
                        keys: Vec::new(),
                        prefixes: Vec::new(),
                        epochs: BTreeMap::new(),
                        bypass_l2_keys: Vec::new(),
                        bypass_all_l2: true,
                        committed_billing_ops: Vec::new(),
                        aborted_write_tokens: Vec::new(),
                    };
                    peer_r21_solo.apply_remote_invalidation(
                        &serde_json::to_string(&bypass_payload).unwrap(),
                    );
                },
            )
            .await;
        assert!(
            !post_solo_ok,
            "solo post-SET aborted write must return false"
        );
        *same_seq_peer.l2_skip_all_until.lock() = None;
        assert!(
            same_seq_peer.get_l1::<String>(post_solo_key).is_none(),
            "solo aborted write must be removed from L1"
        );
        let post_solo_redis: Option<String> = redis::cmd("GET")
            .arg(&post_solo_rkey)
            .query_async(&mut r21_conn)
            .await
            .expect("redis get post_solo_key");
        assert!(
            post_solo_redis.is_none(),
            "solo aborted write must be removed from Redis"
        );
        assert!(same_seq_peer.active_set_owners.is_empty());

        // Case 8 (Round-22): Cross-replica identical-bytes write B after A aborts must preserve B in Redis & B's L1.
        let replica_b = GatewayCache::connect(GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: same_seq_peer.key_prefix.clone(),
            ..GatewayCacheConfig::default()
        })
        .await;
        let xrep_key = "dash:r22_cross_replica";
        let peer_r22_xrep = &same_seq_peer;
        let rep_b_ref = &replica_b;
        let xrep_a_ok = same_seq_peer
            .set_checked_with_hooks(
                xrep_key,
                &"same-cross-replica".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    let entity_inv = RemoteInvalidationPayload {
                        origin: Some("origin-r22-xrep".to_string()),
                        keys: Vec::new(),
                        prefixes: vec!["entity:".to_string()],
                        epochs: BTreeMap::new(),
                        bypass_l2_keys: Vec::new(),
                        bypass_all_l2: false,
                        committed_billing_ops: Vec::new(),
                        aborted_write_tokens: Vec::new(),
                    };
                    peer_r22_xrep
                        .apply_remote_invalidation(&serde_json::to_string(&entity_inv).unwrap());
                    let b_ok = rep_b_ref
                        .set_checked(
                            xrep_key,
                            &"same-cross-replica".to_string(),
                            Duration::from_secs(30),
                            Duration::from_secs(30),
                            &["dash:"],
                        )
                        .await;
                    assert!(b_ok, "replica B identical-bytes write must succeed");
                },
            )
            .await;
        assert!(!xrep_a_ok, "aborted replica A write must return false");
        assert_eq!(
            replica_b.get_l1::<String>(xrep_key),
            Some("same-cross-replica".to_string()),
            "replica B L1 entry must remain intact"
        );
        let xrep_rkey = replica_b
            .resolve_redis_key_checked(xrep_key, &["dash:"])
            .await
            .expect("resolve xrep_rkey");
        let xrep_redis: Option<String> = redis::cmd("GET")
            .arg(&xrep_rkey)
            .query_async(&mut r21_conn)
            .await
            .expect("redis get xrep_key");
        let xrep_unwrapped = xrep_redis
            .as_deref()
            .and_then(|s| GatewayCache::unwrap_redis_envelope(s).ok());
        assert!(
            xrep_unwrapped
                .as_ref()
                .is_some_and(|(t, p)| t.is_some() && *p == "\"same-cross-replica\"")
        );

        // Case 9 (Round-22): Concurrent read backfilling A's aborted value into L1 before A cleans up
        // must NOT prevent cleanup of L1 or Redis.
        let bf_before_key = "dash:r22_backfill_before";
        let peer_r22_bf1 = &same_seq_peer;
        let bf_before_ok = same_seq_peer
            .set_checked_with_hooks(
                bf_before_key,
                &"stale-backfill".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    let key_inv = RemoteInvalidationPayload {
                        origin: Some("origin-r22-bf1".to_string()),
                        keys: vec![bf_before_key.to_string()],
                        prefixes: Vec::new(),
                        epochs: BTreeMap::new(),
                        bypass_l2_keys: Vec::new(),
                        bypass_all_l2: false,
                        committed_billing_ops: Vec::new(),
                        aborted_write_tokens: Vec::new(),
                    };
                    peer_r22_bf1
                        .apply_remote_invalidation(&serde_json::to_string(&key_inv).unwrap());
                    let fetched = peer_r22_bf1
                        .get::<String>(bf_before_key, &["dash:"], Duration::from_secs(30))
                        .await;
                    assert_eq!(fetched.as_deref(), Some("stale-backfill"));
                },
            )
            .await;
        assert!(!bf_before_ok, "aborted write A must return false");
        assert!(
            same_seq_peer.get_l1::<String>(bf_before_key).is_none(),
            "cleanup must evict L1 entry backfilled with A's aborted write token"
        );
        let bf_before_rkey = same_seq_peer
            .resolve_redis_key_checked(bf_before_key, &["dash:"])
            .await
            .expect("resolve bf_before_rkey");
        let bf_before_redis: Option<String> = redis::cmd("GET")
            .arg(&bf_before_rkey)
            .query_async(&mut r21_conn)
            .await
            .expect("redis get bf_before_key");
        assert!(
            bf_before_redis.is_none(),
            "cleanup must delete Redis entry even after L2->L1 backfill"
        );

        // Case 10 (Round-22/23): Deterministic barrier 5-step race - in-flight read captures stale payload & token
        // before cleanup, pauses until cleanup completes, then resumes and rejects backfill.
        let bf_during_key = "dash:r22_backfill_during";
        let bf_during_rkey = same_seq_peer
            .resolve_redis_key_checked(bf_during_key, &["dash:"])
            .await
            .expect("resolve bf_during_rkey");
        let (tx_captured, rx_captured) = tokio::sync::oneshot::channel::<String>();
        let (tx_release, rx_release) = tokio::sync::oneshot::channel::<()>();
        let tx_captured_arc = Arc::new(tokio::sync::Mutex::new(Some(tx_captured)));
        let rx_captured_arc = Arc::new(tokio::sync::Mutex::new(Some(rx_captured)));
        let rx_release_arc = Arc::new(tokio::sync::Mutex::new(Some(rx_release)));
        let peer_r22_bf2 = Arc::new(same_seq_peer);
        let peer_for_task = Arc::clone(&peer_r22_bf2);
        let reader_handle = Arc::new(tokio::sync::Mutex::new(None));
        let reader_handle_hook = Arc::clone(&reader_handle);

        let bf_during_ok = peer_r22_bf2
            .set_checked_with_hooks(
                bf_during_key,
                &"stale-during-race".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    let key_inv = RemoteInvalidationPayload {
                        origin: Some("origin-r22-bf2".to_string()),
                        keys: vec![bf_during_key.to_string()],
                        prefixes: Vec::new(),
                        epochs: BTreeMap::new(),
                        bypass_l2_keys: Vec::new(),
                        bypass_all_l2: false,
                        committed_billing_ops: Vec::new(),
                        aborted_write_tokens: Vec::new(),
                    };
                    peer_for_task
                        .apply_remote_invalidation(&serde_json::to_string(&key_inv).unwrap());
                    let rx_rel = rx_release_arc.lock().await.take().expect("rx_release");
                    let tx_cap = Arc::clone(&tx_captured_arc);
                    let peer_reader = Arc::clone(&peer_for_task);
                    let handle = tokio::spawn(async move {
                        peer_reader
                            .get_with_hooks::<String, _, _, _, _>(
                                bf_during_key,
                                &["dash:"],
                                Duration::from_secs(30),
                                || async {},
                                move |payload, tok| {
                                    let payload_owned = payload.to_string();
                                    let tok_owned = tok.map(str::to_string);
                                    async move {
                                        assert_eq!(payload_owned, "\"stale-during-race\"");
                                        let tok_str = tok_owned.expect("captured write token");
                                        if let Some(tx) = tx_cap.lock().await.take() {
                                            let _ = tx.send(tok_str);
                                        }
                                        let _ = rx_rel.await;
                                    }
                                },
                            )
                            .await
                    });
                    *reader_handle_hook.lock().await = Some(handle);
                    let rx_cap = rx_captured_arc.lock().await.take().expect("rx_captured");
                    let captured_tok = rx_cap
                        .await
                        .expect("reader must capture stale payload & token");
                    assert!(captured_tok.starts_with(&format!("{}:", peer_for_task.instance_id)));
                },
            )
            .await;
        assert!(!bf_during_ok);
        let _ = tx_release.send(());
        let read_res = reader_handle
            .lock()
            .await
            .take()
            .expect("reader handle")
            .await
            .expect("join reader");
        assert!(
            read_res.is_none(),
            "in-flight reader resuming after A's cleanup must reject stale aborted token"
        );
        assert!(
            peer_r22_bf2.get_l1::<String>(bf_during_key).is_none(),
            "stale in-flight backfill must not populate L1"
        );
        let bf_during_redis: Option<String> = redis::cmd("GET")
            .arg(&bf_during_rkey)
            .query_async(&mut r21_conn)
            .await
            .expect("redis get bf_during_key");
        assert!(bf_during_redis.is_none());
        assert!(peer_r22_bf2.active_set_owners.is_empty());

        // Case 11 (Round-23): Live Redis Pub/Sub cross-replica peer read fencing evicts peer's backfilled L1
        // without clobbering newer identical-bytes peer writes.
        let replica_b_arc = Arc::new(replica_b);
        let (sub_shutdown_tx, sub_shutdown_rx) = tokio::sync::watch::channel(false);
        let (peer_fenced_tx, peer_fenced_rx) = tokio::sync::oneshot::channel::<String>();
        let peer_fenced_tx_arc = Arc::new(std::sync::Mutex::new(Some(peer_fenced_tx)));
        let peer_bf_key = "dash:r23_peer_backfill";
        let peer_fenced_tx_listener = Arc::clone(&peer_fenced_tx_arc);
        replica_b_arc.register_remote_payload_listener(move |payload| {
            if let Some((_, tok)) = payload
                .aborted_write_tokens
                .iter()
                .find(|(k, _)| k == peer_bf_key)
            {
                if let Ok(mut guard) = peer_fenced_tx_listener.lock() {
                    if let Some(tx) = guard.take() {
                        let _ = tx.send(tok.clone());
                    }
                }
            }
        });
        let sub_handle = spawn_redis_invalidation_subscriber(
            redis_url.clone(),
            Arc::clone(&replica_b_arc),
            sub_shutdown_rx,
        );
        let inv_channel = replica_b_arc.invalidation_channel();
        for _ in 0..100 {
            let numsub: (String, i64) = redis::cmd("PUBSUB")
                .arg("NUMSUB")
                .arg(&inv_channel)
                .query_async(&mut r21_conn)
                .await
                .unwrap_or_else(|_| (inv_channel.clone(), 0));
            if numsub.1 >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let peer_a_c11 = Arc::clone(&peer_r22_bf2);
        let rep_b_c11 = Arc::clone(&replica_b_arc);
        let peer_bf_ok = peer_r22_bf2
            .set_checked_with_hooks(
                peer_bf_key,
                &"stale-peer-bf".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    let key_inv = RemoteInvalidationPayload {
                        origin: Some("origin-r23-peer-bf".to_string()),
                        keys: vec![peer_bf_key.to_string()],
                        prefixes: Vec::new(),
                        epochs: BTreeMap::new(),
                        bypass_l2_keys: Vec::new(),
                        bypass_all_l2: false,
                        committed_billing_ops: Vec::new(),
                        aborted_write_tokens: Vec::new(),
                    };
                    let raw_inv = serde_json::to_string(&key_inv).unwrap();
                    peer_a_c11.apply_remote_invalidation(&raw_inv);
                    rep_b_c11.apply_remote_invalidation(&raw_inv);
                    let peer_hit = rep_b_c11
                        .get::<String>(peer_bf_key, &["dash:"], Duration::from_secs(30))
                        .await;
                    assert_eq!(peer_hit.as_deref(), Some("stale-peer-bf"));
                },
            )
            .await;
        assert!(!peer_bf_ok);
        let fenced_tok = tokio::time::timeout(Duration::from_secs(3), peer_fenced_rx)
            .await
            .expect("peer subscriber timeout")
            .expect("peer fenced token");
        assert!(fenced_tok.starts_with(&format!("{}:", peer_r22_bf2.instance_id)));
        assert!(
            replica_b_arc.get_l1::<String>(peer_bf_key).is_none(),
            "peer L1 entry backfilled before A cleanup must be evicted via aborted_write_tokens"
        );
        let peer_bf_rkey = replica_b_arc
            .resolve_redis_key_checked(peer_bf_key, &["dash:"])
            .await
            .expect("resolve peer_bf_rkey");
        let peer_bf_redis: Option<String> = redis::cmd("GET")
            .arg(&peer_bf_rkey)
            .query_async(&mut r21_conn)
            .await
            .expect("redis get peer_bf_key");
        assert!(peer_bf_redis.is_none());

        // Newer identical-bytes write on replica_b survives receiving peer A's older aborted token.
        assert!(
            replica_b_arc
                .set_checked(
                    "dash:r23_peer_safe_same",
                    &"same-peer-safe".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        let safe_abort_payload = RemoteInvalidationPayload {
            origin: Some("other-replica".to_string()),
            keys: Vec::new(),
            prefixes: Vec::new(),
            epochs: BTreeMap::new(),
            bypass_l2_keys: Vec::new(),
            bypass_all_l2: false,
            committed_billing_ops: Vec::new(),
            aborted_write_tokens: vec![(
                "dash:r23_peer_safe_same".to_string(),
                "other-replica:99999".to_string(),
            )],
        };
        replica_b_arc
            .apply_remote_invalidation(&serde_json::to_string(&safe_abort_payload).unwrap());
        assert_eq!(
            replica_b_arc.get_l1::<String>("dash:r23_peer_safe_same"),
            Some("same-peer-safe".to_string()),
            "peer identical-bytes write with distinct token must survive remote abort"
        );
        let _ = sub_shutdown_tx.send(true);
        let _ = sub_handle.await;

        // Case 12 (Round-23): 256-token FIFO overflow evicts the aborted token while a reader is paused,
        // so the reader's eviction-epoch check still rejects the stale backfill cleanly.
        let fifo_key = "dash:r23_fifo_overflow";
        let (tx_fifo_cap, rx_fifo_cap) = tokio::sync::oneshot::channel::<String>();
        let (tx_fifo_rel, rx_fifo_rel) = tokio::sync::oneshot::channel::<()>();
        let tx_fifo_cap_arc = Arc::new(tokio::sync::Mutex::new(Some(tx_fifo_cap)));
        let rx_fifo_cap_arc = Arc::new(tokio::sync::Mutex::new(Some(rx_fifo_cap)));
        let rx_fifo_rel_arc = Arc::new(tokio::sync::Mutex::new(Some(rx_fifo_rel)));
        let fifo_handle = Arc::new(tokio::sync::Mutex::new(None));
        let fifo_handle_hook = Arc::clone(&fifo_handle);
        let peer_fifo_hook = Arc::clone(&peer_r22_bf2);

        let fifo_set_ok = peer_r22_bf2
            .set_checked_with_hooks(
                fifo_key,
                &"stale-fifo".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    let key_inv = RemoteInvalidationPayload {
                        origin: Some("origin-r23-fifo".to_string()),
                        keys: vec![fifo_key.to_string()],
                        prefixes: Vec::new(),
                        epochs: BTreeMap::new(),
                        bypass_l2_keys: Vec::new(),
                        bypass_all_l2: false,
                        committed_billing_ops: Vec::new(),
                        aborted_write_tokens: Vec::new(),
                    };
                    peer_fifo_hook
                        .apply_remote_invalidation(&serde_json::to_string(&key_inv).unwrap());
                    let rx_rel = rx_fifo_rel_arc.lock().await.take().expect("rx_fifo_rel");
                    let tx_cap = Arc::clone(&tx_fifo_cap_arc);
                    let reader = Arc::clone(&peer_fifo_hook);
                    let handle = tokio::spawn(async move {
                        reader
                            .get_with_hooks::<String, _, _, _, _>(
                                fifo_key,
                                &["dash:"],
                                Duration::from_secs(30),
                                || async {},
                                move |payload, tok| {
                                    let payload_owned = payload.to_string();
                                    let tok_owned = tok.map(str::to_string);
                                    async move {
                                        assert_eq!(payload_owned, "\"stale-fifo\"");
                                        let tok_str = tok_owned.expect("fifo token");
                                        if let Some(tx) = tx_cap.lock().await.take() {
                                            let _ = tx.send(tok_str);
                                        }
                                        let _ = rx_rel.await;
                                    }
                                },
                            )
                            .await
                    });
                    *fifo_handle_hook.lock().await = Some(handle);
                    let rx_cap = rx_fifo_cap_arc.lock().await.take().expect("rx_fifo_cap");
                    let _ = rx_cap.await.expect("fifo reader captured token");
                },
            )
            .await;
        assert!(!fifo_set_ok);
        for idx in 0..MAX_ABORTED_WRITE_TOKENS {
            peer_r22_bf2.record_aborted_write_token(&format!("overflow:{idx}"));
        }
        let _ = tx_fifo_rel.send(());
        let fifo_read_res = fifo_handle
            .lock()
            .await
            .take()
            .expect("fifo handle")
            .await
            .expect("join fifo reader");
        assert!(
            fifo_read_res.is_none(),
            "paused read outliving 256-token FIFO history must fail closed"
        );
        assert!(peer_r22_bf2.get_l1::<String>(fifo_key).is_none());
        assert!(peer_r22_bf2.active_set_owners.is_empty());
    }
}
