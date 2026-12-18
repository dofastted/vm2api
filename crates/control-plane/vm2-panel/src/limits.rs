//! In-process throttles.
//!
//! * [`LoginGuard`] — port of `src/lib/admin/login-guard.mjs` (whole file): per-IP bucket
//!   (8, refilled 8/min), per IP+username bucket (5 per 15 min), 20 consecutive failures lock
//!   the IP for 5 minutes, success clears the streak.
//! * [`RateLimiter`] — port of `createRateLimiter` (`src/lib/core/security.mjs:63-96`), used as
//!   `allowRate('panel:<user>')` (`KIN_RATE_CAP` / `KIN_RATE_REFILL`).
//!
//! Both take the current time in milliseconds so tests can drive a fake clock.

use crate::jscompat_local::{js_slice_utf16, js_trim};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug)]
pub struct BucketLimit {
    pub capacity: f64,
    pub refill_per_sec: f64,
}

pub const LOGIN_IP_LIMIT: BucketLimit = BucketLimit {
    capacity: 8.0,
    refill_per_sec: 8.0 / 60.0,
};
pub const LOGIN_USER_LIMIT: BucketLimit = BucketLimit {
    capacity: 5.0,
    refill_per_sec: 5.0 / 900.0,
};
pub const LOGIN_LOCK_FAILURES: u32 = 20;
pub const LOGIN_LOCK_MS: i64 = 5 * 60 * 1000;

#[derive(Clone, Copy, Debug)]
struct Row {
    tokens: f64,
    updated: i64,
}

#[derive(Debug)]
struct Bucket {
    limit: BucketLimit,
    rows: HashMap<String, Row>,
}

impl Bucket {
    fn new(limit: BucketLimit) -> Self {
        Self {
            limit,
            rows: HashMap::new(),
        }
    }

    fn take(&mut self, key: String, t: i64) -> bool {
        let limit = self.limit;
        // Memory bound (DIFFERENCES.md #4): a row that has refilled to capacity behaves exactly like
        // an absent row, so dropping those changes nothing observable. Node never prunes them.
        if self.rows.len() >= 16_384 && !self.rows.contains_key(&key) {
            self.rows.retain(|_, row| {
                row.tokens + ((t - row.updated) as f64 / 1000.0) * limit.refill_per_sec
                    < limit.capacity
            });
        }
        let row = self.rows.entry(key).or_insert(Row {
            tokens: limit.capacity,
            updated: t,
        });
        row.tokens = limit
            .capacity
            .min(row.tokens + ((t - row.updated) as f64 / 1000.0) * limit.refill_per_sec);
        row.updated = t;
        if row.tokens < 1.0 {
            return false;
        }
        row.tokens -= 1.0;
        true
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Streak {
    failures: u32,
    locked_until: i64,
}

/// Outcome of [`LoginGuard::check`]: `{ ok: true }` or `{ ok: false, reason, retryAfter }`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LoginGate {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(rename = "retryAfter", skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<i64>,
}

impl LoginGate {
    fn pass() -> Self {
        Self {
            ok: true,
            reason: None,
            retry_after: None,
        }
    }

    fn block(reason: &'static str, retry_after: i64) -> Self {
        Self {
            ok: false,
            reason: Some(reason),
            retry_after: Some(retry_after),
        }
    }
}

#[derive(Debug)]
struct GuardState {
    ip: Bucket,
    user: Bucket,
    streaks: HashMap<String, Streak>,
}

/// `createLoginGuard()`.
#[derive(Debug)]
pub struct LoginGuard {
    state: Mutex<GuardState>,
}

impl Default for LoginGuard {
    fn default() -> Self {
        Self::new()
    }
}

fn ceil_div_1000(ms: i64) -> i64 {
    (ms as f64 / 1000.0).ceil() as i64
}

impl LoginGuard {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(GuardState {
                ip: Bucket::new(LOGIN_IP_LIMIT),
                user: Bucket::new(LOGIN_USER_LIMIT),
                streaks: HashMap::new(),
            }),
        }
    }

    /// `check({ ip, username })`.
    pub fn check(&self, ip: &str, username: &str, t: i64) -> LoginGate {
        let mut st = self.state.lock();
        if let Some(row) = st.streaks.get(ip) {
            if row.locked_until != 0 && row.locked_until > t {
                return LoginGate::block("locked", ceil_div_1000(row.locked_until - t));
            }
        }
        if st.streaks.len() >= 2048 {
            st.streaks.retain(|_, row| {
                !(row.failures == 0 && (row.locked_until == 0 || row.locked_until <= t))
            });
        }
        let user = js_slice_utf16(&js_trim(username).to_lowercase(), 128).to_owned();
        if !st.ip.take(format!("ip:{ip}"), t) {
            return LoginGate::block("ip_rate", 60);
        }
        if !user.is_empty() && !st.user.take(format!("user:{ip}:{user}"), t) {
            return LoginGate::block("user_rate", 900);
        }
        LoginGate::pass()
    }

    /// `fail({ ip })`: returns the lockout in seconds when it just tripped, else 0.
    pub fn fail(&self, ip: &str, t: i64) -> i64 {
        let mut st = self.state.lock();
        let row = st.streaks.entry(ip.to_owned()).or_default();
        row.failures += 1;
        if row.failures >= LOGIN_LOCK_FAILURES {
            row.locked_until = t + LOGIN_LOCK_MS;
            row.failures = 0;
            return ceil_div_1000(LOGIN_LOCK_MS);
        }
        0
    }

    /// `success({ ip })`.
    pub fn success(&self, ip: &str) {
        self.state.lock().streaks.remove(ip);
    }
}

const MAX_RATE_LIMIT_BUCKETS: usize = 10_000;

/// Buckets keyed by name, each with its insertion sequence (JS `Map` order), plus the next sequence.
type Buckets = (HashMap<String, (Row, u64)>, u64);

/// `createRateLimiter({ capacity, refillPerSec, maxKeys })`; non-positive capacity or refill disables it.
#[derive(Debug)]
pub struct RateLimiter {
    capacity: f64,
    refill_per_sec: f64,
    max_keys: usize,
    // Insertion-ordered so eviction drops the oldest key like a JS Map.
    buckets: Mutex<Buckets>,
}

impl RateLimiter {
    pub fn new(capacity: f64, refill_per_sec: f64, max_keys: Option<usize>) -> Self {
        Self {
            capacity,
            refill_per_sec,
            max_keys: max_keys
                .filter(|k| *k > 0)
                .unwrap_or(MAX_RATE_LIMIT_BUCKETS),
            buckets: Mutex::new((HashMap::new(), 0)),
        }
    }

    fn disabled(&self) -> bool {
        // JS `!(capacity > 0) || !(refillPerSec > 0)`: NaN also disables.
        let positive = |v: f64| v.partial_cmp(&0.0) == Some(std::cmp::Ordering::Greater);
        !positive(self.capacity) || !positive(self.refill_per_sec)
    }

    /// `allow(key)` at time `now` (ms).
    pub fn allow(&self, key: &str, now: i64) -> bool {
        if self.disabled() {
            return true;
        }
        let mut guard = self.buckets.lock();
        let (map, seq) = &mut *guard;
        if !map.contains_key(key) {
            if map.len() >= self.max_keys {
                let (cap, refill) = (self.capacity, self.refill_per_sec);
                map.retain(|_, (row, _)| {
                    row.tokens + ((now - row.updated) as f64 / 1000.0) * refill < cap
                });
                while map.len() >= self.max_keys {
                    let Some(oldest) = map
                        .iter()
                        .min_by_key(|(_, (_, s))| *s)
                        .map(|(k, _)| k.clone())
                    else {
                        break;
                    };
                    map.remove(&oldest);
                }
            }
            *seq += 1;
            map.insert(
                key.to_owned(),
                (
                    Row {
                        tokens: self.capacity,
                        updated: now,
                    },
                    *seq,
                ),
            );
        }
        let (row, _) = map.get_mut(key).expect("bucket just inserted");
        let elapsed = (now - row.updated) as f64 / 1000.0;
        row.tokens = self
            .capacity
            .min(row.tokens + elapsed * self.refill_per_sec);
        row.updated = now;
        if row.tokens < 1.0 {
            return false;
        }
        row.tokens -= 1.0;
        true
    }
}
