//! Per-pool atomic pre-admission queue (`PoolAdmissionQueue`) with O(1) direct handoff,
//! `Continuing > Normal` priority FIFO, atomic `queue_max` fast-reject, and RAII cancel/relay.
//!
//! Replaces the global `slot_notify.notify_waiters()` broadcast (O(W*N) thundering herd) with:
//! - Cache-line padded `AtomicU32 depth` & `AtomicU32 waiters_count` (~1ns skip when empty).
//! - Lock-free `queue_max` CAS guard (fast 429 `PoolQueueFull` with zero lock or allocation).
//! - Direct `oneshot::Sender<ReservedSlot>` handoff: each freed slot wakes AT MOST ONE
//!   compatible waiting ticket (after live gate re-check!).
//! - Lock hierarchy: `PoolAdmissionQueue::inner` and `NodeRuntimeState::inner` are NEVER nested.

use compact_str::CompactString;
use dashmap::DashMap;
use parking_lot::Mutex;
use scheduler_proto::{
    AcquireRequest, BackendNodeConfig, LeaseId, MemberRole, NodeKey, NodeType, PoolConfig, PoolId,
    PoolMemberConfig, Provider, ScopedSessionKey,
};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use tokio::sync::{Notify, oneshot};

/// Normal tickets waiting >= 5,000ms outrank newer Continuing tickets to prevent starvation.
pub const NORMAL_TICKET_AGING_PROMOTION_MS: u64 = 5_000;
const MAX_COOLDOWN_WAKEUP_HEAP_LEN: usize = 8_192;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum TicketPriority {
    /// Continuing session (own/parent stick, `continuing_node_keys`, or single-node sticky wait).
    Continuing = 0,
    /// Fresh / normal request.
    Normal = 1,
}

/// Pre-lease node slot already atomically reserved on `node_key` by a direct handoff.
/// Owned inside the `oneshot` channel until the waiter claims it into `ActiveLease`
/// (or rolled back & relayed by `AdmissionTicketGuard::drop` if the waiter cancelled).
#[derive(Clone, Debug)]
pub struct ReservedSlot {
    pub(crate) publication: crate::lease::SessionPublication,
    pub lease_id: LeaseId,
    pub node_key: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    pub provider: Provider,
    pub effective_weight_tier: u16,
    pub sub_weight: u32,
    pub member_role: MemberRole,
    pub is_ephemeral_probe: bool,
    pub is_probe_one: bool,
    pub stood_in: bool,
    pub preserve_machine_home: bool,
    pub session_key: ScopedSessionKey,
    pub parent_session_key: Option<ScopedSessionKey>,
    pub(crate) ancestors: Option<Arc<crate::lease::SessionAncestor>>,
    pub daily_account_key: Option<CompactString>,
    pub daily_image_account_key: Option<CompactString>,
    /// Shared upstream account key reserved in `AccountConcurrency` for this slot.
    pub account_key: Option<CompactString>,
    pub reserved_at_ms: u64,
}

pub struct AdmissionTicket {
    pub ticket_id: u64,
    pub priority: TicketPriority,
    pub enqueued_at_ms: u64,
    /// Shared atomic claim guard when one request waits jointly across primary + fallback pools.
    pub claimed: Option<Arc<AtomicBool>>,
    pub req: Arc<AcquireRequest>,
    /// Attribution at enqueue. Handoff revalidates the declared parent in `req`.
    pub queued_root: Option<ScopedSessionKey>,
    pub session_key: ScopedSessionKey,
    pub continuing_node: Option<NodeKey>,
    pub own_continuing_node: Option<NodeKey>,
    /// `stood_in` flag of the session's own live L1 stick (`own_continuing_node`), preserved when
    /// a queued ticket wakes on its own pinned home node instead of inheriting `preserve_machine_home`.
    pub own_stick_stood_in: bool,
    /// When set (`wait_single_node`), only accepts a handoff from this exact node.
    pub only_node: Option<NodeKey>,
    pub machine_home_key: Option<NodeKey>,
    pub preserve_machine_home: bool,
    pub tx: oneshot::Sender<ReservedSlot>,
}

impl AdmissionTicket {
    #[inline]
    pub fn is_claimed(&self) -> bool {
        self.claimed
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Acquire))
    }

    /// Whether `node` may take this ticket once it has room.
    pub fn accepts(
        &self,
        snap: &crate::snapshot::IndexedSnapshot,
        pool: &PoolConfig,
        member: &PoolMemberConfig,
        node: &BackendNodeConfig,
    ) -> bool {
        self.only_node
            .as_ref()
            .is_none_or(|only| *only == node.node_key)
            && snap
                .excluded_from_virtual_by_exclusive_pool(&pool.id, &node.node_key, &self.req)
                .is_none()
            && crate::admission::request_matches_static_node(pool, member, node, &self.req)
    }

    #[inline]
    pub fn try_claim(&self) -> bool {
        match self.claimed.as_ref() {
            Some(c) => c
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            None => true,
        }
    }
}

#[derive(Default)]
pub struct QueueInner {
    pub continuing: VecDeque<AdmissionTicket>,
    pub normal: VecDeque<AdmissionTicket>,
}

impl QueueInner {
    pub fn total_len(&self) -> usize {
        self.continuing.len() + self.normal.len()
    }

    pub fn push_back(&mut self, ticket: AdmissionTicket) {
        match ticket.priority {
            TicketPriority::Continuing => self.continuing.push_back(ticket),
            TicketPriority::Normal => self.normal.push_back(ticket),
        }
    }

    pub fn push_front(&mut self, ticket: AdmissionTicket) {
        match ticket.priority {
            TicketPriority::Continuing => self.continuing.push_front(ticket),
            TicketPriority::Normal => self.normal.push_front(ticket),
        }
    }

    pub fn remove_by_id(&mut self, ticket_id: u64) -> bool {
        if let Some(pos) = self
            .continuing
            .iter()
            .position(|t| t.ticket_id == ticket_id)
        {
            self.continuing.remove(pos);
            return true;
        }
        if let Some(pos) = self.normal.iter().position(|t| t.ticket_id == ticket_id) {
            self.normal.remove(pos);
            return true;
        }
        false
    }

    /// Pop the highest-priority oldest non-closed, unclaimed ticket matching `predicate`
    /// (`Continuing` before `Normal`, except `Normal` tickets aged >= 5s beat newer `Continuing` tickets).
    pub fn pop_next_matching<F>(&mut self, now_ms: u64, mut predicate: F) -> Option<AdmissionTicket>
    where
        F: FnMut(&AdmissionTicket) -> bool,
    {
        fn find_first<F: FnMut(&AdmissionTicket) -> bool>(
            deque: &mut VecDeque<AdmissionTicket>,
            pred: &mut F,
        ) -> Option<usize> {
            let mut idx = 0;
            while idx < deque.len() {
                if deque[idx].tx.is_closed() || deque[idx].is_claimed() {
                    deque.remove(idx);
                    continue;
                }
                if pred(&deque[idx]) {
                    return Some(idx);
                }
                idx += 1;
            }
            None
        }

        let cont_idx = find_first(&mut self.continuing, &mut predicate);
        let norm_idx = find_first(&mut self.normal, &mut predicate);

        match (cont_idx, norm_idx) {
            (Some(ci), Some(ni)) => {
                let norm_enq = self.normal[ni].enqueued_at_ms;
                let cont_enq = self.continuing[ci].enqueued_at_ms;
                let norm_aged = now_ms.saturating_sub(norm_enq) >= NORMAL_TICKET_AGING_PROMOTION_MS;
                if norm_aged && norm_enq < cont_enq {
                    self.normal.remove(ni)
                } else {
                    self.continuing.remove(ci)
                }
            }
            (Some(ci), None) => self.continuing.remove(ci),
            (None, Some(ni)) => self.normal.remove(ni),
            (None, None) => None,
        }
    }
}

/// Cache-line padded per-pool atomic admission queue.
#[repr(align(64))]
pub struct PoolAdmissionQueue {
    /// Current queued requests counted against `pool.queue_max` (excludes `only_node` sticky waits
    /// unless configured as full-pool queue).
    pub depth: AtomicU32,
    /// Slot-switch tickets waiting in the StickyWait-style switch lane, counted against
    /// `pool.sticky_max_waiting` (R5). Overflowing tickets count in `depth` instead.
    pub switch_depth: AtomicU32,
    /// Total active waiters (including `only_node` waiters) for ~1ns empty fast-path check.
    pub waiters_count: AtomicU32,
    pub inner: Mutex<QueueInner>,
}

impl Default for PoolAdmissionQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl PoolAdmissionQueue {
    pub fn new() -> Self {
        Self {
            depth: AtomicU32::new(0),
            switch_depth: AtomicU32::new(0),
            waiters_count: AtomicU32::new(0),
            inner: Mutex::new(QueueInner::default()),
        }
    }

    #[inline]
    pub fn has_waiters(&self) -> bool {
        self.waiters_count.load(Ordering::Acquire) > 0
    }

    #[inline]
    pub fn queue_depth(&self) -> u32 {
        self.depth.load(Ordering::Acquire)
    }

    /// Lock-free CAS increment against `queue_max`.
    pub fn try_acquire_depth_slot(&self, queue_max: u32) -> bool {
        try_acquire_counter(&self.depth, queue_max)
    }

    pub fn release_depth_slot(&self) {
        self.depth.fetch_sub(1, Ordering::AcqRel);
    }

    #[inline]
    pub fn switch_queue_depth(&self) -> u32 {
        self.switch_depth.load(Ordering::Acquire)
    }

    /// Lock-free CAS increment of the slot-switch lane against `sticky_max_waiting`.
    pub fn try_acquire_switch_depth_slot(&self, sticky_max_waiting: u32) -> bool {
        try_acquire_counter(&self.switch_depth, sticky_max_waiting)
    }

    pub fn release_switch_depth_slot(&self) {
        self.switch_depth.fetch_sub(1, Ordering::AcqRel);
    }

    fn release_counter(&self, counter: DepthCounter) {
        match counter {
            DepthCounter::None => {}
            DepthCounter::Queue => self.release_depth_slot(),
            DepthCounter::SwitchLane => self.release_switch_depth_slot(),
        }
    }
}

fn try_acquire_counter(counter: &AtomicU32, max: u32) -> bool {
    if max == 0 {
        return false;
    }
    loop {
        let cur = counter.load(Ordering::Acquire);
        if cur >= max {
            return false;
        }
        if counter
            .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
    }
}

/// Which depth counter an `AdmissionTicketGuard` holds (released on drop).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DepthCounter {
    /// Not counted (`only_node` sticky single-node waits).
    None,
    /// Counted against `pool.queue_max`.
    Queue,
    /// Counted against `pool.sticky_max_waiting` (slot-switch lane, R5).
    SwitchLane,
}

/// Registry of per-pool `PoolAdmissionQueue` instances.
#[derive(Default)]
pub struct PoolQueueTable {
    queues: DashMap<PoolId, Arc<PoolAdmissionQueue>>,
    next_ticket_id: AtomicU64,
}

impl PoolQueueTable {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn alloc_ticket_id(&self) -> u64 {
        self.next_ticket_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn get(&self, pool_id: &str) -> Option<Arc<PoolAdmissionQueue>> {
        self.queues.get(pool_id).map(|e| Arc::clone(&e))
    }

    pub fn get_or_create(&self, pool_id: &PoolId) -> Arc<PoolAdmissionQueue> {
        if let Some(existing) = self.queues.get(pool_id) {
            return Arc::clone(&existing);
        }
        self.queues
            .entry(pool_id.clone())
            .or_insert_with(|| Arc::new(PoolAdmissionQueue::new()))
            .clone()
    }

    pub fn pool_switch_depth(&self, pool_id: &str) -> u32 {
        self.queues
            .get(pool_id)
            .map(|q| q.switch_queue_depth())
            .unwrap_or(0)
    }

    pub fn pool_depth(&self, pool_id: &str) -> u32 {
        self.queues
            .get(pool_id)
            .map(|q| q.queue_depth())
            .unwrap_or(0)
    }

    pub fn global_depth(&self) -> u32 {
        self.queues.iter().map(|e| e.value().queue_depth()).sum()
    }

    pub fn waiting_pool_ids(&self) -> Vec<PoolId> {
        self.queues
            .iter()
            .filter(|e| e.value().has_waiters())
            .map(|e| e.key().clone())
            .collect()
    }
}

/// RAII cancellation guard for a queued admission ticket.
///
/// Guarantees zero ghost leases and zero lost wakeups on timeout or HTTP client abort:
/// 1. Closes `rx` BEFORE locking `queue.inner` so any concurrent handoff observes send failure.
/// 2. Removes ticket from `queue.inner` if still queued.
/// 3. If a `ReservedSlot` was already sent before `rx.close()`, invokes `on_unclaimed(slot)`
///    to atomically release the slot AND immediately relay it to the next compatible FIFO waiter!
pub struct AdmissionTicketGuard<F: FnOnce(ReservedSlot)> {
    queue: Arc<PoolAdmissionQueue>,
    ticket_id: u64,
    counted_in: DepthCounter,
    pub rx: oneshot::Receiver<ReservedSlot>,
    completed: bool,
    on_unclaimed: Option<F>,
}

impl<F: FnOnce(ReservedSlot)> AdmissionTicketGuard<F> {
    pub fn new(
        queue: Arc<PoolAdmissionQueue>,
        ticket_id: u64,
        counted_in: DepthCounter,
        rx: oneshot::Receiver<ReservedSlot>,
        on_unclaimed: F,
    ) -> Self {
        Self {
            queue,
            ticket_id,
            counted_in,
            rx,
            completed: false,
            on_unclaimed: Some(on_unclaimed),
        }
    }

    #[inline]
    pub fn mark_completed(&mut self) {
        self.completed = true;
    }
}

impl<F: FnOnce(ReservedSlot)> Drop for AdmissionTicketGuard<F> {
    fn drop(&mut self) {
        self.queue.release_counter(self.counted_in);
        self.queue.waiters_count.fetch_sub(1, Ordering::AcqRel);

        if self.completed {
            return;
        }

        // 1. Close `rx` FIRST so any concurrent releaser sees send failure instead of racing.
        self.rx.close();

        // 2. Remove from queue if still waiting.
        let removed = {
            let mut inner = self.queue.inner.lock();
            inner.remove_by_id(self.ticket_id)
        };

        // 3. Race fallback: if a releaser already popped us and sent a ReservedSlot before `close()`,
        //    release & relay it immediately outside the queue lock!
        if !removed {
            if let Ok(slot) = self.rx.try_recv() {
                if let Some(cb) = self.on_unclaimed.take() {
                    cb(slot);
                }
            }
        }
    }
}

/// Min-heap of upcoming `(until_ms, NodeKey)` cooldown / quota-reset expiry timestamps
/// for `<10ms` event-driven `PoolAdmissionQueue` recovery wakeups (zero 1s polling lag).
#[derive(Default)]
pub struct CooldownWakeupHeap {
    heap: Mutex<BinaryHeap<Reverse<(u64, NodeKey)>>>,
    pub notify: Notify,
}

impl CooldownWakeupHeap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn schedule(&self, until_ms: u64, node_key: NodeKey) {
        if until_ms == 0 || node_key.is_empty() {
            return;
        }
        let notify_earner = {
            let mut heap = self.heap.lock();
            if heap.len() >= MAX_COOLDOWN_WAKEUP_HEAP_LEN {
                return;
            }
            let prev_min = heap.peek().map(|Reverse((ts, _))| *ts);
            heap.push(Reverse((until_ms, node_key)));
            prev_min.is_none_or(|prev| until_ms < prev)
        };
        if notify_earner {
            self.notify.notify_waiters();
        }
    }

    pub fn next_due_ms(&self) -> Option<u64> {
        self.heap.lock().peek().map(|Reverse((ts, _))| *ts)
    }

    pub fn pop_due(&self, now_ms: u64) -> Vec<NodeKey> {
        let mut due = Vec::new();
        let mut heap = self.heap.lock();
        while let Some(Reverse((ts, _))) = heap.peek() {
            if *ts > now_ms {
                break;
            }
            if let Some(Reverse((_, nk))) = heap.pop() {
                if !due.contains(&nk) {
                    due.push(nk);
                }
            }
        }
        due
    }
}
