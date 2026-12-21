//! Health sub-buckets, 429/non-429 sink & recovery windows, model/node cooldowns, admin unrest, probe-one throttling, pre-commit timeouts, 503 overload, and concurrent commit/release.

use super::fixtures::{boot_pool, member, node_cfg, release_ok, req};
use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

pub(super) async fn health_sub_buckets_order_healthy_before_soft_quota_before_sunk() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:sunk", "sunk", MemberRole::Active, 1),
            member("claude_vm:soft", "soft", MemberRole::Active, 2),
            member("claude_vm:ok", "ok", MemberRole::Active, 3),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:sunk", "sunk", 8, 100, 4, 4),
            node_cfg("claude_vm:soft", "soft", 8, 100, 4, 4),
            node_cfg("claude_vm:ok", "ok", 8, 1, 4, 4),
        ],
        vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:soft"),
            quota_util_5h_pct: Some(88.0),
            ..Default::default()
        }],
    );

    // Trigger 429 Sink on `sunk` via acquire + release(429)
    let mut r_pin = req("r_pin", "p1", "m", "s_pin");
    r_pin.is_admin_diagnostic = true;
    r_pin.pin_node_key = Some(CompactString::const_new("claude_vm:sunk"));
    let p_lease = eng.acquire(r_pin).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: p_lease.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: Some("rate limited".to_owned()),
        retry_after_sec: Some(1),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    // Even across 10 consecutive acquires, SWRR MUST NEVER rotate soft(1) or sunk(2) ahead of ok(0)!
    for i in 0..10 {
        let r = eng
            .acquire(req(&format!("r_{i}"), "p1", "m", &format!("s_{i}")))
            .await
            .unwrap();
        assert_eq!(r.selected_node.node_key, "claude_vm:ok");
        assert_eq!(r.explain.order[0].sub_bucket, 0);
        assert_eq!(r.explain.order[1].sub_bucket, 1);
        assert_eq!(r.explain.order[2].sub_bucket, 2);
        assert!(r.explain.order[2].sunk);
        release_ok(&eng, &r.lease_id);
    }
}

/// #3686: a transport sink is intra-tier and not a 429. It used to stay in
/// `sub_bucket = 2` until a success or an operator `unrest`, so with one healthy peer that always
/// had room, the sunk accounts never saw another request. It now lapses after
/// `TRANSIENT_SINK_RECOVERY_WINDOW_MS`; a 429 sink keeps its existing "until success" semantics.
pub(super) async fn non_429_sink_lapses_after_recovery_window_while_429_sink_stays() {
    use scheduler_core::ManualClock;
    use scheduler_core::health::TRANSIENT_SINK_RECOVERY_WINDOW_MS as WINDOW_MS;

    let t0: u64 = 1_790_000_000_000;
    let clock = Arc::new(ManualClock::new(t0));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let keys = ["a", "transport", "r429"];
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        intra_tier_strategy: IntraTierStrategy::Balanced,
        members: keys
            .iter()
            .enumerate()
            .map(|(i, k)| {
                member(
                    &format!("claude_vm:{k}"),
                    k,
                    MemberRole::Active,
                    i as i32 + 1,
                )
            })
            .collect(),
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: keys
                .iter()
                .map(|k| node_cfg(&format!("claude_vm:{k}"), k, 8, 100, 4, 4))
                .collect(),
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    fail_pinned(&eng, "transport", 502, ErrorClass::Transport, Some(0)).await;
    fail_pinned(&eng, "r429", 429, ErrorClass::RateLimit429, Some(1)).await;

    // The status output reports the sink the ranking actually applies.
    let live_sink = |node: &str| -> u64 {
        eng.live_snapshot()
            .nodes
            .iter()
            .find(|n| n.node_key == format!("claude_vm:{node}"))
            .unwrap_or_else(|| panic!("{node} missing from live_snapshot"))
            .sink_seq
    };
    assert!(live_sink("transport") > 0 && live_sink("r429") > 0);

    // Inside the window every failure is still demoted (unchanged behaviour).
    clock.advance_ms(60_000);
    assert_eq!(
        rank_of(&eng, "w1", "transport").await,
        (2, true),
        "transport sink holds in window"
    );
    assert_eq!(
        rank_of(&eng, "w3", "r429").await,
        (2, true),
        "429 sink holds in window"
    );

    // One millisecond before the window closes: still sunk.
    clock.advance_ms(WINDOW_MS - 60_000 - 1);
    assert_eq!(rank_of(&eng, "e1", "transport").await, (2, true));

    // The window closes: the non-429 sinks lapse, the 429 sink does not.
    clock.advance_ms(1);
    // Checked before any new request, so a success cannot be what cleared the raw sink.
    assert_eq!(
        live_sink("transport"),
        0,
        "status output follows the lapsed sink"
    );
    assert!(live_sink("r429") > 0);
    assert_eq!(
        rank_of(&eng, "x1", "transport").await,
        (0, false),
        "transport sink lapsed"
    );
    assert_eq!(rank_of(&eng, "x3", "a").await, (0, false));
    assert_eq!(
        rank_of(&eng, "x4", "r429").await,
        (2, true),
        "429 sink must not lapse by time"
    );

    // Far past the window the 429 sink still waits for a success (existing semantics).
    clock.advance_ms(3_600_000);
    assert_eq!(rank_of(&eng, "z1", "r429").await, (2, true));
}

/// Pins a diagnostic request to `claude_vm:<node>` and fails it with the given outcome.
async fn fail_pinned(
    eng: &SchedulerEngine,
    node: &str,
    status: u16,
    class: ErrorClass,
    retry_after: Option<u64>,
) {
    let mut r = req(&format!("pin_{node}"), "p1", "m", &format!("s_pin_{node}"));
    r.is_admin_diagnostic = true;
    r.pin_node_key = Some(CompactString::from(format!("claude_vm:{node}")));
    let lease = eng.acquire(r).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(status),
        error_class: Some(class),
        error_signature: None,
        error_message: Some("injected".to_owned()),
        retry_after_sec: retry_after,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
}

/// #4166/#4347: a 429 that explicitly names its own scope (the `fable_rate_limited`
/// signature) must cool only that scope. The node-wide 429 sink would drag every other
/// model on the slot into the soft band — Opus reading "principal rate limit" for ten
/// minutes after a Fable window 429. A default (unscoped) 429 keeps the sink.
pub(super) async fn explicitly_scoped_429_cools_its_scope_without_sinking_the_node() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:a", "a", MemberRole::Active, 1),
            member("claude_vm:b", "b", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:a", "a", 5, 10, 4, 4),
            node_cfg("claude_vm:b", "b", 5, 10, 4, 4),
        ],
        vec![],
    );

    // Fable request on `a` fails with the explicit fable signature.
    let mut fr = req("f1", "p1", "claude-fable-5-2", "s_fable");
    fr.is_admin_diagnostic = true;
    fr.pin_node_key = Some(CompactString::const_new("claude_vm:a"));
    let lease = eng.acquire(fr).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: Some("fable_rate_limited".to_owned()),
        error_message: Some("seven_day_overage_included".to_owned()),
        retry_after_sec: Some(600),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    // The node did NOT sink: a healthy peer exists, so the explicitly scoped limit must
    // not arm the node-wide soft band.
    let live = eng.live_snapshot();
    let a = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "claude_vm:a")
        .unwrap();
    assert_eq!(
        a.sink_seq, 0,
        "explicitly scoped 429 must not sink the node"
    );
    assert!(
        a.model_cooldowns
            .iter()
            .any(|e| e.model_scope.as_str() == "group:fable" && e.cooldown_until_ms > 0),
        "the fable scope must carry the cooldown instead: {:?}",
        a.model_cooldowns
    );

    // An Opus turn on the same node is NOT restricted by the Fable window: `a` stays in
    // the unrestricted band and remains dispatchable for non-fable models.
    let or = eng
        .acquire(req("o1", "p1", "claude-opus-5-5", "s_opus"))
        .await
        .unwrap();
    assert!(
        or.selected_node.node_key == "claude_vm:a" || or.selected_node.node_key == "claude_vm:b",
        "opus must dispatch normally"
    );
    release_ok(&eng, &or.lease_id);

    // A fable request, by contrast, must still see the cooldown (dispatch falls to the
    // other node).
    let fr2 = eng
        .acquire(req("f2", "p1", "claude-fable-5-2", "s_fable2"))
        .await
        .unwrap();
    assert_eq!(
        fr2.selected_node.node_key, "claude_vm:b",
        "fable model must avoid the cooled node while opus does not"
    );
    release_ok(&eng, &fr2.lease_id);

    // Control: a DEFAULT (unscoped) 429 on `b` still sinks it — the historical shape.
    fail_pinned(&eng, "b", 429, ErrorClass::RateLimit429, Some(1)).await;
    let live = eng.live_snapshot();
    let b = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "claude_vm:b")
        .unwrap();
    assert!(b.sink_seq > 0, "default 429 must keep the node sink");
}

/// `(sub_bucket, sunk)` of `claude_vm:<node>` in the ranking of one fresh request.
async fn rank_of(eng: &SchedulerEngine, tag: &str, node: &str) -> (u8, bool) {
    let r = eng.acquire(req(tag, "p1", "m", tag)).await.unwrap();
    let key = format!("claude_vm:{node}");
    let o = r
        .explain
        .order
        .iter()
        .find(|o| o.node == key)
        .unwrap_or_else(|| panic!("{node} missing from explain.order"));
    let out = (o.sub_bucket, o.sunk);
    release_ok(eng, &r.lease_id);
    out
}

pub(super) async fn request_faults_never_cool_or_sink_node() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![node_cfg("claude_vm:n1", "n1", 8, 10, 4, 4)],
        vec![],
    );

    for (idx, cls) in [
        ErrorClass::JevBlocked,
        ErrorClass::Refusal,
        ErrorClass::ContextTooLong,
        ErrorClass::Client4xx,
    ]
    .iter()
    .enumerate()
    {
        let r = eng
            .acquire(req(&format!("r{idx}"), "p1", "m", &format!("s{idx}")))
            .await
            .unwrap();
        eng.release(ReleaseRequest {
            lease_id: r.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(400),
            error_class: Some(*cls),
            error_signature: None,
            error_message: Some("bad prompt".to_owned()),
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
    }

    let (cd, sink, perm, fails) = eng.node_health_snapshot("claude_vm:n1");
    assert_eq!((cd, sink, perm, fails), (0, 0, false, 0));
}

pub(super) async fn model_level_cooldown_only_blocks_failed_model_not_other_models() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:n1", "n1", 9, 10, 4, 4),
            node_cfg("claude_vm:n2", "n2", 5, 10, 4, 4),
        ],
        vec![],
    );

    let r1 = eng
        .acquire(req("r1", "p1", "claude-opus-4", "s1"))
        .await
        .unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:n1");

    // 529 cools ONLY (n1, claude-opus-4)
    eng.release(ReleaseRequest {
        lease_id: r1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(529),
        error_class: Some(ErrorClass::Overloaded529),
        error_signature: None,
        error_message: Some("overloaded".to_owned()),
        retry_after_sec: Some(30),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    // opus routes to n2
    let r_opus = eng
        .acquire(req("r2", "p1", "claude-opus-4", "s2"))
        .await
        .unwrap();
    assert_eq!(r_opus.selected_node.node_key, "claude_vm:n2");

    // sonnet STILL routes to high-tier n1!
    let r_sonnet = eng
        .acquire(req("r3", "p1", "claude-sonnet-4", "s3"))
        .await
        .unwrap();
    assert_eq!(r_sonnet.selected_node.node_key, "claude_vm:n1");

    release_ok(&eng, &r_opus.lease_id);
    release_ok(&eng, &r_sonnet.lease_id);
}

pub(super) async fn long_node_cooldown_and_permanent_ban_persist_to_delta_ring() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:n1", "n1", 9, 10, 4, 4),
            node_cfg("claude_vm:n2", "n2", 5, 10, 4, 4),
        ],
        vec![],
    );

    let r1 = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: r1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(401),
        error_class: Some(ErrorClass::QuotaExhausted),
        error_signature: None,
        error_message: None,
        retry_after_sec: Some(120), // > 60s -> persisted
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert_eq!(drained.penalty_upserts.len(), 1);
    assert_eq!(drained.penalty_upserts[0].node_key, "claude_vm:n1");
    assert_eq!(drained.penalty_upserts[0].model_scope, "*");

    // PermanentBan on n2
    let r2 = eng.acquire(req("r2", "p1", "m", "s2")).await.unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:n2");
    eng.release(ReleaseRequest {
        lease_id: r2.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(403),
        error_class: Some(ErrorClass::PermanentBan),
        error_signature: None,
        error_message: Some("account suspended".to_owned()),
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    assert!(eng.node_health_snapshot("claude_vm:n2").2);
}

pub(super) async fn all_cooled_probe_one_allows_single_soonest_probe_and_recovers_on_success() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        queue_wait_ms: 0,
        members: vec![
            member("claude_vm:slow", "slow", MemberRole::Active, 1),
            member("claude_vm:soon", "soon", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let now = scheduler_core::now_ms();
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![
                node_cfg("claude_vm:slow", "slow", 10, 10, 4, 4),
                node_cfg("claude_vm:soon", "soon", 5, 10, 4, 4),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![
            NodePenaltyDto {
                codex_grant: Default::default(),
                node_key: CompactString::const_new("claude_vm:slow"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("slow"),
                model_scope: CompactString::const_new("*"),
                reason: CompactString::const_new("5xx"),
                cooldown_until_ms: now + 300_000,
                ladder_step: 2,
                permanent: false,
                updated_at_ms: now,
            },
            NodePenaltyDto {
                codex_grant: Default::default(),
                node_key: CompactString::const_new("claude_vm:soon"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("soon"),
                model_scope: CompactString::const_new("*"),
                reason: CompactString::const_new("5xx"),
                cooldown_until_ms: now + 10_000,
                ladder_step: 1,
                permanent: false,
                updated_at_ms: now,
            },
        ],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // 1st request gets single probe on `soon` (at most 1 cooled candidate admitted per call)
    let p1 = eng.acquire(req("p1", "p1", "m", "s1")).await.unwrap();
    assert_eq!(p1.selected_node.node_key, "claude_vm:soon");
    assert_eq!(p1.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    assert_eq!(
        p1.explain.order.len(),
        1,
        "at most 1 cooled probe candidate admitted per acquire call"
    );

    // Concurrent 2nd request must NOT head-of-line deadlock behind `soon`'s in-flight probe;
    // it probes the next `!probe_in_flight` cooled node (`slow`).
    let p2 = eng.acquire(req("p2", "p1", "m", "s2")).await.unwrap();
    assert_eq!(p2.selected_node.node_key, "claude_vm:slow");
    assert_eq!(p2.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    assert_eq!(p2.explain.order.len(), 1);

    // Concurrent 3rd request MUST be rejected while ALL cooled nodes already have probes in flight!
    let err3 = eng.acquire(req("p3", "p1", "m", "s3")).await.err().unwrap();
    assert_eq!(err3.code(), ErrorCode::PoolExhausted);

    // Abort p2 (`slow` keeps its cooldown) and commit+release p1 (`soon` recovers + deletes DB penalty)!
    eng.release(ReleaseRequest {
        lease_id: p2.lease_id,
        outcome: ReleaseOutcome::Aborted,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    eng.commit(CommitRequest {
        lease_id: p1.lease_id.clone(),
    });
    release_ok(&eng, &p1.lease_id);
    assert_eq!(eng.node_health_snapshot("claude_vm:soon").0, 0);
    assert!(eng.node_health_snapshot("claude_vm:slow").0 > 0);
    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained
            .penalty_deletes
            .iter()
            .any(|d| d.node_key == "claude_vm:soon" && d.model_scope == "*"),
        "successful probeOne must delete persisted '*' penalty for recovered node"
    );
}

pub(super) async fn admin_unrest_clears_cooldown_sink_permanent_and_wakes_waiters() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        queue_wait_ms: 0,
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![node_cfg("claude_vm:n1", "n1", 8, 10, 4, 4)],
        vec![],
    );

    let r1 = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: r1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(403),
        error_class: Some(ErrorClass::PermanentBan),
        error_signature: None,
        error_message: Some("banned".to_owned()),
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    assert_eq!(
        eng.acquire(req("r2", "p1", "m", "s2"))
            .await
            .err()
            .unwrap()
            .code(),
        ErrorCode::PoolExhausted
    );

    let u = eng.unrest(UnrestRequest {
        node_key: CompactString::const_new("claude_vm:n1"),
        model_scope: None,
        permanent_only: false,
        ..Default::default()
    });
    assert!(u.ok);
    assert!(u.cleared_cooldowns >= 1);

    let r3 = eng.acquire(req("r3", "p1", "m", "s3")).await.unwrap();
    assert_eq!(r3.selected_node.node_key, "claude_vm:n1");
    release_ok(&eng, &r3.lease_id);
}

pub(super) async fn probe_one_failure_does_not_amplify_backoff_ladder() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        queue_wait_ms: 0,
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let now = scheduler_core::now_ms();
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![node_cfg("claude_vm:n1", "n1", 8, 10, 4, 4)],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![NodePenaltyDto {
            codex_grant: Default::default(),
            node_key: CompactString::const_new("claude_vm:n1"),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("n1"),
            model_scope: CompactString::const_new("*"),
            reason: CompactString::const_new("5xx"),
            cooldown_until_ms: now + 30_000,
            ladder_step: 0,
            permanent: false,
            updated_at_ms: now,
        }],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Probe fails with 500 -> ladder step stays 0 (30s, NOT escalated to 60s/120s)!
    let p = eng.acquire(req("p1", "p1", "m", "s1")).await.unwrap();
    assert_eq!(p.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    eng.release(ReleaseRequest {
        lease_id: p.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(500),
        error_class: Some(ErrorClass::Server5xx),
        error_signature: None,
        error_message: Some("still down".to_owned()),
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    let cd_until = eng.node_health_snapshot("claude_vm:n1").0;
    let remaining = cd_until.saturating_sub(scheduler_core::now_ms());
    assert!(
        remaining <= 31_000,
        "probe failure must NOT amplify backoff ladder (remaining={remaining}ms)"
    );
}

pub(super) async fn sink_429_multiple_nodes_ordered_by_sink_seq_and_cleared_on_ok() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:a", "a", MemberRole::Active, 1),
            member("claude_vm:b", "b", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:a", "a", 8, 10, 4, 4),
            node_cfg("claude_vm:b", "b", 8, 10, 4, 4),
        ],
        vec![],
    );

    // Sink `b` first (seq=1), then sink `a` second (seq=2)
    let mut pb = req("pb", "p1", "m", "sb");
    pb.is_admin_diagnostic = true;
    pb.pin_node_key = Some(CompactString::const_new("claude_vm:b"));
    let lb = eng.acquire(pb).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: lb.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: None,
        retry_after_sec: Some(1),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    let mut pa = req("pa", "p1", "m", "sa");
    pa.is_admin_diagnostic = true;
    pa.pin_node_key = Some(CompactString::const_new("claude_vm:a"));
    let la = eng.acquire(pa).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: la.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: None,
        retry_after_sec: Some(1),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    // Older sink (`b`, seq=1) must be picked before newer sink (`a`, seq=2)!
    let r = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    assert_eq!(r.selected_node.node_key, "claude_vm:b");
    eng.commit(CommitRequest {
        lease_id: r.lease_id.clone(),
    });
    release_ok(&eng, &r.lease_id);
    assert_eq!(
        eng.node_health_snapshot("claude_vm:b").1,
        0,
        "commit/ok clears sink_seq"
    );
}

pub(super) async fn quota_headers_on_release_move_node_into_soft_quota_sub_bucket() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:a", "a", MemberRole::Active, 1),
            member("claude_vm:b", "b", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:a", "a", 8, 50, 4, 4),
            node_cfg("claude_vm:b", "b", 8, 10, 4, 4),
        ],
        vec![],
    );

    let r1 = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:a");
    eng.release(ReleaseRequest {
        lease_id: r1.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: Some(QuotaHeaders {
            quota_util_5h_pct: Some(89.5),
            quota_util_7d_pct: None,
            resets_at_ms: None,
            ..Default::default()
        }),
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    // `a` is now in sub_bucket=1 (>=85%), so `b` (sub_bucket=0) wins despite lower sub_weight!
    let r2 = eng.acquire(req("r2", "p1", "m", "s2")).await.unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:b");
    assert_eq!(r2.explain.order[0].sub_bucket, 0);
    assert_eq!(r2.explain.order[1].sub_bucket, 1);
    release_ok(&eng, &r2.lease_id);
}

pub(super) async fn release_400_without_error_class_never_cools_node() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![node_cfg("claude_vm:n1", "n1", 8, 10, 4, 4)],
        vec![],
    );

    for (i, status) in [400u16, 404, 413, 422].into_iter().enumerate() {
        let r = eng
            .acquire(req(&format!("r{i}"), "p1", "m", &format!("s{i}")))
            .await
            .unwrap();
        eng.release(ReleaseRequest {
            lease_id: r.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(status),
            error_class: None,
            error_signature: None,
            error_message: Some("malformed request".to_owned()),
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
    }
    assert_eq!(
        eng.node_health_snapshot("claude_vm:n1"),
        (0, 0, false, 0),
        "request-side 4xx without error_class must not cool the node"
    );
}

pub(super) async fn request_protocol_failure_does_not_clear_an_existing_cooldown_or_amplify_it() {
    for (i, status) in [200, 502].into_iter().enumerate() {
        let pool = PoolConfig {
            id: CompactString::const_new("p1"),
            members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
            recovery_wait_ms: 0,
            ..Default::default()
        };
        let eng = boot_pool(
            EngineOptions::default(),
            pool,
            vec![node_cfg("claude_vm:n1", "n1", 8, 10, 4, 4)],
            vec![],
        );
        // 1st pre-commit timeout applies a model-scoped cooldown only (no sink, no 30s node ban,
        // ted's Q3 = B; not a whole-node cooldown yet).
        let lease = eng
            .acquire(req("timeout-1", "p1", "m", "s1"))
            .await
            .unwrap();
        eng.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Timeout,
            http_status: Some(504),
            error_class: Some(ErrorClass::Timeout),
            error_signature: None,
            error_message: None,
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
        let before_model = eng.node_health_snapshot("claude_vm:n1");
        assert_eq!(
            before_model.0, 0,
            "1st pre-commit timeout stays model-scoped"
        );
        assert!(before_model.1 == 0 && before_model.3 == 1);
        assert_eq!(eng.transient_ban_snapshot("claude_vm:n1").0, 0);
        assert_eq!(eng.live_snapshot().nodes[0].active_model_cooldowns, 1);

        let probe_m = eng
            .acquire(req(&format!("probe-m-{i}"), "p1", "m", "s1"))
            .await
            .unwrap();
        eng.release(ReleaseRequest {
            lease_id: probe_m.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(status),
            error_class: Some(ErrorClass::RequestProtocol),
            error_signature: Some("gemini_inference_invalid_output".to_owned()),
            error_message: None,
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
        assert_eq!(eng.node_health_snapshot("claude_vm:n1"), before_model);
        assert_eq!(eng.live_snapshot().nodes[0].active_model_cooldowns, 1);

        // Fresh engine for the whole-node cooldown probeOne check. A node-level timeout escalation
        // now also bans the node for 30s (Unavailable, never probeOne-eligible, design §13.2), so
        // the probe-able whole-node cooldown is driven by a Transport fault (cooldown + sink).
        let eng_node = boot_pool(
            EngineOptions::default(),
            PoolConfig {
                id: CompactString::const_new("p1"),
                members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
                recovery_wait_ms: 0,
                ..Default::default()
            },
            vec![node_cfg("claude_vm:n1", "n1", 8, 10, 4, 4)],
            vec![],
        );
        let l = eng_node
            .acquire(req("transport-1", "p1", "m1", "s1"))
            .await
            .unwrap();
        eng_node.release(ReleaseRequest {
            lease_id: l.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(502),
            error_class: Some(ErrorClass::Transport),
            error_signature: Some("proxy_transport_failure".to_owned()),
            error_message: None,
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
        let before = eng_node.node_health_snapshot("claude_vm:n1");
        assert!(before.0 > 0, "a transport fault cools the whole node");
        assert_eq!(eng_node.transient_ban_snapshot("claude_vm:n1").0, 0);

        let probe = eng_node
            .acquire(req(&format!("probe-{i}"), "p1", "m", "s1"))
            .await
            .unwrap();
        eng_node.release(ReleaseRequest {
            lease_id: probe.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(status),
            error_class: Some(ErrorClass::RequestProtocol),
            error_signature: Some("gemini_inference_invalid_output".to_owned()),
            error_message: None,
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
        assert_eq!(eng_node.node_health_snapshot("claude_vm:n1"), before);
    }
}

pub(super) async fn normal_healthy_traffic_resets_expired_node_cooldown_step_without_clearing_active_cooldown()
 {
    let mut n1 = node_cfg("gemini_env:n1", "n1", 9, 10, 16, 16);
    n1.node_type = NodeType::GeminiEnv;
    n1.provider = Provider::Google;
    let mut n2 = node_cfg("gemini_env:n2", "n2", 7, 10, 16, 16);
    n2.node_type = NodeType::GeminiEnv;
    n2.provider = Provider::Google;

    let mut m1 = member("gemini_env:n1", "n1", MemberRole::Active, 1);
    m1.node_type = NodeType::GeminiEnv;
    let mut m2 = member("gemini_env:n2", "n2", MemberRole::Active, 2);
    m2.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        queue_wait_ms: 0,
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![n1, n2], vec![]);

    let gem_req = |rid: &str, sid: &str| {
        let mut r = req(rid, "p1", "gemini-2.5-pro", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r
    };

    // 1. Active cooldown protection: an already-in-flight non-probe request finishing `Ok` while
    //    `node_cooldown_until_ms > now` MUST NOT prematurely wipe the active cooldown!
    let inflight = eng.acquire(gem_req("in1", "s_in")).await.unwrap();
    assert_eq!(inflight.selected_node.node_key, "gemini_env:n1");
    let failing = eng.acquire(gem_req("fail1", "s_fail")).await.unwrap();
    assert_eq!(failing.selected_node.node_key, "gemini_env:n1");
    eng.release(ReleaseRequest {
        lease_id: failing.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        error_signature: None,
        error_message: Some("quota exhausted".to_owned()),
        retry_after_sec: Some(120),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    let active_cd = eng.node_health_snapshot("gemini_env:n1").0;
    assert!(active_cd > scheduler_core::now_ms() + 100_000);
    eng.commit(CommitRequest {
        lease_id: inflight.lease_id.clone(),
    });
    release_ok(&eng, &inflight.lease_id);
    assert_eq!(
        eng.node_health_snapshot("gemini_env:n1").0,
        active_cd,
        "non-probe healthy completion must not prematurely clear an active node cooldown"
    );

    // 2. Ratchet decay on normal traffic: ratchet `n2` up to step 3 via 1s cooldowns, let the 1s
    //    cooldown expire naturally (so normal traffic acquires `n2` with `is_probe_one == false`),
    //    and confirm `commit()`/`release(Ok)` resets `node_cooldown_step` back to 0 (30s, not 300s)!
    //    The ratchet is driven by Transport faults: a 5xx now also bans the node for a fixed 30s,
    //    which would outlast the 1s cooldown this step relies on.
    for idx in 0..3 {
        let mut pin = gem_req(&format!("step_{idx}"), &format!("ss_{idx}"));
        pin.is_admin_diagnostic = true;
        pin.pin_node_key = Some(CompactString::const_new("gemini_env:n2"));
        let l = eng.acquire(pin).await.unwrap();
        eng.release(ReleaseRequest {
            lease_id: l.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(502),
            error_class: Some(ErrorClass::Transport),
            error_signature: Some("proxy_transport_failure".to_owned()),
            error_message: Some("transient".to_owned()),
            retry_after_sec: Some(1),
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
    }
    tokio::time::sleep(Duration::from_millis(1_050)).await;

    // Normal healthy request (`TierRanked`, NOT `ProbeOne`) succeeds on `n2`
    let ok_req = eng.acquire(gem_req("norm_ok", "s_norm")).await.unwrap();
    assert_eq!(ok_req.selected_node.node_key, "gemini_env:n2");
    assert_eq!(ok_req.explain.affinity.why, Some(AffinityWhy::TierRanked));
    eng.commit(CommitRequest {
        lease_id: ok_req.lease_id.clone(),
    });
    release_ok(&eng, &ok_req.lease_id);

    // Subsequent un-hinted 500 on `n2` MUST use step 0 (30s), NOT step 3 (300s)!
    let next_fail = eng
        .acquire(gem_req("after_decay", "s_after"))
        .await
        .unwrap();
    assert_eq!(next_fail.selected_node.node_key, "gemini_env:n2");
    eng.release(ReleaseRequest {
        lease_id: next_fail.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(500),
        error_class: Some(ErrorClass::Server5xx),
        error_signature: None,
        error_message: Some("boom".to_owned()),
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    let rem_ms = eng
        .node_health_snapshot("gemini_env:n2")
        .0
        .saturating_sub(scheduler_core::now_ms());
    assert!(
        rem_ms <= 31_000,
        "node_cooldown_step must reset to 0 after normal healthy traffic (got rem_ms={rem_ms})"
    );
}

pub(super) async fn pre_commit_timeout_steers_model_without_64_slot_node_lockdown_and_post_commit_timeout_is_noop()
 {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 9, 10, 64, 64);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut g2 = node_cfg("gemini_env:g2", "g2", 7, 10, 64, 64);
    g2.node_type = NodeType::GeminiEnv;
    g2.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 1);
    m1.node_type = NodeType::GeminiEnv;
    let mut m2 = member("gemini_env:g2", "g2", MemberRole::Active, 2);
    m2.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("p_gem"),
        queue_wait_ms: 0,
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1, g2], vec![]);

    let gem_req = |rid: &str, model: &str, sid: &str| {
        let mut r = req(rid, "p_gem", model, sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r
    };

    // 1. Post-commit stream timeout (after HTTP 200 / first-chunk commit) MUST NOT cool node or model!
    let stream_lease = eng
        .acquire(gem_req("st_1", "gemini-2.5-pro", "sess_stream"))
        .await
        .unwrap();
    assert_eq!(stream_lease.selected_node.node_key, "gemini_env:g1");
    eng.commit(CommitRequest {
        lease_id: stream_lease.lease_id.clone(),
    });
    eng.release(ReleaseRequest {
        lease_id: stream_lease.lease_id,
        outcome: ReleaseOutcome::Timeout,
        http_status: Some(504),
        error_class: Some(ErrorClass::Timeout),
        error_signature: Some("gemini_inference_timeout".to_owned()),
        error_message: Some("stream idle timeout after chunk".to_owned()),
        retry_after_sec: None,
        ttft_ms: Some(120),
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    assert_eq!(
        eng.node_health_snapshot("gemini_env:g1"),
        (0, 0, false, 0),
        "post-commit timeout must not apply node cooldown, sink, or consecutive_failures"
    );
    let snap_after_post = eng.live_snapshot();
    let g1_live = snap_after_post
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap();
    assert_eq!(g1_live.active_model_cooldowns, 0);

    // 2. 1st pre-commit Timeout on `gemini-2.5-pro`: model-scoped 10s cooldown on `g1` (no sink,
    //    no 30s node ban since ted's Q3 = B), WITHOUT locking `g1` across other models
    //    (`ag-claude-sonnet-4-5`) or all 64 slots!
    let pre1 = eng
        .acquire(gem_req("pre_1", "gemini-2.5-pro", "sess_pre1"))
        .await
        .unwrap();
    assert_eq!(pre1.selected_node.node_key, "gemini_env:g1");
    eng.release(ReleaseRequest {
        lease_id: pre1.lease_id,
        outcome: ReleaseOutcome::Timeout,
        http_status: Some(504),
        error_class: Some(ErrorClass::Timeout),
        error_signature: Some("gemini_inference_timeout".to_owned()),
        error_message: Some("first byte timeout".to_owned()),
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    let h1 = eng.node_health_snapshot("gemini_env:g1");
    assert_eq!(h1.0, 0, "1st pre-commit timeout must NOT lock entire node");
    assert_eq!(
        h1.1, 0,
        "model-level pre-commit timeout no longer sinks the node"
    );
    assert_eq!(
        eng.transient_ban_snapshot("gemini_env:g1").0,
        0,
        "model-level pre-commit timeout must NOT start the 30s node ban"
    );
    assert_eq!(h1.3, 1);

    // Same model steers to `g2` (`ModelCooldown`), while sibling model `ag-claude-sonnet-4-5` STILL uses tier-9 `g1`!
    let pro_next = eng
        .acquire(gem_req("pro_2", "gemini-2.5-pro", "sess_pro2"))
        .await
        .unwrap();
    assert_eq!(pro_next.selected_node.node_key, "gemini_env:g2");
    assert!(
        pro_next
            .explain
            .excluded
            .iter()
            .any(|e| e.node == "gemini_env:g1" && e.reason == ExcludeReason::ModelCooldown)
    );
    release_ok(&eng, &pro_next.lease_id);

    let sibling_model = eng
        .acquire(gem_req("sib_1", "anti-claude-sonnet-4-5", "sess_sib1"))
        .await
        .unwrap();
    assert_eq!(
        sibling_model.selected_node.node_key, "gemini_env:g1",
        "sibling models on 64-slot node must remain open after 1st pre-commit timeout"
    );
    // Abort without Ok so `consecutive_failures` stays at 1 for escalation check below
    eng.release(ReleaseRequest {
        lease_id: sibling_model.lease_id,
        outcome: ReleaseOutcome::Aborted,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    // 3. 2nd pre-commit Timeout keeps `node_cooldown_until_ms == 0`; 3rd escalates to whole-node cooldown!
    let pre2 = eng
        .acquire(gem_req("pre_2", "gemini-2.5-flash", "sess_pre2"))
        .await
        .unwrap();
    assert_eq!(pre2.selected_node.node_key, "gemini_env:g1");
    eng.release(ReleaseRequest {
        lease_id: pre2.lease_id,
        outcome: ReleaseOutcome::Timeout,
        http_status: Some(504),
        error_class: Some(ErrorClass::Timeout),
        error_signature: Some("gemini_inference_timeout".to_owned()),
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    assert_eq!(eng.node_health_snapshot("gemini_env:g1").0, 0);
    assert_eq!(eng.node_health_snapshot("gemini_env:g1").3, 2);

    let pre3 = eng
        .acquire(gem_req("pre_3", "anti-claude-sonnet-4-5", "sess_pre3"))
        .await
        .unwrap();
    assert_eq!(pre3.selected_node.node_key, "gemini_env:g1");
    eng.release(ReleaseRequest {
        lease_id: pre3.lease_id,
        outcome: ReleaseOutcome::Timeout,
        http_status: Some(504),
        error_class: Some(ErrorClass::Timeout),
        error_signature: Some("gemini_inference_timeout".to_owned()),
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    let h3 = eng.node_health_snapshot("gemini_env:g1");
    assert!(
        h3.0 > 0,
        "3rd consecutive pre-commit timeout must escalate to whole-node cooldown"
    );
    assert_eq!(h3.3, 3);
    let ban3 = eng.transient_ban_snapshot("gemini_env:g1");
    assert!(
        ban3.0 > 0 && ban3.1 == Some(TransientBanCause::Timeout),
        "node-level escalation bans the whole node for 30s: {ban3:?}"
    );

    let after_esc = eng
        .acquire(gem_req("sib_after", "gemini-2.0-flash", "sess_after"))
        .await
        .unwrap();
    assert_eq!(after_esc.selected_node.node_key, "gemini_env:g2");
    assert!(
        after_esc
            .explain
            .excluded
            .iter()
            .any(|e| e.node == "gemini_env:g1" && e.reason == ExcludeReason::NodeCooldown)
    );
    release_ok(&eng, &after_esc.lease_id);
}

pub(super) async fn upstream_503_no_capacity_applies_short_model_overload_without_node_cooldown_or_ladder_ratchet()
 {
    let mut n1 = node_cfg("gemini_env:n1", "n1", 9, 10, 16, 16);
    n1.node_type = NodeType::GeminiEnv;
    n1.provider = Provider::Google;
    let mut n2 = node_cfg("gemini_env:n2", "n2", 7, 10, 16, 16);
    n2.node_type = NodeType::GeminiEnv;
    n2.provider = Provider::Google;

    let mut m1 = member("gemini_env:n1", "n1", MemberRole::Active, 1);
    m1.node_type = NodeType::GeminiEnv;
    let mut m2 = member("gemini_env:n2", "n2", MemberRole::Active, 2);
    m2.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        queue_wait_ms: 0,
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![n1, n2], vec![]);

    let gem_req = |rid: &str, model: &str, sid: &str| {
        let mut r = req(rid, "p1", model, sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r
    };

    // Even if error_class is omitted (`Unknown`), `503` + `gemini_upstream_unavailable` / `No capacity available`
    // infers `Overloaded529` (model-scoped) instead of `Server5xx` (node-wide), and explicit `retry_after_sec`
    // does NOT ratchet `entry.ladder_step` up to 120s!
    for idx in 0..3 {
        let mut pin = gem_req(
            &format!("cap_{idx}"),
            "gemini-2.5-pro",
            &format!("sc_{idx}"),
        );
        if idx > 0 {
            pin.is_admin_diagnostic = true;
            pin.pin_node_key = Some(CompactString::const_new("gemini_env:n1"));
        }
        let l = eng.acquire(pin).await.unwrap();
        assert_eq!(l.selected_node.node_key, "gemini_env:n1");
        eng.release(ReleaseRequest {
            lease_id: l.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(503),
            error_class: None,
            error_signature: Some("gemini_upstream_unavailable".to_owned()),
            error_message: Some("No capacity available for model gemini-2.5-pro".to_owned()),
            retry_after_sec: Some(1),
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
    }
    assert_eq!(
        eng.node_health_snapshot("gemini_env:n1").0,
        0,
        "503 gemini_upstream_unavailable must never apply whole-node cooldown"
    );
    let other_model = eng
        .acquire(gem_req("other_m", "gemini-2.5-flash", "s_other"))
        .await
        .unwrap();
    assert_eq!(other_model.selected_node.node_key, "gemini_env:n1");
    release_ok(&eng, &other_model.lease_id);

    // Let the 1s explicit retry_after_sec model cooldown expire, then verify an un-hinted 503
    // uses ladder_step 0 (10s < 60s persistence threshold), NOT ratcheted step 3 (120s > 60s)!
    tokio::time::sleep(Duration::from_millis(1_050)).await;
    let unhinted = eng
        .acquire(gem_req("cap_unhinted", "gemini-2.5-pro", "sc_unhinted"))
        .await
        .unwrap();
    assert_eq!(unhinted.selected_node.node_key, "gemini_env:n1");
    eng.release(ReleaseRequest {
        lease_id: unhinted.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(503),
        error_class: None,
        error_signature: Some("gemini_upstream_unavailable".to_owned()),
        error_message: Some("No capacity available for model gemini-2.5-pro".to_owned()),
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained.penalty_upserts.is_empty(),
        "explicit retry_after_sec must not ratchet Overloaded529 ladder_step past 60s persistence threshold"
    );
}

pub(super) async fn pre_commit_timeouts_stay_model_scoped_while_healthy_committed_stream_is_in_flight_and_probe_skips_kernel_busy()
 {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 9, 10, 64, 64);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut g2 = node_cfg("gemini_env:g2", "g2", 7, 10, 64, 64);
    g2.node_type = NodeType::GeminiEnv;
    g2.provider = Provider::Google;

    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("p_gem_inflight"),
                provider_scope: ProviderScope::Google,
                unbound_idle_first_window_seconds: 0,
                members: vec![
                    PoolMemberConfig {
                        node_key: CompactString::const_new("gemini_env:g1"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("g1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 0,
                    },
                    PoolMemberConfig {
                        node_key: CompactString::const_new("gemini_env:g2"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("g2"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                ],
                ..Default::default()
            }],
            nodes: vec![g1, g2],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let gem_req = |rid: &str, model: &str, sid: &str| AcquireRequest {
        request_id: CompactString::from(rid),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep1"),
        min_config_version: 1,
        origin_pool_id: CompactString::const_new("p_gem_inflight"),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("k1"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::const_new("p_gem_inflight")),
            allowed_pool_ids: vec![CompactString::const_new("p_gem_inflight")],
            ..Default::default()
        },
        model: CompactString::from(model),
        model_family: ModelFamily::Gemini,
        protocol: CompactString::const_new("google"),
        machine_id: None,
        session_id: CompactString::from(sid),
        raw_session_id: None,
        legacy_session_id: None,
        session_id_source: Some(CompactString::const_new("caller")),
        parent_session_id: None,
        is_ephemeral_probe: false,
        no_queue: true,
        is_admin_diagnostic: false,
        pin_node_key: None,
        exclude_nodes: vec![],
        keep_pin_on_model_gate: false,
        model_gated_node_keys: vec![],
        skip_session_gate: false,
        session_affinity_first: true,
        continuing_node_keys: vec![],
        quota_group: None,
        is_large_cold: false,
        estimated_uncached_tokens: None,
        is_fable_model: false,
        model_group: None,
        bypass_model_group_quota: false,
        ..Default::default()
    };

    // 1. Keep one healthy HTTP 200 stream committed and actively in-flight on g1 (`committed_in_flight == 1`)
    let healthy_stream = eng
        .acquire(gem_req("healthy_1", "gemini-2.5-flash", "s_healthy"))
        .await
        .unwrap();
    assert_eq!(healthy_stream.selected_node.node_key, "gemini_env:g1");
    eng.commit(CommitRequest {
        lease_id: healthy_stream.lease_id.clone(),
    });

    // 3 consecutive pre-commit timeouts arrive while `healthy_stream` is still streaming in flight:
    // MUST remain model-scoped (zero whole-node cooldown on g1)!
    for (idx, model) in ["gemini-2.5-pro", "anti-claude-opus-4-6", "gemini-3-pro"]
        .into_iter()
        .enumerate()
    {
        let l = eng
            .acquire(gem_req(
                &format!("pre_while_healthy_{idx}"),
                model,
                &format!("s_pre_{idx}"),
            ))
            .await
            .unwrap();
        assert_eq!(l.selected_node.node_key, "gemini_env:g1");
        eng.release(ReleaseRequest {
            lease_id: l.lease_id,
            outcome: ReleaseOutcome::Timeout,
            http_status: Some(504),
            error_class: Some(ErrorClass::Timeout),
            error_signature: Some("gemini_inference_timeout".to_owned()),
            error_message: Some("first byte timeout".to_owned()),
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
    }
    assert_eq!(
        eng.node_health_snapshot("gemini_env:g1").0,
        0,
        "must NOT escalate to whole-node cooldown while a committed healthy request is in flight"
    );
    assert_eq!(
        eng.node_health_snapshot("gemini_env:g1").1,
        0,
        "model-level pre-commit timeouts no longer sink the node"
    );
    assert_eq!(
        eng.transient_ban_snapshot("gemini_env:g1").0,
        0,
        "model-level pre-commit timeouts must NOT start the 30s node ban"
    );
    let sib_still_open = eng
        .acquire(gem_req("sib_open", "gemini-2.0-flash", "s_sib_open"))
        .await
        .unwrap();
    assert_eq!(sib_still_open.selected_node.node_key, "gemini_env:g1");
    eng.release(ReleaseRequest {
        lease_id: sib_still_open.lease_id,
        outcome: ReleaseOutcome::Aborted,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    // Release the healthy stream (`committed_in_flight` -> 0); now 3 pre-commit timeouts DO escalate!
    release_ok(&eng, &healthy_stream.lease_id);
    for (idx, model) in ["model-t1", "model-t2", "model-t3"].into_iter().enumerate() {
        let l = eng
            .acquire(gem_req(
                &format!("pre_idle_{idx}"),
                model,
                &format!("s_idle_{idx}"),
            ))
            .await
            .unwrap();
        assert_eq!(l.selected_node.node_key, "gemini_env:g1");
        eng.release(ReleaseRequest {
            lease_id: l.lease_id,
            outcome: ReleaseOutcome::Timeout,
            http_status: Some(504),
            error_class: Some(ErrorClass::Timeout),
            error_signature: Some("gemini_inference_timeout".to_owned()),
            error_message: None,
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
    }
    assert!(
        eng.node_health_snapshot("gemini_env:g1").0 > 0,
        "3 consecutive pre-commit timeouts with zero committed_in_flight must escalate to node cooldown"
    );
    assert!(
        eng.transient_ban_snapshot("gemini_env:g1").0 > 0,
        "node-level escalation bans g1 for 30s"
    );

    // 2. probeOne vs kernel_busy. A 30s transient ban is Unavailable and never probeOne-eligible
    //    (design §13.2), so this half drives probe-able node cooldowns with Transport faults
    //    (cooldown + sink, no ban) after clearing g1's escalation: cool g1 (soonest) and g2, mark
    //    g1 `kernel_busy = true`: `probeOne` must skip `kernel_busy` g1 and probe free g2 instead
    //    of failing with PoolExhausted!
    eng.unrest(UnrestRequest {
        node_key: CompactString::const_new("gemini_env:g1"),
        model_scope: None,
        permanent_only: false,
        clear_ban: false,
        credential_replaced: false,
    });
    for (node, retry_after) in [("gemini_env:g1", 30), ("gemini_env:g2", 60)] {
        let mut pin = gem_req(&format!("cool_{node}"), "g_m", &format!("s_cool_{node}"));
        pin.is_admin_diagnostic = true;
        pin.pin_node_key = Some(CompactString::from(node));
        let l = eng.acquire(pin).await.unwrap();
        assert_eq!(l.selected_node.node_key, node);
        eng.release(ReleaseRequest {
            lease_id: l.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(502),
            error_class: Some(ErrorClass::Transport),
            error_signature: Some("proxy_transport_failure".to_owned()),
            error_message: None,
            retry_after_sec: Some(retry_after),
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
    }
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("gemini_env:g1"),
            kernel_busy: Some(true),
            ..Default::default()
        }],
    });
    let probe = eng
        .acquire(gem_req(
            "probe_skip_busy",
            "gemini-2.0-flash",
            "s_probe_busy",
        ))
        .await
        .unwrap();
    assert_eq!(probe.selected_node.node_key, "gemini_env:g2");
    assert_eq!(probe.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    release_ok(&eng, &probe.lease_id);
}

pub(super) async fn concurrent_commit_and_release_never_leaks_committed_in_flight_or_blocks_timeout_escalation()
 {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 9, 10, 64, 64);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 0);
    m1.node_type = NodeType::GeminiEnv;
    let pool = PoolConfig {
        id: CompactString::const_new("p_race"),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        members: vec![m1],
        ..Default::default()
    };
    let eng = Arc::new(boot_pool(EngineOptions::default(), pool, vec![g1], vec![]));
    let gem_req = |rid: &str, model: &str, sid: &str| {
        let mut r = req(rid, "p_race", model, sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r
    };

    for round in 0..64 {
        let acq = eng
            .acquire(gem_req(
                &format!("race_acq_{round}"),
                "gemini-2.5-flash",
                &format!("s_race_{round}"),
            ))
            .await
            .unwrap();
        let lid_c = acq.lease_id.clone();
        let lid_r = acq.lease_id;
        let eng_c = Arc::clone(&eng);
        let eng_r = Arc::clone(&eng);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let bar_c = Arc::clone(&barrier);
        let bar_r = Arc::clone(&barrier);
        let tc = tokio::task::spawn_blocking(move || {
            bar_c.wait();
            eng_c.commit(CommitRequest { lease_id: lid_c });
        });
        let tr = tokio::task::spawn_blocking(move || {
            bar_r.wait();
            eng_r.release(ReleaseRequest {
                lease_id: lid_r,
                outcome: ReleaseOutcome::Aborted,
                http_status: None,
                error_class: None,
                error_signature: None,
                error_message: None,
                retry_after_sec: None,
                ttft_ms: None,
                tokens_used: None,
                quota_headers: None,
                cooldown_scope: None,
                exit_id: None,
                ..Default::default()
            });
        });
        let _ = tokio::join!(tc, tr);
    }

    // After 64 barrier-synchronized commit/release races, 3 pre-commit timeouts MUST escalate
    // to whole-node cooldown (proving zero leaked `committed_leases` entries).
    for idx in 0..3 {
        let l = eng
            .acquire(gem_req(
                &format!("post_race_to_{idx}"),
                &format!("m_to_{idx}"),
                &format!("s_to_{idx}"),
            ))
            .await
            .unwrap();
        eng.release(ReleaseRequest {
            lease_id: l.lease_id,
            outcome: ReleaseOutcome::Timeout,
            http_status: Some(504),
            error_class: Some(ErrorClass::Timeout),
            error_signature: Some("gemini_inference_timeout".to_owned()),
            error_message: None,
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
    }
    assert!(
        eng.node_health_snapshot("gemini_env:g1").0 > 0,
        "concurrent commit/release must never leak committed_leases or block timeout node escalation"
    );
}

pub(super) async fn probe_one_throttles_serial_retries_within_1s_and_allows_after_interval_or_recovery()
 {
    let pool = PoolConfig {
        id: CompactString::const_new("p_probe_throttle"),
        queue_wait_ms: 0,
        members: vec![
            member("claude_vm:soon", "soon", MemberRole::Active, 1),
            member("claude_vm:slow", "slow", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let now = scheduler_core::now_ms();
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![
                node_cfg("claude_vm:soon", "soon", 8, 10, 4, 4),
                node_cfg("claude_vm:slow", "slow", 8, 10, 4, 4),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![
            NodePenaltyDto {
                codex_grant: Default::default(),
                node_key: CompactString::const_new("claude_vm:soon"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("soon"),
                model_scope: CompactString::const_new("*"),
                reason: CompactString::const_new("overloaded_529"),
                cooldown_until_ms: now + 10_000,
                ladder_step: 0,
                permanent: false,
                updated_at_ms: now,
            },
            NodePenaltyDto {
                codex_grant: Default::default(),
                node_key: CompactString::const_new("claude_vm:slow"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("slow"),
                model_scope: CompactString::const_new("*"),
                reason: CompactString::const_new("overloaded_529"),
                cooldown_until_ms: now + 20_000,
                ladder_step: 0,
                permanent: false,
                updated_at_ms: now,
            },
        ],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // 1. First probeOne is admitted on `soon`, then fails quickly (e.g. 529 / 500)
    let p1 = eng
        .acquire(req("pr-1", "p_probe_throttle", "claude-sonnet-4-6", "s1"))
        .await
        .unwrap();
    assert_eq!(p1.selected_node.node_key, "claude_vm:soon");
    assert_eq!(p1.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    eng.release(ReleaseRequest {
        lease_id: p1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(500),
        error_class: Some(ErrorClass::Server5xx),
        error_signature: None,
        error_message: Some("still_down".to_owned()),
        retry_after_sec: Some(30),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    // 2. Serial 2nd request within <1000ms MUST be throttled (even though `slow` is now soonest!)
    let err2 = eng
        .acquire(req("pr-2", "p_probe_throttle", "claude-sonnet-4-6", "s2"))
        .await
        .expect_err("serial probe within 1000ms must be throttled");
    assert_eq!(err2.code(), ErrorCode::PoolExhausted);
    let env2 = err2.to_envelope();
    let explain2 = env2.error.explain.expect("explain present");
    assert!(
        explain2
            .excluded
            .iter()
            .any(|e| e.detail.contains("probe_one_throttled")),
        "excluded detail must report probe_one_throttled, got: {:?}",
        explain2.excluded
    );

    // 3. Dry-run explain within <1000ms also reports throttled without mutating probe state
    let dry = eng
        .explain(req("pr-dry", "p_probe_throttle", "claude-sonnet-4-6", "s3"))
        .await
        .unwrap();
    assert!(!dry.ok);
    assert!(
        dry.explain
            .excluded
            .iter()
            .any(|e| e.detail.contains("probe_one_throttled"))
    );

    // 4. After >= 1000ms elapses, next probeOne is admitted again (and strictly 1 probe wins)
    tokio::time::sleep(Duration::from_millis(1_050)).await;
    let p3 = eng
        .acquire(req("pr-3", "p_probe_throttle", "claude-sonnet-4-6", "s4"))
        .await
        .expect("probeOne must be admitted after >=1000ms interval");
    assert_eq!(p3.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    let recovered_node = p3.selected_node.node_key.clone();

    // Concurrent request right after wake-up probe claims the 1s window must also be throttled
    let err_race = eng
        .acquire(req(
            "pr-race",
            "p_probe_throttle",
            "claude-sonnet-4-6",
            "s4b",
        ))
        .await
        .expect_err("concurrent probe right after throttled wake-up must be throttled");
    assert_eq!(err_race.code(), ErrorCode::PoolExhausted);

    // 5. Probe succeeds -> clears cooldown -> immediate next request routes normally (not throttled!)
    eng.commit(CommitRequest {
        lease_id: p3.lease_id.clone(),
    });
    release_ok(&eng, &p3.lease_id);
    assert_eq!(eng.node_health_snapshot(&recovered_node).0, 0);

    let normal = eng
        .acquire(req("pr-4", "p_probe_throttle", "claude-sonnet-4-6", "s5"))
        .await
        .expect("recovered healthy node must route immediately without 1s probe throttle");
    assert_eq!(normal.selected_node.node_key, recovered_node);
    assert_ne!(normal.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    release_ok(&eng, &normal.lease_id);
}

pub(super) async fn probe_one_switch_within_all_cooled_pool_is_throttled_within_1s() {
    let pool = PoolConfig {
        id: CompactString::const_new("p_probe_sw"),
        queue_wait_ms: 0,
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let now = scheduler_core::now_ms();
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![
                node_cfg("claude_vm:n1", "n1", 8, 10, 4, 4),
                node_cfg("claude_vm:n2", "n2", 8, 10, 4, 4),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![
            NodePenaltyDto {
                codex_grant: Default::default(),
                node_key: CompactString::const_new("claude_vm:n1"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("n1"),
                model_scope: CompactString::const_new("claude-sonnet-4-6"),
                reason: CompactString::const_new("overloaded_529"),
                cooldown_until_ms: now + 15_000,
                ladder_step: 0,
                permanent: false,
                updated_at_ms: now,
            },
            NodePenaltyDto {
                codex_grant: Default::default(),
                node_key: CompactString::const_new("claude_vm:n2"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("n2"),
                model_scope: CompactString::const_new("claude-sonnet-4-6"),
                reason: CompactString::const_new("overloaded_529"),
                cooldown_until_ms: now + 20_000,
                ladder_step: 0,
                permanent: false,
                updated_at_ms: now,
            },
        ],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let p1 = eng
        .acquire(req("sw-1", "p_probe_sw", "claude-sonnet-4-6", "s1"))
        .await
        .unwrap();
    assert_eq!(p1.selected_node.node_key, "claude_vm:n1");
    assert_eq!(p1.explain.affinity.why, Some(AffinityWhy::ProbeOne));

    // Failing probeOne calls switch() immediately -> must NOT fan out to cooled n2 within 1s!
    let mut next = req("sw-1", "p_probe_sw", "claude-sonnet-4-6", "s1");
    next.attempt_no = 2;
    let sw_err = eng
        .switch(SwitchRequest {
            release_lease_id: p1.lease_id,
            failure: FailureReport {
                http_status: 529,
                error_class: ErrorClass::Overloaded529,
                retry_after_sec: Some(30),
                ..Default::default()
            },
            next_attempt: next,
        })
        .await
        .expect_err("switch after failed probeOne must be throttled within 1s");
    assert_eq!(sw_err.code(), ErrorCode::PoolExhausted);
    let explain = sw_err.to_envelope().error.explain.unwrap();
    assert!(
        explain
            .excluded
            .iter()
            .any(|e| e.detail.contains("probe_one_throttled")),
        "expected probe_one_throttled on switch, got: {:?}",
        explain.excluded
    );
}

pub(super) async fn cooldown_anti_regression_never_shortens_longer_quota_lock() {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 5, 10, 8, 16);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 0);
    m1.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_anti_reg"),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 0,
        members: vec![m1],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1], vec![]);

    // Apply a long 600s QuotaExhausted lock on group:gemini.
    let mut r1 = req("ar1", "p_gem_anti_reg", "gemini-3.1-pro", "s1");
    r1.model_family = ModelFamily::Gemini;
    r1.quota_group = Some(CompactString::const_new("gemini"));
    let l1 = eng.acquire(r1).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        error_signature: None,
        error_message: None,
        retry_after_sec: Some(600),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: Some(CompactString::const_new("group:gemini")),
        exit_id: None,
        ..Default::default()
    });
    let until_before = eng
        .live_snapshot()
        .nodes
        .into_iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap()
        .model_cooldowns[0]
        .cooldown_until_ms;

    // An admin-diagnostic request on the same group returns a short 15s RateLimit429:
    // MUST NOT shorten `cooldown_until_ms` or downgrade `quota_exhausted` -> `rate_limit_429`.
    let mut r_diag = req("ar2", "p_gem_anti_reg", "gemini-3.1-pro", "s2");
    r_diag.model_family = ModelFamily::Gemini;
    r_diag.quota_group = Some(CompactString::const_new("gemini"));
    r_diag.is_admin_diagnostic = true;
    r_diag.pin_node_key = Some(CompactString::const_new("gemini_env:g1"));
    let l2 = eng.acquire(r_diag).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: l2.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: None,
        retry_after_sec: Some(15),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: Some(CompactString::const_new("group:gemini")),
        exit_id: None,
        ..Default::default()
    });
    let after = eng
        .live_snapshot()
        .nodes
        .into_iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap()
        .model_cooldowns;
    assert_eq!(after.len(), 1);
    assert!(after[0].cooldown_until_ms >= until_before);
    assert_eq!(after[0].reason, "quota_exhausted");
}

pub(super) async fn server5xx_zero_retry_after_bans_node_30s_while_transport_still_sinks_to_bucket_2()
 {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 8, 10, 8, 16);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut g2 = node_cfg("gemini_env:g2", "g2", 8, 10, 8, 16);
    g2.node_type = NodeType::GeminiEnv;
    g2.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 0);
    m1.node_type = NodeType::GeminiEnv;
    let mut m2 = member("gemini_env:g2", "g2", MemberRole::Active, 1);
    m2.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_sink"),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 0,
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1, g2], vec![]);

    let gem_req = |rid: &str, sid: &str| {
        let mut r = req(rid, "p_gem_sink", "gemini-3.1-pro", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("google");
        r.no_queue = true;
        r
    };

    // First acquire picks g1, which fails with Server5xx + retry_after_sec: Some(0).
    let l1 = eng.acquire(gem_req("s5_1", "s1")).await.unwrap();
    assert_eq!(l1.selected_node.node_key, "gemini_env:g1");
    eng.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(502),
        error_class: Some(ErrorClass::Server5xx),
        error_signature: Some("upstream_502".to_owned()),
        error_message: None,
        retry_after_sec: Some(0),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    let (cd_until, sink_seq, _perm, fails) = eng.node_health_snapshot("gemini_env:g1");
    assert_eq!(
        cd_until, 0,
        "retry_after_sec=0 must not stamp an expired node cooldown"
    );
    assert_eq!(sink_seq, 0, "Server5xx bans instead of sinking (§12-1)");
    assert_eq!(fails, 1);
    let (ban_until, ban_cause, _) = eng.transient_ban_snapshot("gemini_env:g1");
    assert!(
        ban_until >= scheduler_core::now_ms() + 29_000,
        "Server5xx with retry_after_sec=0 MUST still ban the node for 30s"
    );
    assert_eq!(ban_cause, Some(TransientBanCause::Server5xx));

    // Subsequent requests MUST go to healthy g2; banned g1 is Unavailable (not ranked at all).
    for i in 0..4 {
        let next = eng
            .acquire(gem_req(&format!("s5_next_{i}"), &format!("sn_{i}")))
            .await
            .unwrap();
        assert_eq!(next.selected_node.node_key, "gemini_env:g2");
        assert!(next.explain.order.iter().all(|o| o.node != "gemini_env:g1"));
        assert!(
            next.explain
                .excluded
                .iter()
                .any(|e| e.node == "gemini_env:g1"
                    && e.reason == ExcludeReason::NodeCooldown
                    && e.detail.starts_with("transient_ban(cause=server_5xx"))
        );
        release_ok(&eng, &next.lease_id);
    }

    // Verify Transport with retry_after_sec=0 on g2 also bumps sink_seq.
    let l2 = eng.acquire(gem_req("tr_1", "st1")).await.unwrap();
    assert_eq!(l2.selected_node.node_key, "gemini_env:g2");
    eng.release(ReleaseRequest {
        lease_id: l2.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(502),
        error_class: Some(ErrorClass::Transport),
        error_signature: Some("proxy_transport_failure".to_owned()),
        error_message: None,
        retry_after_sec: Some(0),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    assert!(
        eng.node_health_snapshot("gemini_env:g2").1 > 0,
        "Transport with retry_after_sec=0 MUST bump sink_seq"
    );
}

pub(super) async fn aborted_release_with_error_message_never_cools_or_sinks_node() {
    let pool = PoolConfig {
        id: CompactString::const_new("p_abort"),
        members: vec![member("api_endpoint:ep1", "ep1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![node_cfg("api_endpoint:ep1", "ep1", 9, 10, 8, 8)],
        vec![],
    );

    // Simulate 6 consecutive mid-stream downstream client disconnects carrying `error_message`.
    // Previously `release()` fabricated a `FailureReport` with `ErrorClass::default()` and
    // escalated `NODE_COOLDOWN_LADDER_MS` up to 600s, knocking healthy nodes offline.
    for i in 0..6 {
        let r = eng
            .acquire(req(
                &format!("abort_r{i}"),
                "p_abort",
                "claude-sonnet-4-6",
                &format!("s_{i}"),
            ))
            .await
            .expect("healthy node must remain immediately schedulable after client aborts");
        eng.commit(CommitRequest {
            lease_id: r.lease_id.clone(),
        });
        let rel = eng.release(ReleaseRequest {
            lease_id: r.lease_id,
            outcome: ReleaseOutcome::Aborted,
            http_status: None,
            error_class: None,
            error_signature: None,
            error_message: Some("downstream_disconnected".to_owned()),
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
        assert!(rel.ok && rel.released);
    }

    let snap = eng.live_snapshot();
    let n = snap
        .nodes
        .iter()
        .find(|n| n.node_key == "api_endpoint:ep1")
        .unwrap();
    assert_eq!(n.node_cooldown_until_ms, 0, "aborts must never cool node");
    assert_eq!(n.sink_seq, 0, "aborts must never sink node");
    assert!(
        n.model_cooldowns.is_empty(),
        "aborts must never set model cooldowns"
    );
    assert!(n.schedulable);
}
