//! Tier ordering, active/standby precedence, SWRR, intra-tier strategies, held seats, quota headroom, probe budget, and telemetry.

use super::fixtures::{BAN_T0, boot_pool, member, node_cfg, release_err, release_ok, req};
use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

pub(super) async fn active_strictly_beats_standby_even_with_lower_tier() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:sb", "sb", MemberRole::Standby, 1),
            member("claude_vm:act", "act", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:sb", "sb", 10, 100, 4, 4),
            node_cfg("claude_vm:act", "act", 1, 1, 1, 1),
        ],
        vec![],
    );

    let r1 = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:act");

    // Once active is full, standby takes overflow
    let r2 = eng.acquire(req("r2", "p1", "m", "s2")).await.unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:sb");

    release_ok(&eng, &r1.lease_id);
    release_ok(&eng, &r2.lease_id);
}

pub(super) async fn strict_effective_weight_tier_descending_order() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:t3", "t3", MemberRole::Active, 1),
            member("claude_vm:t9", "t9", MemberRole::Active, 2),
            member("claude_vm:t6", "t6", MemberRole::Active, 3),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:t3", "t3", 3, 100, 1, 1),
            node_cfg("claude_vm:t9", "t9", 9, 1, 1, 1),
            node_cfg("claude_vm:t6", "t6", 6, 10, 1, 1),
        ],
        vec![],
    );

    let r1 = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    let r2 = eng.acquire(req("r2", "p1", "m", "s2")).await.unwrap();
    let r3 = eng.acquire(req("r3", "p1", "m", "s3")).await.unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:t9");
    assert_eq!(r2.selected_node.node_key, "claude_vm:t6");
    assert_eq!(r3.selected_node.node_key, "claude_vm:t3");

    release_ok(&eng, &r1.lease_id);
    release_ok(&eng, &r2.lease_id);
    release_ok(&eng, &r3.lease_id);
}

pub(super) async fn member_weight_override_and_auto_7d_reset_tier() {
    let mut m1 = member("claude_vm:v1", "v1", MemberRole::Active, 1);
    m1.weight_tier_override = Some(9);
    let m2 = member("claude_vm:v2", "v2", MemberRole::Active, 2);

    let mut n2 = node_cfg("claude_vm:v2", "v2", 2, 10, 4, 4);
    n2.weight_tier_mode = WeightTierMode::Auto7dReset;
    n2.auto_weight_tier = Some(7);

    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![node_cfg("claude_vm:v1", "v1", 2, 10, 4, 4), n2],
        vec![],
    );

    let exp = eng.explain(req("e1", "p1", "m", "s1")).await.unwrap();
    assert_eq!(exp.explain.order[0].node, "claude_vm:v1");
    assert_eq!(exp.explain.order[0].tier, 9);
    assert_eq!(exp.explain.order[1].node, "claude_vm:v2");
    assert_eq!(exp.explain.order[1].tier, 7);
}

pub(super) async fn live_7d_reset_telemetry_drives_auto_weight_tier_in_explain_acquire_and_live() {
    let day_ms = AUTO_WEIGHT_TIER_DAY_MS;
    let mut n_soon = node_cfg("claude_vm:soon", "soon", 1, 10, 4, 4);
    n_soon.weight_tier_mode = WeightTierMode::Auto7dReset;
    n_soon.auto_weight_tier = Some(1);

    let mut n_mid = node_cfg("claude_vm:mid", "mid", 1, 10, 4, 4);
    n_mid.weight_tier_mode = WeightTierMode::Auto7dReset;
    n_mid.auto_weight_tier = Some(1);

    let mut n_flat = node_cfg("claude_vm:flat", "flat", 1, 10, 4, 4);
    n_flat.weight_tier_mode = WeightTierMode::Manual;
    n_flat.auto_weight_tier = None;

    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:flat", "flat", MemberRole::Active, 1),
            member("claude_vm:mid", "mid", MemberRole::Active, 2),
            member("claude_vm:soon", "soon", MemberRole::Active, 3),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![n_flat, n_mid, n_soon],
        vec![],
    );
    let now = eng.now_ms();
    let reset_soon = now + 6 * 3_600_000; // < 24h -> tier 7
    let reset_mid = now + 3 * day_ms + 3_600_000; // 3d remaining -> tier 4

    eng.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![
                NodeTelemetryUpdate {
                    node_key: CompactString::const_new("claude_vm:soon"),
                    quota_reset_7d_at_ms: Some(Some(reset_soon)),
                    ..Default::default()
                },
                NodeTelemetryUpdate {
                    node_key: CompactString::const_new("claude_vm:mid"),
                    quota_reset_7d_at_ms: Some(Some(reset_mid)),
                    ..Default::default()
                },
                NodeTelemetryUpdate {
                    node_key: CompactString::const_new("claude_vm:flat"),
                    quota_reset_7d_at_ms: Some(Some(reset_soon)),
                    ..Default::default()
                },
            ],
        },
    );

    let exp = eng.explain(req("e_auto", "p1", "m", "s1")).await.unwrap();
    assert_eq!(exp.explain.order[0].node, "claude_vm:soon");
    assert_eq!(exp.explain.order[0].tier, 7);
    assert_eq!(exp.explain.order[1].node, "claude_vm:mid");
    assert_eq!(exp.explain.order[1].tier, 4);
    assert_eq!(exp.explain.order[2].node, "claude_vm:flat");
    assert_eq!(exp.explain.order[2].tier, 1);

    let acq = eng.acquire(req("a_auto", "p1", "m", "s2")).await.unwrap();
    assert_eq!(acq.selected_node.node_key, "claude_vm:soon");
    assert_eq!(acq.selected_node.effective_weight_tier, 7);
    release_ok(&eng, &acq.lease_id);

    let live = eng.live_snapshot();
    let live_soon = live
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:soon")
        .expect("soon node in live_snapshot");
    assert_eq!(live_soon.weight_tier, 7);
    assert_eq!(live_soon.quota_reset_7d_at_ms, Some(reset_soon));
    let live_flat = live
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:flat")
        .expect("flat node in live_snapshot");
    assert_eq!(live_flat.weight_tier, 1);
    assert_eq!(live_flat.quota_reset_7d_at_ms, Some(reset_soon));
}

pub(super) async fn swrr_distributes_proportionally_by_sub_weight() {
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
            node_cfg("claude_vm:a", "a", 8, 30, 8, 8),
            node_cfg("claude_vm:b", "b", 8, 10, 8, 8),
        ],
        vec![],
    );

    let mut counts: HashMap<String, usize> = HashMap::new();
    for i in 0..40 {
        let r = eng
            .acquire(req(&format!("r_{i}"), "p1", "m", &format!("s_{i}")))
            .await
            .unwrap();
        *counts
            .entry(r.selected_node.node_key.to_string())
            .or_insert(0) += 1;
        release_ok(&eng, &r.lease_id);
    }
    assert_eq!(counts["claude_vm:a"], 30);
    assert_eq!(counts["claude_vm:b"], 10);
}

pub(super) async fn explain_dry_run_never_mutates_swrr_or_inflight() {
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

    let first = eng
        .explain(req("e0", "p1", "m", "s0"))
        .await
        .unwrap()
        .selected_node
        .unwrap()
        .node_key;

    for i in 1..10 {
        let again = eng
            .explain(req(&format!("e{i}"), "p1", "m", &format!("s{i}")))
            .await
            .unwrap()
            .selected_node
            .unwrap()
            .node_key;
        assert_eq!(again, first, "dry-run explain must not advance SWRR cursor");
    }
    assert_eq!(eng.node_inflight("claude_vm:a"), 0);
    assert_eq!(eng.node_inflight("claude_vm:b"), 0);
    assert_eq!(eng.health().active_leases, 0);
}

pub(super) async fn move_round_compensates_swrr_for_sticky_hits_and_clamps_overflow() {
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
            node_cfg("claude_vm:a", "a", 8, 10, 8, 8),
            node_cfg("claude_vm:b", "b", 8, 10, 8, 8),
        ],
        vec![],
    );

    // Bind session s_sticky to node `a`
    let r0 = eng.acquire(req("r0", "p1", "m", "s_sticky")).await.unwrap();
    assert_eq!(r0.selected_node.node_key, "claude_vm:a");
    eng.commit(CommitRequest {
        lease_id: r0.lease_id.clone(),
    });
    release_ok(&eng, &r0.lease_id);

    // Hammer sticky hits on `a` 5 times -> MoveRound shifts SWRR credit to `b`!
    for i in 1..=5 {
        let r = eng
            .acquire(req(&format!("st_{i}"), "p1", "m", "s_sticky"))
            .await
            .unwrap();
        assert_eq!(r.selected_node.node_key, "claude_vm:a");
        assert_eq!(r.explain.affinity.why, Some(AffinityWhy::SessionHit));
        release_ok(&eng, &r.lease_id);
    }

    // Next fresh sessions MUST pick `b` multiple times to rebalance credit!
    let mut b_picks = 0;
    for i in 0..4 {
        let r = eng
            .acquire(req(&format!("new_{i}"), "p1", "m", &format!("s_new_{i}")))
            .await
            .unwrap();
        if r.selected_node.node_key == "claude_vm:b" {
            b_picks += 1;
        }
        release_ok(&eng, &r.lease_id);
    }
    assert!(
        b_picks >= 3,
        "MoveRound should bias new sessions to node b (got {b_picks}/4)"
    );
}

pub(super) async fn live_snapshot_attributes_session_queue_to_the_sticky_node_only() {
    // Two identical nodes; session s_sticky pins to `a` after one committed turn.
    let pool = PoolConfig {
        id: CompactString::const_new("p_q_attr"),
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

    // Establish the sticky pin on `a`.
    let r0 = eng
        .acquire(req("r0", "p_q_attr", "m", "s_sticky"))
        .await
        .unwrap();
    let pinned = r0.selected_node.node_key.clone();
    eng.commit(CommitRequest {
        lease_id: r0.lease_id.clone(),
    });
    release_ok(&eng, &r0.lease_id);
    let r1 = eng
        .acquire(req("r1", "p_q_attr", "m", "s_sticky"))
        .await
        .unwrap();
    assert_eq!(
        r1.selected_node.node_key, pinned,
        "session must stay pinned"
    );

    // A second turn of the same session now queues behind the in-flight holder.
    let r2 = tokio::spawn({
        let eng = eng.clone();
        async move { eng.acquire(req("r2", "p_q_attr", "m", "s_sticky")).await }
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let live = eng.live_snapshot();
    let depth_of = |key: &str| {
        live.nodes
            .iter()
            .find(|n| n.node_key.as_str() == key)
            .map(|n| n.session_queue_depth)
            .unwrap_or(u32::MAX)
    };
    assert_eq!(
        depth_of(pinned.as_str()),
        1,
        "the sticky node must carry the session-gate waiter"
    );
    let other = if pinned.as_str() == "claude_vm:a" {
        "claude_vm:b"
    } else {
        "claude_vm:a"
    };
    assert_eq!(
        depth_of(other),
        0,
        "an idle sibling must NOT inherit the queue (pool-level projection bug)"
    );

    drop(r2);
    release_ok(&eng, &r1.lease_id);
}

pub(super) async fn fill_ordered_and_balanced_intra_tier_strategies() {
    // 1. Fill: prefers loaded node that still has free capacity
    let pool_fill = PoolConfig {
        id: CompactString::const_new("p_fill"),
        intra_tier_strategy: IntraTierStrategy::Fill,
        members: vec![
            member("claude_vm:a", "a", MemberRole::Active, 1),
            member("claude_vm:b", "b", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng_fill = boot_pool(
        EngineOptions::default(),
        pool_fill,
        vec![
            node_cfg("claude_vm:a", "a", 8, 10, 4, 4),
            node_cfg("claude_vm:b", "b", 8, 10, 4, 4),
        ],
        vec![],
    );
    let rf1 = eng_fill
        .acquire(req("f1", "p_fill", "m", "s1"))
        .await
        .unwrap();
    let rf2 = eng_fill
        .acquire(req("f2", "p_fill", "m", "s2"))
        .await
        .unwrap();
    assert_eq!(rf1.selected_node.node_key, "claude_vm:a");
    assert_eq!(
        rf2.selected_node.node_key, "claude_vm:a",
        "Fill should pack node a first"
    );
    release_ok(&eng_fill, &rf1.lease_id);
    release_ok(&eng_fill, &rf2.lease_id);

    // 2. Ordered: strictly respects member_order ascending
    let pool_ord = PoolConfig {
        id: CompactString::const_new("p_ord"),
        intra_tier_strategy: IntraTierStrategy::Ordered,
        members: vec![
            member("claude_vm:second", "second", MemberRole::Active, 20),
            member("claude_vm:first", "first", MemberRole::Active, 5),
        ],
        ..Default::default()
    };
    let eng_ord = boot_pool(
        EngineOptions::default(),
        pool_ord,
        vec![
            node_cfg("claude_vm:second", "second", 8, 10, 4, 4),
            node_cfg("claude_vm:first", "first", 8, 10, 4, 4),
        ],
        vec![],
    );
    let ro1 = eng_ord
        .acquire(req("o1", "p_ord", "m", "s1"))
        .await
        .unwrap();
    assert_eq!(ro1.selected_node.node_key, "claude_vm:first");
    release_ok(&eng_ord, &ro1.lease_id);

    // 3. Balanced: picks lowest load ratio
    let pool_bal = PoolConfig {
        id: CompactString::const_new("p_bal"),
        intra_tier_strategy: IntraTierStrategy::Balanced,
        members: vec![
            member("claude_vm:a", "a", MemberRole::Active, 1),
            member("claude_vm:b", "b", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng_bal = boot_pool(
        EngineOptions::default(),
        pool_bal,
        vec![
            node_cfg("claude_vm:a", "a", 8, 10, 4, 4),
            node_cfg("claude_vm:b", "b", 8, 10, 4, 4),
        ],
        vec![],
    );
    let rb1 = eng_bal
        .acquire(req("b1", "p_bal", "m", "s1"))
        .await
        .unwrap();
    let rb2 = eng_bal
        .acquire(req("b2", "p_bal", "m", "s2"))
        .await
        .unwrap();
    assert_ne!(rb1.selected_node.node_key, rb2.selected_node.node_key);
    release_ok(&eng_bal, &rb1.lease_id);
    release_ok(&eng_bal, &rb2.lease_id);
}

pub(super) async fn max_rpm_enforced_within_60s_window() {
    let mut n1 = node_cfg("claude_vm:n1", "n1", 9, 10, 8, 8);
    n1.capacity.max_rpm = Some(2);
    let n2 = node_cfg("claude_vm:n2", "n2", 5, 10, 8, 8);

    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![n1, n2], vec![]);

    for i in 0..2 {
        let r = eng
            .acquire(req(&format!("r{i}"), "p1", "m", &format!("s{i}")))
            .await
            .unwrap();
        assert_eq!(r.selected_node.node_key, "claude_vm:n1");
        release_ok(&eng, &r.lease_id);
    }

    // 3rd request hits n1 max_rpm=2 -> routes to n2!
    let r3 = eng.acquire(req("r3", "p1", "m", "s3")).await.unwrap();
    assert_eq!(r3.selected_node.node_key, "claude_vm:n2");
    release_ok(&eng, &r3.lease_id);
}

pub(super) async fn telemetry_updates_in_place_without_bumping_config_version_and_honors_external_inflight()
 {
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
            node_cfg("claude_vm:n1", "n1", 9, 10, 2, 4),
            node_cfg("claude_vm:n2", "n2", 5, 10, 4, 4),
        ],
        vec![],
    );

    let ver_before = eng.health().config_version;
    // Simulate blue/green handover-load.json filling n1 externally (2/2)
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:n1"),
            external_in_flight: Some(2),
            ..Default::default()
        }],
    });
    assert_eq!(
        eng.health().config_version,
        ver_before,
        "telemetry must NOT bump config_version"
    );

    let r = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    assert_eq!(r.selected_node.node_key, "claude_vm:n2");
    release_ok(&eng, &r.lease_id);
}

pub(super) async fn primary_session_cap_enforced_independently_of_subagents() {
    let mut n1 = node_cfg("claude_vm:n1", "n1", 9, 10, 8, 8);
    n1.capacity.max_primary_sessions = Some(1);
    let n2 = node_cfg("claude_vm:n2", "n2", 5, 10, 8, 8);

    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![n1, n2], vec![]);

    let p1 = eng.acquire(req("p1", "p1", "m", "primary1")).await.unwrap();
    assert_eq!(p1.selected_node.node_key, "claude_vm:n1");
    eng.commit(CommitRequest {
        lease_id: p1.lease_id.clone(),
    });

    // Second primary session cannot fit on n1 (max_primary_sessions=1) -> spills to n2
    let p2 = eng.acquire(req("p2", "p1", "m", "primary2")).await.unwrap();
    assert_eq!(p2.selected_node.node_key, "claude_vm:n2");

    // Subagent of primary1 CAN still fit on n1!
    let mut sub = req("sub1", "p1", "m", "sub_of_p1");
    sub.parent_session_id = Some(CompactString::const_new("primary1"));
    let s1 = eng.acquire(sub).await.unwrap();
    assert_eq!(s1.selected_node.node_key, "claude_vm:n1");

    release_ok(&eng, &p1.lease_id);
    release_ok(&eng, &p2.lease_id);
    release_ok(&eng, &s1.lease_id);
}

pub(super) async fn global_restricted_band_sinks_tier9_below_tier8_and_manual_clock_recovers() {
    use scheduler_core::ManualClock;

    // 2026-06-01T22:00:00Z -> outside 09:00..18:00 UTC active_hours_window
    let t0_ms: u64 = 1_780_351_200_000;
    let clock = Arc::new(ManualClock::new(t0_ms));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());

    let mut n_seats = node_cfg("claude_vm:t9_seats", "t9_seats", 9, 20, 1, 1);
    n_seats.plan_tier = Some(CompactString::const_new("max"));
    let n_429_cd = node_cfg("claude_vm:t9_429_cd", "t9_429_cd", 9, 20, 2, 2);
    let n_429_soft = node_cfg("claude_vm:t9_429_soft", "t9_429_soft", 9, 20, 2, 2);
    let n_soft_q = node_cfg("claude_vm:t9_soft_q", "t9_soft_q", 9, 20, 2, 2);
    let mut n_rest = node_cfg("claude_vm:t9_rest", "t9_rest", 9, 20, 2, 2);
    n_rest.active_hours_window = Some(ActiveHoursWindow {
        start: CompactString::const_new("09:00"),
        end: CompactString::const_new("18:00"),
        timezone: Some(CompactString::const_new("UTC")),
        utc_offset_minutes: None,
        days: None,
    });
    let n_t8 = node_cfg("claude_vm:t8_ok", "t8_ok", 8, 10, 4, 4);

    let pool = PoolConfig {
        id: CompactString::const_new("__virtual_claude__"),
        main_pool: Some(MainPoolKind::Anthropic),
        provider_scope: ProviderScope::Anthropic,
        intra_tier_strategy: IntraTierStrategy::Balanced,
        queue_wait_ms: 0,
        members: vec![
            member("claude_vm:t9_seats", "t9_seats", MemberRole::Active, 1),
            member("claude_vm:t9_429_cd", "t9_429_cd", MemberRole::Active, 2),
            member(
                "claude_vm:t9_429_soft",
                "t9_429_soft",
                MemberRole::Active,
                3,
            ),
            member("claude_vm:t9_soft_q", "t9_soft_q", MemberRole::Active, 4),
            member("claude_vm:t9_rest", "t9_rest", MemberRole::Active, 5),
            member("claude_vm:t8_ok", "t8_ok", MemberRole::Active, 6),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_sink"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![n_seats, n_429_cd, n_429_soft, n_soft_q, n_rest, n_t8],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:t9_soft_q"),
            quota_util_5h_pct: Some(88.0),
            ..Default::default()
        }],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let pin_req = |rid: &str, nk: &str, sid: &str| {
        let mut r = req(rid, "__virtual_claude__", "claude-sonnet-4-6", sid);
        r.is_admin_diagnostic = true;
        r.pin_node_key = Some(CompactString::from(nk));
        r
    };

    // Saturate t9_seats (1/1)
    let hold_seats = eng
        .acquire(pin_req("p1", "claude_vm:t9_seats", "s_hold"))
        .await
        .unwrap();
    // Active 429 model cooldown (30s) on t9_429_cd
    let l_cd = eng
        .acquire(pin_req("p2", "claude_vm:t9_429_cd", "s_cd"))
        .await
        .unwrap();
    eng.release(ReleaseRequest {
        lease_id: l_cd.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: Some("429_cd".to_owned()),
        retry_after_sec: Some(30),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    // Soft 429 sink (no active cooldown: retry_after_sec=None) on t9_429_soft
    let l_soft = eng
        .acquire(pin_req("p3", "claude_vm:t9_429_soft", "s_soft"))
        .await
        .unwrap();
    eng.release(ReleaseRequest {
        lease_id: l_soft.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: Some("429_soft".to_owned()),
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    // Verify /live 2-state ordering: Tier-8 unrestricted ranks #0; ALL 5 Tier-9 restricted nodes sink below it!
    let live1 = eng.live_snapshot();
    let ant = live1
        .main_pools
        .get(&MainPoolKind::Anthropic)
        .expect("main_pools.anthropic");
    assert_eq!(ant.available_count, 6);
    assert_eq!(ant.unrestricted_count, 1);
    assert_eq!(ant.restricted_count, 5);
    assert_eq!(ant.unavailable_count, 0);
    assert_eq!(ant.nodes[0].node_key, "claude_vm:t8_ok");
    assert_eq!(ant.nodes[0].rank, Some(0));
    assert!(!ant.nodes[0].restricted);
    for (idx, entry) in ant.nodes.iter().enumerate() {
        assert_eq!(entry.availability_state, PoolAvailabilityState::Available);
        assert_eq!(entry.rank, Some(idx as u32));
        assert_eq!(entry.exclude_reason, None);
        if idx > 0 {
            assert!(entry.restricted, "{} must be restricted", entry.node_key);
            assert!(!entry.restrict_reasons.is_empty());
        }
    }

    // Normal acquire MUST choose Tier-8 unrestricted over ALL 5 Tier-9 restricted nodes!
    let pick1 = eng
        .acquire(req(
            "pick1",
            "__virtual_claude__",
            "claude-sonnet-4-6",
            "s_pick1",
        ))
        .await
        .unwrap();
    assert_eq!(pick1.selected_node.node_key, "claude_vm:t8_ok");
    release_ok(&eng, &pick1.lease_id);

    // Deterministic ManualClock auto-recovery (ZERO sleeps!):
    // 1. Release held seat on t9_seats
    release_ok(&eng, &hold_seats.lease_id);
    // 2. Advance clock 12 hours -> 2026-06-02T10:00:00Z (past 30s 429 cooldown AND inside 09:00..18:00 UTC window!)
    clock.advance_ms(12 * 3_600_000);
    // 3. Drop soft quota warning on t9_soft_q & confirm healthy traffic clears soft 429 sink on t9_429_soft
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:t9_soft_q"),
            quota_util_5h_pct: Some(25.0),
            ..Default::default()
        }],
    });
    eng.unrest(UnrestRequest {
        node_key: CompactString::const_new("claude_vm:t9_429_soft"),
        model_scope: None,
        permanent_only: false,
        ..Default::default()
    });
    eng.unrest(UnrestRequest {
        node_key: CompactString::const_new("claude_vm:t9_429_cd"),
        model_scope: None,
        permanent_only: false,
        ..Default::default()
    });

    let live2 = eng.live_snapshot();
    let ant2 = live2.main_pools.get(&MainPoolKind::Anthropic).unwrap();
    assert_eq!(ant2.unrestricted_count, 6);
    assert_eq!(ant2.restricted_count, 0);
    let t8_after = ant2
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:t8_ok")
        .unwrap();
    assert_eq!(
        t8_after.rank,
        Some(5),
        "Tier 8 must drop behind all 5 recovered Tier 9 nodes"
    );
    let pick2 = eng
        .acquire(req(
            "pick2",
            "__virtual_claude__",
            "claude-sonnet-4-6",
            "s_pick2",
        ))
        .await
        .unwrap();
    assert_ne!(pick2.selected_node.node_key, "claude_vm:t8_ok");
    release_ok(&eng, &pick2.lease_id);
}

pub(super) async fn balanced_fill_cache_first_strict_priority_and_weight_invariants() {
    use scheduler_core::ManualClock;

    let clock = Arc::new(ManualClock::new(1_780_000_000_000));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock);

    let make_nodes = |cap: u32| {
        vec![
            node_cfg("claude_vm:a_t9_w10", "a_t9_w10", 9, 10, cap, cap),
            node_cfg("claude_vm:z_t9_w30", "z_t9_w30", 9, 30, cap, cap),
            node_cfg("claude_vm:t7_w100", "t7_w100", 7, 100, 8, 8),
        ]
    };
    let make_pool = |strategy: IntraTierStrategy| PoolConfig {
        id: CompactString::const_new("p_strat"),
        intra_tier_strategy: strategy,
        machine_sticky_enabled: true,
        unbound_idle_first_window_seconds: if strategy == IntraTierStrategy::CacheFirst {
            3_600
        } else {
            0
        },
        queue_wait_ms: 0,
        members: vec![
            member("claude_vm:a_t9_w10", "a_t9_w10", MemberRole::Active, 1),
            member("claude_vm:z_t9_w30", "z_t9_w30", MemberRole::Active, 2),
            member("claude_vm:t7_w100", "t7_w100", MemberRole::Active, 3),
        ],
        ..Default::default()
    };

    // 1. BALANCED: serial 40 reqs sharing ONE machine_id -> exact 30:10 (no L2 hijack!), 0 on Tier 7
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_strat"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![make_pool(IntraTierStrategy::Balanced)],
            nodes: make_nodes(8),
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let mut w30 = 0usize;
    let mut w10 = 0usize;
    let mut t7 = 0usize;
    for i in 0..40usize {
        let mut r = req(
            &format!("bs_{i}"),
            "p_strat",
            "claude-sonnet-4-6",
            &format!("bs_s_{i}"),
        );
        r.machine_id = Some(CompactString::const_new("same_machine_no_hijack"));
        let acq = eng.acquire(r).await.unwrap();
        match acq.selected_node.node_id.as_str() {
            "z_t9_w30" => w30 += 1,
            "a_t9_w10" => w10 += 1,
            "t7_w100" => t7 += 1,
            other => panic!("unexpected node {other}"),
        }
        eng.commit(CommitRequest {
            lease_id: acq.lease_id.clone(),
        });
        release_ok(&eng, &acq.lease_id);
    }
    assert_eq!(t7, 0);
    assert_eq!(
        (w30, w10),
        (30, 10),
        "balanced 30:10 serial must not be hijacked by machine_sticky"
    );

    // Balanced concurrent 8 held -> weighted load normalization maintains ~6:2, #17 spills to Tier 7
    let mut held = Vec::new();
    let (mut cw30, mut cw10) = (0usize, 0usize);
    for i in 0..8usize {
        let acq = eng
            .acquire(req(
                &format!("bc_{i}"),
                "p_strat",
                "claude-sonnet-4-6",
                &format!("bc_s_{i}"),
            ))
            .await
            .unwrap();
        match acq.selected_node.node_id.as_str() {
            "z_t9_w30" => cw30 += 1,
            "a_t9_w10" => cw10 += 1,
            other => panic!("unexpected concurrent pick {other}"),
        }
        held.push(acq.lease_id);
    }
    assert_eq!(
        (cw30, cw10),
        (6, 2),
        "balanced 8 concurrent must hold 6:2 ratio"
    );
    for i in 8..16usize {
        let acq = eng
            .acquire(req(
                &format!("bc_{i}"),
                "p_strat",
                "claude-sonnet-4-6",
                &format!("bc_s_{i}"),
            ))
            .await
            .unwrap();
        assert_ne!(acq.selected_node.node_id, "t7_w100");
        held.push(acq.lease_id);
    }
    let spill17 = eng
        .acquire(req("bc_17", "p_strat", "claude-sonnet-4-6", "bc_s_17"))
        .await
        .unwrap();
    assert_eq!(spill17.selected_node.node_id, "t7_w100");
    held.push(spill17.lease_id);
    for lid in held {
        release_ok(&eng, &lid);
    }

    // 2. FILL: packs z_t9_w30 (member_order=2, sub_weight=30) 4/4 before a_t9_w10 (member_order=1), spills #9 to Tier 7
    eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: ConfigSnapshot {
            config_version: 2,
            pools: vec![make_pool(IntraTierStrategy::Fill)],
            nodes: make_nodes(4),
            ..Default::default()
        },
    });
    let mut fill_seq = Vec::new();
    let mut fill_held = Vec::new();
    for i in 0..9usize {
        let acq = eng
            .acquire(req(
                &format!("f_{i}"),
                "p_strat",
                "claude-sonnet-4-6",
                &format!("f_s_{i}"),
            ))
            .await
            .unwrap();
        fill_seq.push(acq.selected_node.node_id.to_string());
        fill_held.push(acq.lease_id);
    }
    for lid in fill_held {
        release_ok(&eng, &lid);
    }
    assert_eq!(
        &fill_seq[..4],
        &["z_t9_w30", "z_t9_w30", "z_t9_w30", "z_t9_w30"]
    );
    assert_eq!(
        &fill_seq[4..8],
        &["a_t9_w10", "a_t9_w10", "a_t9_w10", "a_t9_w10"]
    );
    assert_eq!(fill_seq[8], "t7_w100");

    // 3. CACHE_FIRST: intra-tier L2 warm hit, intra-tier idle-first, ZERO cross-tier priority inversion!
    eng.sync_config(ConfigSyncRequest {
        config_version: 3,
        config_snapshot: ConfigSnapshot {
            config_version: 3,
            pools: vec![make_pool(IntraTierStrategy::CacheFirst)],
            nodes: make_nodes(4),
            ..Default::default()
        },
    });
    let mut seed_t9 = req("cf_seed", "p_strat", "claude-sonnet-4-6", "cf_s1");
    seed_t9.machine_id = Some(CompactString::const_new("m_hot_t9"));
    seed_t9.exclude_nodes = vec![CompactString::const_new("claude_vm:z_t9_w30")];
    let r_seed = eng.acquire(seed_t9).await.unwrap();
    assert_eq!(r_seed.selected_node.node_id, "a_t9_w10");
    eng.commit(CommitRequest {
        lease_id: r_seed.lease_id.clone(),
    });
    release_ok(&eng, &r_seed.lease_id);

    let mut hit_t9 = req("cf_hit", "p_strat", "claude-sonnet-4-6", "cf_s2");
    hit_t9.machine_id = Some(CompactString::const_new("m_hot_t9"));
    let r_hit = eng.acquire(hit_t9).await.unwrap();
    assert_eq!(r_hit.selected_node.node_id, "a_t9_w10");
    assert_eq!(
        r_hit.explain.affinity.why,
        Some(AffinityWhy::MachineHomeHit)
    );
    release_ok(&eng, &r_hit.lease_id);

    // Seed machine home on Tier 7 while Tier 9 excluded -> next turn MUST promote back to Tier 9!
    let mut seed_t7 = req("cf_t7", "p_strat", "claude-sonnet-4-6", "cf_s3");
    seed_t7.machine_id = Some(CompactString::const_new("m_low_t7"));
    seed_t7.exclude_nodes = vec![
        CompactString::const_new("claude_vm:a_t9_w10"),
        CompactString::const_new("claude_vm:z_t9_w30"),
    ];
    let r_t7 = eng.acquire(seed_t7).await.unwrap();
    assert_eq!(r_t7.selected_node.node_id, "t7_w100");
    eng.commit(CommitRequest {
        lease_id: r_t7.lease_id.clone(),
    });
    release_ok(&eng, &r_t7.lease_id);

    let mut no_inv = req("cf_no_inv", "p_strat", "claude-sonnet-4-6", "cf_s4");
    no_inv.machine_id = Some(CompactString::const_new("m_low_t7"));
    let r_no_inv = eng.acquire(no_inv).await.unwrap();
    assert_ne!(
        r_no_inv.selected_node.node_id, "t7_w100",
        "CacheFirst must NEVER invert Tier 7 ahead of Tier 9"
    );
    release_ok(&eng, &r_no_inv.lease_id);
}

pub(super) async fn single_writer_telemetry_split_blocks_control_plane_clobber_and_preserves_legacy_default()
 {
    // 1. Build a ClaudeVm pool with daily_session_gate enabled (limit=5) so we verify
    //    5h quota, daily_sessions_used, kernel_busy, auth_dead, and proxy_ready end-to-end.
    let mut vm1 = node_cfg("claude_vm:vm1", "vm1", 1, 10, 2, 4);
    vm1.account_session_key = Some("claude_vm:vm1".into());
    let m1 = member("claude_vm:vm1", "vm1", MemberRole::Active, 1);
    let pool = PoolConfig {
        id: CompactString::const_new("p_sw"),
        provider_scope: ProviderScope::Anthropic,
        members: vec![m1],
        ..Default::default()
    };
    let mut anthropic_quota = AnthropicQuotaPolicy::default();
    anthropic_quota.tiers.default.limit_5h = 0.99;
    anthropic_quota.quota.daily_session_gate.enabled = true;
    anthropic_quota
        .quota
        .daily_session_gate
        .tier_limits
        .insert(CompactString::const_new("default"), 5);

    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![vm1],
            pools: vec![pool],
            anthropic_quota: Some(anthropic_quota),
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // 2. When `dataplane_owned` is empty (default), legacy `Full` telemetry writes everything.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            quota_util_5h_pct: Some(42.0),
            daily_sessions_used: Some(2),
            kernel_busy: Some(true),
            ..Default::default()
        }],
    });
    let snap_legacy = eng.live_snapshot();
    let n_legacy = snap_legacy
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm1")
        .unwrap();
    assert!((n_legacy.quota_util_5h_pct - 42.0).abs() < 0.01);
    assert!(eng.node_quota_samples("claude_vm:vm1", "claude_vm:vm1")[0].is_none());
    assert!(n_legacy.kernel_busy);

    // 3. Enable dataplane ownership for `ClaudeVm`.
    eng.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);

    // DataPlane writes authoritative dynamic state: 5h=88%, daily=5, busy=true, auth_dead.
    eng.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm1"),
                quota_util_5h_pct: Some(88.0),
                daily_sessions_used: Some(5),
                kernel_busy: Some(true),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("auth_dead"))),
                proxy_ready: Some(true),
                ..Default::default()
            }],
        },
    );

    // 4. Stale ControlPlane telemetry AND misrouted external `Full` telemetry attempt to overwrite
    //    5h=10%, daily=0, kernel_busy=false, schedulable=true, while legitimately setting proxy_ready=false.
    for stale_source in [TelemetrySource::ControlPlane, TelemetrySource::Full] {
        eng.update_telemetry_from(
            stale_source,
            TelemetryBatchRequest {
                source: stale_source,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: CompactString::const_new("claude_vm:vm1"),
                    quota_util_5h_pct: Some(10.0),
                    daily_sessions_used: Some(0),
                    kernel_busy: Some(false),
                    schedulable: Some(true),
                    unschedulable_reason: Some(None),
                    proxy_ready: Some(false),
                    ..Default::default()
                }],
            },
        );
    }

    let snap_after = eng.live_snapshot();
    let n_after = snap_after
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm1")
        .unwrap();
    // DataPlane-owned dynamic fields MUST NOT be clobbered.
    let [five, seven] = eng.node_quota_samples("claude_vm:vm1", "claude_vm:vm1");
    assert_eq!(five.unwrap().used_pct, 88.0);
    assert!(seven.is_none());
    assert!(eng.node_quota_samples("claude_vm:vm1", "rebound")[0].is_none());
    assert!(
        n_after
            .unavailable_reasons
            .contains(&UnavailableReason::AuthDead),
        "expected AuthDead preserved while dataplane-locked, got {:?}",
        n_after.unavailable_reasons
    );
    assert!(
        (n_after.quota_util_5h_pct - 88.0).abs() < 0.01,
        "5h quota was clobbered: {}",
        n_after.quota_util_5h_pct
    );
    assert!(n_after.kernel_busy, "kernel_busy was clobbered");
    assert!(
        !n_after.schedulable,
        "auth_dead schedulable=false was clobbered back to true"
    );
    assert_eq!(
        n_after.unschedulable_reason.as_deref(),
        Some("auth_dead"),
        "auth_dead reason was clobbered"
    );

    // 5. Admin `/internal/v1/admin/unrest` unlocks auth_dead; `proxy_ready=false` written by
    //    ControlPlane MUST immediately surface as `ProxyNotReady`.
    let unrest = eng.unrest(UnrestRequest {
        node_key: CompactString::const_new("claude_vm:vm1"),
        model_scope: None,
        permanent_only: false,
        ..Default::default()
    });
    assert!(unrest.ok);
    let snap_post_unrest = eng.live_snapshot();
    let n_post_unrest = snap_post_unrest
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm1")
        .unwrap();
    assert!(n_post_unrest.schedulable);
    assert_eq!(n_post_unrest.unschedulable_reason, None);
    assert!(
        n_post_unrest
            .unavailable_reasons
            .contains(&UnavailableReason::ProxyNotReady),
        "expected ProxyNotReady from control plane after unrest, got {:?}",
        n_post_unrest.unavailable_reasons
    );

    // 6. Restoring proxy_ready + clearing kernel_busy via DataPlane proves daily_sessions_used=5
    //    is STILL enforced (not reset to 0 by stale ControlPlane!).
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm1"),
                proxy_ready: Some(true),
                daily_sessions_used: Some(0),
                ..Default::default()
            }],
        },
    );
    eng.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm1"),
                kernel_busy: Some(false),
                ..Default::default()
            }],
        },
    );

    let explain = eng
        .explain(req(
            "sw_daily_chk",
            "p_sw",
            "claude-sonnet-4-6",
            "brand_new_sess",
        ))
        .await
        .unwrap();
    assert!(
        explain.selected_node.is_none(),
        "daily_sessions_used=5 must still gate brand-new session after stale ControlPlane sent 0"
    );
}

pub(super) async fn sticky_hits_never_refund_swrr_to_last_picked_and_spread_fresh_sessions() {
    // Reproduces the single-account hammering bug in mixed-weight sticky pools:
    // 6 equal sw=10 accounts + 1 sw=1 account holding a busy sticky conversation.
    // Previously, every sticky turn on the sw=1 node refunded `+tier_total` back to `last_picked`,
    // pinning every fresh session onto the same sw=10 account endlessly.
    let pool = PoolConfig {
        id: CompactString::const_new("p_swrr_norefund"),
        intra_tier_strategy: IntraTierStrategy::Balanced,
        session_sticky_enabled: true,
        unbound_idle_first_window_seconds: 0,
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
            member("claude_vm:n3", "n3", MemberRole::Active, 3),
            member("claude_vm:n4", "n4", MemberRole::Active, 4),
            member("claude_vm:n5", "n5", MemberRole::Active, 5),
            member("claude_vm:n6", "n6", MemberRole::Active, 6),
            member("claude_vm:low", "low", MemberRole::Active, 7),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:n1", "n1", 10, 10, 4, 4),
            node_cfg("claude_vm:n2", "n2", 10, 10, 4, 4),
            node_cfg("claude_vm:n3", "n3", 10, 10, 4, 4),
            node_cfg("claude_vm:n4", "n4", 10, 10, 4, 4),
            node_cfg("claude_vm:n5", "n5", 10, 10, 4, 4),
            node_cfg("claude_vm:n6", "n6", 10, 10, 4, 4),
            node_cfg("claude_vm:low", "low", 10, 1, 4, 4),
        ],
        vec![],
    );

    // Pin a sticky session on `low` (sw=1) by temporarily excluding n1..n6.
    let mut seed_low = req(
        "seed_low",
        "p_swrr_norefund",
        "claude-sonnet-4-6",
        "sess_low",
    );
    seed_low.exclude_nodes = vec![
        CompactString::const_new("claude_vm:n1"),
        CompactString::const_new("claude_vm:n2"),
        CompactString::const_new("claude_vm:n3"),
        CompactString::const_new("claude_vm:n4"),
        CompactString::const_new("claude_vm:n5"),
        CompactString::const_new("claude_vm:n6"),
    ];
    let r_low = eng.acquire(seed_low).await.unwrap();
    assert_eq!(r_low.selected_node.node_key, "claude_vm:low");
    eng.commit(CommitRequest {
        lease_id: r_low.lease_id.clone(),
    });
    release_ok(&eng, &r_low.lease_id);

    // Interleave fresh sessions with sticky turns on `low` -> 6 fresh sessions MUST hit 6 distinct n1..n6!
    let mut fresh_nodes = Vec::new();
    for i in 0..6usize {
        let fresh = eng
            .acquire(req(
                &format!("fresh_{i}"),
                "p_swrr_norefund",
                "claude-sonnet-4-6",
                &format!("sess_fresh_{i}"),
            ))
            .await
            .unwrap();
        fresh_nodes.push(fresh.selected_node.node_key.clone());
        eng.commit(CommitRequest {
            lease_id: fresh.lease_id.clone(),
        });
        release_ok(&eng, &fresh.lease_id);

        // Fire 2 sticky turns on `low` between every fresh session.
        for j in 0..2usize {
            let sticky_turn = eng
                .acquire(req(
                    &format!("sticky_{i}_{j}"),
                    "p_swrr_norefund",
                    "claude-sonnet-4-6",
                    "sess_low",
                ))
                .await
                .unwrap();
            assert_eq!(sticky_turn.selected_node.node_key, "claude_vm:low");
            assert_eq!(
                sticky_turn.explain.affinity.why,
                Some(AffinityWhy::SessionHit)
            );
            eng.commit(CommitRequest {
                lease_id: sticky_turn.lease_id.clone(),
            });
            release_ok(&eng, &sticky_turn.lease_id);
        }
    }

    let unique: std::collections::HashSet<_> = fresh_nodes.iter().collect();
    assert_eq!(
        unique.len(),
        6,
        "sticky turns on peer must never refund SWRR to last_picked; got {fresh_nodes:?}"
    );
}

pub(super) async fn idle_sessions_leave_accounts_free_and_keep_their_home() {
    use scheduler_core::ManualClock;

    let clock = Arc::new(ManualClock::new(1_790_000_000_000));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());

    let pool = PoolConfig {
        id: CompactString::const_new("p_idle"),
        intra_tier_strategy: IntraTierStrategy::Balanced,
        session_sticky_enabled: true,
        session_ttl_seconds: 3_600,
        unbound_idle_first_window_seconds: 300,
        session_overflow_policy: SessionOverflowPolicy::SpillImmediately,
        queue_wait_ms: 0,
        members: vec![
            member("claude_vm:a1", "a1", MemberRole::Active, 1),
            member("claude_vm:a2", "a2", MemberRole::Active, 2),
            member("claude_vm:a3", "a3", MemberRole::Active, 3),
            member("claude_vm:t7", "t7", MemberRole::Active, 4),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_idle"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![
                node_cfg("claude_vm:a1", "a1", 10, 10, 2, 1),
                node_cfg("claude_vm:a2", "a2", 10, 10, 2, 1),
                node_cfg("claude_vm:a3", "a3", 10, 10, 2, 1),
                node_cfg("claude_vm:t7", "t7", 7, 10, 2, 1),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // 1. Three serial sessions finish on a1, a2 and a3.
    let mut assigned = Vec::new();
    for (idx, sid) in ["s1", "s2", "s3"].iter().enumerate() {
        clock.advance_ms(1_000);
        let acq = eng
            .acquire(req(&format!("r_{idx}"), "p_idle", "claude-sonnet-4-6", sid))
            .await
            .unwrap();
        assigned.push((sid.to_string(), acq.selected_node.node_key.clone()));
        eng.commit(CommitRequest {
            lease_id: acq.lease_id.clone(),
        });
        release_ok(&eng, &acq.lease_id);
    }
    let homes: std::collections::HashSet<_> = assigned.iter().map(|(_, nk)| nk.clone()).collect();
    assert_eq!(homes.len(), 3);
    assert!(!homes.contains("claude_vm:t7"));
    for node in &eng.live_snapshot().nodes {
        assert_eq!(node.active_sessions, 0, "an idle session takes no seat");
        assert!(node.sessions.is_empty());
    }

    // 2. s1 returns to its home.
    clock.advance_ms(1_000);
    let s1_turn2 = eng
        .acquire(req("r_s1_t2", "p_idle", "claude-sonnet-4-6", "s1"))
        .await
        .unwrap();
    assert_eq!(s1_turn2.selected_node.node_key, assigned[0].1);
    assert_eq!(s1_turn2.explain.affinity.why, Some(AffinityWhy::SessionHit));
    eng.commit(CommitRequest {
        lease_id: s1_turn2.lease_id.clone(),
    });
    release_ok(&eng, &s1_turn2.lease_id);

    // 3. New sessions use the free seats of tier 10, never tier 7.
    let mut held = Vec::new();
    for sid in ["s4", "s5"] {
        clock.advance_ms(1_000);
        let lease = eng
            .acquire(req(&format!("r_{sid}"), "p_idle", "claude-sonnet-4-6", sid))
            .await
            .unwrap();
        assert!(homes.contains(&lease.selected_node.node_key));
        held.push(lease);
    }
    assert_ne!(
        held[0].selected_node.node_key,
        held[1].selected_node.node_key
    );

    // 4. An old session whose home is busy borrows another account and keeps its pin.
    let (sid, home) = assigned
        .iter()
        .find(|(_, nk)| *nk == held[0].selected_node.node_key)
        .unwrap();
    clock.advance_ms(1_000);
    let spill = eng
        .acquire(req("r_spill", "p_idle", "claude-sonnet-4-6", sid))
        .await
        .unwrap();
    assert_ne!(spill.selected_node.node_key, *home);
    assert!(spill.keep_session_pin);
    eng.commit(CommitRequest {
        lease_id: spill.lease_id.clone(),
    });
    release_ok(&eng, &spill.lease_id);
    release_ok(&eng, &held[0].lease_id);
    clock.advance_ms(1_000);
    let back = eng
        .acquire(req("r_home", "p_idle", "claude-sonnet-4-6", sid))
        .await
        .unwrap();
    assert_eq!(back.selected_node.node_key, *home);
    assert_eq!(back.explain.affinity.why, Some(AffinityWhy::SessionHit));
    release_ok(&eng, &back.lease_id);
}

// ---------------------------------------------------------------------------------------------
// Quota headroom tie-break (strategy-first: headroom never preempts Balanced/CacheFirst SWRR,
// Fill sub_weight packing, CacheFirst L2/idle-first, or Ordered member_order; it breaks
// equal-load ties inside each `(restricted_band, member_role, weight_tier)` group).
// ---------------------------------------------------------------------------------------------
fn quota_telemetry(node_key: &str, pct_5h: f32) -> NodeTelemetryUpdate {
    NodeTelemetryUpdate {
        node_key: CompactString::from(node_key),
        quota_util_5h_pct: Some(pct_5h),
        ..Default::default()
    }
}

pub(super) async fn balanced_swrr_rotates_despite_headroom_gap_and_breaks_equal_load_ties() {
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
                id: CompactString::const_new("p_hr"),
                queue_wait_ms: 0,
                recovery_wait_ms: 0,
                members: vec![
                    member("claude_vm:n3", "n3", MemberRole::Active, 1),
                    member("claude_vm:n2", "n2", MemberRole::Active, 2),
                    member("claude_vm:n1", "n1", MemberRole::Active, 3),
                    member("claude_vm:n4", "n4", MemberRole::Active, 4),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg("claude_vm:n1", "n1", 8, 10, 4, 4),
                node_cfg("claude_vm:n2", "n2", 8, 10, 4, 4),
                node_cfg("claude_vm:n3", "n3", 8, 10, 4, 4),
                node_cfg("claude_vm:n4", "n4", 8, 10, 4, 4),
            ],
            ..Default::default()
        },
        initial_telemetry: vec![
            quota_telemetry("claude_vm:n1", 20.0),
            quota_telemetry("claude_vm:n2", 50.0),
            quota_telemetry("claude_vm:n3", 70.0),
        ],
        ..Default::default()
    });
    // n4 has the most headroom (0% used) but sits in restricted_band 1 after a soft 429 sink.
    let mut seed = req("hr_seed", "p_hr", "claude-sonnet-4", "s_hr_seed");
    seed.is_admin_diagnostic = true;
    seed.pin_node_key = Some(CompactString::const_new("claude_vm:n4"));
    let seeded = eng.acquire(seed).await.unwrap();
    release_err(
        &eng,
        &seeded.lease_id,
        ErrorClass::RateLimit429,
        429,
        Some(1),
    );
    clock.advance_ms(2_000);

    // (a) With equal load (0), the first pick breaks ties via `quota_headroom_bps DESC` (`n1`,
    //     even though its member_order is 3), and subsequent sequential new sessions still rotate
    //     across n1 -> n2 -> n3 via Balanced SWRR despite the 50% headroom gap.
    let mut picks = Vec::new();
    for i in 0..6 {
        let r = eng
            .acquire(req(
                &format!("hr_a{i}"),
                "p_hr",
                "claude-sonnet-4",
                &format!("s_hr_a{i}"),
            ))
            .await
            .unwrap();
        assert_eq!(
            r.explain.order.last().map(|o| o.node.as_str()),
            Some("claude_vm:n4"),
            "the soft-429 band-1 node ranks below every band-0 node despite its headroom"
        );
        picks.push(r.selected_node.node_key.to_string());
        release_ok(&eng, &r.lease_id);
    }
    assert_eq!(
        picks,
        vec![
            "claude_vm:n1",
            "claude_vm:n2",
            "claude_vm:n3",
            "claude_vm:n1",
            "claude_vm:n2",
            "claude_vm:n3",
        ],
        "first pick must break equal-load tie by headroom and SWRR must keep rotating across 40%+ quota differences"
    );

    // (b) Even a tiny 1 bps headroom difference never pins concurrent sessions on one node.
    let eng_1bps = boot_pool(
        EngineOptions::default(),
        PoolConfig {
            id: CompactString::const_new("p_1bps"),
            queue_wait_ms: 0,
            members: vec![
                member("claude_vm:b2", "b2", MemberRole::Active, 1),
                member("claude_vm:b1", "b1", MemberRole::Active, 2),
            ],
            ..Default::default()
        },
        vec![
            node_cfg("claude_vm:b1", "b1", 8, 10, 4, 4),
            node_cfg("claude_vm:b2", "b2", 8, 10, 4, 4),
        ],
        vec![
            quota_telemetry("claude_vm:b1", 20.0),
            quota_telemetry("claude_vm:b2", 20.01),
        ],
    );
    let held_1 = eng_1bps
        .acquire(req("bps_1", "p_1bps", "claude-sonnet-4", "s_bps_1"))
        .await
        .unwrap();
    let held_2 = eng_1bps
        .acquire(req("bps_2", "p_1bps", "claude-sonnet-4", "s_bps_2"))
        .await
        .unwrap();
    assert_eq!(held_1.selected_node.node_key, "claude_vm:b1");
    assert_eq!(held_2.selected_node.node_key, "claude_vm:b2");
    release_ok(&eng_1bps, &held_1.lease_id);
    release_ok(&eng_1bps, &held_2.lease_id);

    // (c) Inside restricted_band 1 (soft quota warning >= 85%): load precedes headroom, and
    //     equal load breaks ties via `quota_headroom_bps DESC` (`q1` 86% beats `q2` 90%).
    let eng_b1 = boot_pool(
        EngineOptions::default(),
        PoolConfig {
            id: CompactString::const_new("p_hr_b1"),
            queue_wait_ms: 0,
            members: vec![
                member("claude_vm:q2", "q2", MemberRole::Active, 1),
                member("claude_vm:q1", "q1", MemberRole::Active, 2),
            ],
            ..Default::default()
        },
        vec![
            node_cfg("claude_vm:q1", "q1", 8, 10, 4, 4),
            node_cfg("claude_vm:q2", "q2", 8, 10, 4, 4),
        ],
        vec![
            quota_telemetry("claude_vm:q1", 86.0),
            quota_telemetry("claude_vm:q2", 90.0),
        ],
    );
    let b1 = eng_b1
        .acquire(req("hr_d1", "p_hr_b1", "claude-sonnet-4", "s_hr_d1"))
        .await
        .unwrap();
    assert_eq!(b1.selected_node.node_key, "claude_vm:q1");
    let b2 = eng_b1
        .acquire(req("hr_d2", "p_hr_b1", "claude-sonnet-4", "s_hr_d2"))
        .await
        .unwrap();
    assert_eq!(
        b2.selected_node.node_key, "claude_vm:q2",
        "in band 1, weighted_load_score precedes quota_headroom_bps once q1 carries load"
    );
    release_ok(&eng_b1, &b1.lease_id);
    release_ok(&eng_b1, &b2.lease_id);
}

pub(super) async fn headroom_never_crosses_weight_tier() {
    let eng = boot_pool(
        EngineOptions::default(),
        PoolConfig {
            id: CompactString::const_new("p_hr_tier"),
            queue_wait_ms: 0,
            members: vec![
                member("claude_vm:lo", "lo", MemberRole::Active, 1),
                member("claude_vm:hi", "hi", MemberRole::Active, 2),
            ],
            ..Default::default()
        },
        vec![
            node_cfg("claude_vm:lo", "lo", 8, 10, 2, 2),
            node_cfg("claude_vm:hi", "hi", 9, 10, 2, 2),
        ],
        vec![
            quota_telemetry("claude_vm:hi", 84.0),
            quota_telemetry("claude_vm:lo", 0.0),
        ],
    );
    // Tier 9 with 16% headroom beats tier 8 with 100% headroom until tier 9 is full.
    let a = eng
        .acquire(req("tier_1", "p_hr_tier", "claude-sonnet-4", "s_tier_1"))
        .await
        .unwrap();
    let b = eng
        .acquire(req("tier_2", "p_hr_tier", "claude-sonnet-4", "s_tier_2"))
        .await
        .unwrap();
    assert_eq!(a.selected_node.node_key, "claude_vm:hi");
    assert_eq!(b.selected_node.node_key, "claude_vm:hi");
    let c = eng
        .acquire(req("tier_3", "p_hr_tier", "claude-sonnet-4", "s_tier_3"))
        .await
        .unwrap();
    assert_eq!(c.selected_node.node_key, "claude_vm:lo");
    for l in [&a, &b, &c] {
        release_ok(&eng, &l.lease_id);
    }
}

pub(super) async fn strategies_precede_headroom_across_fill_cache_first_and_ordered() {
    let two_node_pool = |pool_id: &'static str,
                         strategy: IntraTierStrategy,
                         a: (&'static str, u32, f32),
                         b: (&'static str, u32, f32)| {
        let key = |id: &str| format!("claude_vm:{id}");
        boot_pool(
            EngineOptions::default(),
            PoolConfig {
                id: CompactString::const_new(pool_id),
                intra_tier_strategy: strategy,
                queue_wait_ms: 0,
                members: vec![
                    member(&key(a.0), a.0, MemberRole::Active, 1),
                    member(&key(b.0), b.0, MemberRole::Active, 2),
                ],
                ..Default::default()
            },
            vec![
                node_cfg(&key(a.0), a.0, 8, a.1, 4, 4),
                node_cfg(&key(b.0), b.0, 8, b.1, 4, 4),
            ],
            vec![
                quota_telemetry(&key(a.0), a.2),
                quota_telemetry(&key(b.0), b.2),
            ],
        )
    };

    // Fill packs higher `sub_weight` (`fa`, weight 20) first even though `fb` has more headroom.
    let eng = two_node_pool(
        "p_fill",
        IntraTierStrategy::Fill,
        ("fa", 20, 60.0),
        ("fb", 10, 10.0),
    );
    let r = eng
        .acquire(req("fill_1", "p_fill", "claude-sonnet-4", "s_fill_1"))
        .await
        .unwrap();
    assert_eq!(r.selected_node.node_key, "claude_vm:fa");
    release_ok(&eng, &r.lease_id);

    // Fill with equal `sub_weight` and equal load breaks ties via `quota_headroom_bps DESC` (`fd`).
    let eng_fill_tie = two_node_pool(
        "p_fill_tie",
        IntraTierStrategy::Fill,
        ("fc", 10, 50.0),
        ("fd", 10, 10.0),
    );
    let r = eng_fill_tie
        .acquire(req(
            "fill_tie",
            "p_fill_tie",
            "claude-sonnet-4",
            "s_fill_tie",
        ))
        .await
        .unwrap();
    assert_eq!(r.selected_node.node_key, "claude_vm:fd");
    release_ok(&eng_fill_tie, &r.lease_id);

    // Ordered preserves `member_order ASC` (`oa`) even though `ob` has more headroom.
    let eng = two_node_pool(
        "p_ord",
        IntraTierStrategy::Ordered,
        ("oa", 10, 60.0),
        ("ob", 10, 10.0),
    );
    let r = eng
        .acquire(req("ord_1", "p_ord", "claude-sonnet-4", "s_ord_1"))
        .await
        .unwrap();
    assert_eq!(r.selected_node.node_key, "claude_vm:oa");
    release_ok(&eng, &r.lease_id);

    // CacheFirst idle-first (`occ_a < occ_b`): occupies `cb` first (both idle, `cb` wins on
    // headroom 10% < 60%); then an unbound new session picks the still-unoccupied `ca` despite
    // `cb` keeping much higher headroom!
    let eng = two_node_pool(
        "p_cf",
        IntraTierStrategy::CacheFirst,
        ("ca", 10, 60.0),
        ("cb", 10, 10.0),
    );
    let other = eng
        .acquire(req("cf_other", "p_cf", "claude-sonnet-4", "s_cf_other"))
        .await
        .unwrap();
    assert_eq!(other.selected_node.node_key, "claude_vm:cb");
    eng.commit(CommitRequest {
        lease_id: other.lease_id.clone(),
    });
    release_ok(&eng, &other.lease_id);
    let r = eng
        .acquire(req("cf_new", "p_cf", "claude-sonnet-4", "s_cf_new"))
        .await
        .unwrap();
    assert_eq!(r.selected_node.node_key, "claude_vm:ca");
    release_ok(&eng, &r.lease_id);

    // CacheFirst with equal occupancy & equal load breaks ties on headroom first (`ea` then SWRR `eb`).
    let eng_cf_swrr = two_node_pool(
        "p_cf_swrr",
        IntraTierStrategy::CacheFirst,
        ("eb", 10, 50.0),
        ("ea", 10, 10.0),
    );
    let r1 = eng_cf_swrr
        .acquire(req("cf_s1", "p_cf_swrr", "claude-sonnet-4", "s_cf_s1"))
        .await
        .unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:ea");
    release_ok(&eng_cf_swrr, &r1.lease_id);
    let r2 = eng_cf_swrr
        .acquire(req("cf_s2", "p_cf_swrr", "claude-sonnet-4", "s_cf_s2"))
        .await
        .unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:eb");
    release_ok(&eng_cf_swrr, &r2.lease_id);

    // CacheFirst L2 machine home stays sticky across headroom drops.
    let eng = two_node_pool(
        "p_home",
        IntraTierStrategy::CacheFirst,
        ("ha", 10, 0.0),
        ("hb", 10, 50.0),
    );
    let mut first = req("home_0", "p_home", "claude-sonnet-4", "s_home_0");
    first.machine_id = Some(CompactString::const_new("dev-hr"));
    let r0 = eng.acquire(first).await.unwrap();
    assert_eq!(r0.selected_node.node_key, "claude_vm:ha");
    eng.commit(CommitRequest {
        lease_id: r0.lease_id.clone(),
    });
    release_ok(&eng, &r0.lease_id);
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![quota_telemetry("claude_vm:ha", 60.0)],
    });
    let mut again = req("home_1", "p_home", "claude-sonnet-4", "s_home_1");
    again.machine_id = Some(CompactString::const_new("dev-hr"));
    let r1 = eng.acquire(again).await.unwrap();
    assert_eq!(
        r1.selected_node.node_key, "claude_vm:ha",
        "a live L2 machine home keeps the device on its account even with less headroom"
    );
    release_ok(&eng, &r1.lease_id);
}

pub(super) async fn fast_path_decays_expired_quota_before_ranking() {
    let clock = Arc::new(scheduler_core::ManualClock::new(BAN_T0));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));
    let codex_node = |id: &str| BackendNodeConfig {
        node_key: CompactString::from(format!("codex_vm:{id}")),
        node_type: NodeType::CodexVm,
        node_id: CompactString::from(id),
        provider: Provider::Openai,
        protocol: Some(CompactString::const_new("openai")),
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 5,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 4,
            max_sessions: 4,
            ..Default::default()
        },
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: vec![],
        active_hours_window: None,
        account_session_key: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
        codex_trust_theta: None,
        codex_plan_kappa: None,
    };
    let codex_member = |id: &str, order: i32| PoolMemberConfig {
        node_key: CompactString::from(format!("codex_vm:{id}")),
        node_type: NodeType::CodexVm,
        node_id: CompactString::from(id),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: None,
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: order,
    };
    let codex_req = |rid: &str, sid: &str| {
        let mut r = req(rid, "p_codex_fast", "gpt-5", sid);
        r.model_family = ModelFamily::Openai;
        r.protocol = CompactString::const_new("openai");
        r
    };

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            codex_quota: CodexQuotaPolicy {
                limit_5h: 0.80,
                limit_7d: 0.95,
                ..Default::default()
            },
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("p_codex_fast"),
                    intra_tier_strategy: IntraTierStrategy::Fill,
                    queue_wait_ms: 0,
                    members: vec![codex_member("c1", 1), codex_member("c2", 2)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p_claude_fast"),
                    intra_tier_strategy: IntraTierStrategy::Fill,
                    queue_wait_ms: 0,
                    members: vec![
                        member("claude_vm:a1", "a1", MemberRole::Active, 1),
                        member("claude_vm:a2", "a2", MemberRole::Active, 2),
                    ],
                    ..Default::default()
                },
            ],
            nodes: vec![
                codex_node("c1"),
                codex_node("c2"),
                node_cfg("claude_vm:a1", "a1", 5, 10, 4, 4),
                node_cfg("claude_vm:a2", "a2", 5, 10, 4, 4),
            ],
            ..Default::default()
        },
        initial_telemetry: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("codex_vm:c1"),
                quota_util_5h_pct: Some(88.0),
                quota_util_7d_pct: Some(25.0),
                quota_reset_5h_at_ms: Some(Some(BAN_T0 + 5_000)),
                quota_reset_7d_at_ms: Some(Some(BAN_T0 + 100_000)),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("codex_vm:c2"),
                quota_util_5h_pct: Some(50.0),
                quota_reset_7d_at_ms: Some(Some(BAN_T0 + 100_000)),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:a1"),
                quota_util_5h_pct: Some(88.0),
                quota_util_7d_pct: Some(25.0),
                quota_reset_5h_at_ms: Some(Some(BAN_T0 + 5_000)),
                quota_reset_7d_at_ms: Some(Some(BAN_T0 + 100_000)),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:a2"),
                quota_util_5h_pct: Some(50.0),
                quota_reset_7d_at_ms: Some(Some(BAN_T0 + 100_000)),
                ..Default::default()
            },
        ],
        ..Default::default()
    });

    // At BAN_T0: codex `c1` (88% >= limit_5h 80%) is quota-gated while `c2` wins;
    // claude `a1` (88% >= 85% soft warning) is in restricted_band 1 (`sub_bucket == 1`) while `a2` wins.
    let rc0 = eng.acquire(codex_req("cf_0", "s_cf_0")).await.unwrap();
    assert_eq!(rc0.selected_node.node_key, "codex_vm:c2");
    release_ok(&eng, &rc0.lease_id);

    let ra0 = eng
        .acquire(req("af_0", "p_claude_fast", "claude-sonnet-4", "s_af_0"))
        .await
        .unwrap();
    assert_eq!(ra0.selected_node.node_key, "claude_vm:a2");
    assert_eq!(
        ra0.explain
            .order
            .iter()
            .find(|e| e.node == "claude_vm:a1")
            .map(|e| e.sub_bucket),
        Some(1)
    );
    release_ok(&eng, &ra0.lease_id);

    // Advance past the 5h reset WITHOUT sending telemetry: both `AtomicNodeFast::snapshot_metrics_fast`
    // and slow-path snapshots must decay 5h usage to 0.0% while retaining 25% 7d (headroom 7500 > 5000).
    clock.advance_ms(6_000);
    let rc1 = eng.acquire(codex_req("cf_1", "s_cf_1")).await.unwrap();
    assert_eq!(rc1.selected_node.node_key, "codex_vm:c1");
    assert_eq!(
        rc1.explain
            .order
            .iter()
            .find(|e| e.node == "codex_vm:c1")
            .map(|e| e.sub_bucket),
        Some(0)
    );
    release_ok(&eng, &rc1.lease_id);

    let ra1 = eng
        .acquire(req("af_1", "p_claude_fast", "claude-sonnet-4", "s_af_1"))
        .await
        .unwrap();
    assert_eq!(ra1.selected_node.node_key, "claude_vm:a1");
    assert_eq!(
        ra1.explain
            .order
            .iter()
            .find(|e| e.node == "claude_vm:a1")
            .map(|e| e.sub_bucket),
        Some(0)
    );
    release_ok(&eng, &ra1.lease_id);
}

/// R8: `deny` Tier-10 nodes that admission accepts but every reservation refuses
/// (`max_subagents_per_session = 0` is only checked when reserving), plus one Tier-5 node that
/// takes the subagent request.
async fn probe_budget_engine(deny: usize) -> Arc<SchedulerEngine> {
    let mut nodes = Vec::new();
    let mut members = Vec::new();
    for i in 0..deny {
        let key = format!("claude_vm:deny{i:02}");
        let id = format!("deny{i:02}");
        let mut n = node_cfg(&key, &id, 10, 10, 4, 4);
        n.capacity.max_subagents_per_session = Some(0);
        nodes.push(n);
        members.push(member(&key, &id, MemberRole::Active, i as i32 + 1));
    }
    nodes.push(node_cfg("claude_vm:ok", "ok", 5, 10, 4, 4));
    members.push(member("claude_vm:ok", "ok", MemberRole::Active, 1_000));
    let pool = PoolConfig {
        id: CompactString::const_new("p_budget"),
        unbound_idle_first_window_seconds: 0,
        members,
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, nodes, vec![]);
    eng.acquire(req("root-x", "p_budget", "claude-sonnet-4-6", "parent-x"))
        .await
        .unwrap();
    eng
}

fn subagent_req(rid: &str) -> AcquireRequest {
    let mut r = req(
        rid,
        "p_budget",
        "claude-sonnet-4-6",
        &format!("child-{rid}"),
    );
    r.parent_session_id = Some(CompactString::const_new("parent-x"));
    r.no_queue = true;
    r
}

pub(super) async fn selection_probe_budget_caps_at_64() {
    assert_eq!(scheduler_core::engine::SELECTION_PROBE_LIMIT, 64);

    // 63 refusing nodes + the Tier-5 node = 64 distinct probes: still inside the budget, even
    // though the LRU-evict pass re-probes all 63 (re-probes do not consume budget).
    let eng = probe_budget_engine(63).await;
    let ok = eng.acquire(subagent_req("b63")).await.unwrap();
    assert_eq!(ok.selected_node.node_key, "claude_vm:ok");
    release_ok(&eng, &ok.lease_id);

    // 64 refusing nodes spend the whole budget: the 65th candidate is "no candidate this
    // round", so the request exhausts instead of probing further.
    let eng = probe_budget_engine(64).await;
    match eng.acquire(subagent_req("b64")).await {
        Err(ScheduleError::PoolExhausted { .. }) => {}
        other => panic!("expected PoolExhausted after 64 probes, got {other:?}"),
    }
    // Same pool without the refusing nodes in the way: the Tier-5 node is reservable.
    let mut direct = subagent_req("b64-direct");
    direct.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:ok")];
    let ok = eng.acquire(direct).await.unwrap();
    assert_eq!(ok.selected_node.node_key, "claude_vm:ok");
    release_ok(&eng, &ok.lease_id);
}

/// R9: `probe_budget_used` counts the distinct nodes probed by the decision (R8), on success and
/// on exhaustion alike, and in the read-only dry-run.
pub(super) async fn explain_reports_probe_budget_used() {
    let eng = probe_budget_engine(63).await;
    let ok = eng.acquire(subagent_req("u63")).await.unwrap();
    assert_eq!(ok.selected_node.node_key, "claude_vm:ok");
    assert_eq!(ok.explain.probe_budget_used, 64);
    release_ok(&eng, &ok.lease_id);
    let dry = eng.explain(subagent_req("u63-dry")).await.unwrap();
    assert_eq!(dry.explain.probe_budget_used, 64);

    let eng = probe_budget_engine(64).await;
    match eng.acquire(subagent_req("u64")).await {
        Err(ScheduleError::PoolExhausted { explain, .. }) => {
            assert_eq!(explain.probe_budget_used, 64)
        }
        other => panic!("expected PoolExhausted after 64 probes, got {other:?}"),
    }
    let mut direct = subagent_req("u64-direct");
    direct.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:ok")];
    let ok = eng.acquire(direct).await.unwrap();
    assert_eq!(ok.explain.probe_budget_used, 1);
    release_ok(&eng, &ok.lease_id);
}

/// Regression: hot-adding a fresh Claude account into a Balanced pool where existing accounts
/// already hold idle sticky seats and negative sticky-compensated SWRR credits must not funnel
/// consecutive fresh sessions onto the newcomer.
pub(super) async fn hot_added_node_seeds_swrr_to_peer_median_and_rotates_evenly_despite_occupied_seats()
 {
    let clock = Arc::new(scheduler_core::clock::ManualClock::new(10_000_000));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock);
    let make_pool = |ids: &[&str]| PoolConfig {
        id: CompactString::const_new("p_hot_add"),
        intra_tier_strategy: IntraTierStrategy::Balanced,
        session_sticky_enabled: true,
        queue_wait_ms: 0,
        members: ids
            .iter()
            .enumerate()
            .map(|(i, id)| {
                member(
                    &format!("claude_vm:{id}"),
                    id,
                    MemberRole::Active,
                    (i + 1) as i32,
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
            pools: vec![make_pool(&["a1", "a2"])],
            nodes: vec![
                node_cfg("claude_vm:a1", "a1", 5, 10, 4, 8),
                node_cfg("claude_vm:a2", "a2", 5, 10, 4, 8),
            ],
            ..Default::default()
        },
        ..Default::default()
    });

    // Establish sticky sessions on both existing accounts and run several sticky turns so both
    // accumulate idle occupied_seats (> 0) and negative SWRR credits via sticky compensation.
    let s1 = eng
        .acquire(req("init-1", "p_hot_add", "claude-sonnet-4", "sess-old-1"))
        .await
        .unwrap();
    release_ok(&eng, &s1.lease_id);
    let s2 = eng
        .acquire(req("init-2", "p_hot_add", "claude-sonnet-4", "sess-old-2"))
        .await
        .unwrap();
    release_ok(&eng, &s2.lease_id);
    assert_ne!(s1.selected_node.node_key, s2.selected_node.node_key);

    for turn in 0..6 {
        let r1 = eng
            .acquire(req(
                &format!("stick-1-{turn}"),
                "p_hot_add",
                "claude-sonnet-4",
                "sess-old-1",
            ))
            .await
            .unwrap();
        release_ok(&eng, &r1.lease_id);
        let r2 = eng
            .acquire(req(
                &format!("stick-2-{turn}"),
                "p_hot_add",
                "claude-sonnet-4",
                "sess-old-2",
            ))
            .await
            .unwrap();
        release_ok(&eng, &r2.lease_id);
    }

    // Hot-add fresh account `a3` (0 occupied_seats, no SWRR history).
    let sync = eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: ConfigSnapshot {
            config_version: 2,
            pools: vec![make_pool(&["a1", "a2", "a3"])],
            nodes: vec![
                node_cfg("claude_vm:a1", "a1", 5, 10, 4, 8),
                node_cfg("claude_vm:a2", "a2", 5, 10, 4, 8),
                node_cfg("claude_vm:a3", "a3", 5, 10, 4, 8),
            ],
            ..Default::default()
        },
    });
    assert!(sync.applied);

    // Dispatch 9 brand-new sessions sequentially (in_flight == 0 between requests).
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut picks = Vec::new();
    for i in 0..9 {
        let r = eng
            .acquire(req(
                &format!("fresh-{i}"),
                "p_hot_add",
                "claude-sonnet-4",
                &format!("sess-fresh-{i}"),
            ))
            .await
            .unwrap();
        let nk = r.selected_node.node_key.to_string();
        picks.push(nk.clone());
        *counts.entry(nk).or_insert(0) += 1;
        release_ok(&eng, &r.lease_id);
    }

    // Newcomer `a3` must NOT monopolize the opening burst, and all 3 equal-weight peers must
    // receive an even 3/3/3 share of fresh sessions.
    assert!(
        !(picks[0] == "claude_vm:a3" && picks[1] == "claude_vm:a3"),
        "fresh account should not receive back-to-back opening picks: {picks:?}"
    );
    assert_eq!(
        counts.get("claude_vm:a1").copied().unwrap_or(0),
        3,
        "picks={picks:?}"
    );
    assert_eq!(
        counts.get("claude_vm:a2").copied().unwrap_or(0),
        3,
        "picks={picks:?}"
    );
    assert_eq!(
        counts.get("claude_vm:a3").copied().unwrap_or(0),
        3,
        "picks={picks:?}"
    );
}
