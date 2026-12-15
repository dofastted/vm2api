//! Bounded cluster SSH link readiness wait (`cluster-ready-wait.mjs`):
//! the leader opens its port only once the cluster node links are up (bounded).
//!
//! Right after a restart the first requests used to hit node slots whose SSH link / licence binding
//! was not ready yet (`license_crag_slot_sync_failed`, `cluster_slot_reconnecting`, `pool_exhausted`).
//! A HAProxy hold in front keeps retrying the connect meanwhile, so callers wait instead of failing.
//! A timeout only delays: the port opens anyway. With only local slots there is no link and the wait
//! ends at once. A standby never waits (it only answers `controller_standby`).
//!
//! Switch `KIN_CLUSTER_READY_WAIT_MS`: unset / blank / 0 / not a positive number = no wait;
//! a positive number = wait up to that many ms (capped at 600000).

use serde_json::{Value, json};
use vm2_core::EnvMap;

pub const MAX_WAIT_MS: u64 = 600_000;
pub const POLL_MS: u64 = 250;

/// `clusterReadyWaitMs(env)` with default 0 (off): blank after JS `trim()` = default,
/// else JS `Number(raw)` (hex / octal / binary literals, exponents, JS whitespace incl. U+FEFF),
/// positive and finite = `min(trunc(n), 600000)`, anything else 0.
pub fn cluster_ready_wait_ms(env: &EnvMap) -> u64 {
    use vm2_core::jscompat_local::{number::string_to_number, string::js_trim};
    let Some(raw) = env.get("KIN_CLUSTER_READY_WAIT_MS") else {
        return 0;
    };
    if js_trim(raw).is_empty() {
        return 0;
    }
    let n = string_to_number(raw);
    if n.is_finite() && n > 0.0 {
        (n.trunc() as u64).min(MAX_WAIT_MS)
    } else {
        0
    }
}

/// Convenience wrapper reading `KIN_CLUSTER_READY_WAIT_MS` from the current process environment.
pub fn cluster_ready_wait_ms_from_process() -> u64 {
    cluster_ready_wait_ms(&EnvMap::from_process())
}

/// The one `cluster-ready-wait` log line (`{event, ms, wait_ms, links}`).
pub fn line(ms: u64, wait_ms: u64, links: Value) -> Value {
    json!({ "event": "cluster-ready-wait", "ms": ms, "wait_ms": wait_ms, "links": links })
}
