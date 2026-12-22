//! Clock and cancellation shared by every translation attempt of one gateway request.

use std::sync::Arc;
#[cfg(not(test))]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Notify;

use crate::error::TranslationError;

/// Monotonic milliseconds on Tokio's clock since the process started: budgets and deadlines are
/// absolute values on this clock, and a test with `start_paused = true` moves it. Under this
/// crate's unit tests each runtime counts from its own first call instead: a paused runtime has a
/// clock of its own, and one anchor would make every test count from whichever test asked the
/// time first, at whatever paused time that was.
pub fn now_ms() -> f64 {
    #[cfg(not(test))]
    static START: OnceLock<tokio::time::Instant> = OnceLock::new();
    #[cfg(test)]
    thread_local! {
        static START: std::cell::Cell<(Option<tokio::runtime::Id>, Option<tokio::time::Instant>)> =
            const { std::cell::Cell::new((None, None)) };
    }
    #[cfg(not(test))]
    let start = *START.get_or_init(tokio::time::Instant::now);
    #[cfg(test)]
    let start = START.with(|cell| {
        let runtime = tokio::runtime::Handle::try_current()
            .ok()
            .map(|handle| handle.id());
        let (owner, start) = cell.get();
        let start = start
            .filter(|_| owner == runtime)
            .unwrap_or_else(tokio::time::Instant::now);
        cell.set((runtime, Some(start)));
        start
    });
    tokio::time::Instant::now()
        .duration_since(start)
        .as_secs_f64()
        * 1000.0
}

/// A cancellation token. The gateway cancels it when the client goes away or its own deadline
/// passes; a translation that shares it stops before sending anything else.
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<Flag>);

#[derive(Debug, Default)]
struct Flag {
    set: AtomicBool,
    notify: Notify,
    /// A child token is cancelled together with its parent.
    parent: Option<Cancel>,
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// A token that stops when `parent` stops or when it is cancelled itself: the piece fan-out
    /// uses one to stop its workers after the first failure without touching the request token.
    pub fn child(parent: &Cancel) -> Self {
        Self(Arc::new(Flag {
            parent: Some(parent.clone()),
            ..Flag::default()
        }))
    }

    pub fn cancel(&self) {
        self.0.set.store(true, Ordering::Release);
        self.0.notify.notify_waiters();
    }

    /// Whether this token or any of its ancestors was cancelled.
    pub fn is_cancelled(&self) -> bool {
        let mut flag = Some(&self.0);
        while let Some(current) = flag {
            if current.set.load(Ordering::Acquire) {
                return true;
            }
            flag = current.parent.as_ref().map(|Cancel(inner)| inner);
        }
        false
    }

    /// Resolves once the token is cancelled, whenever that happened.
    pub async fn cancelled(&self) {
        match &self.0.parent {
            None => self.own_cancelled().await,
            Some(parent) => {
                tokio::select! {
                    _ = self.own_cancelled() => {}
                    _ = Box::pin(parent.cancelled()) => {}
                }
            }
        }
    }

    /// `delay(ms, undefined, { signal })`: `Err` when cancelled first.
    pub async fn sleep(&self, ms: u64) -> Result<(), TranslationError> {
        tokio::select! {
            biased;
            _ = self.cancelled() => Err(TranslationError::new("translation_cancelled")),
            _ = tokio::time::sleep(Duration::from_millis(ms)) => Ok(()),
        }
    }

    async fn own_cancelled(&self) {
        loop {
            if self.0.set.load(Ordering::Acquire) {
                return;
            }
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            // Register before the second check: a `cancel()` after this point wakes the wait.
            notified.as_mut().enable();
            if self.0.set.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANCELLED: Result<(), TranslationError> =
        Err(TranslationError::new("translation_cancelled"));

    /// Time is paused, so the clock only moves to a timer that fired: a reading is at least the
    /// timers that fired by then, and short of the ones still waiting.
    fn between(actual: f64, fired_ms: f64, waiting_ms: f64) {
        assert!(
            fired_ms <= actual && actual < waiting_ms,
            "{actual} is not in [{fired_ms}, {waiting_ms})"
        );
    }

    #[test]
    fn each_paused_runtime_has_a_clock_of_its_own() {
        // Each `#[tokio::test]` is a runtime with a paused clock of its own, and the harness runs
        // the tests in any order: with one anchor, the test that asked the time first, 500 ms into
        // its own, moved the zero of every other test. So a runtime starts its clock where it first
        // asks, whatever time that is in its own runtime.
        let clock = |asked_after_ms: u64| {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .unwrap()
                .block_on(async move {
                    tokio::time::sleep(Duration::from_millis(asked_after_ms)).await;
                    let began = now_ms();
                    tokio::time::sleep(Duration::from_millis(1_500)).await;
                    (began, now_ms() - began)
                })
        };
        for asked_after_ms in [500_u64, 0, 7_000] {
            let (first, elapsed) = clock(asked_after_ms);
            assert_eq!(first, 0.0);
            between(elapsed, 1_500.0, f64::INFINITY);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_cancelled_before_the_wait_resolves_without_passing_time() {
        let began = now_ms();
        let cancel = Cancel::new();
        cancel.cancel();
        cancel.cancelled().await;
        assert_eq!(cancel.sleep(1000).await, CANCELLED);
        between(now_ms() - began, 0.0, 1_000.0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancel_during_the_wait_wakes_every_waiter() {
        let began = now_ms();
        let cancel = Cancel::new();
        let mover = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            mover.cancel();
        });
        let ((), b, c) = tokio::join!(
            cancel.cancelled(),
            cancel.sleep(10_000),
            cancel.sleep(10_000)
        );
        assert_eq!((b, c), (CANCELLED, CANCELLED));
        // At the cancel, not when the sleeps would have run out.
        between(now_ms() - began, 500.0, 10_000.0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_child_stops_with_its_parent_but_not_the_other_way_round() {
        let began = now_ms();
        let parent = Cancel::new();
        let child = Cancel::child(&parent);
        assert!(!child.is_cancelled());
        let mover = parent.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            mover.cancel();
        });
        let ((), b) = tokio::join!(child.cancelled(), child.sleep(10_000));
        assert_eq!(b, CANCELLED);
        between(now_ms() - began, 100.0, 10_000.0);

        let parent = Cancel::new();
        let child = Cancel::child(&parent);
        child.cancel();
        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled());
        assert_eq!(parent.sleep(1000).await, Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn the_clock_follows_tokio_time() {
        let began = now_ms();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        between(now_ms() - began, 1500.0, f64::INFINITY);
    }
}
