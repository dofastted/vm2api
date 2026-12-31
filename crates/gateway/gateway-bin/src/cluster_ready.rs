use serde_json::{Value, json};
use vm2_core::EnvMap;

pub const MAX_WAIT_MS: u64 = 600_000;
pub const POLL_MS: u64 = 250;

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

pub fn cluster_ready_wait_ms_from_process() -> u64 {
    cluster_ready_wait_ms(&EnvMap::from_process())
}

pub fn line(ms: u64, wait_ms: u64, links: Value) -> Value {
    json!({ "event": "cluster-ready-wait", "ms": ms, "wait_ms": wait_ms, "links": links })
}
