//! Per-judge-key health statistics (user-approved 12-10; DIFFERENCES.md D3). Data only: the panel
//! endpoint comes later. In memory, bounded, reset on restart.
//!
//! Targets and retirement keep Node's semantics (jev-intercept.mjs:1280-1311, :1469, :1505-1507):
//! a target is `url + "\0" + api_key` (`jevKeyId`); a 401/429/529 answer retires a key-bearing
//! target on the authoritative lane until a config save that touches `api_keys`/`api_key`
//! re-arms every target still configured (`rearmJevKeys`). There is no automatic recovery.
//! Network/host errors never retire a key.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};

/// Window lengths reported in a snapshot.
pub const WINDOW_SHORT: Duration = Duration::from_secs(15 * 60);
pub const WINDOW_LONG: Duration = Duration::from_secs(60 * 60);
/// Attempts kept per target (newest first out). Bounds memory and the percentile window.
pub const RING_CAPACITY: usize = 4096;
/// "host_error_recent" lasts this long after a network/timeout/non-retiring HTTP error with no
/// success since.
pub const HOST_ERROR_RECENT: Duration = Duration::from_secs(5 * 60);

/// A judge target as Node builds it (`jevTargets`): decision URL + API key (may be empty).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct JudgeTarget {
    pub url: String,
    pub api_key: String,
}

impl JudgeTarget {
    /// Node `jevKeyId`: `${url}\0${apiKey}`.
    pub fn id(&self) -> String {
        format!("{}\0{}", self.url, self.api_key)
    }

    /// Masked label: the host part of the URL and at most the key's last four characters.
    pub fn label(&self) -> String {
        let host = self
            .url
            .split("://")
            .nth(1)
            .unwrap_or(&self.url)
            .split('/')
            .next()
            .unwrap_or("");
        let chars: Vec<char> = self.api_key.chars().collect();
        if chars.is_empty() {
            return format!("{host} (no key)");
        }
        let tail: String = chars[chars.len().saturating_sub(4)..].iter().collect();
        if chars.len() <= 4 {
            format!("{host} …")
        } else {
            format!("{host} …{tail}")
        }
    }

    /// `jevKeyFingerprint` (jev-usage.mjs:24): first 12 hex of SHA-256 of the key, `""` without one.
    pub fn fingerprint(&self) -> String {
        if self.api_key.is_empty() {
            return String::new();
        }
        hex::encode(Sha256::digest(self.api_key.as_bytes()))[..12].to_string()
    }
}

/// How an attempt failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorClass {
    /// Non-2xx answer (status kept).
    Http(u16),
    Network,
    Timeout,
    /// 2xx with an unusable body (`parsePolicyDecision` null, JSON error, missing tool_evidence).
    Parse,
}

impl ErrorClass {
    pub fn as_str(&self) -> String {
        match self {
            ErrorClass::Http(s) => format!("http_{s}"),
            ErrorClass::Network => "network".into(),
            ErrorClass::Timeout => "timeout".into(),
            ErrorClass::Parse => "parse".into(),
        }
    }

    /// Node retires a key on these statuses.
    pub fn retires(&self) -> bool {
        matches!(self, ErrorClass::Http(401 | 429 | 529))
    }
}

/// Target state in a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetState {
    Ok,
    Retired,
    HostErrorRecent,
}

impl TargetState {
    pub fn as_str(&self) -> &'static str {
        match self {
            TargetState::Ok => "ok",
            TargetState::Retired => "retired",
            TargetState::HostErrorRecent => "host_error_recent",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Attempt {
    at_ms: i64,
    latency_ms: u32,
    ok: bool,
}

#[derive(Default)]
struct Ring {
    items: Vec<Attempt>,
    next: usize,
}

impl Ring {
    fn push(&mut self, a: Attempt) {
        if self.items.len() < RING_CAPACITY {
            self.items.push(a);
        } else {
            self.items[self.next] = a;
        }
        self.next = (self.next + 1) % RING_CAPACITY;
    }
}

#[derive(Default)]
struct KeyState {
    ring: Ring,
    retired: Option<(u16, i64)>,
    last_success_ms: Option<i64>,
    last_error: Option<(i64, ErrorClass)>,
}

struct Entry {
    target: JudgeTarget,
    state: Mutex<KeyState>,
    inflight: AtomicI64,
}

/// Window counts and latency percentiles.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowStats {
    pub success: u64,
    pub failure: u64,
    /// Latency percentiles over every attempt in the window (successes and failures), ms.
    pub p50_ms: Option<u32>,
    pub p90_ms: Option<u32>,
}

/// One target in a snapshot. Never contains the key itself.
#[derive(Clone, Debug, PartialEq)]
pub struct TargetSnapshot {
    pub label: String,
    pub fingerprint: String,
    pub state: TargetState,
    pub retired_reason: Option<u16>,
    pub retired_at_ms: Option<i64>,
    pub last_success_at_ms: Option<i64>,
    pub last_error_at_ms: Option<i64>,
    pub last_error_class: Option<String>,
    pub window_15m: WindowStats,
    pub window_60m: WindowStats,
    pub inflight: i64,
}

/// Nearest-rank percentile (`ceil(p/100 · n)`-th smallest).
pub fn percentile(sorted: &[u32], p: u32) -> Option<u32> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (u64::from(p) * sorted.len() as u64).div_ceil(100).max(1) as usize;
    Some(sorted[rank.min(sorted.len()) - 1])
}

fn window(ring: &Ring, now_ms: i64, len: Duration) -> WindowStats {
    let from = now_ms - len.as_millis() as i64;
    let mut lat: Vec<u32> = Vec::new();
    let mut stats = WindowStats::default();
    for a in ring
        .items
        .iter()
        .filter(|a| a.at_ms > from && a.at_ms <= now_ms)
    {
        if a.ok {
            stats.success += 1;
        } else {
            stats.failure += 1;
        }
        lat.push(a.latency_ms);
    }
    lat.sort_unstable();
    stats.p50_ms = percentile(&lat, 50);
    stats.p90_ms = percentile(&lat, 90);
    stats
}

/// Wall clock in ms (tests inject their own times through the `_at` methods).
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Health registry of every configured judge target.
#[derive(Default)]
pub struct JudgeHealth {
    entries: Mutex<HashMap<String, Arc<Entry>>>,
    order: Mutex<Vec<String>>,
}

/// Decrements the in-flight count when an attempt ends (also on cancellation).
pub struct InflightGuard(Arc<Entry>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.inflight.fetch_sub(1, Ordering::Relaxed);
    }
}

impl JudgeHealth {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install the configured targets. Unknown targets get fresh stats; targets no longer
    /// configured are dropped (bounded memory). `api_keys_changed` mirrors Node's
    /// `applyJevPatch`: when the save touched `api_keys`/`api_key`, every target still
    /// configured is re-armed (`rearmJevKeys`).
    pub fn configure(&self, targets: &[JudgeTarget], api_keys_changed: bool) {
        let mut entries = self.entries.lock();
        let mut order = Vec::with_capacity(targets.len());
        let mut next = HashMap::with_capacity(targets.len());
        for t in targets {
            let id = t.id();
            let entry = entries.remove(&id).unwrap_or_else(|| {
                Arc::new(Entry {
                    target: t.clone(),
                    state: Mutex::new(KeyState::default()),
                    inflight: AtomicI64::new(0),
                })
            });
            if api_keys_changed {
                entry.state.lock().retired = None;
            }
            if !next.contains_key(&id) {
                order.push(id.clone());
            }
            next.insert(id, entry);
        }
        *entries = next;
        *self.order.lock() = order;
    }

    fn entry(&self, target: &JudgeTarget) -> Option<Arc<Entry>> {
        self.entries.lock().get(&target.id()).cloned()
    }

    /// Show `target` as retired (`status`, `at_ms`) after a reconfigure dropped its entry: the JEV
    /// client keeps Node's retired-id set (which survives config changes) and mirrors it here.
    pub fn mark_retired(&self, target: &JudgeTarget, status: u16, at_ms: i64) {
        if let Some(e) = self.entry(target) {
            let mut st = e.state.lock();
            if st.retired.is_none() {
                st.retired = Some((status, at_ms));
            }
        }
    }

    /// Node's target filter (jev-intercept.mjs:1469): is this target retired?
    pub fn is_retired(&self, target: &JudgeTarget) -> bool {
        self.entry(target)
            .is_some_and(|e| e.state.lock().retired.is_some())
    }

    /// Clear retirement on a single target (e.g. after a successful probe).
    pub fn clear_retired(&self, target: &JudgeTarget) -> bool {
        if let Some(e) = self.entry(target) {
            let mut st = e.state.lock();
            if st.retired.is_some() {
                st.retired = None;
                return true;
            }
        }
        false
    }

    /// Clear retirement on all targets (when `fingerprint` is empty) or those matching
    /// `fingerprint`, returning deduplicated resumed fingerprints in configuration order.
    pub fn resume_by_fingerprint(&self, fingerprint: &str) -> Vec<String> {
        let entries = self.entries.lock();
        let order = self.order.lock();
        let mut resumed = Vec::new();
        for id in order.iter() {
            let Some(e) = entries.get(id) else { continue };
            let fp = e.target.fingerprint();
            if fp.is_empty() || (!fingerprint.is_empty() && fp != fingerprint) {
                continue;
            }
            let mut st = e.state.lock();
            if st.retired.take().is_some() && !resumed.contains(&fp) {
                resumed.push(fp);
            }
        }
        resumed
    }

    /// Mark an attempt as started; hold the guard for its duration.
    pub fn begin(&self, target: &JudgeTarget) -> Option<InflightGuard> {
        let e = self.entry(target)?;
        e.inflight.fetch_add(1, Ordering::Relaxed);
        Some(InflightGuard(e))
    }

    pub fn record_success(&self, target: &JudgeTarget, latency: Duration) {
        self.record_success_at(target, latency, now_ms());
    }

    pub fn record_success_at(&self, target: &JudgeTarget, latency: Duration, at_ms: i64) {
        let Some(e) = self.entry(target) else { return };
        let mut st = e.state.lock();
        st.ring.push(Attempt {
            at_ms,
            latency_ms: latency.as_millis().min(u128::from(u32::MAX)) as u32,
            ok: true,
        });
        st.last_success_ms = Some(at_ms);
    }

    /// Record a failed attempt. `observation_only` follows Node: only authoritative-lane
    /// 401/429/529 answers on a key-bearing target retire it.
    pub fn record_failure(
        &self,
        target: &JudgeTarget,
        class: ErrorClass,
        latency: Duration,
        observation_only: bool,
    ) {
        self.record_failure_at(target, class, latency, observation_only, now_ms());
    }

    pub fn record_failure_at(
        &self,
        target: &JudgeTarget,
        class: ErrorClass,
        latency: Duration,
        observation_only: bool,
        at_ms: i64,
    ) {
        let Some(e) = self.entry(target) else { return };
        let mut st = e.state.lock();
        st.ring.push(Attempt {
            at_ms,
            latency_ms: latency.as_millis().min(u128::from(u32::MAX)) as u32,
            ok: false,
        });
        st.last_error = Some((at_ms, class));
        if let ErrorClass::Http(status) = class {
            if class.retires()
                && !target.api_key.is_empty()
                && !observation_only
                && st.retired.is_none()
            {
                st.retired = Some((status, at_ms));
            }
        }
    }

    pub fn snapshot(&self) -> Vec<TargetSnapshot> {
        self.snapshot_at(now_ms())
    }

    /// Per target in configuration order.
    pub fn snapshot_at(&self, now_ms: i64) -> Vec<TargetSnapshot> {
        let entries = self.entries.lock();
        let order = self.order.lock();
        order
            .iter()
            .filter_map(|id| entries.get(id))
            .map(|e| {
                let st = e.state.lock();
                let recent_host_error = st.last_error.is_some_and(|(at, class)| {
                    !class.retires()
                        && now_ms - at <= HOST_ERROR_RECENT.as_millis() as i64
                        && st.last_success_ms.is_none_or(|s| s < at)
                });
                let state = if st.retired.is_some() {
                    TargetState::Retired
                } else if recent_host_error {
                    TargetState::HostErrorRecent
                } else {
                    TargetState::Ok
                };
                TargetSnapshot {
                    label: e.target.label(),
                    fingerprint: e.target.fingerprint(),
                    state,
                    retired_reason: st.retired.map(|(s, _)| s),
                    retired_at_ms: st.retired.map(|(_, at)| at),
                    last_success_at_ms: st.last_success_ms,
                    last_error_at_ms: st.last_error.map(|(at, _)| at),
                    last_error_class: st.last_error.map(|(_, c)| c.as_str()),
                    window_15m: window(&st.ring, now_ms, WINDOW_SHORT),
                    window_60m: window(&st.ring, now_ms, WINDOW_LONG),
                    inflight: e.inflight.load(Ordering::Relaxed),
                }
            })
            .collect()
    }
}
