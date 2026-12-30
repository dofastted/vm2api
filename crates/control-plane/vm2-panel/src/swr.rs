//! In-process stand-in for Node's `DashboardCache` (cache/dashboard-cache.mjs + cache-client.mjs):
//! SWR read-through (`getOrSetSWRWithMeta`) and the bounded snapshot cache (`getOrLoadSnapshot`),
//! with per-key single-flight, plus `sendCachedJson` (http/respond.mjs:157) and Node's ETag
//! (`computeEtag` = first 32 hex of sha256(`stableStringify(value)`)).
//!
//! vm2d is a single process, so there is no Redis tier; entries live in one map keyed by
//! `namespace:stableStringify(params)`.

use crate::handlers::RequestMeta;
use crate::response::json;
use async_trait::async_trait;
use axum::body::Body;
use axum::response::Response;
use futures_util::future::BoxFuture;
use http::{HeaderValue, StatusCode, header};
use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use vm2_store::jscompat_local::number_to_string;

tokio::task_local! {
    static BUILD_PERMIT: Arc<tokio::sync::OwnedSemaphorePermit>;
}

/// Detached panel loaders must retain admission even when their HTTP waiter disconnects.
pub fn admitted_build<T>(
    permit: tokio::sync::OwnedSemaphorePermit,
    build: impl Future<Output = T>,
) -> impl Future<Output = T> {
    BUILD_PERMIT.scope(Arc::new(permit), build)
}

pub fn spawn_load<T: Send + 'static>(
    load: impl Future<Output = T> + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    match BUILD_PERMIT.try_with(Arc::clone) {
        Ok(permit) => tokio::spawn(BUILD_PERMIT.scope(permit, load)),
        Err(_) => tokio::spawn(load),
    }
}

/// A submitted blocking job may outlive even the loader's own timeout.
pub fn spawn_blocking_load<T: Send + 'static>(
    load: impl FnOnce() -> T + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    match BUILD_PERMIT.try_with(Arc::clone) {
        Ok(permit) => tokio::task::spawn_blocking(move || BUILD_PERMIT.sync_scope(permit, load)),
        Err(_) => tokio::task::spawn_blocking(load),
    }
}

/// Optional external cache metrics provider (e.g. `gateway-store`'s live L1 + dual-Redis L2 cache)
/// injected by the host runtime so `GET /api/panel/database/metrics` reports real Redis L2 state
/// (`mode`, `l2_redis`, optional `l2_redis_state`, `dual_redis`, and ping latency).
#[async_trait]
pub trait CacheMetricsProvider: Send + Sync {
    async fn metrics(&self, panel_metrics: &Value) -> Value;
}

/// `stableStringify(value)` (cache-client.mjs:44).
pub fn stable_stringify(v: &Value) -> String {
    let mut out = String::new();
    write_stable(v, &mut out);
    out
}

fn write_stable(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if f.is_finite() {
                out.push_str(&number_to_string(f));
            } else {
                out.push_str("null");
            }
        }
        Value::String(s) => out.push_str(&serde_json::to_string(s).unwrap_or_default()),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_stable(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                write_stable(&map[*k], out);
            }
            out.push('}');
        }
    }
}

/// `computeEtag(value)`.
pub fn compute_etag(v: &Value) -> String {
    let raw = match v {
        Value::String(s) => s.clone(),
        other => stable_stringify(other),
    };
    let digest = Sha256::digest(raw.as_bytes());
    format!("\"{}\"", &hex::encode(digest)[..32])
}

/// `matchesEtag(ifNoneMatch, etag)`.
pub fn matches_etag(if_none_match: &str, etag: &str) -> bool {
    let raw = vm2_store::jscompat_local::js_trim(if_none_match);
    if raw.is_empty() || etag.is_empty() {
        return false;
    }
    if raw == "*" {
        return true;
    }
    let norm = |s: &str| -> String {
        let t = vm2_store::jscompat_local::js_trim(s);
        if t.len() >= 2 && t[..2].eq_ignore_ascii_case("W/") {
            t[2..].to_owned()
        } else {
            t.to_owned()
        }
    };
    let target = norm(etag);
    raw.split(',').any(|c| norm(c) == target)
}

/// A cached value with its ETag and cache status (`{ value, etag, cacheStatus }`).
#[derive(Clone, Debug)]
pub struct Entry {
    pub value: Arc<Value>,
    pub etag: String,
    pub cache_status: &'static str,
}

pub type Loader = Arc<dyn Fn() -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;

struct Stored {
    value: Arc<Value>,
    etag: String,
    at: i64,
    expires: i64,
}

#[derive(Default)]
struct Counters {
    hits: std::sync::atomic::AtomicU64,
    misses: std::sync::atomic::AtomicU64,
    sets: std::sync::atomic::AtomicU64,
    evictions: std::sync::atomic::AtomicU64,
    coalesced: std::sync::atomic::AtomicU64,
    invalidations: std::sync::atomic::AtomicU64,
    stale: std::sync::atomic::AtomicU64,
    refreshes: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
struct Inner {
    map: HashMap<String, Stored>,
    /// Key -> unique monotonic refresh_id of the currently running background refresh.
    refreshing: HashMap<String, u64>,
    /// Bumped by [`PanelCache::clear`]; one namespace's invalidations are counted apart, so
    /// dropping `panel` never discards a slow load of another namespace still in flight.
    generation: u64,
    ns_generations: HashMap<String, u64>,
    /// Per-key monotonic epoch bumped on `bypass` (`refresh=1`) so an older background refresh
    /// or older miss cannot overwrite a forced refresh.
    key_epochs: HashMap<String, u64>,
    /// Monotonic counter for unique background refresh IDs and per-key bypass epochs.
    next_seq: u64,
}

fn ns_prefixes(ns: &str) -> (String, String) {
    (format!("{ns}:"), format!("snap:{ns}:"))
}

impl Inner {
    /// Changes whenever something that covers `key` is invalidated.
    fn generation_of(&self, key: &str) -> (u64, u64) {
        let ns = self
            .ns_generations
            .iter()
            .filter(|(ns, _)| {
                let (plain, snapshot) = ns_prefixes(ns);
                key.starts_with(&plain) || key.starts_with(&snapshot)
            })
            .fold(0u64, |sum, (_, n)| sum.wrapping_add(*n));
        (self.generation, ns)
    }
}

/// SWR + snapshot cache.
pub struct PanelCache {
    counters: Counters,
    inner: Mutex<Inner>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    max_entries: usize,
    metrics_provider: RwLock<Option<Arc<dyn CacheMetricsProvider>>>,
}

impl PanelCache {
    pub fn new(clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        Self {
            counters: Counters::default(),
            inner: Mutex::new(Inner::default()),
            locks: Mutex::new(HashMap::new()),
            clock,
            max_entries: 2048,
            metrics_provider: RwLock::new(None),
        }
    }

    /// Attach a live external cache metrics provider (e.g. `gateway-store` L1 + dual-Redis L2).
    pub fn set_metrics_provider(&self, provider: Arc<dyn CacheMetricsProvider>) {
        *self.metrics_provider.write() = Some(provider);
    }

    /// Live cache metrics snapshot: merges the injected external [`CacheMetricsProvider`] when
    /// attached, otherwise falls back to the in-process SWR L1 snapshot.
    pub async fn metrics_async(&self) -> Value {
        let base = self.metrics();
        let provider = self.metrics_provider.read().clone();
        match provider {
            Some(p) => p.metrics(&base).await,
            None => base,
        }
    }

    pub fn key(ns: &str, params: &Value) -> String {
        format!("{ns}:{}", stable_stringify(params))
    }

    /// `cache.stats()` shape (`MultiTierCacheMetrics`): one in-process tier, no Redis.
    pub fn metrics(&self) -> Value {
        use std::sync::atomic::Ordering::Relaxed;
        let c = &self.counters;
        let (hits, misses) = (c.hits.load(Relaxed), c.misses.load(Relaxed));
        let total = hits + misses;
        serde_json::json!({
            "enabled": true,
            "mode": "l1",
            "l1": {
                "size": self.inner.lock().map.len(),
                "max_items": self.max_entries,
                "hits": hits,
                "misses": misses,
                "hit_rate": if total > 0 { serde_json::json!(((hits as f64 / total as f64) * 10_000.0).round() / 10_000.0) } else { Value::Null },
                "sets": c.sets.load(Relaxed),
                "evictions": c.evictions.load(Relaxed),
            },
            "l2_redis": {
                "configured": false, "connected": false, "hits": 0, "misses": 0, "hit_rate": null, "errors": 0,
                "circuit_open": false, "circuit_trips": 0,
            },
            "singleflight_coalesced": c.coalesced.load(Relaxed),
            "swr_stale_hits": c.stale.load(Relaxed),
            "swr_refreshes": c.refreshes.load(Relaxed),
            "invalidations": c.invalidations.load(Relaxed),
            "dual_redis": false,
        })
    }

    #[cfg(test)]
    /// Background stale-while-revalidate refreshes still running (tests wait for 0 instead of
    /// sleeping; a refresh that lands late would be stamped with a later clock).
    pub fn refreshing_count(&self) -> usize {
        self.inner.lock().refreshing.len()
    }

    /// Drop everything (`invalidateAllCaches`).
    pub fn clear(&self) {
        self.counters
            .invalidations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut g = self.inner.lock();
        g.map.clear();
        g.refreshing.clear();
        g.key_epochs.clear();
        g.generation = g.generation.wrapping_add(1);
    }

    /// Drop one namespace (`invalidateNamespaces([ns])`).
    pub fn invalidate_namespace(&self, ns: &str) {
        self.counters
            .invalidations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (prefix, snapshot_prefix) = ns_prefixes(ns);
        let keep = |key: &str| !key.starts_with(&prefix) && !key.starts_with(&snapshot_prefix);
        let mut g = self.inner.lock();
        g.map.retain(|k, _| keep(k));
        g.refreshing.retain(|k, _| keep(k));
        g.key_epochs.retain(|k, _| keep(k));
        let n = g.ns_generations.entry(ns.to_owned()).or_default();
        *n = n.wrapping_add(1);
    }

    fn key_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock();
        if locks.len() > 4096 {
            locks.retain(|_, l| Arc::strong_count(l) > 1);
        }
        locks.entry(key.to_owned()).or_default().clone()
    }

    fn store(
        &self,
        key: &str,
        value: Arc<Value>,
        etag: String,
        ttl_ms: i64,
        generation: (u64, u64),
        key_epoch: u64,
    ) {
        let now = (self.clock)();
        let mut g = self.inner.lock();
        if g.generation_of(key) != generation {
            return;
        }
        if g.key_epochs.get(key).copied().unwrap_or(0) != key_epoch {
            return;
        }
        if value["data"]["stale"] == true {
            g.map.remove(key);
            return;
        }
        if g.map.len() >= self.max_entries {
            let oldest = g
                .map
                .iter()
                .min_by_key(|(_, s)| s.at)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                g.map.remove(&k);
                self.counters
                    .evictions
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        self.counters
            .sets
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        g.map.insert(
            key.to_owned(),
            Stored {
                value,
                etag,
                at: now,
                expires: now + ttl_ms,
            },
        );
    }

    async fn load(
        &self,
        key: &str,
        loader: &Loader,
        ttl_ms: i64,
        bypass: bool,
    ) -> Result<Entry, String> {
        self.counters
            .misses
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (generation, key_epoch) = {
            let mut g = self.inner.lock();
            let generation = g.generation_of(key);
            let key_epoch = if bypass {
                g.next_seq = g.next_seq.wrapping_add(1).max(1);
                let seq = g.next_seq;
                if g.key_epochs.len() > self.max_entries * 4 {
                    let active_map: std::collections::HashSet<String> =
                        g.map.keys().chain(g.refreshing.keys()).cloned().collect();
                    g.key_epochs.retain(|k, _| active_map.contains(k));
                }
                g.key_epochs.insert(key.to_owned(), seq);
                g.refreshing.remove(key);
                seq
            } else {
                g.key_epochs.get(key).copied().unwrap_or(0)
            };
            (generation, key_epoch)
        };
        // Poll foreground loads in the caller's admission scope. Any detached child must
        // inherit it through spawn_load or spawn_blocking_load, just like an SWR refresh.
        let value = Arc::new(loader().await?);
        let etag = compute_etag(&value);
        self.store(
            key,
            value.clone(),
            etag.clone(),
            ttl_ms,
            generation,
            key_epoch,
        );
        Ok(Entry {
            value,
            etag,
            cache_status: if bypass { "bypass" } else { "miss" },
        })
    }

    /// `getOrSetSWRWithMeta(ns, params, loader, { freshTtlMs, ttlMs, bypass })`.
    pub async fn swr(
        self: &Arc<Self>,
        ns: &str,
        params: &Value,
        loader: Loader,
        fresh_ttl_ms: i64,
        ttl_ms: i64,
        bypass: bool,
    ) -> Result<Entry, String> {
        let key = Self::key(ns, params);
        let hard = ttl_ms.max(1_000);
        let fresh = fresh_ttl_ms.max(250).min(hard);
        if bypass {
            return self.load(&key, &loader, hard, true).await;
        }
        if let Some(hit) = self.peek(&key, fresh, hard, &loader) {
            return Ok(hit);
        }
        let lock = self.key_lock(&key);
        let _guard = lock.lock().await;
        if let Some(mut hit) = self.peek(&key, fresh, hard, &loader) {
            // Coalesced behind another loader: Node reports `hit` for the waiter.
            self.counters
                .coalesced
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            hit.cache_status = "hit";
            return Ok(hit);
        }
        self.load(&key, &loader, hard, false).await
    }

    /// Fresh → hit; stale (within hard TTL) → stale + one background refresh.
    fn peek(self: &Arc<Self>, key: &str, fresh: i64, hard: i64, loader: &Loader) -> Option<Entry> {
        let now = (self.clock)();
        let mut g = self.inner.lock();
        let s = g.map.get(key)?;
        let age = (now - s.at).max(0);
        if age <= hard {
            self.counters
                .hits
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if age <= fresh {
            return Some(Entry {
                value: s.value.clone(),
                etag: s.etag.clone(),
                cache_status: "hit",
            });
        }
        if age > hard {
            g.map.remove(key);
            return None;
        }
        let entry = Entry {
            value: s.value.clone(),
            etag: s.etag.clone(),
            cache_status: "stale",
        };
        self.counters
            .stale
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !g.refreshing.contains_key(key) {
            self.counters
                .refreshes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let generation = g.generation_of(key);
            let key_epoch = g.key_epochs.get(key).copied().unwrap_or(0);
            g.next_seq = g.next_seq.wrapping_add(1).max(1);
            let refresh_id = g.next_seq;
            g.refreshing.insert(key.to_owned(), refresh_id);
            let me = self.clone();
            let key = key.to_owned();
            let loader = loader.clone();
            spawn_load(async move {
                if let Ok(v) = loader().await {
                    let v = Arc::new(v);
                    let etag = compute_etag(&v);
                    me.store(&key, v, etag, hard, generation, key_epoch);
                }
                let mut g = me.inner.lock();
                if g.refreshing.get(&key).copied() == Some(refresh_id) {
                    g.refreshing.remove(&key);
                }
            });
        }
        Some(entry)
    }

    /// `getOrLoadSnapshot(ns, params, loader, { ttlMs, bypass })`.
    pub async fn snapshot(
        self: &Arc<Self>,
        ns: &str,
        params: &Value,
        loader: Loader,
        ttl_ms: i64,
        bypass: bool,
    ) -> Result<Entry, String> {
        let key = format!("snap:{}", Self::key(ns, params));
        let ttl = ttl_ms.max(0);
        if !bypass {
            if let Some(hit) = self.peek_fixed(&key) {
                return Ok(hit);
            }
            let lock = self.key_lock(&key);
            let _guard = lock.lock().await;
            if let Some(hit) = self.peek_fixed(&key) {
                return Ok(hit);
            }
            return self.load(&key, &loader, ttl, false).await;
        }
        self.load(&key, &loader, ttl, true).await
    }

    fn peek_fixed(&self, key: &str) -> Option<Entry> {
        let now = (self.clock)();
        let mut g = self.inner.lock();
        let s = g.map.get(key)?;
        if now > s.expires {
            g.map.remove(key);
            return None;
        }
        self.counters
            .hits
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(Entry {
            value: s.value.clone(),
            etag: s.etag.clone(),
            cache_status: "hit",
        })
    }
}

#[cfg(test)]
#[tokio::test]
async fn p1_snapshot_coalesces_and_invalidates_only_its_namespace() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let cache = Arc::new(PanelCache::new(Arc::new(|| 42)));
    let calls = Arc::new(AtomicUsize::new(0));
    let loader: Loader = Arc::new(move || {
        let count = calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            tokio::task::yield_now().await;
            Ok(Value::from(count))
        })
    });
    let read = |ns: &'static str| cache.snapshot(ns, &Value::Null, loader.clone(), 1000, false);
    let (first, second) = tokio::join!(read("panel"), read("panel"));
    assert_eq!(*first.unwrap().value, 0);
    assert_eq!(*second.unwrap().value, 0);
    assert_eq!(*read("panel-extra").await.unwrap().value, 1);
    cache.invalidate_namespace("panel");
    assert_eq!(*read("panel-extra").await.unwrap().value, 1);
    assert_eq!(*read("panel").await.unwrap().value, 2);
}

#[cfg(test)]
#[tokio::test]
async fn a_load_in_flight_is_only_discarded_by_its_own_namespace() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let cache = Arc::new(PanelCache::new(Arc::new(|| 42)));
    let calls = Arc::new(AtomicUsize::new(0));
    // Invalidates `ns` while the value is being computed.
    let loads = |ns: Option<&'static str>| -> Loader {
        let (cache, calls) = (cache.clone(), calls.clone());
        Arc::new(move || {
            let (cache, count) = (cache.clone(), calls.fetch_add(1, Ordering::SeqCst));
            Box::pin(async move {
                match ns {
                    Some("*") => cache.clear(),
                    Some(ns) => cache.invalidate_namespace(ns),
                    None => {}
                }
                Ok(Value::from(count))
            })
        })
    };
    for (ns, kept) in [
        ("panel", true),
        ("billing", true),
        ("billing-stats", false),
        ("*", false),
    ] {
        cache.clear();
        for snapshot in [false, true] {
            let read = |loader: Loader| {
                let cache = cache.clone();
                async move {
                    let read = if snapshot {
                        let key = "billing-stats";
                        cache.snapshot(key, &Value::Null, loader, 1000, false).await
                    } else {
                        cache
                            .swr("billing-stats", &Value::Null, loader, 1000, 1000, false)
                            .await
                    };
                    read.unwrap().value
                }
            };
            let first = read(loads(Some(ns))).await;
            let second = read(loads(None)).await;
            assert_eq!(first == second, kept, "{ns} snapshot={snapshot}");
        }
    }
}

/// `sendCachedJson(req, res, status, payload, { etag, cacheStatus })`.
pub fn send_cached_json(
    meta: &RequestMeta,
    status: StatusCode,
    payload: &Value,
    etag: Option<&str>,
    cache_status: Option<&str>,
) -> Response {
    let tag = etag
        .map(str::to_owned)
        .unwrap_or_else(|| compute_etag(payload));
    let set = |res: &mut Response| {
        if let Ok(v) = HeaderValue::from_str(&tag) {
            res.headers_mut().insert(header::ETAG, v);
        }
        res.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-cache"),
        );
        if let Some(cs) = cache_status.and_then(|c| HeaderValue::from_str(c).ok()) {
            res.headers_mut().insert("x-snapshot-cache", cs);
        }
    };
    if let Some(inm) = meta.headers.get("if-none-match").filter(|s| !s.is_empty()) {
        if matches_etag(inm, &tag) {
            let mut res = Response::new(Body::empty());
            *res.status_mut() = StatusCode::NOT_MODIFIED;
            set(&mut res);
            res.headers_mut()
                .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
            return res;
        }
    }
    let mut res = json(status, payload);
    set(&mut res);
    res
}
