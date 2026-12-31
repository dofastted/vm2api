use super::fixtures::*;
use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

fn release_transport_failure(engine: &SchedulerEngine, lease_id: &str) {
    engine.release(ReleaseRequest {
        lease_id: CompactString::from(lease_id),
        outcome: ReleaseOutcome::Error,
        error_class: Some(ErrorClass::Transport),
        retry_after_sec: Some(0),
        ..Default::default()
    });
}

async fn pin_session_with_ttft(
    eng: &SchedulerEngine,
    pool: &str,
    home: &str,
    sid: &str,
    mid: Option<&str>,
    ttft_ms: Option<u64>,
) {
    let mut r = base_req(
        &format!("{sid}-t1"),
        pool,
        "claude-sonnet-4",
        ModelFamily::Claude,
        sid,
        mid,
    );
    r.api_key_scope.allowed_node_keys = vec![CompactString::from(home)];
    let t1 = eng.acquire(r).await.unwrap();
    assert_eq!(t1.selected_node.node_key, home);
    eng.commit(CommitRequest {
        lease_id: t1.lease_id.clone(),
    });
    match ttft_ms {
        Some(ms) => release_ok_with_ttft(eng, &t1.lease_id, ms),
        None => release_ok(eng, &t1.lease_id),
    }
}

fn boot_escape_engine_with_clock(
    pools: Vec<PoolConfig>,
    nodes: Vec<BackendNodeConfig>,
    clock: Arc<dyn scheduler_core::Clock>,
) -> SchedulerEngine {
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock);
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools,
            nodes,
            ..Default::default()
        },
        ..Default::default()
    });
    eng
}

async fn seed_node_ttft_samples(
    eng: &SchedulerEngine,
    pool: &str,
    node_key: &str,
    prefix: &str,
    samples_ms: &[u64],
) {
    for (idx, &ttft) in samples_ms.iter().enumerate() {
        let mut r = base_req(
            &format!("{prefix}-{idx}"),
            pool,
            "claude-sonnet-4",
            ModelFamily::Claude,
            &format!("{prefix}-sid-{idx}"),
            None,
        );
        r.api_key_scope.allowed_node_keys = vec![CompactString::from(node_key)];
        let acq = eng.acquire(r).await.unwrap();
        assert_eq!(acq.selected_node.node_key, node_key);
        eng.commit(CommitRequest {
            lease_id: acq.lease_id.clone(),
        });
        release_ok_with_ttft(eng, &acq.lease_id, ttft);
    }
}

pub(crate) async fn sticky_escape_on_ttft_ewma() {
    let eng = boot_escape_engine(
        vec![escape_pool(
            "pool_ttft",
            &[("claude_vm:vm1", "vm1"), ("claude_vm:vm2", "vm2")],
        )],
        vec![
            escape_node("claude_vm:vm1", "vm1", 8),
            escape_node("claude_vm:vm2", "vm2", 8),
        ],
    );
    pin_session_with_ttft(
        &eng,
        "pool_ttft",
        "claude_vm:vm1",
        "s1",
        Some("m1"),
        Some(15_000),
    )
    .await;

    let t2 = eng
        .acquire(base_req(
            "s1-t2",
            "pool_ttft",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(t2.explain.affinity.why, Some(AffinityWhy::SessionHit));
    assert!(t2.explain.sticky_escape.is_none());
    assert!(t2.explain.slot_switch.is_none());
    eng.commit(CommitRequest {
        lease_id: t2.lease_id.clone(),
    });
    release_ok_with_ttft(&eng, &t2.lease_id, 40_000);
    let q = eng.node_quality("claude_vm:vm1").unwrap();
    assert!((q.ttft_ms.unwrap() - 20_000.0).abs() < 1e-6);
    assert_eq!(q.error_rate, 0.0);

    let started = std::time::Instant::now();
    let t3 = eng
        .acquire(base_req(
            "s1-t3",
            "pool_ttft",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(t3.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        t3.explain.sticky_escape,
        Some(StickyEscapeExplain {
            node: CompactString::const_new("claude_vm:vm1"),
            reason: StickyEscapeReason::Ttft,
            error_rate: 0.0,
            ttft_ms: Some(20_000),
        })
    );
    let sw = t3
        .explain
        .slot_switch
        .clone()
        .expect("escape must be a slot switch");
    assert_eq!(sw.cause, SlotSwitchCause::StickyEscape);
    assert_eq!(sw.buffer_ms, 40);
    assert_eq!(sw.dispatchable_at_ms, sw.entered_at_ms + 40);
    assert!(started.elapsed() >= Duration::from_millis(40));
    assert_eq!(t3.prior_node_key.as_deref(), Some("claude_vm:vm1"));
    assert!(!t3.stood_in);
    assert!(!t3.keep_session_pin);
    let released = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s1")),
        ..Default::default()
    });
    assert!(
        released.bindings.is_empty(),
        "escape must release L1 before the switch: {:?}",
        released.bindings
    );
    eng.commit(CommitRequest {
        lease_id: t3.lease_id.clone(),
    });
    release_ok(&eng, &t3.lease_id);

    let ss = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s1")),
        ..Default::default()
    });
    assert_eq!(ss.bindings.len(), 1);
    assert_eq!(ss.bindings[0].node_key, "claude_vm:vm2");
    let ms = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m1")),
        ..Default::default()
    });
    assert_eq!(ms.bindings.len(), 1);
    assert_eq!(ms.bindings[0].node_key, "claude_vm:vm1");

    let t4 = eng
        .acquire(base_req(
            "s1-t4",
            "pool_ttft",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(t4.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(t4.explain.affinity.why, Some(AffinityWhy::SessionHit));
    assert!(t4.explain.sticky_escape.is_none());
    release_ok(&eng, &t4.lease_id);
}

pub(crate) async fn sticky_escape_on_error_rate() {
    let eng = boot_escape_engine(
        vec![escape_pool(
            "pool_err",
            &[("claude_vm:vm3", "vm3"), ("claude_vm:vm4", "vm4")],
        )],
        vec![
            escape_node("claude_vm:vm3", "vm3", 8),
            escape_node("claude_vm:vm4", "vm4", 8),
        ],
    );
    pin_session_with_ttft(&eng, "pool_err", "claude_vm:vm3", "s1", None, None).await;

    let only_vm3 = |rid: &str, sid: &str| {
        let mut r = base_req(
            rid,
            "pool_err",
            "claude-sonnet-4",
            ModelFamily::Claude,
            sid,
            None,
        );
        r.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm3")];
        r
    };
    for i in 0..3 {
        let l = eng
            .acquire(only_vm3(&format!("x{i}"), &format!("other-{i}")))
            .await
            .unwrap();
        assert_eq!(l.selected_node.node_key, "claude_vm:vm3");
        release_transport_failure(&eng, &l.lease_id);
    }
    let rf = eng.acquire(only_vm3("rf", "other-rf")).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: rf.lease_id.clone(),
        outcome: ReleaseOutcome::Error,
        http_status: Some(400),
        error_class: Some(ErrorClass::RequestProtocol),
        ..Default::default()
    });
    let q = eng.node_quality("claude_vm:vm3").unwrap();
    assert!((q.error_rate - 0.488).abs() < 1e-9, "got {}", q.error_rate);
    assert_eq!(q.samples, 4);
    let dry = eng
        .explain(base_req(
            "s1-dry",
            "pool_err",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        dry.selected_node.unwrap().node_key,
        "claude_vm:vm3",
        "0.488 must not escape"
    );
    assert!(dry.explain.sticky_escape.is_none());

    let x = eng.acquire(only_vm3("x3", "other-3")).await.unwrap();
    let mut next = base_req(
        "x3",
        "pool_err",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "other-3",
        None,
    );
    next.attempt_no = 2;
    next.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm4")];
    let switched = eng
        .switch(SwitchRequest {
            release_lease_id: x.lease_id.clone(),
            failure: FailureReport {
                error_class: ErrorClass::Transport,
                retry_after_sec: Some(0),
                ..Default::default()
            },
            next_attempt: next,
        })
        .await
        .unwrap();
    assert_eq!(switched.selected_node.node_key, "claude_vm:vm4");
    release_ok(&eng, &switched.lease_id);
    let q = eng.node_quality("claude_vm:vm3").unwrap();
    assert!((q.error_rate - 0.5904).abs() < 1e-9, "got {}", q.error_rate);
    assert_eq!(q.ttft_ms, None);

    let t2 = eng
        .acquire(base_req(
            "s1-t2",
            "pool_err",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm4");
    let esc = t2.explain.sticky_escape.clone().unwrap();
    assert_eq!(esc.node, "claude_vm:vm3");
    assert_eq!(esc.reason, StickyEscapeReason::ErrorRate);
    assert!((esc.error_rate - 0.5904).abs() < 1e-9);
    assert_eq!(esc.ttft_ms, None);
    assert_eq!(
        t2.explain.slot_switch.as_ref().map(|s| s.cause),
        Some(SlotSwitchCause::StickyEscape)
    );
    assert_eq!(t2.prior_node_key.as_deref(), Some("claude_vm:vm3"));
    release_ok(&eng, &t2.lease_id);
}

pub(crate) async fn sticky_escape_concurrency_full() {
    let mut pool = escape_pool(
        "pool_cf",
        &[("claude_vm:vm1", "vm1"), ("claude_vm:vm2", "vm2")],
    );
    pool.slot_switch_enqueue_buffer_ms = 500;
    pool.session_overflow_policy = SessionOverflowPolicy::SpillImmediately;
    assert!(pool.sticky_escape_enabled);
    let eng = boot_escape_engine(
        vec![pool],
        vec![
            node_cfg(
                "claude_vm:vm1",
                NodeType::ClaudeVm,
                "vm1",
                Provider::Anthropic,
                8,
                1,
                1,
            ),
            escape_node("claude_vm:vm2", "vm2", 8),
        ],
    );
    pin_session_with_ttft(
        &eng,
        "pool_cf",
        "claude_vm:vm1",
        "s1",
        Some("m1"),
        Some(1_000),
    )
    .await;

    let mut hold = base_req(
        "hold",
        "pool_cf",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-other",
        None,
    );
    hold.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let holder = eng.acquire(hold).await.unwrap();
    assert_eq!(holder.selected_node.node_key, "claude_vm:vm1");

    let started = std::time::Instant::now();
    let t2 = eng
        .acquire(base_req(
            "s1-t2",
            "pool_cf",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "busy spill must not wait out the switch buffer: {:?}",
        started.elapsed()
    );
    assert!(t2.explain.slot_switch.is_none());
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm2");
    assert!(t2.stood_in);
    assert!(t2.keep_session_pin);
    assert!(t2.preserve_machine_home);
    assert!(t2.explain.sticky_escape.is_none());
    assert!(
        t2.explain
            .affinity
            .notes
            .iter()
            .any(|n| n.why == AffinityWhy::SessionSpillBusy && n.node == "claude_vm:vm1"),
        "busy home must be reported as SessionSpillBusy: {:?}",
        t2.explain.affinity.notes
    );
    eng.commit(CommitRequest {
        lease_id: t2.lease_id.clone(),
    });
    release_ok(&eng, &t2.lease_id);
    release_ok(&eng, &holder.lease_id);

    let q = eng.node_quality("claude_vm:vm1").unwrap();
    assert_eq!(q.error_rate, 0.0);
    assert_eq!(q.samples, 2);

    let ss = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s1")),
        ..Default::default()
    });
    assert_eq!(ss.bindings.len(), 1);
    assert_eq!(ss.bindings[0].node_key, "claude_vm:vm1");
    let ms = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m1")),
        ..Default::default()
    });
    assert_eq!(ms.bindings.len(), 1);
    assert_eq!(ms.bindings[0].node_key, "claude_vm:vm1");

    let t3 = eng
        .acquire(base_req(
            "s1-t3",
            "pool_cf",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(t3.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(t3.explain.affinity.why, Some(AffinityWhy::SessionHit));
    assert!(!t3.stood_in);
    assert!(t3.explain.sticky_escape.is_none());
    assert!(t3.explain.slot_switch.is_none());
    release_ok(&eng, &t3.lease_id);
}

pub(crate) async fn explain_quality_reports_selected_node_ewma() {
    let eng = boot_escape_engine(
        vec![escape_pool(
            "pool_q",
            &[("claude_vm:vm1", "vm1"), ("claude_vm:vm2", "vm2")],
        )],
        vec![
            escape_node("claude_vm:vm1", "vm1", 8),
            escape_node("claude_vm:vm2", "vm2", 8),
        ],
    );
    let mut r1 = base_req(
        "q1",
        "pool_q",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s1",
        None,
    );
    r1.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t1 = eng.acquire(r1).await.unwrap();
    assert!(t1.explain.quality.is_none());
    assert!(
        serde_json::to_value(&t1.explain)
            .unwrap()
            .get("quality")
            .is_none()
    );
    eng.commit(CommitRequest {
        lease_id: t1.lease_id.clone(),
    });
    release_ok_with_ttft(&eng, &t1.lease_id, 2_000);

    let mut other = base_req(
        "q-other",
        "pool_q",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-other",
        None,
    );
    other.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let o = eng.acquire(other).await.unwrap();
    release_transport_failure(&eng, &o.lease_id);

    let t2 = eng
        .acquire(base_req(
            "q2",
            "pool_q",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm1");
    let q = t2.explain.quality.clone().expect("vm1 has samples");
    assert!((q.error_rate_ewma - 0.2).abs() < 1e-9, "{q:?}");
    assert_eq!(q.ttft_ewma_ms, Some(2_000));
    assert_eq!(q.samples, 2);
    release_ok(&eng, &t2.lease_id);
}

pub(crate) async fn sticky_escape_stays_in_priority_group_and_skips_tool_loops_strict_and_disabled()
{
    let mut strict = escape_pool(
        "p_strict",
        &[("claude_vm:s1", "s1"), ("claude_vm:s2", "s2")],
    );
    strict.session_overflow_policy = SessionOverflowPolicy::Strict;
    let mut off = escape_pool("p_off", &[("claude_vm:o1", "o1"), ("claude_vm:o2", "o2")]);
    off.sticky_escape_enabled = false;
    let eng = boot_escape_engine(
        vec![
            escape_pool("p_tier", &[("claude_vm:hi", "hi"), ("claude_vm:lo", "lo")]),
            escape_pool("p_tool", &[("claude_vm:t1", "t1"), ("claude_vm:t2", "t2")]),
            strict,
            off,
        ],
        vec![
            escape_node("claude_vm:hi", "hi", 9),
            escape_node("claude_vm:lo", "lo", 5),
            escape_node("claude_vm:t1", "t1", 8),
            escape_node("claude_vm:t2", "t2", 8),
            escape_node("claude_vm:s1", "s1", 8),
            escape_node("claude_vm:s2", "s2", 8),
            escape_node("claude_vm:o1", "o1", 8),
            escape_node("claude_vm:o2", "o2", 8),
        ],
    );
    for (pool, home, sid) in [
        ("p_tier", "claude_vm:hi", "sess-tier"),
        ("p_tool", "claude_vm:t1", "sess-tool"),
        ("p_strict", "claude_vm:s1", "sess-strict"),
        ("p_off", "claude_vm:o1", "sess-off"),
    ] {
        seed_node_ttft_samples(&eng, pool, home, sid, &[30_000]).await;
        pin_session_with_ttft(&eng, pool, home, sid, None, Some(30_000)).await;
        assert!(eng.node_quality(home).unwrap().ttft_ms.unwrap() > 15_000.0);
    }

    let turn = |rid: &str, pool: &str, sid: &str| {
        base_req(rid, pool, "claude-sonnet-4", ModelFamily::Claude, sid, None)
    };
    let stays = |resp: &AcquireResponse, home: &str| {
        assert_eq!(resp.selected_node.node_key, home);
        assert_eq!(resp.explain.affinity.why, Some(AffinityWhy::SessionHit));
        assert!(resp.explain.sticky_escape.is_none());
        assert!(resp.explain.slot_switch.is_none());
    };

    let r = eng
        .acquire(turn("tier-t2", "p_tier", "sess-tier"))
        .await
        .unwrap();
    stays(&r, "claude_vm:hi");
    release_ok(&eng, &r.lease_id);

    let mut tool = turn("tool-t2", "p_tool", "sess-tool");
    tool.is_tool_continuation = true;
    let r = eng.acquire(tool).await.unwrap();
    stays(&r, "claude_vm:t1");
    release_ok(&eng, &r.lease_id);
    let dry = eng
        .explain(turn("tool-dry", "p_tool", "sess-tool"))
        .await
        .unwrap();
    assert_eq!(dry.selected_node.unwrap().node_key, "claude_vm:t2");
    assert_eq!(
        dry.explain.sticky_escape.as_ref().map(|e| e.reason),
        Some(StickyEscapeReason::Ttft)
    );
    assert!(dry.explain.slot_switch.is_none());
    let r = eng
        .acquire(turn("tool-t3", "p_tool", "sess-tool"))
        .await
        .unwrap();
    assert_eq!(r.selected_node.node_key, "claude_vm:t2");
    assert_eq!(
        r.explain.sticky_escape.as_ref().map(|e| e.reason),
        Some(StickyEscapeReason::Ttft)
    );
    release_ok(&eng, &r.lease_id);

    let r = eng
        .acquire(turn("strict-t2", "p_strict", "sess-strict"))
        .await
        .unwrap();
    stays(&r, "claude_vm:s1");
    release_ok(&eng, &r.lease_id);
    let r = eng
        .acquire(turn("off-t2", "p_off", "sess-off"))
        .await
        .unwrap();
    stays(&r, "claude_vm:o1");
    release_ok(&eng, &r.lease_id);
}

pub(crate) async fn quality_ewma_is_leader_only_memory_and_resets_on_role_change() {
    let eng = boot_escape_engine(
        vec![escape_pool("p_role", &[("claude_vm:r1", "r1")])],
        vec![escape_node("claude_vm:r1", "r1", 8)],
    );
    let acquire_release = |rid: &'static str| {
        let eng = &eng;
        async move {
            let l = eng
                .acquire(base_req(
                    rid,
                    "p_role",
                    "claude-sonnet-4",
                    ModelFamily::Claude,
                    rid,
                    None,
                ))
                .await
                .unwrap();
            release_ok_with_ttft(eng, &l.lease_id, 30_000);
        }
    };

    acquire_release("lead-1").await;
    assert_eq!(eng.node_quality("claude_vm:r1").unwrap().samples, 1);

    assert_eq!(eng.set_role(Role::Standby), Role::Leader);
    assert!(eng.node_quality("claude_vm:r1").is_none());
    acquire_release("standby-1").await;
    assert!(eng.node_quality("claude_vm:r1").is_none());

    assert_eq!(eng.set_role(Role::Leader), Role::Standby);
    assert!(eng.node_quality("claude_vm:r1").is_none());
    acquire_release("lead-2").await;
    let q = eng.node_quality("claude_vm:r1").unwrap();
    assert_eq!(q.samples, 1);
    assert_eq!(q.ttft_ms, Some(30_000.0));

    assert_eq!(eng.set_role(Role::Leader), Role::Leader);
    assert_eq!(eng.node_quality("claude_vm:r1").unwrap().samples, 1);
}

pub(crate) async fn sticky_escape_keeps_l1_without_downgrade_when_peer_races_full() {
    let mut pool = escape_pool(
        "p_escape_race",
        &[
            ("claude_vm:vm1", "vm1"),
            ("claude_vm:vm2", "vm2"),
            ("claude_vm:vm_low", "vm_low"),
        ],
    );
    pool.slot_switch_enqueue_buffer_ms = 80;
    let eng = Arc::new(boot_escape_engine(
        vec![pool],
        vec![
            escape_node("claude_vm:vm1", "vm1", 8),
            node_cfg(
                "claude_vm:vm2",
                NodeType::ClaudeVm,
                "vm2",
                Provider::Anthropic,
                8,
                1,
                1,
            ),
            escape_node("claude_vm:vm_low", "vm_low", 4),
        ],
    ));

    seed_node_ttft_samples(
        &eng,
        "p_escape_race",
        "claude_vm:vm1",
        "warm-race",
        &[40_000],
    )
    .await;
    pin_session_with_ttft(
        &eng,
        "p_escape_race",
        "claude_vm:vm1",
        "s1",
        Some("m1"),
        Some(40_000),
    )
    .await;

    let escaping = tokio::spawn({
        let eng = Arc::clone(&eng);
        async move {
            eng.acquire(base_req(
                "s1-race",
                "p_escape_race",
                "claude-sonnet-4",
                ModelFamily::Claude,
                "s1",
                Some("m1"),
            ))
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;

    let mut hog_req = base_req(
        "hog-vm2",
        "p_escape_race",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-hog",
        None,
    );
    hog_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    let hog = eng.acquire(hog_req).await.unwrap();
    assert_eq!(hog.selected_node.node_key, "claude_vm:vm2");

    let kept = tokio::time::timeout(Duration::from_secs(2), escaping)
        .await
        .expect("escaping turn finishes")
        .unwrap()
        .unwrap();
    assert_eq!(kept.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(kept.explain.affinity.why, Some(AffinityWhy::SessionHit));
    assert!(kept.explain.sticky_escape.is_none());
    assert!(kept.explain.slot_switch.is_none());

    let l1 = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s1")),
        ..Default::default()
    });
    assert_eq!(l1.bindings.len(), 1);
    assert_eq!(l1.bindings[0].node_key, "claude_vm:vm1");

    release_ok(&eng, &kept.lease_id);
    release_ok(&eng, &hog.lease_id);

    let switched = eng
        .acquire(base_req(
            "s1-escape-ok",
            "p_escape_race",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(switched.selected_node.node_key, "claude_vm:vm2");
    assert!(switched.explain.sticky_escape.is_some());
    assert_eq!(
        switched.explain.slot_switch.as_ref().map(|s| s.cause),
        Some(SlotSwitchCause::StickyEscape)
    );
    release_ok(&eng, &switched.lease_id);
}

pub(crate) async fn jev_downgrade_ewma_escape_preserves_machine_home_and_never_pollutes_l2() {
    let mut origin_pool = escape_pool("p_origin", &[("claude_vm:vm_main", "vm_main")]);
    origin_pool.machine_sticky_enabled = true;
    let mut down_pool = escape_pool(
        "p_jev_down",
        &[("claude_vm:dn1", "dn1"), ("claude_vm:dn2", "dn2")],
    );
    down_pool.pool_role = PoolRole::Downgrade;
    down_pool.machine_sticky_enabled = true;
    down_pool.session_sticky_enabled = true;

    let eng = boot_escape_engine(
        vec![origin_pool, down_pool],
        vec![
            escape_node("claude_vm:vm_main", "vm_main", 10),
            escape_node("claude_vm:dn1", "dn1", 10),
            escape_node("claude_vm:dn2", "dn2", 10),
        ],
    );

    let mut warm_req = base_req(
        "jev-esc-warm",
        "p_origin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-jev-warm",
        None,
    );
    warm_req.jev_downgrade_pool_id = Some(CompactString::const_new("p_jev_down"));
    warm_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:dn1")];
    let warm = eng.acquire(warm_req).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: warm.lease_id.clone(),
    });
    release_ok_with_ttft(&eng, &warm.lease_id, 40_000);

    let mut t1_req = base_req(
        "jev-esc-t1",
        "p_origin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-jev-esc",
        Some("m-jev"),
    );
    t1_req.jev_downgrade_pool_id = Some(CompactString::const_new("p_jev_down"));
    t1_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:dn1")];
    let t1 = eng.acquire(t1_req).await.unwrap();
    assert_eq!(t1.resolved_pool_id, "p_jev_down");
    assert_eq!(t1.selected_node.node_key, "claude_vm:dn1");
    assert!(t1.preserve_machine_home);
    eng.commit(CommitRequest {
        lease_id: t1.lease_id.clone(),
    });
    release_ok_with_ttft(&eng, &t1.lease_id, 40_000);

    let m_before = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m-jev")),
        ..Default::default()
    });
    assert_eq!(m_before.total, 0);

    let mut t2_req = base_req(
        "jev-esc-t2",
        "p_origin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-jev-esc",
        Some("m-jev"),
    );
    t2_req.jev_downgrade_pool_id = Some(CompactString::const_new("p_jev_down"));
    let t2 = eng.acquire(t2_req).await.unwrap();
    assert_eq!(t2.resolved_pool_id, "p_jev_down");
    assert_eq!(t2.selected_node.node_key, "claude_vm:dn2");
    assert!(t2.explain.sticky_escape.is_some());
    assert!(
        t2.preserve_machine_home,
        "JEV downgrade EWMA escape must keep preserve_machine_home=true"
    );
    assert!(
        t2.stood_in,
        "JEV downgrade EWMA escape must keep stood_in=true"
    );

    eng.commit(CommitRequest {
        lease_id: t2.lease_id.clone(),
    });
    release_ok(&eng, &t2.lease_id);

    let l1_after = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        pool_id: Some(CompactString::const_new("p_jev_down")),
        session_id: Some(CompactString::const_new("s-jev-esc")),
        ..Default::default()
    });
    assert_eq!(l1_after.bindings.len(), 1);
    assert_eq!(l1_after.bindings[0].node_key, "claude_vm:dn2");

    let m_after = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m-jev")),
        ..Default::default()
    });
    assert_eq!(
        m_after.total, 0,
        "JEV downgrade EWMA escape + commit must NEVER pollute L2 machine_sticks"
    );
}

pub(crate) async fn sticky_escape_reserves_probe_budget_slot_for_home_fallback() {
    let mut member_specs: Vec<(String, String)> =
        vec![("claude_vm:vm_home".to_owned(), "vm_home".to_owned())];
    let mut nodes = vec![escape_node("claude_vm:vm_home", "vm_home", 8)];
    for i in 0..64 {
        let key = format!("claude_vm:vm_p{i:02}");
        let id = format!("vm_p{i:02}");
        let mut peer = escape_node(&key, &id, 8);
        peer.capacity.max_subagents_per_session = Some(0);
        nodes.push(peer);
        member_specs.push((key, id));
    }
    let refs: Vec<(&str, &str)> = member_specs
        .iter()
        .map(|(k, id)| (k.as_str(), id.as_str()))
        .collect();
    let mut pool = escape_pool("p_r7_r8", &refs);
    pool.slot_switch_enqueue_buffer_ms = 1;
    let eng = boot_escape_engine(vec![pool], nodes);

    seed_node_ttft_samples(
        &eng,
        "p_r7_r8",
        "claude_vm:vm_home",
        "warm-r7-r8",
        &[40_000],
    )
    .await;
    pin_session_with_ttft(
        &eng,
        "p_r7_r8",
        "claude_vm:vm_home",
        "s-r7-r8",
        None,
        Some(40_000),
    )
    .await;

    eng.acquire(base_req(
        "root-r7-r8",
        "p_r7_r8",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "parent-r7-r8",
        None,
    ))
    .await
    .unwrap();
    let mut turn2 = base_req(
        "s-r7-r8-t2",
        "p_r7_r8",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-r7-r8",
        None,
    );
    turn2.parent_session_id = Some(CompactString::const_new("parent-r7-r8"));
    turn2.no_queue = true;

    let resp = eng
        .acquire(turn2)
        .await
        .expect("healthy L1 home must still have 1 reserved probe slot for fallback");
    assert_eq!(resp.selected_node.node_key, "claude_vm:vm_home");
    assert_eq!(resp.explain.affinity.why, Some(AffinityWhy::SessionHit));
    assert!(resp.explain.sticky_escape.is_none());
    assert!(resp.explain.probe_budget_used <= 64);
    assert_eq!(resp.explain.probe_budget_used, 64);

    let l1 = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        pool_id: Some(CompactString::const_new("p_r7_r8")),
        session_id: Some(CompactString::const_new("s-r7-r8")),
        ..Default::default()
    });
    assert_eq!(l1.bindings.len(), 1);
    assert_eq!(l1.bindings[0].node_key, "claude_vm:vm_home");
    release_ok(&eng, &resp.lease_id);
}

pub(crate) async fn sticky_escape_respects_deadline_short_buffer_and_zero_budget() {
    let mut pool = escape_pool(
        "p_esc_dl",
        &[
            ("claude_vm:vm_home", "vm_home"),
            ("claude_vm:vm_peer", "vm_peer"),
        ],
    );
    pool.slot_switch_enqueue_buffer_ms = 250;
    let eng = boot_escape_engine(
        vec![pool],
        vec![
            escape_node("claude_vm:vm_home", "vm_home", 10),
            node_cfg(
                "claude_vm:vm_peer",
                NodeType::ClaudeVm,
                "vm_peer",
                Provider::Anthropic,
                10,
                1,
                1,
            ),
        ],
    );

    seed_node_ttft_samples(
        &eng,
        "p_esc_dl",
        "claude_vm:vm_home",
        "warm-esc-dl",
        &[40_000],
    )
    .await;
    pin_session_with_ttft(
        &eng,
        "p_esc_dl",
        "claude_vm:vm_home",
        "s_short_esc",
        None,
        Some(40_000),
    )
    .await;

    let short_req_a = base_req(
        "esc-short-a",
        "p_esc_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_short_esc",
        None,
    );
    let t_a1 = std::time::Instant::now();
    let resp_a1 = eng
        .acquire_with_deadline(
            short_req_a,
            Some(tokio::time::Instant::now() + Duration::from_millis(30)),
        )
        .await
        .unwrap();
    assert_eq!(resp_a1.selected_node.node_key, "claude_vm:vm_home");
    assert!(resp_a1.explain.sticky_escape.is_none());
    assert!(
        t_a1.elapsed() < Duration::from_millis(120),
        "short-budget StickyEscape slept through enqueue buffer: {:?}",
        t_a1.elapsed()
    );
    release_ok(&eng, &resp_a1.lease_id);

    let mut peer_hold_req = base_req(
        "esc-peer-hold",
        "p_esc_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_other_peer",
        None,
    );
    peer_hold_req.exclude_nodes = vec![CompactString::const_new("claude_vm:vm_home")];
    let peer_hold = eng.acquire(peer_hold_req).await.unwrap();
    assert_eq!(peer_hold.selected_node.node_key, "claude_vm:vm_peer");

    let short_req_b = base_req(
        "esc-short-b",
        "p_esc_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_short_esc",
        None,
    );
    let t_a2 = std::time::Instant::now();
    let resp_a2 = eng
        .acquire_with_deadline(
            short_req_b,
            Some(tokio::time::Instant::now() + Duration::from_millis(30)),
        )
        .await
        .unwrap();
    assert_eq!(resp_a2.selected_node.node_key, "claude_vm:vm_home");
    assert!(resp_a2.explain.sticky_escape.is_none());
    assert!(
        t_a2.elapsed() < Duration::from_millis(120),
        "short-budget StickyEscape with busy peer exceeded deadline: {:?}",
        t_a2.elapsed()
    );
    release_ok(&eng, &resp_a2.lease_id);
    release_ok(&eng, &peer_hold.lease_id);

    let zero_req = base_req(
        "esc-zero",
        "p_esc_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_short_esc",
        None,
    );
    let t_b = std::time::Instant::now();
    let err_b = eng
        .acquire_with_deadline(zero_req, Some(tokio::time::Instant::now()))
        .await
        .unwrap_err();
    assert!(
        matches!(err_b, ScheduleError::PoolExhausted { .. }),
        "expected PoolExhausted for 0ms remaining budget, got {err_b:?}"
    );
    assert!(
        t_b.elapsed() < Duration::from_millis(80),
        "zero-budget StickyEscape stalled: {:?}",
        t_b.elapsed()
    );
    assert_eq!(eng.health().active_leases, 0);
}

pub(crate) async fn sticky_escape_does_not_ping_pong_when_all_peers_also_have_high_ttft() {
    let eng = boot_escape_engine(
        vec![escape_pool(
            "pool_4280",
            &[("claude_vm:vm_a", "vm_a"), ("claude_vm:vm_b", "vm_b")],
        )],
        vec![
            escape_node("claude_vm:vm_a", "vm_a", 8),
            escape_node("claude_vm:vm_b", "vm_b", 8),
        ],
    );

    seed_node_ttft_samples(
        &eng,
        "pool_4280",
        "claude_vm:vm_a",
        "warm-a",
        &[20_000, 20_000],
    )
    .await;
    seed_node_ttft_samples(
        &eng,
        "pool_4280",
        "claude_vm:vm_b",
        "warm-b",
        &[20_000, 20_000],
    )
    .await;
    assert!(eng.node_quality("claude_vm:vm_a").unwrap().ttft_ms.unwrap() > 15_000.0);
    assert!(eng.node_quality("claude_vm:vm_b").unwrap().ttft_ms.unwrap() > 15_000.0);

    pin_session_with_ttft(
        &eng,
        "pool_4280",
        "claude_vm:vm_a",
        "s-4280",
        Some("m-4280"),
        Some(20_000),
    )
    .await;
    let _ = eng.drain_persistence(DrainRequest::default());

    for turn in 2..=7 {
        let resp = eng
            .acquire(base_req(
                &format!("s-4280-t{turn}"),
                "pool_4280",
                "claude-sonnet-4",
                ModelFamily::Claude,
                "s-4280",
                Some("m-4280"),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp.selected_node.node_key, "claude_vm:vm_a",
            "turn {turn} must stay pinned on vm_a when vm_b is equally slow"
        );
        assert_eq!(resp.explain.affinity.why, Some(AffinityWhy::SessionHit));
        assert!(
            resp.explain.sticky_escape.is_none(),
            "turn {turn} must not trigger sticky_escape: {:?}",
            resp.explain.sticky_escape
        );
        assert!(
            resp.explain.slot_switch.is_none(),
            "turn {turn} must not enter slot_switch"
        );
        assert_eq!(resp.reset_generation, 0);
        assert_eq!(resp.sticky_generation, 1);
        eng.commit(CommitRequest {
            lease_id: resp.lease_id.clone(),
        });
        release_ok_with_ttft(&eng, &resp.lease_id, 20_000);
    }

    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained.sticky_reset_watermarks.is_empty(),
        "must record 0 reset_watermark increments when no escape occurs: {:?}",
        drained.sticky_reset_watermarks
    );
}

pub(crate) async fn sticky_escape_requires_min_samples_allows_healthy_peer_and_respects_session_cooldown()
 {
    let clock = Arc::new(scheduler_core::ManualClock::new(1_000_000));
    let eng = boot_escape_engine_with_clock(
        vec![escape_pool(
            "pool_cd",
            &[("claude_vm:vm_a", "vm_a"), ("claude_vm:vm_b", "vm_b")],
        )],
        vec![
            escape_node("claude_vm:vm_a", "vm_a", 8),
            escape_node("claude_vm:vm_b", "vm_b", 8),
        ],
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    );

    seed_node_ttft_samples(&eng, "pool_cd", "claude_vm:vm_b", "fast-b", &[2_000, 2_000]).await;

    pin_session_with_ttft(
        &eng,
        "pool_cd",
        "claude_vm:vm_a",
        "s-cd",
        Some("m-cd"),
        Some(25_000),
    )
    .await;

    let t2 = eng
        .acquire(base_req(
            "s-cd-t2",
            "pool_cd",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-cd",
            Some("m-cd"),
        ))
        .await
        .unwrap();
    assert_eq!(
        t2.selected_node.node_key, "claude_vm:vm_a",
        "single slow TTFT sample must not trigger escape"
    );
    assert!(t2.explain.sticky_escape.is_none());
    eng.commit(CommitRequest {
        lease_id: t2.lease_id.clone(),
    });
    release_ok_with_ttft(&eng, &t2.lease_id, 25_000);

    let t3 = eng
        .acquire(base_req(
            "s-cd-t3",
            "pool_cd",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-cd",
            Some("m-cd"),
        ))
        .await
        .unwrap();
    assert_eq!(t3.selected_node.node_key, "claude_vm:vm_b");
    assert_eq!(
        t3.explain.sticky_escape.as_ref().map(|e| e.reason),
        Some(StickyEscapeReason::Ttft)
    );
    eng.commit(CommitRequest {
        lease_id: t3.lease_id.clone(),
    });
    release_ok_with_ttft(&eng, &t3.lease_id, 30_000);
    seed_node_ttft_samples(
        &eng,
        "pool_cd",
        "claude_vm:vm_b",
        "slow-b",
        &[30_000, 30_000, 30_000, 30_000],
    )
    .await;
    seed_node_ttft_samples(
        &eng,
        "pool_cd",
        "claude_vm:vm_a",
        "recover-a",
        &[2_000, 2_000, 2_000, 2_000, 2_000, 2_000, 2_000, 2_000],
    )
    .await;
    assert!(eng.node_quality("claude_vm:vm_b").unwrap().ttft_ms.unwrap() > 15_000.0);
    assert!(eng.node_quality("claude_vm:vm_a").unwrap().ttft_ms.unwrap() < 10_000.0);

    clock.advance_ms(30_000);
    let t4 = eng
        .acquire(base_req(
            "s-cd-t4",
            "pool_cd",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-cd",
            Some("m-cd"),
        ))
        .await
        .unwrap();
    assert_eq!(
        t4.selected_node.node_key, "claude_vm:vm_b",
        "session must not secondary-escape within cooldown window"
    );
    assert!(t4.explain.sticky_escape.is_none());
    eng.commit(CommitRequest {
        lease_id: t4.lease_id.clone(),
    });
    release_ok(&eng, &t4.lease_id);

    clock.advance_ms(300_000);
    let t5 = eng
        .acquire(base_req(
            "s-cd-t5",
            "pool_cd",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-cd",
            Some("m-cd"),
        ))
        .await
        .unwrap();
    assert_eq!(t5.selected_node.node_key, "claude_vm:vm_a");
    assert_eq!(
        t5.explain.sticky_escape.as_ref().map(|e| e.reason),
        Some(StickyEscapeReason::Ttft)
    );
    release_ok(&eng, &t5.lease_id);
}

pub(crate) async fn sticky_escape_error_rate_checks_peer_quality_and_hysteresis() {
    let eng = boot_escape_engine(
        vec![escape_pool(
            "pool_err_peer",
            &[("claude_vm:vm1", "vm1"), ("claude_vm:vm2", "vm2")],
        )],
        vec![
            escape_node("claude_vm:vm1", "vm1", 8),
            escape_node("claude_vm:vm2", "vm2", 8),
        ],
    );
    pin_session_with_ttft(&eng, "pool_err_peer", "claude_vm:vm1", "s-err", None, None).await;

    let fail_n = |node_key: &'static str, prefix: &'static str, count: usize| {
        let eng = &eng;
        async move {
            for i in 0..count {
                let mut r = base_req(
                    &format!("{prefix}-{i}"),
                    "pool_err_peer",
                    "claude-sonnet-4",
                    ModelFamily::Claude,
                    &format!("{prefix}-s-{i}"),
                    None,
                );
                r.api_key_scope.allowed_node_keys = vec![CompactString::from(node_key)];
                let l = eng.acquire(r).await.unwrap();
                assert_eq!(l.selected_node.node_key, node_key);
                release_transport_failure(eng, &l.lease_id);
            }
        }
    };

    fail_n("claude_vm:vm1", "fail-vm1", 4).await;
    fail_n("claude_vm:vm2", "fail-vm2", 4).await;
    assert!(eng.node_quality("claude_vm:vm1").unwrap().error_rate > 0.5);
    assert!(eng.node_quality("claude_vm:vm2").unwrap().error_rate > 0.5);

    let t2 = eng
        .acquire(base_req(
            "s-err-t2",
            "pool_err_peer",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-err",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        t2.selected_node.node_key, "claude_vm:vm1",
        "must not escape to vm2 when vm2 also exceeds error_rate threshold"
    );
    assert!(t2.explain.sticky_escape.is_none());
    release_ok(&eng, &t2.lease_id);
    let drained_t2 = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        !drained_t2
            .sticky_reset_watermarks
            .iter()
            .any(|w| w.scope_key == r#"seat:["session","pool_err_peer","claude","s-err","k1"]"#),
        "s-err must have 0 reset_watermark increments when peer is also unhealthy: {:?}",
        drained_t2.sticky_reset_watermarks
    );

    for i in 0..32 {
        let mut r = base_req(
            &format!("reset-vm2-{i}"),
            "pool_err_peer",
            "claude-sonnet-4",
            ModelFamily::Claude,
            &format!("reset-vm2-s-{i}"),
            None,
        );
        r.api_key_scope.allowed_node_keys = vec![CompactString::from("claude_vm:vm2")];
        let l = eng.acquire(r).await.unwrap();
        release_ok(&eng, &l.lease_id);
    }
    fail_n("claude_vm:vm2", "border-vm2", 3).await;
    let border_err = eng.node_quality("claude_vm:vm2").unwrap().error_rate;
    assert!(
        (0.45..=0.5).contains(&border_err),
        "expected borderline error_rate ~0.488, got {border_err}"
    );
    let t2b = eng
        .acquire(base_req(
            "s-err-t2b",
            "pool_err_peer",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-err",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        t2b.selected_node.node_key, "claude_vm:vm1",
        "must not escape to borderline peer vm2 ({border_err})"
    );
    assert!(t2b.explain.sticky_escape.is_none());
    release_ok(&eng, &t2b.lease_id);
    let drained_t2b = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        !drained_t2b
            .sticky_reset_watermarks
            .iter()
            .any(|w| w.scope_key == r#"seat:["session","pool_err_peer","claude","s-err","k1"]"#),
        "s-err must have 0 reset_watermark increments when peer is borderline: {:?}",
        drained_t2b.sticky_reset_watermarks
    );

    for i in 0..8 {
        let mut r = base_req(
            &format!("ok-vm2-{i}"),
            "pool_err_peer",
            "claude-sonnet-4",
            ModelFamily::Claude,
            &format!("ok-vm2-s-{i}"),
            None,
        );
        r.api_key_scope.allowed_node_keys = vec![CompactString::from("claude_vm:vm2")];
        let l = eng.acquire(r).await.unwrap();
        release_ok(&eng, &l.lease_id);
    }
    fail_n("claude_vm:vm1", "fail-vm1-again", 2).await;
    assert!(eng.node_quality("claude_vm:vm1").unwrap().error_rate > 0.5);
    assert!(eng.node_quality("claude_vm:vm2").unwrap().error_rate < 0.2);

    let t3 = eng
        .acquire(base_req(
            "s-err-t3",
            "pool_err_peer",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-err",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t3.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        t3.explain.sticky_escape.as_ref().map(|e| e.reason),
        Some(StickyEscapeReason::ErrorRate)
    );
    release_ok(&eng, &t3.lease_id);
}
