use std::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepLimit {
    pub base: u64,
    pub per_unit: u64,
}

impl StepLimit {
    pub const fn new(base: u64, per_unit: u64) -> Self {
        Self { base, per_unit }
    }

    pub fn for_len(self, len: usize) -> u64 {
        self.base
            .saturating_add(self.per_unit.saturating_mul(len as u64))
    }
}

pub const RULE_STEP_LIMIT: StepLimit = StepLimit::new(5_000_000, 10_000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepLimitExceeded {
    pub steps: u64,
}

impl std::fmt::Display for StepLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "regex step budget exceeded after {} steps", self.steps)
    }
}

impl std::error::Error for StepLimitExceeded {}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StepStats {
    pub searches: u64,
    pub total_steps: u64,
    pub max_steps: u64,
    pub max_steps_len: usize,
    pub max_per_unit: f64,
    pub max_small: u64,
    pub exceeded: u64,
}

thread_local! {
    static LIMIT: Cell<Option<StepLimit>> = const { Cell::new(None) };
    static TRIPPED: Cell<bool> = const { Cell::new(false) };
    static STATS: Cell<Option<StepStats>> = const { Cell::new(None) };
}

/// Thread-local regex step budget; an inner trip also poisons the outer scope.
pub fn with_step_limit<R>(limit: StepLimit, f: impl FnOnce() -> R) -> Result<R, StepLimitExceeded> {
    let previous = LIMIT.replace(Some(limit));
    let was_tripped = TRIPPED.replace(false);
    struct Restore(Option<StepLimit>, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            let inner = TRIPPED.get();
            LIMIT.set(self.0);
            TRIPPED.set(self.1 || (inner && self.0.is_some()));
        }
    }
    let guard = Restore(previous, was_tripped);
    let out = f();
    let tripped = TRIPPED.get();
    drop(guard);
    if tripped {
        Err(StepLimitExceeded { steps: 0 })
    } else {
        Ok(out)
    }
}

pub fn with_step_stats<R>(f: impl FnOnce() -> R) -> (R, StepStats) {
    let previous = STATS.replace(Some(StepStats::default()));
    let out = f();
    let stats = STATS.replace(previous).unwrap_or_default();
    (out, stats)
}

pub(super) fn current() -> Option<StepLimit> {
    LIMIT.get()
}

pub(super) fn tripped() -> bool {
    LIMIT.get().is_some() && TRIPPED.get()
}

pub(super) fn record(steps: u64, len: usize, exceeded: bool, scoped: bool) {
    if exceeded && scoped && LIMIT.get().is_some() {
        TRIPPED.set(true);
    }
    if let Some(mut s) = STATS.get() {
        s.searches += 1;
        s.total_steps += steps;
        if steps > s.max_steps {
            s.max_steps = steps;
            s.max_steps_len = len;
        }
        if len >= 1000 {
            s.max_per_unit = s.max_per_unit.max(steps as f64 / len as f64);
        } else {
            s.max_small = s.max_small.max(steps);
        }
        s.exceeded += u64::from(exceeded);
        STATS.set(Some(s));
    }
}
