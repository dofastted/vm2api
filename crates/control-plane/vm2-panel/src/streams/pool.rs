use super::{SeatSnapshot, VisibleSlots, build_seat_frame};
use crate::sse::{TENANT_VISIBLE_VM_CACHE_TTL_MS, VisibleSetCache, scope_by_visible};
use crate::state::Clock;
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

pub const SEAT_STREAM_THROTTLE_MS: u64 = 250;
pub const SEAT_STREAM_POLL_MS: u64 = 1_000;
pub const SEAT_STREAM_PING_MS: u64 = 15_000;
pub const SUBSCRIBER_QUEUE: usize = 256;

const PING: &[u8] = b": ping\n\n";

#[async_trait]
pub trait PoolSeatSource: Send + Sync {
    fn has_live_runtime(&self) -> bool;
    async fn seat_snapshot(&self) -> SeatSnapshot;
    fn has_proxy_pool(&self) -> bool;
    fn proxy_status(&self) -> Map<String, Value>;
}

pub struct NoPoolSource;

#[async_trait]
impl PoolSeatSource for NoPoolSource {
    fn has_live_runtime(&self) -> bool {
        false
    }
    async fn seat_snapshot(&self) -> SeatSnapshot {
        SeatSnapshot::default()
    }
    fn has_proxy_pool(&self) -> bool {
        false
    }
    fn proxy_status(&self) -> Map<String, Value> {
        Map::new()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PoolHubTiming {
    pub throttle: Duration,
    pub poll: Duration,
    pub ping: Duration,
}

impl Default for PoolHubTiming {
    fn default() -> Self {
        Self {
            throttle: Duration::from_millis(SEAT_STREAM_THROTTLE_MS),
            poll: Duration::from_millis(SEAT_STREAM_POLL_MS),
            ping: Duration::from_millis(SEAT_STREAM_PING_MS),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TenantView {
    pub cache_key: String,
    pub owner: Option<String>,
}

impl TenantView {
    pub fn for_user(user_id: Option<&str>) -> Self {
        Self {
            cache_key: format!("user:{}", user_id.unwrap_or("")),
            owner: user_id.map(str::to_owned),
        }
    }
}

struct Sub {
    tx: mpsc::Sender<Bytes>,
    tenant: Option<TenantView>,
}

#[derive(Default)]
struct Inner {
    subs: BTreeMap<u64, Sub>,
    next_id: u64,
    initial: Vec<u64>,
    driver: Option<tokio::task::AbortHandle>,
}

struct Shared {
    source: Arc<dyn PoolSeatSource>,
    visible_slots: Arc<dyn VisibleSlots>,
    clock: Clock,
    timing: PoolHubTiming,
    visible: VisibleSetCache,
    inner: Mutex<Inner>,
    count: AtomicUsize,
    seat_change: AtomicBool,
    proxy_change: AtomicBool,
    wake: Notify,
}

pub struct PoolStreamHub {
    shared: Arc<Shared>,
}

impl Default for PoolStreamHub {
    fn default() -> Self {
        Self::new(
            Arc::new(NoPoolSource),
            Arc::new(super::NoVisibleSlots),
            Arc::new(crate::jscompat_local::now_ms),
            PoolHubTiming::default(),
        )
    }
}

pub struct PoolSubscription {
    id: u64,
    rx: mpsc::Receiver<Bytes>,
    shared: Arc<Shared>,
}

impl PoolSubscription {
    pub async fn recv(&mut self) -> Option<Bytes> {
        self.rx.recv().await
    }

    pub fn try_recv(&mut self) -> Option<Bytes> {
        self.rx.try_recv().ok()
    }

    pub fn into_stream(self) -> impl futures_util::Stream<Item = Bytes> + Send + 'static {
        futures_util::stream::unfold(
            self,
            |mut sub| async move { sub.recv().await.map(|c| (c, sub)) },
        )
    }
}

impl Drop for PoolSubscription {
    fn drop(&mut self) {
        self.shared.remove(self.id);
    }
}

impl PoolStreamHub {
    pub fn new(
        source: Arc<dyn PoolSeatSource>,
        visible_slots: Arc<dyn VisibleSlots>,
        clock: Clock,
        timing: PoolHubTiming,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                source,
                visible_slots,
                clock,
                timing,
                visible: VisibleSetCache::new(),
                inner: Mutex::new(Inner::default()),
                count: AtomicUsize::new(0),
                seat_change: AtomicBool::new(false),
                proxy_change: AtomicBool::new(false),
                wake: Notify::new(),
            }),
        }
    }

    pub fn subscribe(&self, tenant: Option<TenantView>) -> PoolSubscription {
        let (tx, rx) = mpsc::channel(SUBSCRIBER_QUEUE);
        let sh = &self.shared;
        let id = {
            let mut g = sh.inner.lock();
            let id = g.next_id;
            g.next_id += 1;
            g.subs.insert(id, Sub { tx, tenant });
            sh.count.store(g.subs.len(), Ordering::Release);
            if g.driver.is_none() {
                let task = tokio::spawn(drive(sh.clone()));
                g.driver = Some(task.abort_handle());
            }
            g.initial.push(id);
            id
        };
        // Send proxy frame synchronously so it arrives before the driver's initial seats snapshot.
        if sh.source.has_proxy_pool() {
            sh.send_proxies(Some(&[id]));
        }
        sh.wake.notify_one();
        PoolSubscription {
            id,
            rx,
            shared: sh.clone(),
        }
    }

    pub fn notify_seat_change(&self) {
        if self.shared.count.load(Ordering::Acquire) == 0 {
            return;
        }
        self.shared.seat_change.store(true, Ordering::Release);
        self.shared.wake.notify_one();
    }

    pub fn notify_proxy_change(&self) {
        if self.shared.count.load(Ordering::Acquire) == 0 {
            return;
        }
        self.shared.proxy_change.store(true, Ordering::Release);
        self.shared.wake.notify_one();
    }

    pub fn push_quota(&self, changes: &Map<String, Value>) {
        let sh = &self.shared;
        if changes.is_empty() || !sh.has_subs() {
            return;
        }
        let now = (sh.clock)();
        let mut frames: Vec<(u64, Bytes)> = Vec::new();
        {
            let g = sh.inner.lock();
            let admin = sse_event("quota", &Value::Object(changes.clone()));
            for (id, sub) in &g.subs {
                match &sub.tenant {
                    None => frames.push((*id, admin.clone())),
                    Some(t) => {
                        let scoped = scope_by_visible(changes, Some(&sh.visible_for(t, now)));
                        if !scoped.is_empty() {
                            frames.push((*id, sse_event("quota", &Value::Object(scoped))));
                        }
                    }
                }
            }
        }
        let targets: Vec<u64> = frames.iter().map(|(id, _)| *id).collect();
        let mut by_id: BTreeMap<u64, Bytes> = frames.into_iter().collect();
        sh.write_each_id(Some(&targets), |id, _| {
            by_id.remove(&id).unwrap_or_default()
        });
    }

    pub fn subscriber_count(&self) -> usize {
        self.shared.count.load(Ordering::Acquire)
    }

    pub fn is_active(&self) -> bool {
        self.shared.inner.lock().driver.is_some()
    }

    pub fn invalidate_visible_cache(&self) {
        self.shared.visible.clear();
    }
}

impl Shared {
    fn remove(&self, id: u64) {
        let mut g = self.inner.lock();
        if g.subs.remove(&id).is_none() {
            return;
        }
        g.initial.retain(|x| *x != id);
        self.count.store(g.subs.len(), Ordering::Release);
        if g.subs.is_empty() {
            if let Some(h) = g.driver.take() {
                h.abort();
            }
            self.seat_change.store(false, Ordering::Release);
            self.proxy_change.store(false, Ordering::Release);
            drop(g);
            self.visible.clear();
        }
    }

    fn visible_for(&self, tenant: &TenantView, now: i64) -> Arc<HashSet<String>> {
        let slots = &self.visible_slots;
        self.visible.get_or_load(
            &tenant.cache_key,
            now,
            TENANT_VISIBLE_VM_CACHE_TTL_MS,
            || slots.visible_vm_ids(tenant.owner.as_deref()),
        )
    }

    fn write_each(&self, targets: Option<&[u64]>, mut render: impl FnMut(&Sub) -> Bytes) {
        self.write_each_id(targets, |_, sub| render(sub));
    }

    fn write_each_id(&self, targets: Option<&[u64]>, mut render: impl FnMut(u64, &Sub) -> Bytes) {
        let mut dead = Vec::new();
        {
            let g = self.inner.lock();
            let mut each = |id: u64, sub: &Sub| {
                if sub.tx.try_send(render(id, sub)).is_err() {
                    dead.push(id);
                }
            };
            match targets {
                None => g.subs.iter().for_each(|(id, s)| each(*id, s)),
                Some(ids) => ids
                    .iter()
                    .filter_map(|id| g.subs.get(id).map(|s| (*id, s)))
                    .for_each(|(id, s)| each(id, s)),
            }
        }
        for id in dead {
            self.remove(id);
        }
    }

    fn deliver_seats(&self, snap: &SeatSnapshot, targets: Option<&[u64]>) {
        let now = (self.clock)();
        let mut admin: Option<Bytes> = None;
        self.write_each(targets, |sub| match &sub.tenant {
            None => admin
                .get_or_insert_with(|| sse_event("seats", &build_seat_frame(snap, None, now)))
                .clone(),
            Some(t) => {
                let visible = self.visible_for(t, now);
                sse_event("seats", &build_seat_frame(snap, Some(&visible), now))
            }
        });
    }

    fn send_proxies(&self, targets: Option<&[u64]>) {
        let now = (self.clock)();
        let raw = self.source.proxy_status();
        let mut admin: Option<Bytes> = None;
        self.write_each(targets, |sub| match &sub.tenant {
            None => admin
                .get_or_insert_with(|| sse_event("proxy", &json!({ "proxies": raw, "ts": now })))
                .clone(),
            Some(t) => {
                let visible = self.visible_for(t, now);
                let scoped = scope_by_visible(&raw, Some(&visible));
                sse_event("proxy", &json!({ "proxies": scoped, "ts": now }))
            }
        });
    }

    fn ping_all(&self) {
        self.write_each(None, |_| Bytes::from_static(PING));
    }

    fn has_subs(&self) -> bool {
        self.count.load(Ordering::Acquire) > 0
    }
}

/// Apply frame filter outside hub locks.
pub(crate) fn filter_frame(
    ext: &dyn crate::ext::PanelExtension,
    auth: &crate::auth::AuthContext,
    frame: Bytes,
) -> Option<Bytes> {
    if frame.starts_with(b":") {
        return Some(frame);
    }
    let (name, raw) = std::str::from_utf8(&frame)
        .ok()?
        .strip_prefix("event: ")?
        .split_once("\ndata: ")?;
    let mut data = serde_json::from_str(raw).ok()?;
    ext.filter_pool_event(auth, name, &mut data)
        .then(|| sse_event(name, &data))
}

fn sse_event(name: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {data}\n\n"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Timer {
    // Variant order breaks same-millisecond timer ties.
    Poll,
    Ping,
    Seat,
    Proxy,
}

enum Waiter {
    Initial(u64),
    Broadcast,
}

struct Driver {
    sh: Arc<Shared>,
    next_poll: Option<Instant>,
    next_ping: Option<Instant>,
    seat_timer: Option<Instant>,
    proxy_timer: Option<Instant>,
    inflight: Option<BoxFuture<'static, Box<SeatSnapshot>>>,
    waiters: Vec<Waiter>,
    seats_sending: bool,
    seats_pending: bool,
}

enum Wake {
    Timers,
    Signal,
    Fetched(Box<SeatSnapshot>),
}

async fn drive(sh: Arc<Shared>) {
    let start = Instant::now();
    let t = sh.timing;
    let mut d = Driver {
        next_poll: (!t.poll.is_zero()).then(|| start + t.poll),
        next_ping: (!t.ping.is_zero()).then(|| start + t.ping),
        seat_timer: None,
        proxy_timer: None,
        inflight: None,
        waiters: Vec::new(),
        seats_sending: false,
        seats_pending: false,
        sh,
    };
    loop {
        let deadline = [d.next_poll, d.next_ping, d.seat_timer, d.proxy_timer]
            .into_iter()
            .flatten()
            .min();
        let woke = {
            let inflight = &mut d.inflight;
            let sh = &d.sh;
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline.unwrap_or(start)), if deadline.is_some() => Wake::Timers,
                _ = sh.wake.notified() => Wake::Signal,
                snap = async { inflight.as_mut().expect("guarded").await }, if inflight.is_some() => Wake::Fetched(snap),
            }
        };
        match woke {
            Wake::Timers => d.run_due_timers(),
            Wake::Signal => d.absorb_signals(),
            Wake::Fetched(snap) => d.fetched(snap),
        }
    }
}

impl Driver {
    fn run_due_timers(&mut self) {
        let now = Instant::now();
        let mut due: Vec<(Instant, Timer)> = [
            (self.next_poll, Timer::Poll),
            (self.next_ping, Timer::Ping),
            (self.seat_timer, Timer::Seat),
            (self.proxy_timer, Timer::Proxy),
        ]
        .into_iter()
        .filter_map(|(at, k)| at.filter(|a| *a <= now).map(|a| (a, k)))
        .collect();
        due.sort();
        for (_, timer) in due {
            match timer {
                Timer::Poll => {
                    self.next_poll = self.next_poll.map(|a| advance(a, self.sh.timing.poll, now));
                    if self.sh.has_subs() && self.sh.source.has_live_runtime() {
                        self.broadcast_seats();
                    }
                }
                Timer::Ping => {
                    self.next_ping = self.next_ping.map(|a| advance(a, self.sh.timing.ping, now));
                    if self.sh.has_subs() {
                        self.sh.ping_all();
                    }
                }
                Timer::Seat => {
                    self.seat_timer = None;
                    self.broadcast_seats();
                }
                Timer::Proxy => {
                    self.proxy_timer = None;
                    if self.sh.has_subs() && self.sh.source.has_proxy_pool() {
                        self.sh.send_proxies(None);
                    }
                }
            }
        }
    }

    fn absorb_signals(&mut self) {
        let initial = std::mem::take(&mut self.sh.inner.lock().initial);
        for id in initial {
            self.join_fetch(Waiter::Initial(id));
        }
        let now = Instant::now();
        // Arm throttle timer once; never re-arm while pending.
        if self.sh.seat_change.swap(false, Ordering::AcqRel)
            && self.seat_timer.is_none()
            && self.sh.has_subs()
        {
            self.seat_timer = Some(now + self.sh.timing.throttle);
        }
        if self.sh.proxy_change.swap(false, Ordering::AcqRel)
            && self.proxy_timer.is_none()
            && self.sh.has_subs()
        {
            self.proxy_timer = Some(now + self.sh.timing.throttle);
        }
    }

    fn broadcast_seats(&mut self) {
        if !self.sh.has_subs() {
            return;
        }
        if self.seats_sending {
            self.seats_pending = true;
            return;
        }
        self.seats_sending = true;
        self.seats_pending = false;
        self.join_fetch(Waiter::Broadcast);
    }

    fn join_fetch(&mut self, waiter: Waiter) {
        if self.inflight.is_none() {
            let src = self.sh.source.clone();
            self.inflight = Some(Box::pin(async move { Box::new(src.seat_snapshot().await) }));
        }
        self.waiters.push(waiter);
    }

    fn fetched(&mut self, snap: Box<SeatSnapshot>) {
        // Clear `inflight` before waking waiters so re-entrant joins start a new fetch.
        self.inflight = None;
        for w in std::mem::take(&mut self.waiters) {
            match w {
                Waiter::Initial(id) => self.sh.deliver_seats(&snap, Some(&[id])),
                Waiter::Broadcast => {
                    if !self.sh.has_subs() {
                        self.seats_sending = false;
                        continue;
                    }
                    self.sh.deliver_seats(&snap, None);
                    if self.seats_pending && self.sh.has_subs() {
                        self.seats_pending = false;
                        self.join_fetch(Waiter::Broadcast);
                    } else {
                        self.seats_sending = false;
                    }
                }
            }
        }
    }
}

fn advance(mut at: Instant, period: Duration, now: Instant) -> Instant {
    while at <= now {
        at += period;
    }
    at
}

#[cfg(test)]
mod quota_frame_tests {
    use super::*;

    struct Owned;
    impl VisibleSlots for Owned {
        fn visible_vm_ids(&self, owner: Option<&str>) -> HashSet<String> {
            match owner {
                Some("u1") => HashSet::from(["vm-a".to_owned()]),
                _ => HashSet::new(),
            }
        }
    }

    fn hub() -> PoolStreamHub {
        PoolStreamHub::new(
            Arc::new(NoPoolSource),
            Arc::new(Owned),
            Arc::new(|| 1_000),
            PoolHubTiming {
                throttle: Duration::from_secs(3600),
                poll: Duration::ZERO,
                ping: Duration::ZERO,
            },
        )
    }

    fn quota_frames(sub: &mut PoolSubscription) -> Vec<Value> {
        let mut out = Vec::new();
        while let Some(chunk) = sub.try_recv() {
            let text = String::from_utf8_lossy(&chunk).into_owned();
            if let Some(data) = text.strip_prefix("event: quota\ndata: ") {
                out.push(serde_json::from_str(data.trim_end()).unwrap());
            }
        }
        out
    }

    #[tokio::test]
    async fn quota_frames_are_scoped_per_viewer() {
        let hub = hub();
        let mut admin = hub.subscribe(None);
        let mut owner = hub.subscribe(Some(TenantView::for_user(Some("u1"))));
        let mut stranger = hub.subscribe(Some(TenantView::for_user(Some("u2"))));
        let changes = json!({
            "vm-a": { "utilization_5h": 0, "utilization_7d": 0.42, "utilization_7d_oi": 0.13,
                      "reset_5h": "2027-01-01T00:00:00.000Z", "reset_7d": null, "reset_7d_oi": null },
            "vm-b": { "utilization_5h": 0.5 },
        });
        hub.push_quota(changes.as_object().unwrap());
        assert_eq!(quota_frames(&mut admin), vec![changes.clone()]);
        assert_eq!(
            quota_frames(&mut owner),
            vec![json!({ "vm-a": changes["vm-a"].clone() })]
        );
        assert!(quota_frames(&mut stranger).is_empty());
    }

    #[tokio::test]
    async fn quota_frames_skip_empty_changes_and_idle_hub() {
        let hub = hub();
        hub.push_quota(json!({ "vm-a": {} }).as_object().unwrap());
        let mut admin = hub.subscribe(None);
        hub.push_quota(&Map::new());
        assert!(quota_frames(&mut admin).is_empty());
    }
}
