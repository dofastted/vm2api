//! Per-judge-key health statistics (user-approved 12-10; DIFFERENCES.md D3). Data only: the panel
//! endpoint comes later. In memory, bounded, reset on restart.
//!
//! Targets and pauses keep Node 2.0.205's semantics (jev-intercept.mjs `pauseJevKey`,
//! `activePause`, `resumeJevKeys`, `rearmJevKeys`): a target is `url + "\0" + api_key`
//! (`jevKeyId`); an authoritative-lane 401 pauses a key-bearing target until it is resumed (panel
//! resume, a passing probe, or re-adding the target in a key edit); 429/529 put it in a
//! cooldown of 30s / 60s / 120s / 300s by strike count, after which it is tried again. A review
//! success clears a cooldown. A response that arrives late (it was in flight when the 401 came)
//! never lifts or shortens a 401 pause. Pauses survive config changes. Network/host errors never
//! pause a key.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};

/// Window lengths reported in a snapshot.
pub const WINDOW_SHORT: Duration = Duration::from_secs(15 * 60);
pub const WINDOW_LONG: Duration = Duration::from_secs(60 * 60);
/// Attempts kept per target (newest first out). Bounds memory and the percentile window.
pub const RING_CAPACITY: usize = 4096;
/// Cooldown after the n-th consecutive 429/529 strike (Node `PAUSE_BACKOFF_MS`).
pub const PAUSE_BACKOFF_MS: [i64; 4] = [30_000, 60_000, 120_000, 300_000];
const MAX_RETRY_AFTER_MS: i64 = 60 * 60 * 1000;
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

    pub fn label(&self) -> String {
        if crate::jev::config::is_safe_jev_url(&self.url) {
            return "jevtest.tersemind.cn (builtin)".to_owned();
        }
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

    /// Node pauses a key on these statuses.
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

/// One paused key (Node `pausedJevKeys` row). `until_ms: None` = until resumed (401).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Pause {
    status: u16,
    pub(super) at_ms: i64,
    until_ms: Option<i64>,
    coordination_retry_ms: Option<i64>,
    strikes: u32,
}

impl Pause {
    /// A 401 pause: only a resume, a valid probe or a key change lifts it.
    fn until_resumed(&self) -> bool {
        self.until_ms.is_none()
    }

    fn active(&self, now_ms: i64, auto_probe: bool) -> bool {
        (auto_probe && self.coordination_retry_ms.is_none())
            || self.until_ms.is_none_or(|until| now_ms < until)
    }
}

#[derive(Default)]
struct KeyState {
    ring: Ring,
    last_success_ms: Option<i64>,
    last_business_success_ms: Option<i64>,
    last_probe_success_ms: Option<i64>,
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
    /// Only timed pauses have a deadline. Round up while the target is still paused.
    pub seconds_left: Option<i64>,
    pub last_success_at_ms: Option<i64>,
    pub last_business_success_at_ms: Option<i64>,
    pub last_probe_success_at_ms: Option<i64>,
    pub next_retry_at_ms: Option<i64>,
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
    /// Paused target ids. Kept across config changes, like Node's process-wide map.
    pauses: Mutex<HashMap<String, Pause>>,
    pub(super) probe_task: Mutex<Option<tokio::task::AbortHandle>>,
    pub(super) fail_open_count: AtomicU64,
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

    /// Install the configured targets. A key edit re-arms newly added URL/key pairs, including
    /// previously removed pairs. Unchanged targets keep their pauses and backoff counts.
    pub fn configure(&self, targets: &[JudgeTarget], api_keys_changed: bool) {
        let mut entries = self.entries.lock();
        if api_keys_changed {
            let mut pauses = self.pauses.lock();
            for t in targets {
                let id = t.id();
                if !entries.contains_key(&id) {
                    pauses.remove(&id);
                }
            }
        }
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

    pub fn mark_retired(&self, target: &JudgeTarget, status: u16, at_ms: i64) {
        self.pause_for(target, status, at_ms, None);
    }

    fn worker_running(&self) -> bool {
        self.probe_task
            .lock()
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    }

    pub fn pause_for(
        &self,
        target: &JudgeTarget,
        status: u16,
        at_ms: i64,
        retry_after_ms: Option<i64>,
    ) {
        self.pause_locked(
            &mut self.pauses.lock(),
            target,
            status,
            at_ms,
            retry_after_ms,
        );
    }

    fn pause_locked(
        &self,
        pauses: &mut HashMap<String, Pause>,
        target: &JudgeTarget,
        status: u16,
        at_ms: i64,
        retry_after_ms: Option<i64>,
    ) {
        let is_safe_jev_auth =
            crate::jev::config::is_safe_jev_url(&target.url) && matches!(status, 401 | 403);
        if target.api_key.is_empty() || (!ErrorClass::Http(status).retires() && !is_safe_jev_auth) {
            return;
        }
        let permanent = status == 401 || is_safe_jev_auth;
        let id = target.id();
        let previous = pauses.get(&id);
        if !permanent && previous.is_some_and(Pause::until_resumed) {
            return;
        }
        let strikes = previous.map_or(1, |p| p.strikes.saturating_add(1));
        let until_ms = (!permanent).then(|| {
            let i = (strikes as usize - 1).min(PAUSE_BACKOFF_MS.len() - 1);
            if !self.worker_running() {
                return at_ms.saturating_add(PAUSE_BACKOFF_MS[i]);
            }
            let free = super::config::is_safe_jev_url(&target.url);
            let floor = if free { 300_000 } else { 1_000 };
            let delay = retry_after_ms
                .unwrap_or(PAUSE_BACKOFF_MS[i])
                .clamp(floor, MAX_RETRY_AFTER_MS);
            let jitter =
                (uuid::Uuid::new_v4().as_u128() % if free { 30_000 } else { 3_000 }) as i64;
            let deadline = at_ms.saturating_add(delay).saturating_add(jitter);
            previous
                .and_then(|p| p.until_ms)
                .map_or(deadline, |prev| prev.max(deadline))
        });
        pauses.insert(
            id,
            Pause {
                status,
                at_ms,
                until_ms,
                coordination_retry_ms: None,
                strikes,
            },
        );
    }

    pub fn fail_open_count(&self) -> u64 {
        self.fail_open_count.load(Ordering::Relaxed)
    }

    pub(super) fn due_probes(&self, now: i64) -> Vec<(JudgeTarget, Pause)> {
        let entries = self.entries.lock();
        let pauses = self.pauses.lock();
        entries
            .iter()
            .filter_map(|(id, e)| {
                let pause = *pauses.get(id)?;
                (pause.coordination_retry_ms.or(pause.until_ms)? <= now)
                    .then(|| (e.target.clone(), pause))
            })
            .collect()
    }

    pub(super) fn probe_current(&self, target: &JudgeTarget, expected: Pause) -> bool {
        self.worker_running()
            && self.entry(target).is_some()
            && self.pauses.lock().get(&target.id()) == Some(&expected)
    }

    pub(super) fn defer_coordination(&self, target: &JudgeTarget, expected: Pause, now_ms: i64) {
        if let Some(pause) = self.pauses.lock().get_mut(&target.id())
            && *pause == expected
            && !pause.until_resumed()
        {
            pause.coordination_retry_ms = Some(now_ms.saturating_add(5_000));
        }
    }

    pub(super) fn finish_probe(
        &self,
        target: &JudgeTarget,
        expected: Pause,
        at_ms: i64,
        success: bool,
        status: Option<u16>,
        retry_after_ms: Option<i64>,
    ) {
        let Some(e) = self.entry(target) else { return };
        let mut pauses = self.pauses.lock();
        let id = target.id();
        if !self.worker_running() || pauses.get(&id) != Some(&expected) {
            return;
        }
        if success {
            pauses.remove(&id);
            e.state.lock().last_probe_success_ms = Some(at_ms);
            return;
        }
        let reason = match status {
            Some(s @ (401 | 429 | 529)) => s,
            Some(403) if super::config::is_safe_jev_url(&target.url) => 403,
            _ => expected.status,
        };
        self.pause_locked(&mut pauses, target, reason, at_ms, retry_after_ms);
    }

    pub fn manual_probe_success(&self, target: &JudgeTarget, at_ms: i64) {
        self.clear_retired(target);
        if let Some(e) = self.entry(target) {
            e.state.lock().last_probe_success_ms = Some(at_ms);
        }
    }

    /// `isPaused(id, now)`: the target filter.
    pub fn is_retired_at(&self, target: &JudgeTarget, now_ms: i64) -> bool {
        self.active_pause(&target.id(), now_ms).is_some()
    }

    pub fn is_retired(&self, target: &JudgeTarget) -> bool {
        self.is_retired_at(target, now_ms())
    }

    /// The status of `target`'s active pause, if any.
    pub fn retired_status_at(&self, target: &JudgeTarget, now_ms: i64) -> Option<u16> {
        self.active_pause(&target.id(), now_ms).map(|p| p.status)
    }

    fn active_pause(&self, id: &str, now_ms: i64) -> Option<Pause> {
        self.pauses
            .lock()
            .get(id)
            .copied()
            .filter(|p| p.active(now_ms, self.worker_running()))
    }

    /// Clear any pause on a single target, a 401 included (a probe that got valid scores).
    pub fn clear_retired(&self, target: &JudgeTarget) -> bool {
        self.pauses.lock().remove(&target.id()).is_some()
    }

    pub fn resume_by_fingerprint_at(&self, fingerprint: &str, now_ms: i64) -> Vec<String> {
        let entries = self.entries.lock();
        let order = self.order.lock();
        let mut pauses = self.pauses.lock();
        let mut resumed = Vec::new();
        for id in order.iter() {
            let Some(e) = entries.get(id) else { continue };
            let fp = e.target.fingerprint();
            if fp.is_empty() || (!fingerprint.is_empty() && fp != fingerprint) {
                continue;
            }
            let was_paused = pauses
                .remove(id)
                .is_some_and(|p| p.active(now_ms, self.worker_running()));
            if was_paused && !resumed.contains(&fp) {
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

    /// A review success ends a 429/529 cooldown; a 401 pause stays until it is resumed.
    pub fn record_success_at(&self, target: &JudgeTarget, latency: Duration, at_ms: i64) {
        self.record_decision(target, latency, at_ms, false);
    }

    pub(super) fn record_decision(
        &self,
        target: &JudgeTarget,
        latency: Duration,
        at_ms: i64,
        observation_only: bool,
    ) {
        {
            let mut pauses = self.pauses.lock();
            let id = target.id();
            if pauses.get(&id).is_some_and(|p| {
                !p.until_resumed() && (!self.worker_running() || p.coordination_retry_ms.is_some())
            }) {
                pauses.remove(&id);
            }
        }
        let Some(e) = self.entry(target) else { return };
        let mut st = e.state.lock();
        st.ring.push(Attempt {
            at_ms,
            latency_ms: latency.as_millis().min(u128::from(u32::MAX)) as u32,
            ok: true,
        });
        st.last_success_ms = Some(at_ms);
        if !observation_only {
            st.last_business_success_ms = Some(at_ms);
        }
    }

    /// Record a failed attempt. `observation_only` follows Node: only authoritative-lane
    /// 401/429/529 answers on a key-bearing target pause it ([`Self::mark_retired`]).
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
        self.record_error(target, class, latency, observation_only, at_ms, None);
    }

    pub(super) fn record_error(
        &self,
        target: &JudgeTarget,
        class: ErrorClass,
        latency: Duration,
        observation_only: bool,
        at_ms: i64,
        retry_after_ms: Option<i64>,
    ) {
        if let ErrorClass::Http(status) = class {
            if !observation_only {
                self.pause_for(target, status, at_ms, retry_after_ms);
            }
        }
        let Some(e) = self.entry(target) else { return };
        let mut st = e.state.lock();
        st.ring.push(Attempt {
            at_ms,
            latency_ms: latency.as_millis().min(u128::from(u32::MAX)) as u32,
            ok: false,
        });
        st.last_error = Some((at_ms, class));
    }

    pub fn snapshot(&self) -> Vec<TargetSnapshot> {
        self.snapshot_at(now_ms())
    }

    /// Per target in configuration order.
    pub fn snapshot_at(&self, now_ms: i64) -> Vec<TargetSnapshot> {
        let entries = self.entries.lock();
        let order = self.order.lock();
        let pauses = self.pauses.lock();
        order
            .iter()
            .filter_map(|id| {
                entries.get(id).map(|e| {
                    (
                        e,
                        pauses
                            .get(id)
                            .filter(|p| p.active(now_ms, self.worker_running())),
                    )
                })
            })
            .map(|(e, pause)| {
                let st = e.state.lock();
                let recent_host_error = st.last_error.is_some_and(|(at, class)| {
                    !class.retires()
                        && now_ms - at <= HOST_ERROR_RECENT.as_millis() as i64
                        && st.last_success_ms.is_none_or(|s| s < at)
                });
                let state = if pause.is_some() {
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
                    retired_reason: pause.map(|p| p.status),
                    retired_at_ms: pause.map(|p| p.at_ms),
                    seconds_left: pause.and_then(|p| p.until_ms).map(|until| {
                        until.saturating_sub(now_ms).max(0).saturating_add(999) / 1000
                    }),
                    last_success_at_ms: st.last_success_ms,
                    last_probe_success_at_ms: st.last_probe_success_ms,
                    last_business_success_at_ms: st.last_business_success_ms,
                    next_retry_at_ms: pause.and_then(|p| p.until_ms),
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
