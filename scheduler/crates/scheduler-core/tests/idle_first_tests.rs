//! Idle-first placement for unbound requests (new session, session-less, batch member).
//!
//! Production shape (11-28 07:23:06): session A sat on vm1 between two turns; a new
//! session arrived and took vm1 via machine-home, A's next turn was pushed to
//! another account and rewrote 420K tokens of cache — while the pool had idle nodes.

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

fn binding(
    scope: StickyScopeKind,
    identity: &str,
    node: &str,
    last_seen_ago_ms: u64,
) -> StickyBindingDto {
    let now = scheduler_core::now_ms();
    StickyBindingDto {
        scope_kind: scope,
        pool_id: CompactString::const_new("pool_1"),
        model_family: ModelFamily::Claude,
        identity_id: CompactString::from(identity),
        node_key: CompactString::from(format!("claude_vm:{node}")),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::from(node),
        machine_id: None,
        stood_in: false,
        bound_at_ms: now - last_seen_ago_ms,
        last_seen_ms: now - last_seen_ago_ms,
        expires_at_ms: now + 86_400_000,
        hits: 1,
        generation: 1,
    }
}

/// vm1 (tier 9) outranks vm2 (tier 7); each account holds one session slot.
fn engine(window_s: u64, bindings: Vec<StickyBindingDto>) -> SchedulerEngine {
    let eng = SchedulerEngine::new(EngineOptions::default());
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
                ],
                unbound_idle_first_window_seconds: window_s,
                ..Default::default()
            }],
            nodes: vec![
                node_cfg("claude_vm:vm1", "vm1", 9, 1),
                node_cfg("claude_vm:vm2", "vm2", 7, 1),
            ],
            ..Default::default()
        },
        active_sticky_bindings: bindings,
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

async fn run_turn(eng: &SchedulerEngine, r: AcquireRequest) -> AcquireResponse {
    let resp = eng.acquire(r).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: resp.lease_id.clone(),
    });
    release(eng, &resp.lease_id);
    resp
}

#[tokio::test]
async fn new_session_skips_node_held_between_turns_by_another_conversation() {
    // A is bound to vm1 and idle between turns (no in-flight).
    let eng = engine(
        3_600,
        vec![binding(StickyScopeKind::Session, "sess-A", "vm1", 5_000)],
    );

    let b = run_turn(&eng, req("b1", "sess-B", None)).await;
    assert_eq!(b.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(b.explain.affinity.why, Some(AffinityWhy::UnboundIdleFirst));

    // A's next turn still finds its account.
    let a = run_turn(&eng, req("a2", "sess-A", None)).await;
    assert_eq!(a.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(a.explain.affinity.why, Some(AffinityWhy::SessionHit));
}

#[tokio::test]
async fn machine_home_cannot_claim_an_occupied_node_while_idle_ones_exist() {
    let eng = engine(
        3_600,
        vec![
            binding(StickyScopeKind::Session, "sess-A", "vm1", 5_000),
            binding(StickyScopeKind::Machine, "dev-shared", "vm1", 5_000),
        ],
    );
    let b = run_turn(&eng, req("b1", "sess-B", Some("dev-shared"))).await;
    assert_eq!(b.selected_node.node_key, "claude_vm:vm2");
    // Same semantics as a full home (Scenario B): spill, home binding preserved.
    assert_eq!(
        b.explain.affinity.why,
        Some(AffinityWhy::MachineHomeCapacitySpill)
    );
    assert!(b.preserve_machine_home);

    let a = run_turn(&eng, req("a2", "sess-A", None)).await;
    assert_eq!(a.selected_node.node_key, "claude_vm:vm1");
}

#[tokio::test]
async fn machine_home_still_wins_among_idle_nodes() {
    // vm2 is the device's home and idle; vm1 outranks it. Home still orders idle nodes.
    let eng = engine(
        3_600,
        vec![binding(StickyScopeKind::Machine, "dev-1", "vm2", 5_000)],
    );
    let b = run_turn(&eng, req("b1", "sess-B", Some("dev-1"))).await;
    assert_eq!(b.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(b.explain.affinity.why, Some(AffinityWhy::MachineHomeHit));
}

#[tokio::test]
async fn batch_member_stick_cannot_claim_an_occupied_node() {
    // 11-30 04:01:44: a session-less batch member followed its member-key stick onto
    // the account a live conversation was using.
    let eng = engine(
        3_600,
        vec![
            binding(StickyScopeKind::Session, "sess-A", "vm1", 5_000),
            binding(StickyScopeKind::Session, "batch-member-key", "vm1", 5_000),
        ],
    );
    let mut member = req("m1", "batch-member-key", None);
    member.skip_session_gate = true;
    let m = run_turn(&eng, member).await;
    assert_eq!(m.selected_node.node_key, "claude_vm:vm2");

    let a = run_turn(&eng, req("a2", "sess-A", None)).await;
    assert_eq!(a.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(a.explain.affinity.why, Some(AffinityWhy::SessionHit));
}

#[tokio::test]
async fn in_flight_work_of_another_conversation_counts_as_occupied() {
    let eng = engine(3_600, vec![]);
    // A is mid-request on vm1 (not committed yet, so no binding exists).
    let a = eng.acquire(req("a1", "sess-A", None)).await.unwrap();
    assert_eq!(a.selected_node.node_key, "claude_vm:vm1");

    let b = run_turn(&eng, req("b1", "sess-B", None)).await;
    assert_eq!(b.selected_node.node_key, "claude_vm:vm2");
    release(&eng, &a.lease_id);
}

#[tokio::test]
async fn legacy_ranking_when_every_node_is_occupied() {
    let eng = engine(
        3_600,
        vec![
            binding(StickyScopeKind::Session, "sess-A", "vm1", 5_000),
            binding(StickyScopeKind::Session, "sess-C", "vm2", 5_000),
        ],
    );
    let b = run_turn(&eng, req("b1", "sess-B", None)).await;
    assert_eq!(b.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(b.explain.affinity.why, Some(AffinityWhy::TierRanked));
}

#[tokio::test]
async fn binding_older_than_window_does_not_occupy() {
    let eng = engine(
        60,
        vec![binding(StickyScopeKind::Session, "sess-A", "vm1", 120_000)],
    );
    let b = run_turn(&eng, req("b1", "sess-B", None)).await;
    assert_eq!(b.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(b.explain.affinity.why, Some(AffinityWhy::TierRanked));
}

#[tokio::test]
async fn window_zero_restores_legacy_placement() {
    let eng = engine(
        0,
        vec![binding(StickyScopeKind::Session, "sess-A", "vm1", 5_000)],
    );
    let b = run_turn(&eng, req("b1", "sess-B", None)).await;
    assert_eq!(b.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(b.explain.affinity.why, Some(AffinityWhy::TierRanked));
}

#[tokio::test]
async fn bound_session_is_not_affected() {
    // A bound conversation keeps its own node even though another binding sits there too.
    let eng = engine(
        3_600,
        vec![
            binding(StickyScopeKind::Session, "sess-A", "vm1", 5_000),
            binding(StickyScopeKind::Session, "sess-C", "vm1", 5_000),
        ],
    );
    let a = run_turn(&eng, req("a2", "sess-A", None)).await;
    assert_eq!(a.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(a.explain.affinity.why, Some(AffinityWhy::SessionHit));
}
