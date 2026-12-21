//! Clock and cancellation shared by every translation attempt of one gateway request.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::Notify;

use crate::error::TranslationError;

/// Monotonic milliseconds since the process started, on Tokio's clock: budgets and deadlines are
/// absolute values on this clock, and a test with `start_paused = true` moves it.
pub fn now_ms() -> f64 {
    static START: OnceLock<tokio::time::Instant> = OnceLock::new();
    let start = START.get_or_init(tokio::time::Instant::now);
    tokio::time::Instant::now()
        .duration_since(*start)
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

    /// Tokio's paused clock reads a few milliseconds of real start-up time short of the instant a
    /// timer fires, so the tests compare with a tolerance.
    fn near(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 50.0,
            "{actual} is not close to {expected}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_cancelled_before_the_wait_resolves_without_passing_time() {
        let cancel = Cancel::new();
        cancel.cancel();
        cancel.cancelled().await;
        assert_eq!(cancel.sleep(1000).await, CANCELLED);
        near(now_ms(), 0.0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancel_during_the_wait_wakes_every_waiter() {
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
        near(now_ms(), 500.0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_child_stops_with_its_parent_but_not_the_other_way_round() {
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
        near(now_ms(), 100.0);

        let parent = Cancel::new();
        let child = Cancel::child(&parent);
        child.cancel();
        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled());
        assert_eq!(parent.sleep(1000).await, Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn the_clock_follows_tokio_time() {
        near(now_ms(), 0.0);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        near(now_ms(), 1500.0);
    }
}
