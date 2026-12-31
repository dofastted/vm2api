use super::fixtures::{BAN_T0, boot_pool, member, node_cfg, release_err, release_ok, req};
use compact_str::CompactString;
use scheduler_core::node_state::TransientBanHold;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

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

    clock.set(BAN_T0 + 30_000);
    eng.reap_expired();
    let (until, _, hold) = eng.transient_ban_snapshot("claude_vm:n1");
    assert_eq!(
        until,
        BAN_T0 + 30_000,
        "the ban is not released while a probe is pending"
    );
    assert_eq!(hold, Some(TransientBanHold::HalfOpen));

    let probe = eng.acquire(ban_req("probe")).await.unwrap();
    assert_eq!(probe.selected_node.node_key, "claude_vm:n1");
    eng.commit(CommitRequest {
        lease_id: probe.lease_id.clone(),
    });
    assert_eq!(
        eng.transient_ban_snapshot("claude_vm:n1"),
        (0, None, None),
        "probe success releases the ban"
    );
    release_ok(&eng, &probe.lease_id);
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

    clock.set(BAN_T0 + 31_500);
    let slow = eng.acquire(ban_req("slow")).await.unwrap();
    assert_eq!(slow.selected_node.node_key, "claude_vm:n2");
    assert!(excluded_detail(&slow, "claude_vm:n1").is_some_and(|d| d.contains("probe_in_flight")));
    release_ok(&eng, &slow.lease_id);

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
    assert_eq!(eng.transient_ban_snapshot("claude_vm:n1"), (0, None, None));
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

pub(super) async fn explain_reports_transient_ban_expiry_and_recovery_verdict() {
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
    escalate_timeout_ban(&eng).await;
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
    let (eng, _clock) = boot_ban_engine(CredentialHealthMode::Enforce);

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

pub(super) async fn explain_queue_kind_is_recovery_when_admitted_nodes_have_no_waitable_seat() {
    let clock = Arc::new(scheduler_core::ManualClock::new(BAN_T0));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));
    let mut deny = node_cfg("claude_vm:deny", "deny", 10, 10, 4, 4);
    deny.capacity.max_subagents_per_session = Some(0);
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

    let started = std::time::Instant::now();
    let mut pinned = req("never", "p_cd_ban", "claude-sonnet-4", "s3");
    pinned.api_key_scope.allowed_models = vec!["claude-opus-4".into()];
    assert!(eng.acquire(pinned).await.is_err());
    assert!(
        started.elapsed() < Duration::from_millis(400),
        "static exclusion must be rejected right away: {:?}",
        started.elapsed()
    );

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
