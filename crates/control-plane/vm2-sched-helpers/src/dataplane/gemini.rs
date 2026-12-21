//! scheduler-runtime.mjs `geminiQuotaExhaustedFromExplain`, lifted out of vm2-gemini
//! `dispatch` so the control plane can classify a Gemini pool-exhausted explain without vm2-gemini.

use scheduler_proto::{DecisionExplain, ExcludeReason};

/// Exclusions that say nothing about whether a Gemini account could serve this request
/// (it is not in this pool / key scope / tenant, not configured, or never offered the model).
/// They neither prove nor disprove pool-wide quota exhaustion and are ignored.
pub fn is_structural_exclusion(reason: ExcludeReason) -> bool {
    use ExcludeReason as R;
    matches!(
        reason,
        R::MemberDisabled
            | R::NodeMissing
            | R::NodeDisabled
            | R::KeyScopeFiltered
            | R::TenantMismatch
            | R::ModelUnsupported
            | R::CapabilityMismatch
            | R::CrossPromptFallbackBlocked
            | R::InactiveHours
    )
}

/// `geminiQuotaExhaustedFromExplain(explain, req)`: nothing ranked, and every excluded Gemini node
/// that could otherwise serve the request is `quota_exhausted` (at least one). Any other exclusion
/// (cooldown / transient ban / circuit / timeout, capacity, RPM, memory pressure, not schedulable,
/// kernel busy, request-local `explicit_exclude`, ...) means the pool is unavailable for another
/// reason, so the caller reports `pool_unavailable` instead of "account quota exhausted".
/// (`req` only decides "is this a Gemini request"; callers pass Gemini explains only.)
pub fn gemini_quota_exhausted_from_explain(explain: &DecisionExplain) -> bool {
    if !explain.order.is_empty() || explain.excluded.is_empty() {
        return false;
    }
    let gemini = |n: &str| n.is_empty() || n.starts_with("gemini_env:");
    let mut any_quota = false;
    for e in explain.excluded.iter().filter(|e| gemini(&e.node)) {
        if e.reason == ExcludeReason::QuotaExhausted {
            any_quota = true;
        } else if !is_structural_exclusion(e.reason) {
            return false;
        }
    }
    any_quota
}

#[cfg(test)]
mod tests {
    use super::*;
    use scheduler_proto::ExcludedEntry;

    fn explain(excluded: &[(&str, ExcludeReason)]) -> DecisionExplain {
        DecisionExplain {
            excluded: excluded
                .iter()
                .map(|(node, reason)| ExcludedEntry {
                    pool_id: "p".into(),
                    node: (*node).into(),
                    reason: *reason,
                    detail: String::new(),
                    transient_ban: None,
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn quota_exhausted_only_when_every_eligible_gemini_node_is_quota_exhausted() {
        use ExcludeReason as R;
        // All eligible accounts out of quota (structural exclusions ignored).
        assert!(gemini_quota_exhausted_from_explain(&explain(&[
            ("gemini_env:a", R::QuotaExhausted),
            ("gemini_env:b", R::QuotaExhausted),
            ("gemini_env:c", R::ModelUnsupported),
            ("claude_vm:x", R::NodeCooldown),
        ])));
        // One real 429 account + one account unavailable for any other reason: not quota.
        for other in [
            R::NodeCooldown,
            R::ModelCooldown,
            R::CapacityFull,
            R::RpmExceeded,
            R::MemoryPressure,
            R::NotSchedulable,
            R::ExplicitExclude,
            R::ProxyNotReady,
            R::LicenseInvalid,
            R::PermanentUnschedulable,
            R::NewSessionBlocked,
            R::SubagentLimitExceeded,
        ] {
            assert!(
                !gemini_quota_exhausted_from_explain(&explain(&[
                    ("gemini_env:a", R::QuotaExhausted),
                    ("gemini_env:b", other),
                ])),
                "{other:?} must not be reported as quota exhausted"
            );
        }
        assert!(!gemini_quota_exhausted_from_explain(&explain(&[])));
        assert!(!gemini_quota_exhausted_from_explain(&explain(&[(
            "gemini_env:a",
            R::ModelUnsupported
        )])));
    }
}
