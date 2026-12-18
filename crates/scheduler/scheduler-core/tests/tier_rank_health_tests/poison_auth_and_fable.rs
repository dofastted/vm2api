//! Poison request detection/normalization/rollback, auth/403/OAuth-revoked/verification-required handling, and Fable family quota/429 scoping.

use super::fixtures::{boot_pool, member, node_cfg, release_ok, req};
use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

pub(super) async fn poison_request_rollback_across_two_healthy_nodes_and_releases_session_gate() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
            member("claude_vm:n3", "n3", MemberRole::Active, 3),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:n1", "n1", 9, 10, 4, 4),
            node_cfg("claude_vm:n2", "n2", 8, 10, 4, 4),
            node_cfg("claude_vm:n3", "n3", 7, 10, 4, 4),
        ],
        vec![],
    );

    let sid = "550e8400-e29b-41d4-a716-446655440099";
    // Attempt 1 on n1
    let r1 = eng
        .acquire(req("req_poison", "p1", "m", sid))
        .await
        .unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:n1");

    // Enqueue R2 on same session to verify PoisonAbort wakes R2!
    let eng_r2 = Arc::clone(&eng);
    let h_r2 = tokio::spawn(async move { eng_r2.acquire(req("req_follow", "p1", "m", sid)).await });
    let gk = ScopedSessionKey::for_api_key("p1", ModelFamily::Claude, "k1", sid);
    while eng.session_gates.peek(&gk).1 < 1 {
        tokio::task::yield_now().await;
    }

    // Switch #1: n1 fails with 500 + volatile UUID/timestamp/email -> cools n1, moves to n2!
    let mut a2 = req("req_poison", "p1", "m", sid);
    a2.attempt_no = 2;
    let r2 = eng
        .switch(SwitchRequest {
            release_lease_id: r1.lease_id,
            failure: FailureReport {
                http_status: 500,
                error_class: ErrorClass::Server5xx,
                error_signature: None,
                error_message: Some(
                    "Internal error req_abc12345 user alice@a.com uuid 550e8400-e29b-41d4-a716-446655440001 at 2026-11-27T08:00:01Z".to_owned()
                ),
                retry_after_sec: Some(90),
                quota_headers: None,
                cooldown_scope: None,
                exit_id: None,
                ..Default::default()
            },
            next_attempt: a2,
        })
        .await
        .unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:n2");
    assert!(
        eng.node_health_snapshot("claude_vm:n1").0 > 0,
        "n1 cooled after 1st hit"
    );

    // Switch #2: n2 fails with SAME normalized 500 signature (different UUID/req_id/email/timestamp)!
    let mut a3 = req("req_poison", "p1", "m", sid);
    a3.attempt_no = 3;
    let err = eng
        .switch(SwitchRequest {
            release_lease_id: r2.lease_id,
            failure: FailureReport {
                http_status: 500,
                error_class: ErrorClass::Server5xx,
                error_signature: None,
                error_message: Some(
                    "Internal error req_xyz98765 user bob@b.org uuid 11111111-2222-3333-4444-555555555555 at 2026-11-27T08:00:02Z".to_owned()
                ),
                retry_after_sec: Some(90),
                quota_headers: None,
                cooldown_scope: None,
                exit_id: None,
                ..Default::default()
            },
            next_attempt: a3,
        })
        .await
        .err()
        .unwrap();

    assert_eq!(err.code(), ErrorCode::PoisonAbort);
    assert_eq!(err.http_status_code(), 422);

    // BOTH n1 and n2 MUST have their cooldowns, 30s transient bans & failure counts rolled back!
    assert_eq!(eng.node_health_snapshot("claude_vm:n1").0, 0);
    assert_eq!(eng.node_health_snapshot("claude_vm:n1").3, 0);
    assert_eq!(eng.node_health_snapshot("claude_vm:n2").0, 0);
    assert_eq!(eng.node_health_snapshot("claude_vm:n2").3, 0);
    assert_eq!(eng.transient_ban_snapshot("claude_vm:n1"), (0, None, None));
    assert_eq!(eng.transient_ban_snapshot("claude_vm:n2"), (0, None, None));

    // And queued R2 MUST wake immediately because PoisonAbort dropped GateHoldGuard!
    let r_follow = tokio::time::timeout(Duration::from_secs(1), h_r2)
        .await
        .expect("R2 must wake on PoisonAbort")
        .unwrap()
        .unwrap();
    assert_eq!(
        r_follow.selected_node.node_key, "claude_vm:n1",
        "n1 is healthy again after rollback"
    );
    release_ok(&eng, &r_follow.lease_id);
}

pub(super) async fn kernel_busy_never_contributes_to_two_node_503_poison_abort() {
    for (first_class, second_class, expect_poison) in [
        (ErrorClass::KernelBusy, ErrorClass::KernelBusy, false),
        (ErrorClass::KernelBusy, ErrorClass::Server5xx, false),
        (ErrorClass::Server5xx, ErrorClass::KernelBusy, false),
        (ErrorClass::Server5xx, ErrorClass::Server5xx, true),
    ] {
        let pool = PoolConfig {
            id: CompactString::const_new("p1"),
            members: vec![
                member("claude_vm:n1", "n1", MemberRole::Active, 1),
                member("claude_vm:n2", "n2", MemberRole::Active, 2),
                member("claude_vm:n3", "n3", MemberRole::Active, 3),
            ],
            ..Default::default()
        };
        let eng = boot_pool(
            EngineOptions::default(),
            pool,
            vec![
                node_cfg("claude_vm:n1", "n1", 9, 10, 4, 4),
                node_cfg("claude_vm:n2", "n2", 8, 10, 4, 4),
                node_cfg("claude_vm:n3", "n3", 7, 10, 4, 4),
            ],
            vec![],
        );
        let seed = eng.acquire(req("req_seed", "p1", "m", "s1")).await.unwrap();
        release_ok(&eng, &seed.lease_id);

        let mut attempt = req("req_503", "p1", "m", "s1");
        let first = eng.acquire(attempt.clone()).await.unwrap();
        assert_eq!(first.selected_node.node_key, "claude_vm:n1");
        attempt.attempt_no = 2;
        let failure = |error_class| FailureReport {
            http_status: 503,
            error_class,
            error_signature: Some("runtime_queue_full".to_owned()),
            ..Default::default()
        };
        let second = eng
            .switch(SwitchRequest {
                release_lease_id: first.lease_id,
                failure: failure(first_class),
                next_attempt: attempt.clone(),
            })
            .await
            .unwrap();
        assert_eq!(second.selected_node.node_key, "claude_vm:n2");
        attempt.attempt_no = 3;
        attempt.exclude_nodes.push(first.selected_node.node_key);
        let third = eng
            .switch(SwitchRequest {
                release_lease_id: second.lease_id,
                failure: failure(second_class),
                next_attempt: attempt,
            })
            .await;
        if expect_poison {
            let error = third.unwrap_err();
            assert_eq!(error.code(), ErrorCode::PoisonAbort);
            assert_eq!(error.http_status_code(), 422);
        } else {
            let third = third.expect("busy nodes must not contribute to PoisonAbort");
            assert_eq!(third.selected_node.node_key, "claude_vm:n3");
        }
    }
}

pub(super) async fn overloaded_529_does_not_falsely_trigger_poison_abort() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
            member("claude_vm:n3", "n3", MemberRole::Active, 3),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:n1", "n1", 9, 10, 4, 4),
            node_cfg("claude_vm:n2", "n2", 8, 10, 4, 4),
            node_cfg("claude_vm:n3", "n3", 7, 10, 4, 4),
        ],
        vec![],
    );

    let r1 = eng
        .acquire(req("req_529", "p1", "m", "s529"))
        .await
        .unwrap();
    let mut a2 = req("req_529", "p1", "m", "s529");
    a2.attempt_no = 2;
    let r2 = eng
        .switch(SwitchRequest {
            release_lease_id: r1.lease_id,
            failure: FailureReport {
                http_status: 529,
                error_class: ErrorClass::Overloaded529,
                error_message: Some("Overloaded".to_owned()),
                ..Default::default()
            },
            next_attempt: a2,
        })
        .await
        .unwrap();

    let mut a3 = req("req_529", "p1", "m", "s529");
    a3.attempt_no = 3;
    let r3 = eng
        .switch(SwitchRequest {
            release_lease_id: r2.lease_id,
            failure: FailureReport {
                http_status: 529,
                error_class: ErrorClass::Overloaded529,
                error_message: Some("Overloaded".to_owned()),
                ..Default::default()
            },
            next_attempt: a3,
        })
        .await
        .expect("529 overloaded should continue failover to n3, not PoisonAbort");
    assert_eq!(r3.selected_node.node_key, "claude_vm:n3");
    release_ok(&eng, &r3.lease_id);
}

pub(super) fn poison_normalize_strips_uuids_emails_reqids_timestamps_and_numbers() {
    let s1 = scheduler_core::health::normalize_error_signature(
        500,
        None,
        Some(
            "boom req_aaaa1111 user a@b.com id 550e8400-e29b-41d4-a716-446655440000 at 2026-11-27T01:02:03Z ts 1764201234567",
        ),
    );
    let s2 = scheduler_core::health::normalize_error_signature(
        500,
        None,
        Some(
            "boom req_zzzz9999 user x@y.io id 11111111-2222-3333-4444-555555555555 at 2026-12-01T11:22:33Z ts 9999999999999",
        ),
    );
    let s3 = scheduler_core::health::normalize_error_signature(
        403,
        None,
        Some(
            "boom req_zzzz9999 user x@y.io id 11111111-2222-3333-4444-555555555555 at 2026-12-01T11:22:33Z ts 9999999999999",
        ),
    );
    assert_eq!(s1, s2);
    assert_ne!(
        s1, s3,
        "different http_status must produce distinct signature"
    );
}

pub(super) async fn poison_different_error_signatures_do_not_trigger_abort() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
            member("claude_vm:n3", "n3", MemberRole::Active, 3),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:n1", "n1", 9, 10, 4, 4),
            node_cfg("claude_vm:n2", "n2", 8, 10, 4, 4),
            node_cfg("claude_vm:n3", "n3", 7, 10, 4, 4),
        ],
        vec![],
    );

    let r1 = eng
        .acquire(req("req_diff", "p1", "m", "sdiff"))
        .await
        .unwrap();
    let mut a2 = req("req_diff", "p1", "m", "sdiff");
    a2.attempt_no = 2;
    let r2 = eng
        .switch(SwitchRequest {
            release_lease_id: r1.lease_id,
            failure: FailureReport {
                http_status: 500,
                error_class: ErrorClass::Server5xx,
                error_message: Some("upstream gateway timeout alpha".to_owned()),
                ..Default::default()
            },
            next_attempt: a2,
        })
        .await
        .unwrap();

    let mut a3 = req("req_diff", "p1", "m", "sdiff");
    a3.attempt_no = 3;
    let r3 = eng
        .switch(SwitchRequest {
            release_lease_id: r2.lease_id,
            failure: FailureReport {
                http_status: 502,
                error_class: ErrorClass::Server5xx,
                error_message: Some("bad gateway beta".to_owned()),
                ..Default::default()
            },
            next_attempt: a3,
        })
        .await
        .expect("distinct signatures must not trigger PoisonAbort");
    assert_eq!(r3.selected_node.node_key, "claude_vm:n3");
    assert!(eng.poison_tracker_len() >= 1);
    release_ok(&eng, &r3.lease_id);
}

pub(super) async fn google_auth_dead_node_never_probes_and_evicts_sticky_sessions() {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 9, 10, 4, 8);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut g2 = node_cfg("gemini_env:g2", "g2", 8, 10, 4, 8);
    g2.node_type = NodeType::GeminiEnv;
    g2.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 0);
    m1.node_type = NodeType::GeminiEnv;
    let mut m2 = member("gemini_env:g2", "g2", MemberRole::Active, 1);
    m2.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_auth"),
        provider_scope: ProviderScope::Google,
        session_sticky_enabled: true,
        queue_wait_ms: 0,
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1, g2], vec![]);

    let gem_req = |rid: &str, sid: &str| {
        let mut r = req(rid, "p_gem_auth", "gemini-2.5-pro", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("google");
        r
    };

    // 1. Bind & commit sticky session on g1.
    let l1 = eng.acquire(gem_req("ga_1", "sess_ga")).await.unwrap();
    assert_eq!(l1.selected_node.node_key, "gemini_env:g1");
    eng.commit(CommitRequest {
        lease_id: l1.lease_id.clone(),
    });
    release_ok(&eng, &l1.lease_id);

    // 2. Subsequent turn hits HTTP 403 AuthError on g1 -> sticky must disconnect immediately.
    let l2 = eng.acquire(gem_req("ga_2", "sess_ga")).await.unwrap();
    assert_eq!(l2.selected_node.node_key, "gemini_env:g1");
    eng.commit(CommitRequest {
        lease_id: l2.lease_id.clone(),
    });
    eng.release(ReleaseRequest {
        lease_id: l2.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(403),
        error_class: Some(ErrorClass::AuthError),
        error_signature: Some("validation_required".to_owned()),
        error_message: Some("VALIDATION_REQUIRED".to_owned()),
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    assert_eq!(
        eng.query_sticky(&StickyQuery {
            node_key: Some(CompactString::const_new("gemini_env:g1")),
            record_reset: Some(false),
            ..Default::default()
        })
        .total,
        0,
        "auth_error on g1 must disconnect sticky sessions pinned to g1"
    );

    // 3. Even when g2 is also unschedulable (all nodes down -> probeOne path),
    //    AuthDead g1 MUST NEVER be dispatched via probeOne!
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("gemini_env:g2"),
            schedulable: Some(false),
            unschedulable_reason: Some(Some(CompactString::const_new("manual_off"))),
            ..Default::default()
        }],
    });
    let err = eng.acquire(gem_req("ga_3", "sess_probe_check")).await;
    assert!(
        err.is_err(),
        "AuthDead node in auth_error cooldown must never enter probeOne"
    );
}

pub(super) async fn auth_error_403_across_two_healthy_google_nodes_never_triggers_poison_abort_or_rollback()
 {
    let pool = PoolConfig {
        id: CompactString::const_new("__virtual_gemini__"),
        main_pool: Some(scheduler_proto::MainPoolKind::Google),
        provider_scope: scheduler_proto::ProviderScope::Google,
        intra_tier_strategy: IntraTierStrategy::Balanced,
        session_sticky_enabled: true,
        session_ttl_seconds: 300,
        members: vec![
            member("gemini_env:g1", "g1", MemberRole::Active, 1),
            member("gemini_env:g2", "g2", MemberRole::Active, 2),
            member("gemini_env:g3", "g3", MemberRole::Active, 3),
        ],
        ..Default::default()
    };
    let mut g1 = node_cfg("gemini_env:g1", "g1", 10, 10, 4, 20);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut g2 = node_cfg("gemini_env:g2", "g2", 10, 10, 4, 20);
    g2.node_type = NodeType::GeminiEnv;
    g2.provider = Provider::Google;
    let mut g3 = node_cfg("gemini_env:g3", "g3", 10, 10, 4, 20);
    g3.node_type = NodeType::GeminiEnv;
    g3.provider = Provider::Google;

    let eng = boot_pool(EngineOptions::default(), pool, vec![g1, g2, g3], vec![]);

    let make_gem_req = |rid: &str, sid: &str, attempt_no: u32| {
        let mut r = req(rid, "__virtual_gemini__", "gemini-4-hydrogen", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("google.gemini");
        r.attempt_no = attempt_no;
        r
    };

    // Prime provider health via a real 200 on one request so poison_tracker is armed.
    let ok_lease = eng
        .acquire(make_gem_req("prime_ok", "sess_prime", 1))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: ok_lease.lease_id.clone(),
    });
    release_ok(&eng, &ok_lease.lease_id);

    // Request hits two distinct Google nodes returning identical 403 AuthError bodies:
    // MUST NOT PoisonAbort, MUST keep cooldowns on both failed nodes, and MUST fail over to 3rd node!
    let r1 = eng
        .acquire(make_gem_req("req_auth_403", "sess_failover", 1))
        .await
        .unwrap();
    let n1 = r1.selected_node.node_key.clone();
    let r2 = eng
        .switch(SwitchRequest {
            release_lease_id: r1.lease_id,
            failure: FailureReport {
                http_status: 403,
                error_class: ErrorClass::AuthError,
                error_signature: Some("upstream_403".to_owned()),
                error_message: Some("PERMISSION_DENIED: account unauthorized".to_owned()),
                ..Default::default()
            },
            next_attempt: make_gem_req("req_auth_403", "sess_failover", 2),
        })
        .await
        .expect("first 403 AuthError must switch to 2nd node");
    let n2 = r2.selected_node.node_key.clone();
    assert_ne!(n1, n2);

    let r3 = eng
        .switch(SwitchRequest {
            release_lease_id: r2.lease_id,
            failure: FailureReport {
                http_status: 403,
                error_class: ErrorClass::AuthError,
                error_signature: Some("upstream_403".to_owned()),
                error_message: Some("PERMISSION_DENIED: account unauthorized".to_owned()),
                ..Default::default()
            },
            next_attempt: make_gem_req("req_auth_403", "sess_failover", 3),
        })
        .await
        .expect("identical 403 AuthError on 2nd node must NOT trigger PoisonAbort; must fail over to 3rd node");
    let n3 = r3.selected_node.node_key.clone();
    assert_ne!(n3, n1);
    assert_ne!(n3, n2);

    let now = scheduler_core::now_ms();
    assert!(
        eng.node_health_snapshot(n1.as_str()).0 > now,
        "1st failed node cooldown must NOT be rolled back"
    );
    assert!(
        eng.node_health_snapshot(n2.as_str()).0 > now,
        "2nd failed node cooldown must NOT be rolled back"
    );
    release_ok(&eng, &r3.lease_id);
}

pub(super) async fn non_account_403_auth_error_across_two_healthy_nodes_triggers_poison_abort_and_rolls_back()
 {
    let pool = PoolConfig {
        id: CompactString::const_new("p_poison_403"),
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
            member("claude_vm:n3", "n3", MemberRole::Active, 3),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:n1", "n1", 9, 10, 4, 4),
            node_cfg("claude_vm:n2", "n2", 8, 10, 4, 4),
            node_cfg("claude_vm:n3", "n3", 7, 10, 4, 4),
        ],
        vec![],
    );

    // Prime provider health so poison_tracker is armed.
    let prime = eng
        .acquire(req(
            "req_prime_403",
            "p_poison_403",
            "claude-sonnet-4-6",
            "sess_p",
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: prime.lease_id.clone(),
    });
    release_ok(&eng, &prime.lease_id);

    let r1 = eng
        .acquire(req(
            "req_toxic_403",
            "p_poison_403",
            "claude-sonnet-4-6",
            "sess_t",
        ))
        .await
        .unwrap();
    let n1 = r1.selected_node.node_key.clone();

    let mut a2 = req(
        "req_toxic_403",
        "p_poison_403",
        "claude-sonnet-4-6",
        "sess_t",
    );
    a2.attempt_no = 2;
    let r2 = eng
        .switch(SwitchRequest {
            release_lease_id: r1.lease_id,
            failure: FailureReport {
                http_status: 403,
                error_class: ErrorClass::AuthError,
                error_signature: Some("toxic_forbidden_payload".to_owned()),
                error_message: Some(
                    "toxic request rejected identically across healthy slots".to_owned(),
                ),
                retry_after_sec: Some(180),
                exit_id: Some("proxy-n1".to_owned()),
                ..Default::default()
            },
            next_attempt: a2,
        })
        .await
        .expect("1st 403 hop switches to 2nd healthy node");
    let n2 = r2.selected_node.node_key.clone();
    assert_ne!(n1, n2);
    assert!(
        eng.node_health_snapshot(n1.as_str()).0 > 0,
        "1st node cooled prior to poison confirmation"
    );

    let mut a3 = req(
        "req_toxic_403",
        "p_poison_403",
        "claude-sonnet-4-6",
        "sess_t",
    );
    a3.attempt_no = 3;
    let err = eng
        .switch(SwitchRequest {
            release_lease_id: r2.lease_id,
            failure: FailureReport {
                http_status: 403,
                error_class: ErrorClass::AuthError,
                error_signature: Some("toxic_forbidden_payload".to_owned()),
                error_message: Some(
                    "toxic request rejected identically across healthy slots".to_owned(),
                ),
                retry_after_sec: Some(180),
                exit_id: Some("proxy-n2".to_owned()),
                ..Default::default()
            },
            next_attempt: a3,
        })
        .await
        .expect_err("2nd independent healthy node with identical non-account 403 must PoisonAbort");
    assert_eq!(err.code(), ErrorCode::PoisonAbort);
    assert_eq!(err.http_status_code(), 422);

    assert_eq!(
        eng.node_health_snapshot(n1.as_str()).0,
        0,
        "1st node cooldown must be rolled back on PoisonAbort"
    );
    assert_eq!(
        eng.node_health_snapshot(n2.as_str()).0,
        0,
        "2nd node cooldown must be rolled back on PoisonAbort"
    );
    let delta = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        delta
            .penalty_deletes
            .iter()
            .any(|d| d.node_key == n1 && d.model_scope == "*"),
        "persisted node penalty delete must be emitted for 1st node"
    );
    assert!(
        delta
            .penalty_deletes
            .iter()
            .any(|d| d.node_key == n2 && d.model_scope == "*"),
        "persisted node penalty delete must be emitted for 2nd node"
    );
}

pub(super) async fn wording_only_ban_403_in_enforce_mode_never_triggers_poison_abort_or_rolls_back()
{
    let pool = PoolConfig {
        id: CompactString::const_new("p_ban_403"),
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
            member("claude_vm:n3", "n3", MemberRole::Active, 3),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:n1", "n1", 9, 10, 4, 4),
            node_cfg("claude_vm:n2", "n2", 8, 10, 4, 4),
            node_cfg("claude_vm:n3", "n3", 7, 10, 4, 4),
        ],
        vec![],
    );

    let prime = eng
        .acquire(req(
            "req_prime_ban",
            "p_ban_403",
            "claude-sonnet-4-6",
            "sess_pb",
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: prime.lease_id.clone(),
    });
    release_ok(&eng, &prime.lease_id);

    let r1 = eng
        .acquire(req(
            "req_ban_403",
            "p_ban_403",
            "claude-sonnet-4-6",
            "sess_b",
        ))
        .await
        .unwrap();
    let n1 = r1.selected_node.node_key.clone();

    let mut a2 = req("req_ban_403", "p_ban_403", "claude-sonnet-4-6", "sess_b");
    a2.attempt_no = 2;
    let r2 = eng
        .switch(SwitchRequest {
            release_lease_id: r1.lease_id,
            failure: FailureReport {
                http_status: 403,
                error_class: ErrorClass::AuthError,
                error_signature: Some("ban_suspected".to_owned()),
                error_message: Some("Your account has been disabled".to_owned()),
                wording_only_ban: true,
                exit_id: Some("proxy-n1".to_owned()),
                ..Default::default()
            },
            next_attempt: a2,
        })
        .await
        .expect("1st wording-only ban 403 must switch to 2nd node");
    let n2 = r2.selected_node.node_key.clone();
    assert_ne!(n1, n2);

    let mut a3 = req("req_ban_403", "p_ban_403", "claude-sonnet-4-6", "sess_b");
    a3.attempt_no = 3;
    let r3 = eng
        .switch(SwitchRequest {
            release_lease_id: r2.lease_id,
            failure: FailureReport {
                http_status: 403,
                error_class: ErrorClass::AuthError,
                error_signature: Some("ban_suspected".to_owned()),
                error_message: Some("Your account has been disabled".to_owned()),
                wording_only_ban: true,
                exit_id: Some("proxy-n2".to_owned()),
                ..Default::default()
            },
            next_attempt: a3,
        })
        .await
        .expect(
            "2nd wording-only ban 403 must NOT trigger PoisonAbort; must fail over to 3rd node",
        );
    let n3 = r3.selected_node.node_key.clone();
    assert_ne!(n3, n1);
    assert_ne!(n3, n2);

    let now = scheduler_core::now_ms();
    assert!(
        eng.node_health_snapshot(n1.as_str()).0 > now,
        "1st suspected-ban node cooldown must remain active"
    );
    assert!(
        eng.node_health_snapshot(n2.as_str()).0 > now,
        "2nd suspected-ban node cooldown must remain active"
    );
    release_ok(&eng, &r3.lease_id);
}

pub(super) async fn control_plane_oauth_revoked_recovers_via_telemetry_and_unrest_without_overriding_manual_disabled()
 {
    let vm1 = node_cfg("claude_vm:vm31", "vm31", 1, 10, 2, 4);
    let m1 = member("claude_vm:vm31", "vm31", MemberRole::Active, 1);
    let pool = PoolConfig {
        id: CompactString::const_new("p_auth_recover"),
        provider_scope: ProviderScope::Anthropic,
        members: vec![m1],
        ..Default::default()
    };

    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![vm1],
            pools: vec![pool],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    eng.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);

    // 1. ControlPlane reports `oauth_revoked` (e.g. OAuth refresh failed in Node).
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm31"),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("oauth_revoked"))),
                ..Default::default()
            }],
        },
    );
    let snap_revoked = eng.live_snapshot();
    let n_revoked = snap_revoked
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm31")
        .unwrap();
    assert!(!n_revoked.schedulable);
    assert!(
        n_revoked
            .unavailable_reasons
            .contains(&UnavailableReason::AuthDead),
        "expected AuthDead while oauth_revoked, got {:?}",
        n_revoked.unavailable_reasons
    );

    // 2. Operator re-authorizes slot; ControlPlane reports `schedulable=true, unschedulable_reason=null`.
    //    Because ControlPlane (not DataPlane) set `oauth_revoked`, it must immediately recover.
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm31"),
                schedulable: Some(true),
                unschedulable_reason: Some(None),
                ..Default::default()
            }],
        },
    );
    let snap_reauthed = eng.live_snapshot();
    let n_reauthed = snap_reauthed
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm31")
        .unwrap();
    assert!(
        n_reauthed.schedulable,
        "ControlPlane must clear its own oauth_revoked state once re-authorized"
    );
    assert_eq!(n_reauthed.unschedulable_reason, None);
    assert!(
        n_reauthed.unavailable_reasons.is_empty(),
        "expected empty unavailable_reasons after recovery, got {:?}",
        n_reauthed.unavailable_reasons
    );

    // 3. Explicit `/internal/v1/admin/unrest` also clears ControlPlane-written `oauth_revoked`.
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm31"),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("oauth_revoked"))),
                ..Default::default()
            }],
        },
    );
    let unrest = eng.unrest(UnrestRequest {
        node_key: CompactString::const_new("claude_vm:vm31"),
        model_scope: None,
        permanent_only: false,
        ..Default::default()
    });
    assert!(unrest.ok);
    assert!(unrest.cleared_cooldowns >= 1);
    let snap_unrested = eng.live_snapshot();
    let n_unrested = snap_unrested
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm31")
        .unwrap();
    assert!(
        n_unrested.schedulable,
        "admin unrest must clear stale oauth_revoked unschedulable state"
    );
    assert_eq!(n_unrested.unschedulable_reason, None);

    // 4. Guard: manual `disabled` must NOT be flipped open by `/internal/v1/admin/unrest`.
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm31"),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("disabled"))),
                ..Default::default()
            }],
        },
    );
    let unrest_manual = eng.unrest(UnrestRequest {
        node_key: CompactString::const_new("claude_vm:vm31"),
        model_scope: None,
        permanent_only: false,
        ..Default::default()
    });
    assert!(unrest_manual.ok);
    let snap_manual = eng.live_snapshot();
    let n_manual = snap_manual
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm31")
        .unwrap();
    assert!(
        !n_manual.schedulable,
        "manual disabled slot must remain unschedulable across admin unrest"
    );
    assert_eq!(n_manual.unschedulable_reason.as_deref(), Some("disabled"));
}

pub(super) async fn fable_7d_oi_quota_exhausted_cools_only_fable_family_and_keeps_opus_sonnet_haiku_schedulable()
 {
    let c1 = node_cfg("claude_vm:vm1", "vm1", 10, 10, 4, 8);
    let c2 = node_cfg("claude_vm:vm2", "vm2", 5, 10, 4, 8);
    let pool = PoolConfig {
        id: CompactString::const_new("p_claude_fable_oi"),
        provider_scope: ProviderScope::Anthropic,
        members: vec![
            member("claude_vm:vm1", "vm1", MemberRole::Active, 1),
            member("claude_vm:vm2", "vm2", MemberRole::Active, 2),
        ],
        ..Default::default()
    };

    use scheduler_core::ManualClock;

    let now_ms = 1_700_000_000_000;
    let clock = Arc::new(ManualClock::new(now_ms));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_fable_oi"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![c1.clone(), c2.clone()],
            pools: vec![pool.clone()],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // 1. Acquire `claude-fable-5-2` on primary tier-1 `vm1` and report 7d_oi Fable weekly limit 429.
    let mut r_fable = req(
        "r_fable_1",
        "p_claude_fable_oi",
        "claude-fable-5-2",
        "sess_f1",
    );
    r_fable.is_fable_model = true;
    let l1 = eng.acquire(r_fable).await.unwrap();
    assert_eq!(l1.selected_node.node_key, "claude_vm:vm1");

    eng.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        error_signature: Some("fable_rate_limited".to_owned()),
        error_message: Some("Fable weekly limit reached".to_owned()),
        retry_after_sec: Some(100_249),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: Some(QuotaHeaders {
            quota_util_5h_pct: Some(0.0),
            quota_util_7d_pct: Some(55.0),
            resets_at_ms: Some(now_ms + 100_249_000),
            ..Default::default()
        }),
        cooldown_scope: Some(CompactString::const_new("group:fable")),
        exit_id: None,
        ..Default::default()
    });

    let snap = eng.live_snapshot();
    let n1 = snap
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm1")
        .unwrap();
    assert_eq!(
        n1.node_cooldown_until_ms, 0,
        "Fable 7d_oi 429 must NOT apply node-wide (*) cooldown"
    );
    assert_eq!(n1.active_model_cooldowns, 1);
    assert_eq!(n1.model_cooldowns[0].model_scope, "group:fable");
    assert_eq!(n1.model_cooldowns[0].reason, "quota_exhausted");

    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert_eq!(drained.penalty_upserts.len(), 1);
    assert_eq!(drained.penalty_upserts[0].model_scope, "group:fable");
    assert!(!drained.penalty_upserts.iter().any(|p| p.model_scope == "*"));

    // 2. Opus, Sonnet, and Haiku remain immediately schedulable on `vm1` and completing them
    //    must NOT clear `vm1`'s Fable family cooldown.
    for (idx, regular_model) in ["claude-opus-5-5", "claude-sonnet-4-6", "claude-haiku-5-5"]
        .into_iter()
        .enumerate()
    {
        let acq = eng
            .acquire(req(
                &format!("r_reg_{idx}"),
                "p_claude_fable_oi",
                regular_model,
                &format!("sess_reg_{idx}"),
            ))
            .await
            .expect("regular Claude models must stay schedulable while only 7d_oi is exhausted");
        assert_eq!(acq.selected_node.node_key, "claude_vm:vm1");
        eng.commit(CommitRequest {
            lease_id: acq.lease_id.clone(),
        });
        release_ok(&eng, &acq.lease_id);
    }

    // 3. Any Fable variant (`claude-fable-5-2` or `claude-fable-5-5`) skips `vm1` and routes to `vm2`.
    for (idx, fable_variant) in ["claude-fable-5-2", "claude-fable-5-5"]
        .into_iter()
        .enumerate()
    {
        let mut rf = req(
            &format!("r_fable_next_{idx}"),
            "p_claude_fable_oi",
            fable_variant,
            &format!("sess_fn_{idx}"),
        );
        rf.is_fable_model = true;
        let acq_f = eng.acquire(rf).await.unwrap();
        assert_eq!(
            acq_f.selected_node.node_key, "claude_vm:vm2",
            "{fable_variant} must skip group:fable-cooled vm1 and spill to vm2"
        );
        release_ok(&eng, &acq_f.lease_id);
    }

    // 4. Restart hydration from persisted `scheduler_node_penalties` (`model_scope = "group:fable"`)
    //    keeps `vm1` open for Haiku while blocking Fable.
    let eng_restarted = SchedulerEngine::with_clock(EngineOptions::default(), clock);
    eng_restarted.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_fable_oi_2"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![c1, c2],
            pools: vec![pool],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: drained.penalty_upserts,
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    let haiku_after = eng_restarted
        .acquire(req(
            "r_haiku_restart",
            "p_claude_fable_oi",
            "claude-haiku-5-5",
            "s_hr",
        ))
        .await
        .unwrap();
    assert_eq!(haiku_after.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng_restarted, &haiku_after.lease_id);

    let fable_after = eng_restarted
        .acquire(req(
            "r_fable_restart",
            "p_claude_fable_oi",
            "claude-fable-5-2",
            "s_fr",
        ))
        .await
        .unwrap();
    assert_eq!(fable_after.selected_node.node_key, "claude_vm:vm2");
    release_ok(&eng_restarted, &fable_after.lease_id);
}

/// Two-node Claude pool with a manual clock, used by the Fable `7d_oi` cooldown-scope tests.
fn boot_fable_scope_engine(
    controller_epoch: &'static str,
    now_ms: u64,
) -> (Arc<SchedulerEngine>, Arc<scheduler_core::ManualClock>) {
    let pool = PoolConfig {
        id: CompactString::const_new("p_fable_scope"),
        provider_scope: ProviderScope::Anthropic,
        members: vec![
            member("claude_vm:vm1", "vm1", MemberRole::Active, 1),
            member("claude_vm:vm2", "vm2", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let clock = Arc::new(scheduler_core::ManualClock::new(now_ms));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new(controller_epoch),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                node_cfg("claude_vm:vm1", "vm1", 10, 10, 4, 8),
                node_cfg("claude_vm:vm2", "vm2", 5, 10, 4, 8),
            ],
            pools: vec![pool],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    (eng, clock)
}

/// Acquire a Fable request on `vm1`, fail it with a 429 `quota_exhausted` carrying the given
/// `cooldown_scope` / `error_signature`, and return `vm1`'s node-wide cooldown deadline plus the
/// model scopes it now holds an active cooldown for.
async fn fable_429_on_vm1(
    eng: &Arc<SchedulerEngine>,
    req_id: &str,
    cooldown_scope: Option<&str>,
    error_signature: &str,
    now_ms: u64,
) -> (u64, Vec<String>) {
    let mut r = req(req_id, "p_fable_scope", "claude-fable-5-2", req_id);
    r.is_fable_model = true;
    let lease = eng.acquire(r).await.unwrap();
    assert_eq!(lease.selected_node.node_key, "claude_vm:vm1");
    eng.release(ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        error_signature: Some(error_signature.to_owned()),
        error_message: Some("429".to_owned()),
        retry_after_sec: Some(100_249),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: Some(QuotaHeaders {
            quota_util_5h_pct: Some(0.0),
            quota_util_7d_pct: Some(55.0),
            resets_at_ms: Some(now_ms + 100_249_000),
            ..Default::default()
        }),
        cooldown_scope: cooldown_scope.map(CompactString::from),
        exit_id: None,
        ..Default::default()
    });
    let snap = eng.live_snapshot();
    let n1 = snap
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm1")
        .unwrap();
    (
        n1.node_cooldown_until_ms,
        n1.model_cooldowns
            .iter()
            .map(|m| m.model_scope.to_string())
            .collect(),
    )
}

pub(super) async fn fable_429_scope_comes_from_signature_or_explicit_fable_alias_not_from_default()
{
    let now_ms = 1_700_000_000_000;

    // The unified dataplane path reports no `cooldown_scope`, only the classified signature:
    // `fable_rate_limited` alone must be enough to confine the cooldown to the Fable family.
    let (eng, _) = boot_fable_scope_engine("ep_fable_sig", now_ms);
    let (node_cd, scopes) = fable_429_on_vm1(&eng, "sig", None, "fable_rate_limited", now_ms).await;
    assert_eq!(node_cd, 0, "signature alone must not lock the node");
    assert_eq!(scopes, vec!["group:fable".to_owned()]);
    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert_eq!(drained.penalty_upserts.len(), 1);
    assert_eq!(drained.penalty_upserts[0].model_scope, "group:fable");

    // Any other 429 reason with no scope keeps the node-wide default.
    let (eng, _) = boot_fable_scope_engine("ep_fable_default", now_ms);
    let (node_cd, scopes) =
        fable_429_on_vm1(&eng, "default", None, "account_quota_exhausted", now_ms).await;
    assert!(
        node_cd > now_ms,
        "non-Fable quota exhaustion stays node-wide"
    );
    assert!(scopes.is_empty());

    // An explicit `fable` / `group:fable` scope (any case) is normalised to the family key,
    // which is what admission matches; an arbitrary explicit scope is kept as given.
    for (i, alias) in ["fable", "FABLE", "group:fable"].into_iter().enumerate() {
        let (eng, _) = boot_fable_scope_engine("ep_fable_alias", now_ms);
        let (node_cd, scopes) = fable_429_on_vm1(
            &eng,
            &format!("alias{i}"),
            Some(alias),
            "account_quota_exhausted",
            now_ms,
        )
        .await;
        assert_eq!(node_cd, 0, "{alias}");
        assert_eq!(scopes, vec!["group:fable".to_owned()], "{alias}");
    }
    // Admission matches the Fable family case-insensitively: a mixed-case model name is still
    // blocked by a `group:fable` cooldown, while a non-Fable model on the same node is not.
    let (eng, _) = boot_fable_scope_engine("ep_fable_case", now_ms);
    let (node_cd, scopes) =
        fable_429_on_vm1(&eng, "case", None, "fable_rate_limited", now_ms).await;
    assert_eq!(node_cd, 0);
    assert_eq!(scopes, vec!["group:fable".to_owned()]);
    let mut mixed = req("mixed", "p_fable_scope", "Claude-FABLE-5-2", "s_mixed");
    mixed.is_fable_model = true;
    let acq = eng.acquire(mixed).await.unwrap();
    assert_eq!(
        acq.selected_node.node_key, "claude_vm:vm2",
        "mixed-case Fable model must skip the group:fable-cooled vm1"
    );
    release_ok(&eng, &acq.lease_id);
    let opus = eng
        .acquire(req("opus_case", "p_fable_scope", "Claude-Opus-5-5", "s_oc"))
        .await
        .unwrap();
    assert_eq!(opus.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &opus.lease_id);

    let (eng, _) = boot_fable_scope_engine("ep_fable_custom", now_ms);
    let (node_cd, scopes) = fable_429_on_vm1(
        &eng,
        "custom",
        Some("claude-fable-5-2"),
        "account_quota_exhausted",
        now_ms,
    )
    .await;
    assert_eq!(node_cd, 0);
    assert_eq!(scopes, vec!["claude-fable-5-2".to_owned()]);
}

pub(super) async fn fable_family_cooldown_is_cleared_by_a_later_successful_fable_request() {
    let now_ms = 1_700_000_000_000;
    let (eng, clock) = boot_fable_scope_engine("ep_fable_recover", now_ms);
    let (node_cd, scopes) = fable_429_on_vm1(&eng, "rec", None, "fable_rate_limited", now_ms).await;
    assert_eq!(node_cd, 0);
    assert_eq!(scopes, vec!["group:fable".to_owned()]);
    let first = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert_eq!(first.penalty_upserts.len(), 1);
    assert!(first.penalty_deletes.is_empty());

    // While active, a successful Opus request does not clear the Fable family cooldown.
    let opus = eng
        .acquire(req("opus", "p_fable_scope", "claude-opus-5-5", "s_opus"))
        .await
        .unwrap();
    assert_eq!(opus.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: opus.lease_id.clone(),
    });
    release_ok(&eng, &opus.lease_id);
    let snap = eng.live_snapshot();
    let n1 = snap
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm1")
        .unwrap();
    assert_eq!(n1.active_model_cooldowns, 1);

    // Once the window has passed, the next committed Fable request removes the expired
    // `group:fable` entry and queues the matching persisted-penalty delete.
    clock.advance_ms(100_249_000 + 1_000);
    let mut r = req("fable_after", "p_fable_scope", "claude-fable-5-2", "s_fa");
    r.is_fable_model = true;
    let acq = eng.acquire(r).await.unwrap();
    assert_eq!(acq.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: acq.lease_id.clone(),
    });
    release_ok(&eng, &acq.lease_id);
    let second = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        second
            .penalty_deletes
            .iter()
            .any(|d| d.node_key == "claude_vm:vm1" && d.model_scope == "group:fable"),
        "expected a group:fable penalty delete, got {:?}",
        second.penalty_deletes
    );
}

pub(super) async fn verification_required_dataplane_lock_survives_control_plane_telemetry_overwrites()
 {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 5, 10, 4, 8);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 0);
    m1.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("__virtual_gemini__"),
        main_pool: Some(scheduler_proto::MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 0,
        members: vec![m1],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1], vec![]);
    eng.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);

    eng.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:g1"),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("verification_required"))),
                ..Default::default()
            }],
        },
    );

    // ControlPlane sync attempts to flip `schedulable = true` back -> DataPlane lock must hold!
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:g1"),
                schedulable: Some(true),
                unschedulable_reason: Some(None),
                ..Default::default()
            }],
        },
    );

    let live = eng.live_snapshot();
    let g1_live = live
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap();
    assert!(!g1_live.schedulable);
    assert_eq!(
        g1_live.unschedulable_reason.as_deref(),
        Some("verification_required")
    );

    let mut gem_req = req("req_vr", "__virtual_gemini__", "gemini-2.5-pro", "sess_vr");
    gem_req.model_family = ModelFamily::Gemini;
    gem_req.protocol = CompactString::const_new("gemini");
    gem_req.no_queue = true;
    assert!(eng.acquire(gem_req).await.is_err());
}
