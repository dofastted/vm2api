use parking_lot::Mutex;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Leader,
    Standby,
    Draining,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Leader => "leader",
            Self::Standby => "standby",
            Self::Draining => "draining",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleState {
    pub role: Role,
    pub leader_jobs: bool,
    pub shutting_down: bool,
}

pub type DeferredFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'static>>;
pub type DeferredTask = Box<dyn FnOnce() -> DeferredFuture + Send + 'static>;

pub struct RoleCell {
    tx: watch::Sender<RoleState>,
    overlap: AtomicBool,
    deferred: Mutex<Vec<(String, DeferredTask)>>,
}

impl RoleCell {
    pub fn new(initial: Role) -> Self {
        let (tx, _rx) = watch::channel(RoleState {
            role: initial,
            leader_jobs: initial == Role::Leader,
            shutting_down: false,
        });
        Self {
            tx,
            overlap: AtomicBool::new(false),
            deferred: Mutex::new(Vec::new()),
        }
    }

    pub fn state(&self) -> RoleState {
        *self.tx.borrow()
    }

    pub fn role(&self) -> Role {
        self.tx.borrow().role
    }

    pub fn is_leader(&self) -> bool {
        self.role() == Role::Leader
    }

    pub fn subscribe(&self) -> watch::Receiver<RoleState> {
        self.tx.subscribe()
    }

    pub fn set_role(&self, role: Role) {
        self.tx.send_modify(|s| {
            s.role = role;
            s.leader_jobs = role == Role::Leader && !s.shutting_down;
        });
    }

    pub fn stop_leader_jobs(&self) {
        self.tx.send_modify(|s| s.leader_jobs = false);
    }

    pub fn set_shutting_down(&self) {
        self.tx.send_modify(|s| {
            s.shutting_down = true;
            s.leader_jobs = false;
        });
    }

    pub fn is_shutting_down(&self) -> bool {
        self.tx.borrow().shutting_down
    }

    pub fn is_overlap(&self) -> bool {
        self.overlap.load(Ordering::Acquire)
    }

    pub fn set_overlap(&self, value: bool) {
        self.overlap.store(value, Ordering::Release);
    }

    /// Run immediately outside overlap; otherwise queue (same key replaces in place).
    pub fn defer_until_exclusive(&self, key: &str, task: DeferredTask) -> Option<DeferredFuture> {
        if !self.is_overlap() {
            return Some(task());
        }
        let mut q = self.deferred.lock();
        match q.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = task,
            None => q.push((key.to_owned(), task)),
        }
        None
    }

    pub fn deferred_keys(&self) -> Vec<String> {
        self.deferred
            .lock()
            .iter()
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub async fn mark_exclusive(&self) -> Vec<String> {
        if !self.is_overlap() {
            return Vec::new();
        }
        self.set_overlap(false);
        let jobs: Vec<(String, DeferredTask)> = std::mem::take(&mut *self.deferred.lock());
        let mut done = Vec::new();
        for (key, task) in jobs {
            match task().await {
                Ok(()) => done.push(key),
                Err(e) => tracing::warn!(key = %key, error = %e, "[handover] deferred task failed"),
            }
        }
        done
    }
}
