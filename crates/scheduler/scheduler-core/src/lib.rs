pub mod account_cap;
pub mod admission;
pub mod affinity;
pub mod clock;
pub mod codex_prefill;
pub mod daily_gate;
pub mod daily_image_gate;
pub mod delta;
pub mod engine;
pub mod events;
pub mod execution;
pub mod health;
pub mod health_shadow;
pub mod idle_first;
pub mod lease;
pub mod node_state;
pub mod pool_queue;
pub mod quality_stats;
pub mod risk_guards;
pub mod session_gate;
pub mod snapshot;
pub mod tier_rank;
pub mod transient_ban;
pub mod ttft_shadow;

pub use clock::{Clock, ManualClock, SystemClock};
pub use engine::{
    EngineOptions, ExistingNodeAugment, SchedulerEngine, SubnetCascadeConfig, SubnetCascadeOutcome,
};
pub use session_gate::{GateHoldGuard, GateToken, SessionGateTable};

use std::time::{SystemTime, UNIX_EPOCH};

#[inline]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
