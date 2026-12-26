//! Bounded anti-avalanche break on the last dispatchable node in a pool.

use super::fixtures::{member, node_cfg, release_ok, req};
use compact_str::CompactString;
use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Bounded anti-avalanche break on the last dispatchable node in a pool.
// The pool-wide guard downgrades a hard cooldown to a soft sink so the pool never deadlocks;
// after ANTI_AVALANCHE_SOFT_SINK_BREAK_THRESHOLD consecutive downgrades the next
// non-deterministic 429/529 takes one short real cooldown (<= 15s) instead of absorbing
// rate limits forever.
// ---------------------------------------------------------------------------
fn boot_pool_with_clock(
    opts: EngineOptions,
    pool: PoolConfig,
    nodes: Vec<BackendNodeConfig>,
    clock: Arc<ManualClock>,
) -> Arc<SchedulerEngine> {
    let eng = Arc::new(SchedulerEngine::with_clock(opts, clock));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes,
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    eng
}

fn last_node_pool() -> PoolConfig {
    PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    }
}

/// Acquire one lease on pool `p1` / model `m` and release it as a failure. Returns the node key.
async fn fail_once(
    eng: &SchedulerEngine,
    rid: &str,
    status: u16,
    class: ErrorClass,
    retry_after_sec: Option<u64>,
    cooldown_scope: Option<&str>,
) -> CompactString {
    let acq = eng
        .acquire(req(rid, "p1", "m", &format!("sess_{rid}")))
        .await
        .expect("node must stay dispatchable for this failure");
    let node_key = acq.selected_node.node_key.clone();
    eng.release(ReleaseRequest {
        lease_id: acq.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(status),
        error_class: Some(class),
        error_signature: Some("transient_congestion".to_owned()),
        error_message: Some("transient_congestion".to_owned()),
        retry_after_sec,
        cooldown_scope: cooldown_scope.map(CompactString::from),
        ..Default::default()
    });
    node_key
}

pub(super) async fn anti_avalanche_last_node_429_breaks_after_three_soft_sinks() {
    let clock = Arc::new(ManualClock::new(1_000_000));
    let now = clock.current_ms();
    let eng = boot_pool_with_clock(
        EngineOptions::default(),
        last_node_pool(),
        vec![node_cfg("claude_vm:n1", "n1", 1, 100, 4, 4)],
        clock.clone(),
    );

    for i in 0..3u32 {
        fail_once(
            &eng,
            &format!("r{i}"),
            429,
            ErrorClass::RateLimit429,
            None,
            None,
        )
        .await;
        let (node_cd, sink, _, _) = eng.node_health_snapshot("claude_vm:n1");
        assert_eq!(
            node_cd, 0,
            "429 #{i} must stay sink-only (no node cooldown)"
        );
        assert_eq!(
            eng.model_cooldown_until_ms("claude_vm:n1", "m"),
            0,
            "429 #{i} must stay sink-only (no model cooldown)"
        );
        assert!(sink > 0, "429 #{i} must sink the node");
        assert_eq!(eng.anti_avalanche_soft_sinks("claude_vm:n1"), i + 1);
    }

    fail_once(&eng, "r3", 429, ErrorClass::RateLimit429, None, None).await;
    assert_eq!(
        eng.model_cooldown_until_ms("claude_vm:n1", "m"),
        now + 15_000,
        "4th consecutive soft sink must take a bounded break (model scope, first ladder step)"
    );
    assert_eq!(
        eng.anti_avalanche_soft_sinks("claude_vm:n1"),
        0,
        "the bounded break must reset the soft-sink counter"
    );
    let (node_cd, _, _, _) = eng.node_health_snapshot("claude_vm:n1");
    assert_eq!(node_cd, 0, "default 429 scope stays model-scoped");
}

pub(super) async fn anti_avalanche_break_respects_node_scope_and_caps_retry_after() {
    let clock = Arc::new(ManualClock::new(2_000_000));
    let now = clock.current_ms();
    let eng = boot_pool_with_clock(
        EngineOptions::default(),
        last_node_pool(),
        vec![node_cfg("claude_vm:n1", "n1", 1, 100, 4, 4)],
        clock.clone(),
    );

    // Explicit `*` scope: the break uses the first 429 node ladder step (8s).
    for i in 0..3 {
        fail_once(
            &eng,
            &format!("n{i}"),
            429,
            ErrorClass::RateLimit429,
            None,
            Some("*"),
        )
        .await;
        let (node_cd, _, _, _) = eng.node_health_snapshot("claude_vm:n1");
        assert_eq!(node_cd, 0, "429 #{i} must stay sink-only");
    }
    fail_once(&eng, "n3", 429, ErrorClass::RateLimit429, None, Some("*")).await;
    let (node_cd, _, _, _) = eng.node_health_snapshot("claude_vm:n1");
    assert_eq!(
        node_cd,
        now + 8_000,
        "node-scoped break = first 429 ladder step"
    );

    // The break restarts the counter: three more soft sinks, then a break again.
    clock.advance_ms(20_000);
    let now = clock.current_ms();
    for i in 0..3 {
        fail_once(
            &eng,
            &format!("m{i}"),
            429,
            ErrorClass::RateLimit429,
            None,
            Some("*"),
        )
        .await;
        let (node_cd, _, _, _) = eng.node_health_snapshot("claude_vm:n1");
        assert!(
            node_cd <= now,
            "post-break 429 #{i} must stay sink-only (no new cooldown)"
        );
    }
    // Non-deterministic Retry-After (20s < 30s) is capped at the 15s break.
    fail_once(
        &eng,
        "m3",
        429,
        ErrorClass::RateLimit429,
        Some(20),
        Some("*"),
    )
    .await;
    let (node_cd, _, _, _) = eng.node_health_snapshot("claude_vm:n1");
    assert_eq!(node_cd, now + 15_000, "break caps Retry-After at 15s");
}

pub(super) async fn anti_avalanche_soft_sink_counter_resets_on_success() {
    let clock = Arc::new(ManualClock::new(3_000_000));
    let now = clock.current_ms();
    let eng = boot_pool_with_clock(
        EngineOptions::default(),
        last_node_pool(),
        vec![node_cfg("claude_vm:n1", "n1", 1, 100, 4, 4)],
        clock.clone(),
    );

    for i in 0..3 {
        fail_once(
            &eng,
            &format!("a{i}"),
            429,
            ErrorClass::RateLimit429,
            None,
            None,
        )
        .await;
    }
    assert_eq!(eng.anti_avalanche_soft_sinks("claude_vm:n1"), 3);

    let ok = eng
        .acquire(req("ok", "p1", "m", "sess_ok"))
        .await
        .expect("node must stay dispatchable");
    release_ok(&eng, &ok.lease_id);
    assert_eq!(
        eng.anti_avalanche_soft_sinks("claude_vm:n1"),
        0,
        "healthy traffic must reset the soft-sink counter"
    );

    for i in 0..3 {
        fail_once(
            &eng,
            &format!("b{i}"),
            429,
            ErrorClass::RateLimit429,
            None,
            None,
        )
        .await;
        assert_eq!(
            eng.model_cooldown_until_ms("claude_vm:n1", "m"),
            0,
            "post-success 429 #{i} must stay sink-only"
        );
    }
    fail_once(&eng, "b3", 429, ErrorClass::RateLimit429, None, None).await;
    assert_eq!(
        eng.model_cooldown_until_ms("claude_vm:n1", "m"),
        now + 15_000,
        "counter must restart from 0 after a success"
    );
}

pub(super) async fn anti_avalanche_deterministic_429_still_cools_down_immediately() {
    let clock = Arc::new(ManualClock::new(4_000_000));
    let now = clock.current_ms();
    let eng = boot_pool_with_clock(
        EngineOptions::default(),
        last_node_pool(),
        vec![node_cfg("claude_vm:n1", "n1", 1, 100, 4, 4)],
        clock.clone(),
    );

    // Retry-After >= 30s is deterministic: the guard never downgrades it.
    fail_once(&eng, "d0", 429, ErrorClass::RateLimit429, Some(60), None).await;
    assert_eq!(
        eng.model_cooldown_until_ms("claude_vm:n1", "m"),
        now + 60_000,
        "deterministic 429 must cool down on the first failure"
    );
    assert_eq!(
        eng.anti_avalanche_soft_sinks("claude_vm:n1"),
        0,
        "deterministic 429 must not count as a soft sink"
    );
}

pub(super) async fn anti_avalanche_last_node_529_breaks_after_three_soft_sinks() {
    let clock = Arc::new(ManualClock::new(5_000_000));
    let now = clock.current_ms();
    let eng = boot_pool_with_clock(
        EngineOptions::default(),
        last_node_pool(),
        vec![node_cfg("claude_vm:n1", "n1", 1, 100, 4, 4)],
        clock.clone(),
    );

    for i in 0..3u32 {
        fail_once(
            &eng,
            &format!("o{i}"),
            503,
            ErrorClass::Overloaded529,
            None,
            None,
        )
        .await;
        let (node_cd, sink, _, _) = eng.node_health_snapshot("claude_vm:n1");
        assert_eq!(
            node_cd, 0,
            "529 #{i} must stay sink-only (no node cooldown)"
        );
        assert_eq!(
            eng.model_cooldown_until_ms("claude_vm:n1", "m"),
            0,
            "529 #{i} must stay sink-only (no model cooldown)"
        );
        assert!(sink > 0, "529 #{i} must sink the node");
        assert_eq!(eng.anti_avalanche_soft_sinks("claude_vm:n1"), i + 1);
    }

    fail_once(&eng, "o3", 503, ErrorClass::Overloaded529, None, None).await;
    assert_eq!(
        eng.model_cooldown_until_ms("claude_vm:n1", "m"),
        now + 15_000,
        "4th consecutive soft sink must take a bounded break"
    );
    assert_eq!(eng.anti_avalanche_soft_sinks("claude_vm:n1"), 0);
}

pub(super) async fn anti_avalanche_guard_inactive_with_a_healthy_peer() {
    let clock = Arc::new(ManualClock::new(6_000_000));
    let now = clock.current_ms();
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng = boot_pool_with_clock(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:n1", "n1", 1, 100, 4, 4),
            node_cfg("claude_vm:n2", "n2", 1, 100, 4, 4),
        ],
        clock.clone(),
    );

    let failed = fail_once(&eng, "p0", 429, ErrorClass::RateLimit429, Some(5), None).await;
    assert_eq!(
        eng.model_cooldown_until_ms(failed.as_str(), "m"),
        now + 5_000,
        "with a healthy peer the first 429 cools down as usual"
    );
    assert_eq!(eng.anti_avalanche_soft_sinks("claude_vm:n1"), 0);
    assert_eq!(eng.anti_avalanche_soft_sinks("claude_vm:n2"), 0);
}

pub(super) async fn anti_avalanche_downgrades_a_wanted_cooldown_for_the_first_three_sinks() {
    let clock = Arc::new(ManualClock::new(7_000_000));
    let now = clock.current_ms();
    let eng = boot_pool_with_clock(
        EngineOptions::default(),
        last_node_pool(),
        vec![node_cfg("claude_vm:n1", "n1", 1, 100, 4, 4)],
        clock.clone(),
    );

    // Retry-After 5s wants a cooldown; on the last dispatchable node the guard downgrades the
    // first three to sink-only, and the fourth takes the bounded break (min(5s, 15s) = 5s).
    for i in 0..3u32 {
        fail_once(
            &eng,
            &format!("w{i}"),
            429,
            ErrorClass::RateLimit429,
            Some(5),
            None,
        )
        .await;
        assert_eq!(
            eng.model_cooldown_until_ms("claude_vm:n1", "m"),
            0,
            "429 #{i} with Retry-After must still be downgraded to sink-only"
        );
        assert_eq!(eng.anti_avalanche_soft_sinks("claude_vm:n1"), i + 1);
    }
    fail_once(&eng, "w3", 429, ErrorClass::RateLimit429, Some(5), None).await;
    assert_eq!(
        eng.model_cooldown_until_ms("claude_vm:n1", "m"),
        now + 5_000,
        "4th consecutive soft sink must take the bounded break"
    );
}

pub(super) async fn bounded_break_cooldown_is_recovery_waitable_not_pool_exhausted() {
    use dashmap::DashMap;
    use scheduler_core::admission::filter_members_detailed_with_recovery_window;
    use scheduler_core::node_state::NodeRuntimeState;

    let clock = Arc::new(ManualClock::new(8_000_000));
    let now = clock.current_ms();
    let eng = boot_pool_with_clock(
        EngineOptions::default(),
        last_node_pool(),
        vec![node_cfg("claude_vm:n1", "n1", 1, 100, 4, 4)],
        clock.clone(),
    );

    // Three soft sinks, then the bounded break with an explicit node scope (529 first ladder
    // step = 15s) so the last node sits in a ~15s node cooldown.
    for i in 0..3 {
        fail_once(
            &eng,
            &format!("x{i}"),
            503,
            ErrorClass::Overloaded529,
            None,
            Some("*"),
        )
        .await;
    }
    fail_once(&eng, "x3", 503, ErrorClass::Overloaded529, None, Some("*")).await;
    let (node_cd, _, _, _) = eng.node_health_snapshot("claude_vm:n1");
    assert_eq!(
        node_cd,
        now + 15_000,
        "bounded break must cool the node for 15s"
    );

    // Admission as engine Pass 2 runs it: `suppress_short_probe_window_ms` is the pool
    // `recovery_wait_ms` (default 30s). The cooled node must neither dispatch nor be probed,
    // and must expose a recovery deadline inside the window so Pass 2 waits instead of
    // returning `pool_exhausted`.
    let snap = eng.config_snapshot();
    let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
    let r = req("wait_probe", "p1", "m", "sess_wait");
    let (admitted, _excluded, earliest) = filter_members_detailed_with_recovery_window(
        &snap,
        &snap.raw.pools[0],
        &r,
        &nodes,
        None,
        None,
        now,
        None,
        None,
        None,
        30_000,
        true,
        None,
    );
    assert!(
        admitted.is_empty(),
        "a node in the bounded break must not be dispatched or probed inside the recovery window"
    );
    assert_eq!(
        earliest,
        Some(now + 15_000),
        "Pass 2 must see a recovery deadline inside recovery_wait_ms (30s) and wait it out"
    );
}
