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
    AcquireRequest, LeaseId, MemberRole, NodeKey, NodeType, PoolId, Provider, ScopedSessionKey,
};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use tokio::sync::oneshot;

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
    pub daily_account_key: Option<CompactString>,
    pub reserved_at_ms: u64,
}

pub struct AdmissionTicket {
    pub ticket_id: u64,
    pub priority: TicketPriority,
    pub req: Arc<AcquireRequest>,
    pub session_key: ScopedSessionKey,
    pub continuing_node: Option<NodeKey>,
    pub own_continuing_node: Option<NodeKey>,
    /// When set (`wait_single_node`), only accepts a handoff from this exact node.
    pub only_node: Option<NodeKey>,
    pub machine_home_key: Option<NodeKey>,
    pub preserve_machine_home: bool,
    pub tx: oneshot::Sender<ReservedSlot>,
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

    /// Pop the highest-priority oldest non-closed ticket matching `predicate` (`Continuing` before `Normal`).
    pub fn pop_next_matching<F>(&mut self, mut predicate: F) -> Option<AdmissionTicket>
    where
        F: FnMut(&AdmissionTicket) -> bool,
    {
        for deque in [&mut self.continuing, &mut self.normal] {
            let mut idx = 0;
            while idx < deque.len() {
                if deque[idx].tx.is_closed() {
                    deque.remove(idx);
                    continue;
                }
                if predicate(&deque[idx]) {
                    return deque.remove(idx);
                }
                idx += 1;
            }
        }
        None
    }
}

/// Cache-line padded per-pool atomic admission queue.
#[repr(align(64))]
pub struct PoolAdmissionQueue {
    /// Current queued requests counted against `pool.queue_max` (excludes `only_node` sticky waits
    /// unless configured as full-pool queue).
    pub depth: AtomicU32,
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
        if queue_max == 0 {
            return false;
        }
        loop {
            let cur = self.depth.load(Ordering::Acquire);
            if cur >= queue_max {
                return false;
            }
            if self
                .depth
                .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return true;
            }
        }
    }

    pub fn release_depth_slot(&self) {
        self.depth.fetch_sub(1, Ordering::AcqRel);
    }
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
    counted_in_depth: bool,
    pub rx: oneshot::Receiver<ReservedSlot>,
    completed: bool,
    on_unclaimed: Option<F>,
}

impl<F: FnOnce(ReservedSlot)> AdmissionTicketGuard<F> {
    pub fn new(
        queue: Arc<PoolAdmissionQueue>,
        ticket_id: u64,
        counted_in_depth: bool,
        rx: oneshot::Receiver<ReservedSlot>,
        on_unclaimed: F,
    ) -> Self {
        Self {
            queue,
            ticket_id,
            counted_in_depth,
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
        if self.counted_in_depth {
            self.queue.release_depth_slot();
        }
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
