use super::DEFAULT_CIRCUIT_COOLDOWNS_MS;
use crate::error::StoreError;
use parking_lot::{Mutex, RwLock};
use redis::IntoConnectionInfo;
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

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

    /// Returns the cooldown only on a transition to open.
    fn record_failure(&mut self, now: Instant) -> Option<Duration> {
        // Errors from commands already in flight count, but cannot defer the probe.
        if self.is_open_now(now) {
            return None;
        }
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

pub(super) fn redis_urls_equivalent(a: &str, b: &str) -> bool {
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

pub(super) fn distinct_state_url(
    cache_url: Option<&str>,
    state_url: Option<&str>,
) -> Option<String> {
    let state = state_url.map(str::trim).filter(|s| !s.is_empty())?;
    if let Some(cache) = cache_url.map(str::trim).filter(|s| !s.is_empty()) {
        if redis_urls_equivalent(cache, state) {
            return None;
        }
    }
    Some(state.to_string())
}

pub(super) struct RedisSlot {
    label: &'static str,
    url: RwLock<Option<String>>,
    conn: RwLock<Option<ConnectionManager>>,
    circuit_open_flag: AtomicBool,
    circuit: Mutex<RedisCircuitState>,
    hits: AtomicU64,
    misses: AtomicU64,
    errors: AtomicU64,
    circuit_trips: AtomicU64,
    recoveries: AtomicU64,
}

impl RedisSlot {
    pub(super) fn new(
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
            recoveries: AtomicU64::new(0),
        }
    }

    pub(super) fn configured_url(&self) -> Option<String> {
        self.url.read().clone()
    }

    pub(super) fn is_configured(&self) -> bool {
        self.url.read().is_some()
    }

    pub(super) fn is_raw_connected(&self) -> bool {
        self.conn.read().is_some()
    }

    pub(super) fn is_circuit_open(&self) -> bool {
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

    pub(super) fn remaining_cooldown(&self) -> Option<Duration> {
        let cb = self.circuit.lock();
        cb.remaining_cooldown(Instant::now())
    }

    /// Cooldown expiry only permits a probe. A retained manager can still be offline.
    pub(super) fn recovery_pending(&self) -> bool {
        self.circuit.lock().had_disconnect
    }

    pub(super) fn connection(&self) -> Option<ConnectionManager> {
        if self.is_circuit_open() {
            return None;
        }
        self.conn.read().clone()
    }

    pub(super) fn raw_connection(&self) -> Option<ConnectionManager> {
        self.conn.read().clone()
    }

    pub(super) fn has_connection(&self) -> bool {
        !self.is_circuit_open() && self.conn.read().is_some()
    }

    pub(super) fn error_count(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    pub(super) fn hit_count(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub(super) fn miss_count(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    pub(super) fn circuit_trip_count(&self) -> u64 {
        self.circuit_trips.load(Ordering::Relaxed)
    }

    pub(super) fn record_hit(&self) {
        self.hits.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn metrics_json(&self) -> serde_json::Value {
        let configured = self.is_configured();
        let circuit_open = self.is_circuit_open();
        let recovery_pending = self.recovery_pending();
        let connected = !circuit_open && !recovery_pending && self.is_raw_connected();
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
            "recoveries": self.recoveries.load(Ordering::Relaxed),
            "recovery_pending": recovery_pending,
            "hits": hits,
            "misses": misses,
            "hit_rate": hit_rate,
            "errors": self.error_count(),
        })
    }

    pub(super) fn record_success(&self) -> bool {
        let mut cb = self.circuit.lock();
        if cb.consecutive_failures == 0 && cb.open_until.is_none() && !cb.had_disconnect {
            return false;
        }
        let recovered = cb.record_success();
        // Publish the fast path under the same lock so a later trip cannot be lost.
        self.circuit_open_flag.store(false, Ordering::Release);
        if recovered {
            self.recoveries.fetch_add(1, Ordering::Relaxed);
        }
        recovered
    }

    pub(super) fn record_error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        let tripped = {
            let mut cb = self.circuit.lock();
            let cooldown = cb.record_failure(Instant::now());
            if cooldown.is_some() {
                self.circuit_trips.fetch_add(1, Ordering::Relaxed);
                self.circuit_open_flag.store(true, Ordering::Release);
            }
            cooldown
        };
        if let Some(cooldown) = tripped {
            tracing::warn!(
                redis_role = self.label,
                cooldown_ms = cooldown.as_millis() as u64,
                "gateway-store redis circuit breaker opened; failing open to L1 + DB"
            );
        }
    }

    pub(super) async fn connect(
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
                Ok(self.record_success())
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

#[cfg(test)]
#[test]
fn concurrent_failures_preserve_the_first_cooldown_until_a_failed_probe() {
    let mut circuit = RedisCircuitState::new(3, &[5_000, 10_000, 30_000]);
    let start = Instant::now();
    assert_eq!(circuit.record_failure(start), None);
    assert_eq!(circuit.record_failure(start), None);
    assert_eq!(circuit.record_failure(start), Some(Duration::from_secs(5)));
    // Late replies from the same outage must not postpone the next probe.
    let late = start + Duration::from_secs(4);
    assert_eq!(circuit.record_failure(late), None);
    assert_eq!(
        circuit.remaining_cooldown(late),
        Some(Duration::from_secs(1))
    );
    let probe = start + Duration::from_secs(5);
    assert_eq!(circuit.record_failure(probe), Some(Duration::from_secs(10)));
    assert!(circuit.record_success());
    assert_eq!(circuit.record_failure(probe), None);
}

#[cfg(test)]
#[test]
fn p1_cooldown_expiry_requires_confirmation_before_recovery() {
    let slot = RedisSlot::new("cache", None, 1, &[10]);
    slot.record_error();
    slot.circuit.lock().open_until = Some(Instant::now());
    assert!(!slot.is_circuit_open());
    assert!(slot.recovery_pending());
    assert_eq!(slot.metrics_json()["recoveries"], 0);
    assert!(slot.record_success());
    assert!(!slot.recovery_pending());
    assert!(!slot.record_success());
    assert_eq!(slot.metrics_json()["recoveries"], 1);
}
