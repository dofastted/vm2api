//! scheduler-runtime.mjs:1589 `geminiQuotaExhaustedFromExplain`, lifted out of vm2-gemini
//! `dispatch` so the control plane can classify a Gemini pool-exhausted explain without vm2-gemini.

use scheduler_proto::{DecisionExplain, ExcludeReason};

/// `geminiQuotaExhaustedFromExplain(explain, req)`: nothing ranked, and among the excluded Gemini
/// nodes no other temporary block (node / model cooldown, full, RPM) and at least one
/// `quota_exhausted`. (`req` only decides "is this a Gemini request"; callers pass Gemini
/// explains only.)
pub fn gemini_quota_exhausted_from_explain(explain: &DecisionExplain) -> bool {
    use ExcludeReason as R;
    if !explain.order.is_empty() || explain.excluded.is_empty() {
        return false;
    }
    let gemini = |n: &str| n.is_empty() || n.starts_with("gemini_env:");
    let other_temp = explain.excluded.iter().any(|e| {
        gemini(&e.node)
            && matches!(
                e.reason,
                R::NodeCooldown | R::ModelCooldown | R::CapacityFull | R::RpmExceeded
            )
    });
    !other_temp
        && explain
            .excluded
            .iter()
            .any(|e| gemini(&e.node) && e.reason == R::QuotaExhausted)
}
