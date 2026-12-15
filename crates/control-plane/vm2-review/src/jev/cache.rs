//! JEV verdict cache with in-flight merging (user-approved 12-10; DIFFERENCES.md D2).
//!
//! Node (jev-intercept.mjs:377-402, :1256, :1452-1461, :1525) keeps one 1024-entry LRU per lane
//! (authoritative / observation) and stores every successful verdict for `dedup_sec`. Here:
//!
//! - **Single flight**: concurrent calls with the identical key share one judge call. The shared
//!   call runs in its own task, so one client's abort never cancels it; it is cancelled only when
//!   every waiter has gone. Failures (unavailable / parse failure / review_incomplete — anything
//!   the producer marks non-cacheable) reach all current waiters and are not stored.
//! - **Pass** verdicts: own TTL (default 3600 s, independent of `dedup_sec`), bounded LRU
//!   (default 20,000 entries). Keys are stored as SHA-256 digests; no document text.
//! - **Block** verdicts: exactly Node's rule — stored for `dedup_sec` (0 disables, ≤ 3600), and a
//!   replay compares the age with the caller's current `dedup_sec`.
//! - The authoritative and observation lanes are the two fields of [`LaneCaches`]; a key never
//!   crosses lanes (Node `verdictCache` / `shadowVerdictCache`).
//! - `dedup_sec = 0` turns off block replay only; a zero `pass_ttl` turns off pass caching.
//!
//! The cache is generic over the verdict type: the JEV client stores whatever it replays
//! (verdict + scores), and tells the cache per result whether it may be stored and as what.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::time::Instant;

/// SHA-256 of the full cache key (namespace + `answers-complete-v1` key + source binding).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyDigest([u8; 32]);

impl KeyDigest {
    /// Digest of the key string exactly as Node builds it (UTF-16 → UTF-8, like `createHash`).
    pub fn of(key: &[u16]) -> Self {
        Self(vm2_jscompat::string::sha256_units(key))
    }

    pub fn of_bytes(key: &[u8]) -> Self {
        Self(Sha256::digest(key).into())
    }
}

/// How a fresh result may be stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Storage {
    /// A pass verdict: pass TTL.
    Pass,
    /// A block verdict: replayable for the caller's `dedup_sec`.
    Block,
    /// Unavailable, parse failure, review_incomplete, skipped: never stored.
    NoStore,
}

#[derive(Clone, Copy, Debug)]
pub struct CacheConfig {
    pub pass_ttl: Duration,
    pub pass_capacity: usize,
    /// Node `JEV_VERDICT_CACHE_MAX_ENTRIES`.
    pub block_capacity: usize,
    /// Node `JEV_VERDICT_CACHE_MAX_TTL_MS`: block rows older than this are reaped.
    pub block_max_age: Duration,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            pass_ttl: Duration::from_secs(3600),
            pass_capacity: 20_000,
            block_capacity: 1024,
            block_max_age: Duration::from_secs(3600),
        }
    }
}

/// A bounded LRU with O(1) get/insert/remove (index-linked list over a slab).
struct Lru<K, V> {
    map: HashMap<K, usize>,
    slots: Vec<Slot<K, V>>,
    free: Vec<usize>,
    head: usize,
    tail: usize,
    cap: usize,
}

struct Slot<K, V> {
    key: K,
    value: Option<V>,
    prev: usize,
    next: usize,
}

const NIL: usize = usize::MAX;

impl<K: Copy + Eq + Hash, V> Lru<K, V> {
    fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            slots: Vec::new(),
            free: Vec::new(),
            head: NIL,
            tail: NIL,
            cap: cap.max(1),
        }
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn unlink(&mut self, i: usize) {
        let (prev, next) = (self.slots[i].prev, self.slots[i].next);
        if prev == NIL {
            self.head = next
        } else {
            self.slots[prev].next = next
        }
        if next == NIL {
            self.tail = prev
        } else {
            self.slots[next].prev = prev
        }
    }

    fn push_back(&mut self, i: usize) {
        self.slots[i].prev = self.tail;
        self.slots[i].next = NIL;
        if self.tail == NIL {
            self.head = i
        } else {
            self.slots[self.tail].next = i
        }
        self.tail = i;
    }

    fn get(&mut self, key: &K) -> Option<&V> {
        let i = *self.map.get(key)?;
        self.unlink(i);
        self.push_back(i);
        self.slots[i].value.as_ref()
    }

    fn peek(&self, key: &K) -> Option<&V> {
        self.map
            .get(key)
            .and_then(|&i| self.slots[i].value.as_ref())
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        let i = self.map.remove(key)?;
        self.unlink(i);
        self.free.push(i);
        self.slots[i].value.take()
    }

    fn pop_front(&mut self) -> Option<(K, V)> {
        if self.head == NIL {
            return None;
        }
        let key = self.slots[self.head].key;
        self.remove(&key).map(|v| (key, v))
    }

    /// Insert as most recent (replacing an existing entry), evicting the oldest beyond capacity.
    fn insert(&mut self, key: K, value: V) {
        self.remove(&key);
        while self.map.len() >= self.cap {
            if self.pop_front().is_none() {
                break;
            }
        }
        let slot = Slot {
            key,
            value: Some(value),
            prev: NIL,
            next: NIL,
        };
        let i = match self.free.pop() {
            Some(i) => {
                self.slots[i] = slot;
                i
            }
            None => {
                self.slots.push(slot);
                self.slots.len() - 1
            }
        };
        self.map.insert(key, i);
        self.push_back(i);
    }

    /// Oldest-first keys (for reaping).
    fn keys_oldest_first(&self) -> Vec<K> {
        let mut out = Vec::with_capacity(self.map.len());
        let mut i = self.head;
        while i != NIL {
            out.push(self.slots[i].key);
            i = self.slots[i].next;
        }
        out
    }
}

struct Row<V> {
    verdict: V,
    at: Instant,
}

/// A shared judge call: `None` while running, then the result every waiter receives. The table
/// holds the sender (never a receiver), so the receivers are exactly the waiting callers.
type Flight<V, E> = Arc<watch::Sender<Option<Result<V, E>>>>;

struct Inner<V, E> {
    pass: Lru<KeyDigest, Row<V>>,
    block: Lru<KeyDigest, Row<V>>,
    flights: HashMap<KeyDigest, (u64, Flight<V, E>)>,
    next_flight: u64,
}

/// Where a [`VerdictCache::get_or_fetch`] answer came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// Replayed from the cache (Node `reason: 'replay'`).
    Replay,
    /// This caller led the judge call.
    Fetched,
    /// Joined another caller's in-flight judge call.
    Merged,
}

/// Why a fetch produced no verdict for this caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchError<E> {
    /// The shared judge call failed; every waiter gets the same error.
    Failed(E),
    /// The shared call was cancelled (every waiter left) or its task panicked.
    Cancelled,
}

/// One lane's verdict cache (authoritative or observation). `V` is what a replay returns
/// (verdict + scores), `E` the shared failure of a judge call.
pub struct VerdictCache<V, E = ()> {
    cfg: CacheConfig,
    inner: Mutex<Inner<V, E>>,
}

impl<V, E> VerdictCache<V, E>
where
    V: Clone + Send + Sync + 'static,
    E: Clone + Send + Sync + 'static,
{
    pub fn new(cfg: CacheConfig) -> Self {
        Self {
            inner: Mutex::new(Inner {
                pass: Lru::new(cfg.pass_capacity),
                block: Lru::new(cfg.block_capacity),
                flights: HashMap::new(),
                next_flight: 0,
            }),
            cfg,
        }
    }

    /// Cached verdict for `key`, or `None`. A pass row is valid for the pass TTL; a block row for
    /// the caller's `dedup` (Node `cachedVerdict`: `now - at > windowMs` expires it, a hit becomes
    /// most recent). `dedup == 0` disables block replay, as Node skips the cache then.
    pub fn lookup(&self, key: &KeyDigest, now: Instant, dedup: Duration) -> Option<V> {
        let mut inner = self.inner.lock();
        self.lookup_locked(&mut inner, key, now, dedup)
    }

    fn lookup_locked(
        &self,
        inner: &mut Inner<V, E>,
        key: &KeyDigest,
        now: Instant,
        dedup: Duration,
    ) -> Option<V> {
        if let Some(row) = inner.pass.peek(key) {
            if now.saturating_duration_since(row.at) > self.cfg.pass_ttl {
                inner.pass.remove(key);
            } else {
                return inner.pass.get(key).map(|r| r.verdict.clone());
            }
        }
        if dedup.is_zero() {
            return None;
        }
        let row = inner.block.peek(key)?;
        if now.saturating_duration_since(row.at) > dedup {
            inner.block.remove(key);
            return None;
        }
        inner.block.get(key).map(|r| r.verdict.clone())
    }

    /// Store a fresh verdict (Node `storeCachedVerdict` for blocks, the pass LRU for passes).
    pub fn store(
        &self,
        key: KeyDigest,
        verdict: V,
        storage: Storage,
        at: Instant,
        dedup: Duration,
    ) {
        let mut inner = self.inner.lock();
        match storage {
            Storage::NoStore => {}
            Storage::Pass => {
                if self.cfg.pass_ttl.is_zero() {
                    return;
                }
                inner.block.remove(&key);
                inner.pass.insert(key, Row { verdict, at });
            }
            Storage::Block => {
                if dedup.is_zero() {
                    return;
                }
                // Reap rows past the one-hour maximum lifetime (Node reapExpiredVerdicts).
                for k in inner.block.keys_oldest_first() {
                    if inner.block.peek(&k).is_some_and(|r| {
                        at.saturating_duration_since(r.at) > self.cfg.block_max_age
                    }) {
                        inner.block.remove(&k);
                    }
                }
                inner.pass.remove(&key);
                inner.block.insert(key, Row { verdict, at });
            }
        }
    }

    /// Entries currently held (pass, block).
    pub fn sizes(&self) -> (usize, usize) {
        let inner = self.inner.lock();
        (inner.pass.len(), inner.block.len())
    }

    /// Judge calls currently in flight.
    pub fn inflight(&self) -> usize {
        self.inner.lock().flights.len()
    }

    /// Replay, join an in-flight call, or lead a new one. `fetch` is called only by the leader; its
    /// future runs in a spawned task (needs a Tokio runtime) and yields the verdict with how it may
    /// be stored, or an error that every current waiter receives and that is never stored.
    /// Dropping this future (client abort) leaves the shared call running for the others; when the
    /// last waiter leaves, the call is cancelled.
    pub async fn get_or_fetch<F, Fut>(
        self: &Arc<Self>,
        key: KeyDigest,
        dedup: Duration,
        fetch: F,
    ) -> Result<(V, Source), FetchError<E>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(V, Storage), E>> + Send + 'static,
    {
        // Node stores a verdict with the time the classification started (`now`).
        let started = Instant::now();
        let (mut rx, source) = {
            let mut inner = self.inner.lock();
            if let Some(v) = self.lookup_locked(&mut inner, &key, started, dedup) {
                return Ok((v, Source::Replay));
            }
            if let Some((_, tx)) = inner.flights.get(&key) {
                (tx.subscribe(), Source::Merged)
            } else {
                let (tx, rx) = watch::channel(None);
                let tx = Arc::new(tx);
                let id = inner.next_flight;
                inner.next_flight += 1;
                inner.flights.insert(key, (id, Arc::clone(&tx)));
                drop(inner);
                let fut = fetch();
                let guard = FlightGuard {
                    cache: Arc::clone(self),
                    key,
                    id,
                };
                tokio::spawn(async move {
                    tokio::pin!(fut);
                    loop {
                        tokio::select! {
                            result = &mut fut => {
                                let shared = match result {
                                    Ok((verdict, storage)) => {
                                        guard.cache.store(key, verdict.clone(), storage, started, dedup);
                                        Ok(verdict)
                                    }
                                    Err(e) => Err(e),
                                };
                                // Publish before leaving the table: a joiner that subscribed in
                                // between still sees the value (`wait_for` checks the current one).
                                let _ = tx.send(Some(shared));
                                break;
                            }
                            () = tx.closed() => {
                                // Joiners subscribe under the cache lock, so checking and leaving the
                                // table under it is exact: nobody can join a flight that is ending.
                                let mut inner = guard.cache.inner.lock();
                                if tx.receiver_count() == 0 {
                                    if inner.flights.get(&key).is_some_and(|(fid, _)| *fid == id) {
                                        inner.flights.remove(&key);
                                    }
                                    break; // every waiter left: `fut` (the judge call) is dropped
                                }
                            }
                        }
                    }
                    drop(guard);
                });
                (rx, Source::Fetched)
            }
        };
        let outcome = match rx.wait_for(Option::is_some).await {
            Ok(v) => v.clone(),
            Err(_) => return Err(FetchError::Cancelled),
        };
        match outcome {
            Some(Ok(v)) => Ok((v, source)),
            Some(Err(e)) => Err(FetchError::Failed(e)),
            None => Err(FetchError::Cancelled),
        }
    }

    fn finish_flight(&self, key: &KeyDigest, id: u64) {
        let mut inner = self.inner.lock();
        if inner.flights.get(key).is_some_and(|(fid, _)| *fid == id) {
            inner.flights.remove(key);
        }
    }
}

/// Removes the flight entry when the leader task ends — normally, cancelled or panicking — so
/// the sender is dropped and no waiter can hang.
struct FlightGuard<V, E>
where
    V: Clone + Send + Sync + 'static,
    E: Clone + Send + Sync + 'static,
{
    cache: Arc<VerdictCache<V, E>>,
    key: KeyDigest,
    id: u64,
}

impl<V, E> Drop for FlightGuard<V, E>
where
    V: Clone + Send + Sync + 'static,
    E: Clone + Send + Sync + 'static,
{
    fn drop(&mut self) {
        self.cache.finish_flight(&self.key, self.id);
    }
}

/// Node's two caches: the authoritative lane and the observation (shadow) lane.
pub struct LaneCaches<V, E = ()>
where
    V: Clone + Send + Sync + 'static,
    E: Clone + Send + Sync + 'static,
{
    pub authoritative: Arc<VerdictCache<V, E>>,
    pub observation: Arc<VerdictCache<V, E>>,
}

impl<V, E> LaneCaches<V, E>
where
    V: Clone + Send + Sync + 'static,
    E: Clone + Send + Sync + 'static,
{
    pub fn new(cfg: CacheConfig) -> Self {
        Self {
            authoritative: Arc::new(VerdictCache::new(cfg)),
            observation: Arc::new(VerdictCache::new(cfg)),
        }
    }

    /// The lane a call uses (`cfg.policy_observation_only`).
    pub fn lane(&self, observation_only: bool) -> &Arc<VerdictCache<V, E>> {
        if observation_only {
            &self.observation
        } else {
            &self.authoritative
        }
    }
}
