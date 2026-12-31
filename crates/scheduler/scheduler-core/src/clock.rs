use std::fmt::Debug;
use std::sync::atomic::{AtomicU64, Ordering};

pub trait Clock: Send + Sync + Debug {
    fn now_ms(&self) -> u64;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    #[inline]
    fn now_ms(&self) -> u64 {
        crate::now_ms()
    }
}

#[derive(Debug)]
pub struct ManualClock {
    now: AtomicU64,
}

impl ManualClock {
    pub fn new(initial_ms: u64) -> Self {
        Self {
            now: AtomicU64::new(initial_ms),
        }
    }

    #[inline]
    pub fn set(&self, ms: u64) {
        self.now.store(ms, Ordering::Release);
    }

    #[inline]
    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        let prev = self.now.fetch_add(delta_ms, Ordering::AcqRel);
        prev.saturating_add(delta_ms)
    }

    #[inline]
    pub fn current_ms(&self) -> u64 {
        self.now.load(Ordering::Acquire)
    }
}

impl Clock for ManualClock {
    #[inline]
    fn now_ms(&self) -> u64 {
        self.current_ms()
    }
}
