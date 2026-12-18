//! Clocks for repositories and the Asia/Shanghai usage day. The ISO formatting/parsing itself
//! (`toISOString` / `Date.parse`) lives in [`crate::jscompat_local`].

use crate::jscompat_local::{iso_from_ms, parse_date_ms, try_iso_from_ms};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

/// Wall-clock milliseconds since the Unix epoch (`Date.now()`).
pub fn system_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `shanghaiUsageDay(iso)` (`src/lib/protocol/jev-usage.mjs:75`): the Asia/Shanghai calendar
/// day of an ISO instant. `None` where Node throws (unparseable input).
pub fn shanghai_usage_day(iso: &str) -> Option<String> {
    let ms = parse_date_ms(iso)?;
    try_iso_from_ms(ms + 8 * 3_600_000).map(|s| s[..10].to_string())
}

/// Source of "now" for repositories (`Date.now()` in Node). Tests swap in [`ManualClock`].
pub trait Clock: Send + Sync + 'static {
    fn now_ms(&self) -> i64;
    fn now_iso(&self) -> String {
        iso_from_ms(self.now_ms())
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        system_now_ms()
    }
}

/// Settable clock for deterministic tests and golden replays.
#[derive(Debug, Default)]
pub struct ManualClock(AtomicI64);

impl ManualClock {
    pub fn new(ms: i64) -> Arc<Self> {
        Arc::new(Self(AtomicI64::new(ms)))
    }
    pub fn set(&self, ms: i64) {
        self.0.store(ms, Ordering::SeqCst);
    }
    pub fn advance(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

pub type SharedClock = Arc<dyn Clock>;
