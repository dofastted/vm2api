pub mod a_jev_helper;
pub mod config;
pub mod decision;
pub mod evaluate;
pub mod glue;
pub mod passed;
pub mod pre_dispatch;
pub mod request;
pub mod run;
pub mod usage_sink;

pub use config::GateConfig;
pub use decision::{Action, Decision, to_gate_decision};
pub use request::{ClassifierPurpose, GateRequest, Guards};
pub use run::{CpuRunner, Gate, GateClock, GateOutcome, InlineCpu, Judge};

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// Bare `gemini-*` models skip the gate; `ag-*` and Claude models are reviewed.
pub fn gemini_skips_review(model: &str) -> bool {
    gemini_ids::is_gemini_series_id(model)
}

mod gemini_ids;

pub trait ReviewGate: Send + Sync {
    fn review<'a>(
        &'a self,
        cfg: &'a Arc<GateConfig>,
        req: &'a Arc<GateRequest>,
    ) -> Pin<Box<dyn Future<Output = GateOutcome> + Send + 'a>>;
}

impl ReviewGate for Gate {
    fn review<'a>(
        &'a self,
        cfg: &'a Arc<GateConfig>,
        req: &'a Arc<GateRequest>,
    ) -> Pin<Box<dyn Future<Output = GateOutcome> + Send + 'a>> {
        Box::pin(self.run(cfg, req))
    }
}
