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
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PG_NOTIFY_CHANNEL: &str = "vm2api_cache_invalidate";

#[derive(Clone, Copy)]
pub enum TurnLeaseOp {
    Claim,
    Renew,
    Release,
}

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
const MAX_PENDING_KEY_INVALIDATIONS: usize = 256;
const BARE_KEY_EPOCH_PREFIX: &str = "__bare__";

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
local genTtl = math.max(tonumber(ARGV[#KEYS + 2]) or 3600000, tonumber(ARGV[2]) or 0)
redis.call('INCR', KEYS[2])
redis.call('PEXPIRE', KEYS[2], genTtl)
return 1
"#;

const DELETE_IF_EQ_LUA: &str = r#"
if redis.call('GET', KEYS[1]) == ARGV[1] then
  return redis.call('DEL', KEYS[1])
end
return 0
"#;

fn set_if_gen_script() -> &'static redis::Script {
    static SCRIPT: OnceLock<redis::Script> = OnceLock::new();
    SCRIPT.get_or_init(|| redis::Script::new(SET_IF_GEN_LUA))
}

fn delete_if_eq_script() -> &'static redis::Script {
    static SCRIPT: OnceLock<redis::Script> = OnceLock::new();
    SCRIPT.get_or_init(|| redis::Script::new(DELETE_IF_EQ_LUA))
}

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
}

#[derive(Debug)]
struct PendingKeyInvalidationSet {
    max_items: usize,
    next_seq: u64,
    entries: HashMap<String, (u64, Vec<String>)>,
    order: VecDeque<String>,
}

impl PendingKeyInvalidationSet {
    fn new(max_items: usize) -> Self {
        Self {
            max_items: max_items.max(1),
            next_seq: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn merge_extra(existing: &mut Vec<String>, extra_prefixes: &[&str]) {
        for &p in extra_prefixes {
            let trimmed = p.trim();
            if !trimmed.is_empty() && !existing.iter().any(|cur| cur == trimmed) {
                existing.push(trimmed.to_string());
            }
        }
    }

    fn insert(&mut self, key: &str, extra_prefixes: &[&str]) -> (u64, Vec<String>) {
        if key.is_empty() {
            return (0, Vec::new());
        }
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        let seq = self.next_seq;
        if let Some((cur_seq, cur_extra)) = self.entries.get_mut(key) {
            *cur_seq = seq;
            Self::merge_extra(cur_extra, extra_prefixes);
            if let Some(pos) = self.order.iter().position(|k| k == key) {
                self.order.remove(pos);
            }
            self.order.push_back(key.to_string());
            return (seq, Vec::new());
        }

        let mut clean_extra = Vec::new();
        Self::merge_extra(&mut clean_extra, extra_prefixes);
        let mut escalated_prefixes = Vec::new();

        while self.entries.len() >= self.max_items {
            while let Some(front) = self.order.front() {
                if self.entries.contains_key(front) {
                    break;
                }
                self.order.pop_front();
            }
            if let Some(old_key) = self.order.pop_front() {
                if let Some((_, old_extra)) = self.entries.remove(&old_key) {
                    let extra_refs: Vec<&str> = old_extra.iter().map(String::as_str).collect();
                    for p in GatewayCache::effective_key_prefixes(&old_key, &extra_refs) {
                        if !escalated_prefixes.contains(&p) {
                            escalated_prefixes.push(p);
                        }
                    }
                }
            } else {
                break;
            }
        }

        let owned = key.to_string();
        self.entries.insert(owned.clone(), (seq, clean_extra));
        self.order.push_back(owned);
        (seq, escalated_prefixes)
    }

    fn get(&self, key: &str) -> Option<(u64, Vec<String>)> {
        self.entries.get(key).cloned()
    }

    fn contains(&self, key: &str) -> bool {
        !key.is_empty() && self.entries.contains_key(key)
    }

    fn keys_snapshot(&self) -> Vec<(String, Vec<String>)> {
        self.entries
            .iter()
            .map(|(k, (_, ext))| (k.clone(), ext.clone()))
            .collect()
    }

    fn remove_if_seq(&mut self, key: &str, expected_seq: u64) -> bool {
        let matches = self
            .entries
            .get(key)
            .is_some_and(|(seq, _)| *seq == expected_seq);
        if !matches {
            return false;
        }
        self.entries.remove(key);
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        true
    }
}

struct BoundedKeyWriteSeq {
    max_items: usize,
    next_seq: u64,
    evicted_watermark: u64,
    entries: HashMap<String, u64>,
    order: VecDeque<(String, u64)>,
}

impl BoundedKeyWriteSeq {
    fn new(max_items: usize) -> Self {
        Self {
            max_items: max_items.max(64),
            next_seq: 0,
            evicted_watermark: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn record(&mut self, key: &str) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        self.entries.insert(key.to_string(), seq);
        self.order.push_back((key.to_string(), seq));
        while self.entries.len() > self.max_items {
            let Some((old_k, old_s)) = self.order.pop_front() else {
                break;
            };
            if self.entries.get(&old_k).copied() == Some(old_s) {
                self.entries.remove(&old_k);
                self.evicted_watermark = self.evicted_watermark.max(old_s);
            }
        }
        if self.order.len() > self.max_items.saturating_mul(2) {
            let entries = &self.entries;
            self.order
                .retain(|(k, s)| entries.get(k).copied() == Some(*s));
        }
        seq
    }

    fn snapshot(&self, key: &str) -> (u64, u64) {
        (self.next_seq, self.entries.get(key).copied().unwrap_or(0))
    }

    fn is_unchanged(&self, key: &str, snap_global: u64, snap_key: u64) -> bool {
        let cur = self.entries.get(key).copied().unwrap_or(0);
        if snap_key != 0 {
            cur == snap_key
        } else {
            cur == 0 && self.evicted_watermark <= snap_global
        }
    }
}

struct ActiveSetOwnerGuard<'a> {
    owners: &'a DashMap<String, u64>,
    counts: &'a DashMap<String, usize>,
    key_write_seq: &'a Mutex<BoundedKeyWriteSeq>,
    key: String,
    seq: u64,
    counted: bool,
}

impl Drop for ActiveSetOwnerGuard<'_> {
    fn drop(&mut self) {
        let is_owner = self.owners.get(&self.key).is_some_and(|v| *v == self.seq);
        if is_owner {
            self.key_write_seq.lock().record(&self.key);
            self.owners.remove_if(&self.key, |_, v| *v == self.seq);
        }
        if self.counted {
            if let dashmap::mapref::entry::Entry::Occupied(mut occ) =
                self.counts.entry(self.key.clone())
            {
                if *occ.get() <= 1 {
                    occ.remove();
                } else {
                    *occ.get_mut() -= 1;
                }
            }
        }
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
    flushed_global_bypass_seq: u64,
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
    hits: AtomicU64,
    misses: AtomicU64,
    errors: AtomicU64,
    circuit_trips: AtomicU64,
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
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            circuit_trips: AtomicU64::new(0),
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

    fn hit_count(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    fn miss_count(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    fn circuit_trip_count(&self) -> u64 {
        self.circuit_trips.load(Ordering::Relaxed)
    }

    fn record_hit(&self) {
        self.hits.fetch_add(1, Ordering::Relaxed);
    }

    fn record_miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    fn metrics_json(&self) -> serde_json::Value {
        let configured = self.is_configured();
        let circuit_open = self.is_circuit_open();
        let connected = !circuit_open && self.is_raw_connected();
        let hits = self.hit_count();
        let misses = self.miss_count();
        let total = hits + misses;
        let hit_rate = if total > 0 {
            serde_json::json!(((hits as f64 / total as f64) * 10_000.0).round() / 10_000.0)
        } else {
            serde_json::Value::Null
        };
        serde_json::json!({
            "configured": configured,
            "connected": connected,
            "circuit_open": circuit_open,
            "circuit_trips": self.circuit_trip_count(),
            "hits": hits,
            "misses": misses,
            "hit_rate": hit_rate,
            "errors": self.error_count(),
        })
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
            self.circuit_trips.fetch_add(1, Ordering::Relaxed);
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
    l1_hits: AtomicU64,
    l1_misses: AtomicU64,
    l1_sets: AtomicU64,
    l1_evictions: AtomicU64,
    invalidate_epoch: Arc<AtomicU64>,
    l1_invalidation_gate: Arc<RwLock<()>>,
    l1_write_seq: AtomicU64,
    active_set_owners: DashMap<String, u64>,
    active_set_counts: DashMap<String, usize>,
    l1_key_write_seq: Mutex<BoundedKeyWriteSeq>,
    pending_key_invalidations: Mutex<PendingKeyInvalidationSet>,
    global_bypass_seq: AtomicU64,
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
            l1_hits: AtomicU64::new(0),
            l1_misses: AtomicU64::new(0),
            l1_sets: AtomicU64::new(0),
            l1_evictions: AtomicU64::new(0),
            invalidate_epoch: Arc::new(AtomicU64::new(0)),
            l1_invalidation_gate: Arc::new(RwLock::new(())),
            l1_write_seq: AtomicU64::new(0),
            active_set_owners: DashMap::new(),
            active_set_counts: DashMap::new(),
            l1_key_write_seq: Mutex::new(BoundedKeyWriteSeq::new(config.l1_max_items.max(64))),
            pending_key_invalidations: Mutex::new(PendingKeyInvalidationSet::new(
                MAX_PENDING_KEY_INVALIDATIONS,
            )),
            global_bypass_seq: AtomicU64::new(0),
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

    pub async fn gemini_turn_lease(
        &self,
        operation: TurnLeaseOp,
        digests: &[String],
        owner: &str,
        ttl: Duration,
    ) -> Option<bool> {
        if digests.is_empty() || owner.is_empty() || ttl.is_zero() {
            return None;
        }
        let mut connection = self.state_redis_connection()?;
        static SCRIPT: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
            redis::Script::new(
                r#"
                local op, owner, ttl = ARGV[1], ARGV[2], ARGV[3]
                if op == 'release' then
                    for _, key in ipairs(KEYS) do
                        if redis.call('GET', key) == owner then redis.call('DEL', key) end
                    end
                    return 1
                end
                for _, key in ipairs(KEYS) do
                    local current = redis.call('GET', key)
                    if (op == 'claim' and current) or (op == 'renew' and current ~= owner) then return 0 end
                end
                for _, key in ipairs(KEYS) do redis.call('SET', key, owner, 'PX', ttl) end
                return 1
                "#,
            )
        });
        let mut invocation = SCRIPT.prepare_invoke();
        for digest in digests {
            invocation.key(self.redis_key(&format!("lock:{{gemini-turn}}:{digest}")));
        }
        let action = match operation {
            TurnLeaseOp::Claim => "claim",
            TurnLeaseOp::Renew => "renew",
            TurnLeaseOp::Release => "release",
        };
        invocation
            .arg(action)
            .arg(owner)
            .arg(ttl.as_millis() as u64);
        self.state_redis_op(invocation.invoke_async(&mut connection))
            .await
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

    pub fn l1_max_items(&self) -> usize {
        self.l1_max_items
    }

    pub fn l1_hit_count(&self) -> u64 {
        self.l1_hits.load(Ordering::Relaxed)
    }

    pub fn l1_miss_count(&self) -> u64 {
        self.l1_misses.load(Ordering::Relaxed)
    }

    pub fn l1_set_count(&self) -> u64 {
        self.l1_sets.load(Ordering::Relaxed)
    }

    pub fn l1_eviction_count(&self) -> u64 {
        self.l1_evictions.load(Ordering::Relaxed)
    }

    pub fn neg_l1_len(&self) -> usize {
        self.neg_l1.len()
    }

    pub fn invalidation_count(&self) -> u64 {
        self.invalidations.load(Ordering::Relaxed)
    }

    pub fn l2_hit_count(&self) -> u64 {
        self.cache_slot.hit_count()
    }

    pub fn l2_miss_count(&self) -> u64 {
        self.cache_slot.miss_count()
    }

    pub fn l2_error_count(&self) -> u64 {
        self.cache_slot.error_count()
    }

    pub fn l2_circuit_trip_count(&self) -> u64 {
        self.cache_slot.circuit_trip_count()
    }

    pub fn state_l2_error_count(&self) -> u64 {
        if let Some(slot) = self.separate_state_slot() {
            slot.error_count()
        } else {
            self.cache_slot.error_count()
        }
    }

    pub fn record_l2_hit(&self) {
        self.cache_slot.record_hit();
    }

    pub fn record_l2_miss(&self) {
        self.cache_slot.record_miss();
    }

    pub fn record_state_l2_hit(&self) {
        if let Some(slot) = self.separate_state_slot() {
            slot.record_hit();
        } else {
            self.cache_slot.record_hit();
        }
    }

    pub fn record_state_l2_miss(&self) {
        if let Some(slot) = self.separate_state_slot() {
            slot.record_miss();
        } else {
            self.cache_slot.record_miss();
        }
    }

    /// Snapshot live L1 + dual-Redis L2 cache metrics aligned with Node's
    /// `MultiTierCacheClient.stats()` / `cacheRuntime.stats()` for `/api/panel/database/metrics`.
    pub fn metrics_snapshot(&self, pg_notify_active: bool) -> serde_json::Value {
        let l1_hits = self.l1_hit_count();
        let l1_misses = self.l1_miss_count();
        let l1_total = l1_hits + l1_misses;
        let l1_hit_rate = if l1_total > 0 {
            serde_json::json!(((l1_hits as f64 / l1_total as f64) * 10_000.0).round() / 10_000.0)
        } else {
            serde_json::Value::Null
        };
        let redis_connected = self.has_redis();
        let state_connected = self.has_state_redis();
        let mode = if redis_connected || state_connected {
            "l1+redis"
        } else if pg_notify_active {
            "l1+pg_notify"
        } else {
            "l1"
        };
        let l2_redis = self.cache_slot.metrics_json();
        let separate = self.separate_state_slot();
        let mut out = serde_json::json!({
            "enabled": true,
            "mode": mode,
            "l1": {
                "size": self.l1_len(),
                "max_items": self.l1_max_items,
                "hits": l1_hits,
                "misses": l1_misses,
                "hit_rate": l1_hit_rate,
                "sets": self.l1_set_count(),
                "evictions": self.l1_eviction_count(),
            },
            "l2_redis": l2_redis,
            "invalidations": self.invalidation_count(),
            "dual_redis": separate.is_some(),
        });
        if let Some(state_slot) = separate {
            if let Some(map) = out.as_object_mut() {
                map.insert("l2_redis_state".into(), state_slot.metrics_json());
            }
        }
        out
    }

    /// Best-effort live `PING` probe against the primary cache Redis connection.
    pub async fn ping_redis(&self) -> Option<(bool, Option<f64>)> {
        let mut conn = self.redis_connection()?;
        let started = Instant::now();
        let res: Option<String> = self
            .redis_op(async { redis::cmd("PING").query_async(&mut conn).await })
            .await;
        let elapsed_ms = (started.elapsed().as_secs_f64() * 1e6).round() / 1e3;
        Some((res.is_some(), res.map(|_| elapsed_ms)))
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
        payload.keys = clean_keys.clone();
        payload.prefixes = clean_prefixes.clone();
        payload.bypass_l2_keys = clean_bypass_keys.clone();

        if clean_keys.is_empty()
            && clean_prefixes.is_empty()
            && payload.epochs.is_empty()
            && clean_bypass_keys.is_empty()
            && !payload.bypass_all_l2
            && payload.committed_billing_ops.is_empty()
        {
            return 0;
        }

        let mut removed = 0usize;
        {
            let _g = self.l1_invalidation_gate.write();
            self.invalidate_epoch.fetch_add(1, Ordering::AcqRel);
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
                if self.is_redis_configured() {
                    removed += self.mark_key_invalidation_pending_locked(k, &[]);
                }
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
                            flushed_global_bypass_seq: 0,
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
                    removed += self.mark_global_bypass_locked(now);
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

    /// Return hierarchical/explicit prefixes, falling back to `BARE_KEY_EPOCH_PREFIX` for prefixless keys.
    fn effective_key_prefixes(key: &str, extra_prefixes: &[&str]) -> Vec<String> {
        let prefixes = Self::extract_key_prefixes(key, extra_prefixes);
        if prefixes.is_empty() {
            vec![BARE_KEY_EPOCH_PREFIX.to_string()]
        } else {
            prefixes
        }
    }

    /// Compute the 10-hex-char SHA-1 prefix-epoch tag for `key`, matching Node's
    /// `_computeEpochTag`.
    pub fn compute_epoch_tag_local(&self, key: &str, extra_prefixes: &[&str]) -> String {
        let prefixes = Self::effective_key_prefixes(key, extra_prefixes);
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
                    flushed_global_bypass_seq: 0,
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

    /// Caller must hold `l1_invalidation_gate` write guard.
    fn mark_global_bypass_locked(&self, now: Instant) -> usize {
        *self.l2_skip_all_until.lock() = Some(now + DEFAULT_L2_SKIP_TTL);
        if !self.is_redis_configured() {
            return 0;
        }
        self.global_bypass_seq.fetch_add(1, Ordering::AcqRel);
        let mut removed = self.l1.len() + self.neg_l1.len();
        self.l1.clear();
        self.neg_l1.clear();
        let mut to_mark: BTreeSet<String> = ALL_CACHE_PREFIXES
            .iter()
            .map(|p| (*p).to_string())
            .collect();
        to_mark.insert(BARE_KEY_EPOCH_PREFIX.to_string());
        for entry in self.epochs.iter() {
            to_mark.insert(entry.key().clone());
        }
        for p in to_mark {
            let (evicted, _) = self.invalidate_prefix_local(&p, true);
            removed += evicted;
        }
        removed
    }

    /// Caller must hold `l1_invalidation_gate` write guard.
    fn mark_key_invalidation_pending_locked(&self, key: &str, extra_prefixes: &[&str]) -> usize {
        if !self.is_redis_configured() || key.is_empty() {
            return 0;
        }
        let (_, escalated_prefixes) = self
            .pending_key_invalidations
            .lock()
            .insert(key, extra_prefixes);
        let mut removed = 0usize;
        for p in escalated_prefixes {
            let (evicted, _) = self.invalidate_prefix_local(&p, true);
            removed += evicted;
        }
        removed
    }

    fn has_pending_invalidation_for(&self, key: &str, prefixes: &[String]) -> bool {
        if self.pending_key_invalidations.lock().contains(key) {
            return true;
        }
        let gseq = self.global_bypass_seq.load(Ordering::Acquire);
        for p in prefixes {
            if let Some(entry) = self.epochs.get(p.as_str()) {
                if entry.pending_redis_bump || (gseq > 0 && entry.flushed_global_bypass_seq < gseq)
                {
                    return true;
                }
            } else if gseq > 0 {
                return true;
            }
        }
        false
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
        gseq_before: u64,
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
                    cur.flushed_global_bypass_seq = cur.flushed_global_bypass_seq.max(gseq_before);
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
                    cur.flushed_global_bypass_seq = cur.flushed_global_bypass_seq.max(gseq_before);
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
                flushed_global_bypass_seq: gseq_before,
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
        let gseq_before = self.global_bypass_seq.load(Ordering::Acquire);
        let mut self_bumps: u64 = 0;
        let (pending, inv_ep_before): (Vec<(String, u64)>, u64) = {
            let _g = self.l1_invalidation_gate.write();
            let mut seen = BTreeSet::new();
            let mut list = Vec::new();
            let mut registered_any = false;
            for p in prefixes {
                if p.is_empty() || !seen.insert(p.clone()) {
                    continue;
                }
                let existing = self.epochs.get(p.as_str()).map(|e| {
                    (
                        e.pending_redis_bump,
                        e.pending_bump_seq,
                        e.flushed_global_bypass_seq,
                    )
                });
                match existing {
                    Some((true, seq, _)) => list.push((p.clone(), seq)),
                    Some((false, _, flushed)) if gseq_before > 0 && flushed < gseq_before => {
                        let (_, seq) = self.invalidate_prefix_local(p, true);
                        registered_any = true;
                        list.push((p.clone(), seq));
                    }
                    None if gseq_before > 0 => {
                        let (_, seq) = self.invalidate_prefix_local(p, true);
                        registered_any = true;
                        list.push((p.clone(), seq));
                    }
                    _ => {}
                }
            }
            if registered_any {
                self.invalidate_epoch.fetch_add(1, Ordering::AcqRel);
                self_bumps = self_bumps.wrapping_add(1);
            }
            (list, self.invalidate_epoch.load(Ordering::Acquire))
        };
        if pending.is_empty() {
            return (true, self_bumps);
        }
        #[cfg(test)]
        if self.fail_next_prefix_flush.swap(false, Ordering::AcqRel) {
            return (false, self_bumps);
        }
        let Some(mut conn) = self.redis_connection() else {
            return (false, self_bumps);
        };
        let mut pipe = redis::pipe();
        for (p, _) in &pending {
            pipe.cmd("INCR").arg(self.epoch_redis_key(p));
        }
        let vals: Option<Vec<i64>> = self
            .redis_op(async { pipe.query_async(&mut conn).await })
            .await;
        let Some(vals) = vals.filter(|v| v.len() == pending.len()) else {
            return (false, self_bumps);
        };
        before_state_update().await;
        let now = Instant::now();
        let _g = self.l1_invalidation_gate.write();
        let same_inv_epoch = self.invalidate_epoch.load(Ordering::Acquire) == inv_ep_before;
        let mut all_cleared = true;
        let mut any_evict = false;
        for ((p, seq_before), ep) in pending.into_iter().zip(vals.into_iter()) {
            let ep_u64 = ep.max(1) as u64;
            let (cleared, should_evict) = self.complete_pending_prefix_bump(
                &p,
                ep_u64,
                now,
                seq_before,
                gseq_before,
                same_inv_epoch,
            );
            if !cleared {
                all_cleared = false;
            }
            if should_evict {
                any_evict = true;
                let _ = self.evict_l1_by_prefix(&p);
            }
        }
        if any_evict {
            self.invalidate_epoch.fetch_add(1, Ordering::AcqRel);
            self_bumps = self_bumps.wrapping_add(1);
        }
        (all_cleared, self_bumps)
    }

    async fn flush_pending_key_invalidation_counting(
        &self,
        key: &str,
        extra_prefixes: &[&str],
    ) -> (bool, u64) {
        if !self.is_redis_configured() || key.is_empty() {
            return (true, 0);
        }
        let Some((seq_before, stored_extra)) = self.pending_key_invalidations.lock().get(key)
        else {
            return (true, 0);
        };
        let mut merged_extra: Vec<String> =
            Vec::with_capacity(extra_prefixes.len() + stored_extra.len());
        for &p in extra_prefixes {
            let t = p.trim();
            if !t.is_empty() && !merged_extra.iter().any(|cur| cur == t) {
                merged_extra.push(t.to_string());
            }
        }
        for p in &stored_extra {
            if !p.is_empty() && !merged_extra.iter().any(|cur| cur == p) {
                merged_extra.push(p.clone());
            }
        }
        let merged_refs: Vec<&str> = merged_extra.iter().map(String::as_str).collect();
        let all_prefixes = Self::effective_key_prefixes(key, &merged_refs);
        let (pref_ok, mut total_bumps) = self
            .flush_pending_prefix_bumps_counting(&all_prefixes)
            .await;
        if !pref_ok {
            return (false, total_bumps);
        }
        let raw_rkey = self.redis_key(key);
        let local_tag = self.compute_epoch_tag_local(key, &merged_refs);
        let local_rkey = if local_tag.is_empty() {
            raw_rkey.clone()
        } else {
            format!("{}v:{}:{}", self.key_prefix, local_tag, key)
        };
        let gen_key = self.gen_redis_key(key);
        let script = invalidate_key_with_gen_script();
        let mut ok = false;
        for _attempt in 0..3 {
            let Some(mut conn) = self.redis_connection() else {
                break;
            };
            let Some(ver) = self
                .read_key_version_raw_with_hook(key, &merged_refs, || async {})
                .await
            else {
                break;
            };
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
        if !ok {
            return (false, total_bumps);
        }
        let _g = self.l1_invalidation_gate.write();
        self.invalidate_epoch.fetch_add(1, Ordering::AcqRel);
        total_bumps = total_bumps.wrapping_add(1);
        self.l1.remove(key);
        self.neg_l1.remove(key);
        if let Some(hash) = key.strip_prefix("apikey:auth:") {
            self.neg_l1.remove(hash);
        }
        let cleared = self
            .pending_key_invalidations
            .lock()
            .remove_if_seq(key, seq_before);
        (cleared, total_bumps)
    }

    pub async fn flush_all_pending_invalidations(&self) {
        if !self.is_redis_configured() || !self.has_redis() {
            return;
        }
        let pending_prefixes: Vec<String> = self
            .epochs
            .iter()
            .filter(|e| e.value().pending_redis_bump)
            .map(|e| e.key().clone())
            .collect();
        if !pending_prefixes.is_empty() {
            let _ = self.flush_pending_prefix_bumps(&pending_prefixes).await;
        }
        let pending_keys = self.pending_key_invalidations.lock().keys_snapshot();
        for (k, extra) in pending_keys {
            let extra_refs: Vec<&str> = extra.iter().map(String::as_str).collect();
            let _ = self
                .flush_pending_key_invalidation_counting(&k, &extra_refs)
                .await;
        }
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
        let prefixes = Self::effective_key_prefixes(key, extra_prefixes);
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
        let prefixes = Self::effective_key_prefixes(key, extra_prefixes);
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
        self.get_l1_raw_locked(key, before_lookup)
    }

    /// Caller must hold `l1_invalidation_gate` read or write guard.
    fn get_l1_raw_locked<F: FnOnce()>(&self, key: &str, before_lookup: F) -> Option<Arc<String>> {
        if self.is_key_l2_skipped(key) || self.pending_key_invalidations.lock().contains(key) {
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
                    self.l1_misses.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
            }
            self.l1_hits.fetch_add(1, Ordering::Relaxed);
            return Some(Arc::clone(&entry.payload));
        }
        self.l1_misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    fn get_l1_or_snapshot_write_seq<T: DeserializeOwned>(
        &self,
        key: &str,
    ) -> Result<T, (u64, u64)> {
        let (raw, snap) = {
            let _g = self.l1_invalidation_gate.read();
            let raw = self.get_l1_raw_locked(key, || {});
            let snap = self.l1_key_write_seq.lock().snapshot(key);
            (raw, snap)
        };
        if let Some(raw) = raw {
            if let Ok(parsed) = serde_json::from_str::<T>(&raw) {
                return Ok(parsed);
            }
        }
        Err(snap)
    }

    pub fn get_l1<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let raw = self.get_l1_raw(key)?;
        serde_json::from_str(&raw).ok()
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
        self.l1_key_write_seq.lock().record(&key);
        self.l1_sets.fetch_add(1, Ordering::Relaxed);
        self.l1.insert(
            key,
            L1Entry {
                payload: Arc::new(payload),
                expires_at,
                write_seq,
            },
        );
    }

    /// Caller must hold `l1_invalidation_gate` write guard.
    fn remove_owned_l1_locked(&self, key: &str, owner_seq: u64) {
        self.l1.remove_if(key, |_, cur| cur.write_seq == owner_seq);
        self.active_set_owners
            .remove_if(key, |_, v| *v == owner_seq);
        self.l1_key_write_seq.lock().record(key);
    }

    /// Caller must hold `l1_invalidation_gate` write guard.
    fn remove_l1_older_than_locked(&self, key: &str, max_write_seq: u64) {
        self.l1
            .remove_if(key, |_, cur| cur.write_seq < max_write_seq);
        self.l1_key_write_seq.lock().record(key);
    }

    fn has_active_set(&self, key: &str) -> bool {
        self.active_set_owners.contains_key(key)
            || self.active_set_counts.get(key).is_some_and(|c| *c > 0)
    }

    pub fn set_l1_raw(&self, key: impl Into<String>, payload: String, ttl: Duration) {
        let _g = self.l1_invalidation_gate.write();
        self.set_l1_raw_locked(key.into(), payload, ttl, None);
    }

    pub fn set_l1<T: Serialize>(&self, key: impl Into<String>, value: &T, ttl: Duration) {
        if let Ok(json) = serde_json::to_string(value) {
            self.set_l1_raw(key, json, ttl);
        }
    }

    pub fn delete_l1(&self, key: &str) -> bool {
        let _g = self.l1_invalidation_gate.write();
        self.invalidate_epoch.fetch_add(1, Ordering::AcqRel);
        self.l1_key_write_seq.lock().record(key);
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
                if self.l1.remove(&k).is_some() {
                    self.l1_evictions.fetch_add(1, Ordering::Relaxed);
                }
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
        self.get_with_hooks(key, extra_prefixes, max_l1_ttl, after_flush, |_| async {})
            .await
    }

    fn resolve_l1_backfill_ttl(pttl: i64, max_l1_ttl: Duration) -> Option<Duration> {
        if pttl > 0 {
            Some(Duration::from_millis(pttl as u64).min(max_l1_ttl))
        } else if pttl == -1 {
            Some(max_l1_ttl)
        } else {
            None
        }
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
        F2: FnOnce(&str) -> Fut2,
        Fut2: std::future::Future<Output = ()>,
    {
        if self.is_key_l2_skipped(key) {
            return None;
        }
        let write_seq_snap = match self.get_l1_or_snapshot_write_seq::<T>(key) {
            Ok(val) => return Some(val),
            Err(snap) => snap,
        };
        let prefixes = Self::effective_key_prefixes(key, extra_prefixes);
        if !self.flush_pending_prefix_bumps(&prefixes).await {
            return None;
        }
        after_flush().await;
        if !self
            .flush_pending_key_invalidation_counting(key, extra_prefixes)
            .await
            .0
        {
            return None;
        }
        if self.is_key_l2_skipped(key) || self.pending_key_invalidations.lock().contains(key) {
            return None;
        }
        let ep_before = self.invalidate_epoch.load(Ordering::Acquire);
        let mut conn = self.redis_connection()?;
        let rkey = self.resolve_redis_key_checked(key, extra_prefixes).await?;
        if self.invalidate_epoch.load(Ordering::Acquire) != ep_before
            || self.is_key_l2_skipped(key)
            || self.pending_key_invalidations.lock().contains(key)
        {
            return None;
        }
        let pipe_res: Option<(Option<String>, i64)> = self
            .redis_op(async {
                redis::pipe()
                    .atomic()
                    .cmd("GET")
                    .arg(&rkey)
                    .cmd("PTTL")
                    .arg(&rkey)
                    .query_async(&mut conn)
                    .await
            })
            .await;
        let Some((maybe_raw, pttl)) = pipe_res else {
            return None;
        };
        let Some(raw) = maybe_raw else {
            self.record_l2_miss();
            return None;
        };
        self.record_l2_hit();
        before_l1_backfill(&raw).await;
        match serde_json::from_str::<T>(&raw) {
            Ok(parsed) => {
                let _g = self.l1_invalidation_gate.write();
                if self.invalidate_epoch.load(Ordering::Acquire) != ep_before
                    || self.is_key_l2_skipped(key)
                    || self.pending_key_invalidations.lock().contains(key)
                {
                    return None;
                }
                let can_backfill = !self.has_active_set(key)
                    && self.l1_key_write_seq.lock().is_unchanged(
                        key,
                        write_seq_snap.0,
                        write_seq_snap.1,
                    );
                if can_backfill {
                    if let Some(backfill_ttl) = Self::resolve_l1_backfill_ttl(pttl, max_l1_ttl) {
                        self.set_l1_raw_locked(key.to_string(), raw, backfill_ttl, None);
                    }
                }
                Some(parsed)
            }
            Err(_) => {
                self.record_l2_error();
                let can_heal = !self.has_active_set(key)
                    && self.l1_key_write_seq.lock().is_unchanged(
                        key,
                        write_seq_snap.0,
                        write_seq_snap.1,
                    );
                if can_heal {
                    let del_script = delete_if_eq_script();
                    let _: Option<i32> = self
                        .redis_op(async {
                            del_script
                                .key(&rkey)
                                .arg(&raw)
                                .invoke_async(&mut conn)
                                .await
                        })
                        .await;
                }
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
        self.set_checked_with_all_hooks(
            key,
            value,
            l1_ttl,
            l2_ttl,
            extra_prefixes,
            after_flush,
            || async {},
            after_redis_set,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn set_checked_with_all_hooks<T: Serialize, F1, Fut1, F2, Fut2, F3, Fut3>(
        &self,
        key: &str,
        value: &T,
        l1_ttl: Duration,
        l2_ttl: Duration,
        extra_prefixes: &[&str],
        after_flush: F1,
        before_eval: F2,
        after_redis_set: F3,
    ) -> bool
    where
        F1: FnOnce() -> Fut1,
        Fut1: std::future::Future<Output = ()>,
        F2: FnOnce() -> Fut2,
        Fut2: std::future::Future<Output = ()>,
        F3: FnOnce() -> Fut3,
        Fut3: std::future::Future<Output = ()>,
    {
        let Ok(json) = serde_json::to_string(value) else {
            return false;
        };
        let prefixes = Self::effective_key_prefixes(key, extra_prefixes);
        let my_seq = self.next_l1_write_seq();
        let mut _owner_guard = ActiveSetOwnerGuard {
            owners: &self.active_set_owners,
            counts: &self.active_set_counts,
            key_write_seq: &self.l1_key_write_seq,
            key: key.to_string(),
            seq: my_seq,
            counted: false,
        };
        let is_redis_backed = !l2_ttl.is_zero() && self.has_redis();
        let ep_start = {
            let _g = self.l1_invalidation_gate.write();
            if self.is_key_l2_skipped(key) {
                return false;
            }
            *self.active_set_counts.entry(key.to_string()).or_insert(0) += 1;
            _owner_guard.counted = true;
            let ep = self.invalidate_epoch.load(Ordering::Acquire);
            if is_redis_backed {
                // Defer L1 publish until Redis CAS succeeds so losing replicas never expose uncommitted values.
                self.active_set_owners.insert(key.to_string(), my_seq);
                self.l1_key_write_seq.lock().record(key);
            } else {
                self.set_l1_raw_locked(key.to_string(), json.clone(), l1_ttl, Some(my_seq));
            }
            ep
        };
        let is_still_owner = || {
            self.active_set_owners
                .get(key)
                .is_some_and(|v| *v == my_seq)
        };
        if l2_ttl.is_zero() || !self.is_redis_configured() {
            return true;
        }
        if !self.has_redis() {
            let _g = self.l1_invalidation_gate.write();
            if self.invalidate_epoch.load(Ordering::Acquire) != ep_start
                || self.is_key_l2_skipped(key)
                || self.has_pending_invalidation_for(key, &prefixes)
            {
                self.remove_owned_l1_locked(key, my_seq);
            }
            return false;
        }
        let (pref_ok, pref_bumps) = self.flush_pending_prefix_bumps_counting(&prefixes).await;
        after_flush().await;
        if !is_still_owner() {
            let _g = self.l1_invalidation_gate.write();
            self.remove_owned_l1_locked(key, my_seq);
            return false;
        }
        if !pref_ok {
            let expected_ep = ep_start.wrapping_add(pref_bumps);
            let _g = self.l1_invalidation_gate.write();
            if self.invalidate_epoch.load(Ordering::Acquire) != expected_ep
                || self.is_key_l2_skipped(key)
                || self.has_pending_invalidation_for(key, &prefixes)
            {
                self.remove_owned_l1_locked(key, my_seq);
            }
            return false;
        }
        let (key_ok, key_bumps) = self
            .flush_pending_key_invalidation_counting(key, extra_prefixes)
            .await;
        let total_bumps = pref_bumps.wrapping_add(key_bumps);
        let expected_ep = ep_start.wrapping_add(total_bumps);
        if !is_still_owner()
            || !key_ok
            || self.invalidate_epoch.load(Ordering::Acquire) != expected_ep
            || self.is_key_l2_skipped(key)
            || self.has_pending_invalidation_for(key, &prefixes)
        {
            let _g = self.l1_invalidation_gate.write();
            self.remove_owned_l1_locked(key, my_seq);
            return false;
        }
        let Some(ver) = self
            .read_key_version_raw_with_hook(key, extra_prefixes, || async {})
            .await
        else {
            let _g = self.l1_invalidation_gate.write();
            if !is_still_owner()
                || self.invalidate_epoch.load(Ordering::Acquire) != expected_ep
                || self.is_key_l2_skipped(key)
                || self.has_pending_invalidation_for(key, &prefixes)
            {
                self.remove_owned_l1_locked(key, my_seq);
            }
            return false;
        };
        if !is_still_owner()
            || self.invalidate_epoch.load(Ordering::Acquire) != expected_ep
            || self.is_key_l2_skipped(key)
            || self.has_pending_invalidation_for(key, &prefixes)
        {
            let _g = self.l1_invalidation_gate.write();
            self.remove_owned_l1_locked(key, my_seq);
            return false;
        }
        before_eval().await;
        let Some(mut conn) = self.redis_connection() else {
            let _g = self.l1_invalidation_gate.write();
            if !is_still_owner()
                || self.invalidate_epoch.load(Ordering::Acquire) != expected_ep
                || self.is_key_l2_skipped(key)
                || self.has_pending_invalidation_for(key, &prefixes)
            {
                self.remove_owned_l1_locked(key, my_seq);
            }
            return false;
        };
        if !is_still_owner()
            || self.invalidate_epoch.load(Ordering::Acquire) != expected_ep
            || self.is_key_l2_skipped(key)
            || self.has_pending_invalidation_for(key, &prefixes)
        {
            let _g = self.l1_invalidation_gate.write();
            self.remove_owned_l1_locked(key, my_seq);
            return false;
        }
        let px = l2_ttl.as_millis().max(1) as u64;
        let script = set_if_gen_script();
        let set_res: Option<i32> = self
            .redis_op(async {
                let mut inv = script.key(&ver.rkey);
                for vk in &ver.version_keys {
                    inv.key(vk);
                }
                inv.arg(&json).arg(px);
                for ev in &ver.expected_versions {
                    inv.arg(ev);
                }
                inv.arg(KEY_GEN_TTL_MS);
                inv.invoke_async(&mut conn).await
            })
            .await;
        match set_res {
            Some(0) => {
                let _g = self.l1_invalidation_gate.write();
                self.remove_owned_l1_locked(key, my_seq);
                false
            }
            None => {
                let _g = self.l1_invalidation_gate.write();
                self.remove_owned_l1_locked(key, my_seq);
                self.remove_l1_older_than_locked(key, my_seq);
                false
            }
            Some(_) => {
                after_redis_set().await;
                let _g = self.l1_invalidation_gate.write();
                if self.invalidate_epoch.load(Ordering::Acquire) != expected_ep
                    || self.is_key_l2_skipped(key)
                    || self.has_pending_invalidation_for(key, &prefixes)
                {
                    self.remove_owned_l1_locked(key, my_seq);
                    self.remove_l1_older_than_locked(key, my_seq);
                    return false;
                }
                if is_still_owner() {
                    self.set_l1_raw_locked(key.to_string(), json.clone(), l1_ttl, Some(my_seq));
                } else {
                    self.remove_l1_older_than_locked(key, my_seq);
                }
                true
            }
        }
    }

    fn gen_redis_key(&self, key: &str) -> String {
        format!("{}gen:{}", self.key_prefix, key)
    }

    pub async fn read_key_gen(&self, key: &str) -> Option<u64> {
        if !self.is_redis_configured() {
            return Some(0);
        }
        let mut conn = self.redis_connection()?;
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
        let prefixes = Self::effective_key_prefixes(key, extra_prefixes);
        if !self.flush_pending_prefix_bumps(&prefixes).await {
            return None;
        }
        if !self
            .flush_pending_key_invalidation_counting(key, extra_prefixes)
            .await
            .0
        {
            return None;
        }
        self.read_key_version_raw_with_hook(key, extra_prefixes, after_mget)
            .await
    }

    async fn read_key_version_raw_with_hook<F, Fut>(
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
        let prefixes = Self::effective_key_prefixes(key, extra_prefixes);
        let mut conn = self.redis_connection()?;
        #[cfg(test)]
        if self.fail_next_epoch_mget.swap(false, Ordering::AcqRel) {
            return None;
        }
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
    #[allow(clippy::too_many_arguments)]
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
        extra_prefixes: &[&str],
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
        let prefixes = Self::effective_key_prefixes(key, extra_prefixes);
        if l2_ttl.is_zero() || !self.has_redis() {
            let is_fresh = {
                let _g = self.l1_invalidation_gate.write();
                if self.invalidate_epoch.load(Ordering::Acquire) == expected_epoch
                    && !self.is_key_l2_skipped(key)
                    && !self.has_pending_invalidation_for(key, &prefixes)
                {
                    self.set_l1_raw_locked(key.to_string(), json, l1_ttl, None);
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
        if self.invalidate_epoch.load(Ordering::Acquire) != expected_epoch
            || self.has_pending_invalidation_for(key, &prefixes)
        {
            return CheckedSetOutcome::StaleGeneration;
        }
        let Some(mut conn) = self.redis_connection() else {
            return CheckedSetOutcome::RedisUnavailable;
        };
        before_eval().await;
        if self.invalidate_epoch.load(Ordering::Acquire) != expected_epoch
            || self.has_pending_invalidation_for(key, &prefixes)
        {
            return CheckedSetOutcome::StaleGeneration;
        }
        let px = l2_ttl.as_millis().max(1) as u64;
        let my_seq = self.l1_write_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let script = set_if_gen_script();
        let set_res: Option<i32> = self
            .redis_op(async {
                let mut inv = script.key(&ver.rkey);
                for vk in &ver.version_keys {
                    inv.key(vk);
                }
                inv.arg(&json).arg(px);
                for ev in &ver.expected_versions {
                    inv.arg(ev);
                }
                inv.arg(KEY_GEN_TTL_MS);
                inv.invoke_async(&mut conn).await
            })
            .await;
        match set_res {
            Some(0) => CheckedSetOutcome::StaleGeneration,
            None => {
                let _g = self.l1_invalidation_gate.write();
                self.remove_l1_older_than_locked(key, my_seq);
                CheckedSetOutcome::RedisUnavailable
            }
            Some(_) => {
                after_eval().await;
                let is_fresh = {
                    let _g = self.l1_invalidation_gate.write();
                    if self.invalidate_epoch.load(Ordering::Acquire) == expected_epoch
                        && !self.has_pending_invalidation_for(key, &prefixes)
                    {
                        self.l2_skip_keys_until.remove(key);
                        self.set_l1_raw_locked(key.to_string(), json.clone(), l1_ttl, None);
                        true
                    } else {
                        self.remove_l1_older_than_locked(key, my_seq);
                        false
                    }
                };
                if is_fresh {
                    CheckedSetOutcome::Written
                } else {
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
        let seq_before = self
            .pending_key_invalidations
            .lock()
            .get(key)
            .map(|(s, _)| s);
        let all_prefixes = Self::effective_key_prefixes(key, extra_prefixes);
        let l2_ok = if !self.is_redis_configured() {
            true
        } else if !self.flush_pending_prefix_bumps(&all_prefixes).await {
            false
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
                let Some(ver) = self
                    .read_key_version_raw_with_hook(key, extra_prefixes, || async {})
                    .await
                else {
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
                    if let Some(sb) = seq_before {
                        self.pending_key_invalidations.lock().remove_if_seq(key, sb);
                    }
                } else {
                    self.mark_key_l2_skipped(key, DEFAULT_L2_SKIP_TTL);
                    let _ = self.mark_key_invalidation_pending_locked(key, extra_prefixes);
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
            if let Some(vals) = vals.filter(|_| l2_ok) {
                let now = Instant::now();
                for ((p, seq_before), ep) in tracked.iter().zip(vals.into_iter()) {
                    let ep_u64 = ep.max(1) as u64;
                    let (_cleared, should_evict) = self.complete_pending_prefix_bump(
                        p,
                        ep_u64,
                        now,
                        *seq_before,
                        0,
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

    /// Control-plane write fan-out. Synchronously drops `keys` / `prefixes` from L1 + negative L1
    /// and notifies listeners (auth snapshots, metadata wake, …); with Redis configured they stay
    /// marked pending, so no L2 read can serve the pre-write value, until a spawned task completes
    /// the Redis DEL / epoch INCR and broadcasts to peers (Redis Pub/Sub, PG NOTIFY fallback; keys
    /// whose Redis DEL failed also go out as `bypass_l2_keys`). Outside a Tokio runtime only the
    /// local part runs; pending bumps then flush on the next L2 read.
    pub fn invalidate_and_publish(
        self: &Arc<Self>,
        keys: Vec<String>,
        prefixes: Vec<String>,
        reason: Option<&str>,
        db: Option<StoreDatabase>,
    ) -> usize {
        let keys: Vec<String> = keys
            .into_iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        let mut removed = 0usize;
        if !keys.is_empty() {
            {
                let _g = self.l1_invalidation_gate.write();
                self.invalidate_epoch.fetch_add(1, Ordering::AcqRel);
                for k in &keys {
                    removed += usize::from(self.l1.remove(k).is_some());
                    removed += usize::from(self.neg_l1.remove(k).is_some());
                    if let Some(hash) = k.strip_prefix("apikey:auth:") {
                        removed += usize::from(self.neg_l1.remove(hash).is_some());
                    }
                    removed += self.mark_key_invalidation_pending_locked(k, &[]);
                }
            }
            self.invalidations.fetch_add(1, Ordering::Relaxed);
        }
        removed += self
            .invalidate_prefixes_internal(&prefixes, reason, self.is_redis_configured())
            .0;
        // Keys notify listeners with their own namespace (`apikey:auth:`, `entity:user:id:`, …).
        let key_namespaces: Vec<String> = keys
            .iter()
            .filter_map(|k| Self::extract_key_prefixes(k, &[]).pop())
            .filter(|p| !prefixes.contains(p))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if !key_namespaces.is_empty() {
            let listeners = self.listeners.read().clone();
            for listener in listeners {
                listener(&key_namespaces, reason);
            }
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let cache = Arc::clone(self);
            handle.spawn(async move {
                cache.flush_all_pending_invalidations().await;
                let bypass: Vec<String> = {
                    let pending = cache.pending_key_invalidations.lock();
                    keys.iter()
                        .filter(|k| pending.contains(k))
                        .cloned()
                        .collect()
                };
                cache
                    .publish_invalidation_payload(
                        &keys,
                        &prefixes,
                        &bypass,
                        false,
                        &[],
                        db.as_ref(),
                    )
                    .await;
            });
        }
        removed
    }

    fn evict_l1_by_prefix(&self, prefix: &str) -> usize {
        if prefix.is_empty() {
            return 0;
        }
        let is_bare = prefix == BARE_KEY_EPOCH_PREFIX;
        let mut removed = 0usize;
        let l1_keys: Vec<String> = self
            .l1
            .iter()
            .filter(|e| {
                if is_bare {
                    !e.key().contains(':')
                } else {
                    e.key().starts_with(prefix)
                }
            })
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
            .filter(|e| {
                if is_bare {
                    !e.key().contains(':')
                } else {
                    e.key().starts_with(prefix) || prefix.starts_with("apikey:")
                }
            })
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
                    flushed_global_bypass_seq: 0,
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
                cache.flush_all_pending_invalidations().await;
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
                cache.flush_all_pending_invalidations().await;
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

    #[test]
    fn bounded_key_write_seq_tracks_overflow_and_compacts_hot_keys() {
        let mut tracker = BoundedKeyWriteSeq::new(64);
        let snap_absent = tracker.snapshot("dash:absent");
        assert!(tracker.is_unchanged("dash:absent", snap_absent.0, snap_absent.1));

        // Repeated writes to one hot key must compact tombstones and stay bounded.
        for _ in 0..500 {
            tracker.record("dash:hot");
        }
        assert!(tracker.entries.len() <= 64);
        assert!(tracker.order.len() <= 128);
        assert!(tracker.is_unchanged("dash:absent", snap_absent.0, snap_absent.1));

        // Recording a write to `dash:absent` and overflowing >64 distinct keys updates evicted_watermark.
        let snap_before = tracker.snapshot("dash:target");
        tracker.record("dash:target");
        assert!(!tracker.is_unchanged("dash:target", snap_before.0, snap_before.1));
        for i in 0..80 {
            tracker.record(&format!("dash:evict:{i}"));
        }
        assert!(tracker.entries.len() <= 64);
        assert!(
            !tracker.is_unchanged("dash:target", snap_before.0, snap_before.1),
            "evicted write must still fail closed via evicted_watermark"
        );
    }

    #[test]
    fn get_l1_reentrant_deserialize_does_not_deadlock() {
        use serde::de;
        use std::cell::RefCell;

        thread_local! {
            static REENTRANT_CACHE: RefCell<Option<Arc<GatewayCache>>> = const { RefCell::new(None) };
        }

        #[derive(Debug, PartialEq)]
        struct ReentrantVal(String);

        impl<'de> serde::Deserialize<'de> for ReentrantVal {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let s = String::deserialize(deserializer).map_err(de::Error::custom)?;
                REENTRANT_CACHE.with(|slot| {
                    if let Some(cache) = slot.borrow().as_ref() {
                        cache.set_l1(
                            "dash:reentrant_side",
                            &"ok".to_string(),
                            Duration::from_secs(30),
                        );
                    }
                });
                Ok(Self(s))
            }
        }

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        cache.set_l1(
            "dash:reentrant_key",
            &"hello".to_string(),
            Duration::from_secs(30),
        );
        REENTRANT_CACHE.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&cache)));

        let got = cache.get_l1_or_snapshot_write_seq::<ReentrantVal>("dash:reentrant_key");
        REENTRANT_CACHE.with(|slot| *slot.borrow_mut() = None);

        assert_eq!(got, Ok(ReentrantVal("hello".to_string())));
        assert_eq!(
            cache.get_l1::<String>("dash:reentrant_side").as_deref(),
            Some("ok")
        );
    }

    #[test]
    fn active_set_owner_guard_drop_records_write_seq_and_clears_owner() {
        let owners = DashMap::new();
        let counts = DashMap::new();
        let key_write_seq = Mutex::new(BoundedKeyWriteSeq::new(64));
        owners.insert("dash:guard_key".to_string(), 42);
        counts.insert("dash:guard_key".to_string(), 1);
        let snap = key_write_seq.lock().snapshot("dash:guard_key");

        {
            let _guard = ActiveSetOwnerGuard {
                owners: &owners,
                counts: &counts,
                key_write_seq: &key_write_seq,
                key: "dash:guard_key".to_string(),
                seq: 42,
                counted: true,
            };
        }

        assert!(owners.is_empty());
        assert!(counts.is_empty());
        assert!(
            !key_write_seq
                .lock()
                .is_unchanged("dash:guard_key", snap.0, snap.1)
        );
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
        let mut inv = script.key(cache.gen_redis_key(key3));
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

        // 5b. Guarded set keeps L1 empty while SET_IF_GEN_LUA is pending, rejects before_eval invalidation with StaleGeneration,
        // and fences after_eval failed-DEL bypass_l2_keys via persistent pending_key_invalidations.
        let pend_hook_key = "apikey:auth:pend_hook_k";
        let pend_hook_ver = cache
            .read_key_version(pend_hook_key, &["apikey:", "apikey:auth:"])
            .await
            .expect("pend_hook_ver");
        let pend_hook_ep = cache.invalidate_epoch();
        let peer_inv_5b = GatewayCache::connect(GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: cache.key_prefix.clone(),
            ..GatewayCacheConfig::default()
        })
        .await;
        let pend_before_outcome = cache_ref
            .set_checked_if_epoch_and_gen_with_hook(
                pend_hook_key,
                &"should-not-stick-before".to_string(),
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
                    assert!(
                        peer_inv_5b
                            .invalidate_key_checked(pend_hook_key, &["apikey:", "apikey:auth:"])
                            .await
                    );
                },
                || async {},
            )
            .await;
        assert_eq!(pend_before_outcome, CheckedSetOutcome::StaleGeneration);
        assert!(cache.get_l1::<String>(pend_hook_key).is_none());
        let no_stick_l2: Option<String> = redis::cmd("GET")
            .arg(&pend_hook_ver.rkey)
            .query_async(&mut raw_conn)
            .await
            .expect("raw get pend_hook_ver");
        assert!(no_stick_l2.is_none());

        let pend_hook_ver2 = cache
            .read_key_version(pend_hook_key, &["apikey:", "apikey:auth:"])
            .await
            .expect("pend_hook_ver2");
        let pend_hook_ep2 = cache.invalidate_epoch();
        let pend_outcome = cache_ref
            .set_checked_if_epoch_and_gen_with_hook(
                pend_hook_key,
                &"should-not-stick".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["apikey:", "apikey:auth:"],
                pend_hook_ep2,
                Some(&pend_hook_ver2),
                || async {},
                || async {
                    cache_ref.apply_remote_invalidation(
                        r#"{"origin":"peer-r13c","keys":["apikey:auth:pend_hook_k"],"bypass_l2_keys":["apikey:auth:pend_hook_k"]}"#,
                    );
                },
            )
            .await;
        assert_eq!(pend_outcome, CheckedSetOutcome::StaleGeneration);
        assert!(cache.get_l1::<String>(pend_hook_key).is_none());
        cache.l2_skip_keys_until.remove(pend_hook_key);
        assert!(
            cache
                .get::<String>(
                    pend_hook_key,
                    &["apikey:", "apikey:auth:"],
                    Duration::from_secs(30)
                )
                .await
                .is_none()
        );
        let cleaned_l2: Option<String> = redis::cmd("GET")
            .arg(&pend_hook_ver2.rkey)
            .query_async(&mut raw_conn)
            .await
            .expect("raw get pend_hook_ver2");
        assert!(
            cleaned_l2.is_none(),
            "post-EVAL bypass_l2_keys must flush pending_key_invalidations and clean L2 entry"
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
                            {
                                if let Some(mut c2) = cache_ref.redis_connection() {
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
        assert_eq!(
            kept_raw.as_deref(),
            Some("\"keep-on-exhaust\""),
            "every aborted -1 attempt must preserve the live Redis key as pure JSON"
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
                .is_some_and(|e| !e.pending_redis_bump && e.confirmed_epoch > ep_conf)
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
                flushed_global_bypass_seq: 0,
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
                flushed_global_bypass_seq: 0,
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
        assert_eq!(post_race_redis.as_deref(), Some("\"newer-B\""));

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
        assert_eq!(post_same_redis.as_deref(), Some("\"same-val\""));

        // Case 7 (Round-21/24): Post-SET solo bypass_all_l2 invalidation clears own L1, bumps global_bypass_seq,
        // and causes subsequent read (even after l2_skip_all_until expires) to flush epoch INCR and miss.
        let post_solo_key = "dash:r21_post_set_solo";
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
        assert!(
            same_seq_peer
                .get::<String>(post_solo_key, &["dash:"], Duration::from_secs(30))
                .await
                .is_none(),
            "global bypass seq flush must orphan solo aborted Redis entry across epoch bump"
        );
        assert!(same_seq_peer.active_set_owners.is_empty());

        // Case 8 (Round-22/24): Cross-replica identical-bytes write B after A aborts must preserve B in Redis & B's L1 as pure JSON.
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
        assert_eq!(xrep_redis.as_deref(), Some("\"same-cross-replica\""));

        // Case 9 (Round-24): Unguarded set_checked uses SET_IF_GEN_LUA; concurrent exact-key invalidate
        // before EVAL returns StaleGeneration (0) so zero stale bytes ever land in Redis or L1.
        let r24_pre_key = "dash:r24_pre_eval_inv";
        let rep_b_c9 = &replica_b;
        let pre_eval_ok = same_seq_peer
            .set_checked_with_all_hooks(
                r24_pre_key,
                &"stale-pre-eval".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    assert!(
                        rep_b_c9
                            .invalidate_key_checked(r24_pre_key, &["dash:"])
                            .await
                    );
                },
                || async {},
            )
            .await;
        assert!(
            !pre_eval_ok,
            "unguarded set_checked beaten by key invalidation before EVAL must abort"
        );
        assert!(same_seq_peer.get_l1::<String>(r24_pre_key).is_none());
        let r24_pre_rkey = replica_b
            .resolve_redis_key_checked(r24_pre_key, &["dash:"])
            .await
            .expect("resolve r24_pre_rkey");
        let r24_pre_redis: Option<String> = redis::cmd("GET")
            .arg(&r24_pre_rkey)
            .query_async(&mut r21_conn)
            .await
            .expect("get r24_pre_rkey");
        assert!(r24_pre_redis.is_none());
        assert!(same_seq_peer.active_set_owners.is_empty());

        // Case 10 (Round-24): Persistent pending_key_invalidations survives l2_skip_keys_until expiry and reconnect;
        // once Redis recovers, first get() flushes INVALIDATE_KEY_WITH_GEN_LUA, deletes stale L2, bumps gen:key,
        // and blocks delayed stale SET_IF_GEN_LUA.
        let persist_cache = GatewayCache::connect(GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: format!("vm2test:r24pend:{}:", uuid::Uuid::new_v4().simple()),
            ..GatewayCacheConfig::default()
        })
        .await;
        let r24_pend_key = "dash:r24_persist_pend";
        assert!(
            persist_cache
                .set_checked(
                    r24_pend_key,
                    &"stale-persist".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        let stale_ver_c10 = persist_cache
            .read_key_version(r24_pend_key, &["dash:"])
            .await
            .expect("stale_ver_c10");
        let stale_ep_c10 = persist_cache.invalidate_epoch();
        persist_cache.delete_l1(r24_pend_key);
        let byp_msg_c10 = serde_json::json!({
            "origin": "peer-r24-pend",
            "keys": [r24_pend_key],
            "prefixes": [],
            "bypass_l2_keys": [r24_pend_key],
        })
        .to_string();
        persist_cache.apply_remote_invalidation(&byp_msg_c10);
        // Simulate skip TTL expiry AND reconnect L1 wipe while pending_key_invalidations must remain intact.
        persist_cache.l2_skip_keys_until.clear();
        persist_cache.invalidate_all_after_reconnect("test_reconnect_keeps_pending_key");
        persist_cache.set_l1(
            r24_pend_key,
            &"poison-l1".to_string(),
            Duration::from_secs(30),
        );
        assert!(
            persist_cache.get_l1::<String>(r24_pend_key).is_none(),
            "get_l1 must stay suppressed after reconnect/TTL expiry while pending_key_invalidations holds key"
        );
        // Simulate Redis circuit open: get() must still fail closed.
        for _ in 0..DEFAULT_CIRCUIT_FAILURE_THRESHOLD {
            persist_cache.record_l2_error();
        }
        assert!(persist_cache.is_redis_circuit_open());
        assert!(
            persist_cache
                .get::<String>(r24_pend_key, &["dash:"], Duration::from_secs(30))
                .await
                .is_none()
        );
        // Circuit recovers -> next get() flushes INVALIDATE_KEY_WITH_GEN_LUA, deletes L2, bumps gen:key.
        persist_cache.record_l2_success();
        assert!(!persist_cache.is_redis_circuit_open());
        assert!(
            persist_cache
                .get::<String>(r24_pend_key, &["dash:"], Duration::from_secs(30))
                .await
                .is_none(),
            "recovery get must flush pending_key_invalidations and miss stale Redis value"
        );
        let pend_redis_after: Option<String> = redis::cmd("GET")
            .arg(&stale_ver_c10.rkey)
            .query_async(&mut r21_conn)
            .await
            .expect("get stale_ver_c10");
        assert!(pend_redis_after.is_none());
        assert!(
            persist_cache.read_key_gen(r24_pend_key).await.unwrap_or(0) >= 1,
            "recovery flush must bump gen:key"
        );
        assert_eq!(
            persist_cache
                .set_checked_if_epoch_and_gen(
                    r24_pend_key,
                    &"delayed-stale-write".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    stale_ep_c10,
                    Some(&stale_ver_c10),
                )
                .await,
            CheckedSetOutcome::StaleGeneration,
            "delayed guarded write with pre-flush gen must be rejected"
        );

        // Case 11 (Round-24): 256-entry PendingKeyInvalidationSet FIFO overflow escalates evicted key's
        // prefix to pending_redis_bump = true and survives reconnect/TTL expiry.
        let fifo_cache = GatewayCache::connect(GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: format!("vm2test:r24fifo:{}:", uuid::Uuid::new_v4().simple()),
            ..GatewayCacheConfig::default()
        })
        .await;
        let fifo_old_key = "dash:r24_fifo_victim";
        assert!(
            fifo_cache
                .set_checked(
                    fifo_old_key,
                    &"stale-fifo-victim".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        fifo_cache.delete_l1(fifo_old_key);
        let victim_msg = serde_json::json!({
            "origin": "peer-fifo",
            "keys": [fifo_old_key],
            "prefixes": [],
            "bypass_l2_keys": [fifo_old_key],
        })
        .to_string();
        fifo_cache.apply_remote_invalidation(&victim_msg);
        for idx in 0..MAX_PENDING_KEY_INVALIDATIONS {
            let overflow_k = format!("entity:r24_fill_{idx}");
            let fill_msg = serde_json::json!({
                "origin": "peer-fifo",
                "keys": [overflow_k],
                "prefixes": [],
                "bypass_l2_keys": [overflow_k],
            })
            .to_string();
            fifo_cache.apply_remote_invalidation(&fill_msg);
        }
        assert!(
            fifo_cache
                .epochs
                .get("dash:")
                .is_some_and(|e| e.pending_redis_bump),
            "evicted prefixed key must escalate its dash: prefix to pending_redis_bump"
        );
        fifo_cache.l2_skip_keys_until.clear();
        fifo_cache.invalidate_all_after_reconnect("fifo_reconnect");
        assert!(
            fifo_cache
                .get::<String>(fifo_old_key, &["dash:"], Duration::from_secs(30))
                .await
                .is_none(),
            "escalated dash: prefix bump must orphan stale victim across reconnect"
        );
        assert!(
            fifo_cache
                .epochs
                .get("dash:")
                .is_some_and(|e| !e.pending_redis_bump && e.confirmed_epoch >= 1)
        );

        // Case 12 (Round-24): Prefixless bypass_all_l2 increments global_bypass_seq for custom prefixes
        // across reconnect & skip expiry, AND atomic MULTI/EXEC GET+PTTL caps L1 TTL.
        let global_cache = GatewayCache::connect(GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: format!("vm2test:r24glob:{}:", uuid::Uuid::new_v4().simple()),
            ..GatewayCacheConfig::default()
        })
        .await;
        let custom_key = "customr24:item";
        assert!(
            global_cache
                .set_checked(
                    custom_key,
                    &"stale-custom".to_string(),
                    Duration::from_secs(30),
                    Duration::from_millis(1200),
                    &["customr24:"],
                )
                .await
        );
        global_cache.delete_l1(custom_key);
        let pttl_hit = global_cache
            .get::<String>(custom_key, &["customr24:"], Duration::from_secs(30))
            .await;
        assert_eq!(pttl_hit.as_deref(), Some("stale-custom"));
        let ttl_entry = global_cache.l1.get(custom_key).expect("backfilled l1");
        let rem_ms = ttl_entry
            .expires_at
            .map(|e| e.saturating_duration_since(Instant::now()).as_millis())
            .unwrap_or(0);
        drop(ttl_entry);
        assert!(
            rem_ms > 0 && rem_ms <= 1250,
            "atomic MULTI/EXEC PTTL must cap L1 TTL"
        );
        global_cache.apply_remote_invalidation(
            r#"{"origin":"peer-global","keys":[],"prefixes":[],"bypass_all_l2":true}"#,
        );
        *global_cache.l2_skip_all_until.lock() = None;
        global_cache.invalidate_all_after_reconnect("global_reconnect");
        assert!(
            global_cache
                .get::<String>(custom_key, &["customr24:"], Duration::from_secs(30))
                .await
                .is_none(),
            "global_bypass_seq must bump customr24: epoch on Redis after reconnect"
        );
        assert!(
            global_cache
                .epochs
                .get("customr24:")
                .is_some_and(|e| !e.pending_redis_bump && e.confirmed_epoch >= 1)
        );
        assert!(same_seq_peer.active_set_owners.is_empty());

        // Case 13 (Round-25): Prefixless (bare) keys overflowing PendingKeyInvalidationSet escalate
        // BARE_KEY_EPOCH_PREFIX, survive skip TTL expiry + reconnect, and fence stale unversioned Redis entries.
        let bare_fifo_cache = GatewayCache::connect(GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: format!("vm2test:r25barefifo:{}:", uuid::Uuid::new_v4().simple()),
            ..GatewayCacheConfig::default()
        })
        .await;
        let bare_victim = "bare_r25_0";
        assert!(
            bare_fifo_cache
                .set_checked(
                    bare_victim,
                    &"stale-bare-fifo".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &[],
                )
                .await
        );
        bare_fifo_cache.delete_l1(bare_victim);
        for idx in 0..=MAX_PENDING_KEY_INVALIDATIONS {
            let bare_k = format!("bare_r25_{idx}");
            let fill_msg = serde_json::json!({
                "origin": "peer-bare-fifo",
                "keys": [bare_k],
                "prefixes": [],
                "bypass_l2_keys": [bare_k],
            })
            .to_string();
            bare_fifo_cache.apply_remote_invalidation(&fill_msg);
        }
        assert!(
            bare_fifo_cache
                .epochs
                .get(BARE_KEY_EPOCH_PREFIX)
                .is_some_and(|e| e.pending_redis_bump),
            "evicted bare key must escalate BARE_KEY_EPOCH_PREFIX to pending_redis_bump"
        );
        bare_fifo_cache.l2_skip_keys_until.clear();
        bare_fifo_cache.invalidate_all_after_reconnect("bare_fifo_reconnect");
        assert!(
            bare_fifo_cache
                .get::<String>(bare_victim, &[], Duration::from_secs(30))
                .await
                .is_none(),
            "bare key FIFO overflow must bump epoch:__bare__ and miss stale L2 across reconnect"
        );
        assert!(
            bare_fifo_cache
                .epochs
                .get(BARE_KEY_EPOCH_PREFIX)
                .is_some_and(|e| !e.pending_redis_bump && e.confirmed_epoch >= 1)
        );
        assert!(
            bare_fifo_cache
                .set_checked(
                    bare_victim,
                    &"fresh-bare-after".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &[],
                )
                .await
        );
        assert_eq!(
            bare_fifo_cache
                .get::<String>(bare_victim, &[], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("fresh-bare-after")
        );

        // Case 14 (Round-25): Prefixless bypass_all_l2 also fences bare keys via global_bypass_seq + BARE_KEY_EPOCH_PREFIX,
        // and PTTL == 0 / invalid negative sentinels skip L1 backfill while PTTL == -1 uses max_l1_ttl.
        assert!(
            global_cache
                .set_checked(
                    "bare_r25_global",
                    &"stale-bare-global".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &[],
                )
                .await
        );
        global_cache.delete_l1("bare_r25_global");
        global_cache.apply_remote_invalidation(
            r#"{"origin":"peer-global-2","keys":[],"prefixes":[],"bypass_all_l2":true}"#,
        );
        *global_cache.l2_skip_all_until.lock() = None;
        global_cache.invalidate_all_after_reconnect("global_bare_reconnect");
        assert!(
            global_cache
                .get::<String>("bare_r25_global", &[], Duration::from_secs(30))
                .await
                .is_none(),
            "global_bypass_seq must bump BARE_KEY_EPOCH_PREFIX and fence bare keys across reconnect"
        );
        let max_cap = Duration::from_secs(30);
        assert_eq!(GatewayCache::resolve_l1_backfill_ttl(0, max_cap), None);
        assert_eq!(GatewayCache::resolve_l1_backfill_ttl(-2, max_cap), None);
        assert_eq!(GatewayCache::resolve_l1_backfill_ttl(-3, max_cap), None);
        assert_eq!(
            GatewayCache::resolve_l1_backfill_ttl(-1, max_cap),
            Some(max_cap)
        );
        assert_eq!(
            GatewayCache::resolve_l1_backfill_ttl(500, max_cap),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            GatewayCache::resolve_l1_backfill_ttl(999_999, max_cap),
            Some(max_cap)
        );

        // Case 15 (Round-26): Delayed L2 read must never overwrite a newer L1 write (`set_checked`, `set_l1`, or active inflight set).
        let r26_cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                redis_url: Some(redis_url.clone()),
                key_prefix: format!("vm2test:r26backfill:{}:", uuid::Uuid::new_v4().simple()),
                ..GatewayCacheConfig::default()
            })
            .await,
        );

        // 15a. Delayed L2 read ("old") completes after concurrent `set_checked("new")`.
        let k_set = "dash:r26_get_vs_set";
        assert!(
            r26_cache
                .set_checked(
                    k_set,
                    &"old".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        r26_cache.delete_l1(k_set);
        let c_set_ref = Arc::clone(&r26_cache);
        let overlapping = r26_cache
            .get_with_hooks::<String, _, _, _, _>(
                k_set,
                &["dash:"],
                Duration::from_secs(30),
                || async {},
                |_| async move {
                    assert!(
                        c_set_ref
                            .set_checked(
                                k_set,
                                &"new".to_string(),
                                Duration::from_secs(30),
                                Duration::from_secs(30),
                                &["dash:"],
                            )
                            .await
                    );
                },
            )
            .await;
        assert_eq!(overlapping.as_deref(), Some("old"));
        assert_eq!(
            r26_cache.get_l1::<String>(k_set).as_deref(),
            Some("new"),
            "delayed L2 read must not overwrite newer set_checked L1 value"
        );
        assert_eq!(
            r26_cache
                .get::<String>(k_set, &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("new")
        );

        // 15b. Delayed L2 read ("old_l1") completes after concurrent `set_l1("new_l1")`.
        let k_l1 = "dash:r26_get_vs_setl1";
        assert!(
            r26_cache
                .set_checked(
                    k_l1,
                    &"old_l1".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        r26_cache.delete_l1(k_l1);
        let c_l1_ref = Arc::clone(&r26_cache);
        let overlapping_l1 = r26_cache
            .get_with_hooks::<String, _, _, _, _>(
                k_l1,
                &["dash:"],
                Duration::from_secs(30),
                || async {},
                |_| async move {
                    c_l1_ref.set_l1(k_l1, &"new_l1".to_string(), Duration::from_secs(30));
                },
            )
            .await;
        assert_eq!(overlapping_l1.as_deref(), Some("old_l1"));
        assert_eq!(
            r26_cache.get_l1::<String>(k_l1).as_deref(),
            Some("new_l1"),
            "delayed L2 read must not overwrite newer set_l1 value"
        );
        assert_eq!(
            r26_cache
                .get::<String>(k_l1, &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("new_l1")
        );

        // 15c-1. Active owner check BEFORE release: reader starts AFTER active_set_owners is installed
        // and L1 is evicted (so `write_seq_snap` matches the writer's initial L1 write and remains
        // `is_unchanged == true`), proving `!active_set_owners.contains_key` alone blocks stale backfill.
        let k_active = "dash:r27_get_while_owner_active";
        assert!(
            r26_cache
                .set_checked(
                    k_active,
                    &"old_owner_live".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        r26_cache.delete_l1(k_active);
        let owner_installed = Arc::new(tokio::sync::Notify::new());
        let get_finished = Arc::new(tokio::sync::Notify::new());

        let set_active_task = {
            let cache = Arc::clone(&r26_cache);
            let owner_installed = Arc::clone(&owner_installed);
            let get_finished = Arc::clone(&get_finished);
            tokio::spawn(async move {
                let inner_cache = Arc::clone(&cache);
                cache
                    .set_checked_with_all_hooks(
                        k_active,
                        &"new_owner_live".to_string(),
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                        &["dash:"],
                        || async {},
                        || async move {
                            // Evict L1 directly without bumping `l1_key_write_seq` while owner stays live.
                            inner_cache.l1.remove(k_active);
                            owner_installed.notify_one();
                            get_finished.notified().await;
                        },
                        || async {},
                    )
                    .await
            })
        };
        owner_installed.notified().await;
        assert!(r26_cache.active_set_owners.contains_key(k_active));
        let active_get_res = r26_cache
            .get::<String>(k_active, &["dash:"], Duration::from_secs(30))
            .await;
        assert_eq!(active_get_res.as_deref(), Some("old_owner_live"));
        assert!(
            r26_cache.l1.get(k_active).is_none(),
            "active_set_owners check alone must prevent stale L2 backfill while write is in flight"
        );
        get_finished.notify_one();
        assert!(set_active_task.await.unwrap());
        assert_eq!(
            r26_cache
                .get::<String>(k_active, &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("new_owner_live")
        );

        // 15c-2. Release fence AFTER owner release: reader starts AFTER owner is installed and L1 evicted
        // (same initial write seq), pauses at backfill while writer commits Redis (total_bumps == 0,
        // L1 still empty) and releases `active_set_owners`; backfill resumes with `!active_set_owners`
        // and only the release write-seq bump blocks stale L1 backfill.
        let k_released = "dash:r27_get_after_owner_release";
        assert!(
            r26_cache
                .set_checked(
                    k_released,
                    &"old_owner_released".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        r26_cache.delete_l1(k_released);
        let owner_installed_rel = Arc::new(tokio::sync::Notify::new());
        let l2_read_captured = Arc::new(tokio::sync::Notify::new());
        let set_completed = Arc::new(tokio::sync::Notify::new());

        let set_release_task = {
            let cache = Arc::clone(&r26_cache);
            let owner_installed_rel = Arc::clone(&owner_installed_rel);
            let l2_read_captured = Arc::clone(&l2_read_captured);
            tokio::spawn(async move {
                let inner_cache = Arc::clone(&cache);
                cache
                    .set_checked_with_all_hooks(
                        k_released,
                        &"new_owner_released".to_string(),
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                        &["dash:"],
                        || async {},
                        || async move {
                            inner_cache.l1.remove(k_released);
                            owner_installed_rel.notify_one();
                            l2_read_captured.notified().await;
                        },
                        || async {},
                    )
                    .await
            })
        };
        owner_installed_rel.notified().await;
        let get_release_task = {
            let cache = Arc::clone(&r26_cache);
            let l2_read_captured = Arc::clone(&l2_read_captured);
            let set_completed = Arc::clone(&set_completed);
            tokio::spawn(async move {
                cache
                    .get_with_hooks::<String, _, _, _, _>(
                        k_released,
                        &["dash:"],
                        Duration::from_secs(30),
                        || async {},
                        |_| async move {
                            l2_read_captured.notify_one();
                            set_completed.notified().await;
                        },
                    )
                    .await
            })
        };
        let set_release_ok = set_release_task.await.unwrap();
        assert!(set_release_ok);
        assert!(!r26_cache.active_set_owners.contains_key(k_released));
        // Remove newly published L1 without bumping write_seq so `get_release_task` only sees the owner-drop seq fence.
        r26_cache.l1.remove(k_released);
        assert!(r26_cache.l1.get(k_released).is_none());
        set_completed.notify_one();
        let get_release_res = get_release_task.await.unwrap();
        assert_eq!(get_release_res.as_deref(), Some("old_owner_released"));
        assert!(
            r26_cache.l1.get(k_released).is_none(),
            "release write-seq fence must block stale backfill after active_set_owners clears"
        );
        assert_eq!(
            r26_cache
                .get::<String>(k_released, &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("new_owner_released")
        );

        // 15e. Corrupted JSON L2 self-heal uses atomic DEL_IF_EQ so newer concurrent Redis values survive.
        let k_corrupt = "dash:r27_corrupt_redis";
        let rkey_corrupt = r26_cache
            .resolve_redis_key_checked(k_corrupt, &["dash:"])
            .await
            .unwrap();
        {
            let mut conn = r26_cache.redis_connection().unwrap();
            let _: () = redis::cmd("SET")
                .arg(&rkey_corrupt)
                .arg("{bad-json")
                .arg("PX")
                .arg(30_000u64)
                .query_async(&mut conn)
                .await
                .unwrap();
        }
        let corrupt_race_cache = Arc::clone(&r26_cache);
        let corrupt_res = r26_cache
            .get_with_hooks::<String, _, _, _, _>(
                k_corrupt,
                &["dash:"],
                Duration::from_secs(30),
                || async {},
                |_| async move {
                    let mut conn = corrupt_race_cache.redis_connection().unwrap();
                    let _: () = redis::cmd("SET")
                        .arg(&rkey_corrupt)
                        .arg("\"fresh-concurrent\"")
                        .arg("PX")
                        .arg(30_000u64)
                        .query_async(&mut conn)
                        .await
                        .unwrap();
                },
            )
            .await;
        assert!(corrupt_res.is_none());
        assert_eq!(
            r26_cache
                .get::<String>(k_corrupt, &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("fresh-concurrent")
        );

        // 15d. Uncontested control: normal L2 get still backfills L1 cleanly.
        let k_ctrl = "dash:r26_uncontested";
        assert!(
            r26_cache
                .set_checked(
                    k_ctrl,
                    &"ctrl".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        r26_cache.delete_l1(k_ctrl);
        assert_eq!(
            r26_cache
                .get::<String>(k_ctrl, &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("ctrl")
        );
        assert_eq!(r26_cache.get_l1::<String>(k_ctrl).as_deref(), Some("ctrl"));

        // 15f (Round-30): Concurrent unguarded set_checked writers (same-instance & cross-replica) converge on winner B.
        let k_same_race = "dash:r30_same_instance_set_race";
        let same_race_c = Arc::clone(&r26_cache);
        let paused_a_before_eval = Arc::new(tokio::sync::Notify::new());
        let release_a_before_eval = Arc::new(tokio::sync::Notify::new());
        let paused_a_sig = Arc::clone(&paused_a_before_eval);
        let release_a_sig = Arc::clone(&release_a_before_eval);
        let write_a_task = tokio::spawn(async move {
            same_race_c
                .set_checked_with_all_hooks(
                    k_same_race,
                    &"old-A".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    || async {},
                    || async move {
                        paused_a_sig.notify_one();
                        release_a_sig.notified().await;
                    },
                    || async {},
                )
                .await
        });
        paused_a_before_eval.notified().await;
        assert!(
            r26_cache
                .set_checked(
                    k_same_race,
                    &"winner-B".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        release_a_before_eval.notify_one();
        let write_a_ok = write_a_task.await.unwrap();
        assert!(!write_a_ok, "superseded same-instance writer A must abort");
        assert_eq!(
            r26_cache.get_l1::<String>(k_same_race).as_deref(),
            Some("winner-B")
        );
        let rkey_same_race = r26_cache
            .resolve_redis_key_checked(k_same_race, &["dash:"])
            .await
            .unwrap();
        let same_race_redis: Option<String> = redis::cmd("GET")
            .arg(&rkey_same_race)
            .query_async(&mut r21_conn)
            .await
            .unwrap();
        assert_eq!(same_race_redis.as_deref(), Some("\"winner-B\""));

        let rep_b_r30 = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                redis_url: Some(redis_url.clone()),
                key_prefix: r26_cache.key_prefix.clone(),
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let k_xrep_race = "dash:r30_cross_replica_set_race";
        let xrep_c = Arc::clone(&r26_cache);
        let xrep_paused = Arc::new(tokio::sync::Notify::new());
        let xrep_release = Arc::new(tokio::sync::Notify::new());
        let xrep_paused_sig = Arc::clone(&xrep_paused);
        let xrep_release_sig = Arc::clone(&xrep_release);
        let xrep_a_task = tokio::spawn(async move {
            xrep_c
                .set_checked_with_all_hooks(
                    k_xrep_race,
                    &"xrep-old-A".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    || async {},
                    || async move {
                        xrep_paused_sig.notify_one();
                        xrep_release_sig.notified().await;
                    },
                    || async {},
                )
                .await
        });
        xrep_paused.notified().await;
        assert!(
            rep_b_r30
                .set_checked(
                    k_xrep_race,
                    &"xrep-winner-B".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        // While losing replica A's CAS is still pending, A's L1 must not expose "xrep-old-A" and reads converge to B.
        assert!(
            r26_cache.get_l1::<String>(k_xrep_race).is_none(),
            "losing replica A must not publish uncommitted value to L1 while CAS is pending"
        );
        assert_eq!(
            r26_cache
                .get::<String>(k_xrep_race, &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("xrep-winner-B")
        );
        xrep_release.notify_one();
        let xrep_a_ok = xrep_a_task.await.unwrap();
        assert!(
            !xrep_a_ok,
            "stale cross-replica writer A must fail SET_IF_GEN_LUA after B incremented gen"
        );
        assert!(
            r26_cache.get_l1::<String>(k_xrep_race).is_none(),
            "stale replica A must evict its unconfirmed L1 entry"
        );
        assert_eq!(
            rep_b_r30.get_l1::<String>(k_xrep_race).as_deref(),
            Some("xrep-winner-B")
        );
        let rkey_xrep_race = rep_b_r30
            .resolve_redis_key_checked(k_xrep_race, &["dash:"])
            .await
            .unwrap();
        let xrep_race_redis: Option<String> = redis::cmd("GET")
            .arg(&rkey_xrep_race)
            .query_async(&mut r21_conn)
            .await
            .unwrap();
        assert_eq!(xrep_race_redis.as_deref(), Some("\"xrep-winner-B\""));
        assert_eq!(
            r26_cache
                .get::<String>(k_xrep_race, &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("xrep-winner-B")
        );

        // 15g (Round-32): Warm-L1 superseded CAS success evicts stale pre-write L1 without touching newer publications.
        // Subcase 1: A wins Redis and pauses after_redis_set -> B fails CAS first -> A exits and evicts "old_v0".
        {
            let k_warm1 = "dash:r32_warm_l1_b_fail_then_a";
            assert!(
                r26_cache
                    .set_checked(
                        k_warm1,
                        &"old_v0".to_string(),
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                        &["dash:"],
                    )
                    .await
            );
            assert_eq!(
                r26_cache.get_l1::<String>(k_warm1).as_deref(),
                Some("old_v0")
            );
            let a_paused = Arc::new(tokio::sync::Notify::new());
            let a_release = Arc::new(tokio::sync::Notify::new());
            let a_paused_sig = Arc::clone(&a_paused);
            let a_release_sig = Arc::clone(&a_release);
            let c_a = Arc::clone(&r26_cache);
            let t_a = tokio::spawn(async move {
                c_a.set_checked_with_all_hooks(
                    k_warm1,
                    &"new_vA".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    || async {},
                    || async {},
                    || async move {
                        a_paused_sig.notify_one();
                        a_release_sig.notified().await;
                    },
                )
                .await
            });
            a_paused.notified().await;

            let mut bump_conn = r26_cache.redis_connection().unwrap();
            let gen_key = format!("{}gen:{}", r26_cache.key_prefix, k_warm1);
            let b_ok = r26_cache
                .set_checked_with_all_hooks(
                    k_warm1,
                    &"failed_vB".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    || async {},
                    || async move {
                        let _: i64 = redis::cmd("INCR")
                            .arg(&gen_key)
                            .query_async(&mut bump_conn)
                            .await
                            .unwrap();
                    },
                    || async {},
                )
                .await;
            assert!(!b_ok, "writer B CAS must fail after gen bump");
            a_release.notify_one();
            assert!(t_a.await.unwrap(), "writer A succeeded in Redis");
            assert!(
                r26_cache.get_l1::<String>(k_warm1).is_none(),
                "superseded writer A must evict stale warm L1 entry old_v0"
            );
            assert!(r26_cache.active_set_owners.is_empty());
            assert!(r26_cache.active_set_counts.is_empty());
            assert_eq!(
                r26_cache
                    .get::<String>(k_warm1, &["dash:"], Duration::from_secs(30))
                    .await
                    .as_deref(),
                Some("new_vA")
            );
        }

        // Subcase 2: A wins Redis and pauses after_redis_set -> B claims ownership and pauses before_eval
        // -> A finishes first -> B fails CAS.
        {
            let k_warm2 = "dash:r32_warm_l1_a_then_b_fail";
            assert!(
                r26_cache
                    .set_checked(
                        k_warm2,
                        &"old_v0".to_string(),
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                        &["dash:"],
                    )
                    .await
            );
            let a_paused = Arc::new(tokio::sync::Notify::new());
            let a_release = Arc::new(tokio::sync::Notify::new());
            let a_paused_sig = Arc::clone(&a_paused);
            let a_release_sig = Arc::clone(&a_release);
            let c_a = Arc::clone(&r26_cache);
            let t_a = tokio::spawn(async move {
                c_a.set_checked_with_all_hooks(
                    k_warm2,
                    &"new_vA".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    || async {},
                    || async {},
                    || async move {
                        a_paused_sig.notify_one();
                        a_release_sig.notified().await;
                    },
                )
                .await
            });
            a_paused.notified().await;

            let b_paused = Arc::new(tokio::sync::Notify::new());
            let b_release = Arc::new(tokio::sync::Notify::new());
            let b_paused_sig = Arc::clone(&b_paused);
            let b_release_sig = Arc::clone(&b_release);
            let c_b = Arc::clone(&r26_cache);
            let gen_key = format!("{}gen:{}", r26_cache.key_prefix, k_warm2);
            let mut bump_conn = r26_cache.redis_connection().unwrap();
            let t_b = tokio::spawn(async move {
                c_b.set_checked_with_all_hooks(
                    k_warm2,
                    &"failed_vB".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    || async {},
                    || async move {
                        let _: i64 = redis::cmd("INCR")
                            .arg(&gen_key)
                            .query_async(&mut bump_conn)
                            .await
                            .unwrap();
                        b_paused_sig.notify_one();
                        b_release_sig.notified().await;
                    },
                    || async {},
                )
                .await
            });
            b_paused.notified().await;

            a_release.notify_one();
            assert!(t_a.await.unwrap());
            assert!(
                r26_cache.get_l1::<String>(k_warm2).is_none(),
                "stale warm L1 old_v0 must be evicted when A finishes while B is in flight"
            );
            b_release.notify_one();
            assert!(!t_b.await.unwrap());
            assert!(r26_cache.get_l1::<String>(k_warm2).is_none());
            assert!(r26_cache.active_set_owners.is_empty());
            assert!(r26_cache.active_set_counts.is_empty());
            assert_eq!(
                r26_cache
                    .get::<String>(k_warm2, &["dash:"], Duration::from_secs(30))
                    .await
                    .as_deref(),
                Some("new_vA")
            );
        }

        // Subcase 3: Newer publication preservation: A finishes superseded after B already published "newer_vB" to L1.
        {
            let k_pres = "dash:r32_warm_l1_preserve_newer";
            assert!(
                r26_cache
                    .set_checked(
                        k_pres,
                        &"old_v0".to_string(),
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                        &["dash:"],
                    )
                    .await
            );
            let a_paused = Arc::new(tokio::sync::Notify::new());
            let a_release = Arc::new(tokio::sync::Notify::new());
            let a_paused_sig = Arc::clone(&a_paused);
            let a_release_sig = Arc::clone(&a_release);
            let c_a = Arc::clone(&r26_cache);
            let t_a = tokio::spawn(async move {
                c_a.set_checked_with_all_hooks(
                    k_pres,
                    &"new_vA".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    || async {},
                    || async {},
                    || async move {
                        a_paused_sig.notify_one();
                        a_release_sig.notified().await;
                    },
                )
                .await
            });
            a_paused.notified().await;
            assert!(
                r26_cache
                    .set_checked(
                        k_pres,
                        &"newer_vB".to_string(),
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                        &["dash:"],
                    )
                    .await
            );
            assert_eq!(
                r26_cache.get_l1::<String>(k_pres).as_deref(),
                Some("newer_vB")
            );
            a_release.notify_one();
            assert!(t_a.await.unwrap());
            assert_eq!(
                r26_cache.get_l1::<String>(k_pres).as_deref(),
                Some("newer_vB"),
                "superseded writer A must not evict newer writer B's L1 entry"
            );
            assert!(r26_cache.active_set_owners.is_empty());
            assert!(r26_cache.active_set_counts.is_empty());
        }

        // Subcase 4 (Round 36): Ambiguous Redis eval (`None` after commit) evicts stale warm L1 entry
        // while preserving any newer local write published concurrently during the in-flight EVAL,
        // across both unguarded `set` and guarded `set_checked_if_epoch_and_gen`.
        {
            use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
            use tokio::net::TcpListener;
            use tokio::sync::Mutex as TokioMutex;

            async fn read_resp_cmd(
                reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
            ) -> Option<Vec<String>> {
                let mut line = String::new();
                if reader.read_line(&mut line).await.ok()? == 0 {
                    return None;
                }
                let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                if let Some(cnt_str) = trimmed.strip_prefix('*') {
                    let cnt = cnt_str.parse::<usize>().ok()?;
                    let mut args = Vec::with_capacity(cnt);
                    for _ in 0..cnt {
                        let mut len_line = String::new();
                        if reader.read_line(&mut len_line).await.ok()? == 0 {
                            return None;
                        }
                        let len = len_line
                            .trim_end_matches(&['\r', '\n'][..])
                            .strip_prefix('$')?
                            .parse::<isize>()
                            .ok()?;
                        if len < 0 {
                            args.push(String::new());
                            continue;
                        }
                        let mut buf = vec![0u8; len as usize + 2];
                        reader.read_exact(&mut buf).await.ok()?;
                        buf.truncate(len as usize);
                        args.push(String::from_utf8_lossy(&buf).into_owned());
                    }
                    Some(args)
                } else {
                    Some(trimmed.split_whitespace().map(ToOwned::to_owned).collect())
                }
            }

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            type OnEvalHook = Arc<TokioMutex<Option<(Arc<GatewayCache>, String, String)>>>;
            let on_eval_cache: OnEvalHook = Arc::new(TokioMutex::new(None));
            let on_eval_hook = Arc::clone(&on_eval_cache);
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let on_eval_hook = Arc::clone(&on_eval_hook);
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        while let Some(args) = read_resp_cmd(&mut reader).await {
                            let cmd = args
                                .first()
                                .map(|s| s.to_ascii_uppercase())
                                .unwrap_or_default();
                            match cmd.as_str() {
                                "PING" => {
                                    if w.write_all(b"+PONG\r\n").await.is_err() {
                                        break;
                                    }
                                }
                                "CLIENT" => {
                                    if w.write_all(b"+OK\r\n").await.is_err() {
                                        break;
                                    }
                                }
                                "MGET" => {
                                    if w.write_all(b"*2\r\n$-1\r\n$-1\r\n").await.is_err() {
                                        break;
                                    }
                                }
                                "GET" => {
                                    if w.write_all(b"$-1\r\n").await.is_err() {
                                        break;
                                    }
                                }
                                "EVAL" | "EVALSHA" => {
                                    if let Some((target_cache, target_key, val_json)) =
                                        on_eval_hook.lock().await.take()
                                    {
                                        target_cache.set_l1_raw(
                                            &target_key,
                                            val_json,
                                            Duration::from_secs(30),
                                        );
                                    }
                                    // Drop connection without replying to simulate ambiguous write
                                    // after EVAL reached Redis (bb8 retries with Err/None).
                                    drop(w);
                                    break;
                                }
                                _ => {
                                    if w.write_all(b"+OK\r\n").await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                }
            });

            let amb_cache = Arc::new(
                GatewayCache::connect(GatewayCacheConfig {
                    redis_url: Some(format!("redis://{addr}")),
                    key_prefix: format!("amb_test_{}:", std::process::id()),
                    circuit_failure_threshold: 100,
                    ..Default::default()
                })
                .await,
            );
            assert!(amb_cache.has_redis());

            // (a) Unguarded set: ambiguous Redis eval evicts pre-write warm L1 entry.
            let k_amb_stale = "dash:r36_ambiguous_evict_warm";
            amb_cache.set_l1_raw(
                k_amb_stale,
                serde_json::to_string(&"warm_old".to_string()).unwrap(),
                Duration::from_secs(30),
            );
            assert_eq!(
                amb_cache.get_l1::<String>(k_amb_stale).as_deref(),
                Some("warm_old")
            );
            let did_amb = amb_cache
                .set_checked_with_all_hooks(
                    k_amb_stale,
                    &"ambiguous_v1".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    || async {},
                    || async {},
                    || async {},
                )
                .await;
            assert!(!did_amb);
            assert!(
                amb_cache.get_l1::<String>(k_amb_stale).is_none(),
                "ambiguous Redis result must evict pre-write warm L1 entry"
            );

            // (b) Unguarded set: concurrent newer local write arriving while EVAL is in flight is preserved.
            let k_amb_newer = "dash:r36_ambiguous_preserve_newer";
            amb_cache.set_l1_raw(
                k_amb_newer,
                serde_json::to_string(&"warm_old".to_string()).unwrap(),
                Duration::from_secs(30),
            );
            *on_eval_cache.lock().await = Some((
                Arc::clone(&amb_cache),
                k_amb_newer.to_string(),
                serde_json::to_string(&"newer_local_v2".to_string()).unwrap(),
            ));
            let did_amb2 = amb_cache
                .set_checked_with_all_hooks(
                    k_amb_newer,
                    &"ambiguous_v1".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    || async {},
                    || async {},
                    || async {},
                )
                .await;
            assert!(!did_amb2);
            assert_eq!(
                amb_cache.get_l1::<String>(k_amb_newer).as_deref(),
                Some("newer_local_v2"),
                "ambiguous Redis result must NOT evict newer local write"
            );

            // (c) Guarded set_checked_if_epoch_and_gen: evicts stale warm L1 entry while preserving newer local write.
            let k_guard_stale = "dash:r36_guarded_amb_evict_warm";
            let ver_stale = amb_cache
                .read_key_version(k_guard_stale, &["dash:"])
                .await
                .unwrap();
            let ep_stale = amb_cache.invalidate_epoch.load(Ordering::Acquire);
            amb_cache.set_l1_raw(
                k_guard_stale,
                serde_json::to_string(&"warm_old".to_string()).unwrap(),
                Duration::from_secs(30),
            );
            let out_stale = amb_cache
                .set_checked_if_epoch_and_gen(
                    k_guard_stale,
                    &"ambiguous_v1".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    ep_stale,
                    Some(&ver_stale),
                )
                .await;
            assert_eq!(out_stale, CheckedSetOutcome::RedisUnavailable);
            assert!(
                amb_cache.get_l1::<String>(k_guard_stale).is_none(),
                "ambiguous guarded Redis result must evict pre-write warm L1 entry"
            );

            let k_guard_newer = "dash:r36_guarded_amb_preserve_newer";
            let ver_newer = amb_cache
                .read_key_version(k_guard_newer, &["dash:"])
                .await
                .unwrap();
            let ep_newer = amb_cache.invalidate_epoch.load(Ordering::Acquire);
            amb_cache.set_l1_raw(
                k_guard_newer,
                serde_json::to_string(&"warm_old".to_string()).unwrap(),
                Duration::from_secs(30),
            );
            *on_eval_cache.lock().await = Some((
                Arc::clone(&amb_cache),
                k_guard_newer.to_string(),
                serde_json::to_string(&"newer_local_v2".to_string()).unwrap(),
            ));
            let out_newer = amb_cache
                .set_checked_if_epoch_and_gen(
                    k_guard_newer,
                    &"ambiguous_v1".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    ep_newer,
                    Some(&ver_newer),
                )
                .await;
            assert_eq!(out_newer, CheckedSetOutcome::RedisUnavailable);
            assert_eq!(
                amb_cache.get_l1::<String>(k_guard_newer).as_deref(),
                Some("newer_local_v2"),
                "ambiguous guarded Redis result must NOT evict newer local write"
            );

            assert!(amb_cache.active_set_owners.is_empty());
            assert!(amb_cache.active_set_counts.is_empty());
            srv.abort();
        }
    }
}
