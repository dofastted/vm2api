use super::fixtures::*;
use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

pub(crate) async fn sticky_ssot_generations_reset_spill_and_subagent_parent_node() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let pool = PoolConfig {
        id: CompactString::const_new("pool_ssot"),
        session_overflow_policy: SessionOverflowPolicy::SpillImmediately,
        members: vec![
            member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
            member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                    8,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:vm2",
                    NodeType::ClaudeVm,
                    "vm2",
                    Provider::Anthropic,
                    7,
                    4,
                    4,
                ),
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

    // Turn 1: fresh session -> vm1, gen 1
    let t1 = eng
        .acquire(base_req(
            "t1",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_ssot",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t1.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(t1.prior_node_key, None);
    assert_eq!(t1.prior_generation, 0);
    assert!(!t1.keep_session_pin);
    assert_eq!(t1.reset_generation, 0);
    assert_eq!(t1.sticky_generation, 1);
    eng.commit(CommitRequest {
        lease_id: t1.lease_id.clone(),
    });
    release_ok(&eng, &t1.lease_id);

    // Turn 2: same slot -> vm1, prior_gen=1, sticky_generation=1
    let t2 = eng
        .acquire(base_req(
            "t2",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_ssot",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(t2.prior_node_key.as_deref(), Some("claude_vm:vm1"));
    assert_eq!(t2.prior_generation, 1);
    assert!(!t2.keep_session_pin);
    assert_eq!(t2.reset_generation, 0);
    assert_eq!(t2.sticky_generation, 1);
    eng.commit(CommitRequest {
        lease_id: t2.lease_id.clone(),
    });
    release_ok(&eng, &t2.lease_id);

    // Temporary borrow/spill via model gate (keep_session_pin = true): must NOT move vm1 pin!
    let mut spill_req = base_req(
        "t_spill",
        "pool_ssot",
        "claude-opus-4",
        ModelFamily::Claude,
        "s_ssot",
        None,
    );
    spill_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    spill_req.keep_pin_on_model_gate = true;
    spill_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t_spill = eng.acquire(spill_req).await.unwrap();
    assert_eq!(t_spill.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(t_spill.prior_node_key.as_deref(), Some("claude_vm:vm1"));
    assert_eq!(t_spill.prior_generation, 1);
    assert!(t_spill.keep_session_pin);
    assert_eq!(t_spill.sticky_generation, 2);
    eng.commit(CommitRequest {
        lease_id: t_spill.lease_id.clone(),
    });
    release_ok(&eng, &t_spill.lease_id);

    // Returning to vm1 restores exact prior gen=1
    let t_back = eng
        .acquire(base_req(
            "t_back",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_ssot",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t_back.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(t_back.prior_node_key.as_deref(), Some("claude_vm:vm1"));
    assert_eq!(t_back.prior_generation, 1);
    assert_eq!(t_back.sticky_generation, 1);
    release_ok(&eng, &t_back.lease_id);

    // Switch A -> B -> A monotonically advances generation (1 -> 2 -> 3)
    let mut r_b = base_req(
        "r_b",
        "pool_ssot",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_ssot",
        None,
    );
    r_b.exclude_nodes = vec![CompactString::const_new("claude_vm:vm1")];
    let a_b = eng.acquire(r_b).await.unwrap();
    assert_eq!(a_b.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(a_b.prior_node_key.as_deref(), Some("claude_vm:vm1"));
    assert_eq!(a_b.prior_generation, 1);
    assert_eq!(a_b.sticky_generation, 2);
    eng.commit(CommitRequest {
        lease_id: a_b.lease_id.clone(),
    });
    release_ok(&eng, &a_b.lease_id);

    let mut r_a2 = base_req(
        "r_a2",
        "pool_ssot",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_ssot",
        None,
    );
    r_a2.exclude_nodes = vec![CompactString::const_new("claude_vm:vm2")];
    let a_2 = eng.acquire(r_a2).await.unwrap();
    assert_eq!(a_2.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(a_2.prior_node_key.as_deref(), Some("claude_vm:vm2"));
    assert_eq!(a_2.prior_generation, 2);
    assert_eq!(a_2.sticky_generation, 3);
    eng.commit(CommitRequest {
        lease_id: a_2.lease_id.clone(),
    });
    release_ok(&eng, &a_2.lease_id);

    // Subagent cross-slot reports parent_node_key == vm1
    let mut sub_req = base_req(
        "r_sub",
        "pool_ssot",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_sub",
        None,
    );
    sub_req.parent_session_id = Some(CompactString::const_new("s_ssot"));
    sub_req.exclude_nodes = vec![CompactString::const_new("claude_vm:vm1")];
    let sub = eng.acquire(sub_req).await.unwrap();
    assert_eq!(sub.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(sub.parent_node_key.as_deref(), Some("claude_vm:vm1"));
    release_ok(&eng, &sub.lease_id);

    // Explicit delete_sticky(record_reset: true) -> deleted == 1, wm == 3; nonexistent -> deleted == 0
    let del_missing = eng.delete_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("no_such_session")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(del_missing.deleted, 0);
    assert!(del_missing.reset_watermarks.is_empty());

    let del_hit = eng.delete_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_ssot")),
        ..Default::default()
    });
    assert_eq!(del_hit.deleted, 1);
    assert_eq!(del_hit.reset_watermarks.len(), 1);
    assert_eq!(
        del_hit.reset_watermarks[0].scope_key,
        r#"seat:["session","pool_ssot","claude","s_ssot","k1"]"#
    );
    assert_eq!(del_hit.reset_watermarks[0].reset_generation, 3);

    // Pre-commit re-acquire after reset sees reset_generation=3, sticky_generation=4 even if dropped without commit
    let pre = eng
        .acquire(base_req(
            "r_pre",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_ssot",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(pre.prior_node_key, None);
    assert_eq!(pre.prior_generation, 0);
    assert_eq!(pre.reset_generation, 3);
    assert_eq!(pre.sticky_generation, 4);
    release_ok(&eng, &pre.lease_id);

    // Retry commits gen=4, consuming watermark monotonically for subsequent turn
    let post = eng
        .acquire(base_req(
            "r_post",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_ssot",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(post.reset_generation, 3);
    assert_eq!(post.sticky_generation, 4);
    eng.commit(CommitRequest {
        lease_id: post.lease_id.clone(),
    });
    release_ok(&eng, &post.lease_id);

    let settled = eng
        .acquire(base_req(
            "r_settled",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_ssot",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(settled.prior_node_key.as_deref(), Some("claude_vm:vm1"));
    assert_eq!(settled.prior_generation, 4);
    assert_eq!(settled.reset_generation, 0);
    assert_eq!(settled.sticky_generation, 4);
    release_ok(&eng, &settled.lease_id);

    // delete_sticky(record_reset: false) removes binding without emitting reset watermark
    let nr1 = eng
        .acquire(base_req(
            "nr1",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_no_wm",
            None,
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: nr1.lease_id.clone(),
    });
    release_ok(&eng, &nr1.lease_id);
    let del_quiet = eng.delete_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_no_wm")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(del_quiet.deleted, 1);
    assert!(del_quiet.reset_watermarks.is_empty());
    let nr2 = eng
        .acquire(base_req(
            "nr2",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_no_wm",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(nr2.reset_generation, 0);
    assert_eq!(nr2.sticky_generation, nr1.sticky_generation + 1);
    eng.commit(CommitRequest {
        lease_id: nr2.lease_id.clone(),
    });
    release_ok(&eng, &nr2.lease_id);
    let published = eng.query_sticky(&StickyQuery {
        session_id: Some("s_no_wm".into()),
        ..Default::default()
    });
    assert_eq!(published.bindings[0].generation, nr2.sticky_generation);
}

pub(crate) async fn unbound_idle_first_prefers_idle_active_skips_occupied_machine_home_and_respects_fill_or_zero_window()
 {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut standby_vm3 = member_cfg("claude_vm:vm3", NodeType::ClaudeVm, "vm3", 2);
    standby_vm3.member_role = MemberRole::Standby;
    let base_pool = PoolConfig {
        id: CompactString::const_new("pool_idle"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        unbound_idle_first_window_seconds: 3_600,
        machine_sticky_enabled: true,
        members: vec![
            member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0),
            member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 1),
            standby_vm3,
            member_cfg("claude_vm:vm4", NodeType::ClaudeVm, "vm4", 3),
        ],
        ..Default::default()
    };
    let nodes = vec![
        node_cfg(
            "claude_vm:vm1",
            NodeType::ClaudeVm,
            "vm1",
            Provider::Anthropic,
            9,
            4,
            4,
        ),
        node_cfg(
            "claude_vm:vm2",
            NodeType::ClaudeVm,
            "vm2",
            Provider::Anthropic,
            9,
            4,
            4,
        ),
        node_cfg(
            "claude_vm:vm3",
            NodeType::ClaudeVm,
            "vm3",
            Provider::Anthropic,
            9,
            4,
            4,
        ),
        node_cfg(
            "claude_vm:vm4",
            NodeType::ClaudeVm,
            "vm4",
            Provider::Anthropic,
            7,
            4,
            4,
        ),
    ];
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![base_pool.clone()],
            nodes: nodes.clone(),
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Seed conversation s_occ on vm1 with machine_id = mach_1, then release so in_flight == 0
    let occ = eng
        .acquire(base_req(
            "occ_1",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_occ",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(occ.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: occ.lease_id.clone(),
    });
    release_ok(&eng, &occ.lease_id);

    // 1a. Pure unbound session (no machine_id) skips occupied Tier-9 vm1, avoids Standby vm3
    //     and lower-tier vm4, and lands on same-tier idle Active vm2 with UnboundIdleFirst.
    let u_pure = eng
        .acquire(base_req(
            "u_pure",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_unbound_pure",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(u_pure.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        u_pure.explain.affinity.why,
        Some(AffinityWhy::UnboundIdleFirst)
    );
    release_ok(&eng, &u_pure.lease_id);

    // 1b. Under CacheFirst, a new session from the SAME machine mach_1 reuses its warm intra-tier
    //     home vm1 (`MachineHomeHit`) when vm1 has free capacity, while a foreign machine mach_2
    //     avoids occupied vm1 and lands on same-tier idle vm2 (`UnboundIdleFirst`).
    let u1_same_machine = eng
        .acquire(base_req(
            "u_1_same",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_same_m1",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(u1_same_machine.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(
        u1_same_machine.explain.affinity.why,
        Some(AffinityWhy::MachineHomeHit)
    );
    release_ok(&eng, &u1_same_machine.lease_id);

    let u1 = eng
        .acquire(base_req(
            "u_1",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_new1",
            Some("mach_2"),
        ))
        .await
        .unwrap();
    assert_eq!(u1.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(u1.explain.affinity.why, Some(AffinityWhy::UnboundIdleFirst));
    eng.commit(CommitRequest {
        lease_id: u1.lease_id.clone(),
    });
    release_ok(&eng, &u1.lease_id);

    // Machine stick for mach_1 MUST remain on vm1
    let m_sticks = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("mach_1")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(m_sticks.bindings.len(), 1);
    assert_eq!(m_sticks.bindings[0].node_key, "claude_vm:vm1");

    // 2. When ALL Tier-9 Active nodes (vm1, vm2) are occupied by recent sessions,
    //    neither Standby vm3 NOR idle Tier-7 vm4 is promoted ahead of Active Tier 9!
    let u2 = eng
        .acquire(base_req(
            "u_2",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_new2",
            None,
        ))
        .await
        .unwrap();
    assert!(
        u2.selected_node.node_key == "claude_vm:vm1"
            || u2.selected_node.node_key == "claude_vm:vm2",
        "Tier-7 idle vm4 and Standby vm3 must NEVER invert Active Tier-9 (got {})",
        u2.selected_node.node_key
    );
    release_ok(&eng, &u2.lease_id);

    // Free vm2's stick so vm2 is idle again while vm1 stays occupied by s_occ
    eng.delete_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_new1")),
        record_reset: Some(false),
        ..Default::default()
    });

    // 3. IntraTierStrategy::Fill bypasses idle_first & L2 machine_sticky -> packs vm1 via TierRanked
    let mut fill_pool = base_pool.clone();
    fill_pool.intra_tier_strategy = IntraTierStrategy::Fill;
    eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: ConfigSnapshot {
            config_version: 2,
            pools: vec![fill_pool],
            nodes: nodes.clone(),
            ..Default::default()
        },
    });
    let u_fill = eng
        .acquire(base_req(
            "u_fill",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_fill",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(u_fill.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(u_fill.explain.affinity.why, Some(AffinityWhy::TierRanked));
    release_ok(&eng, &u_fill.lease_id);

    // 4. unbound_idle_first_window_seconds = 0 under CacheFirst disables idle_first -> hits machine_home vm1
    let mut zero_win_pool = base_pool;
    zero_win_pool.unbound_idle_first_window_seconds = 0;
    eng.sync_config(ConfigSyncRequest {
        config_version: 3,
        config_snapshot: ConfigSnapshot {
            config_version: 3,
            pools: vec![zero_win_pool],
            nodes,
            ..Default::default()
        },
    });
    let u_zero = eng
        .acquire(base_req(
            "u_zero",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_zero",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(u_zero.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(
        u_zero.explain.affinity.why,
        Some(AffinityWhy::MachineHomeHit)
    );
    release_ok(&eng, &u_zero.lease_id);
}

pub(crate) async fn stand_in_node_counts_as_occupied_for_unbound_idle_first_while_exempting_own_parent_and_expired()
 {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut vm1_home = node_cfg(
        "claude_vm:vm1",
        NodeType::ClaudeVm,
        "vm1",
        Provider::Anthropic,
        9,
        2,
        1,
    );
    vm1_home.supported_models = vec![CompactString::const_new("claude-sonnet-4")];
    let mut vm2_standin = node_cfg(
        "claude_vm:vm2",
        NodeType::ClaudeVm,
        "vm2",
        Provider::Anthropic,
        8,
        2,
        1,
    );
    vm2_standin.sub_weight = 100;
    let nodes = vec![
        vm1_home,
        // Stand-in vm2 (tier 8, sub_weight 100) and idle peer vm3 (same tier 8, sub_weight 10):
        // UnboundIdleFirst still picks idle vm3 over higher-weight occupied vm2, while own subagent
        // and post-TTL requests deterministically prefer higher-weight vm2 via TierRanked.
        vm2_standin,
        node_cfg(
            "claude_vm:vm3",
            NodeType::ClaudeVm,
            "vm3",
            Provider::Anthropic,
            8,
            2,
            1,
        ),
    ];
    let pool = PoolConfig {
        id: CompactString::const_new("pool_standin_idle"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        unbound_idle_first_window_seconds: 3_600,
        members: vec![
            member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0),
            member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 1),
            member_cfg("claude_vm:vm3", NodeType::ClaudeVm, "vm3", 2),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool.clone()],
            nodes: nodes.clone(),
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // 1. Seed conversation s_cached on sonnet-only home vm1, then borrow tier-8 vm2 on gated opus
    let t_home = eng
        .acquire(base_req(
            "si_home",
            "pool_standin_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_cached",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t_home.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: t_home.lease_id.clone(),
    });
    release_ok(&eng, &t_home.lease_id);

    let mut t_borrow_req = base_req(
        "si_borrow",
        "pool_standin_idle",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_cached",
        None,
    );
    t_borrow_req.keep_pin_on_model_gate = true;
    t_borrow_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t_borrow = eng.acquire(t_borrow_req).await.unwrap();
    assert_eq!(t_borrow.selected_node.node_key, "claude_vm:vm2");
    assert!(t_borrow.keep_session_pin);
    eng.commit(CommitRequest {
        lease_id: t_borrow.lease_id.clone(),
    });
    release_ok(&eng, &t_borrow.lease_id);

    // 2. Unbound opus conversation arrives while vm1 is model-gated and vm2 is s_cached's recent stand-in:
    //    MUST skip vm2 (tier 8) and take idle vm3 (tier 7) so s_cached keeps its stand-in cache!
    let u_stranger = eng
        .acquire(base_req(
            "si_stranger",
            "pool_standin_idle",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s_stranger",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(u_stranger.selected_node.node_key, "claude_vm:vm3");
    assert_eq!(
        u_stranger.explain.affinity.why,
        Some(AffinityWhy::UnboundIdleFirst)
    );
    eng.commit(CommitRequest {
        lease_id: u_stranger.lease_id.clone(),
    });
    release_ok(&eng, &u_stranger.lease_id);

    // s_cached's next gated opus turn still hits vm2 via SessionStandInHit without displacement
    let mut t_hit_req = base_req(
        "si_hit_again",
        "pool_standin_idle",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_cached",
        None,
    );
    t_hit_req.keep_pin_on_model_gate = true;
    t_hit_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t_hit = eng.acquire(t_hit_req).await.unwrap();
    assert_eq!(t_hit.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        t_hit.explain.affinity.why,
        Some(AffinityWhy::SessionStandInHit)
    );
    release_ok(&eng, &t_hit.lease_id);

    // 3. Free vm3 so vm3 is idle again; s_cached's own subagent (parent_session_id = s_cached)
    //    is exempted from treating s_cached's stand_in_node as foreign occupancy -> lands on tier-8 vm2.
    eng.delete_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_stranger")),
        record_reset: Some(false),
        ..Default::default()
    });
    let mut child_req = base_req(
        "si_child",
        "pool_standin_idle",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_cached_child",
        None,
    );
    child_req.parent_session_id = Some(CompactString::const_new("s_cached"));
    let child_res = eng.acquire(child_req).await.unwrap();
    assert_eq!(child_res.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        child_res.explain.affinity.why,
        Some(AffinityWhy::TierRanked)
    );
    release_ok(&eng, &child_res.lease_id);

    // 4. Expired sticky TTL no longer holds stand_in_node occupied
    let mut short_ttl_pool = pool;
    short_ttl_pool.session_ttl_seconds = 0;
    eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: ConfigSnapshot {
            config_version: 2,
            pools: vec![short_ttl_pool],
            nodes,
            ..Default::default()
        },
    });
    let mut refresh_borrow_req = base_req(
        "si_refresh_ttl0",
        "pool_standin_idle",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_cached",
        None,
    );
    refresh_borrow_req.keep_pin_on_model_gate = true;
    refresh_borrow_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let refresh_borrow = eng.acquire(refresh_borrow_req).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: refresh_borrow.lease_id.clone(),
    });
    release_ok(&eng, &refresh_borrow.lease_id);
    tokio::time::sleep(Duration::from_millis(5)).await;

    let u_after_ttl = eng
        .acquire(base_req(
            "si_after_ttl",
            "pool_standin_idle",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s_after_ttl",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(u_after_ttl.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        u_after_ttl.explain.affinity.why,
        Some(AffinityWhy::TierRanked)
    );
    release_ok(&eng, &u_after_ttl.lease_id);
}

pub(crate) async fn sticky_session_disconnects_when_node_becomes_unschedulable_disabled_or_fallback_dies()
 {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let primary_pool = PoolConfig {
        id: CompactString::const_new("pool_primary"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        session_sticky_enabled: true,
        machine_sticky_enabled: true,
        fallback_pool_id: Some(CompactString::const_new("pool_fallback")),
        members: vec![
            member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0),
            member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 1),
        ],
        ..Default::default()
    };
    let fallback_pool = PoolConfig {
        id: CompactString::const_new("pool_fallback"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        session_sticky_enabled: true,
        machine_sticky_enabled: true,
        members: vec![member_cfg("claude_vm:fb1", NodeType::ClaudeVm, "fb1", 0)],
        ..Default::default()
    };
    let base_nodes = vec![
        node_cfg(
            "claude_vm:vm1",
            NodeType::ClaudeVm,
            "vm1",
            Provider::Anthropic,
            9,
            2,
            4,
        ),
        node_cfg(
            "claude_vm:vm2",
            NodeType::ClaudeVm,
            "vm2",
            Provider::Anthropic,
            8,
            2,
            4,
        ),
        node_cfg(
            "claude_vm:fb1",
            NodeType::ClaudeVm,
            "fb1",
            Provider::Anthropic,
            7,
            2,
            4,
        ),
    ];

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![primary_pool.clone(), fallback_pool.clone()],
            nodes: base_nodes.clone(),
            ..Default::default()
        },
        active_sticky_bindings: vec![StickyBindingDto {
            stand_in_node: None,
            is_primary: true,
            raw_session_id: None,
            root_session_id: None,
            idle_since_ms: None,
            held_until_ms: None,
            api_key_id: Default::default(),
            scope_kind: StickyScopeKind::Session,
            pool_id: CompactString::const_new("pool_primary"),
            model_family: ModelFamily::Claude,
            identity_id: CompactString::const_new("s_hydrated_dead"),
            node_key: CompactString::const_new("claude_vm:vm2"),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm2"),
            machine_id: None,
            stood_in: false,
            bound_at_ms: scheduler_core::now_ms(),
            last_seen_ms: scheduler_core::now_ms(),
            expires_at_ms: scheduler_core::now_ms() + 60_000,
            hits: 1,
            generation: 1,
        }],
        active_penalties: vec![],
        initial_telemetry: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(false),
            unschedulable_reason: Some(Some(CompactString::const_new("bootstrap_unschedulable"))),
            ..Default::default()
        }],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // 0. Bootstrap immediately evicts hydrated sticky pointing to an already-unschedulable node.
    assert_eq!(
        eng.query_sticky(&StickyQuery {
            session_id: Some(CompactString::const_new("s_hydrated_dead")),
            record_reset: Some(false),
            ..Default::default()
        })
        .total,
        0,
        "hydrated sticky targeting unschedulable node must be evicted on bootstrap"
    );

    // Restore vm2 to schedulable for Scenarios A-D.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(true),
            unschedulable_reason: Some(None),
            ..Default::default()
        }],
    });

    // 1. Bind session s1 + machine m1 to tier-9 vm1.
    let mut r1 = base_req(
        "r1",
        "pool_primary",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s1",
        Some("m1"),
    );
    r1.session_affinity_first = false;
    r1.api_key_scope.allowed_pool_ids = vec![
        CompactString::const_new("pool_primary"),
        CompactString::const_new("pool_fallback"),
    ];
    let l1 = eng.acquire(r1).await.unwrap();
    assert_eq!(l1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: l1.lease_id.clone(),
    });
    release_ok(&eng, &l1.lease_id);

    // 2. Telemetry marks vm1 unschedulable -> sticky session & machine home disconnect immediately.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            schedulable: Some(false),
            unschedulable_reason: Some(Some(CompactString::const_new("manual_off"))),
            ..Default::default()
        }],
    });
    assert_eq!(
        eng.query_sticky(&StickyQuery {
            node_key: Some(CompactString::const_new("claude_vm:vm1")),
            record_reset: Some(false),
            ..Default::default()
        })
        .total,
        0,
        "telemetry schedulable=false must evict all session & machine sticks on vm1"
    );

    // Next turn (even with session_affinity_first=false!) must re-pin to vm2, not keep dead vm1.
    let mut r2 = base_req(
        "r2",
        "pool_primary",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s1",
        Some("m1"),
    );
    r2.session_affinity_first = false;
    let l2 = eng.acquire(r2).await.unwrap();
    assert_eq!(l2.selected_node.node_key, "claude_vm:vm2");
    assert!(!l2.keep_session_pin);
    eng.commit(CommitRequest {
        lease_id: l2.lease_id.clone(),
    });
    release_ok(&eng, &l2.lease_id);

    // Even if vm1 recovers later, s1 is now cleanly bound to vm2.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            schedulable: Some(true),
            unschedulable_reason: Some(None),
            ..Default::default()
        }],
    });
    let sticks_s1 = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s1")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(sticks_s1.bindings.len(), 1);
    assert_eq!(sticks_s1.bindings[0].node_key, "claude_vm:vm2");

    // 3. sync_config disables vm2 -> sticky binding on vm2 is evicted immediately.
    let mut nodes_v2 = base_nodes.clone();
    nodes_v2[1].enabled = false;
    eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: ConfigSnapshot {
            config_version: 2,
            pools: vec![primary_pool.clone(), fallback_pool.clone()],
            nodes: nodes_v2,
            ..Default::default()
        },
    });
    assert_eq!(
        eng.query_sticky(&StickyQuery {
            node_key: Some(CompactString::const_new("claude_vm:vm2")),
            record_reset: Some(false),
            ..Default::default()
        })
        .total,
        0,
        "sync_config node.enabled=false must evict sticky bindings on vm2"
    );

    // Re-enable vm2 for stand-in & fallback tests.
    eng.sync_config(ConfigSyncRequest {
        config_version: 3,
        config_snapshot: ConfigSnapshot {
            config_version: 3,
            pools: vec![primary_pool.clone(), fallback_pool.clone()],
            nodes: base_nodes.clone(),
            ..Default::default()
        },
    });

    // 4. Stand-in node going unschedulable clears stand_in_node WITHOUT disconnecting healthy home pin.
    let l_si1 = eng
        .acquire(base_req(
            "si1",
            "pool_primary",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_si",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(l_si1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: l_si1.lease_id.clone(),
    });
    release_ok(&eng, &l_si1.lease_id);

    let mut r_si2 = base_req(
        "si2",
        "pool_primary",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_si",
        None,
    );
    r_si2.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    r_si2.keep_pin_on_model_gate = true;
    r_si2.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let l_si2 = eng.acquire(r_si2).await.unwrap();
    assert_eq!(l_si2.selected_node.node_key, "claude_vm:vm2");
    eng.commit(CommitRequest {
        lease_id: l_si2.lease_id.clone(),
    });
    release_ok(&eng, &l_si2.lease_id);

    // Mark stand-in vm2 unschedulable: s_si home pin on vm1 MUST remain intact while stand_in is cleared.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(false),
            unschedulable_reason: Some(Some(CompactString::const_new("standin_off"))),
            ..Default::default()
        }],
    });
    let si_sticks = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s_si")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(si_sticks.bindings.len(), 1);
    assert_eq!(si_sticks.bindings[0].node_key, "claude_vm:vm1");
    // Re-enabling vm2 proves stand_in_node was cleared (model-gated pick uses TierRanked, not SessionStandInHit).
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(true),
            unschedulable_reason: Some(None),
            ..Default::default()
        }],
    });
    let mut r_si3 = base_req(
        "si3",
        "pool_primary",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_si",
        None,
    );
    r_si3.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    r_si3.keep_pin_on_model_gate = true;
    r_si3.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let l_si3 = eng.acquire(r_si3).await.unwrap();
    assert_eq!(l_si3.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(l_si3.explain.affinity.why, Some(AffinityWhy::TierRanked));
    release_ok(&eng, &l_si3.lease_id);
    // Mark vm2 unschedulable again for fallback scenario below.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(false),
            ..Default::default()
        }],
    });

    // 5. Fallback pool sticky disconnects and returns to healthy start_pool when fallback node goes unschedulable.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            schedulable: Some(false),
            ..Default::default()
        }],
    });
    let mut r_fb1 = base_req(
        "fb1",
        "pool_primary",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_fb",
        None,
    );
    r_fb1.api_key_scope.allowed_pool_ids = vec![
        CompactString::const_new("pool_primary"),
        CompactString::const_new("pool_fallback"),
    ];
    let l_fb1 = eng.acquire(r_fb1).await.unwrap();
    assert_eq!(l_fb1.resolved_pool_id, "pool_fallback");
    assert_eq!(l_fb1.selected_node.node_key, "claude_vm:fb1");
    eng.commit(CommitRequest {
        lease_id: l_fb1.lease_id.clone(),
    });
    release_ok(&eng, &l_fb1.lease_id);

    // Primary vm1 recovers; fallback fb1 becomes unschedulable -> s_fb must return to pool_primary (vm1).
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm1"),
                schedulable: Some(true),
                unschedulable_reason: Some(None),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:fb1"),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("fb_off"))),
                ..Default::default()
            },
        ],
    });
    let mut r_fb2 = base_req(
        "fb2",
        "pool_primary",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_fb",
        None,
    );
    r_fb2.api_key_scope.allowed_pool_ids = vec![
        CompactString::const_new("pool_primary"),
        CompactString::const_new("pool_fallback"),
    ];
    let l_fb2 = eng.acquire(r_fb2).await.unwrap();
    assert_eq!(l_fb2.resolved_pool_id, "pool_primary");
    assert_eq!(l_fb2.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &l_fb2.lease_id);
}

pub(crate) async fn legacy_session_id_dual_read_migrates_sticky_to_v2_and_derived_skip_gate_keeps_cache_first_l1()
 {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let pool = PoolConfig {
        id: CompactString::const_new("pool_gem"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        session_sticky_enabled: true,
        unbound_idle_first_window_seconds: 60,
        members: vec![
            member_cfg("gemini_env:g1", NodeType::GeminiEnv, "g1", 1),
            member_cfg("gemini_env:g2", NodeType::GeminiEnv, "g2", 2),
        ],
        ..Default::default()
    };
    let nodes = vec![
        node_cfg(
            "gemini_env:g1",
            NodeType::GeminiEnv,
            "g1",
            Provider::Google,
            8,
            4,
            8,
        ),
        node_cfg(
            "gemini_env:g2",
            NodeType::GeminiEnv,
            "g2",
            Provider::Google,
            8,
            4,
            8,
        ),
    ];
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

    // 1. Seed a v1 sticky binding on g2 (order 2, whereas g1 is order 1).
    let mut r_v1 = base_req(
        "req-v1",
        "pool_gem",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-v1-legacy",
        None,
    );
    r_v1.protocol = CompactString::const_new("gemini");
    r_v1.exclude_nodes = vec![CompactString::const_new("gemini_env:g1")];
    r_v1.session_id_source = Some(CompactString::const_new("derived_multi_turn"));
    let l_v1 = eng.acquire(r_v1).await.unwrap();
    assert_eq!(l_v1.selected_node.node_key, "gemini_env:g2");
    eng.commit(CommitRequest {
        lease_id: l_v1.lease_id.clone(),
    });
    release_ok(&eng, &l_v1.lease_id);

    // 2. Upgraded v2 request passes `legacy_session_id = Some("sess-v1-legacy")` without pin:
    //    must read-fallback onto g2 (not cold-start on g1) and migrate sticky to `sess-v2-new`.
    let mut r_v2 = base_req(
        "req-v2",
        "pool_gem",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-v2-new",
        None,
    );
    r_v2.protocol = CompactString::const_new("gemini");
    r_v2.legacy_session_id = Some(CompactString::const_new("sess-v1-legacy"));
    r_v2.session_id_source = Some(CompactString::const_new("derived_multi_turn"));
    r_v2.skip_session_gate = true;
    let l_v2 = eng.acquire(r_v2).await.unwrap();
    assert_eq!(
        l_v2.selected_node.node_key, "gemini_env:g2",
        "v2 request must inherit existing v1 sticky node via legacy_session_id fallback"
    );
    assert_eq!(
        l_v2.prior_node_key.as_deref(),
        Some("gemini_env:g2"),
        "v1->v2 migration must preserve prior_node_key"
    );
    assert!(!l_v2.stood_in);
    assert!(l_v2.sticky_generation >= l_v1.sticky_generation);
    eng.commit(CommitRequest {
        lease_id: l_v2.lease_id.clone(),
    });
    release_ok(&eng, &l_v2.lease_id);

    let v2_sticks = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("sess-v2-new")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(v2_sticks.bindings.len(), 1);
    assert_eq!(v2_sticks.bindings[0].node_key, "gemini_env:g2");

    // 3. Occupy g2 with a foreign session within `unbound_idle_first_window_seconds` while g1 stays idle.
    let mut r_foreign = base_req(
        "req-foreign",
        "pool_gem",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-foreign-other",
        None,
    );
    r_foreign.protocol = CompactString::const_new("gemini");
    r_foreign.exclude_nodes = vec![CompactString::const_new("gemini_env:g1")];
    let l_foreign = eng.acquire(r_foreign).await.unwrap();
    assert_eq!(l_foreign.selected_node.node_key, "gemini_env:g2");
    eng.commit(CommitRequest {
        lease_id: l_foreign.lease_id.clone(),
    });

    // 4. Two concurrent `derived_multi_turn` requests for `sess-v2-new` with `skip_session_gate = true`
    //    must BOTH hit Stage 1 L1 sticky on g2 (NOT UnboundSkipOccupied to idle g1) AND run concurrently
    //    without blocking on SessionGate FIFO.
    let mut r_conc_a = base_req(
        "req-conc-a",
        "pool_gem",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-v2-new",
        None,
    );
    r_conc_a.protocol = CompactString::const_new("gemini");
    r_conc_a.session_id_source = Some(CompactString::const_new("derived_multi_turn"));
    r_conc_a.skip_session_gate = true;
    let l_conc_a = eng.acquire(r_conc_a).await.unwrap();
    assert_eq!(
        l_conc_a.selected_node.node_key, "gemini_env:g2",
        "derived skip_session_gate must preserve Stage 1 L1 sticky under CacheFirst occupancy"
    );

    let mut r_conc_b = base_req(
        "req-conc-b",
        "pool_gem",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-v2-new",
        None,
    );
    r_conc_b.protocol = CompactString::const_new("gemini");
    r_conc_b.session_id_source = Some(CompactString::const_new("derived_multi_turn"));
    r_conc_b.skip_session_gate = true;
    let l_conc_b = tokio::time::timeout(Duration::from_millis(500), eng.acquire(r_conc_b))
        .await
        .expect("derived skip_session_gate must not block behind FIFO SessionGate")
        .unwrap();
    assert_eq!(l_conc_b.selected_node.node_key, "gemini_env:g2");

    release_ok(&eng, &l_conc_b.lease_id);
    release_ok(&eng, &l_conc_a.lease_id);
    release_ok(&eng, &l_foreign.lease_id);
}

pub(crate) async fn idle_first_exempts_same_machine_id_under_skip_session_gate_and_without_machine_sticky()
 {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut vm1 = node_cfg(
        "claude_vm:vm1",
        NodeType::ClaudeVm,
        "vm1",
        Provider::Anthropic,
        9,
        4,
        4,
    );
    vm1.sub_weight = 100;
    let mut vm2 = node_cfg(
        "claude_vm:vm2",
        NodeType::ClaudeVm,
        "vm2",
        Provider::Anthropic,
        9,
        4,
        4,
    );
    vm2.sub_weight = 10;
    let pool = PoolConfig {
        id: CompactString::const_new("pool_same_machine_idle"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        unbound_idle_first_window_seconds: 3_600,
        machine_sticky_enabled: false,
        members: vec![
            member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0),
            member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 1),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![vm1, vm2],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    let s1 = eng
        .acquire(base_req(
            "req_s1",
            "pool_same_machine_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(s1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: s1.lease_id.clone(),
    });
    release_ok(&eng, &s1.lease_id);

    let s2_same = eng
        .acquire(base_req(
            "req_s2_same",
            "pool_same_machine_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s2",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(s2_same.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(s2_same.explain.affinity.why, Some(AffinityWhy::TierRanked));
    eng.commit(CommitRequest {
        lease_id: s2_same.lease_id.clone(),
    });
    release_ok(&eng, &s2_same.lease_id);

    let s1_active = eng
        .acquire(base_req(
            "req_s1_active",
            "pool_same_machine_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(s1_active.selected_node.node_key, "claude_vm:vm1");

    let mut s2_skip_gate = base_req(
        "req_s2_skip_gate",
        "pool_same_machine_idle",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s2",
        Some("mach_1"),
    );
    s2_skip_gate.skip_session_gate = true;
    let s2_hit = eng.acquire(s2_skip_gate).await.unwrap();
    assert_eq!(s2_hit.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(s2_hit.explain.affinity.why, Some(AffinityWhy::SessionHit));
    release_ok(&eng, &s2_hit.lease_id);

    let s_foreign = eng
        .acquire(base_req(
            "req_foreign",
            "pool_same_machine_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_foreign",
            Some("mach_2"),
        ))
        .await
        .unwrap();
    assert_eq!(s_foreign.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        s_foreign.explain.affinity.why,
        Some(AffinityWhy::UnboundIdleFirst)
    );
    release_ok(&eng, &s_foreign.lease_id);

    // s1 is still in flight on vm1 with machine mach_1; releasing it must also drop its machine mapping,
    // otherwise the side map grows without bound while `active_sessions` is the only thing queried.
    assert_eq!(eng.node_active_sessions("claude_vm:vm1"), 1);
    assert_eq!(eng.node_active_session_machines("claude_vm:vm1"), 1);
    release_ok(&eng, &s1_active.lease_id);
    assert_eq!(eng.node_active_sessions("claude_vm:vm1"), 0);
    assert_eq!(eng.node_active_session_machines("claude_vm:vm1"), 0);
    assert_eq!(eng.node_active_session_machines("claude_vm:vm2"), 0);
}

pub(crate) async fn idle_first_exemption_learns_machine_id_when_a_known_session_is_seen_again_with_one()
 {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut vm1 = node_cfg(
        "claude_vm:vm1",
        NodeType::ClaudeVm,
        "vm1",
        Provider::Anthropic,
        9,
        4,
        4,
    );
    vm1.sub_weight = 100;
    let mut vm2 = node_cfg(
        "claude_vm:vm2",
        NodeType::ClaudeVm,
        "vm2",
        Provider::Anthropic,
        9,
        4,
        4,
    );
    vm2.sub_weight = 10;
    let pool = PoolConfig {
        id: CompactString::const_new("pool_learn_machine"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        unbound_idle_first_window_seconds: 3_600,
        machine_sticky_enabled: false,
        members: vec![
            member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0),
            member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 1),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![vm1, vm2],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    // s3 lands on vm1 first WITHOUT a machine id: its recent slot has machine_id = None.
    let s3_first = eng
        .acquire(base_req(
            "req_s3_first",
            "pool_learn_machine",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s3",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(s3_first.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: s3_first.lease_id.clone(),
    });
    release_ok(&eng, &s3_first.lease_id);

    // The same session s3 comes back to vm1 now carrying mach_1: the existing slot must learn it.
    let s3_again = eng
        .acquire(base_req(
            "req_s3_again",
            "pool_learn_machine",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s3",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(s3_again.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: s3_again.lease_id.clone(),
    });
    release_ok(&eng, &s3_again.lease_id);

    // A different conversation from the same machine is exempt from s3's slot (same machine), so it
    // stays on the higher-ranked vm1 instead of being pushed to vm2 as an unbound-idle-first spill.
    let s4_same_machine = eng
        .acquire(base_req(
            "req_s4_same_machine",
            "pool_learn_machine",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s4",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(s4_same_machine.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &s4_same_machine.lease_id);

    // Control: a request from another machine still avoids vm1's recent slot.
    let s5_other_machine = eng
        .acquire(base_req(
            "req_s5_other_machine",
            "pool_learn_machine",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s5",
            Some("mach_2"),
        ))
        .await
        .unwrap();
    assert_eq!(s5_other_machine.selected_node.node_key, "claude_vm:vm2");
    release_ok(&eng, &s5_other_machine.lease_id);
}

pub(crate) async fn slot_switch_releases_l1_keeps_l2_until_expiry() {
    // §12-3: a slot switch releases only the L1 session pin; the L2 device binding stays on
    // its home until `expires_at_ms`, even after the switched turn commits elsewhere.
    let clock = Arc::new(scheduler_core::ManualClock::new(1_000_000));
    let eng = SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    );
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_sw_atom"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_sw_atom"),
                machine_ttl_seconds: 60,
                members: vec![
                    member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                    member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                    10,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:vm2",
                    NodeType::ClaudeVm,
                    "vm2",
                    Provider::Anthropic,
                    5,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        ..Default::default()
    });

    // Turn 1: binds BOTH L1 (session) and L2 (machine) to vm1.
    let t1 = eng
        .acquire(base_req(
            "t1_atom",
            "pool_sw_atom",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_atom",
            Some("m_atom"),
        ))
        .await
        .unwrap();
    assert_eq!(t1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: t1.lease_id.clone(),
    });
    release_ok(&eng, &t1.lease_id);

    let l1_before = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s_atom")),
        ..Default::default()
    });
    assert_eq!(l1_before.bindings[0].node_key, "claude_vm:vm1");
    let l2_before = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m_atom")),
        ..Default::default()
    });
    assert_eq!(l2_before.bindings[0].node_key, "claude_vm:vm1");

    // Turn 2: acquires vm1, then switches on 429 -> unbinds L1 from vm1 (L2 stays), bumps
    // reset_generation!
    let t2 = eng
        .acquire(base_req(
            "t2_atom",
            "pool_sw_atom",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_atom",
            Some("m_atom"),
        ))
        .await
        .unwrap();
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm1");

    let mut next_req = base_req(
        "t2_atom",
        "pool_sw_atom",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_atom",
        Some("m_atom"),
    );
    next_req.attempt_no = 2;
    next_req.transient_tried_nodes = vec![CompactString::const_new("claude_vm:vm1")];
    let switched = eng
        .switch(SwitchRequest {
            release_lease_id: t2.lease_id,
            failure: FailureReport {
                http_status: 429,
                error_class: ErrorClass::RateLimit429,
                error_signature: Some("rate_limit_error".to_owned()),
                ..Default::default()
            },
            next_attempt: next_req,
        })
        .await
        .unwrap();
    assert_eq!(switched.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        switched.prior_node_key.as_deref(),
        Some("claude_vm:vm1"),
        "switch preserves prior_node_key hint for gateway slot_switched detection"
    );
    assert!(
        switched.reset_generation >= 1,
        "switch must bump reset_generation watermark"
    );

    // L1 binding to vm1 is released immediately upon switch; L2 stays on vm1.
    let l1_mid = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s_atom")),
        ..Default::default()
    });
    assert!(
        l1_mid
            .bindings
            .iter()
            .all(|b| b.node_key != "claude_vm:vm1"),
        "L1 session stick must unbind from vm1 on switch: {:?}",
        l1_mid.bindings
    );
    let l2_mid = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m_atom")),
        ..Default::default()
    });
    assert_eq!(
        l2_mid
            .bindings
            .iter()
            .map(|b| b.node_key.as_str())
            .collect::<Vec<_>>(),
        vec!["claude_vm:vm1"],
        "L2 machine stick must stay on vm1 after a slot switch"
    );

    eng.commit(CommitRequest {
        lease_id: switched.lease_id.clone(),
    });
    release_ok(&eng, &switched.lease_id);
    let machine_home = |eng: &SchedulerEngine| {
        eng.query_sticky(&StickyQuery {
            scope_kind: Some(StickyScopeKind::Machine),
            machine_id: Some(CompactString::const_new("m_atom")),
            ..Default::default()
        })
        .bindings
        .iter()
        .map(|b| b.node_key.to_string())
        .collect::<Vec<_>>()
    };
    assert_eq!(
        machine_home(&eng),
        vec!["claude_vm:vm1".to_owned()],
        "committing the switched turn on vm2 must not move the live L2 home"
    );
    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained.sticky_reset_watermarks.iter().any(|w| w.scope_key
            == r#"seat:["session","pool_sw_atom","claude","s_atom","k1"]"#
            && w.reset_generation >= 1),
        "switch must persist bumped session reset watermark: {:?}",
        drained.sticky_reset_watermarks
    );

    // The binding ends at its own `expires_at_ms`; after that the next fresh session from the
    // machine binds wherever it lands.
    clock.advance_ms(59_000);
    assert_eq!(machine_home(&eng), vec!["claude_vm:vm1".to_owned()]);
    clock.advance_ms(2_000);
    assert!(
        machine_home(&eng).is_empty(),
        "L2 must lapse at expires_at_ms"
    );
    let t3 = eng
        .acquire(base_req(
            "t3_atom",
            "pool_sw_atom",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_atom_new",
            Some("m_atom"),
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: t3.lease_id.clone(),
    });
    release_ok(&eng, &t3.lease_id);
    assert_eq!(
        machine_home(&eng),
        vec![t3.selected_node.node_key.to_string()]
    );
}

pub(crate) async fn account_invalid_clears_l2() {
    // Only an invalid account (auth_dead / permanent ban / operator disable) or node removal may
    // drop L2; every other hard-unavailable state releases L1 only (§12-3).
    let bind = |reason: Option<&'static str>, permanent: bool| async move {
        let eng = SchedulerEngine::new(EngineOptions::default());
        eng.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep_inv"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                pools: vec![PoolConfig {
                    id: CompactString::const_new("pool_inv"),
                    members: vec![
                        member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                        member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                    ],
                    ..Default::default()
                }],
                nodes: vec![
                    node_cfg(
                        "claude_vm:vm1",
                        NodeType::ClaudeVm,
                        "vm1",
                        Provider::Anthropic,
                        10,
                        4,
                        4,
                    ),
                    node_cfg(
                        "claude_vm:vm2",
                        NodeType::ClaudeVm,
                        "vm2",
                        Provider::Anthropic,
                        5,
                        4,
                        4,
                    ),
                ],
                ..Default::default()
            },
            ..Default::default()
        });
        let t1 = eng
            .acquire(base_req(
                "t1_inv",
                "pool_inv",
                "claude-sonnet-4",
                ModelFamily::Claude,
                "s_inv",
                Some("m_inv"),
            ))
            .await
            .unwrap();
        assert_eq!(t1.selected_node.node_key, "claude_vm:vm1");
        eng.commit(CommitRequest {
            lease_id: t1.lease_id.clone(),
        });
        release_ok(&eng, &t1.lease_id);
        if permanent {
            eng.release(ReleaseRequest {
                lease_id: eng
                    .acquire(base_req(
                        "t2_inv",
                        "pool_inv",
                        "claude-sonnet-4",
                        ModelFamily::Claude,
                        "s_inv",
                        Some("m_inv"),
                    ))
                    .await
                    .unwrap()
                    .lease_id,
                outcome: ReleaseOutcome::Error,
                http_status: Some(403),
                error_class: Some(ErrorClass::PermanentBan),
                error_signature: Some("permission_error".to_owned()),
                error_message: Some("This organization has been disabled.".to_owned()),
                ..Default::default()
            });
        } else {
            eng.update_telemetry(TelemetryBatchRequest {
                source: TelemetrySource::DataPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: CompactString::const_new("claude_vm:vm1"),
                    schedulable: Some(false),
                    unschedulable_reason: Some(reason.map(CompactString::const_new)),
                    ..Default::default()
                }],
            });
        }
        let count = |scope| {
            eng.query_sticky(&StickyQuery {
                scope_kind: Some(scope),
                ..Default::default()
            })
            .bindings
            .iter()
            .filter(|b| b.node_key == "claude_vm:vm1")
            .count()
        };
        (
            count(StickyScopeKind::Session),
            count(StickyScopeKind::Machine),
        )
    };

    // Account invalid -> L1 and L2 both cleared.
    for reason in ["auth_dead", "verification_required", "manual_off"] {
        assert_eq!(bind(Some(reason), false).await, (0, 0), "{reason}");
    }
    assert_eq!(bind(None, true).await, (0, 0), "permanent ban");
    // Hard-unavailable but account still valid -> only L1 released.
    for reason in ["proxy_not_ready", "env_offline", "ban_suspected"] {
        assert_eq!(bind(Some(reason), false).await, (0, 1), "{reason}");
    }
}
