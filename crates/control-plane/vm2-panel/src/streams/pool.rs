//! `GET /api/panel/pool/stream` hub: port of `createPoolSeatStreamHub` (`pool-seat-stream.mjs:51-284`).
//!
//! One process-wide hub; a driver task runs only while at least one viewer is connected
//! (`start()` / `stop()`), exactly like Node's timers:
//!
//! * on connect: an `event: proxy` frame right away (when a proxy pool exists), then an
//!   `event: seats` frame from the shared single-flight snapshot fetch;
//! * `notify_seat_change()` / `notify_proxy_change()` (PoolScheduler / ProxyPool `change`) arm a
//!   250 ms throttle timer each;
//! * every 1 s the seats are re-broadcast while the scheduler runtime has a live snapshot source;
//! * every 15 s a hub-wide `: ping` goes to every viewer;
//! * seat broadcasts never overlap: one requested while a fetch is in flight sets `seatsPending`
//!   and runs once more after it (`broadcastSeats`).
//!
//! Admin/super viewers share one rendered payload per broadcast (`adminPayload`); tenants get a
//! frame scoped to their visible slots through the 5-second per-tenant cache.
//!
//! Within one millisecond the driver runs every due timer first and only then completes the
//! snapshot fetch, which is the order Node's goldens (mocked timers) record.

use super::{SeatSnapshot, VisibleSlots, build_seat_frame};
use crate::sse::{TENANT_VISIBLE_VM_CACHE_TTL_MS, VisibleSetCache, scope_by_visible};
use crate::state::Clock;
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

pub const SEAT_STREAM_THROTTLE_MS: u64 = 250;
pub const SEAT_STREAM_POLL_MS: u64 = 1_000;
pub const SEAT_STREAM_PING_MS: u64 = 15_000;
/// Frames buffered for one viewer before it is treated as dead and disconnected (Node buffers
/// without bound in the socket; see DIFFERENCES.md).
pub const SUBSCRIBER_QUEUE: usize = 256;

const PING: &[u8] = b": ping\n\n";

/// Data the hub reads (`ctx.poolScheduler`, the scheduler runtime and `proxyPool`).
#[async_trait]
pub trait PoolSeatSource: Send + Sync {
    /// `resolveRuntime()?.fetchLiveSnapshot` exists: enables the 1-second poll.
    fn has_live_runtime(&self) -> bool;
    /// `scheduler?.seatSnapshot?.(await rt.fetchLiveSnapshot().catch(() => null)) || {}`.
    async fn seat_snapshot(&self) -> SeatSnapshot;
    /// A proxy pool is wired (`proxyPool` not null): enables `event: proxy` frames.
    fn has_proxy_pool(&self) -> bool;
    /// `proxyPool.liveStatusByVm?.() || {}`.
    fn proxy_status(&self) -> Map<String, Value>;
}

/// No scheduler, no runtime, no proxy pool: viewers get the empty seats frame and pings.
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

/// Hub timers (`throttleMs`, `pollMs`, `pingMs`; 0 disables poll / ping like Node).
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

/// Dynamic authorization + scope decision for read-only viewers (`pool_viewer` / `gemini_viewer`).
/// - `Allow(set)`: project events to `set`.
/// - `Suspend`: policy/scope/cutoff is dirty, expired, or degraded; fail-closed by emitting NO
///   data frames until reload succeeds (without leaking stale live IDs, `P1-J`).
/// - `Revoked`: session/share link has been revoked; disconnect the SSE stream immediately.
#[derive(Clone, Debug)]
pub enum ViewerPolicyDecision {
    Allow(Arc<HashSet<String>>),
    Suspend,
    Revoked,
}

/// Dynamic authorization + scope resolver for read-only viewers (`pool_viewer` / `gemini_viewer`).
pub type ViewerPolicyResolver = Arc<dyn Fn() -> ViewerPolicyDecision + Send + Sync>;

/// A scoped SSE subscriber (`user`, `pool_viewer`, or `gemini_viewer`):
/// - `role == user`: cache key `user:<id>` and `owner` passed to [`VisibleSlots::visible_vm_ids`].
/// - `role == pool_viewer` / `gemini_viewer`: dynamic `viewer_policy` + `hide_proxies = true` so
///   initial snapshots and every subsequent `seats` / `proxy` / `quota` update re-check revocation
///   and current share scope without leaking unscoped slots or proxy infrastructure metadata.
#[derive(Clone)]
pub struct TenantView {
    pub cache_key: String,
    pub owner: Option<String>,
    pub allowlist: Option<Arc<HashSet<String>>>,
    pub viewer_policy: Option<ViewerPolicyResolver>,
    pub hide_proxies: bool,
}

impl std::fmt::Debug for TenantView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantView")
            .field("cache_key", &self.cache_key)
            .field("owner", &self.owner)
            .field("allowlist", &self.allowlist)
            .field("has_viewer_policy", &self.viewer_policy.is_some())
            .field("hide_proxies", &self.hide_proxies)
            .finish()
    }
}

impl TenantView {
    pub fn for_user(user_id: Option<&str>) -> Self {
        Self {
            cache_key: format!("user:{}", user_id.unwrap_or("")),
            owner: user_id.map(str::to_owned),
            allowlist: None,
            viewer_policy: None,
            hide_proxies: false,
        }
    }

    pub fn for_viewer(role_key: &str, allowed_vm_ids: HashSet<String>) -> Self {
        Self {
            cache_key: format!("viewer:{role_key}"),
            owner: None,
            allowlist: Some(Arc::new(allowed_vm_ids)),
            viewer_policy: None,
            hide_proxies: true,
        }
    }

    /// Construct a viewer whose authorization and visible slot scope are re-evaluated on every
    /// SSE event, tick, and explicit policy-enforcement sweep (P1-F).
    pub fn for_dynamic_viewer(role_key: &str, policy: ViewerPolicyResolver) -> Self {
        Self {
            cache_key: format!("viewer:{role_key}"),
            owner: None,
            allowlist: None,
            viewer_policy: Some(policy),
            hide_proxies: true,
        }
    }
}

#[derive(Default)]
struct SubQueueInner {
    frames: VecDeque<(u64, Bytes)>,
    min_gen: u64,
    closed: bool,
}

/// Bounded per-subscriber SSE frame queue that supports immediate discard of queued frames on
/// policy narrowing or revocation (`P1-6`) AND generation-stamped enqueue/dequeue rejection
/// (`P1-E`), preventing stale wider-scope frames from draining or being enqueued after a policy
/// change or `revoke-all`.
struct SubQueue {
    inner: Mutex<SubQueueInner>,
    notify: Notify,
}

impl SubQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(SubQueueInner::default()),
            notify: Notify::new(),
        })
    }

    fn try_send(&self, frame_gen: u64, frame: Bytes) -> bool {
        let mut g = self.inner.lock();
        if g.closed {
            return false;
        }
        // P1-E: Reject stale frames stamped with a generation older than the last policy flush.
        if frame_gen < g.min_gen {
            return true;
        }
        if g.frames.len() >= SUBSCRIBER_QUEUE {
            return false;
        }
        g.frames.push_back((frame_gen, frame));
        drop(g);
        self.notify.notify_one();
        true
    }

    fn clear_pending(&self, new_min_gen: u64) {
        let mut g = self.inner.lock();
        g.min_gen = g.min_gen.max(new_min_gen);
        g.frames.clear();
    }

    fn close_and_clear(&self) {
        let mut g = self.inner.lock();
        g.closed = true;
        g.min_gen = u64::MAX;
        g.frames.clear();
        drop(g);
        self.notify.notify_waiters();
    }

    fn try_recv(&self) -> Option<Bytes> {
        let mut g = self.inner.lock();
        if g.closed {
            return None;
        }
        while let Some((frame_gen, frame)) = g.frames.pop_front() {
            if frame_gen >= g.min_gen {
                return Some(frame);
            }
        }
        None
    }

    async fn recv(&self) -> Option<Bytes> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut g = self.inner.lock();
                if g.closed {
                    return None;
                }
                while let Some((frame_gen, frame)) = g.frames.pop_front() {
                    if frame_gen >= g.min_gen {
                        return Some(frame);
                    }
                }
            }
            notified.await;
        }
    }
}

struct Sub {
    queue: Arc<SubQueue>,
    tenant: Option<TenantView>,
}

#[derive(Default)]
struct Inner {
    subs: BTreeMap<u64, Sub>,
    next_id: u64,
    /// Subscribers waiting for their initial seats frame (picked up by the driver).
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
    /// Monotonic viewer-policy generation (`P1-E`), bumped under `inner.lock()` on every
    /// `enforce_viewer_policies()`. Frames stamped with an older generation are dropped at both
    /// enqueue and dequeue.
    policy_gen: AtomicU64,
    seat_change: AtomicBool,
    proxy_change: AtomicBool,
    wake: Notify,
}

/// The process-wide pool stream hub.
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

/// One connected viewer: frames arrive on [`PoolSubscription::recv`]; dropping it unsubscribes
/// (`sub.close()` on `req`/`res` close).
pub struct PoolSubscription {
    id: u64,
    queue: Arc<SubQueue>,
    shared: Arc<Shared>,
}

impl PoolSubscription {
    /// Next chunk (`None` once the hub dropped this viewer).
    pub async fn recv(&mut self) -> Option<Bytes> {
        self.queue.recv().await
    }

    pub fn try_recv(&mut self) -> Option<Bytes> {
        self.queue.try_recv()
    }

    /// As a chunk stream (the subscription stays registered until the stream is dropped).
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
                policy_gen: AtomicU64::new(1),
                seat_change: AtomicBool::new(false),
                proxy_change: AtomicBool::new(false),
                wake: Notify::new(),
            }),
        }
    }

    /// `subscribe({ visibleVmIds, visibleVmIdsCacheKey, ... })`: `None` = admin/super (every slot).
    /// Must be called inside a tokio runtime (the first viewer starts the driver task).
    pub fn subscribe(&self, tenant: Option<TenantView>) -> PoolSubscription {
        let queue = SubQueue::new();
        let sh = &self.shared;
        let id = {
            let mut g = sh.inner.lock();
            let id = g.next_id;
            g.next_id += 1;
            g.subs.insert(
                id,
                Sub {
                    queue: Arc::clone(&queue),
                    tenant,
                },
            );
            sh.count.store(g.subs.len(), Ordering::Release);
            if g.driver.is_none() {
                let task = tokio::spawn(drive(sh.clone()));
                g.driver = Some(task.abort_handle());
            }
            // Initial snapshot via the single flight (delivered by the driver)...
            g.initial.push(id);
            id
        };
        // ...while the proxy frame is written synchronously, so it comes first.
        if sh.source.has_proxy_pool() {
            sh.send_proxies(Some(&[id]));
        }
        sh.wake.notify_one();
        PoolSubscription {
            id,
            queue,
            shared: sh.clone(),
        }
    }

    /// PoolScheduler `change` (acquire/release paths: only arms a timer).
    pub fn notify_seat_change(&self) {
        if self.shared.count.load(Ordering::Acquire) == 0 {
            return;
        }
        self.shared.seat_change.store(true, Ordering::Release);
        self.shared.wake.notify_one();
    }

    /// ProxyPool `change`.
    pub fn notify_proxy_change(&self) {
        if self.shared.count.load(Ordering::Acquire) == 0 {
            return;
        }
        self.shared.proxy_change.store(true, Ordering::Release);
        self.shared.wake.notify_one();
    }

    /// `quotaFeed` listener (`pool-seat-stream.mjs:281`): write one coalesced `event: quota`
    /// frame (`{ <vm_id>: { utilization_5h, reset_5h, ... } }`) to every viewer, scoped to the
    /// slots each tenant can see.
    ///
    /// P1-E: Holds `sh.inner.lock()` atomically across policy evaluation, frame projection, AND
    /// generation-stamped queue enqueue (`try_send` is non-blocking), eliminating the lock-release
    /// race window against `enforce_viewer_policies()` narrowing/flush!
    pub fn push_quota(&self, changes: &Map<String, Value>) {
        let sh = &self.shared;
        if changes.is_empty() || !sh.has_subs() {
            return;
        }
        let now = (sh.clock)();
        let mut dead: Vec<u64> = Vec::new();
        {
            let g = sh.inner.lock();
            let pgen = sh.policy_gen.load(Ordering::Acquire);
            let admin = sse_event("quota", &Value::Object(changes.clone()));
            for (id, sub) in &g.subs {
                match &sub.tenant {
                    None => {
                        if !sub.queue.try_send(pgen, admin.clone()) {
                            dead.push(*id);
                        }
                    }
                    Some(t) => match sh.visible_for(t, now) {
                        ViewerPolicyDecision::Revoked => {
                            sub.queue.close_and_clear();
                            dead.push(*id);
                        }
                        ViewerPolicyDecision::Suspend => {
                            // Fail-closed: do not emit quota frames while policy is dirty/reloading.
                        }
                        ViewerPolicyDecision::Allow(visible) => {
                            let scoped = scope_by_visible(changes, Some(&visible));
                            if !scoped.is_empty()
                                && !sub
                                    .queue
                                    .try_send(pgen, sse_event("quota", &Value::Object(scoped)))
                            {
                                dead.push(*id);
                            }
                        }
                    },
                }
            }
        }
        for id in dead {
            sh.remove(id);
        }
    }

    /// Re-evaluate every active viewer's dynamic authorization policy:
    /// - Bumps `policy_gen` under `sh.inner.lock()` so no frame projected at an older generation
    ///   can ever be enqueued or dequeued after this flush (`P1-E`).
    /// - Revoked subscribers (`Revoked`) have their unread frame queue cleared and are
    ///   immediately disconnected (`P1-6`).
    /// - Surviving or suspended dynamic viewers (`Allow` / `Suspend`) ALSO have previously queued
    ///   unread frames discarded so frames buffered under an earlier wider scope can never drain
    ///   after scope narrowing or invalidation (`P1-6` / `P1-J`).
    pub fn enforce_viewer_policies(&self) -> usize {
        let sh = &self.shared;
        let mut revoked: Vec<u64> = Vec::new();
        {
            let g = sh.inner.lock();
            let new_gen = sh.policy_gen.fetch_add(1, Ordering::AcqRel) + 1;
            for (id, sub) in &g.subs {
                let Some(policy) = sub.tenant.as_ref().and_then(|t| t.viewer_policy.as_ref())
                else {
                    continue;
                };
                match policy() {
                    ViewerPolicyDecision::Revoked => {
                        sub.queue.close_and_clear();
                        revoked.push(*id);
                    }
                    ViewerPolicyDecision::Suspend | ViewerPolicyDecision::Allow(_) => {
                        sub.queue.clear_pending(new_gen);
                    }
                }
            }
        }
        let n = revoked.len();
        for id in revoked {
            sh.remove(id);
        }
        n
    }

    pub fn subscriber_count(&self) -> usize {
        self.shared.count.load(Ordering::Acquire)
    }

    /// Driver running (`isActive()`).
    pub fn is_active(&self) -> bool {
        self.shared.inner.lock().driver.is_some()
    }

    /// `invalidateVisibleVmCache()`.
    pub fn invalidate_visible_cache(&self) {
        self.shared.visible.clear();
    }
}

impl Shared {
    fn remove(&self, id: u64) {
        let mut g = self.inner.lock();
        let Some(sub) = g.subs.remove(&id) else {
            return;
        };
        sub.queue.close_and_clear();
        g.initial.retain(|x| *x != id);
        self.count.store(g.subs.len(), Ordering::Release);
        if g.subs.is_empty() {
            // `stop()`: timers, listeners and the visible-set cache go with the last viewer.
            if let Some(h) = g.driver.take() {
                h.abort();
            }
            self.seat_change.store(false, Ordering::Release);
            self.proxy_change.store(false, Ordering::Release);
            drop(g);
            self.visible.clear();
        }
    }

    /// `resolveSubscriberVisible(sub, now)`.
    fn visible_for(&self, tenant: &TenantView, now: i64) -> ViewerPolicyDecision {
        if let Some(ref policy) = tenant.viewer_policy {
            return policy();
        }
        if let Some(ref set) = tenant.allowlist {
            return ViewerPolicyDecision::Allow(Arc::clone(set));
        }
        let slots = &self.visible_slots;
        ViewerPolicyDecision::Allow(self.visible.get_or_load(
            &tenant.cache_key,
            now,
            TENANT_VISIBLE_VM_CACHE_TTL_MS,
            || slots.visible_vm_ids(tenant.owner.as_deref()),
        ))
    }

    /// Write to the given viewers (`None` = all) while holding `self.inner.lock()` across
    /// policy evaluation, projection, and generation-stamped enqueue (`P1-E`).
    fn write_each_action(
        &self,
        targets: Option<&[u64]>,
        mut render: impl FnMut(&Sub) -> FrameAction,
    ) {
        let mut dead = Vec::new();
        {
            let g = self.inner.lock();
            let pgen = self.policy_gen.load(Ordering::Acquire);
            let mut each = |id: u64, sub: &Sub| match render(sub) {
                FrameAction::Disconnect => {
                    sub.queue.close_and_clear();
                    dead.push(id);
                }
                FrameAction::Skip => {}
                FrameAction::Send(frame) => {
                    if !sub.queue.try_send(pgen, frame) {
                        dead.push(id);
                    }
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

    /// `deliverSeatsToTargets(snap, targets)`.
    fn deliver_seats(&self, snap: &SeatSnapshot, targets: Option<&[u64]>) {
        let now = (self.clock)();
        let mut admin: Option<Bytes> = None;
        self.write_each_action(targets, |sub| match &sub.tenant {
            None => FrameAction::Send(
                admin
                    .get_or_insert_with(|| sse_event("seats", &build_seat_frame(snap, None, now)))
                    .clone(),
            ),
            Some(t) => match self.visible_for(t, now) {
                ViewerPolicyDecision::Revoked => FrameAction::Disconnect,
                ViewerPolicyDecision::Suspend => FrameAction::Skip,
                ViewerPolicyDecision::Allow(visible) => FrameAction::Send(sse_event(
                    "seats",
                    &build_seat_frame(snap, Some(&visible), now),
                )),
            },
        });
    }

    /// `sendProxiesToTargets(targets)`.
    fn send_proxies(&self, targets: Option<&[u64]>) {
        let now = (self.clock)();
        let raw = self.source.proxy_status();
        let mut admin: Option<Bytes> = None;
        self.write_each_action(targets, |sub| match &sub.tenant {
            None => FrameAction::Send(
                admin
                    .get_or_insert_with(|| {
                        sse_event("proxy", &json!({ "proxies": raw, "ts": now }))
                    })
                    .clone(),
            ),
            Some(t) if t.hide_proxies => match self.visible_for(t, now) {
                ViewerPolicyDecision::Revoked => FrameAction::Disconnect,
                ViewerPolicyDecision::Suspend => FrameAction::Skip,
                ViewerPolicyDecision::Allow(_) => {
                    FrameAction::Send(sse_event("proxy", &json!({ "proxies": {}, "ts": now })))
                }
            },
            Some(t) => match self.visible_for(t, now) {
                ViewerPolicyDecision::Revoked => FrameAction::Disconnect,
                ViewerPolicyDecision::Suspend => FrameAction::Skip,
                ViewerPolicyDecision::Allow(visible) => {
                    let scoped = scope_by_visible(&raw, Some(&visible));
                    FrameAction::Send(sse_event("proxy", &json!({ "proxies": scoped, "ts": now })))
                }
            },
        });
    }

    fn ping_all(&self) {
        let now = (self.clock)();
        self.write_each_action(None, |sub| {
            if let Some(ref t) = sub.tenant
                && t.viewer_policy.is_some()
                && matches!(self.visible_for(t, now), ViewerPolicyDecision::Revoked)
            {
                return FrameAction::Disconnect;
            }
            FrameAction::Send(Bytes::from_static(PING))
        });
    }

    fn has_subs(&self) -> bool {
        self.count.load(Ordering::Acquire) > 0
    }
}

enum FrameAction {
    Send(Bytes),
    Skip,
    Disconnect,
}

fn sse_event(name: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {data}\n\n"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Timer {
    // Creation order of Node's timers decides ties inside one millisecond.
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
        // `onSeatChange` / `onProxyChange`: arm once, never re-arm while pending.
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

    /// `broadcastSeats()`.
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

    /// `fetchSeatSnapshotSingleflight()`.
    fn join_fetch(&mut self, waiter: Waiter) {
        if self.inflight.is_none() {
            let src = self.sh.source.clone();
            self.inflight = Some(Box::pin(async move { Box::new(src.seat_snapshot().await) }));
        }
        self.waiters.push(waiter);
    }

    fn fetched(&mut self, snap: Box<SeatSnapshot>) {
        // `.finally(() => inflightSeatFetch = null)` runs before the waiters' continuations.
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

/// Next interval deadline after `now` (a stalled runtime skips missed ticks).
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

    /// #4016: passive window updates reach the panel as `event: quota` frames; admins see every
    /// slot, a tenant only its own, and a tenant without any changed slot gets no frame.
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

    /// P1-E: Projecting under generation N while policy narrows & flushes to generation N+1
    /// MUST reject/drop any stale generation-N frame at BOTH enqueue and dequeue, and atomic
    /// `push_quota` racing with `enforce_viewer_policies` MUST NEVER leak removed slots!
    #[tokio::test]
    async fn p1_e_push_quota_atomic_projection_and_stale_generation_drop() {
        let hub = hub();
        let scope = Arc::new(Mutex::new(HashSet::from([
            "vm-a".to_string(),
            "vm-b".to_string(),
        ])));
        let scope_ref = Arc::clone(&scope);
        let mut sub = hub.subscribe(Some(TenantView::for_dynamic_viewer(
            "pool_viewer",
            Arc::new(move || ViewerPolicyDecision::Allow(Arc::new(scope_ref.lock().clone()))),
        )));

        // Capture generation N before narrowing, project a wide frame containing `vm-b`.
        let gen_n = hub.shared.policy_gen.load(Ordering::Acquire);
        let stale_wide_frame = sse_event(
            "quota",
            &json!({ "vm-a": { "utilization_5h": 0.1 }, "vm-b": { "utilization_5h": 0.9 } }),
        );

        // Policy narrows to only `vm-a` and flushes to generation N+1!
        scope.lock().remove("vm-b");
        hub.enforce_viewer_policies();
        let gen_n1 = hub.shared.policy_gen.load(Ordering::Acquire);
        assert!(gen_n1 > gen_n);

        // Attempt to enqueue the stale gen-N frame into the subscriber queue -> MUST be dropped!
        assert!(sub.queue.try_send(gen_n, stale_wide_frame.clone()));
        assert!(
            quota_frames(&mut sub).is_empty(),
            "stale gen-N frame must be rejected at enqueue after policy flush to gen N+1"
        );

        // Even if a gen-N frame were somehow present in the deque, dequeue MUST also drop it!
        {
            let mut g = sub.queue.inner.lock();
            g.frames.push_back((gen_n, stale_wide_frame));
        }
        assert!(
            quota_frames(&mut sub).is_empty(),
            "stale gen-N frame must also be dropped at dequeue"
        );

        // Fresh `push_quota` at generation N+1 delivers ONLY `vm-a` (never `vm-b`)!
        let changes = json!({
            "vm-a": { "utilization_5h": 0.2 },
            "vm-b": { "utilization_5h": 0.8 },
        });
        hub.push_quota(changes.as_object().unwrap());
        let got = quota_frames(&mut sub);
        assert_eq!(got.len(), 1);
        assert!(got[0].get("vm-a").is_some());
        assert!(got[0].get("vm-b").is_none());

        // Suspended viewer receives ZERO quota frames while suspended (P1-J)!
        let suspended = Arc::new(AtomicBool::new(true));
        let susp_ref = Arc::clone(&suspended);
        let mut susp_sub = hub.subscribe(Some(TenantView::for_dynamic_viewer(
            "pool_viewer_susp",
            Arc::new(move || {
                if susp_ref.load(Ordering::Acquire) {
                    ViewerPolicyDecision::Suspend
                } else {
                    ViewerPolicyDecision::Allow(Arc::new(HashSet::from(["vm-a".to_string()])))
                }
            }),
        )));
        hub.push_quota(changes.as_object().unwrap());
        assert!(
            quota_frames(&mut susp_sub).is_empty(),
            "suspended viewer must receive zero quota frames while policy is dirty/reloading"
        );
        // Once reload completes (unsuspended), fresh frames flow normally!
        suspended.store(false, Ordering::Release);
        hub.push_quota(changes.as_object().unwrap());
        assert_eq!(quota_frames(&mut susp_sub).len(), 1);
    }
}
