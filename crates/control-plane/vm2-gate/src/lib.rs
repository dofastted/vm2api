//! vm2 review gate (plan.md R5): Node's `runProtocolIntercept` (intercept-gate.mjs:971) over
//! `evaluateProtocolInterceptRaw` (:500-833), wired from vm2-review (documents, distill, hard
//! rules, sensitive scanners, JEV client) and vm2-risk (stored refusals, cooldowns,
//! `commitProtocolBlock`).
//!
//! Entry point for the data plane: [`Gate::run`] (one review, all modes) with a
//! [`config::GateConfig`] snapshot and a [`request::GateRequest`]; [`ReviewGate`] is the object-safe
//! trait D3 calls at its pre-hop point and at the re-review points inside the failover loop.
//! Gemini series models never enter review ([`gemini_skips_review`]); `ag-*` models do.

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

/// gemini/pre-dispatch-bypass.mjs:18 `geminiSkipsPreDispatch(model)`: Google Gemini series ids
/// (bare `gemini-*`, any thinking-tier suffix) skip the gate; `ag-*` third-party models and every
/// Claude model are reviewed. Same rule as `vm2_gemini::model_ids::gemini_skips_pre_dispatch`.
pub fn gemini_skips_review(model: &str) -> bool {
    gemini_ids::is_gemini_series_id(model)
}

mod gemini_ids;

/// The object-safe review entry the data plane holds (`Arc<dyn ReviewGate>`).
pub trait ReviewGate: Send + Sync {
    /// One review (`runProtocolIntercept`). `cfg` is the settings snapshot current for this
    /// request; the decision is final (committed, stamped, stripped).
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
