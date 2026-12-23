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
    pub(super) refresh_failed: bool,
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
            refresh_failed: false,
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
    key_gen: HashMap<String, u64>,
    generation: u64,
    seq: u64,
}

/// Ensures an inflight/refreshing registration is removed (only if its token still owns the slot)
/// even if the spawned load task fails or panics.
struct FlightCleanup {
    cache: Arc<ListCache>,
    key: String,
    token: u64,
    is_refresh: bool,
    armed: bool,
}

impl FlightCleanup {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for FlightCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut g = self.cache.inner.lock();
        if self.is_refresh {
            if g.refreshing.get(&self.key) != Some(&self.token) {
                return;
            }
            g.refreshing.remove(&self.key);
        } else {
            if g.inflight
                .get(&self.key)
                .is_none_or(|(t, _)| *t != self.token)
            {
                return;
            }
            g.inflight.remove(&self.key);
        }
        // Failed or cancelled loads leave the panel copy usable only for display.
        if let Some(entry) = g.map.get_mut(&self.key) {
            entry.built.refresh_failed = true;
        }
    }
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
        g.key_gen.clear();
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

    fn finish_load(
        &self,
        key: &str,
        start_gen: u64,
        start_kgen: u64,
        token: u64,
        is_refresh: bool,
        built: &Built,
    ) {
        let now = (self.clock)();
        let mut g = self.inner.lock();
        let still_current = g.generation == start_gen
            && g.key_gen.get(key).copied().unwrap_or(0) == start_kgen
            && if is_refresh {
                g.refreshing.get(key) == Some(&token)
            } else {
                g.inflight.get(key).is_some_and(|(t, _)| *t == token)
            };
        if still_current {
            if built.value["data"]["stale"] == true {
                g.map.remove(key);
            } else {
                g.map.insert(
                    key.to_owned(),
                    Stored {
                        built: built.clone(),
                        at: now,
                    },
                );
            }
        }
        if is_refresh {
            if g.refreshing.get(key) == Some(&token) {
                g.refreshing.remove(key);
            }
        } else if g.inflight.get(key).is_some_and(|(t, _)| *t == token) {
            g.inflight.remove(key);
        }
    }

    /// `getOrSetSWRWithMeta` → `(built, cacheStatus)`.
    pub async fn get_or_load(
        self: &Arc<Self>,
        key: &str,
        bypass: bool,
        loader: impl FnOnce() -> LoadFut,
    ) -> Result<(Built, &'static str), String> {
        use futures_util::FutureExt;
        enum Step {
            Fresh(Built),
            Stale(Built, Option<(u64, u64, u64)>),
            Join(Shared),
            Load {
                start_gen: u64,
                start_kgen: u64,
                token: u64,
                tx: tokio::sync::oneshot::Sender<Result<Built, String>>,
                shared: Shared,
            },
        }
        let now = (self.clock)();
        let step = {
            let mut g = self.inner.lock();
            let mut step = None;
            if !bypass {
                if let Some(s) = g.map.get(key) {
                    let age = (now - s.at).max(0);
                    if age <= FRESH_MS {
                        step = Some(Step::Fresh(s.built.clone()));
                    } else if age <= TTL_MS {
                        let built = s.built.clone();
                        let bg = if g.refreshing.contains_key(key) || g.inflight.contains_key(key) {
                            None
                        } else {
                            g.seq += 1;
                            let token = g.seq;
                            let start_gen = g.generation;
                            let start_kgen = g.key_gen.get(key).copied().unwrap_or(0);
                            g.refreshing.insert(key.to_owned(), token);
                            Some((start_gen, start_kgen, token))
                        };
                        step = Some(Step::Stale(built, bg));
                    }
                }
                if step.is_none()
                    && let Some((_, f)) = g.inflight.get(key)
                {
                    step = Some(Step::Join(f.clone()));
                }
            }
            match step {
                Some(s) => s,
                None => {
                    // Atomically register the shared inflight slot while holding the lock so two
                    // concurrent misses never race into separate loader invocations. Bumping
                    // `key_gen` supersedes any earlier background refresh or superseded bypass.
                    g.seq += 1;
                    let token = g.seq;
                    let start_gen = g.generation;
                    let kgen = g.key_gen.entry(key.to_owned()).or_insert(0);
                    *kgen += 1;
                    let start_kgen = *kgen;
                    g.refreshing.remove(key);
                    let (tx, rx) = tokio::sync::oneshot::channel::<Result<Built, String>>();
                    let shared: Shared = async move {
                        rx.await
                            .unwrap_or_else(|_| Err("list cache load cancelled".into()))
                    }
                    .boxed()
                    .shared();
                    g.inflight.insert(key.to_owned(), (token, shared.clone()));
                    Step::Load {
                        start_gen,
                        start_kgen,
                        token,
                        tx,
                        shared,
                    }
                }
            }
        };
        match step {
            Step::Fresh(b) => Ok((b, "hit")),
            Step::Stale(b, bg) => {
                if let Some((start_gen, start_kgen, token)) = bg {
                    let load = loader();
                    let this = self.clone();
                    let k = key.to_owned();
                    crate::swr::spawn_load(async move {
                        let mut guard = FlightCleanup {
                            cache: this.clone(),
                            key: k.clone(),
                            token,
                            is_refresh: true,
                            armed: true,
                        };
                        let res = match load.await {
                            Ok(value) => crate::swr::spawn_blocking_load(move || Built::new(value))
                                .await
                                .map_err(|e| e.to_string()),
                            Err(e) => Err(e),
                        };
                        if let Ok(built) = res {
                            this.finish_load(&k, start_gen, start_kgen, token, true, &built);
                            guard.disarm();
                        }
                    });
                }
                Ok((b, "stale"))
            }
            Step::Join(f) => f.await.map(|b| (b, "hit")),
            Step::Load {
                start_gen,
                start_kgen,
                token,
                tx,
                shared,
            } => {
                let load = loader();
                let this = self.clone();
                let k = key.to_owned();
                crate::swr::spawn_load(async move {
                    let mut guard = FlightCleanup {
                        cache: this.clone(),
                        key: k.clone(),
                        token,
                        is_refresh: false,
                        armed: true,
                    };
                    let res = match load.await {
                        Ok(value) => crate::swr::spawn_blocking_load(move || Built::new(value))
                            .await
                            .map_err(|e| e.to_string()),
                        Err(e) => Err(e),
                    };
                    if let Ok(built) = &res {
                        this.finish_load(&k, start_gen, start_kgen, token, false, built);
                        guard.disarm();
                    }
                    drop(guard);
                    let _ = tx.send(res);
                });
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

    #[tokio::test]
    async fn cold_load_error_clears_inflight_so_next_request_retries() {
        let (c, _clock) = cache();
        let loads = Arc::new(AtomicUsize::new(0));
        let l1 = loads.clone();
        let err = c
            .get_or_load("k", false, || {
                Box::pin(async move {
                    l1.fetch_add(1, Ordering::SeqCst);
                    Err("boom".to_owned())
                })
            })
            .await;
        assert!(err.is_err());
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        // Subsequent load must NOT reuse the failed future: it retries and succeeds.
        let (b, s) = c
            .get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        assert_eq!(s, "miss");
        assert_eq!(b.value["n"], json!(2));
        assert_eq!(loads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn background_refresh_cannot_overwrite_bypass_or_remove_new_flight() {
        let (c, _clock) = cache();
        let loads = Arc::new(AtomicUsize::new(0));
        c.get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        c.mark_stale();
        let bg_entered = Arc::new(tokio::sync::Notify::new());
        let bg_release = Arc::new(tokio::sync::Notify::new());
        let (e1, r1, l1) = (bg_entered.clone(), bg_release.clone(), loads.clone());
        let (stale, st) = c
            .get_or_load("k", false, move || {
                Box::pin(async move {
                    e1.notify_one();
                    r1.notified().await;
                    let n = l1.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(json!({ "from": "stale-bg", "n": n }))
                })
            })
            .await
            .unwrap();
        assert_eq!(st, "stale");
        assert_eq!(stale.value["n"], json!(1));
        bg_entered.notified().await;

        // While stale-bg is running, a bypass load starts and finishes with newer data.
        let bypass_gate = Arc::new(tokio::sync::Notify::new());
        let bypass_entered = Arc::new(tokio::sync::Notify::new());
        let (be, bg, c_b) = (bypass_entered.clone(), bypass_gate.clone(), c.clone());
        let bypass_task = tokio::spawn(async move {
            c_b.get_or_load("k", true, move || {
                Box::pin(async move {
                    be.notify_one();
                    bg.notified().await;
                    Ok(json!({ "from": "bypass" }))
                })
            })
            .await
        });
        bypass_entered.notified().await;

        // Release stale-bg while bypass is STILL in flight: stale-bg must neither overwrite `map`
        // nor remove the bypass flight from `inflight`.
        bg_release.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // A concurrent non-bypass miss should join the running bypass flight (proving stale-bg
        // did NOT delete bypass's inflight entry).
        let c_join = c.clone();
        let joined_calls = Arc::new(AtomicUsize::new(0));
        let jc = joined_calls.clone();
        let join_task = tokio::spawn(async move {
            // Make map entry hard-expired so this reader goes to inflight.
            c_join.inner.lock().map.clear();
            c_join.get_or_load("k", false, || counting(&jc, None)).await
        });
        tokio::task::yield_now().await;
        bypass_gate.notify_one();

        let (b_res, b_st) = bypass_task.await.unwrap().unwrap();
        assert_eq!(b_st, "bypass");
        assert_eq!(b_res.value["from"], json!("bypass"));
        let (j_res, j_st) = join_task.await.unwrap().unwrap();
        assert_eq!(j_st, "hit");
        assert_eq!(j_res.value["from"], json!("bypass"));
        assert_eq!(joined_calls.load(Ordering::SeqCst), 0);

        // Cache holds the bypass value, never overwritten by stale-bg.
        let (cur, cur_st) = c
            .get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        assert_eq!(cur_st, "hit");
        assert_eq!(cur.value["from"], json!("bypass"));
    }

    #[tokio::test]
    async fn background_refresh_after_hard_expiry_does_not_overwrite_fresh_miss() {
        let (c, clock) = cache();
        let loads = Arc::new(AtomicUsize::new(0));
        c.get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        c.mark_stale();
        let bg_entered = Arc::new(tokio::sync::Notify::new());
        let bg_release = Arc::new(tokio::sync::Notify::new());
        let (e1, r1) = (bg_entered.clone(), bg_release.clone());
        let (_, st) = c
            .get_or_load("k", false, move || {
                Box::pin(async move {
                    e1.notify_one();
                    r1.notified().await;
                    Ok(json!({ "from": "old-bg" }))
                })
            })
            .await
            .unwrap();
        assert_eq!(st, "stale");
        bg_entered.notified().await;

        // Hard-expire the entry and complete a fresh miss load.
        clock.fetch_add(TTL_MS + 1, Ordering::SeqCst);
        let (fresh, fst) = c
            .get_or_load("k", false, || {
                Box::pin(async move { Ok(json!({ "from": "fresh-miss" })) })
            })
            .await
            .unwrap();
        assert_eq!(fst, "miss");
        assert_eq!(fresh.value["from"], json!("fresh-miss"));

        // Now let old-bg finish: it must NOT overwrite the fresher miss result.
        bg_release.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let (cur, cst) = c
            .get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        assert_eq!(cst, "hit");
        assert_eq!(cur.value["from"], json!("fresh-miss"));
    }

    #[tokio::test]
    async fn stale_read_during_inflight_bypass_does_not_spawn_extra_refresh_or_clobber_bypass() {
        let (c, _clock) = cache();
        let loads = Arc::new(AtomicUsize::new(0));
        c.get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        c.mark_stale();

        // Start a bypass=true load while the cached entry is in the stale window.
        let bypass_entered = Arc::new(tokio::sync::Notify::new());
        let bypass_release = Arc::new(tokio::sync::Notify::new());
        let (be, br, cb) = (bypass_entered.clone(), bypass_release.clone(), c.clone());
        let bypass_task = tokio::spawn(async move {
            cb.get_or_load("k", true, move || {
                Box::pin(async move {
                    be.notify_one();
                    br.notified().await;
                    Ok(json!({ "from": "bypass" }))
                })
            })
            .await
        });
        bypass_entered.notified().await;

        // A concurrent non-bypass read in the stale window serves the stale entry immediately,
        // MUST NOT spawn a redundant non-bypass background refresh while `bypass` is in flight,
        // and therefore cannot overwrite `map["k"]` after `bypass` completes.
        let extra_bg_calls = Arc::new(AtomicUsize::new(0));
        let ebc = extra_bg_calls.clone();
        let (stale, st) = c
            .get_or_load("k", false, move || {
                ebc.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move { Ok(json!({ "from": "redundant-bg" })) })
            })
            .await
            .unwrap();
        assert_eq!(st, "stale");
        assert_eq!(stale.value["n"], json!(1));
        assert_eq!(
            extra_bg_calls.load(Ordering::SeqCst),
            0,
            "stale read must not spawn a redundant background refresh while bypass is in flight"
        );

        bypass_release.notify_one();
        let (b_res, b_st) = bypass_task.await.unwrap().unwrap();
        assert_eq!(b_st, "bypass");
        assert_eq!(b_res.value["from"], json!("bypass"));

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let (cur, cur_st) = c
            .get_or_load("k", false, || counting(&loads, None))
            .await
            .unwrap();
        assert_eq!(cur_st, "hit");
        assert_eq!(cur.value["from"], json!("bypass"));
        assert_eq!(extra_bg_calls.load(Ordering::SeqCst), 0);
    }
}
