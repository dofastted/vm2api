//! Per-slot serial executor — the actor queue that replaces Node's
//! `withVmLock(vms/<id>.json, fn)` Promise chain (`vm/vm-file.mjs:214-281`).
//!
//! Semantics kept from Node:
//! * one queue per slot id; jobs run strictly one after another in FIFO order;
//!   different slots run concurrently;
//! * queuing, not rejection: a job waits for the ones before it;
//! * a failing (or panicking) job never breaks the chain (`prev.then(fn, fn)`);
//! * [`SlotExecutor::busy`] counts queued + running jobs (`vmLockBusy`).
//!
//! Added for the multi-threaded control plane (architecture §4.3):
//! * exclusive jobs (migration, kernel install, reset): while one is queued or
//!   running, ordinary submissions fail fast with [`ExecError::MigrationBusy`]
//!   (Node answers 409 `migration_busy` for every non-GET request);
//! * optional per-job timeout; a timed-out job is dropped and the queue moves on.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

type Job = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// Exclusive RAII guard returned by [`SlotExecutor::acquire_exclusive`].
pub struct SlotExclusiveGuard {
    release_tx: Option<oneshot::Sender<()>>,
}

impl Drop for SlotExclusiveGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.release_tx.take() {
            let _ = tx.send(());
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ExecError {
    /// An exclusive job owns the slot (HTTP 409 `migration_busy`).
    #[error("migration_busy")]
    MigrationBusy,
    /// The job panicked; the queue continues.
    #[error("slot job panicked")]
    Panicked,
    /// The job exceeded its timeout and was dropped.
    #[error("slot job timed out")]
    TimedOut,
    /// The executor was shut down before the job ran.
    #[error("slot executor closed")]
    Closed,
}

struct SlotQueue {
    tx: mpsc::UnboundedSender<Job>,
    pending: Arc<AtomicUsize>,
    exclusive: Arc<AtomicUsize>,
}

/// Registry of per-slot queues.
#[derive(Clone, Default)]
pub struct SlotExecutor {
    queues: Arc<Mutex<HashMap<String, SlotQueue>>>,
}

impl SlotExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    fn queue(
        &self,
        slot_id: &str,
    ) -> (
        mpsc::UnboundedSender<Job>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        let mut map = self.queues.lock().expect("executor lock");
        let q = map.entry(slot_id.to_string()).or_insert_with(|| {
            let (tx, mut rx) = mpsc::unbounded_channel::<Job>();
            tokio::spawn(async move {
                while let Some(job) = rx.recv().await {
                    // Each job runs in its own task so a panic is contained; the
                    // worker awaits it before taking the next job (strict order).
                    let _ = tokio::spawn(job()).await;
                }
            });
            SlotQueue {
                tx,
                pending: Arc::new(AtomicUsize::new(0)),
                exclusive: Arc::new(AtomicUsize::new(0)),
            }
        });
        (q.tx.clone(), q.pending.clone(), q.exclusive.clone())
    }

    /// `vmLockBusy(key)`: jobs queued or running for this slot.
    pub fn busy(&self, slot_id: &str) -> bool {
        self.pending(slot_id) > 0
    }

    pub fn pending(&self, slot_id: &str) -> usize {
        self.queues
            .lock()
            .expect("executor lock")
            .get(slot_id)
            .map_or(0, |q| q.pending.load(Ordering::SeqCst))
    }

    /// Whether an exclusive job is queued or running.
    pub fn exclusive_active(&self, slot_id: &str) -> bool {
        self.queues
            .lock()
            .expect("executor lock")
            .get(slot_id)
            .is_some_and(|q| q.exclusive.load(Ordering::SeqCst) > 0)
    }

    async fn submit<F, Fut, T>(
        &self,
        slot_id: &str,
        exclusive: bool,
        timeout: Option<Duration>,
        f: F,
    ) -> Result<T, ExecError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let (tx, pending, excl) = self.queue(slot_id);
        if exclusive {
            excl.fetch_add(1, Ordering::SeqCst);
        } else if excl.load(Ordering::SeqCst) > 0 {
            return Err(ExecError::MigrationBusy);
        }
        pending.fetch_add(1, Ordering::SeqCst);
        let (done_tx, done_rx) = oneshot::channel::<Result<T, ExecError>>();
        let pending_job = pending.clone();
        let excl_job = excl.clone();
        let job: Job = Box::new(move || {
            Box::pin(async move {
                struct Release(Arc<AtomicUsize>, Option<Arc<AtomicUsize>>);
                impl Drop for Release {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::SeqCst);
                        if let Some(e) = &self.1 {
                            e.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                }
                let _release = Release(pending_job, exclusive.then_some(excl_job));
                let fut = tokio::spawn(f());
                let abort = fut.abort_handle();
                let res = match timeout {
                    Some(d) => match tokio::time::timeout(d, fut).await {
                        Ok(Ok(v)) => Ok(v),
                        Ok(Err(_)) => Err(ExecError::Panicked),
                        Err(_) => {
                            // Cancel the job before the next one starts: no overlap.
                            abort.abort();
                            Err(ExecError::TimedOut)
                        }
                    },
                    None => match fut.await {
                        Ok(v) => Ok(v),
                        Err(_) => Err(ExecError::Panicked),
                    },
                };
                let _ = done_tx.send(res);
            })
        });
        if tx.send(job).is_err() {
            pending.fetch_sub(1, Ordering::SeqCst);
            if exclusive {
                excl.fetch_sub(1, Ordering::SeqCst);
            }
            return Err(ExecError::Closed);
        }
        done_rx.await.unwrap_or(Err(ExecError::Closed))
    }

    /// Run `f` after every earlier job of `slot_id` (`withVmLock`).
    pub async fn run<F, Fut, T>(&self, slot_id: &str, f: F) -> Result<T, ExecError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        self.submit(slot_id, false, None, f).await
    }

    /// Like [`run`](Self::run) with a time limit; on expiry the job is cancelled
    /// at its next await point and the queue moves on.
    pub async fn run_with_timeout<F, Fut, T>(
        &self,
        slot_id: &str,
        timeout: Duration,
        f: F,
    ) -> Result<T, ExecError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        self.submit(slot_id, false, Some(timeout), f).await
    }

    /// An exclusive job: ordinary submissions are refused until it finishes.
    pub async fn run_exclusive<F, Fut, T>(&self, slot_id: &str, f: F) -> Result<T, ExecError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        self.submit(slot_id, true, None, f).await
    }

    /// Acquire an exclusive RAII permit on `slot_id`'s queue (`P1-C` / `P1-H`).
    ///
    /// While the returned [`SlotExclusiveGuard`] is held, `exclusive_active(slot_id)` is true
    /// (refusing non-exclusive ops with `MigrationBusy`) and subsequent exclusive ops wait until
    /// the guard drops. This allows non-`'static` async flows (retirement, post-trash cleanup,
    /// B4 remote cleanup) to serialize directly on the shared slot executor.
    pub async fn acquire_exclusive(&self, slot_id: &str) -> Result<SlotExclusiveGuard, ExecError> {
        let (tx, pending, excl) = self.queue(slot_id);
        excl.fetch_add(1, Ordering::SeqCst);
        pending.fetch_add(1, Ordering::SeqCst);
        let (entered_tx, entered_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let pending_job = pending.clone();
        let excl_job = excl.clone();
        let job: Job = Box::new(move || {
            Box::pin(async move {
                struct Release(Arc<AtomicUsize>, Arc<AtomicUsize>);
                impl Drop for Release {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::SeqCst);
                        self.1.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                let _release = Release(pending_job, excl_job);
                if entered_tx.send(()).is_ok() {
                    let _ = release_rx.await;
                }
            })
        });
        if tx.send(job).is_err() {
            pending.fetch_sub(1, Ordering::SeqCst);
            excl.fetch_sub(1, Ordering::SeqCst);
            return Err(ExecError::Closed);
        }
        entered_rx.await.map_err(|_| ExecError::Closed)?;
        Ok(SlotExclusiveGuard {
            release_tx: Some(release_tx),
        })
    }

    /// Drop an idle slot's queue (after delete). Returns false while jobs are pending.
    pub fn forget(&self, slot_id: &str) -> bool {
        let mut map = self.queues.lock().expect("executor lock");
        match map.get(slot_id) {
            Some(q) if q.pending.load(Ordering::SeqCst) > 0 => false,
            _ => {
                map.remove(slot_id);
                true
            }
        }
    }
}
