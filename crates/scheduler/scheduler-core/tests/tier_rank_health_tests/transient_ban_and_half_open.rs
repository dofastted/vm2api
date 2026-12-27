//! R1/R2 30s transient ban for Timeout/Server5xx, half-open probe gating, recovery-gated expiry, L1/L2 pin preservation, and single-node switch recovery wait.

use super::fixtures::{BAN_T0, boot_pool, member, node_cfg, release_err, release_ok, req};
use compact_str::CompactString;
use scheduler_core::node_state::TransientBanHold;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

// ---------------------------------------------------------------------------------------------
// R1 / R2: 30s transient ban for Timeout / Server5xx and its recovery-gated expiry
// (design §12-1 / §13.2; ted's Q1 = B half-open probe, Q2, Q3 = B).
// ---------------------------------------------------------------------------------------------

/// Two same-tier Claude nodes (`n1`, `n2`) in `p_ban` with a manual clock; no queueing so an
/// excluded node shows up as an immediate decision.
fn boot_ban_engine(
    mode: CredentialHealthMode,
) -> (Arc<SchedulerEngine>, Arc<scheduler_core::ManualClock>) {
    let clock = Arc::new(scheduler_core::ManualClock::new(BAN_T0));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("p_ban"),
                queue_wait_ms: 0,
                recovery_wait_ms: 0,
                members: vec![
                    member("claude_vm:n1", "n1", MemberRole::Active, 1),
                    member("claude_vm:n2", "n2", MemberRole::Active, 2),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg("claude_vm:n1", "n1", 8, 10, 4, 8),
                node_cfg("claude_vm:n2", "n2", 8, 10, 4, 8),
            ],
            credential_health: CredentialHealthPolicy {
                claude: mode,
                codex: mode,
                gemini: mode,
            },
            ..Default::default()
        },
        ..Default::default()
    });
    (eng, clock)
}

/// Admin-diagnostic request pinned to `node` (bypasses the ban, used to seed failures).
fn ban_pin_req(rid: &str, model: &str, node: &str) -> AcquireRequest {
    let mut r = req(rid, "p_ban", model, &format!("s_{rid}"));
    r.is_admin_diagnostic = true;
    r.pin_node_key = Some(CompactString::from(node));
    r
}

fn ban_req(rid: &str) -> AcquireRequest {
    req(rid, "p_ban", "claude-sonnet-4", &format!("s_{rid}"))
}

async fn seed_failure(
    eng: &SchedulerEngine,
    rid: &str,
    model: &str,
    node: &str,
    class: ErrorClass,
    status: u16,
    retry_after_sec: Option<u64>,
) {
    let l = eng.acquire(ban_pin_req(rid, model, node)).await.unwrap();
    assert_eq!(l.selected_node.node_key, node);
    release_err(eng, &l.lease_id, class, status, retry_after_sec);
}

fn excluded_detail(acq: &AcquireResponse, node: &str) -> Option<String> {
    acq.explain
        .excluded
        .iter()
        .find(|e| e.node == node)
        .map(|e| e.detail.clone())
}

/// Escalate `n1` to a node-level timeout ban: 3 consecutive pre-commit timeouts (Q3 = B: the
/// first two stay model-scoped with no ban).
async fn escalate_timeout_ban(eng: &SchedulerEngine) {
    for idx in 1..=3 {
        seed_failure(
            eng,
            &format!("to{idx}"),
            &format!("m{idx}"),
            "claude_vm:n1",
            ErrorClass::Timeout,
            504,
            None,
        )
        .await;
        let banned = eng.transient_ban_snapshot("claude_vm:n1").0 != 0;
        assert_eq!(
            banned,
            idx == 3,
            "only the node-level escalation bans (idx={idx})"
        );
    }
}

pub(super) async fn timeout_bans_node_30s_then_unbans_only_when_recovery_clear() {
    let (eng, clock) = boot_ban_engine(CredentialHealthMode::Enforce);
    escalate_timeout_ban(&eng).await;
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1"),
        (BAN_T0 + 30_000, Some(TransientBanCause::Timeout), None)
    );

    // Inside the window n1 is Unavailable: traffic goes to n2 and n1 is never ranked.
    let a = eng.acquire(ban_req("a")).await.unwrap();
    assert_eq!(a.selected_node.node_key, "claude_vm:n2");
    assert!(a.explain.order.iter().all(|o| o.node != "claude_vm:n1"));
    assert!(
        excluded_detail(&a, "claude_vm:n1")
            .is_some_and(|d| d.starts_with("transient_ban(cause=timeout,left_ms=30000"))
    );
    release_ok(&eng, &a.lease_id);

    clock.set(BAN_T0 + 29_999);
    eng.reap_expired();
    assert_eq!(eng.transient_ban_snapshot("claude_vm:n1").2, None);

    // Window over, but credential-health still holds the Account-scoped `upstream_timeout`
    // finding (`Recovery::Probe`): NOT released, the node turns half-open.
    clock.set(BAN_T0 + 30_000);
    eng.reap_expired();
    let (until, _, hold) = eng.transient_ban_snapshot("claude_vm:n1");
    assert_eq!(
        until,
        BAN_T0 + 30_000,
        "the ban is not released while a probe is pending"
    );
    assert_eq!(hold, Some(TransientBanHold::HalfOpen));

    // Even with healthy n2 in the same tier, one real request probes n1 (ranked first in its
    // own group); first-byte commit keeps the half-open ban until the turn finishes cleanly,
    // and `release(Ok)` releases the ban.
    let probe = eng.acquire(ban_req("probe")).await.unwrap();
    assert_eq!(probe.selected_node.node_key, "claude_vm:n1");
    eng.commit(CommitRequest {
        lease_id: probe.lease_id.clone(),
    });
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1"),
        (
            BAN_T0 + 30_000,
            Some(TransientBanCause::Timeout),
            Some(TransientBanHold::HalfOpen)
        ),
        "first-byte commit alone defers ban release until release(Ok)"
    );
    // The completed healthy turn releases the ban and clears the credential-health path finding,
    // so the next ban (a 5xx, which leaves no finding) is released as soon as its 30s window ends.
    release_ok(&eng, &probe.lease_id);
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1"),
        (0, None, None),
        "probe success releases the ban"
    );
    seed_failure(
        &eng,
        "s5",
        "m",
        "claude_vm:n1",
        ErrorClass::Server5xx,
        502,
        Some(0),
    )
    .await;
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1").0,
        BAN_T0 + 60_000
    );
    clock.set(BAN_T0 + 60_000);
    eng.reap_expired();
    assert_eq!(eng.transient_ban_snapshot("claude_vm:n1"), (0, None, None));
    let after = eng.acquire(ban_req("after")).await.unwrap();
    assert!(after.explain.order.iter().any(|o| o.node == "claude_vm:n1"));
    release_ok(&eng, &after.lease_id);
}

/// Bring `n1` to a half-open ban at `BAN_T0 + 30_000` (enforce, timeout escalation).
async fn half_open_n1(eng: &SchedulerEngine, clock: &scheduler_core::ManualClock) {
    escalate_timeout_ban(eng).await;
    clock.set(BAN_T0 + 30_000);
    eng.reap_expired();
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1").2,
        Some(TransientBanHold::HalfOpen)
    );
}

pub(super) async fn half_open_probe_admits_one_request_at_a_time_and_waits_1s_between_probes() {
    let (eng, clock) = boot_ban_engine(CredentialHealthMode::Enforce);
    half_open_n1(&eng, &clock).await;

    // Concurrent requests: exactly one probes n1, the rest go to n2.
    let p1 = eng.acquire(ban_req("p1")).await.unwrap();
    assert_eq!(p1.selected_node.node_key, "claude_vm:n1");
    for i in 0..3 {
        let other = eng.acquire(ban_req(&format!("c{i}"))).await.unwrap();
        assert_eq!(other.selected_node.node_key, "claude_vm:n2");
        assert!(
            excluded_detail(&other, "claude_vm:n1")
                .is_some_and(|d| d.contains("half_open,probe_in_flight")),
            "{:?}",
            other.explain.excluded
        );
        release_ok(&eng, &other.lease_id);
    }

    // A probe still in flight after the 1s spacing has passed keeps the node closed.
    clock.set(BAN_T0 + 31_500);
    let slow = eng.acquire(ban_req("slow")).await.unwrap();
    assert_eq!(slow.selected_node.node_key, "claude_vm:n2");
    assert!(excluded_detail(&slow, "claude_vm:n1").is_some_and(|d| d.contains("probe_in_flight")));
    release_ok(&eng, &slow.lease_id);

    // The probe ends inconclusively (aborted): the next probe may go (>= 1s since the last).
    eng.release(ReleaseRequest {
        lease_id: p1.lease_id,
        outcome: ReleaseOutcome::Aborted,
        ..Default::default()
    });
    let p2 = eng.acquire(ban_req("p2")).await.unwrap();
    assert_eq!(p2.selected_node.node_key, "claude_vm:n1");
    eng.release(ReleaseRequest {
        lease_id: p2.lease_id,
        outcome: ReleaseOutcome::Aborted,
        ..Default::default()
    });
    // ... but never sooner than 1s after the previous probe started.
    clock.set(BAN_T0 + 32_499);
    let early = eng.acquire(ban_req("early")).await.unwrap();
    assert_eq!(early.selected_node.node_key, "claude_vm:n2");
    assert!(
        excluded_detail(&early, "claude_vm:n1")
            .is_some_and(|d| d.contains("half_open,probe_throttled_ms=1"))
    );
    release_ok(&eng, &early.lease_id);

    clock.set(BAN_T0 + 32_500);
    let p3 = eng.acquire(ban_req("p3")).await.unwrap();
    assert_eq!(p3.selected_node.node_key, "claude_vm:n1");
    eng.commit(CommitRequest {
        lease_id: p3.lease_id.clone(),
    });
    release_ok(&eng, &p3.lease_id);
    assert_eq!(eng.transient_ban_snapshot("claude_vm:n1"), (0, None, None));
}

pub(super) async fn half_open_probe_failure_rebans_node_30s() {
    // (a) A Transport probe failure re-bans (Transport alone would only sink).
    let (eng, clock) = boot_ban_engine(CredentialHealthMode::Enforce);
    half_open_n1(&eng, &clock).await;
    let p = eng.acquire(ban_req("pa")).await.unwrap();
    assert_eq!(p.selected_node.node_key, "claude_vm:n1");
    release_err(&eng, &p.lease_id, ErrorClass::Transport, 502, Some(0));
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1"),
        (BAN_T0 + 60_000, Some(TransientBanCause::Timeout), None),
        "a failed probe bans the node for another 30s"
    );
    let next = eng.acquire(ban_req("na")).await.unwrap();
    assert_eq!(next.selected_node.node_key, "claude_vm:n2");
    release_ok(&eng, &next.lease_id);

    // (b) A pre-commit Timeout probe failure re-bans even while a committed healthy stream is in
    //     flight on the node (Q3's model-level staging does not apply to the probe). The stream
    //     is opened first; a model-level timeout leaves the Account probe finding, a 5xx bans.
    let (eng, clock) = boot_ban_engine(CredentialHealthMode::Enforce);
    let stream = eng
        .acquire(ban_pin_req("stream", "m_stream", "claude_vm:n1"))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: stream.lease_id.clone(),
    });
    seed_failure(
        &eng,
        "to_b",
        "m_t",
        "claude_vm:n1",
        ErrorClass::Timeout,
        504,
        None,
    )
    .await;
    assert_eq!(eng.transient_ban_snapshot("claude_vm:n1").0, 0);
    seed_failure(
        &eng,
        "s5_b",
        "m",
        "claude_vm:n1",
        ErrorClass::Server5xx,
        502,
        Some(0),
    )
    .await;
    clock.set(BAN_T0 + 30_000);
    eng.reap_expired();
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1").2,
        Some(TransientBanHold::HalfOpen)
    );
    let p = eng.acquire(ban_req("pb")).await.unwrap();
    assert_eq!(p.selected_node.node_key, "claude_vm:n1");
    release_err(&eng, &p.lease_id, ErrorClass::Timeout, 504, None);
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1"),
        (BAN_T0 + 60_000, Some(TransientBanCause::Server5xx), None)
    );
    release_ok(&eng, &stream.lease_id);
}

pub(super) async fn server5xx_ban_expiry_keeps_unavailable_while_cooldown_or_probe_pending() {
    let (eng, clock) = boot_ban_engine(CredentialHealthMode::Enforce);
    // n1: 5xx with Retry-After 90s -> 30s ban + 90s node cooldown, no credential finding.
    seed_failure(
        &eng,
        "s5a",
        "m",
        "claude_vm:n1",
        ErrorClass::Server5xx,
        503,
        Some(90),
    )
    .await;
    // n2: one model-level timeout (Account `upstream_timeout` finding, no ban), then a 5xx ban.
    seed_failure(
        &eng,
        "to_b",
        "m_t",
        "claude_vm:n2",
        ErrorClass::Timeout,
        504,
        None,
    )
    .await;
    assert_eq!(eng.transient_ban_snapshot("claude_vm:n2").0, 0);
    seed_failure(
        &eng,
        "s5b",
        "m",
        "claude_vm:n2",
        ErrorClass::Server5xx,
        502,
        Some(0),
    )
    .await;
    for n in ["claude_vm:n1", "claude_vm:n2"] {
        assert_eq!(
            eng.transient_ban_snapshot(n),
            (BAN_T0 + 30_000, Some(TransientBanCause::Server5xx), None)
        );
    }

    clock.set(BAN_T0 + 30_000);
    eng.reap_expired();
    // n1: no finding -> ban released, but its own 90s cooldown keeps it Unavailable.
    assert_eq!(eng.transient_ban_snapshot("claude_vm:n1"), (0, None, None));
    // n2: probe pending -> half-open (not released).
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n2").2,
        Some(TransientBanHold::HalfOpen)
    );
    let probe = eng.acquire(ban_req("probe")).await.unwrap();
    assert_eq!(probe.selected_node.node_key, "claude_vm:n2");
    assert!(
        excluded_detail(&probe, "claude_vm:n1")
            .is_some_and(|d| d.starts_with("cooldown_left_ms=60000")),
        "{:?}",
        probe.explain.excluded
    );
    // While the single probe is in flight n2 takes nothing else; the only other route is the
    // pre-existing all-cooled probeOne onto n1's plain cooldown (the ban there is released).
    let second = eng.acquire(ban_req("second")).await.unwrap();
    assert_eq!(second.selected_node.node_key, "claude_vm:n1");
    assert_eq!(second.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    assert!(
        excluded_detail(&second, "claude_vm:n2").is_some_and(|d| d.contains("probe_in_flight"))
    );
    for lid in [probe.lease_id, second.lease_id] {
        eng.release(ReleaseRequest {
            lease_id: lid,
            outcome: ReleaseOutcome::Aborted,
            ..Default::default()
        });
    }

    clock.set(BAN_T0 + 90_000);
    eng.reap_expired();
    let n1_ok = eng.acquire(ban_req("n1_ok")).await.unwrap();
    assert!(n1_ok.explain.order.iter().any(|o| o.node == "claude_vm:n1"));
    assert!(excluded_detail(&n1_ok, "claude_vm:n1").is_none());
    release_ok(&eng, &n1_ok.lease_id);
}

pub(super) async fn ban_expiry_with_user_action_recovery_stays_banned() {
    let (eng, clock) = boot_ban_engine(CredentialHealthMode::Enforce);
    // Two leases on n1: a 5xx bans it, then a verification-required failure records an
    // Account-scoped `Recovery::UserAction` finding.
    let a = eng
        .acquire(ban_pin_req("a", "m", "claude_vm:n1"))
        .await
        .unwrap();
    let b = eng
        .acquire(ban_pin_req("b", "m", "claude_vm:n1"))
        .await
        .unwrap();
    release_err(&eng, &a.lease_id, ErrorClass::Server5xx, 502, Some(0));
    eng.release(ReleaseRequest {
        lease_id: b.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(403),
        error_class: Some(ErrorClass::AuthError),
        error_signature: Some("verification_required".to_owned()),
        error_message: Some("account verification required".to_owned()),
        ..Default::default()
    });

    clock.set(BAN_T0 + 30_000);
    eng.reap_expired();
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1"),
        (
            BAN_T0 + 30_000,
            Some(TransientBanCause::Server5xx),
            Some(TransientBanHold::Held("user_action"))
        )
    );
    // Re-evaluated on every sweep, but never released while the user action is pending.
    clock.set(BAN_T0 + 300_000);
    eng.reap_expired();
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1").2,
        Some(TransientBanHold::Held("user_action"))
    );
    let r = eng.acquire(ban_req("r")).await.unwrap();
    assert_eq!(r.selected_node.node_key, "claude_vm:n2");
    assert!(excluded_detail(&r, "claude_vm:n1").is_some());
    release_ok(&eng, &r.lease_id);

    // A refresh alone cannot clear the quarantined user-action finding; replacing the credential
    // (the user action) is what lifts it, together with the ban.
    eng.observe_health(HealthObserveRequest {
        node_key: CompactString::const_new("claude_vm:n1"),
        channel: None,
        source: CompactString::const_new("refresh"),
        observed_at_ms: None,
        http_status: Some(200),
        ..Default::default()
    });
    clock.set(BAN_T0 + 301_000);
    eng.reap_expired();
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1").2,
        Some(TransientBanHold::Held("user_action"))
    );
    eng.credential_replaced(HealthCredentialReplacedRequest {
        node_key: CompactString::const_new("claude_vm:n1"),
        channel: None,
        source: None,
        observed_at_ms: None,
    });
    assert_eq!(eng.transient_ban_snapshot("claude_vm:n1"), (0, None, None));
}

fn excluded_ban(acq: &AcquireResponse, node: &str) -> Option<TransientBanExplain> {
    acq.explain
        .excluded
        .iter()
        .find(|e| e.node == node)
        .and_then(|e| e.transient_ban.clone())
}

fn ban_explain(
    cause: TransientBanCause,
    recovery: BanRecoveryState,
    until_ms: Option<u64>,
    reason: Option<&'static str>,
) -> Option<TransientBanExplain> {
    Some(TransientBanExplain {
        cause: Some(cause),
        recovery,
        until_ms,
        reason: reason.map(CompactString::const_new),
    })
}

/// R9: an excluded banned node carries its ban expiry and recovery verdict as a structured
/// `transient_ban` block (the legacy `detail` string is unchanged); other exclusions carry none.
pub(super) async fn explain_reports_transient_ban_expiry_and_recovery_verdict() {
    // enforce: window -> pending -> half-open (probe in flight, then throttled).
    let (eng, clock) = boot_ban_engine(CredentialHealthMode::Enforce);
    escalate_timeout_ban(&eng).await;
    let a = eng.acquire(ban_req("a")).await.unwrap();
    assert_eq!(a.selected_node.node_key, "claude_vm:n2");
    assert_eq!(
        excluded_ban(&a, "claude_vm:n1"),
        ban_explain(
            TransientBanCause::Timeout,
            BanRecoveryState::Window,
            Some(BAN_T0 + 30_000),
            None
        )
    );
    assert!(
        excluded_detail(&a, "claude_vm:n1")
            .is_some_and(|d| d.starts_with("transient_ban(cause=timeout,left_ms=30000"))
    );
    // The read-only `/explain` dry-run reports the same block.
    let dry = eng.explain(ban_req("a-dry")).await.unwrap();
    assert_eq!(
        dry.explain
            .excluded
            .iter()
            .find(|e| e.node == "claude_vm:n1")
            .and_then(|e| e.transient_ban.clone()),
        excluded_ban(&a, "claude_vm:n1")
    );
    release_ok(&eng, &a.lease_id);

    // Window over: the read-only dry-run does not resolve the expiry, so it reports `pending`
    // (a real acquire resolves due bans first, see below).
    clock.set(BAN_T0 + 30_000);
    let pending = eng.explain(ban_req("pending")).await.unwrap();
    assert_eq!(
        pending
            .explain
            .excluded
            .iter()
            .find(|e| e.node == "claude_vm:n1")
            .and_then(|e| e.transient_ban.clone()),
        ban_explain(
            TransientBanCause::Timeout,
            BanRecoveryState::Pending,
            None,
            None
        )
    );

    let probe = eng.acquire(ban_req("probe")).await.unwrap();
    assert_eq!(probe.selected_node.node_key, "claude_vm:n1");
    assert!(excluded_ban(&probe, "claude_vm:n1").is_none());
    let other = eng.acquire(ban_req("other")).await.unwrap();
    assert_eq!(
        excluded_ban(&other, "claude_vm:n1"),
        ban_explain(
            TransientBanCause::Timeout,
            BanRecoveryState::HalfOpenProbeInFlight,
            None,
            None
        )
    );
    release_ok(&eng, &other.lease_id);
    eng.release(ReleaseRequest {
        lease_id: probe.lease_id,
        outcome: ReleaseOutcome::Aborted,
        ..Default::default()
    });
    clock.set(BAN_T0 + 30_400);
    let throttled = eng.acquire(ban_req("throttled")).await.unwrap();
    assert_eq!(
        excluded_ban(&throttled, "claude_vm:n1"),
        ban_explain(
            TransientBanCause::Timeout,
            BanRecoveryState::HalfOpenThrottled,
            Some(BAN_T0 + 31_000),
            None
        )
    );
    release_ok(&eng, &throttled.lease_id);

    // enforce: held on a user-action finding.
    let (eng, clock) = boot_ban_engine(CredentialHealthMode::Enforce);
    let a = eng
        .acquire(ban_pin_req("ha", "m", "claude_vm:n1"))
        .await
        .unwrap();
    let b = eng
        .acquire(ban_pin_req("hb", "m", "claude_vm:n1"))
        .await
        .unwrap();
    release_err(&eng, &a.lease_id, ErrorClass::Server5xx, 502, Some(0));
    eng.release(ReleaseRequest {
        lease_id: b.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(403),
        error_class: Some(ErrorClass::AuthError),
        error_signature: Some("verification_required".to_owned()),
        error_message: Some("account verification required".to_owned()),
        ..Default::default()
    });
    clock.set(BAN_T0 + 30_000);
    eng.reap_expired();
    let held = eng.acquire(ban_req("held")).await.unwrap();
    assert_eq!(held.selected_node.node_key, "claude_vm:n2");
    // The credential lock excludes n1 first; the entry still carries the ban's verdict.
    let entry = held
        .explain
        .excluded
        .iter()
        .find(|e| e.node == "claude_vm:n1")
        .unwrap();
    assert_eq!(entry.reason, ExcludeReason::NotSchedulable);
    assert_eq!(entry.detail, "verification_required");
    assert_eq!(
        excluded_ban(&held, "claude_vm:n1"),
        ban_explain(
            TransientBanCause::Server5xx,
            BanRecoveryState::Held,
            None,
            Some("user_action")
        )
    );
    release_ok(&eng, &held.lease_id);

    // off: the Q2 fallback waits out the node's own Retry-After cooldown.
    let (eng, clock) = boot_ban_engine(CredentialHealthMode::Off);
    seed_failure(
        &eng,
        "w5",
        "m",
        "claude_vm:n1",
        ErrorClass::Server5xx,
        503,
        Some(90),
    )
    .await;
    clock.set(BAN_T0 + 30_000);
    eng.reap_expired();
    let waiting = eng.acquire(ban_req("waiting")).await.unwrap();
    assert_eq!(waiting.selected_node.node_key, "claude_vm:n2");
    assert_eq!(
        excluded_ban(&waiting, "claude_vm:n1"),
        ban_explain(
            TransientBanCause::Server5xx,
            BanRecoveryState::Waiting,
            Some(BAN_T0 + 90_000),
            Some("node_cooldown")
        )
    );
    // The detail must say the node is waiting on its cooldown; `left_ms` is the cooldown wait,
    // not a remaining 30s ban window.
    let waiting_entry = waiting
        .explain
        .excluded
        .iter()
        .find(|e| e.node == "claude_vm:n1")
        .unwrap();
    assert_eq!(waiting_entry.reason, ExcludeReason::NodeCooldown);
    assert_eq!(
        waiting_entry.detail,
        "transient_ban(cause=server_5xx,waiting=node_cooldown,left_ms=60000)"
    );
    release_ok(&eng, &waiting.lease_id);

    // A plain (non-ban) exclusion carries no ban block, and its JSON has no `transient_ban` key.
    clock.set(BAN_T0 + 90_000);
    eng.reap_expired();
    let mut scoped = ban_req("scoped");
    scoped.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:n2")];
    let scoped = eng.acquire(scoped).await.unwrap();
    let entry = scoped
        .explain
        .excluded
        .iter()
        .find(|e| e.node == "claude_vm:n1")
        .expect("n1 excluded by key scope");
    assert_eq!(entry.reason, ExcludeReason::KeyScopeFiltered);
    assert!(entry.transient_ban.is_none());
    assert!(
        serde_json::to_value(entry)
            .unwrap()
            .get("transient_ban")
            .is_none()
    );
    release_ok(&eng, &scoped.lease_id);
}

pub(super) async fn half_open_ban_is_released_by_sweep_once_another_success_clears_the_probe_finding()
 {
    // The sweep re-evaluates expired bans every tick: a half-open node whose `Recovery::Probe`
    // finding is cleared by a committed success that is NOT the probe (a stream that started
    // before the ban) is released on the next sweep without waiting for a probe.
    let (eng, clock) = boot_ban_engine(CredentialHealthMode::Enforce);
    let stream = eng
        .acquire(ban_pin_req("stream", "m_stream", "claude_vm:n1"))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: stream.lease_id.clone(),
    });
    seed_failure(
        &eng,
        "to",
        "m_t",
        "claude_vm:n1",
        ErrorClass::Timeout,
        504,
        None,
    )
    .await;
    seed_failure(
        &eng,
        "s5",
        "m",
        "claude_vm:n1",
        ErrorClass::Server5xx,
        502,
        Some(0),
    )
    .await;
    clock.set(BAN_T0 + 30_000);
    eng.reap_expired();
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1").2,
        Some(TransientBanHold::HalfOpen)
    );
    release_ok(&eng, &stream.lease_id);
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1").2,
        Some(TransientBanHold::HalfOpen),
        "a non-probe success does not release the ban by itself"
    );
    clock.set(BAN_T0 + 31_000);
    eng.reap_expired();
    assert_eq!(eng.transient_ban_snapshot("claude_vm:n1"), (0, None, None));
}

pub(super) async fn ban_expiry_in_off_mode_uses_scheduler_cooldown_fallback() {
    let (eng, clock) = boot_ban_engine(CredentialHealthMode::Off);
    // off: no credential-health probe, so a timeout escalation is released at expiry.
    escalate_timeout_ban(&eng).await;
    // 5xx with Retry-After 90s on n2: the ban waits for the node cooldown, then releases.
    seed_failure(
        &eng,
        "s5",
        "m",
        "claude_vm:n2",
        ErrorClass::Server5xx,
        503,
        Some(90),
    )
    .await;
    // Resolved through the cooldown wakeup heap alone (armed at the ban's own expiry).
    clock.set(BAN_T0 + 30_000);
    eng.process_due_cooldown_wakeups();
    assert_eq!(eng.transient_ban_snapshot("claude_vm:n1"), (0, None, None));
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n2"),
        (BAN_T0 + 90_000, Some(TransientBanCause::Server5xx), None),
        "off/shadow fallback keeps the ban until the node cooldown ends"
    );
    clock.set(BAN_T0 + 90_000);
    eng.process_due_cooldown_wakeups();
    assert_eq!(eng.transient_ban_snapshot("claude_vm:n2"), (0, None, None));
}

pub(super) async fn half_open_probe_is_exclusive_under_concurrent_acquires() {
    let (eng, clock) = boot_ban_engine(CredentialHealthMode::Enforce);
    half_open_n1(&eng, &clock).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for i in 0..8 {
        let eng = Arc::clone(&eng);
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            eng.acquire(ban_req(&format!("cc{i}"))).await
        }));
    }
    let mut on_n1 = 0;
    for h in handles {
        if let Ok(acq) = h.await.unwrap() {
            if acq.selected_node.node_key == "claude_vm:n1" {
                on_n1 += 1;
            }
        }
    }
    assert_eq!(
        on_n1, 1,
        "exactly one concurrent request may probe the half-open node"
    );
}

pub(super) async fn fleet_breaker_downgraded_ban_signal_sinks_without_transient_ban() {
    // 6 distinct Claude nodes report an account ban: the 6th trips the fleet breaker
    // (threshold 5 for <= 50 nodes) and its ban-class signal is downgraded to a transient fault.
    // That downgrade is not a real 5xx: it keeps the sink-only penalty and starts no 30s ban.
    let nodes: Vec<String> = (1..=6).map(|i| format!("claude_vm:f{i}")).collect();
    let eng = boot_pool(
        EngineOptions::default(),
        PoolConfig {
            id: CompactString::const_new("p_fleet"),
            queue_wait_ms: 0,
            members: nodes
                .iter()
                .enumerate()
                .map(|(i, nk)| member(nk, &nk[10..], MemberRole::Active, i as i32 + 1))
                .collect(),
            ..Default::default()
        },
        nodes
            .iter()
            .map(|nk| node_cfg(nk, &nk[10..], 8, 10, 4, 8))
            .collect(),
        vec![],
    );
    for (i, nk) in nodes.iter().enumerate() {
        let mut r = req(&format!("ban{i}"), "p_fleet", "m", &format!("sb{i}"));
        r.is_admin_diagnostic = true;
        r.pin_node_key = Some(CompactString::from(nk.as_str()));
        let l = eng.acquire(r).await.unwrap();
        eng.release(ReleaseRequest {
            lease_id: l.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(403),
            error_class: Some(ErrorClass::PermanentBan),
            error_signature: Some("account_banned".to_owned()),
            error_message: Some("account banned".to_owned()),
            ..Default::default()
        });
    }
    let (_, sink, perm, _) = eng.node_health_snapshot("claude_vm:f6");
    assert!(!perm, "the breaker downgrades the 6th ban signal");
    assert!(
        sink > 0,
        "the downgraded signal keeps the sink-only penalty"
    );
    assert_eq!(eng.transient_ban_snapshot("claude_vm:f6"), (0, None, None));
    assert!(eng.node_health_snapshot("claude_vm:f1").2);
}

pub(super) async fn transient_ban_keeps_l1_session_and_l2_pins() {
    // 12-17 A2/A1：一次 5xx 的 30s 瞬时封禁只停本请求的调度，节点自己会回来——不能解绑槽上
    // 其它会话的 L1 粘性（否则整槽 prompt cache 全丢、流量散号，反而伤预热与风控）。
    // 只有永久/鉴权类不可用（PermanentBan / AuthError / 凭证失效）才解绑。
    let (eng, _clock) = boot_ban_engine(CredentialHealthMode::Enforce);
    let mut ra = ban_req("sa");
    ra.machine_id = Some(CompactString::const_new("m_a"));
    let a = eng.acquire(ra).await.unwrap();
    let home = a.selected_node.node_key.clone();
    eng.commit(CommitRequest {
        lease_id: a.lease_id.clone(),
    });
    release_ok(&eng, &a.lease_id);
    let count = |scope| {
        eng.query_sticky(&StickyQuery {
            scope_kind: Some(scope),
            ..Default::default()
        })
        .bindings
        .iter()
        .filter(|b| b.node_key == home)
        .count()
    };
    assert_eq!(
        (
            count(StickyScopeKind::Session),
            count(StickyScopeKind::Machine)
        ),
        (1, 1)
    );
    seed_failure(&eng, "s5", "m", &home, ErrorClass::Server5xx, 502, Some(0)).await;
    assert!(eng.transient_ban_snapshot(&home).0 > 0);
    assert_eq!(
        (
            count(StickyScopeKind::Session),
            count(StickyScopeKind::Machine)
        ),
        (1, 1),
        "transient ban (30s) must not drop sticky pins; only permanent/auth faults do"
    );
}

pub(super) async fn switch_after_transient_ban_keeps_other_sessions_pinned() {
    // Follow-up to #4495: the release path keeps sticky pins across a 30s transient ban, but the
    // switch (failover) path still dropped every pin on the banned node. A 5xx that retries is the
    // common case, so the other sessions pinned to the slot must keep their affinity there too.
    let (eng, _clock) = boot_ban_engine(CredentialHealthMode::Enforce);

    // Two distinct sessions on one node: released sessions are keepers, the first session that
    // lands on a node which already has a keeper is the one that will fail and switch away.
    let mut keepers: Vec<CompactString> = Vec::new();
    let mut switcher: Option<(String, AcquireResponse)> = None;
    for idx in 0..6 {
        let rid = format!("sw{idx}");
        let a = eng.acquire(ban_req(&rid)).await.unwrap();
        eng.commit(CommitRequest {
            lease_id: a.lease_id.clone(),
        });
        if keepers.iter().any(|n| *n == a.selected_node.node_key) {
            switcher = Some((rid, a));
            break;
        }
        release_ok(&eng, &a.lease_id);
        keepers.push(a.selected_node.node_key.clone());
    }
    let (sw_rid, sw_lease) = switcher.expect("two fresh sessions must share a node");
    let home = sw_lease.selected_node.node_key.clone();
    let session_pins = |node: &CompactString| {
        eng.query_sticky(&StickyQuery {
            scope_kind: Some(StickyScopeKind::Session),
            ..Default::default()
        })
        .bindings
        .iter()
        .filter(|b| b.node_key == *node)
        .count()
    };
    assert!(session_pins(&home) >= 1, "keeper session is pinned to home");

    // The switching session hits a 5xx: the node gets a 30s transient ban and the request moves
    // to the other node.
    let mut next = ban_req(&sw_rid);
    next.attempt_no = 2;
    let r2 = eng
        .switch(SwitchRequest {
            release_lease_id: sw_lease.lease_id.clone(),
            failure: FailureReport {
                http_status: 502,
                error_class: ErrorClass::Server5xx,
                retry_after_sec: Some(0),
                ..Default::default()
            },
            next_attempt: next,
        })
        .await
        .unwrap();
    assert_ne!(r2.selected_node.node_key, home);
    assert!(
        eng.transient_ban_snapshot(&home).0 > 0,
        "5xx bans the node for 30s"
    );
    assert_eq!(
        session_pins(&home),
        1,
        "a transient ban on the switch path must not drop the other sessions' sticky pins"
    );
}

pub(super) async fn auth_error_releases_l1_session_pins_but_keeps_l2_device_binding() {
    // 对照：永久不可调度（封号/鉴权死）仍然解绑粘性。
    let (eng, _clock) = boot_ban_engine(CredentialHealthMode::Enforce);
    let mut ra = ban_req("sa");
    ra.machine_id = Some(CompactString::const_new("m_a"));
    let a = eng.acquire(ra).await.unwrap();
    let home = a.selected_node.node_key.clone();
    eng.commit(CommitRequest {
        lease_id: a.lease_id.clone(),
    });
    release_ok(&eng, &a.lease_id);
    let count = |scope| {
        eng.query_sticky(&StickyQuery {
            scope_kind: Some(scope),
            ..Default::default()
        })
        .bindings
        .iter()
        .filter(|b| b.node_key == home)
        .count()
    };
    // 永久不可调度（封号/指标下线）：节点不会自己回来，粘性全解。
    // （L2 是否同时解绑取决于账号是否判失效，本夹具的行为以实测为准，不对契约做断言。）
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: home.clone(),
            schedulable: Some(false),
            unschedulable_reason: Some(Some(CompactString::const_new("auth_dead"))),
            ..Default::default()
        }],
    });
    seed_failure(
        &eng,
        "auth",
        "m",
        &home,
        ErrorClass::AuthError,
        401,
        Some(0),
    )
    .await;
    assert_eq!(count(StickyScopeKind::Session), 0);
    assert_eq!(count(StickyScopeKind::Machine), 0);
}

/// R9: the only admitted node refuses this request with free seats (no seat to wait for) while
/// another node's 429 cooldown ends inside the recovery window: a recovery wait, not capacity.
pub(super) async fn explain_queue_kind_is_recovery_when_admitted_nodes_have_no_waitable_seat() {
    let clock = Arc::new(scheduler_core::ManualClock::new(BAN_T0));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));
    let mut deny = node_cfg("claude_vm:deny", "deny", 10, 10, 4, 4);
    deny.capacity.max_subagents_per_session = Some(0);
    // An API endpoint's 429 is a real (short) node cooldown, not just a sink.
    let mut cool = node_cfg("api_endpoint:cool", "cool", 10, 10, 4, 4);
    cool.node_type = NodeType::ApiEndpoint;
    let mut cool_member = member("api_endpoint:cool", "cool", MemberRole::Active, 2);
    cool_member.node_type = NodeType::ApiEndpoint;
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("p_rq"),
                unbound_idle_first_window_seconds: 0,
                queue_max: 4,
                queue_wait_ms: 2_500,
                recovery_wait_ms: 2_500,
                members: vec![
                    member("claude_vm:deny", "deny", MemberRole::Active, 1),
                    cool_member,
                ],
                ..Default::default()
            }],
            nodes: vec![deny, cool],
            ..Default::default()
        },
        ..Default::default()
    });
    let mut seed = req("rq_seed", "p_rq", "claude-sonnet-4", "s_rq_seed");
    seed.api_key_scope.allowed_node_keys = vec![CompactString::const_new("api_endpoint:cool")];
    let l = eng.acquire(seed).await.unwrap();
    release_err(&eng, &l.lease_id, ErrorClass::RateLimit429, 429, Some(1));

    eng.acquire(req("rq_parent", "p_rq", "claude-sonnet-4", "parent-rq"))
        .await
        .unwrap();
    let mut sub = req("rq_sub", "p_rq", "claude-sonnet-4", "child-rq");
    sub.parent_session_id = Some(CompactString::const_new("parent-rq"));
    let waiter = tokio::spawn({
        let eng = Arc::clone(&eng);
        async move { eng.acquire(sub).await }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!waiter.is_finished(), "the subagent waits for the cooldown");
    clock.set(BAN_T0 + 1_100);
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("api_endpoint:cool"),
            ..Default::default()
        }],
    });
    let acq = tokio::time::timeout(Duration::from_secs(3), waiter)
        .await
        .expect("recovery wake")
        .unwrap()
        .unwrap();
    assert_eq!(acq.selected_node.node_key, "api_endpoint:cool");
    assert_eq!(acq.explain.queue_kind, Some(QueueKind::Recovery));
    release_ok(&eng, &acq.lease_id);
}

pub(super) async fn transient_ban_in_switch_enters_recovery_wait_on_single_node_pool() {
    let clock = Arc::new(scheduler_core::ManualClock::new(BAN_T0));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("p_single_ban"),
                unbound_idle_first_window_seconds: 0,
                slot_switch_enqueue_buffer_ms: 1,
                queue_max: 4,
                sticky_max_waiting: 4,
                queue_wait_ms: 35_000,
                recovery_wait_ms: 35_000,
                members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
                ..Default::default()
            }],
            nodes: vec![node_cfg("claude_vm:n1", "n1", 8, 10, 4, 8)],
            credential_health: CredentialHealthPolicy {
                claude: CredentialHealthMode::Off,
                codex: CredentialHealthMode::Off,
                gemini: CredentialHealthMode::Off,
            },
            ..Default::default()
        },
        ..Default::default()
    });

    let first = eng
        .acquire(req("sw-ban-1", "p_single_ban", "claude-sonnet-4", "s-ban"))
        .await
        .unwrap();
    assert_eq!(first.selected_node.node_key, "claude_vm:n1");

    let mut next_attempt = req("sw-ban-1", "p_single_ban", "claude-sonnet-4", "s-ban");
    next_attempt.attempt_no = 2;

    // A 503 with `Retry-After: 0` escalates into a 30s R1 transient ban; L1 is released, but
    // the node must go into `transient_tried_nodes` (not permanent `exclude_nodes`) so the
    // single-node pool enters recovery wait and recovers after the 30s ban expires.
    let switch_task = tokio::spawn({
        let eng = Arc::clone(&eng);
        let lid = first.lease_id.clone();
        async move {
            eng.switch(SwitchRequest {
                release_lease_id: lid,
                failure: FailureReport {
                    http_status: 503,
                    error_class: ErrorClass::Server5xx,
                    retry_after_sec: Some(0),
                    ..Default::default()
                },
                next_attempt,
            })
            .await
        }
    });

    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !switch_task.is_finished(),
        "switch on a single transient-banned node must wait for recovery rather than exhausting immediately"
    );
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1"),
        (BAN_T0 + 30_000, Some(TransientBanCause::Server5xx), None)
    );
    let sticky = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s-ban")),
        ..Default::default()
    });
    assert!(
        sticky.bindings.is_empty(),
        "transient ban must still release L1 session stick immediately"
    );

    clock.set(BAN_T0 + 30_000);
    eng.process_due_cooldown_wakeups();

    let recovered = tokio::time::timeout(Duration::from_secs(2), switch_task)
        .await
        .expect("switch recovery wait must wake after ban expires")
        .unwrap()
        .expect("switch must succeed after transient ban clears");
    assert_eq!(recovered.selected_node.node_key, "claude_vm:n1");
    release_ok(&eng, &recovered.lease_id);
}

pub(super) async fn cooldown_beyond_recovery_window_waits_the_configured_queue_time() {
    let clock = Arc::new(scheduler_core::ManualClock::new(BAN_T0));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_cd_ban"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("p_cd_ban"),
                unbound_idle_first_window_seconds: 0,
                queue_max: 4,
                queue_wait_ms: 600,
                recovery_wait_ms: 30_000,
                members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
                ..Default::default()
            }],
            nodes: vec![node_cfg("claude_vm:n1", "n1", 8, 10, 4, 8)],
            credential_health: CredentialHealthPolicy {
                claude: CredentialHealthMode::Off,
                codex: CredentialHealthMode::Off,
                gemini: CredentialHealthMode::Off,
            },
            ..Default::default()
        },
        ..Default::default()
    });

    // Two consecutive 503s push NODE_COOLDOWN_LADDER_MS to step 1 (60s > recovery_wait_ms = 30s)
    // alongside the 30s R1 transient ban.
    for i in 1..=2 {
        clock.set(BAN_T0 + (i - 1) * 30_000);
        if i == 2 {
            eng.resolve_transient_ban(&CompactString::const_new("claude_vm:n1"), eng.now_ms());
        }
        let acq = eng
            .acquire(req(
                &format!("hit-{i}"),
                "p_cd_ban",
                "claude-sonnet-4",
                "s1",
            ))
            .await
            .unwrap();
        release_err(&eng, &acq.lease_id, ErrorClass::Server5xx, 503, None);
    }

    // The 60s cooldown outlasts both the 30s recovery window and the pool's queue time:
    // the request still waits the configured queue time before giving up.
    let started = std::time::Instant::now();
    let err = eng
        .acquire(req("waits-60s", "p_cd_ban", "claude-sonnet-4", "s2"))
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::PoolExhausted { .. }));
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(600) && waited < Duration::from_secs(10),
        "must wait the configured queue time: {waited:?}"
    );

    // A model nothing in the pool serves can never be placed, so it does not queue.
    let started = std::time::Instant::now();
    let mut pinned = req("never", "p_cd_ban", "claude-sonnet-4", "s3");
    pinned.api_key_scope.allowed_models = vec!["claude-opus-4".into()];
    assert!(eng.acquire(pinned).await.is_err());
    assert!(
        started.elapsed() < Duration::from_millis(400),
        "static exclusion must be rejected right away: {:?}",
        started.elapsed()
    );

    // A node that comes back while the request is queued serves it.
    let eng = Arc::new(eng);
    let waiting = {
        let eng = Arc::clone(&eng);
        tokio::spawn(async move {
            eng.acquire(req("served", "p_cd_ban", "claude-sonnet-4", "s4"))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished(), "request must be queued");
    clock.set(BAN_T0 + 200_000);
    eng.resolve_transient_ban(&CompactString::const_new("claude_vm:n1"), eng.now_ms());
    eng.process_due_cooldown_wakeups();
    let served = waiting
        .await
        .unwrap()
        .expect("queued request must be served");
    assert_eq!(served.selected_node.node_key, "claude_vm:n1");
    release_ok(&eng, &served.lease_id);
}
