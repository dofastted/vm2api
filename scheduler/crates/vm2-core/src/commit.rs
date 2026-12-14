//! Write results and cache invalidation. A repository write returns [`Committed<T>`]: the value as
//! stored plus the [`Invalidation`] to publish once the source of truth is updated (local L1 drop +
//! PG `NOTIFY vm2api_cache_invalidate`, same shape as Node `{ keys, prefixes }`). It is `#[must_use]`
//! so a caller cannot commit and forget to invalidate.

use std::sync::Arc;

/// One invalidation event (Node `{ keys, prefixes }`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use]
pub struct Invalidation {
    pub keys: Vec<String>,
    pub prefixes: Vec<String>,
}

impl Invalidation {
    pub fn none() -> Self {
        Self::default()
    }
    pub fn keys(keys: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            keys: keys.into_iter().map(Into::into).collect(),
            prefixes: Vec::new(),
        }
    }
    pub fn prefixes(prefixes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            keys: Vec::new(),
            prefixes: prefixes.into_iter().map(Into::into).collect(),
        }
    }
    pub fn merge(mut self, other: Invalidation) -> Self {
        for k in other.keys {
            if !self.keys.contains(&k) {
                self.keys.push(k);
            }
        }
        for p in other.prefixes {
            if !self.prefixes.contains(&p) {
                self.prefixes.push(p);
            }
        }
        self
    }
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.prefixes.is_empty()
    }
}

/// Where invalidations go (vm2-store implements it with its L1 + NOTIFY hub).
pub trait InvalidationSink: Send + Sync {
    fn publish(&self, inv: &Invalidation);
}

/// Sink for tests and for a vm2d without a store yet.
#[derive(Debug, Default)]
pub struct NoopInvalidation;

impl InvalidationSink for NoopInvalidation {
    fn publish(&self, _inv: &Invalidation) {}
}

/// A value whose write reached the source of truth, with what must be invalidated.
#[derive(Debug, Clone, PartialEq)]
#[must_use = "publish the invalidation (Committed::publish) after a successful write"]
pub struct Committed<T> {
    value: T,
    invalidation: Invalidation,
}

impl<T> Committed<T> {
    pub fn new(value: T, invalidation: Invalidation) -> Self {
        Self {
            value,
            invalidation,
        }
    }

    pub fn value(&self) -> &T {
        &self.value
    }

    pub fn invalidation(&self) -> &Invalidation {
        &self.invalidation
    }

    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Committed<U> {
        Committed {
            value: f(self.value),
            invalidation: self.invalidation,
        }
    }

    /// Publish and hand back the value.
    pub fn publish(self, sink: &dyn InvalidationSink) -> T {
        if !self.invalidation.is_empty() {
            sink.publish(&self.invalidation);
        }
        self.value
    }

    pub fn into_parts(self) -> (T, Invalidation) {
        (self.value, self.invalidation)
    }
}

pub type SharedSink = Arc<dyn InvalidationSink>;
