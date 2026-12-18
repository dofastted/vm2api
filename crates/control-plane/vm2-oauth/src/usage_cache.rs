//! oauth/usage-cache.mjs: the in-memory cache in front of official `GET /api/oauth/usage` hops.
//!
//! 3 min success TTL, 1 min error TTL, per-account single flight, 0–800 ms jitter on a miss; `force` still honors
//! the success TTL and may only replace a negative entry. `clear(id)` bumps that account's epoch so a flight that
//! started before the clear never writes its (stale) answer back.
//!
//! The fetcher here never throws (the probe answers failures as values), so an error entry always carries its
//! result; Node's `throw cached.error` branch (fetcher exceptions) has no Rust counterpart.

use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::OnceCell;

use crate::usage_probe::is_official_usage_rate_limited;

pub const API_CACHE_TTL_MS: i64 = 3 * 60_000;
pub const API_ERROR_CACHE_TTL_MS: i64 = 60_000;
pub const API_QUERY_MAX_JITTER_MS: u64 = 800;
const MAX_USAGE_CACHE_ENTRIES: usize = 4096;

/// `attachUsageFetchMeta` (the non-enumerable `startedAt` / `resetGenerations` of a probe result).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FetchMeta {
    pub started_at: Option<i64>,
    pub reset_generations: Option<Value>,
}

/// A probe result with its fetch meta.
#[derive(Debug, Clone, PartialEq)]
pub struct Fetched {
    pub result: Value,
    pub meta: Option<FetchMeta>,
}

#[derive(Clone)]
struct Entry {
    ok: bool,
    value: Fetched,
    at: i64,
}

type Flight = Arc<OnceCell<Fetched>>;

#[derive(Default)]
struct Metrics {
    requests: u64,
    success_hits: u64,
    error_hits: u64,
    misses: u64,
    singleflight_joins: u64,
    upstream_fetches: u64,
    upstream_failures: u64,
}

struct State {
    /// Insertion-ordered (Node `Map`): `order` holds keys oldest first.
    store: HashMap<String, Entry>,
    order: Vec<String>,
    flights: HashMap<String, Flight>,
    account_epochs: HashMap<String, u64>,
    global_epoch: u64,
    metrics: Metrics,
}

/// Peek outcome (`peek(accountId)`).
#[derive(Debug, Clone, PartialEq)]
pub enum Peek {
    Ok { result: Fetched, age: i64 },
    Error { result: Fetched, age: i64 },
}

pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;
pub type Random = Arc<dyn Fn() -> f64 + Send + Sync>;

/// `createUsageCache({ now, random, jitter, maxEntries })`.
pub struct UsageCache {
    state: Mutex<State>,
    now: Clock,
    random: Random,
    jitter: bool,
    cap: usize,
    started_at: String,
}

/// `isFailureResult(result)`.
pub fn is_failure_result(result: &Value) -> bool {
    if !result.is_object() {
        return true;
    }
    if is_official_usage_rate_limited(result) {
        return true;
    }
    if result.get("ok") == Some(&Value::Bool(true)) {
        return false;
    }
    let st = crate::js::or(&[result.get("usage_status"), result.get("status")]);
    let st = if crate::js::truthy(st) {
        crate::js::to_number(st)
    } else {
        0.0
    };
    !(st > 0.0 && st < 400.0)
}

impl UsageCache {
    pub fn new(now: Clock, random: Random, jitter: bool, max_entries: Option<usize>) -> Self {
        let cap = max_entries
            .filter(|n| *n > 0)
            .unwrap_or(MAX_USAGE_CACHE_ENTRIES);
        let started_at = crate::js::iso_from_ms(now());
        Self {
            state: Mutex::new(State {
                store: HashMap::new(),
                order: Vec::new(),
                flights: HashMap::new(),
                account_epochs: HashMap::new(),
                global_epoch: 0,
                metrics: Metrics::default(),
            }),
            now,
            random,
            jitter,
            cap,
            started_at,
        }
    }

    /// The process-wide cache (`getUsageCache()`): wall clock, `Math.random`, jitter on.
    pub fn production() -> Self {
        Self::new(Arc::new(crate::js::now_ms), Arc::new(rand_unit), true, None)
    }

    fn epoch_of(st: &State, id: &str) -> u64 {
        st.global_epoch + st.account_epochs.get(id).copied().unwrap_or(0)
    }

    fn peek_locked(&self, st: &State, id: &str) -> Option<Peek> {
        let e = st.store.get(id)?;
        let age = (self.now)() - e.at;
        if e.ok && age < API_CACHE_TTL_MS {
            return Some(Peek::Ok {
                result: e.value.clone(),
                age,
            });
        }
        if !e.ok && age < API_ERROR_CACHE_TTL_MS {
            return Some(Peek::Error {
                result: e.value.clone(),
                age,
            });
        }
        None
    }

    /// `peek(accountId)`.
    pub fn peek(&self, id: &str) -> Option<Peek> {
        if id.is_empty() {
            return None;
        }
        let st = self.state.lock();
        self.peek_locked(&st, id)
    }

    fn prune_store(&self, st: &mut State, observed_at: i64) {
        if st.store.len() < self.cap {
            return;
        }
        let stale: Vec<String> = st
            .order
            .iter()
            .filter(|k| {
                st.store.get(*k).is_some_and(|e| {
                    let ttl = if e.ok {
                        API_CACHE_TTL_MS
                    } else {
                        API_ERROR_CACHE_TTL_MS
                    };
                    observed_at - e.at >= ttl
                })
            })
            .cloned()
            .collect();
        for k in stale {
            st.store.remove(&k);
            st.order.retain(|o| o != &k);
        }
        while st.store.len() >= self.cap && !st.order.is_empty() {
            let oldest = st.order.remove(0);
            st.store.remove(&oldest);
        }
    }

    fn remember(&self, st: &mut State, id: &str, ok: bool, value: Fetched) {
        let observed_at = (self.now)();
        if !st.store.contains_key(id) {
            self.prune_store(st, observed_at);
        } else {
            st.store.remove(id);
            st.order.retain(|o| o != id);
        }
        st.store.insert(
            id.to_owned(),
            Entry {
                ok,
                value,
                at: observed_at,
            },
        );
        st.order.push(id.to_owned());
    }

    /// `load(accountId, fetcher, { force, skipJitter })`.
    pub async fn load<F, Fut>(
        &self,
        id: &str,
        fetcher: F,
        force: bool,
        skip_jitter: bool,
    ) -> Fetched
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Fetched>,
    {
        if id.is_empty() {
            return fetcher().await;
        }
        let (flight, leader, flight_epoch) = {
            let mut st = self.state.lock();
            st.metrics.requests += 1;
            match self.peek_locked(&st, id) {
                Some(Peek::Ok { result, .. }) => {
                    st.metrics.success_hits += 1;
                    return result;
                }
                Some(Peek::Error { result, .. }) if !force => {
                    st.metrics.error_hits += 1;
                    return result;
                }
                _ => {}
            }
            if let Some(f) = st.flights.get(id).cloned() {
                st.metrics.singleflight_joins += 1;
                (f, false, 0)
            } else {
                st.metrics.misses += 1;
                let epoch = Self::epoch_of(&st, id);
                let f: Flight = Arc::new(OnceCell::new());
                st.flights.insert(id.to_owned(), Arc::clone(&f));
                (f, true, epoch)
            }
        };
        if !leader {
            if let Some(v) = flight.get() {
                return v.clone();
            }
            // Wait for the leader; if it was dropped mid-flight, this caller runs the fetch itself.
            return flight
                .get_or_init(|| self.fetch(id, fetcher, force, skip_jitter, None))
                .await
                .clone();
        }
        let out = flight
            .get_or_init(|| self.fetch(id, fetcher, force, skip_jitter, Some(flight_epoch)))
            .await
            .clone();
        let mut st = self.state.lock();
        if st.flights.get(id).is_some_and(|f| Arc::ptr_eq(f, &flight)) {
            st.flights.remove(id);
        }
        out
    }

    async fn fetch<F, Fut>(
        &self,
        id: &str,
        fetcher: F,
        force: bool,
        skip_jitter: bool,
        epoch: Option<u64>,
    ) -> Fetched
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Fetched>,
    {
        let epoch = match epoch {
            Some(e) => e,
            None => Self::epoch_of(&self.state.lock(), id),
        };
        {
            let st = self.state.lock();
            match self.peek_locked(&st, id) {
                Some(Peek::Ok { result, .. }) => return result,
                Some(Peek::Error { result, .. }) if !force => return result,
                _ => {}
            }
        }
        if self.jitter && !skip_jitter {
            let delay = ((self.random)() * API_QUERY_MAX_JITTER_MS as f64).floor();
            if delay > 0.0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay as u64)).await;
            }
        }
        let fetch_started_at = {
            let mut st = self.state.lock();
            st.metrics.upstream_fetches += 1;
            (self.now)()
        };
        let mut got = fetcher().await;
        if got.meta.is_none() {
            got.meta = Some(FetchMeta {
                started_at: Some(fetch_started_at),
                reset_generations: None,
            });
        }
        let failed = is_failure_result(&got.result);
        let mut st = self.state.lock();
        if failed {
            st.metrics.upstream_failures += 1;
        }
        if Self::epoch_of(&st, id) == epoch {
            self.remember(&mut st, id, !failed, got.clone());
        }
        got
    }

    /// `clear(accountId)`; `None` clears everything.
    pub fn clear(&self, id: Option<&str>) {
        let mut st = self.state.lock();
        match id {
            None => {
                st.global_epoch += 1;
                st.store.clear();
                st.order.clear();
                st.flights.clear();
                st.account_epochs.clear();
            }
            Some(id) => {
                if st.flights.contains_key(id) {
                    *st.account_epochs.entry(id.to_owned()).or_insert(0) += 1;
                    if st.account_epochs.len() > self.cap {
                        let keys: Vec<String> = st.account_epochs.keys().cloned().collect();
                        for k in keys {
                            if !st.flights.contains_key(&k) {
                                st.account_epochs.remove(&k);
                            }
                            if st.account_epochs.len() <= self.cap {
                                break;
                            }
                        }
                    }
                }
                st.store.remove(id);
                st.order.retain(|o| o != id);
                st.flights.remove(id);
            }
        }
    }

    pub fn size(&self) -> usize {
        self.state.lock().store.len()
    }

    /// `stats()`.
    pub fn stats(&self) -> Value {
        let st = self.state.lock();
        let observed_at = (self.now)();
        let (mut fresh, mut stale) = (0u64, 0u64);
        for e in st.store.values() {
            let ttl = if e.ok {
                API_CACHE_TTL_MS
            } else {
                API_ERROR_CACHE_TTL_MS
            };
            if observed_at - e.at < ttl {
                fresh += 1;
            } else {
                stale += 1;
            }
        }
        let m = &st.metrics;
        let direct = m.success_hits + m.error_hits;
        let rate = |n: u64| {
            if m.requests > 0 {
                crate::js::num(n as f64 / m.requests as f64)
            } else {
                Value::Null
            }
        };
        json!({
            "since": self.started_at,
            "entries_total": st.store.len(),
            "entries_fresh": fresh,
            "entries_stale": stale,
            "inflight": st.flights.len(),
            "requests": m.requests,
            "success_hits": m.success_hits,
            "error_hits": m.error_hits,
            "misses": m.misses,
            "singleflight_joins": m.singleflight_joins,
            "upstream_fetches": m.upstream_fetches,
            "upstream_failures": m.upstream_failures,
            "hit_rate": rate(direct),
            "reuse_rate": rate(direct + m.singleflight_joins),
            "success_ttl_ms": API_CACHE_TTL_MS,
            "error_ttl_ms": API_ERROR_CACHE_TTL_MS,
        })
    }
}

/// A uniform `[0, 1)` draw for the miss jitter (no `rand` dependency: process-seeded SipHash of a counter).
fn rand_unit() -> f64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEED: OnceLock<RandomState> = OnceLock::new();
    static N: AtomicU64 = AtomicU64::new(0);
    let mut h = SEED.get_or_init(RandomState::new).build_hasher();
    h.write_u64(N.fetch_add(1, Ordering::Relaxed));
    (h.finish() >> 11) as f64 / (1u64 << 53) as f64
}

use std::sync::OnceLock;
