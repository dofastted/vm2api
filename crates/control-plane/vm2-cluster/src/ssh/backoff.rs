//! Link timing constants and the reconnect backoff (`ssh-link.mjs:22-28`, `:49 backoffDelayMs`).

pub const KEEPALIVE_INTERVAL_MS: u64 = 10_000;
pub const KEEPALIVE_COUNT_MAX: usize = 6;
pub const READY_TIMEOUT_MS: u64 = 20_000;
pub const CHANNEL_OPEN_TIMEOUT_MS: u64 = 15_000;
pub const DISCONNECT_GRACE_MS: u64 = 2_000;
pub const BACKOFF_BASE_MS: f64 = 1_000.0;
pub const BACKOFF_MAX_MS: f64 = 60_000.0;

/// Delay before retry `attempt` (0-based), ±20% jitter: `round(min(60s, 1s·2^attempt) · (0.8 + 0.4·rand))`.
pub fn backoff_delay_ms(attempt: i64, rand: f64) -> i64 {
    let exp = attempt.max(0) as f64;
    let base = BACKOFF_MAX_MS.min(BACKOFF_BASE_MS * 2f64.powf(exp));
    js_round(base * (0.8 + 0.4 * rand)) as i64
}

/// `Math.round` (halves toward +∞).
pub fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}
