//! R2: what an expired 30s transient ban (Timeout / Server5xx) does next — design §13.2 and
//! ted's decisions on Q1 / Q2 (task `12-12-scheduler-rust-redesign`, design.md「决定」).
//!
//! - `enforce` (the default): only Account-scoped credential-health findings count; model and
//!   quota-group findings never keep a whole node banned.
//!   - no Account finding -> release;
//!   - `Recovery::UserAction` / `Recovery::Manual` -> held (not released);
//!   - `Recovery::Auto { until_ms }` -> wait until `until_ms`;
//!   - `Recovery::Probe` -> half-open: one real request probes the node (Q1 = B). The probe
//!     still passes every other gate (e.g. a `ban_suspected` / `auth_error` cooldown keeps it
//!     out until that cooldown ends).
//! - `off` / `shadow`: the minimal fallback ted asked for (Q2) — invalid account or permanent
//!   ban -> held; a live node cooldown or quota park -> wait until it ends; anything else ->
//!   release.
//!
//! Pure functions; `SchedulerEngine::resolve_transient_ban` applies the decision.

use crate::admission::{
    is_hard_non_quota_park_reason, is_node_state_account_invalid, temp_park_until_live,
};
use crate::node_state::NodeMutable;
use credential_health::{Finding, Recovery, Scope, Verdict};
use scheduler_proto::BackendNodeConfig;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BanExpiryDecision {
    Release,
    /// Keep the node unavailable until `until_ms`, then resolve again.
    WaitUntil {
        until_ms: u64,
        reason: &'static str,
    },
    HalfOpen,
    Held(&'static str),
}

/// `enforce`: decide from the node's credential-health verdict (Account scope only).
pub fn decide_enforce(verdict: Option<&Verdict>, now_ms: u64) -> BanExpiryDecision {
    match verdict {
        Some(v) => decide_enforce_findings(&v.findings, now_ms),
        None => BanExpiryDecision::Release,
    }
}

/// `enforce` core: a held finding wins over a wait, a wait over a probe, a probe over release.
pub fn decide_enforce_findings(findings: &[Finding], now_ms: u64) -> BanExpiryDecision {
    let mut wait: Option<(u64, &'static str)> = None;
    let mut probe = false;
    let mut note_wait = |until_ms: u64, reason: &'static str| {
        if until_ms > now_ms && wait.is_none_or(|(prev, _)| until_ms > prev) {
            wait = Some((until_ms, reason));
        }
    };
    for f in findings.iter().filter(|f| f.scope == Scope::Account) {
        match f.recovery {
            Recovery::UserAction { .. } => return BanExpiryDecision::Held("user_action"),
            Recovery::Manual => return BanExpiryDecision::Held("manual"),
            Recovery::Auto { until_ms } => note_wait(until_ms, "credential_auto"),
            Recovery::Probe { .. } => probe = true,
        }
    }
    match wait {
        Some((until_ms, reason)) => BanExpiryDecision::WaitUntil { until_ms, reason },
        None if probe => BanExpiryDecision::HalfOpen,
        None => BanExpiryDecision::Release,
    }
}

/// `off` / `shadow`: decide from the scheduler's own state (Q2 minimal fallback).
pub fn decide_fallback(
    st: &NodeMutable,
    node_cfg: Option<&BackendNodeConfig>,
    now_ms: u64,
) -> BanExpiryDecision {
    if is_node_state_account_invalid(st) {
        return BanExpiryDecision::Held("account_invalid");
    }
    let mut wait: Option<(u64, &'static str)> = None;
    if st.node_cooldown_until_ms > now_ms {
        wait = Some((st.node_cooldown_until_ms, "node_cooldown"));
    }
    if let Some((park_until, park_reason)) = temp_park_until_live(st, node_cfg, now_ms) {
        if !is_hard_non_quota_park_reason(park_reason) && wait.is_none_or(|(w, _)| park_until > w) {
            wait = Some((park_until, "quota_park"));
        }
    }
    match wait {
        Some((until_ms, reason)) => BanExpiryDecision::WaitUntil { until_ms, reason },
        None => BanExpiryDecision::Release,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compact_str::CompactString;
    use credential_health::{Axis, ReasonCode, Severity, UserAction};

    const NOW: u64 = 1_000_000;

    fn finding(scope: Scope, recovery: Recovery) -> Finding {
        Finding {
            axis: Axis::Path,
            code: ReasonCode::Timeout,
            severity: Severity::Temporary,
            scope,
            since: NOW - 1,
            recovery,
            evidence: vec![],
            http_status: None,
            message: None,
            action_url: None,
            strikes: None,
        }
    }

    fn probe() -> Recovery {
        Recovery::Probe {
            next_probe_at_ms: NOW,
        }
    }

    #[test]
    fn enforce_without_account_findings_releases() {
        assert_eq!(decide_enforce(None, NOW), BanExpiryDecision::Release);
        assert_eq!(
            decide_enforce_findings(&[], NOW),
            BanExpiryDecision::Release
        );
        // Model / quota-group findings never keep the whole node banned (Q2).
        let scoped = [
            finding(Scope::Model("m".into()), Recovery::Manual),
            finding(
                Scope::QuotaGroup("g".into()),
                Recovery::UserAction {
                    action: UserAction::Reauth,
                },
            ),
            finding(Scope::Model("m".into()), probe()),
            finding(
                Scope::QuotaGroup("g".into()),
                Recovery::Auto {
                    until_ms: NOW + 60_000,
                },
            ),
        ];
        assert_eq!(
            decide_enforce_findings(&scoped, NOW),
            BanExpiryDecision::Release
        );
    }

    #[test]
    fn enforce_user_action_and_manual_hold_the_ban() {
        let ua = [
            finding(Scope::Account, probe()),
            finding(
                Scope::Account,
                Recovery::UserAction {
                    action: UserAction::VerifyAccount,
                },
            ),
        ];
        assert_eq!(
            decide_enforce_findings(&ua, NOW),
            BanExpiryDecision::Held("user_action")
        );
        let manual = [
            finding(
                Scope::Account,
                Recovery::Auto {
                    until_ms: NOW + 5_000,
                },
            ),
            finding(Scope::Account, Recovery::Manual),
        ];
        assert_eq!(
            decide_enforce_findings(&manual, NOW),
            BanExpiryDecision::Held("manual")
        );
    }

    #[test]
    fn enforce_auto_waits_for_latest_until_and_beats_probe() {
        let f = [
            finding(Scope::Account, probe()),
            finding(
                Scope::Account,
                Recovery::Auto {
                    until_ms: NOW + 5_000,
                },
            ),
            finding(
                Scope::Account,
                Recovery::Auto {
                    until_ms: NOW + 9_000,
                },
            ),
            // An already-elapsed Auto recovery does not extend the ban.
            finding(Scope::Account, Recovery::Auto { until_ms: NOW }),
        ];
        assert_eq!(
            decide_enforce_findings(&f, NOW),
            BanExpiryDecision::WaitUntil {
                until_ms: NOW + 9_000,
                reason: "credential_auto"
            }
        );
        let elapsed = [finding(Scope::Account, Recovery::Auto { until_ms: NOW })];
        assert_eq!(
            decide_enforce_findings(&elapsed, NOW),
            BanExpiryDecision::Release
        );
    }

    #[test]
    fn enforce_account_probe_half_opens() {
        assert_eq!(
            decide_enforce_findings(&[finding(Scope::Account, probe())], NOW),
            BanExpiryDecision::HalfOpen
        );
    }

    #[test]
    fn fallback_holds_invalid_accounts_and_waits_for_cooldown_or_quota_park() {
        let clean = NodeMutable::default();
        assert_eq!(
            decide_fallback(&clean, None, NOW),
            BanExpiryDecision::Release
        );

        let perm = NodeMutable {
            permanent_unschedulable: true,
            ..Default::default()
        };
        assert_eq!(
            decide_fallback(&perm, None, NOW),
            BanExpiryDecision::Held("account_invalid")
        );

        let auth_dead = NodeMutable {
            schedulable: false,
            unschedulable_reason: Some(CompactString::const_new("auth_dead")),
            ..Default::default()
        };
        assert_eq!(
            decide_fallback(&auth_dead, None, NOW),
            BanExpiryDecision::Held("account_invalid")
        );

        let mut cooling = NodeMutable {
            node_cooldown_until_ms: NOW + 7_000,
            ..Default::default()
        };
        assert_eq!(
            decide_fallback(&cooling, None, NOW),
            BanExpiryDecision::WaitUntil {
                until_ms: NOW + 7_000,
                reason: "node_cooldown"
            }
        );
        // An elapsed cooldown does not hold the ban.
        cooling.node_cooldown_until_ms = NOW;
        assert_eq!(
            decide_fallback(&cooling, None, NOW),
            BanExpiryDecision::Release
        );

        let parked = NodeMutable {
            temp_park_live_authoritative: true,
            temp_unschedulable_until_ms: Some(NOW + 20_000),
            temp_unschedulable_reason: Some(CompactString::const_new("quota_5h_exhausted")),
            node_cooldown_until_ms: NOW + 7_000,
            ..Default::default()
        };
        assert_eq!(
            decide_fallback(&parked, None, NOW),
            BanExpiryDecision::WaitUntil {
                until_ms: NOW + 20_000,
                reason: "quota_park"
            }
        );

        // A hard non-quota park is not a quota wait (it is handled by its own gate).
        let hard = NodeMutable {
            temp_park_live_authoritative: true,
            temp_unschedulable_until_ms: Some(NOW + 20_000),
            temp_unschedulable_reason: Some(CompactString::const_new("auth_error")),
            ..Default::default()
        };
        assert_eq!(
            decide_fallback(&hard, None, NOW),
            BanExpiryDecision::Release
        );
    }
}
