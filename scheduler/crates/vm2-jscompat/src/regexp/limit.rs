//! Backtracking step budget (catastrophic-backtracking guard).
//!
//! V8 has no step limit: a pathological rule such as `(a+)+b` on a long run of `a` keeps a Node
//! process busy for minutes. Here every search (one `exec` from `lastIndex` to a match or the end
//! of the input) counts executed instructions plus characters scanned by single-character loops,
//! and inside [`with_step_limit`] it stops once the budget for the input length is spent. The
//! scope then fails: the search reports no match, every later search in the same scope fails
//! immediately, and [`with_step_limit`] returns [`StepLimitExceeded`], which the review maps to
//! "review unavailable" (DIFFERENCES.md D5). Outside a scope there is no limit (V8 behaviour).
//!
//! The scope is thread-local: code run on another thread inside the closure is not covered.

use std::cell::Cell;

/// A step budget that grows with the input: `base + per_unit * input_len` per search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepLimit {
    pub base: u64,
    pub per_unit: u64,
}

impl StepLimit {
    pub const fn new(base: u64, per_unit: u64) -> Self {
        Self { base, per_unit }
    }

    /// The budget for one search over an input of `len` UTF-16 units.
    pub fn for_len(self, len: usize) -> u64 {
        self.base
            .saturating_add(self.per_unit.saturating_mul(len as u64))
    }
}

/// The budget for review rules (hard rules, distill patterns, the review's own regexes):
/// `base + per_unit * len` steps per search. Measured (vm2-review `tests/regex_steps.rs`, 40
/// synthetic requests of 1k–1M units, production rules run locally): most steps of a search over
/// < 1000 units 28,984; highest rate over ≥ 1000 units 31.4 steps/unit; largest search 199,020.
/// `base` is 173× and `per_unit` 319× those (vm2-review DIFFERENCES.md D5).
pub const RULE_STEP_LIMIT: StepLimit = StepLimit::new(5_000_000, 10_000);

/// A search ran out of steps (the scope's budget, or an explicit one).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepLimitExceeded {
    /// Steps taken by the failing search when it stopped (0: the scope was already poisoned).
    pub steps: u64,
}

impl std::fmt::Display for StepLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "regex step budget exceeded after {} steps", self.steps)
    }
}

impl std::error::Error for StepLimitExceeded {}

/// Step statistics of the searches run inside [`with_step_stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StepStats {
    pub searches: u64,
    pub total_steps: u64,
    /// Most steps of one search.
    pub max_steps: u64,
    /// Input length of that search.
    pub max_steps_len: usize,
    /// Highest `steps / len` of a search over at least 1000 units.
    pub max_per_unit: f64,
    /// Most steps of one search over fewer than 1000 units.
    pub max_small: u64,
    pub exceeded: u64,
}

thread_local! {
    static LIMIT: Cell<Option<StepLimit>> = const { Cell::new(None) };
    static TRIPPED: Cell<bool> = const { Cell::new(false) };
    static STATS: Cell<Option<StepStats>> = const { Cell::new(None) };
}

/// Run `f` with every regex search on this thread limited to `limit` steps. Returns
/// `Err(StepLimitExceeded)` when any search ran out (its result and every later result inside the
/// scope were "no match"). Nested scopes use the innermost limit; an inner trip also fails the
/// outer scope.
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

/// Run `f` and collect step statistics of every search on this thread (no limit implied).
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

/// Account one search. `scoped`: the search used the scope's budget (an explicit per-call budget
/// does not poison the scope).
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
