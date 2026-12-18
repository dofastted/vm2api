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
mod tests;
