use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::watch;
use tokio::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyDigest([u8; 32]);

impl KeyDigest {
    pub fn of(key: &[u16]) -> Self {
        Self(vm2_jscompat::string::sha256_units(key))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Storage {
    Pass,
    Block,
    NoStore,
}

#[derive(Clone, Copy, Debug)]
pub struct CacheConfig {
    pub pass_ttl: Duration,
    pub pass_capacity: usize,
    pub block_capacity: usize,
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

/// Table holds only the sender, so `receiver_count()` is the exact number of active waiters.
type Flight<V, E> = Arc<watch::Sender<Option<Result<V, E>>>>;

struct Inner<V, E> {
    pass: Lru<KeyDigest, Row<V>>,
    block: Lru<KeyDigest, Row<V>>,
    flights: HashMap<KeyDigest, (u64, Flight<V, E>)>,
    next_flight: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Replay,
    Fetched,
    Merged,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchError<E> {
    Failed(E),
    Cancelled,
}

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

    pub fn sizes(&self) -> (usize, usize) {
        let inner = self.inner.lock();
        (inner.pass.len(), inner.block.len())
    }

    pub fn inflight(&self) -> usize {
        self.inner.lock().flights.len()
    }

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
                                // Publish before leaving `flights` so concurrent joiners observe the result via `wait_for`.
                                let _ = tx.send(Some(shared));
                                break;
                            }
                            () = tx.closed() => {
                                // Check `receiver_count` and remove under the cache lock so nobody can join an ending flight.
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

/// Removes the flight entry on completion, cancellation, or panic so waiters never hang.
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

    pub fn lane(&self, observation_only: bool) -> &Arc<VerdictCache<V, E>> {
        if observation_only {
            &self.observation
        } else {
            &self.authoritative
        }
    }
}
