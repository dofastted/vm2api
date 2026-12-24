use std::{collections::VecDeque, sync::Arc, time::Duration};

use super::{Checkout, RequestHold, StoreError, db_error};
use deadpool_postgres::Client;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot};

const MAX_WAITING: usize = 64;
const MAX_BATCH: usize = MAX_WAITING / 2;
// A partial group already at BEGIN costs no extra wait. Leaving it in the
// lane forces another checkout and two durable commits for the same burst.
fn peers_for_commit(waiting: usize) -> usize {
    waiting.min(MAX_BATCH - 1)
}
pub(super) const LOCAL_WAIT: Duration = Duration::from_secs(2);

// Extra batches a resident writer may run on one client while others queue.
const RESIDENT_REUSES: usize = 3;
// A resident must leave at least two clients circulating for everyone else.
const RESIDENT_MIN_POOL: usize = 3;

// One writer per gateway may keep its client across batches under pool
// pressure. Every other writer still yields. So a single hot key does not
// queue behind the pool for each batch, and many hot keys cannot take it all.
pub(super) struct Residency {
    seat: Arc<tokio::sync::Mutex<()>>,
    held: Option<tokio::sync::OwnedMutexGuard<()>>,
    kept: usize,
}

impl Residency {
    pub(super) fn new(seat: Arc<tokio::sync::Mutex<()>>) -> Self {
        Self {
            seat,
            held: None,
            kept: 0,
        }
    }

    // Giving the client back also gives up the seat, so another key can win it.
    pub(super) fn leave(&mut self) {
        self.held = None;
        self.kept = 0;
    }

    pub(super) fn keep(&mut self, pool_waiting: usize, pool_max: usize) -> bool {
        if pool_waiting == 0 || pool_max < RESIDENT_MIN_POOL || self.kept >= RESIDENT_REUSES {
            self.leave();
            return false;
        }
        if self.held.is_none() {
            self.held = self.seat.clone().try_lock_owned().ok();
        }
        if self.held.is_none() {
            return false;
        }
        self.kept += 1;
        true
    }
}

// A sender belongs to exactly one location: the queue or a checked-out writer.
// Before checkout cancellation only closes a receiver, never starts a transaction.
pub(super) struct Peer {
    ticket: Arc<Notify>,
    pub queued: tokio::time::Instant,
    deadline: tokio::time::Instant,
    pub request: String,
    pub registration: Option<super::intent::Registration>,
    pub reply: oneshot::Sender<Option<(RequestHold, Checkout)>>,
}

pub(in crate::auth) struct Lane {
    candidates: Arc<Semaphore>,
    queue: parking_lot::Mutex<Queue>,
    pub settlement: tokio::sync::Mutex<()>,
    waiting_writer: Handoff,
    waiting_settlement: Handoff,
    waiting_snapshot: Handoff,
    snapshot: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Queue {
    writing: bool,
    pending: VecDeque<(Peer, OwnedSemaphorePermit)>,
}

impl Queue {
    // An expired or cancelled head can only fail after it is scheduled. Never
    // spend the serial writer turn on that wakeup while live callers wait.
    fn drop_stale_heads(&mut self) {
        let now = tokio::time::Instant::now();
        while let Some((head, _)) = self.pending.front() {
            let expired = head.deadline <= now;
            if !expired && !head.reply.is_closed() {
                return;
            }
            if expired {
                tracing::debug!(target:"gateway_dispatch::quota_expired",request_id=%head.request, stage="handoff");
            }
            self.pending.pop_front();
        }
    }

    fn wake_head(&mut self) {
        if self.writing {
            return;
        }
        self.drop_stale_heads();
        if let Some((head, _)) = self.pending.front() {
            head.ticket.notify_one();
        }
    }
}

// A batch can remove several groups of callers. None of them should have to
// run on Tokio to pass a writer permit on to the next *unselected* ticket.
pub(super) struct Writer(Arc<Lane>);

impl Drop for Writer {
    fn drop(&mut self) {
        let mut queue = self.0.queue.lock();
        queue.writing = false;
        queue.wake_head();
    }
}

// The registration is scoped to the exclusive writer permit. It is never
// kept across a transaction or after cancellation of the pool wait.
type Handoff = parking_lot::Mutex<Option<oneshot::Sender<Client>>>;
struct Waiting<'a>(&'a Handoff);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.lock().take();
    }
}

// A cancelled waiter must leave the deque before its place is reused. A
// writer which has already taken the ticket owns its receipt exclusively.
struct Registration<'a> {
    lane: &'a Lane,
    ticket: Option<Arc<Notify>>,
}

impl Registration<'_> {
    fn withdraw(&mut self) -> bool {
        let Some(ticket) = self.ticket.take() else {
            return false;
        };
        let mut queue = self.lane.queue.lock();
        let Some(i) = queue
            .pending
            .iter()
            .position(|(p, _)| Arc::ptr_eq(&p.ticket, &ticket))
        else {
            return false;
        };
        queue.pending.remove(i);
        if i == 0 {
            queue.wake_head();
        }
        true
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.withdraw();
    }
}

pub(super) enum Admission {
    Write(Writer),
    Joined(Option<(RequestHold, Checkout)>),
}

impl Lane {
    pub(super) fn has_waiters(&self) -> bool {
        !self.queue.lock().pending.is_empty()
    }

    // A draining writer must not queue for a client longer than its last
    // live caller can wait. Candidate waits may reorder deadlines.
    pub(super) fn latest_live_deadline(&self) -> Option<tokio::time::Instant> {
        self.queue
            .lock()
            .pending
            .iter()
            .filter(|(p, _)| !p.reply.is_closed())
            .map(|(p, _)| p.deadline)
            .max()
    }

    // Keep a client while nobody else wants one. Under pool pressure a fresh
    // client may serve one more batch, then it must go back to the pool.
    // Settlement and snapshot waiters go first. Only a resident writer may
    // stay longer, see Residency.
    pub(super) fn may_reuse(&self, pool_waiting: usize, donated: bool) -> bool {
        pool_waiting == 0
            || (!donated
                && self.waiting_settlement.lock().is_none()
                && self.waiting_snapshot.lock().is_none())
    }

    // The running writer selects its next leader only after it has a client.
    // No request task has to be polled, and no pool wait inherits the nearly
    // spent budget of whichever caller happens to be at the head.
    pub(super) fn continuation(&self, writer: &Writer) -> Option<Peer> {
        if !std::ptr::eq(self, writer.0.as_ref()) {
            return None;
        }
        let mut queue = self.queue.lock();
        queue.drop_stale_heads();
        let (first, _) = queue.pending.front()?;
        // Without a registration the caller has to record its own intent.
        if first.registration.is_none() {
            return None;
        }
        queue.pending.pop_front().map(|(peer, _)| peer)
    }

    pub fn new() -> Self {
        Self {
            candidates: Arc::new(Semaphore::new(MAX_WAITING)),
            queue: Default::default(),
            settlement: Default::default(),
            waiting_writer: Default::default(),
            waiting_settlement: Default::default(),
            waiting_snapshot: Default::default(),
            snapshot: Default::default(),
        }
    }

    pub(super) async fn enter(
        self: &Arc<Self>,
        request: &str,
        deadline: tokio::time::Instant,
        dispatch: &mut Option<super::intent::Registration>,
    ) -> Result<Admission, StoreError> {
        if tokio::time::Instant::now() >= deadline {
            return Err(db_error("quota candidate budget expired"));
        }
        if self.candidates.available_permits() == MAX_WAITING {
            let mut queue = self.queue.lock();
            if !queue.writing && queue.pending.is_empty() {
                queue.writing = true;
                return Ok(Admission::Write(Writer(self.clone())));
            }
        }
        // Overflow joins the next free candidate slot, not a separate line
        // of solo writers. Both waits spend the same original deadline.
        let start = tokio::time::Instant::now();
        let place = tokio::time::timeout_at(deadline, self.candidates.clone().acquire_owned())
            .await
            .map_err(|_| {
                tracing::debug!(target:"gateway_dispatch::quota_expired", request_id=%request, stage="candidate");
                db_error("quota candidate budget expired")
            })?
            .map_err(db_error)?;
        if tokio::time::Instant::now() >= deadline {
            return Err(db_error("quota candidate budget expired"));
        }
        tracing::debug!(target:"gateway_dispatch::quota_candidate", request_id=%request, wait_us=start.elapsed().as_micros() as u64);
        let ticket = Arc::new(Notify::new());
        let mut registration = Registration {
            lane: self,
            ticket: Some(ticket.clone()),
        };
        let (tx, mut rx) = oneshot::channel();
        {
            let mut queue = self.queue.lock();
            if !queue.writing && queue.pending.is_empty() {
                queue.writing = true;
                registration.ticket = None;
                return Ok(Admission::Write(Writer(self.clone())));
            }
            queue.pending.push_back((
                Peer {
                    ticket: ticket.clone(),
                    queued: start,
                    deadline,
                    request: request.to_owned(),
                    registration: dispatch.take(),
                    reply: tx,
                },
                place,
            ));
        }
        // A closed channel is either an expired ticket removed during handoff,
        // or a failed writer. Both are final, neither may reserve again.
        let closed = |err: oneshot::error::RecvError| {
            if tokio::time::Instant::now() >= deadline {
                db_error("quota writer checkout budget expired")
            } else {
                db_error(err)
            }
        };
        tokio::select! {
            biased;
            receipt = &mut rx => {
                registration.ticket = None;
                return receipt.map(Admission::Joined).map_err(closed);
            }
            _ = ticket.notified() => {
                // A head that expired between wakeup and poll falls through,
                // and withdraws. That wakes the next live caller directly.
                if tokio::time::Instant::now() < deadline {
                    let mut queue = self.queue.lock();
                    // Notification is reserved for the idle head. A new arrival
                    // cannot bypass it, even before this future is polled.
                    if queue.writing || !queue.pending.front().is_some_and(|(p, _)| Arc::ptr_eq(&p.ticket, &ticket)) {
                        return Err(db_error("invalid quota writer handoff"));
                    }
                    let (peer, _) = queue.pending.pop_front().ok_or_else(||db_error("missing writer"))?;
                    *dispatch = peer.registration;
                    registration.ticket = None;
                    queue.writing = true;
                    return Ok(Admission::Write(Writer(self.clone())));
                }
            }
            _ = tokio::time::sleep_until(deadline) => {}
        }
        // If a writer already removed us, timeout must never submit a second
        // reservation. A repeated external request ID isn't a unique ticket.
        if !registration.withdraw() {
            return rx.await.map(Admission::Joined).map_err(closed);
        }
        tracing::debug!(target:"gateway_dispatch::quota_expired",request_id=%request, stage="writer");
        Err(db_error("quota writer checkout budget expired"))
    }

    pub(super) fn take_waiters(&self) -> Vec<Peer> {
        let mut queue = self.queue.lock();
        let pending = &mut queue.pending;
        let now = tokio::time::Instant::now();
        pending.retain(|(p, _)| {
            if p.reply.is_closed() { return false; }
            if p.deadline <= now {
                tracing::debug!(target:"gateway_dispatch::quota_expired",request_id=%p.request, stage="queued");
                return false;
            }
            true
        });
        let n = peers_for_commit(pending.len());
        pending.drain(..n).map(|(peer, _place)| peer).collect()
    }

    // Each slot has one exclusive owner. A received client must go back to
    // the pool after use, even when both same-key waiters remain saturated.
    async fn borrow(
        slot: &Handoff,
        pool: &crate::PgPool,
        timeouts: &deadpool_postgres::Timeouts,
    ) -> Result<(Client, bool), StoreError> {
        let (tx, rx) = oneshot::channel();
        *slot.lock() = Some(tx);
        let _registration = Waiting(slot);
        tokio::select! {
            biased;
            client = pool.timeout_get(timeouts) => client.map(|c| (c, false)).map_err(db_error),
            client = rx => client.map(|c| (c, true)).map_err(db_error),
        }
    }

    pub(super) async fn checkout(
        &self,
        pool: &crate::PgPool,
        timeouts: &deadpool_postgres::Timeouts,
        _writer: &Writer,
    ) -> Result<(Client, bool), StoreError> {
        Self::borrow(&self.waiting_writer, pool, timeouts).await
    }

    // Caller holds the per-key settlement mutex. The journal is still open
    // while this races a completed intent against the normal pool queue.
    pub(in crate::auth) async fn checkout_settlement(
        &self,
        pool: &crate::PgPool,
    ) -> Result<(Client, bool), StoreError> {
        Self::borrow(&self.waiting_settlement, pool, &pool.timeouts()).await
    }

    pub(in crate::auth) async fn checkout_snapshot(
        &self,
        pool: &crate::PgPool,
        timeouts: &deadpool_postgres::Timeouts,
    ) -> Result<(Client, bool), StoreError> {
        // A rotation can leave two hashes pointing to one lane. Never
        // overwrite a live registration or queue behind the old hash.
        let Ok(_guard) = self.snapshot.try_lock() else {
            return pool
                .timeout_get(timeouts)
                .await
                .map(|db| (db, false))
                .map_err(db_error);
        };
        Self::borrow(&self.waiting_snapshot, pool, timeouts).await
    }

    pub(in crate::auth) fn offer_intent(&self, db: Client) {
        if db.is_closed() {
            return;
        }
        let waiter = self.waiting_settlement.lock().take();
        if let Some(waiter) = waiter {
            if waiter.send(db).is_ok() {
                tracing::debug!(target:"gateway_dispatch::quota_handoff", source="intent",dest="settlement");
            }
            return;
        }
        let reader = self.waiting_snapshot.lock().take();
        if let Some(reader) = reader {
            if reader.send(db).is_ok() {
                tracing::debug!(target:"gateway_dispatch::quota_handoff",source="intent",dest="snapshot");
            }
            return;
        }
        self.offer_writer(db, "intent");
    }

    // The writer goes first. Without one, a same-key authentication snapshot
    // takes the client. It uses a donation once and returns it to the pool.
    pub(in crate::auth) fn offer_committed(&self, db: Client) {
        if db.is_closed() {
            return;
        }
        let writer = self.waiting_writer.lock().is_some();
        if !writer {
            let reader = self.waiting_snapshot.lock().take();
            if let Some(reader) = reader {
                if reader.send(db).is_ok() {
                    tracing::debug!(target:"gateway_dispatch::quota_handoff",source="settlement",dest="snapshot");
                }
                return;
            }
        }
        self.offer_writer(db, "settlement");
    }

    pub(in crate::auth) fn offer_snapshot(&self, db: Client) {
        self.offer_writer(db, "snapshot");
    }

    fn offer_writer(&self, db: Client, source: &'static str) {
        if db.is_closed() {
            return;
        }
        let waiter = self.waiting_writer.lock().take();
        if let Some(waiter) = waiter {
            // A cancelled or already serviced borrower returns db to the pool.
            if waiter.send(db).is_ok() {
                tracing::debug!(target:"gateway_dispatch::quota_handoff", source,dest="reservation");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coalescing_never_waits_for_a_group_or_takes_the_entire_queue() {
        for (waiting, selected) in [
            (0, 0),
            (1, 1),
            (7, 7),
            (8, 8),
            (14, 14),
            (15, 15),
            (23, 23),
            (31, 31),
            (64, 31),
        ] {
            assert_eq!(peers_for_commit(waiting), selected);
        }
    }
    #[tokio::test]
    async fn expired_budget_never_takes_an_idle_writer() {
        let lane = Arc::new(Lane::new());
        assert!(
            lane.enter("expired", tokio::time::Instant::now(), &mut None)
                .await
                .is_err()
        );
        assert!(!lane.queue.lock().writing);
        assert_eq!(lane.candidates.available_permits(), MAX_WAITING);
    }

    #[tokio::test]
    async fn writer_skips_selected_peers_and_cancelled_head_without_polling_them() {
        let lane = Arc::new(Lane::new());
        let deadline = tokio::time::Instant::now() + LOCAL_WAIT;
        let writer = lane.enter("leader", deadline, &mut None).await.unwrap();
        let mut waits: Vec<_> = (0..MAX_BATCH + 1)
            .map(|_| Box::pin(async { lane.enter("same-id", deadline, &mut None).await }))
            .collect();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for wait in &mut waits {
            assert!(wait.as_mut().poll(&mut cx).is_pending());
        }
        let selected = lane.take_waiters();
        assert_eq!(selected.len(), MAX_BATCH - 1);
        drop(writer);
        let mut last = waits.pop().unwrap();
        assert!(last.as_mut().poll(&mut cx).is_pending());
        drop(waits.pop());
        let std::task::Poll::Ready(Ok(Admission::Write(next))) = last.as_mut().poll(&mut cx) else {
            panic!("live successor required an unrelated wake");
        };
        assert!(lane.take_waiters().is_empty());
        drop(next);
        for (peer, wait) in selected.into_iter().zip(waits) {
            assert!(peer.reply.send(None).is_ok());
            assert!(matches!(wait.await, Ok(Admission::Joined(None))));
        }
        assert_eq!(lane.candidates.available_permits(), MAX_WAITING);
    }

    #[tokio::test]
    async fn expired_head_never_receives_the_writer_turn() {
        let lane = Arc::new(Lane::new());
        let now = tokio::time::Instant::now();
        let soon = now + Duration::from_millis(30);
        let writer = match lane.enter("leader", now + LOCAL_WAIT, &mut None).await {
            Ok(Admission::Write(writer)) => writer,
            _ => panic!("idle lane must grant a writer"),
        };
        let mut stale = Box::pin(async { lane.enter("stale", soon, &mut None).await });
        let mut live = Box::pin(async { lane.enter("live", now + LOCAL_WAIT, &mut None).await });
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(stale.as_mut().poll(&mut cx).is_pending());
        assert!(live.as_mut().poll(&mut cx).is_pending());
        tokio::time::sleep_until(soon + Duration::from_millis(5)).await;
        drop(writer);
        // The expired future has not run since its deadline. Its successor
        // must already own the wakeup, without waiting for that poll.
        let std::task::Poll::Ready(Ok(Admission::Write(next))) = live.as_mut().poll(&mut cx) else {
            panic!("expired head retained the writer turn");
        };
        assert!(stale.await.is_err());
        assert!(lane.queue.lock().writing);
        drop(next);
        assert_eq!(lane.candidates.available_permits(), MAX_WAITING);
    }

    #[tokio::test]
    async fn notified_head_expiring_before_its_poll_passes_the_turn_on() {
        let lane = Arc::new(Lane::new());
        let now = tokio::time::Instant::now();
        let soon = now + Duration::from_millis(200);
        let writer = match lane.enter("leader", now + LOCAL_WAIT, &mut None).await {
            Ok(Admission::Write(writer)) => writer,
            _ => panic!("idle lane must grant a writer"),
        };
        let mut late = Box::pin(async { lane.enter("late", soon, &mut None).await });
        let mut live = Box::pin(async { lane.enter("live", now + LOCAL_WAIT, &mut None).await });
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(late.as_mut().poll(&mut cx).is_pending());
        assert!(live.as_mut().poll(&mut cx).is_pending());
        drop(writer);
        tokio::time::sleep_until(soon + Duration::from_millis(5)).await;
        assert!(matches!(
            late.as_mut().poll(&mut cx),
            std::task::Poll::Ready(Err(_))
        ));
        let std::task::Poll::Ready(Ok(Admission::Write(next))) = live.as_mut().poll(&mut cx) else {
            panic!("late head kept the writer turn");
        };
        drop(next);
        assert_eq!(lane.candidates.available_permits(), MAX_WAITING);
    }

    #[tokio::test]
    async fn running_writer_skips_stale_heads_and_yields_a_contended_client() {
        let lane = Arc::new(Lane::new());
        let deadline = tokio::time::Instant::now() + LOCAL_WAIT;
        let writer = match lane.enter("leader", deadline, &mut None).await {
            Ok(Admission::Write(writer)) => writer,
            _ => panic!("idle lane must grant a writer"),
        };
        let live = Arc::new(());
        let place = |name: &str, deadline| {
            let (reply, rx) = oneshot::channel();
            let peer = Peer {
                ticket: Arc::new(Notify::new()),
                queued: tokio::time::Instant::now(),
                deadline,
                request: name.to_owned(),
                registration: Some(super::super::intent::Registration {
                    scheduler: name.to_owned(),
                    live: Arc::downgrade(&live),
                }),
                reply,
            };
            let permit = lane.candidates.clone().try_acquire_owned().unwrap();
            lane.queue.lock().pending.push_back((peer, permit));
            rx
        };
        let expired = place("expired", tokio::time::Instant::now());
        drop(place("cancelled", deadline + LOCAL_WAIT));
        let _live = place("live", deadline);
        assert_eq!(lane.latest_live_deadline(), Some(deadline));
        assert_eq!(lane.continuation(&writer).unwrap().request, "live");
        assert!(expired.await.is_err());
        assert!(!lane.has_waiters());
        assert!(lane.latest_live_deadline().is_none());
        assert!(lane.continuation(&writer).is_none());

        assert!(lane.may_reuse(0, true));
        assert!(lane.may_reuse(1, false));
        assert!(!lane.may_reuse(1, true));
        let (tx, _rx) = oneshot::channel();
        *lane.waiting_settlement.lock() = Some(tx);
        assert!(!lane.may_reuse(1, false));
    }

    #[test]
    fn one_resident_writer_keeps_a_contended_client_for_a_bounded_run() {
        let seat = Arc::new(tokio::sync::Mutex::new(()));
        let mut hot = Residency::new(seat.clone());
        let mut other = Residency::new(seat.clone());
        assert!(hot.keep(1, 4));
        assert!(!other.keep(1, 4));
        for _ in 1..RESIDENT_REUSES {
            assert!(hot.keep(1, 4));
        }
        assert!(!hot.keep(1, 4));
        // The exhausted run has freed the seat for a different key.
        assert!(other.keep(1, 4));
        assert!(!hot.keep(1, 4));
        // Without pressure nobody needs the seat.
        assert!(!other.keep(0, 4));
        assert!(hot.keep(1, 4));
        drop(hot);
        // Two clients are too few to reserve one of them.
        assert!(!other.keep(1, 2));
        assert!(seat.try_lock().is_ok());
    }
}
