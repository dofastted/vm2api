//! In-process SWR for `GET /api/panel/vms` (`dashboard.getOrSetSWRWithMeta('panel', ..., { freshTtlMs:
//! 5000, ttlMs: 15000, bypass })`, cache-client.mjs:1073) with Node's ETag (`computeEtag` = first 32
//! hex of sha256(`stableStringify(value)`)) and `deriveEtag` for filtered views (respond.mjs:144).
//!
//! Each entry keeps the value *and* its serialized body bytes, so a fresh hit / 304 never
//! re-serializes 350 slots. Fresh (≤5 s) → served; stale (≤15 s) → served and one background
//! refresh per key; older or missing → loaded once per key (single-flight). A write to any slot
//! (`invalidate`) drops every entry, like Node's `invalidateNamespaces(['panel', ...])`; a passive
//! quota update (`mark_stale`) only ages the entries past fresh.

use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub const FRESH_MS: i64 = 5_000;
pub const TTL_MS: i64 = 15_000;

/// `stableStringify(value)` (cache-client.mjs:44).
pub fn stable_stringify(v: &Value) -> String {
    let mut out = String::with_capacity(4096);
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
                out.push_str(&super::js::num_to_string(f));
            } else {
                out.push_str("null");
            }
        }
        Value::String(s) => write_json_str(s, out),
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
                write_json_str(k, out);
                out.push(':');
                write_stable(&map[*k], out);
            }
            out.push('}');
        }
    }
}

/// `JSON.stringify(string)` (V8 escapes: `"`, `\\`, `\b\f\n\r\t`, other C0 controls as `\u00xx`).
fn write_json_str(s: &str, out: &mut String) {
    out.push('"');
    let mut start = 0;
    for (i, &b) in s.as_bytes().iter().enumerate() {
        let esc: &str = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x08 => "\\b",
            0x0c => "\\f",
            0..=0x1f => "",
            _ => continue,
        };
        out.push_str(&s[start..i]);
        if esc.is_empty() {
            out.push_str(&format!("\\u{b:04x}"));
        } else {
            out.push_str(esc);
        }
        start = i + 1;
    }
    out.push_str(&s[start..]);
    out.push('"');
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

/// `deriveEtag(baseEtag, tag, parts)` (`JSON.stringify(parts)` of strings).
pub fn derive_etag(base: &str, tag: &str, parts: &[&str]) -> Option<String> {
    if !base.ends_with('"') {
        return None;
    }
    let json = serde_json::to_string(parts).unwrap_or_default();
    let suffix = &hex::encode(Sha256::digest(json.as_bytes()))[..12];
    Some(format!("{}-{tag}:{suffix}\"", &base[..base.len() - 1]))
}

/// `matchesEtag(ifNoneMatch, etag)`.
pub fn matches_etag(if_none_match: &str, etag: &str) -> bool {
    let raw = super::js::trim(if_none_match);
    if raw.is_empty() || etag.is_empty() {
        return false;
    }
    if raw == "*" {
        return true;
    }
    let norm = |s: &str| -> String {
        let t = super::js::trim(s);
        if t.len() >= 2 && t[..2].eq_ignore_ascii_case("W/") {
            t[2..].to_owned()
        } else {
            t.to_owned()
        }
    };
    let target = norm(etag);
    raw.split(',').any(|c| norm(c) == target)
}

/// A built list (value + serialized body + ETag).
#[derive(Clone, Debug)]
pub struct Built {
    pub value: Arc<Value>,
    pub body: bytes::Bytes,
    pub etag: String,
}

impl Built {
    pub fn new(value: Value) -> Self {
        // The ETag (stable stringify + sha256) and the body bytes are independent: build both at once.
        let (etag, body) = std::thread::scope(|sc| {
            let h = sc.spawn(|| compute_etag(&value));
            let body =
                bytes::Bytes::from(serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec()));
            (h.join().unwrap_or_else(|_| compute_etag(&value)), body)
        });
        Self {
            value: Arc::new(value),
            body,
            etag,
        }
    }
}

struct Stored {
    built: Built,
    at: i64,
}

type Shared =
    futures_util::future::Shared<Pin<Box<dyn Future<Output = Result<Built, String>> + Send>>>;

#[derive(Default)]
struct Inner {
    map: HashMap<String, Stored>,
    inflight: HashMap<String, (u64, Shared)>,
    refreshing: HashMap<String, u64>,
    generation: u64,
    seq: u64,
}

/// The SWR store (one per panel process).
pub struct ListCache {
    inner: Mutex<Inner>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

pub type LoadFut = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;

impl ListCache {
    pub fn new(clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            clock,
        }
    }

    /// Drop every entry (`invalidateNamespaces(['panel', ...])`); loads already running do not
    /// store their (pre-write) result.
    pub fn invalidate(&self) {
        let mut g = self.inner.lock();
        g.map.clear();
        g.inflight.clear();
        g.refreshing.clear();
        g.generation += 1;
    }

    /// A soft change (a passive quota window moved): every entry turns stale so the next read
    /// serves it once and refreshes in the background. Unlike [`ListCache::invalidate`] it keeps
    /// loads in flight (and lets them store their result): the quota feed fires many times a
    /// minute, and dropping the in-flight load turned every poll into a fresh, serial rebuild.
    pub fn mark_stale(&self) {
        let stale_at = (self.clock)() - FRESH_MS - 1;
        let mut g = self.inner.lock();
        for s in g.map.values_mut() {
            // Only ever age an entry: one already stale keeps its (older) time and expiry.
            s.at = s.at.min(stale_at);
        }
    }

    fn spawn_load(self: &Arc<Self>, key: &str, load: LoadFut) -> Shared {
        use futures_util::FutureExt;
        let this = self.clone();
        let key_owned = key.to_owned();
        let generation = self.inner.lock().generation;
        let fut: Pin<Box<dyn Future<Output = Result<Built, String>> + Send>> =
            Box::pin(async move {
                let value = load.await?;
                let built = tokio::task::spawn_blocking(move || Built::new(value))
                    .await
                    .map_err(|e| e.to_string())?;
                let now = (this.clock)();
                let mut g = this.inner.lock();
                if g.generation == generation {
                    g.map.insert(
                        key_owned.clone(),
                        Stored {
                            built: built.clone(),
                            at: now,
                        },
                    );
                }
                g.inflight.remove(&key_owned);
                Ok(built)
            });
        fut.shared()
    }

    /// `getOrSetSWRWithMeta` → `(built, cacheStatus)`.
    pub async fn get_or_load(
        self: &Arc<Self>,
        key: &str,
        bypass: bool,
        loader: impl FnOnce() -> LoadFut,
    ) -> Result<(Built, &'static str), String> {
        enum Step {
            Fresh(Built),
            Stale(Built, Option<u64>),
            Join(Shared),
            Load,
        }
        let now = (self.clock)();
        let step = {
            let mut g = self.inner.lock();
            let mut step = Step::Load;
            if !bypass {
                if let Some(s) = g.map.get(key) {
                    let age = (now - s.at).max(0);
                    if age <= FRESH_MS {
                        step = Step::Fresh(s.built.clone());
                    } else if age <= TTL_MS {
                        let built = s.built.clone();
                        let token = if g.refreshing.contains_key(key) {
                            None
                        } else {
                            g.seq += 1;
                            let t = g.seq;
                            g.refreshing.insert(key.to_owned(), t);
                            Some(t)
                        };
                        step = Step::Stale(built, token);
                    }
                }
                if matches!(step, Step::Load) {
                    if let Some((_, f)) = g.inflight.get(key) {
                        step = Step::Join(f.clone());
                    }
                }
            } else {
                g.inflight.remove(key);
                g.refreshing.remove(key);
            }
            step
        };
        match step {
            Step::Fresh(b) => Ok((b, "hit")),
            Step::Stale(b, token) => {
                if let Some(token) = token {
                    let fut = self.spawn_load(key, loader());
                    let this = self.clone();
                    let k = key.to_owned();
                    tokio::spawn(async move {
                        let _ = fut.await;
                        let mut g = this.inner.lock();
                        if g.refreshing.get(&k) == Some(&token) {
                            g.refreshing.remove(&k);
                        }
                    });
                }
                Ok((b, "stale"))
            }
            Step::Join(f) => f.await.map(|b| (b, "hit")),
            Step::Load => {
                let shared = self.spawn_load(key, loader());
                {
                    let mut g = self.inner.lock();
                    g.seq += 1;
                    let token = g.seq;
                    g.inflight.insert(key.to_owned(), (token, shared.clone()));
                }
                let built = shared.await?;
                Ok((built, if bypass { "bypass" } else { "miss" }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    fn cache() -> (Arc<ListCache>, Arc<AtomicI64>) {
        let clock = Arc::new(AtomicI64::new(1_000_000));
        let c = clock.clone();
        (
            Arc::new(ListCache::new(Arc::new(move || c.load(Ordering::SeqCst)))),
            clock,
        )
    }

    fn counting(loads: &Arc<AtomicUsize>, gate: Option<Arc<tokio::sync::Notify>>) -> LoadFut {
        let loads = loads.clone();
        Box::pin(async move {
            if let Some(g) = gate {
                g.notified().await;
            }
            let n = loads.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(json!({ "n": n }))
        })
    }

    #[tokio::test]
    async fn mark_stale_keeps_the_inflight_load_and_lets_it_store() {
        let (c, _clock) = cache();
        let loads = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Notify::new());
        let (l, g) = (loads.clone(), gate.clone());
        let c1 = c.clone();
        let first =
            tokio::spawn(async move { c1.get_or_load("k", false, || counting(&l, Some(g))).await });
        tokio::task::yield_now().await;
        // A quota update lands while the first load runs: it must not orphan the load.
        c.mark_stale();
        let (l2, g2) = (loads.clone(), gate.clone());
        let c2 = c.clone();
        let second =
            tokio::spawn(
                async move { c2.get_or_load("k", false, || counting(&l2, Some(g2))).await },
            );
        tokio::task::yield_now().await;
        gate.notify_waiters();
        let (a, sa) = first.await.unwrap().unwrap();
        let (b, sb) = second.await.unwrap().unwrap();
        assert_eq!(
            loads.load(Ordering::SeqCst),
            1,
            "the second read joined the first load"
        );
        assert_eq!((sa, sb), ("miss", "hit"));
        assert_eq!(a.etag, b.etag);
        // ... and its result was stored.
        let (_, s) = c
            .get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        assert_eq!(s, "hit");
        assert_eq!(loads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn mark_stale_serves_the_entry_once_and_refreshes_in_background() {
        let (c, clock) = cache();
        let loads = Arc::new(AtomicUsize::new(0));
        c.get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        c.mark_stale();
        let (b, s) = c
            .get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        assert_eq!(s, "stale");
        assert_eq!(b.value["n"], json!(1));
        for _ in 0..50 {
            if loads.load(Ordering::SeqCst) == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let (fresh, s) = c
            .get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        assert_eq!((s, fresh.value["n"].clone()), ("hit", json!(2)));
        // Marking never extends an entry's life: an expired entry stays expired.
        clock.fetch_add(TTL_MS + 1, Ordering::SeqCst);
        c.mark_stale();
        let (_, s) = c
            .get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        assert_eq!(s, "miss");
    }

    #[tokio::test]
    async fn invalidate_still_drops_entries_and_inflight_results() {
        let (c, _clock) = cache();
        let loads = Arc::new(AtomicUsize::new(0));
        c.get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        c.invalidate();
        let (_, s) = c
            .get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        assert_eq!(s, "miss");
    }
}
