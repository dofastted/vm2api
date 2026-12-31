//! Stored by value in `DashMap` (no inner `Arc<Mutex<_>>`) to prevent detached-Arc ABA races.
//! All state changes run under one shard lock with zero `.await`; never nested with `NodeMutable` or `SwrrRound`.

use dashmap::DashMap;
use dashmap::mapref::entry::{Entry, OccupiedEntry};
use scheduler_proto::{ScheduleError, ScopedSessionKey};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct GateToken(pub u64);

struct GateWaiter {
    parent: Option<ScopedSessionKey>,
    waiter_id: u64,
    tx: oneshot::Sender<GateToken>,
}

pub struct SessionGateState {
    holder: Option<GateToken>,
    waiters: VecDeque<GateWaiter>,
}

#[derive(Debug, Default)]
pub struct SessionGateMetrics {
    pub reject_in_flight: AtomicU64,
    pub reject_queue_full: AtomicU64,
    pub reject_timeout: AtomicU64,
}

pub struct SessionGateTable {
    gates: DashMap<ScopedSessionKey, SessionGateState>,
    next_token: AtomicU64,
    next_waiter_id: AtomicU64,
    pub metrics: SessionGateMetrics,
}

impl Default for SessionGateTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionGateTable {
    pub fn new() -> Self {
        Self {
            gates: DashMap::new(),
            next_token: AtomicU64::new(1),
            next_waiter_id: AtomicU64::new(1),
            metrics: SessionGateMetrics::default(),
        }
    }

    #[inline]
    fn alloc_token(&self) -> GateToken {
        GateToken(self.next_token.fetch_add(1, Ordering::Relaxed))
    }

    #[inline]
    fn alloc_waiter_id(&self) -> u64 {
        self.next_waiter_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn peek(&self, key: &ScopedSessionKey) -> (bool, usize) {
        match self.gates.get(key) {
            Some(entry) => (entry.holder.is_some(), entry.waiters.len()),
            None => (false, 0),
        }
    }

    pub fn active_count(&self) -> usize {
        self.gates.len()
    }

    pub(crate) fn holder_without_waiters(&self, key: &ScopedSessionKey) -> Option<GateToken> {
        let state = self.gates.get(key)?;
        state.holder.filter(|_| state.waiters.is_empty())
    }

    pub fn record_timeout(&self) {
        self.metrics.reject_timeout.fetch_add(1, Ordering::Relaxed);
    }

    pub fn try_acquire(self: &Arc<Self>, key: &ScopedSessionKey) -> Option<GateHoldGuard> {
        match self.gates.entry(key.clone()) {
            Entry::Vacant(vacant) => {
                let tok = self.alloc_token();
                vacant.insert(SessionGateState {
                    holder: Some(tok),
                    waiters: VecDeque::new(),
                });
                Some(GateHoldGuard::new(Arc::clone(self), key.clone(), tok))
            }
            Entry::Occupied(mut occ) => {
                let state = occ.get_mut();
                if state.holder.is_none() {
                    let tok = self.alloc_token();
                    state.holder = Some(tok);
                    Some(GateHoldGuard::new(Arc::clone(self), key.clone(), tok))
                } else {
                    None
                }
            }
        }
    }

    pub async fn acquire(
        self: &Arc<Self>,
        key: &ScopedSessionKey,
        no_queue: bool,
        queue_max: u32,
        timeout_ms: u64,
    ) -> Result<GateHoldGuard, ScheduleError> {
        self.acquire_for_parent(key, None, no_queue, queue_max, timeout_ms)
            .await
    }

    pub(crate) fn queued_sessions(&self) -> Vec<(ScopedSessionKey, Option<ScopedSessionKey>)> {
        let mut sessions = Vec::new();
        for gate in self.gates.iter() {
            for waiter in &gate.waiters {
                if gate.holder.is_some() && !waiter.tx.is_closed() {
                    sessions.push((gate.key().clone(), waiter.parent.clone()));
                }
            }
        }
        sessions
    }

    pub(crate) async fn acquire_for_parent(
        self: &Arc<Self>,
        key: &ScopedSessionKey,
        parent_id: Option<&str>,
        no_queue: bool,
        queue_max: u32,
        timeout_ms: u64,
    ) -> Result<GateHoldGuard, ScheduleError> {
        let wait_rx = {
            match self.gates.entry(key.clone()) {
                Entry::Vacant(vacant) => {
                    let tok = self.alloc_token();
                    vacant.insert(SessionGateState {
                        holder: Some(tok),
                        waiters: VecDeque::new(),
                    });
                    return Ok(GateHoldGuard::new(Arc::clone(self), key.clone(), tok));
                }
                Entry::Occupied(mut occ) => {
                    let state = occ.get_mut();
                    if state.holder.is_none() {
                        let tok = self.alloc_token();
                        state.holder = Some(tok);
                        return Ok(GateHoldGuard::new(Arc::clone(self), key.clone(), tok));
                    }
                    if no_queue {
                        self.metrics
                            .reject_in_flight
                            .fetch_add(1, Ordering::Relaxed);
                        return Err(ScheduleError::SessionInFlight);
                    }
                    state.waiters.retain(|w| !w.tx.is_closed());
                    if state.waiters.len() >= queue_max as usize {
                        self.metrics
                            .reject_queue_full
                            .fetch_add(1, Ordering::Relaxed);
                        return Err(ScheduleError::SessionQueueFull);
                    }
                    let waiter_id = self.alloc_waiter_id();
                    let (tx, rx) = oneshot::channel();
                    let parent = parent_id
                        .filter(|p| !p.is_empty() && *p != key.session_id.as_str())
                        .map(|p| ScopedSessionKey {
                            session_id: p.into(),
                            ..key.clone()
                        });
                    state.waiters.push_back(GateWaiter {
                        waiter_id,
                        tx,
                        parent,
                    });
                    (waiter_id, rx)
                }
            }
        };

        let mut wait_guard = SessionWaitGuard {
            table: Arc::clone(self),
            gate_key: key.clone(),
            waiter_id: wait_rx.0,
            rx: wait_rx.1,
            completed: false,
        };

        let effective_timeout_ms = if timeout_ms == 0 {
            scheduler_proto::DEFAULT_SESSION_QUEUE_TIMEOUT_MS
        } else {
            timeout_ms
        };

        match tokio::time::timeout(
            Duration::from_millis(effective_timeout_ms),
            &mut wait_guard.rx,
        )
        .await
        {
            Ok(Ok(tok)) => {
                wait_guard.completed = true;
                Ok(GateHoldGuard::new(Arc::clone(self), key.clone(), tok))
            }
            Ok(Err(_)) | Err(_) => {
                self.metrics.reject_timeout.fetch_add(1, Ordering::Relaxed);
                Err(ScheduleError::SessionQueueTimeout)
            }
        }
    }

    pub fn release(&self, key: &ScopedSessionKey, expected_tok: GateToken) {
        if let Entry::Occupied(occ) = self.gates.entry(key.clone()) {
            handoff_or_remove_occupied(occ, expected_tok, &self.next_token);
        }
    }

    pub fn rearm_guard(
        self: &Arc<Self>,
        gate_key: ScopedSessionKey,
        token: GateToken,
    ) -> GateHoldGuard {
        GateHoldGuard::new(Arc::clone(self), gate_key, token)
    }
}

fn handoff_or_remove_occupied(
    mut occ: OccupiedEntry<'_, ScopedSessionKey, SessionGateState>,
    expected_tok: GateToken,
    next_token: &AtomicU64,
) {
    let state = occ.get_mut();
    if state.holder != Some(expected_tok) {
        return;
    }

    while let Some(waiter) = state.waiters.pop_front() {
        let next_tok = GateToken(next_token.fetch_add(1, Ordering::Relaxed));
        if waiter.tx.send(next_tok).is_ok() {
            state.holder = Some(next_tok);
            return;
        }
    }

    state.holder = None;
    occ.remove();
}

pub struct GateHoldGuard {
    table: Arc<SessionGateTable>,
    gate_key: ScopedSessionKey,
    token: GateToken,
    armed: bool,
}

impl GateHoldGuard {
    fn new(table: Arc<SessionGateTable>, gate_key: ScopedSessionKey, token: GateToken) -> Self {
        Self {
            table,
            gate_key,
            token,
            armed: true,
        }
    }

    pub fn gate_key(&self) -> &ScopedSessionKey {
        &self.gate_key
    }

    pub fn token(&self) -> GateToken {
        self.token
    }

    pub fn disarm_into_parts(mut self) -> (ScopedSessionKey, GateToken) {
        self.armed = false;
        (self.gate_key.clone(), self.token)
    }
}

impl Drop for GateHoldGuard {
    fn drop(&mut self) {
        if self.armed {
            self.armed = false;
            self.table.release(&self.gate_key, self.token);
        }
    }
}

struct SessionWaitGuard {
    table: Arc<SessionGateTable>,
    gate_key: ScopedSessionKey,
    waiter_id: u64,
    rx: oneshot::Receiver<GateToken>,
    completed: bool,
}

impl Drop for SessionWaitGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        // Close `rx` before taking the shard lock so concurrent releasers skip us without losing an already-sent token.
        self.rx.close();

        if let Entry::Occupied(mut occ) = self.table.gates.entry(self.gate_key.clone()) {
            let state = occ.get_mut();
            if let Some(pos) = state
                .waiters
                .iter()
                .position(|w| w.waiter_id == self.waiter_id)
            {
                state.waiters.remove(pos);
                if state.holder.is_none() && state.waiters.is_empty() {
                    occ.remove();
                }
            } else if let Ok(tok) = self.rx.try_recv() {
                // Relay any token sent before `rx.close()` inside the same `OccupiedEntry` shard lock.
                handoff_or_remove_occupied(occ, tok, &self.table.next_token);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scheduler_proto::ModelFamily;

    #[tokio::test]
    async fn closed_waiters_are_pruned_before_queue_max_check() {
        let table = Arc::new(SessionGateTable::new());
        let key = ScopedSessionKey::new("pool_prune", ModelFamily::Claude, "sess-prune");
        let g1 = table.acquire(&key, false, 1, 2_000).await.unwrap();

        let (stale_tx, mut stale_rx) = oneshot::channel();
        stale_rx.close();
        if let Some(mut state) = table.gates.get_mut(&key) {
            state.waiters.push_back(GateWaiter {
                parent: None,
                waiter_id: 999_999,
                tx: stale_tx,
            });
        }

        let t2 = Arc::clone(&table);
        let k2 = key.clone();
        let h2 = tokio::spawn(async move { t2.acquire(&k2, false, 1, 2_000).await });
        while table.peek(&key).1 != 1 {
            tokio::task::yield_now().await;
        }
        drop(g1);
        let g2 = h2
            .await
            .unwrap()
            .expect("live waiter must not hit spurious SessionQueueFull");
        drop(g2);
        assert_eq!(table.active_count(), 0);
    }
}
