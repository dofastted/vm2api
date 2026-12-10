use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Injectable monotonic millisecond clock for deterministic FSM, DNS TTL, relay idle,
/// and probe scheduling tests.
pub trait Clock: Send + Sync + 'static {
    fn now_ms(&self) -> u64;
}

static MONO_ANCHOR: OnceLock<(u64, Instant)> = OnceLock::new();

fn anchor() -> &'static (u64, Instant) {
    MONO_ANCHOR.get_or_init(|| {
        let wall_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        (wall_ms, Instant::now())
    })
}

/// Production millisecond clock anchored to wall epoch once at first read and advanced
/// strictly via monotonic `Instant::elapsed()`, preventing NTP jumps from tripping
/// `idle_close` on active streams or corrupting FSM / DNS TTL windows.
#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        let (origin_ms, origin_inst) = anchor();
        let elapsed_ms = u64::try_from(origin_inst.elapsed().as_millis()).unwrap_or(u64::MAX);
        origin_ms.saturating_add(elapsed_ms)
    }
}

/// Deterministic clock for unit tests.
#[derive(Debug)]
pub struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    pub fn new(initial_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(initial_ms),
        }
    }

    pub fn set_ms(&self, ms: u64) {
        self.now_ms.store(ms, Ordering::Release);
    }

    pub fn advance(&self, delta: Duration) {
        let delta_ms = u64::try_from(delta.as_millis()).unwrap_or(u64::MAX);
        self.now_ms.fetch_add(delta_ms, Ordering::AcqRel);
    }

    pub fn advance_ms(&self, delta_ms: u64) {
        self.now_ms.fetch_add(delta_ms, Ordering::AcqRel);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }
}

static JITTER_SEQ: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);

/// Apply symmetric ±`jitter_pct`% jitter using SplitMix64 (no external RNG crate).
pub fn jitter_ms(base_ms: u64, jitter_pct: u8) -> u64 {
    if base_ms == 0 || jitter_pct == 0 {
        return base_ms;
    }
    let pct = u64::from(jitter_pct.min(90));
    let span = base_ms.saturating_mul(pct) / 100;
    if span == 0 {
        return base_ms;
    }
    let mut z = JITTER_SEQ
        .fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed)
        .wrapping_add(u64::from(std::process::id()));
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    let width = span.saturating_mul(2).saturating_add(1);
    let offset = z % width;
    base_ms.saturating_sub(span).saturating_add(offset).max(1)
}
