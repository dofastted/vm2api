use compact_str::CompactString;
use scheduler_core::node_state::TransientBanHold;
use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
use scheduler_proto::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

fn node_cfg(
    key: &str,
    id: &str,
    tier: u16,
    sub_weight: u32,
    max_conc: u32,
    max_sess: u32,
) -> BackendNodeConfig {
    BackendNodeConfig {
        node_key: CompactString::from(key),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::from(id),
        provider: Provider::Anthropic,
        protocol: None,
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: tier,
        auto_weight_tier: None,
        sub_weight,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: max_conc,
            max_sessions: max_sess,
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
    }
}

fn member(key: &str, id: &str, role: MemberRole, order: i32) -> PoolMemberConfig {
    PoolMemberConfig {
        node_key: CompactString::from(key),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::from(id),
        enabled: true,
        member_role: role,
        weight_tier_override: None,
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: order,
    }
}

fn req(req_id: &str, pool_id: &str, model: &str, sid: &str) -> AcquireRequest {
    AcquireRequest {
        request_id: CompactString::from(req_id),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep1"),
        min_config_version: 1,
        origin_pool_id: CompactString::from(pool_id),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("k1"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::from(pool_id)),
            allowed_pool_ids: vec![CompactString::from(pool_id)],
            ..Default::default()
        },
        model: CompactString::from(model),
        model_family: ModelFamily::Claude,
        protocol: CompactString::const_new("anthropic"),
        machine_id: None,
        session_id: CompactString::from(sid),
        legacy_session_id: None,
        session_id_source: None,
        parent_session_id: None,
        is_ephemeral_probe: false,
        no_queue: false,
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
    }
}

fn release_ok(eng: &SchedulerEngine, lid: &str) {
    eng.release(ReleaseRequest {
        lease_id: CompactString::from(lid),
        outcome: ReleaseOutcome::Ok,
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
}

fn boot_pool(
    opts: EngineOptions,
    pool: PoolConfig,
    nodes: Vec<BackendNodeConfig>,
    telemetry: Vec<NodeTelemetryUpdate>,
) -> Arc<SchedulerEngine> {
    let eng = Arc::new(SchedulerEngine::new(opts));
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
        initial_telemetry: telemetry,
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    eng
}

#[tokio::test]
async fn active_strictly_beats_standby_even_with_lower_tier() {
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

#[tokio::test]
async fn strict_effective_weight_tier_descending_order() {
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

#[tokio::test]
async fn member_weight_override_and_auto_7d_reset_tier() {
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

#[tokio::test]
async fn live_7d_reset_telemetry_drives_auto_weight_tier_in_explain_acquire_and_live() {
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

#[tokio::test]
async fn health_sub_buckets_order_healthy_before_soft_quota_before_sunk() {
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
#[tokio::test]
async fn non_429_sink_lapses_after_recovery_window_while_429_sink_stays() {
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
#[tokio::test]
async fn explicitly_scoped_429_cools_its_scope_without_sinking_the_node() {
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

#[tokio::test]
async fn swrr_distributes_proportionally_by_sub_weight() {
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

#[tokio::test]
async fn explain_dry_run_never_mutates_swrr_or_inflight() {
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

#[tokio::test]
async fn move_round_compensates_swrr_for_sticky_hits_and_clamps_overflow() {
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

#[tokio::test]
async fn live_snapshot_attributes_session_queue_to_the_sticky_node_only() {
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

#[tokio::test]
async fn fill_ordered_and_balanced_intra_tier_strategies() {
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

#[tokio::test]
async fn full_pool_bounded_queue_reincludes_spill_exclude_and_enforces_queue_max() {
    // Single-node pool with cap 1 and queue_max = 1:
    // Also exercises spill_exclude re-inclusion when machine home is the only node!
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        queue_wait_ms: 1_500,
        queue_max: 1,
        members: vec![member("claude_vm:only", "only", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![node_cfg("claude_vm:only", "only", 8, 10, 1, 1)],
        vec![],
    );

    let mut r1_req = req("r1", "p1", "m", "s1");
    r1_req.machine_id = Some(CompactString::const_new("m1"));
    let r1 = eng.acquire(r1_req).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });

    // S2 on same machine m1 hits MachineHomeCapacitySpill -> spill_exclude=[only] -> enters
    // full-pool queue which RE-INCLUDES `only`!
    let eng2 = Arc::clone(&eng);
    let h2 = tokio::spawn(async move {
        let mut r2_req = req("r2", "p1", "m", "s2");
        r2_req.machine_id = Some(CompactString::const_new("m1"));
        eng2.acquire(r2_req).await
    });

    tokio::time::sleep(Duration::from_millis(25)).await;

    // S3 exceeds queue_max=1 -> immediately 429 PoolQueueFull!
    let err3 = eng.acquire(req("r3", "p1", "m", "s3")).await.err().unwrap();
    assert_eq!(err3.code(), ErrorCode::PoolQueueFull);
    assert_eq!(err3.http_status_code(), 429);

    // Release S1 -> S2 steals slot immediately via Notify!
    release_ok(&eng, &r1.lease_id);
    let r2 = tokio::time::timeout(Duration::from_secs(1), h2)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:only");
    assert_eq!(
        r2.explain.affinity.why,
        Some(AffinityWhy::PoolFullQueueWake)
    );
    release_ok(&eng, &r2.lease_id);
}

/// A queued request is admitted once (Stage 0) and woken later by
/// `try_reserve_node`. If the node turns continuing-only while the request
/// waits, its freed slot must not go to a brand-new conversation; sessions
/// pinned there (own/parent stick, `continuing_node_keys`) still wake onto it.
async fn queue_wake_rechecks_new_session_gate(
    flip: NodeTelemetryUpdate,
    honors_continuing_keys: bool,
) {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        queue_wait_ms: 300,
        queue_max: 4,
        members: vec![member("claude_vm:only", "only", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![node_cfg("claude_vm:only", "only", 8, 10, 1, 8)],
        vec![],
    );

    // s1 fills the only slot and pins its conversation there.
    let r1 = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });

    // A new conversation is admitted while the node is open and queues.
    let eng2 = Arc::clone(&eng);
    let h_new = tokio::spawn(async move { eng2.acquire(req("r2", "p1", "m", "s2")).await });
    tokio::time::sleep(Duration::from_millis(25)).await;

    // The node closes to new conversations, then frees its slot.
    eng.update_telemetry(TelemetryBatchRequest {
        nodes: vec![flip],
        ..Default::default()
    });
    release_ok(&eng, &r1.lease_id);
    let err = tokio::time::timeout(Duration::from_secs(2), h_new)
        .await
        .unwrap()
        .unwrap()
        .expect_err("queued new conversation must not wake onto a continuing-only node");
    assert_eq!(err.code(), ErrorCode::PoolExhausted);

    // A sub-agent of the pinned conversation still wakes onto it.
    let r3 = eng.acquire(req("r3", "p1", "m", "s1")).await.unwrap();
    assert_eq!(r3.selected_node.node_key, "claude_vm:only");
    let eng3 = Arc::clone(&eng);
    let h_sub = tokio::spawn(async move {
        let mut sub = req("r4", "p1", "m", "s1-sub");
        sub.parent_session_id = Some(CompactString::const_new("s1"));
        eng3.acquire(sub).await
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    release_ok(&eng, &r3.lease_id);
    let r4 = tokio::time::timeout(Duration::from_secs(2), h_sub)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(r4.selected_node.node_key, "claude_vm:only");
    assert_eq!(
        r4.explain.affinity.why,
        Some(AffinityWhy::PoolFullQueueWake)
    );

    // So does a verified committed session passed via `continuing_node_keys`.
    if honors_continuing_keys {
        let eng5 = Arc::clone(&eng);
        let h_old = tokio::spawn(async move {
            let mut old = req("r5", "p1", "m", "s-old");
            old.continuing_node_keys = vec![CompactString::const_new("claude_vm:only")];
            eng5.acquire(old).await
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        release_ok(&eng, &r4.lease_id);
        let r5 = tokio::time::timeout(Duration::from_secs(2), h_old)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(r5.selected_node.node_key, "claude_vm:only");
        release_ok(&eng, &r5.lease_id);
    } else {
        release_ok(&eng, &r4.lease_id);
    }
}

#[tokio::test]
async fn queue_wake_rechecks_new_sessions_blocked() {
    queue_wake_rechecks_new_session_gate(
        NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:only"),
            new_sessions_blocked: Some(true),
            ..Default::default()
        },
        true,
    )
    .await;
}

#[tokio::test]
async fn queue_wake_rechecks_host_memory_pressure() {
    queue_wake_rechecks_new_session_gate(
        NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:only"),
            host_memory_pressure: Some(true),
            ..Default::default()
        },
        false,
    )
    .await;
}

#[tokio::test]
async fn max_rpm_enforced_within_60s_window() {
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

#[tokio::test]
async fn telemetry_updates_in_place_without_bumping_config_version_and_honors_external_inflight() {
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

#[tokio::test]
async fn request_faults_never_cool_or_sink_node() {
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

#[tokio::test]
async fn model_level_cooldown_only_blocks_failed_model_not_other_models() {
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

#[tokio::test]
async fn long_node_cooldown_and_permanent_ban_persist_to_delta_ring() {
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

#[tokio::test]
async fn poison_request_rollback_across_two_healthy_nodes_and_releases_session_gate() {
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

#[tokio::test]
async fn kernel_busy_never_contributes_to_two_node_503_poison_abort() {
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

#[tokio::test]
async fn all_cooled_probe_one_allows_single_soonest_probe_and_recovers_on_success() {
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

#[tokio::test]
async fn admin_unrest_clears_cooldown_sink_permanent_and_wakes_waiters() {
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

#[tokio::test]
async fn idempotency_cache_rejects_released_acquire_lease() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![node_cfg("claude_vm:n1", "n1", 8, 10, 1, 1)],
        vec![],
    );
    let request = req("released", "p1", "m", "s1");
    let lease = eng.acquire(request.clone()).await.unwrap();
    release_ok(&eng, &lease.lease_id);
    assert_eq!(
        eng.acquire(request).await.unwrap_err().code(),
        ErrorCode::LeaseNotFound
    );
    assert_eq!(eng.node_inflight("claude_vm:n1"), 0);
    let fresh = eng.acquire(req("fresh", "p1", "m", "s1")).await.unwrap();
    assert_ne!(fresh.lease_id, lease.lease_id);
    release_ok(&eng, &fresh.lease_id);
}

#[tokio::test]
async fn idempotency_cache_rejects_released_switch_lease() {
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
            node_cfg("claude_vm:n1", "n1", 8, 10, 1, 1),
            node_cfg("claude_vm:n2", "n2", 8, 10, 1, 1),
        ],
        vec![],
    );
    let first = eng.acquire(req("switch", "p1", "m", "s1")).await.unwrap();
    let mut next = req("switch", "p1", "m", "s1");
    next.attempt_no = 2;
    let request = SwitchRequest {
        release_lease_id: first.lease_id,
        failure: FailureReport {
            http_status: 400,
            error_class: ErrorClass::Client4xx,
            ..Default::default()
        },
        next_attempt: next,
    };
    let switched = eng.switch(request.clone()).await.unwrap();
    assert_eq!(
        eng.switch(request.clone()).await.unwrap().lease_id,
        switched.lease_id
    );
    release_ok(&eng, &switched.lease_id);
    assert_eq!(
        eng.switch(request).await.unwrap_err().code(),
        ErrorCode::LeaseNotFound
    );
    assert_eq!(
        eng.node_inflight("claude_vm:n1") + eng.node_inflight("claude_vm:n2"),
        0
    );
}

#[tokio::test]
async fn idempotency_cache_rejects_expired_lease_before_reaping() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions {
            lease_ttl_ms: 1,
            ..Default::default()
        },
        pool,
        vec![node_cfg("claude_vm:n1", "n1", 8, 10, 1, 1)],
        vec![],
    );
    let request = req("expired", "p1", "m", "s1");
    let lease = eng.acquire(request.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(
        eng.acquire(request).await.unwrap_err().code(),
        ErrorCode::LeaseNotFound
    );
    release_ok(&eng, &lease.lease_id);
}

#[tokio::test]
async fn idempotency_cache_returns_same_lease_for_same_request_and_attempt() {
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

    let r1 = eng.acquire(req("req_dup", "p1", "m", "s1")).await.unwrap();
    let r2 = eng.acquire(req("req_dup", "p1", "m", "s1")).await.unwrap();
    assert_eq!(r1.lease_id, r2.lease_id);
    assert_eq!(
        eng.node_inflight("claude_vm:n1"),
        1,
        "must not double-reserve slot"
    );
    release_ok(&eng, &r1.lease_id);
}

#[tokio::test]
async fn lease_ttl_expiration_releases_slot_and_session_gate_while_heartbeat_renews() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions {
            lease_ttl_ms: 80,
            ..Default::default()
        },
        pool,
        vec![node_cfg("claude_vm:n1", "n1", 8, 10, 1, 1)],
        vec![],
    );

    let r1 = eng.acquire(req("r1", "p1", "m", "s_exp")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Heartbeat extends TTL so reap does NOT kill it yet!
    let hb = eng.heartbeat(HeartbeatRequest {
        controller_epoch: CompactString::const_new("ep1"),
        lease_ids: vec![r1.lease_id.clone(), CompactString::const_new("missing_ls")],
    });
    assert_eq!(hb.renewed, 1);
    assert_eq!(hb.missing.len(), 1);
    assert_eq!(eng.reap_expired(), 0);

    // Queue R2 on same session
    let eng2 = Arc::clone(&eng);
    let h2 = tokio::spawn(async move { eng2.acquire(req("r2", "p1", "m", "s_exp")).await });
    let gk = ScopedSessionKey::for_api_key("p1", ModelFamily::Claude, "k1", "s_exp");
    while eng.session_gates.peek(&gk).1 < 1 {
        tokio::task::yield_now().await;
    }

    // Let lease expire without heartbeat -> reap releases BOTH slot & SessionGate, waking R2!
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(eng.reap_expired(), 1);

    let r2 = tokio::time::timeout(Duration::from_secs(1), h2)
        .await
        .expect("R2 must wake after lease reap")
        .unwrap()
        .unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:n1");
    release_ok(&eng, &r2.lease_id);
    assert_eq!(eng.health().active_leases, 0);
    assert_eq!(eng.health().active_session_gates, 0);
}

#[tokio::test]
async fn controller_epoch_bootstrap_reaps_orphan_leases_and_session_gates() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let nodes = vec![node_cfg("claude_vm:n1", "n1", 8, 10, 1, 1)];
    let eng = boot_pool(
        EngineOptions::default(),
        pool.clone(),
        nodes.clone(),
        vec![],
    );

    let _orphan = eng
        .acquire(req("r_orph", "p1", "m", "s_orph"))
        .await
        .unwrap();
    assert_eq!(eng.health().active_leases, 1);
    assert_eq!(eng.health().active_session_gates, 1);
    assert_eq!(eng.node_inflight("claude_vm:n1"), 1);

    // Node restarts with new controller_epoch = "ep2"
    let boot2 = eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep2"),
        role: Role::Leader,
        config_version: Some(2),
        config_snapshot: ConfigSnapshot {
            config_version: 2,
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

    assert_eq!(boot2.orphans_reaped, 1);
    assert_eq!(eng.health().active_leases, 0);
    assert_eq!(eng.health().active_session_gates, 0);
    assert_eq!(eng.node_inflight("claude_vm:n1"), 0);
}

#[tokio::test]
async fn overloaded_529_does_not_falsely_trigger_poison_abort() {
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

#[tokio::test]
async fn commit_is_idempotent_and_handles_unknown_lease() {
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

    let r1 = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    let c1 = eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    assert!(c1.committed && !c1.already_committed && c1.lease_found);
    let c2 = eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    assert!(c2.committed && c2.already_committed && c2.lease_found);

    let c3 = eng.commit(CommitRequest {
        lease_id: CompactString::const_new("no_such_lease"),
    });
    assert!(!c3.committed && !c3.lease_found);

    // Release is also idempotent
    let rel1 = eng.release(ReleaseRequest {
        lease_id: r1.lease_id.clone(),
        outcome: ReleaseOutcome::Ok,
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
    assert!(rel1.released);
    let rel2 = eng.release(ReleaseRequest {
        lease_id: r1.lease_id,
        outcome: ReleaseOutcome::Ok,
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
    assert!(!rel2.released);
}

#[tokio::test]
async fn hard_failure_before_commit_unbinds_stale_session_stick() {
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

    // Establish session s1 on n1
    let r1 = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);
    assert_eq!(eng.query_sticky(&StickyQuery::default()).total, 1);

    // Turn 2 hits n1 but fails BEFORE commit -> releases & unbinds stale session stick!
    let r2 = eng.acquire(req("r2", "p1", "m", "s1")).await.unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:n1");
    eng.release(ReleaseRequest {
        lease_id: r2.lease_id,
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
    assert_eq!(eng.query_sticky(&StickyQuery::default()).total, 0);
}

#[tokio::test]
async fn probe_one_failure_does_not_amplify_backoff_ladder() {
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

#[test]
fn poison_normalize_strips_uuids_emails_reqids_timestamps_and_numbers() {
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

#[tokio::test]
async fn poison_different_error_signatures_do_not_trigger_abort() {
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

#[tokio::test]
async fn sink_429_multiple_nodes_ordered_by_sink_seq_and_cleared_on_ok() {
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

#[tokio::test]
async fn quota_headers_on_release_move_node_into_soft_quota_sub_bucket() {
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

#[tokio::test]
async fn primary_session_cap_enforced_independently_of_subagents() {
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

#[tokio::test]
async fn release_400_without_error_class_never_cools_node() {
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

#[tokio::test]
async fn aborted_timeout_and_request_fault_releases_keep_session_stick() {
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

    let r0 = eng.acquire(req("r0", "p1", "m", "s1")).await.unwrap();
    assert_eq!(r0.selected_node.node_key, "claude_vm:n1");
    eng.commit(CommitRequest {
        lease_id: r0.lease_id.clone(),
    });
    release_ok(&eng, &r0.lease_id);

    let cases = [
        (ReleaseOutcome::Aborted, None, None),
        (ReleaseOutcome::Timeout, None, None),
        (ReleaseOutcome::Error, Some(400u16), None),
        (
            ReleaseOutcome::Error,
            Some(400u16),
            Some(ErrorClass::ContextTooLong),
        ),
        (
            ReleaseOutcome::Error,
            Some(503),
            Some(ErrorClass::KernelBusy),
        ),
    ];
    for (i, (outcome, status, class)) in cases.into_iter().enumerate() {
        let r = eng
            .acquire(req(&format!("t{i}"), "p1", "m", "s1"))
            .await
            .unwrap();
        assert_eq!(r.selected_node.node_key, "claude_vm:n1");
        assert_eq!(r.explain.affinity.why, Some(AffinityWhy::SessionHit));
        eng.release(ReleaseRequest {
            lease_id: r.lease_id,
            outcome,
            http_status: status,
            error_class: class,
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
        let sticks = eng.query_sticky(&StickyQuery {
            scope_kind: Some(StickyScopeKind::Session),
            session_id: Some(CompactString::const_new("s1")),
            ..Default::default()
        });
        assert_eq!(
            sticks.total, 1,
            "case {i} ({outcome:?}) must keep session stick"
        );
        assert_eq!(sticks.bindings[0].node_key, "claude_vm:n1");
    }
}

#[tokio::test]
async fn request_protocol_failure_does_not_clear_an_existing_cooldown_or_amplify_it() {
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

#[tokio::test]
async fn normal_healthy_traffic_resets_expired_node_cooldown_step_without_clearing_active_cooldown()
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

#[tokio::test]
async fn gemini_first_byte_timeouts_never_ban_cool_or_unschedule_the_account() {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 9, 10, 64, 64);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 1);
    m1.node_type = NodeType::GeminiEnv;
    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_fb"),
        queue_wait_ms: 0,
        members: vec![m1],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1], vec![]);
    let gem_req_model = |rid: &str, model: &str, sid: &str| {
        let mut r = req(rid, "p_gem_fb", model, sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r
    };
    let gem_req = |rid: &str, sid: &str| {
        let mut r = req(rid, "p_gem_fb", "gemini-3-pro", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r
    };

    // Five consecutive first-byte timeouts (the escalation ladder bans at three), both the
    // CRAGGemini `504 first_byte_timeout` and a Server5xx-classed report with the same signature.
    for i in 0..5 {
        let lease = eng
            .acquire(gem_req(&format!("fb_{i}"), &format!("sess_fb_{i}")))
            .await
            .unwrap();
        assert_eq!(lease.selected_node.node_key, "gemini_env:g1", "round {i}");
        eng.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Timeout,
            http_status: Some(504),
            error_class: Some(ErrorClass::Timeout),
            error_signature: Some("first_byte_timeout".to_owned()),
            error_message: Some("native first byte timed out".to_owned()),
            ..Default::default()
        });
        assert_eq!(
            eng.node_health_snapshot("gemini_env:g1"),
            (0, 0, false, 0),
            "first-byte timeout #{i} must not cool, sink or count against the node"
        );
        assert_eq!(
            eng.transient_ban_snapshot("gemini_env:g1").0,
            0,
            "first-byte timeout #{i} must not start the 30s→600s transient ban ladder"
        );
    }
    let live = eng.live_snapshot();
    let g1 = live
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap();
    assert_eq!(g1.active_model_cooldowns, 0, "no model cooldown either");

    // Still the first pick for new traffic.
    let next = eng
        .acquire(gem_req("fb_next", "sess_fb_next"))
        .await
        .unwrap();
    assert_eq!(next.selected_node.node_key, "gemini_env:g1");
    release_ok(&eng, &next.lease_id);

    // Ordinary pre-commit timeouts keep their staged escalation (3rd one bans the node); each
    // uses its own model so the per-model cooldown does not hide the node.
    for (i, model) in ["gemini-3-pro", "gemini-3-flash", "gemini-2.5-pro"]
        .iter()
        .enumerate()
    {
        let lease = eng
            .acquire(gem_req_model(
                &format!("to_{i}"),
                model,
                &format!("sess_to_{i}"),
            ))
            .await
            .unwrap();
        eng.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Timeout,
            http_status: Some(504),
            error_class: Some(ErrorClass::Timeout),
            error_signature: Some("gemini_inference_timeout".to_owned()),
            ..Default::default()
        });
    }
    assert!(
        eng.transient_ban_snapshot("gemini_env:g1").0 > 0,
        "non-first-byte timeouts must still escalate"
    );
}

#[tokio::test]
async fn pre_commit_timeout_steers_model_without_64_slot_node_lockdown_and_post_commit_timeout_is_noop()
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

#[tokio::test]
async fn upstream_503_no_capacity_applies_short_model_overload_without_node_cooldown_or_ladder_ratchet()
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

#[tokio::test]
async fn pre_commit_timeouts_stay_model_scoped_while_healthy_committed_stream_is_in_flight_and_probe_skips_kernel_busy()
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_commit_and_release_never_leaks_committed_in_flight_or_blocks_timeout_escalation()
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

#[tokio::test]
async fn gemini_quota_exhausted_cooldown_refuses_probe_one_until_expiry() {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 5, 10, 8, 16);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;

    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("p_gem_429"),
                provider_scope: ProviderScope::Google,
                unbound_idle_first_window_seconds: 0,
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("gemini_env:g1"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("g1"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 0,
                }],
                ..Default::default()
            }],
            nodes: vec![g1],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let gem_req = |rid: &str, sid: &str| AcquireRequest {
        request_id: CompactString::from(rid),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep1"),
        min_config_version: 1,
        origin_pool_id: CompactString::const_new("p_gem_429"),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("k1"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::const_new("p_gem_429")),
            allowed_pool_ids: vec![CompactString::const_new("p_gem_429")],
            ..Default::default()
        },
        model: CompactString::const_new("gemini-4-neon-high"),
        model_family: ModelFamily::Gemini,
        protocol: CompactString::const_new("google"),
        machine_id: None,
        session_id: CompactString::from(sid),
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

    // 1. Bind session s1 to g1 via an initial successful turn.
    let l0 = eng.acquire(gem_req("r0", "s1")).await.unwrap();
    assert_eq!(l0.selected_node.node_key, "gemini_env:g1");
    eng.commit(CommitRequest {
        lease_id: l0.lease_id.clone(),
    });
    release_ok(&eng, &l0.lease_id);
    assert_eq!(
        eng.query_sticky(&StickyQuery {
            session_id: Some(CompactString::const_new("s1")),
            ..Default::default()
        })
        .bindings
        .len(),
        1
    );

    // 2. Next turn hits 429 QuotaExhausted (300s cooldown) during switch -> must unbind s1 and return PoolExhausted.
    let l1 = eng.acquire(gem_req("r1", "s1")).await.unwrap();
    assert_eq!(l1.selected_node.node_key, "gemini_env:g1");
    let sw_err = eng
        .switch(SwitchRequest {
            release_lease_id: l1.lease_id,
            failure: FailureReport {
                http_status: 429,
                error_class: ErrorClass::QuotaExhausted,
                error_signature: Some("gemini_quota_exhausted".to_owned()),
                error_message: None,
                retry_after_sec: Some(300),
                quota_headers: None,
                cooldown_scope: None,
                exit_id: None,
                ..Default::default()
            },
            next_attempt: AcquireRequest {
                attempt_no: 2,
                ..gem_req("r1", "s1")
            },
        })
        .await
        .unwrap_err();
    assert!(
        matches!(sw_err, ScheduleError::PoolExhausted { .. }),
        "expected PoolExhausted on switch with no alternates, got {sw_err:?}"
    );
    assert!(
        eng.query_sticky(&StickyQuery {
            session_id: Some(CompactString::const_new("s1")),
            ..Default::default()
        })
        .bindings
        .is_empty(),
        "429 switch must unbind stale session stickiness to g1 even when no alternates exist"
    );

    // 3. During the 300s quota_exhausted cooldown, a new request MUST NOT be admitted via probeOne.
    let err = eng.acquire(gem_req("r2", "s2")).await.unwrap_err();
    match err {
        ScheduleError::PoolExhausted { explain, .. } => {
            assert!(
                explain
                    .excluded
                    .iter()
                    .any(|e| e.node == "gemini_env:g1" && e.reason == ExcludeReason::NodeCooldown),
                "expected NodeCooldown exclusion for gemini_env:g1, got {:?}",
                explain.excluded
            );
        }
        other => panic!("expected PoolExhausted during Gemini 429 cooldown, got {other:?}"),
    }
}

#[tokio::test]
async fn global_restricted_band_sinks_tier9_below_tier8_and_manual_clock_recovers() {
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

#[tokio::test]
async fn balanced_fill_cache_first_strict_priority_and_weight_invariants() {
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

#[tokio::test]
async fn pool_admission_queue_priority_queue_max_cancel_relay_and_dynamic_retry_after() {
    let eng = Arc::new(boot_pool(
        EngineOptions::default(),
        PoolConfig {
            id: CompactString::const_new("p_q"),
            queue_max: 3,
            queue_wait_ms: 5_000,
            members: vec![member("claude_vm:v1", "v1", MemberRole::Active, 1)],
            ..Default::default()
        },
        vec![node_cfg("claude_vm:v1", "v1", 9, 10, 1, 1)],
        vec![],
    ));

    // Hold the single seat
    let hold = eng
        .acquire(req("hold", "p_q", "claude-sonnet-4-6", "s_hold"))
        .await
        .unwrap();

    let order = Arc::new(parking_lot::Mutex::new(Vec::<&'static str>::new()));

    // Enqueue 3 waiters: normal_1 -> normal_2 (will abort!) -> continuing_1 (higher priority!)
    let eng1 = Arc::clone(&eng);
    let ord1 = Arc::clone(&order);
    let h_n1 = tokio::spawn(async move {
        let acq = eng1
            .acquire(req("n1", "p_q", "claude-sonnet-4-6", "s_n1"))
            .await
            .unwrap();
        ord1.lock().push("normal_1");
        acq
    });
    while eng.live_snapshot().global_queue_depth < 1 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let eng2 = Arc::clone(&eng);
    let h_n2 = tokio::spawn(async move {
        let _ = eng2
            .acquire(req("n2", "p_q", "claude-sonnet-4-6", "s_n2"))
            .await;
    });
    while eng.live_snapshot().global_queue_depth < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let eng3 = Arc::clone(&eng);
    let ord3 = Arc::clone(&order);
    let h_cont = tokio::spawn(async move {
        let mut r = req("c1", "p_q", "claude-sonnet-4-6", "s_c1");
        r.continuing_node_keys = vec![CompactString::const_new("claude_vm:v1")];
        let acq = eng3.acquire(r).await.unwrap();
        ord3.lock().push("continuing_1");
        acq
    });
    while eng.live_snapshot().global_queue_depth < 3 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // 4th waiter hits queue_max = 3 -> immediate PoolQueueFull!
    let overflow = eng
        .acquire(req("ovf", "p_q", "claude-sonnet-4-6", "s_ovf"))
        .await
        .unwrap_err();
    assert!(
        matches!(overflow, ScheduleError::PoolQueueFull { .. }),
        "expected PoolQueueFull at queue_max=3, got {overflow:?}"
    );

    // Abort normal_2 mid-wait -> RAII AdmissionTicketGuard decrements queue_depth to 2
    h_n2.abort();
    let _ = h_n2.await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while eng.live_snapshot().global_queue_depth != 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(eng.live_snapshot().global_queue_depth, 2);

    // Release hold -> continuing_1 MUST wake FIRST via O(1) direct handoff!
    release_ok(&eng, &hold.lease_id);
    let cont_acq = tokio::time::timeout(Duration::from_secs(2), h_cont)
        .await
        .expect("continuing_1 must wake immediately")
        .unwrap();
    release_ok(&eng, &cont_acq.lease_id);

    // Release continuing_1 -> normal_1 wakes next!
    let n1_acq = tokio::time::timeout(Duration::from_secs(2), h_n1)
        .await
        .expect("normal_1 must wake next")
        .unwrap();
    assert_eq!(*order.lock(), vec!["continuing_1", "normal_1"]);
    assert_eq!(eng.live_snapshot().global_queue_depth, 0);

    // Trigger explicit 42s 429 model cooldown -> dynamic PoolExhausted.retry_after_sec (~42s, NOT hardcoded 5s!)
    eng.release(ReleaseRequest {
        lease_id: n1_acq.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: Some("rate_limited".to_owned()),
        retry_after_sec: Some(42),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    // Drain probeOne slot first so second request hits pure PoolExhausted
    let probe = eng
        .acquire(req("prb", "p_q", "claude-sonnet-4-6", "s_prb"))
        .await
        .unwrap();
    assert_eq!(probe.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    let mut r_dyn = req("dyn", "p_q", "claude-sonnet-4-6", "s_dyn");
    r_dyn.no_queue = true;
    let err = eng.acquire(r_dyn).await.unwrap_err();
    match err {
        ScheduleError::PoolExhausted {
            retry_after_sec, ..
        } => {
            let secs = retry_after_sec.expect("dynamic retry_after_sec must be set");
            assert!(
                (38..=45).contains(&secs),
                "expected dynamic retry_after_sec near 42s, got {secs}s"
            );
        }
        other => panic!("expected PoolExhausted with dynamic retry_after_sec, got {other:?}"),
    }
    release_ok(&eng, &probe.lease_id);
    assert_eq!(eng.health().active_leases, 0);
    assert_eq!(eng.health().active_session_gates, 0);
}

#[tokio::test]
async fn probe_one_throttles_serial_retries_within_1s_and_allows_after_interval_or_recovery() {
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

#[tokio::test]
async fn probe_one_switch_within_all_cooled_pool_is_throttled_within_1s() {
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

#[tokio::test]
async fn gemini_quota_exhausted_group_scope_isolates_3p_and_blocks_argon_and_probe_one() {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 5, 10, 8, 16);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 0);
    m1.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_group"),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 0,
        members: vec![m1],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1], vec![]);

    let gem_req = |rid: &str, model: &str, group: &str, sid: &str| {
        let mut r = req(rid, "p_gem_group", model, sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("google");
        r.no_queue = true;
        r.quota_group = Some(CompactString::from(group));
        r
    };

    // 1. gemini-3.1-pro hits QuotaExhausted -> defaults to `group:gemini` (NOT `*`).
    let l1 = eng
        .acquire(gem_req("r1", "gemini-3.1-pro", "gemini", "s1"))
        .await
        .unwrap();
    assert_eq!(l1.selected_node.node_key, "gemini_env:g1");
    eng.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        error_signature: Some("QUOTA_EXHAUSTED".to_owned()),
        error_message: None,
        retry_after_sec: Some(120),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: Some(CompactString::const_new("group:gemini")),
        exit_id: None,
        ..Default::default()
    });

    // Node-wide cooldown must remain 0; live snapshot must expose `group:gemini` cooldown.
    assert_eq!(eng.node_health_snapshot("gemini_env:g1").0, 0);
    let live = eng.live_snapshot();
    let g1_live = live
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap();
    assert_eq!(g1_live.active_model_cooldowns, 1);
    assert_eq!(g1_live.model_cooldowns.len(), 1);
    assert_eq!(g1_live.model_cooldowns[0].model_scope, "group:gemini");
    assert_eq!(g1_live.model_cooldowns[0].reason, "quota_exhausted");

    // Persistence delta must carry `model_scope = "group:gemini"` (>60s).
    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained
            .penalty_upserts
            .iter()
            .any(|p| p.node_key == "gemini_env:g1" && p.model_scope == "group:gemini"),
        "expected persisted penalty for group:gemini, got {:?}",
        drained.penalty_upserts
    );

    // 2. 3P model (`anti-claude-sonnet-4-6`, group `3p`) on the SAME account MUST still route cleanly!
    let l_3p = eng
        .acquire(gem_req("r_3p", "anti-claude-sonnet-4-6", "3p", "s_3p"))
        .await
        .expect("3p quota group must not be blocked by group:gemini quota_exhausted");
    assert_eq!(l_3p.selected_node.node_key, "gemini_env:g1");
    assert_ne!(l_3p.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    release_ok(&eng, &l_3p.lease_id);

    // 3. Another `gemini` model MUST be excluded with QuotaExhausted AND strict_no_probe (no probeOne).
    let err_gem = eng
        .acquire(gem_req("r_gem2", "gemini-2.5-flash", "gemini", "s_gem2"))
        .await
        .expect_err("group:gemini quota_exhausted must refuse probeOne");
    match err_gem {
        ScheduleError::PoolExhausted { explain, .. } => {
            assert!(
                explain.excluded.iter().any(|e| {
                    e.node == "gemini_env:g1"
                        && e.reason == ExcludeReason::QuotaExhausted
                        && e.detail.contains("scope=group:gemini")
                }),
                "expected group:gemini QuotaExhausted exclusion, got {:?}",
                explain.excluded
            );
        }
        other => panic!("expected PoolExhausted, got {other:?}"),
    }

    // 4. Argon (`gemini-argon-wtu`) also shares the `group:gemini` bucket and MUST be blocked too.
    let err_argon = eng
        .acquire(gem_req(
            "r_argon",
            "gemini-4-argon",
            "gemini-argon-wtu",
            "s_argon",
        ))
        .await
        .expect_err("gemini-argon-wtu must respect shared group:gemini quota_exhausted");
    assert_eq!(err_argon.code(), ErrorCode::PoolExhausted);
}

#[tokio::test]
async fn gemini_quota_exhausted_3p_group_scope_keeps_gemini_and_argon_routable() {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 5, 10, 8, 16);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 0);
    m1.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_3p"),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 0,
        members: vec![m1],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1], vec![]);

    let gem_req = |rid: &str, model: &str, group: &str, sid: &str| {
        let mut r = req(rid, "p_gem_3p", model, sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("google");
        r.no_queue = true;
        r.quota_group = Some(CompactString::from(group));
        r
    };

    // 1. A third-party model exhausts the weekly `3p` bucket ("Individual quota reached", ~72h reset).
    let l1 = eng
        .acquire(gem_req("r_3p", "anti-claude-sonnet-4-6", "3p", "s_3p"))
        .await
        .unwrap();
    assert_eq!(l1.selected_node.node_key, "gemini_env:g1");
    eng.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        error_signature: Some("gemini_quota_exhausted".to_owned()),
        error_message: Some("Individual quota reached. Resets in 71h59m0s.".to_owned()),
        retry_after_sec: Some(259_140),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: Some(CompactString::const_new("group:3p")),
        exit_id: None,
        ..Default::default()
    });

    // 2. No node-wide cooldown: only `group:3p` is cooled, and its long cooldown persists with that scope.
    assert_eq!(eng.node_health_snapshot("gemini_env:g1").0, 0);
    let live = eng.live_snapshot();
    let g1_live = live
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap();
    assert_eq!(g1_live.node_cooldown_until_ms, 0);
    assert_eq!(g1_live.model_cooldowns.len(), 1);
    assert_eq!(g1_live.model_cooldowns[0].model_scope, "group:3p");
    assert_eq!(g1_live.model_cooldowns[0].reason, "quota_exhausted");
    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained
            .penalty_upserts
            .iter()
            .any(|p| p.node_key == "gemini_env:g1" && p.model_scope == "group:3p"),
        "expected persisted penalty for group:3p, got {:?}",
        drained.penalty_upserts
    );
    assert!(
        !drained.penalty_upserts.iter().any(|p| p.model_scope == "*"),
        "group:3p quota_exhausted must not persist a node-wide penalty"
    );

    // 3. Gemini and Argon models on the same environment keep routing, without probeOne.
    for (rid, model, group) in [
        ("r_gem", "gemini-3.1-pro", "gemini"),
        ("r_argon", "gemini-4-argon", "gemini-argon-wtu"),
    ] {
        let lease = eng
            .acquire(gem_req(rid, model, group, rid))
            .await
            .unwrap_or_else(|e| {
                panic!("{model} must not be blocked by group:3p quota_exhausted: {e:?}")
            });
        assert_eq!(lease.selected_node.node_key, "gemini_env:g1");
        assert_ne!(lease.explain.affinity.why, Some(AffinityWhy::ProbeOne));
        release_ok(&eng, &lease.lease_id);
    }

    // 4. Other third-party models stay excluded by the same group cooldown.
    let err_3p = eng
        .acquire(gem_req("r_gpt", "ag-gpt-oss-120b", "3p", "s_gpt"))
        .await
        .expect_err("group:3p quota_exhausted must block other 3p models");
    match err_3p {
        ScheduleError::PoolExhausted { explain, .. } => {
            assert!(
                explain.excluded.iter().any(|e| {
                    e.node == "gemini_env:g1"
                        && e.reason == ExcludeReason::QuotaExhausted
                        && e.detail.contains("scope=group:3p")
                }),
                "expected group:3p QuotaExhausted exclusion, got {:?}",
                explain.excluded
            );
        }
        other => panic!("expected PoolExhausted, got {other:?}"),
    }
}

fn gemini_health_pool(ids: &[&str]) -> Arc<SchedulerEngine> {
    let mut pool = PoolConfig {
        id: "google".into(),
        provider_scope: ProviderScope::Google,
        main_pool: Some(MainPoolKind::Google),
        queue_wait_ms: 3000,
        recovery_wait_ms: 3000,
        queue_max: 32,
        ..Default::default()
    };
    let mut nodes = Vec::new();
    for id in ids {
        let key = format!("gemini_env:{id}");
        let mut node = node_cfg(&key, id, 5, 10, 1, 16);
        node.node_type = NodeType::GeminiEnv;
        node.provider = Provider::Google;
        nodes.push(node);
        let mut m = member(&key, id, MemberRole::Active, 1);
        m.node_type = NodeType::GeminiEnv;
        pool.members.push(m);
    }
    boot_pool(EngineOptions::default(), pool, nodes, vec![])
}

fn gemini_health_req(id: &str) -> AcquireRequest {
    let mut request = req(id, "google", "gemini-2.5-pro", id);
    request.model_family = ModelFamily::Gemini;
    request.protocol = "gemini".into();
    request.quota_group = Some("gemini".into());
    request
}

#[tokio::test]
async fn gemini_health_429_without_delay_cools_only_group() {
    let eng = gemini_health_pool(&["a", "b"]);
    let first = eng.acquire(gemini_health_req("first")).await.unwrap();
    let key = &first.selected_node.node_key;
    release_err(&eng, &first.lease_id, ErrorClass::RateLimit429, 429, None);
    assert!(eng.model_cooldown_until_ms(key, "group:gemini") > 0);
    assert_eq!(
        eng.attempt_cooldown_until(key, "gemini-2.5-pro", None, Some("gemini")),
        Some(eng.model_cooldown_until_ms(key, "group:gemini"))
    );
    assert_eq!(
        eng.attempt_cooldown_until(key, "other", None, Some("3p")),
        None
    );
    assert_eq!(eng.node_health_snapshot(key).0, 0);
    let next = eng.acquire(gemini_health_req("next")).await.unwrap();
    assert_ne!(next.selected_node.node_key, *key);
    release_ok(&eng, &next.lease_id);
}

#[tokio::test]
async fn gemini_generic_403_durable_ladder_recovers_without_unlock() {
    let clock = Arc::new(ManualClock::new(1_790_000_000_000));
    let config = gemini_health_pool(&["a"]).config_snapshot().raw.clone();
    let boot = |active_penalties| {
        let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
        eng.bootstrap(BootstrapRequest {
            controller_epoch: "generic-403".into(),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: config.clone(),
            active_penalties,
            ..Default::default()
        });
        eng
    };
    let mut eng = boot(Vec::new());
    for (i, duration) in [120_000, 300_000, 600_000, 600_000].into_iter().enumerate() {
        let lease = eng
            .acquire(gemini_health_req(&format!("denied-{i}")))
            .await
            .unwrap();
        if i > 0 {
            eng.commit(CommitRequest {
                lease_id: lease.lease_id.clone(),
            });
        }
        eng.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(403),
            error_class: Some(ErrorClass::AuthError),
            error_signature: Some("upstream_403".into()),
            ..Default::default()
        });
        eng.observe_health(HealthObserveRequest {
            node_key: "gemini_env:a".into(),
            source: "kernel_health".into(),
            http_status: Some(200),
            eligibility: Some("eligible".into()),
            ..Default::default()
        });
        let batch = eng.drain_persistence(DrainRequest::default()).unwrap();
        assert_eq!(batch.penalty_upserts.len(), 1);
        let penalty = &batch.penalty_upserts[0];
        assert_eq!(penalty.cooldown_until_ms, eng.now_ms() + duration);
        assert!(!penalty.permanent);
        assert!(
            batch.credential_health_upserts.is_empty(),
            "generic 403 installed a credential lock"
        );
        assert!(eng.live_snapshot().nodes[0].schedulable);
        if i == 0 {
            eng = boot(batch.penalty_upserts);
        }
        clock.advance_ms(duration - 1);
        assert_eq!(eng.node_health_snapshot("gemini_env:a").0, eng.now_ms() + 1);
        clock.advance_ms(2);
    }
    let recovered = eng
        .acquire(gemini_health_req("after-expiry"))
        .await
        .unwrap();
    release_ok(&eng, &recovered.lease_id);
    assert_eq!(eng.node_health_snapshot("gemini_env:a").0, 0);
}

#[tokio::test]
async fn gemini_health_explicit_403_survives_drain_and_hydration() {
    for code in [
        "gemini_auth_failed",
        "reauth_required",
        "license_invalid",
        "crag_license_denied",
    ] {
        let eng = gemini_health_pool(&["a"]);
        let first = eng.acquire(gemini_health_req("first")).await.unwrap();
        eng.release(ReleaseRequest {
            lease_id: first.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(403),
            error_class: Some(ErrorClass::AuthError),
            error_signature: Some(code.into()),
            ..Default::default()
        });
        let batch = eng
            .drain_persistence(DrainRequest {
                max_items: 32,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(batch.credential_health_upserts.len(), 1);
        assert_eq!(batch.credential_health_upserts[0].code, "reauth");
        assert!(!eng.live_snapshot().nodes[0].schedulable);
        assert_eq!(batch.penalty_upserts.len(), 1);
        assert_eq!(batch.penalty_upserts[0].reason, "auth_error");
        assert!(
            batch.penalty_upserts[0].cooldown_until_ms
                >= batch.penalty_upserts[0].updated_at_ms + 120_000
        );
        // An operator may explicitly recover the same credential without replacing
        // it. A restart must not reapply the old inference finding in either case.
        for credential_replaced in [false, true] {
            let restored = gemini_health_pool(&["a"]);
            restored.hydrate_credential_health_states(&batch.credential_health_upserts);
            assert!(!restored.live_snapshot().nodes[0].schedulable);
            let probe = HealthObserveRequest {
                node_key: "gemini_env:a".into(),
                source: "kernel_health".into(),
                http_status: Some(200),
                eligibility: Some("eligible".into()),
                observed_at_ms: Some(restored.now_ms()),
                raw_json: Some(serde_json::json!({"runtime_ready": true})),
                ..Default::default()
            };
            restored.observe_health(probe);
            assert!(!restored.live_snapshot().nodes[0].schedulable);
            restored.unrest(UnrestRequest {
                node_key: "gemini_env:a".into(),
                credential_replaced,
                ..Default::default()
            });
            assert!(restored.live_snapshot().nodes[0].schedulable);
            assert_eq!(
                restored
                    .drain_persistence(DrainRequest::default())
                    .unwrap()
                    .credential_health_deletes
                    .len(),
                1
            );
        }
    }
}

#[tokio::test]
async fn gemini_unrest_keeps_operator_stop_until_explicit_enable() {
    for direct in [false, true] {
        let eng = gemini_health_pool(&["a"]);
        eng.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);
        let set_enabled = |enabled: bool| {
            eng.update_telemetry_from(
                TelemetrySource::ControlPlane,
                TelemetryBatchRequest {
                    source: TelemetrySource::ControlPlane,
                    nodes: vec![NodeTelemetryUpdate {
                        node_key: "gemini_env:a".into(),
                        schedulable: Some(enabled),
                        unschedulable_reason: Some((!enabled).then(|| "manual_off".into())),
                        ..Default::default()
                    }],
                },
            );
        };
        eng.observe_health(HealthObserveRequest {
            node_key: "gemini_env:a".into(),
            source: "inference".into(),
            http_status: Some(403),
            error_code: Some("auth_dead".into()),
            ..Default::default()
        });
        set_enabled(false);
        if direct {
            eng.credential_replaced(HealthCredentialReplacedRequest {
                node_key: "gemini_env:a".into(),
                ..Default::default()
            });
        } else {
            eng.unrest(UnrestRequest {
                node_key: "gemini_env:a".into(),
                credential_replaced: true,
                ..Default::default()
            });
        }
        let live = eng.live_snapshot();
        assert!(
            !live.nodes[0].schedulable,
            "credential recovery undid manual_off"
        );
        assert_eq!(
            live.nodes[0].unschedulable_reason.as_deref(),
            Some("manual_off")
        );
        assert!(eng.acquire(gemini_health_req("stopped")).await.is_err());
        set_enabled(true);
        let next = eng.acquire(gemini_health_req("enabled")).await.unwrap();
        release_ok(&eng, &next.lease_id);
    }
}

// A telemetry-only latch can be recovered by an in-flight success. A durable
// Reauth finding is tested separately and requires operator action.
fn gemini_telemetry_latch(eng: &SchedulerEngine) {
    eng.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: "gemini_env:a".into(),
                schedulable: Some(false),
                unschedulable_reason: Some(Some("auth_dead".into())),
                ..Default::default()
            }],
        },
    );
}

#[tokio::test]
async fn gemini_review_inflight_success_respects_admin_stop() {
    for reason in [
        "manual_off",
        "manual_disabled",
        "schedulable_false",
        "permanent_ban",
    ] {
        let eng = gemini_health_pool(&["a"]);
        eng.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);
        let turn = eng.acquire(gemini_health_req("live")).await.unwrap();
        eng.commit(CommitRequest {
            lease_id: turn.lease_id.clone(),
        });
        gemini_telemetry_latch(&eng);
        eng.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: "gemini_env:a".into(),
                    schedulable: Some(false),
                    unschedulable_reason: Some(Some(reason.into())),
                    ..Default::default()
                }],
            },
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
        release_ok(&eng, &turn.lease_id);
        let live = eng.live_snapshot();
        assert!(!live.nodes[0].schedulable, "{reason}");
        assert_eq!(live.nodes[0].unschedulable_reason.as_deref(), Some(reason));
    }
}

#[tokio::test]
async fn gemini_explicit_reauth_outlives_inflight_success() {
    let eng = gemini_health_pool(&["a"]);
    let turn = eng.acquire(gemini_health_req("live")).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: turn.lease_id.clone(),
    });
    eng.observe_health(HealthObserveRequest {
        node_key: "gemini_env:a".into(),
        source: "inference".into(),
        http_status: Some(403),
        error_code: Some("license_invalid".into()),
        ..Default::default()
    });
    tokio::time::sleep(Duration::from_millis(2)).await;
    release_ok(&eng, &turn.lease_id);
    assert!(!eng.live_snapshot().nodes[0].schedulable);
    let batch = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        batch
            .credential_health_upserts
            .iter()
            .any(|r| r.code == "reauth")
    );
}

#[tokio::test]
async fn gemini_health_committed_success_recovers_telemetry_latch() {
    let eng = gemini_health_pool(&["a"]);
    let turn = eng.acquire(gemini_health_req("live")).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: turn.lease_id.clone(),
    });
    gemini_telemetry_latch(&eng);
    assert!(!eng.live_snapshot().nodes[0].schedulable);
    tokio::time::sleep(Duration::from_millis(2)).await;
    release_ok(&eng, &turn.lease_id);
    assert!(eng.live_snapshot().nodes[0].schedulable);
}

#[tokio::test]
async fn gemini_health_conflict_escapes_sticky_slot() {
    let eng = gemini_health_pool(&["a", "b"]);
    let first = eng.acquire(gemini_health_req("sticky")).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: first.lease_id.clone(),
    });
    release_ok(&eng, &first.lease_id);
    let mut continuation = gemini_health_req("second");
    continuation.session_id = "sticky".into();
    let second = eng.acquire(continuation.clone()).await.unwrap();
    assert_eq!(second.selected_node.node_key, first.selected_node.node_key);
    eng.release(ReleaseRequest {
        lease_id: second.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(503),
        error_class: Some(ErrorClass::KernelBusy),
        error_signature: Some("gemini_environment_conflict".into()),
        ..Default::default()
    });
    continuation.request_id = "third".into();
    let next = eng.acquire(continuation).await.unwrap();
    assert_ne!(next.selected_node.node_key, first.selected_node.node_key);
    release_ok(&eng, &next.lease_id);
}

#[tokio::test]
async fn gemini_health_queue_wakes_and_measures_both_modes() {
    for kind in [QueueKind::Capacity, QueueKind::Recovery] {
        let eng = gemini_health_pool(&["a"]);
        let first = eng.acquire(gemini_health_req("first")).await.unwrap();
        if kind == QueueKind::Recovery {
            release_err(
                &eng,
                &first.lease_id,
                ErrorClass::QuotaExhausted,
                429,
                Some(2),
            );
        }
        let waiter = tokio::spawn({
            let eng = eng.clone();
            async move { eng.acquire(gemini_health_req("waiter")).await }
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while eng.pool_queue_depth("google") == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("Pass 2 ticket");
        tokio::time::sleep(Duration::from_millis(30)).await;
        if kind == QueueKind::Recovery {
            eng.unrest(UnrestRequest {
                node_key: "gemini_env:a".into(),
                ..Default::default()
            });
        } else {
            release_ok(&eng, &first.lease_id);
        }
        let result = waiter.await.unwrap().unwrap();
        assert_eq!(result.explain.queue_kind, Some(kind));
        assert!(result.explain.pool_queue_wait_ms.unwrap() >= 25);
        assert_eq!(eng.pool_queue_depth("google"), 0);
        release_ok(&eng, &result.lease_id);
    }
}

#[tokio::test]
async fn gemini_transient_rate_limit_429_allows_probe_one_and_recovers_group_cooldown() {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 5, 10, 8, 16);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 0);
    m1.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_rl"),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 0,
        members: vec![m1],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1], vec![]);

    let gem_req = |rid: &str, model: &str, group: &str, sid: &str| {
        let mut r = req(rid, "p_gem_rl", model, sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("google");
        r.no_queue = true;
        r.quota_group = Some(CompactString::from(group));
        r
    };

    // 1. Transient RateLimit429 (90s so persistence delete is also exercised on probe recovery).
    let l1 = eng
        .acquire(gem_req("rl1", "gemini-3.1-pro", "gemini", "s1"))
        .await
        .unwrap();
    eng.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: Some("RATE_LIMIT_EXCEEDED".to_owned()),
        error_message: None,
        retry_after_sec: Some(90),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None, // inferred as group:gemini from lease.quota_group
        exit_id: None,
        ..Default::default()
    });
    assert!(
        eng.node_health_snapshot("gemini_env:g1").1 > 0,
        "429 must sink node"
    );
    let _ = eng.drain_persistence(DrainRequest::default()).unwrap();

    // 2. 3P request is unaffected (routes normally, not ProbeOne).
    let l_3p = eng
        .acquire(gem_req("rl_3p", "anti-claude-sonnet-4-6", "3p", "s_3p"))
        .await
        .unwrap();
    assert_ne!(l_3p.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    release_ok(&eng, &l_3p.lease_id);

    // 3. Another `gemini` request IS admitted via half-open ProbeOne!
    let probe = eng
        .acquire(gem_req("rl_probe", "gemini-2.5-pro", "gemini", "s2"))
        .await
        .expect("transient rate_limit_429 must allow half-open probeOne");
    assert_eq!(probe.explain.affinity.why, Some(AffinityWhy::ProbeOne));

    // 4. Commit + release clears `group:gemini` cooldown and emits PenaltyDeleteKeyDto!
    eng.commit(CommitRequest {
        lease_id: probe.lease_id.clone(),
    });
    release_ok(&eng, &probe.lease_id);
    let live = eng.live_snapshot();
    let g1_live = live
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap();
    assert_eq!(g1_live.active_model_cooldowns, 0);
    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained
            .penalty_deletes
            .iter()
            .any(|d| d.node_key == "gemini_env:g1" && d.model_scope == "group:gemini"),
        "expected penalty_delete for group:gemini after probe recovery, got {:?}",
        drained.penalty_deletes
    );
}

#[tokio::test]
async fn cooldown_anti_regression_never_shortens_longer_quota_lock() {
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

#[tokio::test]
async fn server5xx_zero_retry_after_bans_node_30s_while_transport_still_sinks_to_bucket_2() {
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

#[tokio::test]
async fn gemini_live_snapshot_does_not_false_flag_quota_exhausted_at_95pct_and_idle_first_applies()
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
        id: CompactString::const_new("p_gem_live"),
        provider_scope: ProviderScope::Google,
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 3_600,
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1, g2], vec![]);

    // 1. Shared Gemini quota at 96% MUST NOT falsely mark GeminiEnv as `quota_exhausted` in /live.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("gemini_env:g1"),
            quota_util_5h_pct: Some(96.0),
            ..Default::default()
        }],
    });
    let live = eng.live_snapshot();
    let pool_snap = live
        .pools
        .iter()
        .find(|p| p.pool_id == "p_gem_live")
        .unwrap();
    let g1_entry = pool_snap
        .ranked_nodes
        .iter()
        .find(|r| r.node_key == "gemini_env:g1")
        .unwrap();
    assert_eq!(
        g1_entry.exclude_reason, None,
        "GeminiEnv at 96% shared quota must not be falsely excluded as quota_exhausted in /live"
    );

    // 2. Idle-first placement applies to GeminiEnv: hold an active session on g2,
    //    then an unbound session must prefer idle g1 over occupied g2. Both accounts get the
    //    same quota headroom first: R6 ranks a new session by headroom before the intra-tier
    //    strategy (idle-first included), so unequal headroom would test R6 instead of idle-first.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("gemini_env:g1"),
            quota_util_5h_pct: Some(0.0),
            ..Default::default()
        }],
    });
    let mut r1 = req("if_1", "p_gem_live", "gemini-3.1-pro", "sess_a");
    r1.model_family = ModelFamily::Gemini;
    r1.protocol = CompactString::const_new("google");
    let l1 = eng.acquire(r1).await.unwrap();
    let occupied_key = l1.selected_node.node_key.clone();
    let expected_idle = if occupied_key == "gemini_env:g1" {
        "gemini_env:g2"
    } else {
        "gemini_env:g1"
    };

    let mut r2 = req("if_2", "p_gem_live", "gemini-3.1-pro", "sess_b");
    r2.model_family = ModelFamily::Gemini;
    r2.protocol = CompactString::const_new("google");
    let l2 = eng.acquire(r2).await.unwrap();
    assert_eq!(
        l2.selected_node.node_key, expected_idle,
        "unbound GeminiEnv session must pick idle account ahead of occupied account"
    );
    assert!(
        matches!(
            l2.explain.affinity.why,
            Some(AffinityWhy::UnboundIdleFirst | AffinityWhy::UnboundSkipOccupied)
        ),
        "expected idle-first affinity reason, got {:?}",
        l2.explain.affinity.why
    );
    release_ok(&eng, &l1.lease_id);
    release_ok(&eng, &l2.lease_id);
}

#[tokio::test]
async fn single_writer_telemetry_split_blocks_control_plane_clobber_and_preserves_legacy_default() {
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

#[tokio::test]
async fn aborted_release_with_error_message_never_cools_or_sinks_node() {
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

#[tokio::test]
async fn gemini_explicit_star_quota_exhausted_cools_entire_node_across_all_models_without_probe_or_failure_count()
 {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 1, 10, 2, 4);
    g1.node_type = NodeType::GeminiEnv;
    let m1 = member("gemini_env:g1", "g1", MemberRole::Active, 1);
    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_star"),
        provider_scope: ProviderScope::Google,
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
            nodes: vec![g1],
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

    let mut r1 = req("iq_1", "p_gem_star", "gemini-3.1-pro", "sess_iq_1");
    r1.model_family = ModelFamily::Gemini;
    r1.quota_group = Some(CompactString::const_new("gemini"));
    r1.model_group = Some("gemini-3.1-pro".to_owned());
    r1.protocol = CompactString::const_new("google");
    let l1 = eng.acquire(r1).await.unwrap();

    eng.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        error_signature: Some("gemini_quota_exhausted".to_owned()),
        error_message: Some("Individual quota reached. Resets in 159h48m18s.".to_owned()),
        retry_after_sec: Some(575_298),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: Some(CompactString::const_new("*")),
        exit_id: None,
        ..Default::default()
    });

    let snap = eng.live_snapshot();
    let n = snap
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap();
    assert!(
        n.node_cooldown_until_ms > 0,
        "explicit cooldown_scope='*' must apply node-wide cooldown"
    );
    assert_eq!(n.node_cooldown_reason.as_deref(), Some("quota_exhausted"));
    assert_eq!(n.consecutive_failures, 0);

    // Subsequent requests for ANY model/group (e.g. 3p on same Google account) must be blocked (no probeOne).
    let mut r2 = req("iq_2", "p_gem_star", "claude-sonnet-4-6", "sess_iq_2");
    r2.model_family = ModelFamily::Claude;
    r2.quota_group = Some(CompactString::const_new("3p"));
    r2.model_group = Some("3p".to_owned());
    r2.protocol = CompactString::const_new("google");
    assert!(
        eng.acquire(r2).await.is_err(),
        "cooled GeminiEnv must not be routed even on a different model_group"
    );
}

#[tokio::test]
async fn google_auth_dead_node_never_probes_and_evicts_sticky_sessions() {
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

#[tokio::test]
async fn auth_error_403_across_two_healthy_google_nodes_never_triggers_poison_abort_or_rollback() {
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

#[tokio::test]
async fn non_account_403_auth_error_across_two_healthy_nodes_triggers_poison_abort_and_rolls_back()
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

#[tokio::test]
async fn wording_only_ban_403_in_enforce_mode_never_triggers_poison_abort_or_rolls_back() {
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

#[tokio::test]
async fn sticky_hits_never_refund_swrr_to_last_picked_and_spread_fresh_sessions() {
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

#[tokio::test]
async fn held_seats_prefer_free_accounts_enforce_tier_local_lru_and_report_live_snapshot() {
    use scheduler_core::ManualClock;

    let clock = Arc::new(ManualClock::new(1_790_000_000_000));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());

    let pool = PoolConfig {
        id: CompactString::const_new("p_held_seats"),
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
        controller_epoch: CompactString::const_new("ep_held"),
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

    // 1. 3 serial committed sessions fill a1, a2, a3 (1/1 seat each) at distinct timestamps.
    let mut assigned = Vec::new();
    for (idx, sid) in ["s1", "s2", "s3"].iter().enumerate() {
        clock.advance_ms(1_000);
        let acq = eng
            .acquire(req(
                &format!("r_{idx}"),
                "p_held_seats",
                "claude-sonnet-4-6",
                sid,
            ))
            .await
            .unwrap();
        assigned.push((sid.to_string(), acq.selected_node.node_key.clone()));
        eng.commit(CommitRequest {
            lease_id: acq.lease_id.clone(),
        });
        release_ok(&eng, &acq.lease_id);
    }
    let unique_nodes: std::collections::HashSet<_> =
        assigned.iter().map(|(_, nk)| nk.clone()).collect();
    assert_eq!(
        unique_nodes.len(),
        3,
        "each session must take a distinct free seat"
    );
    assert!(!unique_nodes.contains("claude_vm:t7"));

    // live_snapshot MUST report all 3 held seats (active_sessions=1, inflight=0, held_until_ms=Some).
    let snap = eng.live_snapshot();
    for (_, nk) in &assigned {
        let node_live = snap.nodes.iter().find(|n| n.node_key == *nk).unwrap();
        assert_eq!(
            node_live.active_sessions, 1,
            "held seat must count as occupied"
        );
        assert_eq!(node_live.sessions.len(), 1);
        assert_eq!(node_live.sessions[0].inflight, 0);
        assert!(node_live.sessions[0].held_until_ms.is_some());
    }

    // 2. Refresh s1 so s2 becomes the oldest idle held seat (LRU).
    clock.advance_ms(1_000);
    let s1_turn2 = eng
        .acquire(req("r_s1_t2", "p_held_seats", "claude-sonnet-4-6", "s1"))
        .await
        .unwrap();
    assert_eq!(s1_turn2.selected_node.node_key, assigned[0].1);
    assert_eq!(s1_turn2.explain.affinity.why, Some(AffinityWhy::SessionHit));
    eng.commit(CommitRequest {
        lease_id: s1_turn2.lease_id.clone(),
    });
    release_ok(&eng, &s1_turn2.lease_id);

    // 3. 4th fresh session arrives while all Tier-10 seats are idle-held:
    //    MUST evict s2's seat (oldest idle held seat in Tier 10), NEVER spilling to Tier 7!
    clock.advance_ms(1_000);
    let s4 = eng
        .acquire(req("r_s4", "p_held_seats", "claude-sonnet-4-6", "s4"))
        .await
        .unwrap();
    assert_eq!(
        s4.selected_node.node_key, assigned[1].1,
        "4th session must evict global LRU idle held seat (s2's node) inside Tier 10"
    );
    eng.commit(CommitRequest {
        lease_id: s4.lease_id.clone(),
    });
    // Keep s4 IN-FLIGHT! Now s4's seat is actively in-flight and MUST NOT be evicted.

    // 4. 5th fresh session arrives while s4 is in-flight: must evict s3's idle held seat (oldest remaining).
    clock.advance_ms(1_000);
    let s5 = eng
        .acquire(req("r_s5", "p_held_seats", "claude-sonnet-4-6", "s5"))
        .await
        .unwrap();
    assert_eq!(
        s5.selected_node.node_key, assigned[2].1,
        "active in-flight seat must never be evicted; must evict next oldest idle seat (s3's node)"
    );
    eng.commit(CommitRequest {
        lease_id: s5.lease_id.clone(),
    });
    release_ok(&eng, &s5.lease_id);

    // 5. While s4 still occupies s2's original home node in-flight, s2 returns:
    //    transient busy spill MUST borrow a stand-in WITHOUT overwriting s2's home pin (`keep_session_pin=true`).
    clock.advance_ms(1_000);
    let s2_busy_spill = eng
        .acquire(req("r_s2_spill", "p_held_seats", "claude-sonnet-4-6", "s2"))
        .await
        .unwrap();
    assert_ne!(s2_busy_spill.selected_node.node_key, assigned[1].1);
    assert!(
        s2_busy_spill.keep_session_pin,
        "transient busy spill must keep home pin as temporary stand-in"
    );
    eng.commit(CommitRequest {
        lease_id: s2_busy_spill.lease_id.clone(),
    });
    release_ok(&eng, &s2_busy_spill.lease_id);

    // Once s4 finishes, s2's next turn returns to its home node (evicting s4's idle hold)!
    release_ok(&eng, &s4.lease_id);
    clock.advance_ms(1_000);
    let s2_home = eng
        .acquire(req("r_s2_home", "p_held_seats", "claude-sonnet-4-6", "s2"))
        .await
        .unwrap();
    assert_eq!(s2_home.selected_node.node_key, assigned[1].1);
    assert_eq!(s2_home.explain.affinity.why, Some(AffinityWhy::SessionHit));
    release_ok(&eng, &s2_home.lease_id);
}

#[tokio::test]
async fn control_plane_oauth_revoked_recovers_via_telemetry_and_unrest_without_overriding_manual_disabled()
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

#[tokio::test]
async fn fable_7d_oi_quota_exhausted_cools_only_fable_family_and_keeps_opus_sonnet_haiku_schedulable()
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

#[tokio::test]
async fn fable_429_scope_comes_from_signature_or_explicit_fable_alias_not_from_default() {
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

#[tokio::test]
async fn fable_family_cooldown_is_cleared_by_a_later_successful_fable_request() {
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

#[tokio::test]
async fn verification_required_dataplane_lock_survives_control_plane_telemetry_overwrites() {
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

// ---------------------------------------------------------------------------------------------
// R1 / R2: 30s transient ban for Timeout / Server5xx and its recovery-gated expiry
// (design §12-1 / §13.2; ted's Q1 = B half-open probe, Q2, Q3 = B).
// ---------------------------------------------------------------------------------------------

const BAN_T0: u64 = 1_800_000_000_000;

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

fn release_err(
    eng: &SchedulerEngine,
    lid: &str,
    class: ErrorClass,
    status: u16,
    retry_after_sec: Option<u64>,
) {
    eng.release(ReleaseRequest {
        lease_id: CompactString::from(lid),
        outcome: if class == ErrorClass::Timeout {
            ReleaseOutcome::Timeout
        } else {
            ReleaseOutcome::Error
        },
        http_status: Some(status),
        error_class: Some(class),
        error_signature: None,
        error_message: None,
        retry_after_sec,
        ..Default::default()
    });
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

#[tokio::test]
async fn timeout_bans_node_30s_then_unbans_only_when_recovery_clear() {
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
    // own group); a successful first byte releases the ban.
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
    // The committed success also cleared the credential-health path finding, so the next ban
    // (a 5xx, which leaves no finding) is released as soon as its 30s window ends.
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

#[tokio::test]
async fn half_open_probe_admits_one_request_at_a_time_and_waits_1s_between_probes() {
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

#[tokio::test]
async fn half_open_probe_failure_rebans_node_30s() {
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

#[tokio::test]
async fn server5xx_ban_expiry_keeps_unavailable_while_cooldown_or_probe_pending() {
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

#[tokio::test]
async fn ban_expiry_with_user_action_recovery_stays_banned() {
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
#[tokio::test]
async fn explain_reports_transient_ban_expiry_and_recovery_verdict() {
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

#[tokio::test]
async fn half_open_ban_is_released_by_sweep_once_another_success_clears_the_probe_finding() {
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

#[tokio::test]
async fn ban_expiry_in_off_mode_uses_scheduler_cooldown_fallback() {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn half_open_probe_is_exclusive_under_concurrent_acquires() {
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

#[tokio::test]
async fn fleet_breaker_downgraded_ban_signal_sinks_without_transient_ban() {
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

#[tokio::test]
async fn transient_ban_keeps_l1_session_and_l2_pins() {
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

#[tokio::test]
async fn switch_after_transient_ban_keeps_other_sessions_pinned() {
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

#[tokio::test]
async fn auth_error_releases_l1_session_pins_but_keeps_l2_device_binding() {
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

// ---------------------------------------------------------------------------------------------
// R6: a new session (no L1 hit, not Continuing) starts on the slot with the most quota headroom
// inside its own `(restricted_band, member_role, weight_tier)` group.
// ---------------------------------------------------------------------------------------------

fn quota_telemetry(node_key: &str, pct_5h: f32) -> NodeTelemetryUpdate {
    NodeTelemetryUpdate {
        node_key: CompactString::from(node_key),
        quota_util_5h_pct: Some(pct_5h),
        ..Default::default()
    }
}

#[tokio::test]
async fn new_session_prefers_higher_quota_headroom_within_tier_and_band() {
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
                    member("claude_vm:n1", "n1", MemberRole::Active, 1),
                    member("claude_vm:n2", "n2", MemberRole::Active, 2),
                    member("claude_vm:n3", "n3", MemberRole::Active, 3),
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
    // n4 has the most headroom (no usage) but sits in restricted_band 1 after a soft 429 sink.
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

    // (a) Sequential new sessions (released in between) all start on n1: SWRR only rotates
    //     peers with the same headroom, so it never moves a new session to n2/n3.
    for i in 0..3 {
        let r = eng
            .acquire(req(
                &format!("hr_a{i}"),
                "p_hr",
                "claude-sonnet-4",
                &format!("s_hr_a{i}"),
            ))
            .await
            .unwrap();
        assert_eq!(r.selected_node.node_key, "claude_vm:n1", "new session #{i}");
        assert_eq!(
            r.explain.order.last().map(|o| o.node.as_str()),
            Some("claude_vm:n4"),
            "the soft-429 band-1 node ranks below every band-0 node despite its headroom"
        );
        release_ok(&eng, &r.lease_id);
    }

    // (b) Held new sessions: headroom ranks ahead of load, so n1 keeps taking them.
    let h1 = eng
        .acquire(req("hr_b1", "p_hr", "claude-sonnet-4", "s_hr_b1"))
        .await
        .unwrap();
    let h2 = eng
        .acquire(req("hr_b2", "p_hr", "claude-sonnet-4", "s_hr_b2"))
        .await
        .unwrap();
    assert_eq!(h1.selected_node.node_key, "claude_vm:n1");
    assert_eq!(h2.selected_node.node_key, "claude_vm:n1");

    // (c) A Continuing request is not a new session: the pool's Balanced load order applies
    //     (n1 is loaded, so the idle n2 wins).
    let mut cont = req("hr_c", "p_hr", "claude-sonnet-4", "s_hr_c");
    cont.continuing_node_keys = vec![CompactString::const_new("claude_vm:gone")];
    let c = eng.acquire(cont).await.unwrap();
    assert_eq!(c.selected_node.node_key, "claude_vm:n2");

    // (e) A session with an L1 stick that spills off its busy home is not a new session either:
    //     with n2 loaded by (c), load order picks the idle n3 rather than the higher-headroom n2.
    let l1_first = eng
        .acquire(req("hr_e0", "p_hr", "claude-sonnet-4", "s_hr_e"))
        .await
        .unwrap();
    assert_eq!(l1_first.selected_node.node_key, "claude_vm:n1");
    eng.commit(CommitRequest {
        lease_id: l1_first.lease_id.clone(),
    });
    release_ok(&eng, &l1_first.lease_id);
    let busy = |on: bool| TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:n1"),
            kernel_busy: Some(on),
            ..Default::default()
        }],
    };
    eng.update_telemetry(busy(true));
    let spilled = eng
        .acquire(req("hr_e1", "p_hr", "claude-sonnet-4", "s_hr_e"))
        .await
        .unwrap();
    assert_eq!(spilled.selected_node.node_key, "claude_vm:n3");
    eng.update_telemetry(busy(false));
    for l in [&h1, &h2, &c, &spilled] {
        release_ok(&eng, &l.lease_id);
    }

    // (d) Inside restricted_band 1 (soft quota warning >= 85%) new sessions also prefer headroom.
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
    let b2 = eng_b1
        .acquire(req("hr_d2", "p_hr_b1", "claude-sonnet-4", "s_hr_d2"))
        .await
        .unwrap();
    assert_eq!(b1.selected_node.node_key, "claude_vm:q1");
    assert_eq!(b2.selected_node.node_key, "claude_vm:q1");
    release_ok(&eng_b1, &b1.lease_id);
    release_ok(&eng_b1, &b2.lease_id);
}

#[tokio::test]
async fn headroom_never_crosses_weight_tier() {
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

#[tokio::test]
async fn new_session_headroom_applies_to_every_intra_tier_strategy_but_keeps_l2_machine_home() {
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

    // Fill would pack the heavier `fa` first; a new session starts on `fb` (90% headroom).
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
    assert_eq!(r.selected_node.node_key, "claude_vm:fb");
    release_ok(&eng, &r.lease_id);

    // Ordered would take `oa` (member_order 1); a new session starts on `ob`.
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
    assert_eq!(r.selected_node.node_key, "claude_vm:ob");
    release_ok(&eng, &r.lease_id);

    // CacheFirst idle-first would avoid `cb` (occupied by another conversation); headroom ranks
    // ahead of idle-first for a new session.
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
    assert_eq!(r.selected_node.node_key, "claude_vm:cb");
    release_ok(&eng, &r.lease_id);

    // CacheFirst L2 machine home outranks headroom (R3 keeps device stickiness until expiry).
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

/// R8: `deny` Tier-10 nodes that admission accepts but every reservation refuses
/// (`max_subagents_per_session = 0` is only checked when reserving), plus one Tier-5 node that
/// takes the subagent request.
fn probe_budget_engine(deny: usize) -> Arc<SchedulerEngine> {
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
    boot_pool(EngineOptions::default(), pool, nodes, vec![])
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

#[tokio::test]
async fn selection_probe_budget_caps_at_64() {
    assert_eq!(scheduler_core::engine::SELECTION_PROBE_LIMIT, 64);

    // 63 refusing nodes + the Tier-5 node = 64 distinct probes: still inside the budget, even
    // though the LRU-evict pass re-probes all 63 (re-probes do not consume budget).
    let eng = probe_budget_engine(63);
    let ok = eng.acquire(subagent_req("b63")).await.unwrap();
    assert_eq!(ok.selected_node.node_key, "claude_vm:ok");
    release_ok(&eng, &ok.lease_id);

    // 64 refusing nodes spend the whole budget: the 65th candidate is "no candidate this
    // round", so the request exhausts instead of probing further.
    let eng = probe_budget_engine(64);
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
#[tokio::test]
async fn explain_reports_probe_budget_used() {
    let eng = probe_budget_engine(63);
    let ok = eng.acquire(subagent_req("u63")).await.unwrap();
    assert_eq!(ok.selected_node.node_key, "claude_vm:ok");
    assert_eq!(ok.explain.probe_budget_used, 64);
    release_ok(&eng, &ok.lease_id);
    let dry = eng.explain(subagent_req("u63-dry")).await.unwrap();
    assert_eq!(dry.explain.probe_budget_used, 64);

    let eng = probe_budget_engine(64);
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

/// R9: the only admitted node refuses this request with free seats (no seat to wait for) while
/// another node's 429 cooldown ends inside the recovery window: a recovery wait, not capacity.
#[tokio::test]
async fn explain_queue_kind_is_recovery_when_admitted_nodes_have_no_waitable_seat() {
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

#[tokio::test]
async fn transient_ban_in_switch_enters_recovery_wait_on_single_node_pool() {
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

#[tokio::test]
async fn transient_ban_recovery_window_respects_longer_node_cooldown() {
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
                queue_wait_ms: 15_000,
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

    // With effective recovery bound = max(30s ban, 60s cooldown) > recovery_wait_ms (30s),
    // acquire must fail immediately instead of stalling 30s in the recovery queue.
    let started = std::time::Instant::now();
    let err = eng
        .acquire(req("no-wait-60s", "p_cd_ban", "claude-sonnet-4", "s2"))
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::PoolExhausted { .. }));
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "must not stall in recovery queue when node cooldown outlasts transient ban: {:?}",
        started.elapsed()
    );
}

// ---------------------------------------------------------------------------------------------
// Gemini scheduler alignment with Anthropic SSOT:
// - 20-concurrency capacity survives 5 concurrent transient 503/429 faults with 15+ free seats
// - held_seats (300s) + idle_first dispersion + continuing_node_keys("gemini")
// - 20-concurrency multi-round mixed workload (zero leaks, zero pool deadlock)
// - ControlPlane dynamic telemetry passthrough until DataPlane natively reports
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn gemini_20_capacity_5_concurrent_transient_errors_never_lock_pool_and_real_quota_still_cools()
 {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 8, 10, 10, 32);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut g2 = node_cfg("gemini_env:g2", "g2", 8, 10, 10, 32);
    g2.node_type = NodeType::GeminiEnv;
    g2.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 1);
    m1.node_type = NodeType::GeminiEnv;
    let mut m2 = member("gemini_env:g2", "g2", MemberRole::Active, 2);
    m2.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("__virtual_gemini__"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        recovery_wait_ms: 0,
        unbound_idle_first_window_seconds: 300,
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_gem_20"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![g1, g2],
            credential_health: CredentialHealthPolicy {
                claude: CredentialHealthMode::Off,
                codex: CredentialHealthMode::Off,
                gemini: CredentialHealthMode::Enforce,
            },
            ..Default::default()
        },
        ..Default::default()
    });

    let gem_req = |rid: &str, sid: &str| {
        let mut r = req(rid, "__virtual_gemini__", "gemini-2.5-pro", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r.quota_group = Some(CompactString::const_new("gemini"));
        r.model_group = Some("gemini".to_owned());
        r.no_queue = true;
        r
    };

    // Acquire 5 concurrent leases across the 20-capacity pool.
    let mut leases = Vec::with_capacity(5);
    for i in 0..5 {
        let acq = eng
            .acquire(gem_req(&format!("burst_{i}"), &format!("sess_burst_{i}")))
            .await
            .expect("initial 5 concurrent acquires must succeed");
        leases.push(acq);
    }

    // Fail the 5 requests with the exact production fault mix:
    // 3x CRAGGemini local capacity 503 (KernelBusy), 1x upstream 503 MODEL_CAPACITY_EXHAUSTED
    // (Overloaded529), and 1x transient 429 without Retry-After (RateLimit429 soft sink).
    type FaultSpec = (
        u16,
        ErrorClass,
        &'static str,
        Option<&'static str>,
        Option<u64>,
    );
    let faults: [FaultSpec; 5] = [
        (
            503,
            ErrorClass::KernelBusy,
            "acp_tool_conflict_worker_cap",
            None,
            None,
        ),
        (
            503,
            ErrorClass::KernelBusy,
            "acp_worker_capacity_exhausted",
            None,
            None,
        ),
        (503, ErrorClass::KernelBusy, "queue_full", None, None),
        (
            503,
            ErrorClass::Overloaded529,
            "model_capacity_exhausted",
            Some("MODEL_CAPACITY_EXHAUSTED"),
            None,
        ),
        (
            429,
            ErrorClass::RateLimit429,
            "gemini_rate_limit_429",
            None,
            None,
        ),
    ];
    for (acq, (status, class, sig, up_reason, retry_after)) in leases.into_iter().zip(faults) {
        eng.release(ReleaseRequest {
            lease_id: acq.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(status),
            error_class: Some(class),
            error_signature: Some(sig.to_owned()),
            error_message: Some(sig.to_owned()),
            upstream_reason: up_reason.map(CompactString::from),
            retry_after_sec: retry_after,
            ..Default::default()
        });
    }

    // Zero nodes may enter TransientBan or whole-node cooldown.
    for nk in ["gemini_env:g1", "gemini_env:g2"] {
        let (ban_until, ban_cause, _) = eng.transient_ban_snapshot(nk);
        assert_eq!(ban_until, 0, "{nk} must not enter TransientBan");
        assert_eq!(ban_cause, None, "{nk} must have no TransientBanCause");
        let (node_cd, _, perm, _) = eng.node_health_snapshot(nk);
        assert_eq!(node_cd, 0, "{nk} must not enter whole-node cooldown");
        assert!(!perm, "{nk} must not be permanently unschedulable");
    }

    // Trigger another transient 503 MODEL_CAPACITY_EXHAUSTED on whichever node is still healthy
    // to verify the pool-wide anti-avalanche guard degrades the last remaining healthy node to
    // soft sink (restricted_band = 1) instead of locking the entire pool to 0 dispatchable nodes.
    let probe = eng
        .acquire(gem_req("anti_avalanche_probe", "sess_anti_avalanche"))
        .await
        .expect("pool must remain dispatchable");
    eng.release(ReleaseRequest {
        lease_id: probe.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(503),
        error_class: Some(ErrorClass::Overloaded529),
        error_signature: Some("model_capacity_exhausted".to_owned()),
        upstream_reason: Some(CompactString::const_new("MODEL_CAPACITY_EXHAUSTED")),
        retry_after_sec: None,
        ..Default::default()
    });

    let mut active_after = Vec::new();
    for i in 0..10 {
        let acq = eng
            .acquire(gem_req(
                &format!("after_avalanche_{i}"),
                &format!("sess_after_av_{i}"),
            ))
            .await
            .expect("last healthy node protected by anti-avalanche must serve all 10 seats");
        active_after.push(acq.lease_id);
    }
    for lid in active_after {
        release_ok(&eng, &lid);
    }

    // Exact "20 capacity (4x5), 5 concurrent transient faults -> 15 concurrent requests succeed"
    let mut nodes4 = Vec::new();
    let mut members4 = Vec::new();
    for i in 1..=4 {
        let mut n = node_cfg(&format!("gemini_env:a{i}"), &format!("a{i}"), 8, 10, 5, 32);
        n.node_type = NodeType::GeminiEnv;
        n.provider = Provider::Google;
        let mut m = member(
            &format!("gemini_env:a{i}"),
            &format!("a{i}"),
            MemberRole::Active,
            i,
        );
        m.node_type = NodeType::GeminiEnv;
        nodes4.push(n);
        members4.push(m);
    }
    let pool4 = PoolConfig {
        id: CompactString::const_new("pool_gem_4x5"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        recovery_wait_ms: 0,
        unbound_idle_first_window_seconds: 300,
        members: members4,
        ..Default::default()
    };
    let eng4 = boot_pool(EngineOptions::default(), pool4, nodes4, vec![]);
    let gem4 = |rid: &str, sid: &str| {
        let mut r = req(rid, "pool_gem_4x5", "gemini-2.5-pro", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r.quota_group = Some(CompactString::const_new("gemini"));
        r.model_group = Some("gemini".to_owned());
        r.no_queue = true;
        r
    };
    let mut wave5 = Vec::new();
    for i in 0..5 {
        wave5.push(
            eng4.acquire(gem4(&format!("w5_{i}"), &format!("sw5_{i}")))
                .await
                .unwrap(),
        );
    }
    for (acq, (status, class, sig, up_reason, retry_after)) in wave5.into_iter().zip(faults) {
        eng4.release(ReleaseRequest {
            lease_id: acq.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(status),
            error_class: Some(class),
            error_signature: Some(sig.to_owned()),
            error_message: Some(sig.to_owned()),
            upstream_reason: up_reason.map(CompactString::from),
            retry_after_sec: retry_after,
            ..Default::default()
        });
    }
    let mut next15 = Vec::with_capacity(15);
    for i in 0..15 {
        let acq = eng4
            .acquire(gem4(&format!("next15_{i}"), &format!("sn15_{i}")))
            .await
            .expect("all 15 remaining concurrent requests must acquire leases immediately");
        next15.push(acq.lease_id);
    }
    assert_eq!(next15.len(), 15);
    for lid in next15 {
        release_ok(&eng4, &lid);
    }

    // Genuine QuotaExhausted AND RateLimit429 with explicit Retry-After: 30 MUST still cool hard.
    let mut single_g = node_cfg("gemini_env:gsingle", "gsingle", 8, 10, 5, 16);
    single_g.node_type = NodeType::GeminiEnv;
    single_g.provider = Provider::Google;
    let mut single_m = member("gemini_env:gsingle", "gsingle", MemberRole::Active, 1);
    single_m.node_type = NodeType::GeminiEnv;
    let single_pool = PoolConfig {
        id: CompactString::const_new("pool_gem_single"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        recovery_wait_ms: 0,
        unbound_idle_first_window_seconds: 300,
        members: vec![single_m],
        ..Default::default()
    };
    let eng_single = boot_pool(
        EngineOptions::default(),
        single_pool,
        vec![single_g],
        vec![],
    );
    let single_req = |rid: &str, sid: &str| {
        let mut r = req(rid, "pool_gem_single", "gemini-2.5-pro", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r.quota_group = Some(CompactString::const_new("gemini"));
        r.model_group = Some("gemini".to_owned());
        r.no_queue = true;
        r
    };

    let l_ra30 = eng_single
        .acquire(single_req("ra30_1", "s_ra30"))
        .await
        .unwrap();
    eng_single.release(ReleaseRequest {
        lease_id: l_ra30.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        retry_after_sec: Some(30),
        ..Default::default()
    });
    let live_ra30 = eng_single.live_snapshot();
    let n_ra30 = live_ra30
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:gsingle")
        .unwrap();
    assert!(
        n_ra30.model_cooldowns.iter().any(
            |mc| mc.model_scope == "group:gemini" && mc.cooldown_until_ms > eng_single.now_ms()
        ),
        "Retry-After: 30 MUST still apply hard group:gemini cooldown, got {:?}",
        n_ra30.model_cooldowns
    );

    eng_single.unrest(UnrestRequest {
        node_key: CompactString::const_new("gemini_env:gsingle"),
        clear_ban: true,
        ..Default::default()
    });
    let l_qe = eng_single
        .acquire(single_req("qe_1", "s_qe"))
        .await
        .unwrap();
    eng_single.release(ReleaseRequest {
        lease_id: l_qe.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        retry_after_sec: Some(60),
        ..Default::default()
    });
    let err_qe = eng_single
        .acquire(single_req("qe_2", "s_qe2"))
        .await
        .expect_err("genuine QuotaExhausted must hard-cool and refuse probeOne");
    assert_eq!(err_qe.code(), ErrorCode::PoolExhausted);
}

#[tokio::test]
async fn gemini_held_seats_idle_first_dispersion_and_continuing_node_keys() {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 8, 10, 5, 16);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut g2 = node_cfg("gemini_env:g2", "g2", 8, 10, 5, 16);
    g2.node_type = NodeType::GeminiEnv;
    g2.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 1);
    m1.node_type = NodeType::GeminiEnv;
    let mut m2 = member("gemini_env:g2", "g2", MemberRole::Active, 2);
    m2.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("__virtual_gemini__"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        session_sticky_enabled: true,
        session_ttl_seconds: 1_800,
        unbound_idle_first_window_seconds: 300,
        queue_wait_ms: 0,
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1, g2], vec![]);

    let gem_req = |rid: &str, sid: &str| {
        let mut r = req(rid, "__virtual_gemini__", "gemini-2.5-pro", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r.no_queue = true;
        r
    };

    // 1. Session S1 acquires, commits, and completes turn 1 -> holds seat for 300s on first node.
    let s1_t1 = eng.acquire(gem_req("s1_t1", "sess_gem_1")).await.unwrap();
    let home_node = s1_t1.selected_node.node_key.clone();
    eng.commit(CommitRequest {
        lease_id: s1_t1.lease_id.clone(),
    });
    release_ok(&eng, &s1_t1.lease_id);

    let live = eng.live_snapshot();
    let home_live = live.nodes.iter().find(|n| n.node_key == home_node).unwrap();
    assert_eq!(
        home_live.active_sessions, 1,
        "committed Gemini turn with 300s idle window must retain 1 held_seat"
    );
    assert!(
        home_live
            .sessions
            .iter()
            .any(|s| s.session_id == "sess_gem_1" && s.held_until_ms.is_some()),
        "held_seat entry must carry held_until_ms for sess_gem_1, got {:?}",
        home_live.sessions
    );

    // 2. Unbound new Session S2 arrives within 300s -> idle_first disperses to the OTHER idle node!
    let s2_t1 = eng.acquire(gem_req("s2_t1", "sess_gem_2")).await.unwrap();
    assert_ne!(
        s2_t1.selected_node.node_key, home_node,
        "idle_first must disperse new Gemini session to idle account instead of piling onto held_seat home"
    );
    eng.commit(CommitRequest {
        lease_id: s2_t1.lease_id.clone(),
    });
    release_ok(&eng, &s2_t1.lease_id);

    // 3. Session S1 turn 2 sticks back to its original home node via held seat / sticky binding.
    let mut s1_t2_req = gem_req("s1_t2", "sess_gem_1");
    s1_t2_req.continuing_node_keys =
        eng.continuing_node_keys_for_session("sess_gem_1", Some("gemini"));
    let s1_t2 = eng.acquire(s1_t2_req).await.unwrap();
    assert_eq!(
        s1_t2.selected_node.node_key, home_node,
        "Session S1 turn 2 must hit its original Gemini home account"
    );
    release_ok(&eng, &s1_t2.lease_id);
}

#[tokio::test]
async fn gemini_20_concurrency_multi_round_mixed_queue_full_and_transient_429_no_leak_no_deadlock()
{
    let mut nodes = Vec::new();
    let mut members = Vec::new();
    for i in 1..=4 {
        let mut n = node_cfg(&format!("gemini_env:m{i}"), &format!("m{i}"), 8, 10, 5, 32);
        n.node_type = NodeType::GeminiEnv;
        n.provider = Provider::Google;
        let mut m = member(
            &format!("gemini_env:m{i}"),
            &format!("m{i}"),
            MemberRole::Active,
            i,
        );
        m.node_type = NodeType::GeminiEnv;
        nodes.push(n);
        members.push(m);
    }
    let pool = PoolConfig {
        id: CompactString::const_new("pool_gem_steady"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        recovery_wait_ms: 0,
        unbound_idle_first_window_seconds: 300,
        members,
        ..Default::default()
    };
    let clock = Arc::new(ManualClock::new(BAN_T0));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: "ep1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes,
            ..Default::default()
        },
        ..Default::default()
    });

    for round in 0..5 {
        let mut round_leases = Vec::with_capacity(20);
        for slot in 0..20 {
            let mut r = req(
                &format!("steady_r{round}_s{slot}"),
                "pool_gem_steady",
                "gemini-2.5-pro",
                &format!("sess_steady_{slot}"),
            );
            r.model_family = ModelFamily::Gemini;
            r.protocol = CompactString::const_new("gemini");
            r.quota_group = Some(CompactString::const_new("gemini"));
            r.model_group = Some("gemini".to_owned());
            r.no_queue = true;
            let acq = eng.acquire(r).await.unwrap_or_else(|e| {
                panic!("round {round} slot {slot} must acquire without pool deadlock: {e:?}")
            });
            round_leases.push((slot, acq));
        }

        let limited = round_leases[2].1.selected_node.node_key.clone();
        for (slot, acq) in round_leases {
            // 10% (2/20) 503 queue_full, 5% (1/20) transient 429, 85% (17/20) OK
            if slot < 2 {
                eng.release(ReleaseRequest {
                    lease_id: acq.lease_id,
                    outcome: ReleaseOutcome::Error,
                    http_status: Some(503),
                    error_class: Some(ErrorClass::KernelBusy),
                    error_signature: Some("queue_full".to_owned()),
                    ..Default::default()
                });
            } else if slot == 2 {
                eng.release(ReleaseRequest {
                    lease_id: acq.lease_id,
                    outcome: ReleaseOutcome::Error,
                    http_status: Some(429),
                    error_class: Some(ErrorClass::RateLimit429),
                    retry_after_sec: None,
                    ..Default::default()
                });
            } else {
                eng.commit(CommitRequest {
                    lease_id: acq.lease_id.clone(),
                });
                release_ok(&eng, &acq.lease_id);
            }
        }
        // Earlier in-flight successes must not erase a newly inferred group
        // cooldown. All 20 seats are available again when that deadline passes.
        let until = eng.model_cooldown_until_ms(&limited, "group:gemini");
        assert!(until > eng.now_ms());
        clock.set(until + 1);
    }

    let live = eng.live_snapshot();
    for i in 1..=4 {
        let nk = format!("gemini_env:m{i}");
        let node = live.nodes.iter().find(|n| n.node_key == nk).unwrap();
        assert_eq!(
            node.in_flight, 0,
            "{nk} must have zero leaked in_flight leases"
        );
        let (ban_until, _, _) = eng.transient_ban_snapshot(&nk);
        assert_eq!(ban_until, 0, "{nk} must never enter TransientBan");
        let (node_cd, _, _, _) = eng.node_health_snapshot(&nk);
        assert_eq!(node_cd, 0, "{nk} must never enter whole-node cooldown");
    }
}

#[tokio::test]
async fn gemini_control_plane_dynamic_telemetry_applies_until_dataplane_reports() {
    let mut g1 = node_cfg("gemini_env:gtel", "gtel", 8, 10, 10, 32);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut m1 = member("gemini_env:gtel", "gtel", MemberRole::Active, 1);
    m1.node_type = NodeType::GeminiEnv;
    let pool = PoolConfig {
        id: CompactString::const_new("pool_gem_tel"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 300,
        members: vec![m1],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1], vec![]);
    // Mirror production: Gemini is marked dataplane-owned, yet DataPlane has not yet reported
    // runtime_max_concurrency / kernel_busy / model_group_quotas.
    eng.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);

    let mut quotas = std::collections::BTreeMap::new();
    quotas.insert(
        "pro".to_owned(),
        ModelGroupQuotaTelemetry {
            remaining_fraction: Some(0.0),
            exhausted: true,
            ..Default::default()
        },
    );
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:gtel"),
                runtime_max_concurrency: Some(Some(2)),
                kernel_busy: Some(false),
                model_group_quotas: Some(quotas),
                ..Default::default()
            }],
        },
    );

    let gem_req = |rid: &str, group: &str, sid: &str| {
        let mut r = req(rid, "pool_gem_tel", "gemini-2.5-flash", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r.quota_group = Some(CompactString::from(group));
        r.model_group = Some(group.to_owned());
        r.no_queue = true;
        r
    };

    // 1. CP `model_group_quotas` (`pro` exhausted) blocks `pro` requests!
    assert!(
        eng.acquire(gem_req("tel_pro", "pro", "s_pro"))
            .await
            .is_err(),
        "CP-reported exhausted pro model_group_quotas must be honored"
    );

    // 2. CP `runtime_max_concurrency = 2` caps effective concurrency to 2 (down from config 10)!
    let l1 = eng
        .acquire(gem_req("tel_f1", "flash", "sf1"))
        .await
        .unwrap();
    let l2 = eng
        .acquire(gem_req("tel_f2", "flash", "sf2"))
        .await
        .unwrap();
    assert!(
        eng.acquire(gem_req("tel_f3", "flash", "sf3"))
            .await
            .is_err(),
        "CP-reported runtime_max_concurrency=2 must cap concurrent acquires at 2"
    );
    release_ok(&eng, &l1.lease_id);
    release_ok(&eng, &l2.lease_id);

    // 3. CP `kernel_busy = true` is persisted in node telemetry state.
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:gtel"),
                kernel_busy: Some(true),
                ..Default::default()
            }],
        },
    );
    let live_busy = eng.live_snapshot();
    assert!(
        live_busy
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:gtel")
            .unwrap()
            .kernel_busy
    );

    // 4. Once DataPlane reports `runtime_max_concurrency = 3` and `kernel_busy = false`,
    //    subsequent ControlPlane writes must NOT clobber DataPlane's fresher values.
    eng.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:gtel"),
                runtime_max_concurrency: Some(Some(3)),
                kernel_busy: Some(false),
                ..Default::default()
            }],
        },
    );
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:gtel"),
                runtime_max_concurrency: Some(Some(1)),
                kernel_busy: Some(true),
                ..Default::default()
            }],
        },
    );
    let mut dp_leases = Vec::new();
    for i in 0..3 {
        dp_leases.push(
            eng.acquire(gem_req(&format!("dp_{i}"), "flash", &format!("sdp_{i}")))
                .await
                .expect("DataPlane runtime_max_concurrency=3 must take precedence over CP=1"),
        );
    }
    assert!(
        eng.acquire(gem_req("dp_4", "flash", "sdp_4"))
            .await
            .is_err(),
        "4th acquire must respect DataPlane runtime_max_concurrency=3"
    );
    for l in dp_leases {
        release_ok(&eng, &l.lease_id);
    }
    let live_dp = eng.live_snapshot();
    assert!(
        !live_dp
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:gtel")
            .unwrap()
            .kernel_busy
    );
}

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

#[tokio::test]
async fn anti_avalanche_last_node_429_breaks_after_three_soft_sinks() {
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

#[tokio::test]
async fn anti_avalanche_break_respects_node_scope_and_caps_retry_after() {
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

#[tokio::test]
async fn anti_avalanche_soft_sink_counter_resets_on_success() {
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

#[tokio::test]
async fn anti_avalanche_deterministic_429_still_cools_down_immediately() {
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

#[tokio::test]
async fn anti_avalanche_last_node_529_breaks_after_three_soft_sinks() {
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

#[tokio::test]
async fn anti_avalanche_guard_inactive_with_a_healthy_peer() {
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

#[tokio::test]
async fn anti_avalanche_downgrades_a_wanted_cooldown_for_the_first_three_sinks() {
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

#[tokio::test]
async fn bounded_break_cooldown_is_recovery_waitable_not_pool_exhausted() {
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
