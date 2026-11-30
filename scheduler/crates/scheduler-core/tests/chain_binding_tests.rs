//! Per-conversation bindings: main thread and sub-agent chains keep separate
//! sticks, and a borrowed turn's stand-in node is remembered for the next turn.
//!
//! Production shape (11-29, pool keep_pin_on_model_gate=true): a conversation
//! pinned to a node that cannot serve the turn's model borrowed another account
//! every turn, re-ranked from scratch each time and hopped across 15 accounts in
//! an hour, rewriting the full prompt cache on every hop.

use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;

fn node_cfg(key: &str, id: &str, tier: u16, max_sess: u32) -> BackendNodeConfig {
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
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 4,
            max_sessions: max_sess,
            ..Default::default()
        },
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
    }
}

fn member_cfg(key: &str, id: &str, order: i32) -> PoolMemberConfig {
    PoolMemberConfig {
        node_key: CompactString::from(key),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::from(id),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: None,
        sub_weight_override: None,
        member_order: order,
    }
}

fn req(req_id: &str, sid: &str, mid: Option<&str>) -> AcquireRequest {
    AcquireRequest {
        request_id: CompactString::from(req_id),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep1"),
        min_config_version: 1,
        origin_pool_id: CompactString::const_new("pool_1"),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("k1"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::const_new("pool_1")),
            allowed_pool_ids: vec![CompactString::const_new("pool_1")],
            ..Default::default()
        },
        model: CompactString::const_new("claude-opus-4-6"),
        model_family: ModelFamily::Claude,
        protocol: CompactString::const_new("anthropic"),
        machine_id: mid.map(CompactString::from),
        session_id: CompactString::from(sid),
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
    }
}

/// vm1 is the home (tier 9); vm2 and vm3 are equal-tier alternatives, so
/// re-ranking alternates between them (least_inflight_swrr).
fn three_node_engine() -> SchedulerEngine {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut vm1 = node_cfg("claude_vm:vm1", "vm1", 9, 8);
    vm1.capacity.max_subagents_per_session = Some(1);
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                members: vec![
                    member_cfg("claude_vm:vm1", "vm1", 1),
                    member_cfg("claude_vm:vm2", "vm2", 2),
                    member_cfg("claude_vm:vm3", "vm3", 3),
                ],
                ..Default::default()
            }],
            nodes: vec![
                vm1,
                node_cfg("claude_vm:vm2", "vm2", 7, 8),
                node_cfg("claude_vm:vm3", "vm3", 7, 8),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
    });
    eng
}

fn release(eng: &SchedulerEngine, lease_id: &str) {
    eng.release(ReleaseRequest {
        lease_id: CompactString::from(lease_id),
        outcome: ReleaseOutcome::Ok,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
    });
}

fn commit(eng: &SchedulerEngine, lease_id: &str) {
    eng.commit(CommitRequest {
        lease_id: CompactString::from(lease_id),
    });
}

async fn run_turn(eng: &SchedulerEngine, r: AcquireRequest) -> AcquireResponse {
    let resp = eng.acquire(r).await.unwrap();
    commit(eng, &resp.lease_id);
    release(eng, &resp.lease_id);
    resp
}

fn gated_turn(req_id: &str, sid: &str) -> AcquireRequest {
    let mut r = req(req_id, sid, None);
    r.model = CompactString::const_new("claude-fable-5-2");
    // As the JS gate does: drop the gated node from the allowed set and report it.
    r.api_key_scope.allowed_node_keys = vec![
        CompactString::const_new("claude_vm:vm2"),
        CompactString::const_new("claude_vm:vm3"),
    ];
    r.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    r.keep_pin_on_model_gate = true;
    r
}

fn session_stick(eng: &SchedulerEngine, sid: &str) -> StickyBindingDto {
    let list = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::from(sid)),
        ..Default::default()
    });
    assert_eq!(list.total, 1, "exactly one stick for {sid}");
    list.bindings[0].clone()
}

#[tokio::test]
async fn borrowed_turns_return_to_their_stand_in_instead_of_hopping() {
    let eng = three_node_engine();
    let home = run_turn(&eng, req("t1", "sess-A", None)).await;
    assert_eq!(home.selected_node.node_key, "claude_vm:vm1");

    // Home cannot serve the model: the first gated turn borrows an alternative...
    let first = run_turn(&eng, gated_turn("t2", "sess-A")).await;
    let stand_in = first.selected_node.node_key.clone();
    assert_ne!(stand_in, "claude_vm:vm1");

    // ...and every later gated turn goes back to that same stand-in.
    for i in 3..=6 {
        let r = run_turn(&eng, gated_turn(&format!("t{i}"), "sess-A")).await;
        assert_eq!(r.selected_node.node_key, stand_in, "turn {i} hopped");
        assert_eq!(r.explain.affinity.why, Some(AffinityWhy::SessionStandInHit));
    }

    // The pin never moved; a turn the home can serve still goes home.
    let stick = session_stick(&eng, "sess-A");
    assert_eq!(stick.node_key, "claude_vm:vm1");
    assert_eq!(stick.generation, 1);
    let back = run_turn(&eng, req("t7", "sess-A", None)).await;
    assert_eq!(back.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(back.explain.affinity.why, Some(AffinityWhy::SessionHit));

    // And the next gated turn still returns to the stand-in.
    let again = run_turn(&eng, gated_turn("t8", "sess-A")).await;
    assert_eq!(again.selected_node.node_key, stand_in);
}

#[tokio::test]
async fn stand_in_that_became_unavailable_falls_back_to_ranking() {
    let eng = three_node_engine();
    run_turn(&eng, req("t1", "sess-A", None)).await;
    let first = run_turn(&eng, gated_turn("t2", "sess-A")).await;
    let stand_in = first.selected_node.node_key.clone();

    let mut gated = gated_turn("t3", "sess-A");
    gated
        .api_key_scope
        .allowed_node_keys
        .retain(|k| *k != stand_in);
    gated.model_gated_node_keys.push(stand_in.clone());
    let r = run_turn(&eng, gated).await;
    assert_ne!(r.selected_node.node_key, stand_in);
    assert_ne!(r.selected_node.node_key, "claude_vm:vm1");

    // The new borrow becomes the stand-in.
    let next = run_turn(&eng, gated_turn("t4", "sess-A")).await;
    assert_eq!(next.selected_node.node_key, r.selected_node.node_key);
}

#[tokio::test]
async fn main_thread_and_two_subagents_keep_separate_bindings() {
    // vm2api derives one session per sub-agent (agentSessionId(root, agent id)),
    // parent_session_id = root. Run all three chains concurrently.
    let eng = three_node_engine();
    let main1 = run_turn(&eng, req("m1", "root", None)).await;
    assert_eq!(main1.selected_node.node_key, "claude_vm:vm1");

    let main2 = eng.acquire(req("m2", "root", None)).await.unwrap();
    let mut s1 = req("s1", "root#agent-1", None);
    s1.parent_session_id = Some(CompactString::const_new("root"));
    let mut s2 = req("s2", "root#agent-2", None);
    s2.parent_session_id = Some(CompactString::const_new("root"));
    let sub1 = eng.acquire(s1.clone()).await.unwrap();
    let sub2 = eng.acquire(s2.clone()).await.unwrap();

    assert_eq!(main2.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(sub1.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(
        sub1.explain.affinity.why,
        Some(AffinityWhy::SubagentFollowParent)
    );
    // vm1 allows one sub-agent per session: agent-2 overflows.
    assert_ne!(sub2.selected_node.node_key, "claude_vm:vm1");
    let overflow = sub2.selected_node.node_key.clone();

    for l in [&main2.lease_id, &sub1.lease_id, &sub2.lease_id] {
        commit(&eng, l);
        release(&eng, l);
    }

    // Three sticks, none overwritten by another chain; the parent's never moved.
    let parent = session_stick(&eng, "root");
    assert_eq!(parent.node_key, "claude_vm:vm1");
    assert_eq!(parent.generation, 1);
    assert_eq!(
        session_stick(&eng, "root#agent-1").node_key,
        "claude_vm:vm1"
    );
    assert_eq!(session_stick(&eng, "root#agent-2").node_key, overflow);

    // Each chain's next turn goes back to its own node.
    s1.request_id = CompactString::const_new("s1b");
    s2.request_id = CompactString::const_new("s2b");
    assert_eq!(run_turn(&eng, s2).await.selected_node.node_key, overflow);
    assert_eq!(
        run_turn(&eng, s1).await.selected_node.node_key,
        "claude_vm:vm1"
    );
    let m3 = run_turn(&eng, req("m3", "root", None)).await;
    assert_eq!(m3.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(m3.explain.affinity.why, Some(AffinityWhy::SessionHit));
}

#[tokio::test]
async fn spilled_chain_returns_to_the_node_that_stood_in() {
    // Home busy (spill_immediately): the pin follows the spill with stood_in, and
    // the next turn returns to that node rather than re-ranking.
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                unbound_idle_first_window_seconds: 0,
                members: vec![
                    member_cfg("claude_vm:vm1", "vm1", 1),
                    member_cfg("claude_vm:vm2", "vm2", 2),
                    member_cfg("claude_vm:vm3", "vm3", 3),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg("claude_vm:vm1", "vm1", 9, 1),
                node_cfg("claude_vm:vm2", "vm2", 7, 4),
                node_cfg("claude_vm:vm3", "vm3", 7, 4),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
    });
    run_turn(&eng, req("a1", "sess-A", None)).await;
    let other = eng.acquire(req("o1", "sess-O", None)).await.unwrap();
    assert_eq!(other.selected_node.node_key, "claude_vm:vm1");

    let spilled = run_turn(&eng, req("a2", "sess-A", None)).await;
    assert_eq!(
        spilled.explain.affinity.why,
        Some(AffinityWhy::SessionSpillBusy)
    );
    let stand_in = spilled.selected_node.node_key.clone();
    release(&eng, &other.lease_id);

    let stick = session_stick(&eng, "sess-A");
    assert_eq!(stick.node_key, stand_in);
    assert!(stick.stood_in);
    for i in 3..=5 {
        let r = run_turn(&eng, req(&format!("a{i}"), "sess-A", None)).await;
        assert_eq!(r.selected_node.node_key, stand_in);
        assert_eq!(r.explain.affinity.why, Some(AffinityWhy::SessionHit));
    }
}
