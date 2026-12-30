//! Codex soft quota gates + temp_unschedulable parking in admission (Refs #1874).

use compact_str::CompactString;
use dashmap::DashMap;
use scheduler_core::admission::filter_members;
use scheduler_core::node_state::NodeRuntimeState;
use scheduler_core::snapshot::IndexedSnapshot;
use scheduler_proto::AcquireRequest;
use scheduler_proto::{
    ApiKeyScope, BackendNodeConfig, CodexQuotaPolicy, ConfigSnapshot, MemberRole, ModelFamily,
    NodeCapacityConfig, NodeKey, NodeTelemetryUpdate, NodeType, PoolConfig, PoolMemberConfig,
    Provider,
};
use std::sync::Arc;

fn codex_node(id: &str, until_ms: Option<u64>, reason: Option<&str>) -> BackendNodeConfig {
    BackendNodeConfig {
        node_key: NodeKey::from(format!("codex_vm:{id}")),
        node_type: NodeType::CodexVm,
        node_id: CompactString::from(id),
        provider: Provider::Openai,
        protocol: Some(CompactString::const_new("openai")),
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: Default::default(),
        weight_tier: 5,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig::default(),
        enabled: true,
        temp_unschedulable_until_ms: until_ms,
        temp_unschedulable_reason: reason.map(str::to_string),
        quota_override: None,
        model_allowlist: vec![],
        active_hours_window: None,
        account_session_key: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
        codex_trust_theta: None,
        codex_plan_kappa: None,
    }
}

fn claude_node(id: &str) -> BackendNodeConfig {
    BackendNodeConfig {
        node_key: NodeKey::from(format!("claude_vm:{id}")),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::from(id),
        provider: Provider::Anthropic,
        protocol: None,
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: Default::default(),
        weight_tier: 5,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig::default(),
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
    }
}

fn pool_with(node: BackendNodeConfig) -> PoolConfig {
    PoolConfig {
        id: CompactString::const_new("pool_codex"),
        members: vec![PoolMemberConfig {
            node_key: node.node_key.clone(),
            node_type: node.node_type,
            node_id: node.node_id.clone(),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 0,
        }],
        ..Default::default()
    }
}

fn make_req(model: &str, family: ModelFamily) -> AcquireRequest {
    AcquireRequest {
        request_id: CompactString::const_new("r-test"),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep1"),
        min_config_version: 0,
        origin_pool_id: CompactString::const_new("pool_codex"),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope::default(),
        model: CompactString::from(model),
        model_family: family,
        protocol: CompactString::const_new(""),
        machine_id: None,
        session_id: CompactString::const_new("s1"),
        raw_session_id: None,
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

fn seed_node(
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    node_key: &NodeKey,
    telemetry: NodeTelemetryUpdate,
) {
    let rt = Arc::new(NodeRuntimeState::new());
    {
        let mut st = rt.inner.lock();
        st.apply_telemetry(&telemetry);
    }
    nodes.insert(node_key.clone(), rt);
}

#[test]
fn anthropic_weekly_split_uses_complementary_shares_including_endpoints() {
    use scheduler_proto::{AnthropicQuotaPolicy, AnthropicWeeklySplitPolicy, ExcludeReason};

    let node = claude_node("weekly_split");
    for (share, u7, u_oi, fable_blocked, regular_blocked) in [
        (0.3, 65.0, 0.0, false, false),
        (0.3, 70.0, 0.0, false, true),
        (0.3, 30.0, 100.0, true, false),
        (0.0, 0.0, 0.0, true, false),
        (0.0, 99.0, 0.0, true, false),
        (1.0, 0.0, 0.0, false, true),
        (1.0, 99.0, 99.0, false, true),
        (0.5, 10.0, 20.0, false, false),
        (0.5, 50.0, 0.0, false, true),
        (0.5, 50.0, 100.0, true, false),
        (0.5, 100.0, 100.0, true, true),
    ] {
        let mut policy = AnthropicQuotaPolicy::default();
        policy.quota.block_on_5h = false;
        policy.quota.block_on_7d = false;
        policy.quota.fable_requires_max = false;
        policy.quota.weekly_split = AnthropicWeeklySplitPolicy {
            enabled: true,
            fable_share: share,
        };
        let snap = IndexedSnapshot::from_config(ConfigSnapshot {
            config_version: 1,
            anthropic_quota: Some(policy),
            pools: vec![pool_with(node.clone())],
            nodes: vec![node.clone()],
            ..Default::default()
        });
        let nodes = DashMap::new();
        seed_node(
            &nodes,
            &node.node_key,
            NodeTelemetryUpdate {
                node_key: node.node_key.clone(),
                quota_util_7d_pct: Some(u7),
                quota_fable_util_7d_pct: Some(u_oi),
                ..Default::default()
            },
        );
        for (model, blocked, detail) in [
            ("claude-fable-5", fable_blocked, "fable_split"),
            ("claude-sonnet-5", regular_blocked, "regular_split"),
        ] {
            let req = make_req(model, ModelFamily::Claude);
            let (admitted, excluded) =
                filter_members(&snap, &snap.raw.pools[0], &req, &nodes, 1_000);
            assert_eq!(
                admitted.len(),
                usize::from(!blocked),
                "share={share}, u7={u7}%, uOi={u_oi}%, model={model}: {excluded:?}"
            );
            assert_eq!(excluded.len(), usize::from(blocked));
            if blocked {
                assert_eq!(excluded[0].reason, ExcludeReason::QuotaExhausted);
                assert_eq!(excluded[0].detail, detail);
            }
        }
    }
}

#[test]
fn codex_soft_quota_uses_snapshot_fraction_not_hardcoded_95() {
    let node = codex_node("c1", None, None);
    let snap = IndexedSnapshot::from_config(ConfigSnapshot {
        config_version: 1,
        codex_quota: CodexQuotaPolicy {
            new_session_ratio: 0.0,
            daily_session_limit: 0,
            daily_image_limit: 0,
            limit_5h: 0.8,
            limit_7d: 1.0,
            account_max_concurrency: 0,
            prefill_guard: Default::default(),
        },
        pools: vec![pool_with(node.clone())],
        nodes: vec![node.clone()],
        ..Default::default()
    });
    let req = make_req("gpt-5.1-codex", ModelFamily::Openai);
    let pool = &snap.raw.pools[0];
    let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
    seed_node(
        &nodes,
        &node.node_key,
        NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            quota_util_5h_pct: Some(79.0),
            quota_util_7d_pct: Some(10.0),
            ..Default::default()
        },
    );
    let (admitted, excluded) = filter_members(&snap, pool, &req, &nodes, 1_000);
    assert_eq!(admitted.len(), 1, "79% < 80% threshold should admit");
    assert!(excluded.is_empty());

    seed_node(
        &nodes,
        &node.node_key,
        NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            quota_util_5h_pct: Some(81.0),
            ..Default::default()
        },
    );
    let (_, excluded2) = filter_members(&snap, pool, &req, &nodes, 2_000);
    assert_eq!(excluded2.len(), 1);
    assert_eq!(
        excluded2[0].reason,
        scheduler_proto::ExcludeReason::QuotaExhausted
    );
    assert_eq!(excluded2[0].detail, "quota_5h=81.0%>=80.0%(block=true)");

    seed_node(
        &nodes,
        &node.node_key,
        NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            quota_util_7d_pct: Some(100.0),
            ..Default::default()
        },
    );
    let (_, weekly) = filter_members(&snap, pool, &req, &nodes, 3_000);
    assert_eq!(weekly[0].detail, "quota_7d=100.0%>=100.0%(block=true)");
}

#[test]
fn missing_codex_quota_object_defaults_to_legacy_95_percent() {
    assert!((CodexQuotaPolicy::default().limit_5h_percent() - 95.0).abs() < 0.01);
    let node = codex_node("c2", None, None);
    let snap = IndexedSnapshot::from_config(ConfigSnapshot {
        config_version: 1,
        pools: vec![pool_with(node.clone())],
        nodes: vec![node.clone()],
        ..Default::default()
    });
    let req = make_req("gpt-5.1-codex", ModelFamily::Openai);
    let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
    seed_node(
        &nodes,
        &node.node_key,
        NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            quota_util_5h_pct: Some(94.0),
            ..Default::default()
        },
    );
    let (admitted, _) = filter_members(&snap, &snap.raw.pools[0], &req, &nodes, 3_000);
    assert_eq!(admitted.len(), 1);

    seed_node(
        &nodes,
        &node.node_key,
        NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            quota_util_5h_pct: Some(95.5),
            ..Default::default()
        },
    );
    let (_, excluded) = filter_members(&snap, &snap.raw.pools[0], &req, &nodes, 4_000);
    assert_eq!(excluded.len(), 1);
}

#[test]
fn invalid_quota_fraction_falls_back_to_legacy_95() {
    let policy = CodexQuotaPolicy {
        new_session_ratio: 0.0,
        daily_session_limit: 0,
        daily_image_limit: 0,
        limit_5h: f64::NAN,
        limit_7d: 1.0,
        account_max_concurrency: 0,
        prefill_guard: Default::default(),
    };
    assert!((policy.limit_5h_percent() - 95.0).abs() < 0.01);
}

#[test]
fn gemini_nodes_ignore_node_wide_quota_util_so_other_model_groups_stay_schedulable() {
    let mut node = codex_node("g1", None, None);
    node.node_key = NodeKey::from("gemini_env:g1".to_string());
    node.node_type = NodeType::GeminiEnv;
    node.provider = Provider::Google;
    node.protocol = Some(CompactString::const_new("google.gemini"));
    let snap = IndexedSnapshot::from_config(ConfigSnapshot {
        config_version: 1,
        pools: vec![pool_with(node.clone())],
        nodes: vec![node.clone()],
        ..Default::default()
    });
    let req = make_req("anti-claude-sonnet-4-6-high", ModelFamily::Gemini);
    let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
    seed_node(
        &nodes,
        &node.node_key,
        NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            quota_util_5h_pct: Some(100.0),
            quota_util_7d_pct: Some(100.0),
            ..Default::default()
        },
    );
    let (admitted, excluded) = filter_members(&snap, &snap.raw.pools[0], &req, &nodes, 5_000);
    assert_eq!(
        admitted.len(),
        1,
        "a depleted Gemini window must not exclude the whole account"
    );
    assert!(excluded.is_empty());
}

#[test]
fn claude_nodes_follow_control_plane_quota_gate_instead_of_fixed_95() {
    let node = claude_node("v1");
    let snap = IndexedSnapshot::from_config(ConfigSnapshot {
        config_version: 1,
        codex_quota: CodexQuotaPolicy {
            new_session_ratio: 0.0,
            daily_session_limit: 0,
            daily_image_limit: 0,
            limit_5h: 1.0,
            limit_7d: 1.0,
            account_max_concurrency: 0,
            prefill_guard: Default::default(),
        },
        pools: vec![pool_with(node.clone())],
        nodes: vec![node.clone()],
        ..Default::default()
    });
    let req = make_req("claude-sonnet-4", ModelFamily::Claude);
    let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
    seed_node(
        &nodes,
        &node.node_key,
        NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            quota_util_7d_pct: Some(96.0),
            ..Default::default()
        },
    );
    let (admitted, excluded) = filter_members(&snap, &snap.raw.pools[0], &req, &nodes, 5_000);
    assert_eq!(
        admitted.len(),
        1,
        "a disabled Claude gate must admit above 95%"
    );
    assert!(excluded.is_empty());

    seed_node(
        &nodes,
        &node.node_key,
        NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            schedulable: Some(false),
            unschedulable_reason: Some(Some(CompactString::const_new("quota_7d_safety"))),
            ..Default::default()
        },
    );
    let (_, excluded) = filter_members(&snap, &snap.raw.pools[0], &req, &nodes, 6_000);
    assert_eq!(excluded.len(), 1);
    assert_eq!(
        excluded[0].reason,
        scheduler_proto::ExcludeReason::NotSchedulable
    );
    assert_eq!(excluded[0].detail, "quota_7d_safety");
}

#[test]
fn temp_unschedulable_parks_slot_from_snapshot_baseline() {
    let until = 9_000_000u64;
    let node = codex_node("p1", Some(until), Some("quota_5h_local"));
    let snap = IndexedSnapshot::from_config(ConfigSnapshot {
        config_version: 1,
        pools: vec![pool_with(node.clone())],
        nodes: vec![node.clone()],
        ..Default::default()
    });
    let req = make_req("gpt-5.1-codex", ModelFamily::Openai);
    let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
    let (_, excluded) = filter_members(&snap, &snap.raw.pools[0], &req, &nodes, until - 1);
    assert_eq!(excluded.len(), 1);
    assert_eq!(
        excluded[0].reason,
        scheduler_proto::ExcludeReason::NotSchedulable
    );
    assert!(excluded[0].detail.contains("quota_5h_local"));

    let (admitted_later, _) = filter_members(&snap, &snap.raw.pools[0], &req, &nodes, until + 1);
    assert_eq!(admitted_later.len(), 1);
}

#[test]
fn temp_unschedulable_early_clear_via_telemetry_null_re_admits_despite_stale_snapshot() {
    let until = 9_000_000u64;
    let node = codex_node("clr", Some(until), Some("quota_5h_local"));
    let snap = IndexedSnapshot::from_config(ConfigSnapshot {
        config_version: 1,
        pools: vec![pool_with(node.clone())],
        nodes: vec![node.clone()],
        ..Default::default()
    });
    let req = make_req("gpt-5.1-codex", ModelFamily::Openai);
    let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();

    seed_node(
        &nodes,
        &node.node_key,
        NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            schedulable: Some(false),
            temp_unschedulable_until_ms: Some(Some(until)),
            temp_unschedulable_reason: Some(Some(CompactString::const_new("quota_5h_local"))),
            ..Default::default()
        },
    );
    let (_, excluded) = filter_members(&snap, &snap.raw.pools[0], &req, &nodes, until - 1);
    assert_eq!(excluded.len(), 1);

    let rt = nodes.get(&node.node_key).unwrap();
    let clear = NodeTelemetryUpdate {
        node_key: node.node_key.clone(),
        schedulable: Some(true),
        temp_unschedulable_until_ms: Some(None),
        temp_unschedulable_reason: Some(None),
        ..Default::default()
    };
    {
        let mut st = rt.inner.lock();
        st.apply_telemetry(&clear);
    }
    assert_eq!(rt.inner.lock().temp_unschedulable_until_ms, None);

    let (admitted, excluded_after) =
        filter_members(&snap, &snap.raw.pools[0], &req, &nodes, until - 1);
    assert_eq!(
        excluded_after.len(),
        0,
        "cleared telemetry must override stale snapshot until"
    );
    assert_eq!(admitted.len(), 1);
    assert!(rt.inner.lock().temp_park_live_authoritative);
}

#[test]
fn temp_unschedulable_early_clear_via_zero_re_admits_despite_stale_snapshot() {
    let until = 9_000_000u64;
    let node = codex_node("z0", Some(until), Some("quota_5h_local"));
    let snap = IndexedSnapshot::from_config(ConfigSnapshot {
        config_version: 1,
        pools: vec![pool_with(node.clone())],
        nodes: vec![node.clone()],
        ..Default::default()
    });
    let req = make_req("gpt-5.1-codex", ModelFamily::Openai);
    let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
    seed_node(
        &nodes,
        &node.node_key,
        NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            schedulable: Some(false),
            temp_unschedulable_until_ms: Some(Some(until)),
            temp_unschedulable_reason: Some(Some(CompactString::const_new("quota_5h_local"))),
            ..Default::default()
        },
    );
    let rt = nodes.get(&node.node_key).unwrap();
    {
        let mut st = rt.inner.lock();
        st.apply_telemetry(&NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            schedulable: Some(true),
            temp_unschedulable_until_ms: Some(Some(0)),
            temp_unschedulable_reason: Some(None),
            ..Default::default()
        });
    }
    let (admitted, excluded) = filter_members(&snap, &snap.raw.pools[0], &req, &nodes, until - 1);
    assert_eq!(excluded.len(), 0);
    assert_eq!(admitted.len(), 1);
}

#[tokio::test]
async fn three_main_pools_two_state_live_summary_and_codex_manual_clock_recovery() {
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::*;

    let t0_ms: u64 = 1_780_400_000_000;
    let clock = Arc::new(ManualClock::new(t0_ms));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());

    let mut ant_ok = claude_node("ant_ok");
    ant_ok.weight_tier = 9;
    ant_ok.sub_weight = 500; // > u8::MAX to verify u32 effective_sub_weight!
    let mut ant_off = claude_node("ant_off");
    ant_off.enabled = false;
    let ant_auth = claude_node("ant_auth");
    let ant_proxy = claude_node("ant_proxy");
    let ant_lic = claude_node("ant_lic");

    let mut oai_t9 = codex_node("oai_t9", None, None);
    oai_t9.weight_tier = 9;
    let mut oai_t8 = codex_node("oai_t8", None, None);
    oai_t8.weight_tier = 8;

    let mut goo_t9 = codex_node("goo_t9", None, None);
    goo_t9.node_key = NodeKey::from("gemini_env:goo_t9");
    goo_t9.node_type = NodeType::GeminiEnv;
    goo_t9.provider = Provider::Google;
    goo_t9.protocol = Some(CompactString::const_new("google.gemini"));
    goo_t9.weight_tier = 9;

    let mk_mem = |n: &BackendNodeConfig, ord: i32| PoolMemberConfig {
        node_key: n.node_key.clone(),
        node_type: n.node_type,
        node_id: n.node_id.clone(),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: None,
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: ord,
    };

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_3p"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            codex_quota: CodexQuotaPolicy {
                new_session_ratio: 0.0,
                daily_session_limit: 0,
                daily_image_limit: 0,
                limit_5h: 0.80,
                limit_7d: 0.95,
                account_max_concurrency: 0,
                prefill_guard: Default::default(),
            },
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    main_pool: Some(MainPoolKind::Anthropic),
                    provider_scope: ProviderScope::Anthropic,
                    intra_tier_strategy: IntraTierStrategy::Balanced,
                    members: vec![
                        mk_mem(&ant_ok, 1),
                        mk_mem(&ant_off, 2),
                        mk_mem(&ant_auth, 3),
                        mk_mem(&ant_proxy, 4),
                        mk_mem(&ant_lic, 5),
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_codex__"),
                    main_pool: Some(MainPoolKind::Openai),
                    provider_scope: ProviderScope::Openai,
                    intra_tier_strategy: IntraTierStrategy::Fill,
                    queue_wait_ms: 0,
                    members: vec![mk_mem(&oai_t9, 1), mk_mem(&oai_t8, 2)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    main_pool: Some(MainPoolKind::Google),
                    provider_scope: ProviderScope::Google,
                    intra_tier_strategy: IntraTierStrategy::CacheFirst,
                    members: vec![mk_mem(&goo_t9, 1)],
                    ..Default::default()
                },
            ],
            nodes: vec![
                ant_ok, ant_off, ant_auth, ant_proxy, ant_lic, oai_t9, oai_t8, goo_t9,
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:ant_auth"),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("oauth_revoked"))),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:ant_proxy"),
                proxy_ready: Some(false),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:ant_lic"),
                crag_license_ok: Some(false),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("codex_vm:oai_t9"),
                quota_util_5h_pct: Some(85.0),
                quota_reset_5h_at_ms: Some(Some(t0_ms + 60_000)),
                quota_reset_7d_at_ms: Some(Some(t0_ms + 3_600_000)),
                ..Default::default()
            },
        ],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let live = eng.live_snapshot();
    assert_eq!(live.main_pools.len(), 3);

    // Anthropic: 1 available (sub_weight=500) + 4 unavailable (disabled/auth_dead/proxy_not_ready/license_invalid)
    let ant = live.main_pools.get(&MainPoolKind::Anthropic).unwrap();
    assert_eq!(ant.available_count, 1);
    assert_eq!(ant.unavailable_count, 4);
    assert_eq!(ant.strategy, IntraTierStrategy::Balanced);
    assert_eq!(ant.nodes[0].effective_sub_weight, 500);
    assert_eq!(ant.nodes[0].rank, Some(0));
    let find_unavail = |k: &str| ant.nodes.iter().find(|n| n.node_key == k).unwrap();
    assert_eq!(
        find_unavail("claude_vm:ant_off").unavailable_reasons,
        vec![UnavailableReason::Disabled]
    );
    assert_eq!(
        find_unavail("claude_vm:ant_auth").unavailable_reasons,
        vec![UnavailableReason::AuthDead]
    );
    assert_eq!(
        find_unavail("claude_vm:ant_proxy").unavailable_reasons,
        vec![UnavailableReason::ProxyNotReady]
    );
    assert_eq!(
        find_unavail("claude_vm:ant_lic").unavailable_reasons,
        vec![UnavailableReason::LicenseInvalid]
    );

    // The 5h gate still sinks the higher weekly tier below its unrestricted peer.
    let oai = live.main_pools.get(&MainPoolKind::Openai).unwrap();
    assert_eq!(oai.strategy, IntraTierStrategy::Fill);
    assert_eq!(oai.available_count, 2);
    assert_eq!(oai.unrestricted_count, 1);
    assert_eq!(oai.restricted_count, 1);
    assert_eq!(oai.nodes[0].node_key, "codex_vm:oai_t8");
    assert_eq!(oai.nodes[0].rank, Some(0));
    assert_eq!(oai.nodes[1].node_key, "codex_vm:oai_t9");
    assert_eq!(oai.nodes[1].rank, Some(1));
    assert_eq!(
        oai.nodes[1].availability_state,
        PoolAvailabilityState::Available
    );
    assert!(oai.nodes[1].restricted);
    assert!(
        oai.nodes[1]
            .restrict_reasons
            .contains(&RestrictReason::QuotaGateReached)
    );

    // When oai_t8 is excluded, Codex quota-gated oai_t9 returns dynamic retry_after_sec == 60!
    let mut r_oai = make_req("gpt-5.4", ModelFamily::Openai);
    r_oai.origin_pool_id = CompactString::const_new("__virtual_codex__");
    r_oai.controller_epoch = CompactString::const_new("ep_3p");
    r_oai.api_key_scope = ApiKeyScope {
        api_key_id: CompactString::const_new("k1"),
        pool_binding_mode: PoolBindingMode::StrictPool,
        default_pool_id: Some(CompactString::const_new("__virtual_codex__")),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_codex__")],
        ..Default::default()
    };
    r_oai.exclude_nodes = vec![CompactString::const_new("codex_vm:oai_t8")];
    r_oai.no_queue = true;
    match eng.acquire(r_oai.clone()).await.unwrap_err() {
        ScheduleError::PoolExhausted {
            retry_after_sec, ..
        } => assert_eq!(retry_after_sec, Some(60)),
        other => panic!("expected PoolExhausted with 60s retry_after_sec, got {other:?}"),
    }

    // Recovery after quota window reset telemetry -> oai_t9 jumps back to rank 0 ahead of oai_t8!
    clock.advance_ms(61_000);
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("codex_vm:oai_t9"),
            quota_util_5h_pct: Some(5.0),
            quota_reset_5h_at_ms: Some(None),
            ..Default::default()
        }],
    });
    let live2 = eng.live_snapshot();
    let oai2 = live2.main_pools.get(&MainPoolKind::Openai).unwrap();
    assert_eq!(oai2.unrestricted_count, 2);
    assert_eq!(oai2.nodes[0].node_key, "codex_vm:oai_t9");
    assert!(!oai2.nodes[0].restricted);
    let acq = eng.acquire(r_oai).await.unwrap();
    assert_eq!(acq.selected_node.node_key, "codex_vm:oai_t9");
}

#[tokio::test]
async fn anthropic_native_gates_quota_override_fable_weekly_split_large_cold_allowlist_and_atomic_daily_gate()
 {
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::*;
    use std::collections::BTreeMap;

    // 2026-06-01T23:55:00Z (5 minutes before UTC midnight rollover!)
    let t0_ms: u64 = 1_780_358_100_000;
    let clock = Arc::new(ManualClock::new(t0_ms));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));

    let mut pro_node = claude_node("pro1");
    pro_node.weight_tier = 9;
    pro_node.plan_tier = Some(CompactString::const_new("pro"));
    pro_node.capacity.max_concurrency = 16;
    pro_node.capacity.max_sessions = 16;

    let mut max_node = claude_node("max1");
    max_node.weight_tier = 8;
    max_node.plan_tier = Some(CompactString::const_new("max_20x"));
    max_node.capacity.max_concurrency = 16;
    max_node.capacity.max_sessions = 16;
    max_node.model_allowlist = vec![
        CompactString::const_new("claude-sonnet-4-6"),
        CompactString::const_new("claude-fable-5"),
        CompactString::const_new("claude-opus-5"),
    ];
    max_node.quota_override = Some(NodeQuotaOverride {
        fable_plan_eligible: None,
        limit_5h: Some(0.90),
        limit_7d: Some(0.95),
        block_on_5h: None,
        block_on_7d: None,
        weekly_split: Some(true),
        daily_session_limit: Some(50),
        daily_image_limit: None,
    });

    let mut tier_limits = BTreeMap::new();
    tier_limits.insert(CompactString::const_new("default"), 20);
    tier_limits.insert(CompactString::const_new("pro"), 2);
    tier_limits.insert(CompactString::const_new("max"), 50);

    let mut policy = AnthropicQuotaPolicy::default();
    policy.quota.fable_requires_max = true;
    policy.quota.block_on_5h = true;
    policy.quota.block_on_7d = true;
    policy.quota.exhaustion_guard = true;
    policy.quota.exhaustion_guard_new_session = 0.85;
    policy.quota.exhaustion_guard_stop = 0.95;
    policy.quota.gate_overshoot = 0.0;
    policy.quota.guard_large_cold = true;
    policy.quota.critical_band = 0.10;
    policy.quota.large_cold_uncached_tokens = 100_000;
    policy.quota.weekly_split = AnthropicWeeklySplitPolicy {
        enabled: true,
        fable_share: 0.50,
    };
    policy.quota.daily_session_gate = AnthropicDailySessionGatePolicy {
        enabled: true,
        reset_timezone: CompactString::const_new("UTC"),
        tier_limits,
        ..Default::default()
    };

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_ant"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            anthropic_quota: Some(policy),
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                main_pool: Some(MainPoolKind::Anthropic),
                provider_scope: ProviderScope::Anthropic,
                queue_wait_ms: 0,
                members: vec![
                    PoolMemberConfig {
                        node_key: pro_node.node_key.clone(),
                        node_type: NodeType::ClaudeVm,
                        node_id: pro_node.node_id.clone(),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                    PoolMemberConfig {
                        node_key: max_node.node_key.clone(),
                        node_type: NodeType::ClaudeVm,
                        node_id: max_node.node_id.clone(),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 2,
                    },
                ],
                ..Default::default()
            }],
            nodes: vec![pro_node, max_node],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let ant_req = |rid: &str, model: &str, sid: &str| {
        let mut r = make_req(model, ModelFamily::Claude);
        r.request_id = CompactString::from(rid);
        r.controller_epoch = CompactString::const_new("ep_ant");
        r.origin_pool_id = CompactString::const_new("__virtual_claude__");
        r.session_id = CompactString::from(sid);
        r.no_queue = true;
        r.api_key_scope = ApiKeyScope {
            api_key_id: CompactString::const_new("k_ant"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::const_new("__virtual_claude__")),
            allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
            ..Default::default()
        };
        r
    };

    // 1. Atomic concurrent daily_session_gate on Tier-9 Pro (limit = 2):
    //    10 concurrent tasks race against pro1 (max1 excluded) -> EXACTLY 2 admitted, 8 rejected!
    let barrier = Arc::new(tokio::sync::Barrier::new(10));
    let mut handles = Vec::new();
    for i in 0..10usize {
        let e = Arc::clone(&eng);
        let b = Arc::clone(&barrier);
        let mut r = ant_req(
            &format!("daily_{i}"),
            "claude-sonnet-4-6",
            &format!("ds_{i}"),
        );
        r.exclude_nodes = vec![CompactString::const_new("claude_vm:max1")];
        handles.push(tokio::spawn(async move {
            b.wait().await;
            e.acquire(r).await
        }));
    }
    let mut ok_leases = Vec::new();
    let mut rejected = 0usize;
    for h in handles {
        match h.await.unwrap() {
            Ok(resp) => ok_leases.push(resp),
            Err(ScheduleError::PoolExhausted { .. }) => rejected += 1,
            Err(other) => panic!("unexpected daily gate err: {other:?}"),
        }
    }
    assert_eq!(
        ok_leases.len(),
        2,
        "atomic daily_session_gate must admit EXACTLY 2 of 10"
    );
    assert_eq!(rejected, 8);
    let known_sid = ok_leases[0].lease_id.clone();
    eng.commit(CommitRequest {
        lease_id: known_sid.clone(),
    });
    for l in ok_leases {
        eng.release(ReleaseRequest {
            lease_id: l.lease_id,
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

    // Advance ManualClock by 10 minutes -> 2026-06-02T00:05:00Z (UTC midnight rollover!) -> pro1 admits again!
    clock.advance_ms(10 * 60_000);
    let mut after_mid = ant_req("daily_after_mid", "claude-sonnet-4-6", "ds_next_day");
    after_mid.exclude_nodes = vec![CompactString::const_new("claude_vm:max1")];
    let r_mid = eng.acquire(after_mid).await.unwrap();
    assert_eq!(r_mid.selected_node.node_key, "claude_vm:pro1");
    eng.release(ReleaseRequest {
        lease_id: r_mid.lease_id,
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

    // 2. Fable Max gate + model_allowlist prefix safety (claude-fable-5 allows dated suffix, rejects claude-fable-5-1!)
    let mut r_fable = ant_req("fab1", "claude-fable-5-20260101", "s_fab1");
    r_fable.is_fable_model = true;
    let acq_f = eng.acquire(r_fable).await.unwrap();
    assert_eq!(
        acq_f.selected_node.node_key, "claude_vm:max1",
        "Fable must skip Tier-9 Pro and match max1 allowlist"
    );
    eng.release(ReleaseRequest {
        lease_id: acq_f.lease_id,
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

    let mut r_fable_51 = ant_req("fab51", "claude-fable-5-1", "s_fab51");
    r_fable_51.is_fable_model = true;
    assert!(
        eng.acquire(r_fable_51).await.is_err(),
        "claude-fable-5 allowlist must NOT widen to claude-fable-5-1"
    );

    let mut r_opus_55 = ant_req("op55", "claude-opus-5-5", "s_op55");
    r_opus_55.exclude_nodes = vec![CompactString::const_new("claude_vm:pro1")];
    assert!(
        eng.acquire(r_opus_55).await.is_err(),
        "claude-opus-5 allowlist must NOT widen to claude-opus-5-5"
    );

    // 3. Weekly split isolation: Fable 100% utilized on max1 blocks Fable while regular Sonnet stays admitted!
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:max1"),
            quota_util_7d_pct: Some(50.0),
            quota_fable_util_7d_pct: Some(100.0),
            ..Default::default()
        }],
    });
    let mut r_fab_blocked = ant_req("fab_blk", "claude-fable-5", "s_fab_blk");
    r_fab_blocked.is_fable_model = true;
    assert!(
        eng.acquire(r_fab_blocked).await.is_err(),
        "weekly_split must block Fable at 100%"
    );
    let mut r_reg_ok = ant_req("reg_ok", "claude-sonnet-4-6", "s_reg_ok");
    r_reg_ok.exclude_nodes = vec![CompactString::const_new("claude_vm:pro1")];
    let acq_reg = eng.acquire(r_reg_ok).await.unwrap();
    assert_eq!(acq_reg.selected_node.node_key, "claude_vm:max1");
    eng.release(ReleaseRequest {
        lease_id: acq_reg.lease_id,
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

    // 4. exhaustion_guard (0.85 new_session + continuing exempt) + large_cold + quota_override (0.90 hard stop)
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:max1"),
            quota_util_5h_pct: Some(86.0),
            quota_util_7d_pct: Some(10.0),
            quota_fable_util_7d_pct: Some(10.0),
            ..Default::default()
        }],
    });
    let mut r_new_blocked = ant_req("eg_new", "claude-sonnet-4-6", "s_eg_new");
    r_new_blocked.exclude_nodes = vec![CompactString::const_new("claude_vm:pro1")];
    assert!(
        eng.acquire(r_new_blocked).await.is_err(),
        "86% >= 85% exhaustion_guard_new_session"
    );

    let mut r_cont_ok = ant_req("eg_cont", "claude-sonnet-4-6", "s_eg_cont");
    r_cont_ok.exclude_nodes = vec![CompactString::const_new("claude_vm:pro1")];
    r_cont_ok.continuing_node_keys = vec![CompactString::const_new("claude_vm:max1")];
    let acq_cont = eng.acquire(r_cont_ok.clone()).await.unwrap();
    assert_eq!(acq_cont.selected_node.node_key, "claude_vm:max1");
    eng.release(ReleaseRequest {
        lease_id: acq_cont.lease_id,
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

    let mut r_large_cold = r_cont_ok.clone();
    r_large_cold.request_id = CompactString::const_new("eg_lc");
    r_large_cold.is_large_cold = true;
    r_large_cold.estimated_uncached_tokens = Some(150_000);
    assert!(
        eng.acquire(r_large_cold).await.is_err(),
        "large_cold must reject in critical band"
    );

    // quota_override limit_5h = 0.90 blocks even continuing sessions at 91%!
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:max1"),
            quota_util_5h_pct: Some(91.0),
            ..Default::default()
        }],
    });
    assert!(
        eng.acquire(r_cont_ok).await.is_err(),
        "per-node quota_override limit_5h=0.90 must hard-gate at 91%"
    );
}

#[tokio::test]
async fn gemini_native_model_group_quotas_cooldowns_3p_bypass_and_no_probe_one() {
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::*;
    use std::collections::BTreeMap;

    let t0_ms: u64 = 1_780_500_000_000;
    let clock = Arc::new(ManualClock::new(t0_ms));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());

    let mk_gem = |id: &str, tier: u16| {
        let mut n = codex_node(id, None, None);
        n.node_key = NodeKey::from(format!("gemini_env:{id}"));
        n.node_type = NodeType::GeminiEnv;
        n.provider = Provider::Google;
        n.protocol = Some(CompactString::const_new("google.gemini"));
        n.weight_tier = tier;
        n
    };
    let g1 = mk_gem("g1", 9);
    let g2 = mk_gem("g2", 8);

    let mut init_groups = BTreeMap::new();
    init_groups.insert(
        "gemini-pro".to_owned(),
        ModelGroupQuotaTelemetry {
            remaining_fraction: Some(0.0),
            reset_at_ms: Some(t0_ms + 30_000),
            exhausted: true,
            paused_until_ms: None,
        },
    );
    init_groups.insert(
        "gemini-flash".to_owned(),
        ModelGroupQuotaTelemetry {
            remaining_fraction: Some(0.9),
            reset_at_ms: Some(t0_ms + 30_000),
            exhausted: false,
            paused_until_ms: None,
        },
    );

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_gem"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                main_pool: Some(MainPoolKind::Google),
                provider_scope: ProviderScope::Google,
                queue_wait_ms: 0,
                members: vec![
                    PoolMemberConfig {
                        node_key: g1.node_key.clone(),
                        node_type: NodeType::GeminiEnv,
                        node_id: g1.node_id.clone(),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                    PoolMemberConfig {
                        node_key: g2.node_key.clone(),
                        node_type: NodeType::GeminiEnv,
                        node_id: g2.node_id.clone(),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 2,
                    },
                ],
                ..Default::default()
            }],
            nodes: vec![g1, g2],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("gemini_env:g1"),
            model_group_quotas: Some(init_groups),
            ..Default::default()
        }],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let gem_req = |rid: &str, model: &str, group: &str, bypass: bool, excl: Vec<&str>| {
        let mut r = make_req(model, ModelFamily::Gemini);
        r.request_id = CompactString::from(rid);
        r.controller_epoch = CompactString::const_new("ep_gem");
        r.origin_pool_id = CompactString::const_new("__virtual_gemini__");
        r.session_id = CompactString::from(format!("s_{rid}"));
        r.no_queue = true;
        r.model_group = Some(group.to_owned());
        r.bypass_model_group_quota = bypass;
        r.exclude_nodes = excl.into_iter().map(CompactString::from).collect();
        r.api_key_scope = ApiKeyScope {
            api_key_id: CompactString::const_new("k_gem"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::const_new("__virtual_gemini__")),
            allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
            ..Default::default()
        };
        r
    };

    // 1. Exhausted gemini-pro skips Tier-9 g1 -> Tier-8 g2
    let r_pro = eng
        .acquire(gem_req(
            "pro1",
            "gemini-2.5-pro",
            "gemini-pro",
            false,
            vec![],
        ))
        .await
        .unwrap();
    assert_eq!(r_pro.selected_node.node_key, "gemini_env:g2");
    eng.release(ReleaseRequest {
        lease_id: r_pro.lease_id,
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

    // 2. Sibling gemini-flash AND 3P bypass_model_group_quota stay on Tier-9 g1!
    let r_flash = eng
        .acquire(gem_req(
            "fl1",
            "gemini-2.5-flash",
            "gemini-flash",
            false,
            vec![],
        ))
        .await
        .unwrap();
    assert_eq!(r_flash.selected_node.node_key, "gemini_env:g1");
    eng.release(ReleaseRequest {
        lease_id: r_flash.lease_id,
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

    let r_3p = eng
        .acquire(gem_req(
            "tp1",
            "anti-claude-sonnet-4-6",
            "gemini-pro",
            true,
            vec![],
        ))
        .await
        .unwrap();
    assert_eq!(r_3p.selected_node.node_key, "gemini_env:g1");
    eng.release(ReleaseRequest {
        lease_id: r_3p.lease_id,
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

    // 3. When only exhausted g1 remains -> PoolExhausted with dynamic retry_after_sec == 30 (NO probeOne!)
    match eng
        .acquire(gem_req(
            "pro_none",
            "gemini-2.5-pro",
            "gemini-pro",
            false,
            vec!["gemini_env:g2"],
        ))
        .await
        .unwrap_err()
    {
        ScheduleError::PoolExhausted {
            retry_after_sec, ..
        } => assert_eq!(retry_after_sec, Some(30)),
        other => panic!("expected PoolExhausted(30s) without probeOne, got {other:?}"),
    }

    // 4. Advance ManualClock past reset_at_ms (30s) -> g1 auto-recovers for gemini-pro!
    clock.advance_ms(31_000);
    let r_rec = eng
        .acquire(gem_req(
            "pro_rec",
            "gemini-2.5-pro",
            "gemini-pro",
            false,
            vec![],
        ))
        .await
        .unwrap();
    assert_eq!(r_rec.selected_node.node_key, "gemini_env:g1");

    // 5. Release QuotaExhausted on gemini-pro isolates ONLY model_group=gemini-pro in model_group_cooldowns!
    eng.release(ReleaseRequest {
        lease_id: r_rec.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        error_signature: Some("gemini_quota_exhausted".to_owned()),
        error_message: None,
        retry_after_sec: Some(90),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    // gemini-pro on g1 must NOT probeOne (returns PoolExhausted with 90s), while gemini-flash STILL runs on g1!
    match eng
        .acquire(gem_req(
            "pro_cd",
            "gemini-2.5-pro",
            "gemini-pro",
            false,
            vec!["gemini_env:g2"],
        ))
        .await
        .unwrap_err()
    {
        ScheduleError::PoolExhausted {
            retry_after_sec, ..
        } => assert_eq!(retry_after_sec, Some(90)),
        other => panic!("expected PoolExhausted(90s) on model_group cooldown, got {other:?}"),
    }
    let r_flash_ok = eng
        .acquire(gem_req(
            "fl2",
            "gemini-2.5-flash",
            "gemini-flash",
            false,
            vec![],
        ))
        .await
        .unwrap();
    assert_eq!(r_flash_ok.selected_node.node_key, "gemini_env:g1");
}

#[tokio::test]
async fn anthropic_draining_band_soft_sinks_new_sessions_blocks_new_past_limit_and_keeps_full_concurrency()
 {
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::*;

    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));

    let mut vm_a = claude_node("drain_a");
    vm_a.weight_tier = 9;
    vm_a.plan_tier = Some(CompactString::const_new("pro"));
    vm_a.capacity = NodeCapacityConfig {
        max_concurrency: 4,
        max_sessions: 16,
        ..Default::default()
    };
    let mut vm_b = claude_node("open_b");
    vm_b.weight_tier = 9;
    vm_b.plan_tier = Some(CompactString::const_new("pro"));
    vm_b.capacity = NodeCapacityConfig {
        max_concurrency: 4,
        max_sessions: 16,
        ..Default::default()
    };

    let mut policy = AnthropicQuotaPolicy::default();
    policy.quota.block_on_5h = true;
    policy.quota.block_on_7d = true;
    policy.quota.critical_band = 0.05;
    policy.quota.gate_overshoot = 0.05;
    policy.quota.exhaustion_guard = false;
    policy.tiers.pro.limit_5h = 0.80;
    policy.tiers.pro.limit_7d = 0.80;
    policy.tiers.pro.max_concurrency = 4;

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_drain"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            anthropic_quota: Some(policy),
            pools: vec![PoolConfig {
                id: CompactString::const_new("p_drain"),
                provider_scope: ProviderScope::Anthropic,
                queue_wait_ms: 0,
                session_sticky_enabled: true,
                session_busy_wait_ms: 0,
                members: vec![
                    PoolMemberConfig {
                        node_key: vm_a.node_key.clone(),
                        node_type: NodeType::ClaudeVm,
                        node_id: vm_a.node_id.clone(),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                    PoolMemberConfig {
                        node_key: vm_b.node_key.clone(),
                        node_type: NodeType::ClaudeVm,
                        node_id: vm_b.node_id.clone(),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 2,
                    },
                ],
                ..Default::default()
            }],
            nodes: vec![vm_a, vm_b],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let mk_req = |rid: &str, sid: &str, exclude: Vec<&str>| AcquireRequest {
        request_id: CompactString::from(rid),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep_drain"),
        min_config_version: 1,
        origin_pool_id: CompactString::const_new("p_drain"),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("k_drain"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::const_new("p_drain")),
            allowed_pool_ids: vec![CompactString::const_new("p_drain")],
            ..Default::default()
        },
        model: CompactString::const_new("claude-sonnet-4-6"),
        model_family: ModelFamily::Claude,
        protocol: CompactString::const_new("anthropic"),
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
        exclude_nodes: exclude.into_iter().map(CompactString::from).collect(),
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

    let release_ok = |e: &SchedulerEngine, lease_id: CompactString| {
        e.release(ReleaseRequest {
            lease_id,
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
    };

    // 1. Seed two committed seated sessions `s_seated_1` and `s_seated_2` on `drain_a` while open (50%).
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:drain_a"),
                quota_util_5h_pct: Some(50.0),
                quota_util_7d_pct: Some(10.0),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:open_b"),
                quota_util_5h_pct: Some(20.0),
                quota_util_7d_pct: Some(10.0),
                ..Default::default()
            },
        ],
    });
    for sid in ["s_seated_1", "s_seated_2"] {
        let seated = eng
            .acquire(mk_req(
                &format!("seed_{sid}"),
                sid,
                vec!["claude_vm:open_b"],
            ))
            .await
            .unwrap();
        assert_eq!(seated.selected_node.node_key, "claude_vm:drain_a");
        eng.commit(CommitRequest {
            lease_id: seated.lease_id.clone(),
        });
        release_ok(&eng, seated.lease_id);
    }

    // 2. Pre-gate draining band `[limit - critical_band, limit)` (`76%` in `[75%, 80%)`):
    //    - `/live` marks `drain_a` restricted (`QuotaGateReached`) WITHOUT reducing concurrency
    //    - New unbound sessions prefer `open_b`, but fall back to `drain_a` when `open_b` is unavailable
    //    - Per #3138, concurrent requests on `drain_a` are NOT capped to single-flight
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:drain_a"),
            quota_util_5h_pct: Some(76.0),
            ..Default::default()
        }],
    });
    let live = eng.live_snapshot();
    let live_a = live
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:drain_a")
        .unwrap();
    assert!(live_a.restricted);
    assert!(
        live_a
            .restrict_reasons
            .contains(&RestrictReason::QuotaGateReached)
    );
    assert_eq!(live_a.effective_max_concurrency, 4);

    for i in 0..3 {
        let resp = eng
            .acquire(mk_req(
                &format!("prefer_open_{i}"),
                &format!("s_new_{i}"),
                vec![],
            ))
            .await
            .unwrap();
        assert_eq!(
            resp.selected_node.node_key, "claude_vm:open_b",
            "new unbound sessions must prefer open peer over draining-band node"
        );
        release_ok(&eng, resp.lease_id);
    }

    // Fallback + concurrent admission when open_b is excluded (no single-flight cap per #3138).
    let c1 = eng
        .acquire(mk_req("drain_fb_1", "s_fb_1", vec!["claude_vm:open_b"]))
        .await
        .unwrap();
    let c2 = eng
        .acquire(mk_req("drain_fb_2", "s_fb_2", vec!["claude_vm:open_b"]))
        .await
        .unwrap();
    assert_eq!(c1.selected_node.node_key, "claude_vm:drain_a");
    assert_eq!(c2.selected_node.node_key, "claude_vm:drain_a");
    release_ok(&eng, c1.lease_id);
    release_ok(&eng, c2.lease_id);

    // 3. Overshoot band `[limit, limit + gate_overshoot)` (`82%` in `[80%, 85%)`):
    //    - New sessions MUST NOT open on `drain_a` (`ExcludeReason::NewSessionBlocked`)
    //    - Seated sessions `s_seated_1` & `s_seated_2` keep running concurrently on `drain_a`
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:drain_a"),
            quota_util_5h_pct: Some(82.0),
            ..Default::default()
        }],
    });
    match eng
        .acquire(mk_req(
            "overshoot_new_blocked",
            "s_brand_new",
            vec!["claude_vm:open_b"],
        ))
        .await
        .unwrap_err()
    {
        ScheduleError::PoolExhausted { explain, .. } => {
            assert!(
                explain.excluded.iter().any(|e| {
                    e.node == "claude_vm:drain_a" && e.reason == ExcludeReason::NewSessionBlocked
                }),
                "new session past limit (82% >= 80%) must be blocked with NewSessionBlocked"
            );
        }
        other => panic!("expected PoolExhausted(NewSessionBlocked), got {other:?}"),
    }

    let seated_o1 = eng
        .acquire(mk_req("overshoot_seated_1", "s_seated_1", vec![]))
        .await
        .unwrap();
    let seated_o2 = eng
        .acquire(mk_req("overshoot_seated_2", "s_seated_2", vec![]))
        .await
        .unwrap();
    assert_eq!(seated_o1.selected_node.node_key, "claude_vm:drain_a");
    assert_eq!(seated_o2.selected_node.node_key, "claude_vm:drain_a");
    release_ok(&eng, seated_o1.lease_id);
    release_ok(&eng, seated_o2.lease_id);

    // 4. Crossing `limit + gate_overshoot` (`85%`): even seated session yields `drain_a` and spills to `open_b`.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:drain_a"),
            quota_util_5h_pct: Some(85.0),
            ..Default::default()
        }],
    });
    let spilled = eng
        .acquire(mk_req("gated_spill", "s_seated_1", vec![]))
        .await
        .unwrap();
    assert_eq!(spilled.selected_node.node_key, "claude_vm:open_b");
    release_ok(&eng, spilled.lease_id);
}

#[tokio::test]
async fn web_quota_config_and_slot_override_replace_hardcoded_85_and_90_thresholds() {
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::*;

    let t0_ms = 1_796_647_000_000u64;
    let clock = Arc::new(ManualClock::new(t0_ms));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));

    let mk_claude = |id: &str, tier: &str, weight_tier: u16| {
        let mut n = claude_node(id);
        n.weight_tier = weight_tier;
        n.plan_tier = Some(CompactString::from(tier));
        n.capacity = NodeCapacityConfig {
            max_concurrency: 4,
            max_sessions: 16,
            ..Default::default()
        };
        n
    };
    let mk_codex = |id: &str, weight_tier: u16| {
        let mut n = codex_node(id, None, None);
        n.weight_tier = weight_tier;
        n.capacity = NodeCapacityConfig {
            max_concurrency: 4,
            max_sessions: 16,
            ..Default::default()
        };
        n
    };
    let mk_mem = |n: &BackendNodeConfig, ord: i32| PoolMemberConfig {
        node_key: n.node_key.clone(),
        node_type: n.node_type,
        node_id: n.node_id.clone(),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: None,
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: ord,
    };

    let p_t10 = mk_claude("p_t10", "pro", 10);
    let m_t6 = mk_claude("m_t6", "max_20x", 6);
    let p_t3 = mk_claude("p_t3", "pro", 3);
    let c_t9 = mk_codex("c_t9", 9);
    let c_t5 = mk_codex("c_t5", 5);

    let mut policy = AnthropicQuotaPolicy::default();
    policy.tiers.default.limit_5h = 1.0;
    policy.tiers.default.limit_7d = 1.0;
    policy.tiers.pro.limit_5h = 1.0;
    policy.tiers.pro.limit_7d = 1.0;
    policy.tiers.max.limit_5h = 1.0;
    policy.tiers.max.limit_7d = 1.0;
    policy.quota.block_on_5h = true;
    policy.quota.block_on_7d = true;
    policy.quota.critical_band = 0.05;
    policy.quota.gate_overshoot = 0.0;
    policy.quota.exhaustion_guard = true;
    policy.quota.exhaustion_guard_new_session = 0.99;
    policy.quota.exhaustion_guard_stop = 1.0;

    let build_snapshot = |version: u64,
                          ant_policy: AnthropicQuotaPolicy,
                          p_t10_override: Option<NodeQuotaOverride>| {
        let mut n_t10 = p_t10.clone();
        n_t10.quota_override = p_t10_override;
        ConfigSnapshot {
            config_version: version,
            codex_quota: CodexQuotaPolicy {
                new_session_ratio: 0.0,
                daily_session_limit: 0,
                daily_image_limit: 0,
                limit_5h: 1.0,
                limit_7d: 1.0,
                account_max_concurrency: 0,
                prefill_guard: Default::default(),
            },
            anthropic_quota: Some(ant_policy),
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    main_pool: Some(MainPoolKind::Anthropic),
                    provider_scope: ProviderScope::Anthropic,
                    queue_wait_ms: 0,
                    members: vec![mk_mem(&n_t10, 1), mk_mem(&m_t6, 2), mk_mem(&p_t3, 3)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_codex__"),
                    main_pool: Some(MainPoolKind::Openai),
                    provider_scope: ProviderScope::Openai,
                    queue_wait_ms: 0,
                    members: vec![mk_mem(&c_t9, 1), mk_mem(&c_t5, 2)],
                    ..Default::default()
                },
            ],
            nodes: vec![
                n_t10,
                m_t6.clone(),
                p_t3.clone(),
                c_t9.clone(),
                c_t5.clone(),
            ],
            ..Default::default()
        }
    };

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_web_cfg"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: build_snapshot(1, policy.clone(), None),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:p_t10"),
                quota_util_5h_pct: Some(86.0),
                quota_util_7d_pct: Some(0.0),
                // Mimics Node buildTelemetryBatch pushing explicit `null` -> sets live_authoritative.
                quota_override: Some(None),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:m_t6"),
                quota_util_5h_pct: Some(0.0),
                quota_util_7d_pct: Some(91.0),
                quota_override: Some(None),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:p_t3"),
                quota_util_5h_pct: Some(0.0),
                quota_util_7d_pct: Some(10.0),
                quota_override: Some(None),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("codex_vm:c_t9"),
                quota_util_5h_pct: Some(0.0),
                quota_util_7d_pct: Some(91.0),
                quota_reset_7d_at_ms: Some(Some(t0_ms + 3_600_000)),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("codex_vm:c_t5"),
                quota_util_5h_pct: Some(0.0),
                quota_util_7d_pct: Some(10.0),
                ..Default::default()
            },
        ],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let mk_pool_req = |rid: &str, pool_id: &str, model: &str, fam: ModelFamily, sid: &str| {
        let mut r = make_req(model, fam);
        r.request_id = CompactString::from(rid);
        r.origin_pool_id = CompactString::from(pool_id);
        r.controller_epoch = CompactString::const_new("ep_web_cfg");
        r.session_id = CompactString::from(sid);
        r.no_queue = true;
        r.api_key_scope = ApiKeyScope {
            api_key_id: CompactString::const_new("k_cfg"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::from(pool_id)),
            allowed_pool_ids: vec![CompactString::from(pool_id)],
            ..Default::default()
        };
        r
    };

    // 1. With Web limit=100% & critical_band=5% (drain line 95%), 86% 5h and 91% 7d MUST NOT sink.
    let live = eng.live_snapshot();
    let ant = live.main_pools.get(&MainPoolKind::Anthropic).unwrap();
    assert_eq!(ant.unrestricted_count, 3);
    assert_eq!(ant.restricted_count, 0);
    assert_eq!(ant.nodes[0].node_key, "claude_vm:p_t10");
    assert_eq!(ant.nodes[0].sub_bucket, 0);
    assert_eq!(ant.nodes[1].node_key, "claude_vm:m_t6");
    assert_eq!(ant.nodes[1].sub_bucket, 0);

    let r1 = eng
        .acquire(mk_pool_req(
            "c1",
            "__virtual_claude__",
            "claude-sonnet-4-6",
            ModelFamily::Claude,
            "s1",
        ))
        .await
        .unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:p_t10");
    assert_eq!(r1.explain.order[0].sub_bucket, 0);
    assert_eq!(r1.explain.order[1].sub_bucket, 0);
    eng.release(ReleaseRequest {
        lease_id: r1.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: Some(200),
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

    // 2. Codex at 91% 7d with codex_quota=100% stays unrestricted (including lock-free fast path).
    let oai = live.main_pools.get(&MainPoolKind::Openai).unwrap();
    assert_eq!(oai.unrestricted_count, 2);
    assert_eq!(oai.restricted_count, 0);
    assert_eq!(oai.nodes[0].node_key, "codex_vm:c_t9");
    assert_eq!(oai.nodes[0].sub_bucket, 0);
    let ro = eng
        .acquire(mk_pool_req(
            "o1",
            "__virtual_codex__",
            "gpt-5.4",
            ModelFamily::Openai,
            "so1",
        ))
        .await
        .unwrap();
    assert_eq!(ro.selected_node.node_key, "codex_vm:c_t9");
    assert_eq!(ro.explain.order[0].sub_bucket, 0);
    eng.release(ReleaseRequest {
        lease_id: ro.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: Some(200),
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

    // 3. Crossing configured draining band (95% >= 100%-5%) soft-sinks p_t10 with sub_bucket=1,
    //    while m_t6 at 91% stays unrestricted and wins over p_t3.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:p_t10"),
            quota_util_5h_pct: Some(95.0),
            ..Default::default()
        }],
    });
    let r2 = eng
        .acquire(mk_pool_req(
            "c2",
            "__virtual_claude__",
            "claude-sonnet-4-6",
            ModelFamily::Claude,
            "s2",
        ))
        .await
        .unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:m_t6");
    let ord_t10 = r2
        .explain
        .order
        .iter()
        .find(|e| e.node == "claude_vm:p_t10")
        .unwrap();
    assert_eq!(ord_t10.sub_bucket, 1);

    // 4. Short 429 on m_t6 at 91% (< 95% drain line) must NOT escalate to node cooldown via hardcoded 90%.
    eng.release(ReleaseRequest {
        lease_id: r2.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: Some("burst".to_owned()),
        retry_after_sec: Some(1),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    let live_after_91 = eng.live_snapshot();
    let m_node_91 = live_after_91
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:m_t6")
        .unwrap();
    assert_eq!(
        m_node_91.node_cooldown_until_ms, 0,
        "91% < configured 95% drain line must only soft-sink, not escalate to node cooldown"
    );
    assert_eq!(
        m_node_91.active_model_cooldowns, 0,
        "91% < configured 95% drain line must only soft-sink, not escalate to model cooldown"
    );

    // Short 429 on m_t6 at 95% (inside configured drain line) DOES escalate to node cooldown.
    let mut r_pin_m = mk_pool_req(
        "cm_pin",
        "__virtual_claude__",
        "claude-sonnet-4-6",
        ModelFamily::Claude,
        "sm_pin",
    );
    r_pin_m.is_admin_diagnostic = true;
    r_pin_m.pin_node_key = Some(CompactString::const_new("claude_vm:m_t6"));
    let lm = eng.acquire(r_pin_m).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: lm.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: Some("near_limit".to_owned()),
        retry_after_sec: Some(1),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: Some(QuotaHeaders {
            quota_util_5h_pct: None,
            quota_util_7d_pct: Some(95.0),
            resets_at_ms: None,
            ..Default::default()
        }),
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    let live_after_95 = eng.live_snapshot();
    let m_node_95 = live_after_95
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:m_t6")
        .unwrap();
    assert_eq!(
        m_node_95.active_model_cooldowns, 1,
        "95% >= configured 95% drain line must escalate short 429 to cooldown"
    );

    // 5. sync_config alone (WITHOUT new telemetry) must clear stale quota_override_live_authoritative
    //    so per-slot `block_on_5h: false` takes effect immediately for both admission & 429 cooldown.
    let sync_res = eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: build_snapshot(
            2,
            policy.clone(),
            Some(NodeQuotaOverride {
                block_on_5h: Some(false),
                ..Default::default()
            }),
        ),
    });
    assert!(sync_res.applied);
    let r3 = eng
        .acquire(mk_pool_req(
            "c3",
            "__virtual_claude__",
            "claude-sonnet-4-6",
            ModelFamily::Claude,
            "s3",
        ))
        .await
        .unwrap();
    assert_eq!(r3.selected_node.node_key, "claude_vm:p_t10");
    assert_eq!(r3.explain.order[0].sub_bucket, 0);
    eng.release(ReleaseRequest {
        lease_id: r3.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: Some("burst_override_off".to_owned()),
        retry_after_sec: Some(1),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    let p10_live = eng
        .live_snapshot()
        .nodes
        .into_iter()
        .find(|n| n.node_key == "claude_vm:p_t10")
        .unwrap();
    assert_eq!(
        p10_live.node_cooldown_until_ms, 0,
        "block_on_5h=false override must prevent 429 node cooldown escalation from 5h util"
    );
    assert_eq!(
        p10_live.active_model_cooldowns, 0,
        "block_on_5h=false override must prevent 429 model cooldown escalation from 5h util"
    );

    // 6. Lowered Web limit (<85%): limit_7d=0.70, critical_band=0.05 -> 68% reports sub_bucket=1.
    let mut low_policy = policy;
    low_policy.tiers.pro.limit_7d = 0.70;
    eng.sync_config(ConfigSyncRequest {
        config_version: 3,
        config_snapshot: build_snapshot(3, low_policy, None),
    });
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:p_t3"),
            quota_util_7d_pct: Some(68.0),
            ..Default::default()
        }],
    });
    let live_low = eng.live_snapshot();
    let p3_rank = live_low
        .main_pools
        .get(&MainPoolKind::Anthropic)
        .unwrap()
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:p_t3")
        .unwrap();
    assert!(p3_rank.restricted);
    assert_eq!(p3_rank.sub_bucket, 1);
}

#[tokio::test]
async fn per_slot_concurrency_and_rpm_exceed_tier_defaults_without_clamping() {
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::*;

    let clk = Arc::new(ManualClock::new(1_760_000_000_000));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clk);

    let mut vm = BackendNodeConfig {
        node_key: CompactString::const_new("claude_vm:pro_boost"),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::const_new("pro_boost"),
        provider: Provider::Anthropic,
        protocol: Some(CompactString::const_new("anthropic")),
        owner_id: Some(CompactString::const_new("__platform__")),
        plan_tier: Some(CompactString::const_new("pro")),
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 5,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            sticky_overflow: 0,
            max_concurrency: 3,
            max_sessions: 10,
            max_primary_sessions: None,
            max_subagents_per_session: None,
            max_rpm: None, // explicit unlimited (`0`) override on slot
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
    let mut policy = AnthropicQuotaPolicy::default();
    policy.tiers.pro.max_concurrency = 1;
    policy.tiers.pro.max_rpm = 1;

    let build_snap =
        |version: u64, node: BackendNodeConfig, pol: AnthropicQuotaPolicy| ConfigSnapshot {
            config_version: version,
            anthropic_quota: Some(pol),
            pools: vec![PoolConfig {
                id: CompactString::const_new("p_cap"),
                provider_scope: ProviderScope::Anthropic,
                queue_wait_ms: 0,
                session_busy_wait_ms: 0,
                members: vec![PoolMemberConfig {
                    node_key: node.node_key.clone(),
                    node_type: NodeType::ClaudeVm,
                    node_id: node.node_id.clone(),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                ..Default::default()
            }],
            nodes: vec![node],
            ..Default::default()
        };

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_cap"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: build_snap(1, vm.clone(), policy.clone()),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let mk_req = |rid: &str, sid: &str| AcquireRequest {
        request_id: CompactString::from(rid),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep_cap"),
        min_config_version: 0,
        origin_pool_id: CompactString::const_new("p_cap"),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("master"),
            pool_binding_mode: PoolBindingMode::LegacyScope,
            default_pool_id: Some(CompactString::const_new("p_cap")),
            allowed_pool_ids: vec![CompactString::const_new("p_cap")],
            ..Default::default()
        },
        model: CompactString::const_new("claude-sonnet-4-6"),
        model_family: ModelFamily::Claude,
        protocol: CompactString::const_new("anthropic"),
        machine_id: None,
        session_id: CompactString::from(sid),
        raw_session_id: None,
        legacy_session_id: None,
        session_id_source: Some(CompactString::const_new("header")),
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

    // Acquire 3 concurrent requests (> tier max_concurrency=1 and > tier max_rpm=1).
    let l1 = eng.acquire(mk_req("r1", "s1")).await.expect("seat 1");
    let l2 = eng
        .acquire(mk_req("r2", "s2"))
        .await
        .expect("seat 2 must not be clamped by tier max_concurrency=1 / max_rpm=1");
    let l3 = eng
        .acquire(mk_req("r3", "s3"))
        .await
        .expect("seat 3 must honor slot max_concurrency=3 and unlimited max_rpm");
    assert!(eng.acquire(mk_req("r4", "s4")).await.is_err());

    for lease in [l1, l2, l3] {
        eng.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Ok,
            http_status: Some(200),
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

    // Explicit finite per-slot max_rpm=5 (> tier max_rpm=1) must also be honored.
    vm.capacity.max_rpm = Some(5);
    eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: build_snap(2, vm, policy),
    });
    let l4 = eng
        .acquire(mk_req("r5", "s5"))
        .await
        .expect("4th rpm must succeed under slot max_rpm=5");
    let l5 = eng
        .acquire(mk_req("r6", "s6"))
        .await
        .expect("5th rpm must succeed under slot max_rpm=5");
    assert!(
        eng.acquire(mk_req("r7", "s7")).await.is_err(),
        "6th rpm must enforce slot max_rpm=5"
    );
    for lease in [l4, l5] {
        eng.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Ok,
            http_status: Some(200),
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
}

#[test]
fn codex_vm_honors_per_node_quota_override_limits_and_block_flags() {
    let policy = CodexQuotaPolicy {
        new_session_ratio: 0.0,
        daily_session_limit: 0,
        daily_image_limit: 0,
        limit_5h: 0.90,
        limit_7d: 0.95,
        account_max_concurrency: 0,
        prefill_guard: Default::default(),
    };
    let mut node = codex_node("c_ov", None, None);
    node.quota_override = Some(scheduler_proto::NodeQuotaOverride {
        fable_plan_eligible: None,
        limit_5h: Some(0.60),
        limit_7d: Some(0.95),
        block_on_5h: Some(true),
        block_on_7d: Some(true),
        weekly_split: None,
        daily_session_limit: None,
        daily_image_limit: None,
    });
    let pool = pool_with(node.clone());
    let snap = IndexedSnapshot::from_config(ConfigSnapshot {
        config_version: 1,
        pools: vec![pool.clone()],
        nodes: vec![node],
        codex_quota: policy,
        ..Default::default()
    });
    let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
    let rt = Arc::new(NodeRuntimeState::new());
    rt.apply_telemetry_synced(&NodeTelemetryUpdate {
        node_key: NodeKey::from("codex_vm:c_ov"),
        quota_util_5h_pct: Some(65.0),
        quota_util_7d_pct: Some(20.0),
        ..Default::default()
    });
    nodes.insert(NodeKey::from("codex_vm:c_ov"), Arc::clone(&rt));

    let req = AcquireRequest {
        request_id: CompactString::const_new("r_ov"),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep"),
        min_config_version: 1,
        origin_pool_id: pool.id.clone(),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope::default(),
        model: CompactString::const_new("gpt-5.3-codex"),
        model_family: ModelFamily::Openai,
        protocol: CompactString::const_new("openai"),
        machine_id: None,
        session_id: CompactString::const_new("s_ov"),
        raw_session_id: None,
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
    };

    // 65% >= override limit_5h (60%) must exclude node even though global limit_5h is 90%.
    let (admitted, excluded) = filter_members(&snap, &pool, &req, &nodes, 1_000_000);
    assert!(admitted.is_empty());
    assert_eq!(excluded.len(), 1);

    // Live telemetry override setting block_on_5h=false must re-admit the node while 7d < 95%.
    rt.apply_telemetry_synced(&NodeTelemetryUpdate {
        node_key: NodeKey::from("codex_vm:c_ov"),
        quota_override: Some(Some(scheduler_proto::NodeQuotaOverride {
            fable_plan_eligible: None,
            limit_5h: Some(0.60),
            limit_7d: Some(0.95),
            block_on_5h: Some(false),
            block_on_7d: Some(true),
            weekly_split: None,
            daily_session_limit: None,
            daily_image_limit: None,
        })),
        ..Default::default()
    });
    let (admitted_relaxed, excluded_relaxed) =
        filter_members(&snap, &pool, &req, &nodes, 1_000_000);
    assert_eq!(admitted_relaxed.len(), 1);
    assert!(excluded_relaxed.is_empty());
}

#[tokio::test]
async fn anthropic_exhaustion_guard_applies_even_when_block_on_5h_and_7d_are_disabled() {
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::*;
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut policy = AnthropicQuotaPolicy::default();
    policy.quota.block_on_5h = false;
    policy.quota.block_on_7d = false;
    policy.quota.exhaustion_guard = true;
    policy.quota.exhaustion_guard_new_session = 0.85;
    policy.quota.exhaustion_guard_stop = 0.95;

    let vm = BackendNodeConfig {
        node_key: CompactString::const_new("claude_vm:eg1"),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::const_new("eg1"),
        provider: Provider::Anthropic,
        protocol: Some(CompactString::const_new("anthropic")),
        owner_id: None,
        plan_tier: Some(CompactString::const_new("max")),
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 5,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            sticky_overflow: 0,
            max_concurrency: 4,
            max_sessions: 4,
            max_primary_sessions: None,
            max_subagents_per_session: None,
            max_rpm: None,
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
    let pool = PoolConfig {
        id: CompactString::const_new("p_eg"),
        provider_scope: ProviderScope::Anthropic,
        queue_wait_ms: 0,
        members: vec![PoolMemberConfig {
            node_key: vm.node_key.clone(),
            node_type: NodeType::ClaudeVm,
            node_id: vm.node_id.clone(),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 1,
        }],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_eg"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![vm],
            codex_quota: CodexQuotaPolicy::default(),
            anthropic_quota: Some(policy),
            ..Default::default()
        },
        ..Default::default()
    });

    let mk_req = |rid: &str, sid: &str, continuing: bool| AcquireRequest {
        request_id: CompactString::from(rid),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("e1"),
        min_config_version: 1,
        origin_pool_id: CompactString::const_new("p_eg"),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("k1"),
            pool_binding_mode: PoolBindingMode::LegacyScope,
            ..Default::default()
        },
        model: CompactString::const_new("claude-sonnet-4-6"),
        model_family: ModelFamily::Claude,
        protocol: CompactString::const_new("anthropic"),
        machine_id: None,
        session_id: CompactString::from(sid),
        raw_session_id: None,
        legacy_session_id: None,
        session_id_source: Some(CompactString::const_new("metadata")),
        parent_session_id: None,
        is_ephemeral_probe: false,
        no_queue: true,
        is_admin_diagnostic: false,
        pin_node_key: None,
        exclude_nodes: vec![],
        transient_tried_nodes: vec![],
        is_tool_continuation: false,
        keep_pin_on_model_gate: false,
        model_gated_node_keys: vec![],
        skip_session_gate: false,
        session_affinity_first: true,
        continuing_node_keys: if continuing {
            vec![CompactString::const_new("claude_vm:eg1")]
        } else {
            vec![]
        },
        quota_group: None,
        is_large_cold: false,
        estimated_uncached_tokens: None,
        is_fable_model: false,
        model_group: None,
        bypass_model_group_quota: false,
        ..Default::default()
    };

    // 87% 7d >= 85% exhaustion_guard_new_session: new sessions blocked, continuing session allowed
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:eg1"),
            quota_util_5h_pct: Some(10.0),
            quota_util_7d_pct: Some(87.0),
            ..Default::default()
        }],
    });
    assert!(
        eng.acquire(mk_req("r_new", "s_new", false)).await.is_err(),
        "exhaustion_guard_new_session must block new sessions even when block_on_7d=false"
    );
    let cont = eng
        .acquire(mk_req("r_cont", "s_cont", true))
        .await
        .expect("continuing session remains allowed below stop_line");
    eng.release(ReleaseRequest {
        lease_id: cont.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: Some(200),
        ..Default::default()
    });

    // 96% 5h >= 95% exhaustion_guard_stop: even continuing sessions are stopped
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:eg1"),
            quota_util_5h_pct: Some(96.0),
            quota_util_7d_pct: Some(10.0),
            ..Default::default()
        }],
    });
    assert!(
        eng.acquire(mk_req("r_stop", "s_cont", true)).await.is_err(),
        "exhaustion_guard_stop must block all requests even when block_on_5h=false"
    );
}

#[tokio::test]
async fn claude_family_never_admits_gemini_env_even_in_google_only_pool() {
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::*;

    let g1 = BackendNodeConfig {
        node_key: CompactString::const_new("gemini_env:g1"),
        node_type: NodeType::GeminiEnv,
        node_id: CompactString::const_new("g1"),
        provider: Provider::Google,
        protocol: Some(CompactString::const_new("google")),
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 5,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            sticky_overflow: 0,
            max_concurrency: 4,
            max_sessions: 4,
            max_primary_sessions: None,
            max_subagents_per_session: None,
            max_rpm: None,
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
    let m1 = PoolMemberConfig {
        node_key: g1.node_key.clone(),
        node_type: NodeType::GeminiEnv,
        node_id: g1.node_id.clone(),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: None,
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: 0,
    };
    let pool = PoolConfig {
        id: CompactString::const_new("__virtual_gemini__"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 0,
        members: vec![m1],
        ..Default::default()
    };

    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_g"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![g1],
            ..Default::default()
        },
        initial_telemetry: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("gemini_env:g1"),
            schedulable: Some(true),
            proxy_ready: Some(true),
            crag_license_ok: Some(true),
            ..Default::default()
        }],
        ..Default::default()
    });

    let mk_req = |rid: &str, model: &str, family: ModelFamily, sid: &str| AcquireRequest {
        request_id: CompactString::from(rid),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep_g"),
        min_config_version: 1,
        origin_pool_id: CompactString::const_new("__virtual_gemini__"),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("k1"),
            pool_binding_mode: PoolBindingMode::LegacyScope,
            allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
            ..Default::default()
        },
        model: CompactString::from(model),
        model_family: family,
        protocol: CompactString::const_new("anthropic"),
        machine_id: None,
        session_id: CompactString::from(sid),
        raw_session_id: None,
        legacy_session_id: None,
        session_id_source: Some(CompactString::const_new("metadata")),
        parent_session_id: None,
        is_ephemeral_probe: false,
        no_queue: true,
        is_admin_diagnostic: false,
        pin_node_key: None,
        exclude_nodes: vec![],
        transient_tried_nodes: vec![],
        is_tool_continuation: false,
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

    let bare_claude = mk_req(
        "req_bare_claude_in_gpool",
        "claude-sonnet-4-6",
        ModelFamily::Claude,
        "sess_c",
    );
    let err = eng
        .acquire(bare_claude)
        .await
        .expect_err("ModelFamily::Claude must never admit GeminiEnv");
    match err {
        ScheduleError::PoolExhausted { explain, .. } => {
            assert!(
                explain.excluded.iter().any(|e| {
                    e.node == "gemini_env:g1" && e.reason == ExcludeReason::CapabilityMismatch
                }),
                "expected CapabilityMismatch exclusion, got {:?}",
                explain.excluded
            );
        }
        other => panic!("expected PoolExhausted, got {other:?}"),
    }

    let anti_claude = mk_req(
        "req_anti_claude_in_gpool",
        "anti-claude-sonnet-4-6",
        ModelFamily::Gemini,
        "sess_a",
    );
    let lease = eng
        .acquire(anti_claude)
        .await
        .expect("anti-claude-* with ModelFamily::Gemini must admit GeminiEnv");
    assert_eq!(lease.selected_node.node_key, "gemini_env:g1");
}

#[test]
fn codex_new_session_gate_respects_own_pin_and_hard_stop() {
    use scheduler_core::admission::filter_members_for;
    let node = codex_node("continuation", None, None);
    let snap = IndexedSnapshot::from_config(ConfigSnapshot {
        config_version: 1,
        codex_quota: CodexQuotaPolicy {
            new_session_ratio: 0.9,
            daily_session_limit: 0,
            daily_image_limit: 0,
            limit_5h: 1.0,
            limit_7d: 1.0,
            account_max_concurrency: 0,
            prefill_guard: Default::default(),
        },
        pools: vec![pool_with(node.clone())],
        nodes: vec![node.clone()],
        ..Default::default()
    });
    let req = make_req("gpt-5.1-codex", ModelFamily::Openai);
    let nodes = DashMap::new();
    let peer = NodeKey::from("codex_vm:other");
    for (u5, u7, fresh, known) in [
        (89., 89., 1, 1),
        (90., 0., 0, 1),
        (5., 99., 0, 1),
        (100., 90., 0, 0),
        (0., 100., 0, 0),
    ] {
        seed_node(
            &nodes,
            &node.node_key,
            NodeTelemetryUpdate {
                node_key: node.node_key.clone(),
                quota_util_5h_pct: Some(u5),
                quota_util_7d_pct: Some(u7),
                ..Default::default()
            },
        );
        for (pin, want) in [
            (None, fresh),
            (Some(&peer), fresh),
            (Some(&node.node_key), known),
        ] {
            let (ok, no) =
                filter_members_for(&snap, &snap.raw.pools[0], &req, &nodes, 1000, pin, None);
            assert_eq!(ok.len(), want, "5h={u5} week={u7} pin={pin:?} {no:?}");
            if want == 0 && known == 1 {
                assert_eq!(no[0].detail, "codex_quota_new_session");
            }
        }
    }

    seed_node(
        &nodes,
        &node.node_key,
        NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            quota_util_5h_pct: Some(99.),
            quota_util_7d_pct: Some(92.),
            quota_reset_5h_at_ms: Some(Some(1000)),
            quota_reset_7d_at_ms: Some(Some(1100)),
            ..Default::default()
        },
    );
    use scheduler_core::admission::filter_members_detailed_with_recovery_window;
    let classify = |pin| {
        filter_members_detailed_with_recovery_window(
            &snap,
            &snap.raw.pools[0],
            &req,
            &nodes,
            None,
            None,
            1000,
            pin,
            pin,
            None,
            0,
            true,
            None,
        )
    };
    assert_eq!(classify(None).2, Some(1100));
    {
        let rt = nodes.get(&node.node_key).unwrap();
        let mut st = rt.inner.lock();
        st.node_cooldown_until_ms = 5000;
        st.node_cooldown_reason = Some("rate_limit_429".into());
    }
    assert!(classify(None).0.is_empty());
    assert!(classify(Some(&node.node_key)).0[0].is_probe_one);
    nodes
        .get(&node.node_key)
        .unwrap()
        .inner
        .lock()
        .node_cooldown_until_ms = 0;
    for (now, want) in [(1000, 0), (1100, 1)] {
        let (ok, no) = filter_members_for(&snap, &snap.raw.pools[0], &req, &nodes, now, None, None);
        assert_eq!(ok.len(), want, "now={now} {no:?}");
    }
}

#[tokio::test]
async fn codex_spent_week_blocks_pinned_tests_and_images_until_reset() {
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::{
        BootstrapRequest, ConfigSyncRequest, RestrictReason, Role, ScheduleError,
        TelemetryBatchRequest, TelemetrySource,
    };

    let now = 1_780_400_000_000;
    let clock = Arc::new(ManualClock::new(now));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let mut node = codex_node("weekly", None, None);
    node.account_session_key = Some("openai:weekly".into());
    let key = node.node_key.clone();
    let config = |version| ConfigSnapshot {
        config_version: version,
        pools: vec![pool_with(node.clone())],
        nodes: vec![node.clone()],
        codex_grant_versions: [(key.clone(), version)].into(),
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "ep1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: config(1),
        initial_telemetry: vec![NodeTelemetryUpdate {
            node_key: key.clone(),
            quota_util_7d_pct: Some(100.0),
            quota_reset_7d_at_ms: Some(Some(now + 60_000)),
            ..Default::default()
        }],
        ..Default::default()
    });
    let live = &engine.live_snapshot().nodes[0];
    assert!(
        live.restrict_reasons
            .contains(&RestrictReason::Quota7dExhausted)
    );
    assert_eq!(live.restriction_until_ms, Some(now + 60_000));

    let mut req = make_req("gpt-5.4", ModelFamily::Openai);
    req.api_key_scope.allowed_pool_ids = vec![req.origin_pool_id.clone()];
    req.api_key_scope.default_pool_id = Some(req.origin_pool_id.clone());
    req.no_queue = true;
    engine.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: config(2),
    });
    engine.update_telemetry_from_at(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: key.clone(),
                quota_official_probe: Some(true),
                quota_sampled_at_ms: Some(now),
                quota_util_5h_pct: Some(5.0),
                quota_reset_7d_at_ms: Some(Some(now + 90_000)),
                ..Default::default()
            }],
        },
        now,
        &engine.config_snapshot().codex_grant(&key).unwrap(),
    );
    assert_eq!(
        engine.live_snapshot().nodes[0].restriction_until_ms,
        Some(now + 60_000)
    );
    assert!(matches!(
        engine.acquire(req.clone()).await,
        Err(ScheduleError::PoolExhausted { .. })
    ));
    req.protocol = "openai.images".into();
    assert!(matches!(
        engine.acquire(req.clone()).await,
        Err(ScheduleError::PoolExhausted { .. })
    ));
    req.protocol = "openai.responses".into();
    req.is_admin_diagnostic = true;
    req.pin_node_key = Some(key);
    assert!(matches!(
        engine.acquire(req.clone()).await,
        Err(ScheduleError::NodeBusy { .. })
    ));

    clock.advance_ms(60_000);
    assert!(!engine.live_snapshot().nodes[0].restricted);
    engine.acquire(req).await.unwrap();
}

#[tokio::test]
async fn codex_daily_gate_scopes_counts_and_restores_committed_sessions() {
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::{
        BootstrapRequest, CommitRequest, DrainRequest, ReleaseOutcome, ReleaseRequest, Role,
    };
    let day = 1_765_065_600_000;
    let boot = |slot: &str, account: &str, now: u64, rows, limit| {
        let engine =
            SchedulerEngine::with_clock(EngineOptions::default(), Arc::new(ManualClock::new(now)));
        let mut node = codex_node(slot, None, None);
        node.account_session_key = Some(account.into());
        node.capacity.max_concurrency = if slot == "queue" { 1 } else { 8 };
        node.capacity.max_sessions = 8;
        engine.bootstrap(BootstrapRequest {
            controller_epoch: "ep1".into(),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![node.clone()],
                pools: vec![pool_with(node)],
                codex_quota: CodexQuotaPolicy {
                    daily_session_limit: limit,
                    ..Default::default()
                },
                ..Default::default()
            },
            daily_session_creations: rows,
            ..Default::default()
        });
        engine
    };
    let request = |key: &str, sid: &str, source: &str| {
        let mut req = make_req("gpt-5.1-codex", ModelFamily::Openai);
        req.request_id = format!("r-{key}-{sid}").into();
        req.session_id = sid.into();
        req.session_id_source = Some(source.into());
        req.api_key_scope.api_key_id = key.into();
        req.api_key_scope.allowed_pool_ids = vec![req.origin_pool_id.clone()];
        req.api_key_scope.default_pool_id = Some(req.origin_pool_id.clone());
        req.no_queue = true;
        req
    };
    let finish = |e: &SchedulerEngine, id: CompactString, commit: bool| {
        if commit {
            e.commit(CommitRequest {
                lease_id: id.clone(),
            });
        }
        e.release(ReleaseRequest {
            lease_id: id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    };
    let drain = |e: &SchedulerEngine| {
        e.drain_persistence(DrainRequest {
            max_items: 100,
            ack_batch_id: None,
            ack_only: false,
        })
        .unwrap()
        .daily_session_creations
    };
    let e = boot("one", "openai:a", day, vec![], 1);
    for source in ["generated_random", "derived_first_turn", "derived_digest"] {
        let a = e.acquire(request("alpha", source, source)).await.unwrap();
        finish(&e, a.lease_id, true);
    }
    let a = e
        .acquire(request("alpha", "cancelled", "explicit"))
        .await
        .unwrap();
    assert!(
        e.acquire(request("alpha", "racing", "explicit"))
            .await
            .is_err()
    );
    finish(&e, a.lease_id, false);
    let b = e
        .acquire(request("alpha", "shared", "explicit"))
        .await
        .unwrap();
    finish(&e, b.lease_id, true);
    let rows = drain(&e);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].platform.as_str(), "openai");
    assert_eq!(rows[0].account_key.as_str(), "openai:a");
    assert!(!rows[0].session_id.contains("shared"));
    let same = boot("two", "openai:a", day + 1000, rows.clone(), 1);
    assert!(
        same.acquire(request("beta", "shared", "explicit"))
            .await
            .is_err()
    );
    assert!(
        same.acquire(request("alpha", "fresh", "explicit"))
            .await
            .is_err()
    );
    let resume = same
        .acquire(request("alpha", "shared", "explicit"))
        .await
        .unwrap();
    finish(&same, resume.lease_id, true);
    // #4716: a Codex child thread is charged to its root, so a full account still
    // admits it while the root continues there, and it never adds a daily row.
    let mut child = request("alpha", "shared-child", "subagent");
    child.parent_session_id = Some("shared".into());
    let child = same.acquire(child).await.unwrap();
    finish(&same, child.lease_id, true);
    assert!(drain(&same).is_empty());
    // A child whose declared root the server cannot verify is an ordinary new session.
    let orphan = || {
        let mut req = request("alpha", "orphan-child", "subagent");
        req.parent_session_id = Some("unknown-root".into());
        req
    };
    assert!(same.acquire(orphan()).await.is_err());
    let spare = boot("two", "openai:c", day + 1000, vec![], 1);
    let counted = spare.acquire(orphan()).await.unwrap();
    finish(&spare, counted.lease_id, true);
    let orphan_rows = drain(&spare);
    assert_eq!(orphan_rows.len(), 1);
    // After a cold restore that child continues on its own entry on the full account.
    let restored = boot("two", "openai:c", day + 2000, orphan_rows, 1);
    let resumed = restored.acquire(orphan()).await.unwrap();
    finish(&restored, resumed.lease_id, true);
    assert!(drain(&restored).is_empty());
    let other = boot("two", "openai:b", day + 1000, rows.clone(), 1);
    assert!(
        other
            .acquire(request("alpha", "fresh", "explicit"))
            .await
            .is_ok()
    );
    let queued = boot("queue", "openai:a", day + 86_400_000, rows.clone(), 1);
    let blocker = queued
        .acquire(request("alpha", "busy", "generated_random"))
        .await
        .unwrap();
    let mut resume = request("alpha", "shared", "explicit");
    resume.no_queue = false;
    let pending = queued.acquire(resume);
    tokio::pin!(pending);
    tokio::select! {
        result = &mut pending => panic!("continuation did not wait: {result:?}"),
        _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
    }
    finish(&queued, blocker.lease_id, false);
    let resumed = tokio::time::timeout(std::time::Duration::from_secs(1), pending)
        .await
        .unwrap()
        .unwrap();
    finish(&queued, resumed.lease_id, true);
    assert!(drain(&queued).is_empty());
    assert!(
        queued
            .acquire(request("alpha", "after-queue", "explicit"))
            .await
            .is_ok()
    );
    let next = boot("two", "openai:a", day + 86_400_000, rows.clone(), 1);
    let old = next
        .acquire(request("alpha", "shared", "explicit"))
        .await
        .unwrap();
    finish(&next, old.lease_id, true);
    assert!(
        next.acquire(request("alpha", "fresh", "explicit"))
            .await
            .is_ok()
    );
    let off = boot("two", "openai:a", day + 1000, rows, 0);
    let new = off
        .acquire(request("alpha", "new", "explicit"))
        .await
        .unwrap();
    finish(&off, new.lease_id, true);
    assert!(drain(&off).is_empty());
}

#[tokio::test]
async fn only_codex_subagents_share_an_online_parents_daily_entry() {
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::{
        AnthropicQuotaPolicy, BootstrapRequest, CommitRequest, DrainRequest, ExcludeReason,
        NodeQuotaOverride, ReleaseOutcome, ReleaseRequest, Role, ScheduleError,
    };

    let mut results = Vec::new();
    for (family, source) in [
        (ModelFamily::Claude, "subagent"),
        (ModelFamily::Openai, "explicit"),
        (ModelFamily::Openai, "subagent"),
    ] {
        let (mut node, model) = if family == ModelFamily::Claude {
            let mut node = claude_node("one");
            node.plan_tier = Some("max".into());
            node.quota_override = Some(NodeQuotaOverride {
                daily_session_limit: Some(2),
                ..Default::default()
            });
            (node, "claude-sonnet-4-6")
        } else {
            let mut node = codex_node("one", None, None);
            node.account_session_key = Some("openai:a".into());
            (node, "gpt-5.1-codex")
        };
        node.capacity.max_concurrency = 8;
        node.capacity.max_sessions = 8;
        let mut policy = AnthropicQuotaPolicy::default();
        policy.quota.daily_session_gate.enabled = true;
        policy.quota.daily_session_gate.reset_timezone = "UTC".into();
        let engine = SchedulerEngine::with_clock(
            EngineOptions::default(),
            Arc::new(ManualClock::new(1_765_065_600_000)),
        );
        engine.bootstrap(BootstrapRequest {
            controller_epoch: "ep1".into(),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![node.clone()],
                pools: vec![pool_with(node)],
                anthropic_quota: Some(policy),
                codex_quota: CodexQuotaPolicy {
                    daily_session_limit: 2,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        });
        let request = |sid: &str, source: &str| {
            let mut req = make_req(model, family);
            req.request_id = format!("r-{sid}").into();
            req.session_id = sid.into();
            req.session_id_source = Some(source.into());
            req.api_key_scope.api_key_id = "alpha".into();
            req.api_key_scope.allowed_pool_ids = vec![req.origin_pool_id.clone()];
            req.api_key_scope.default_pool_id = Some(req.origin_pool_id.clone());
            req.no_queue = true;
            req
        };
        // Keep P online while Q enters with one daily slot still free.
        let root = engine.acquire(request("P", "explicit")).await.unwrap();
        engine.commit(CommitRequest {
            lease_id: root.lease_id,
        });
        let mut child = request("Q", source);
        child.parent_session_id = Some("P".into());
        let child = engine.acquire(child).await.unwrap();
        engine.commit(CommitRequest {
            lease_id: child.lease_id.clone(),
        });
        engine.release(ReleaseRequest {
            lease_id: child.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
        let rows = engine
            .drain_persistence(DrainRequest {
                max_items: 100,
                ack_batch_id: None,
                ack_only: false,
            })
            .unwrap()
            .daily_session_creations;
        let third_allowed = match engine.acquire(request("R", "explicit")).await {
            Ok(_) => true,
            Err(ScheduleError::PoolExhausted { explain, .. }) => {
                assert!(explain.excluded.iter().any(|e| {
                    e.reason == ExcludeReason::NewSessionBlocked
                        && e.detail == "daily_session_limit"
                }));
                false
            }
            Err(err) => panic!("unexpected rejection for {family:?}/{source}: {err:?}"),
        };
        results.push((family, source, rows.len(), third_allowed));
    }
    assert_eq!(
        results,
        [
            (ModelFamily::Claude, "subagent", 2, false),
            (ModelFamily::Openai, "explicit", 2, false),
            (ModelFamily::Openai, "subagent", 1, true),
        ]
    );
}

#[tokio::test]
async fn codex_child_of_an_online_root_without_daily_entry_is_admitted_on_a_full_account() {
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::{BootstrapRequest, CommitRequest, ConfigSyncRequest, DrainRequest, Role};
    let snapshot = |version: u64, limit: u32| {
        let mut node = codex_node("one", None, None);
        node.account_session_key = Some("openai:a".into());
        node.capacity.max_concurrency = 8;
        node.capacity.max_sessions = 8;
        ConfigSnapshot {
            config_version: version,
            nodes: vec![node.clone()],
            pools: vec![pool_with(node)],
            codex_quota: CodexQuotaPolicy {
                daily_session_limit: limit,
                ..Default::default()
            },
            ..Default::default()
        }
    };
    let engine = SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::new(ManualClock::new(1_765_065_600_000)),
    );
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "ep1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snapshot(1, 0),
        ..Default::default()
    });
    let request = |sid: &str, parent: Option<&str>| {
        let mut req = make_req("gpt-5.1-codex", ModelFamily::Openai);
        req.request_id = format!("r-{sid}").into();
        req.session_id = sid.into();
        req.session_id_source = Some(
            if parent.is_some() {
                "subagent"
            } else {
                "explicit"
            }
            .into(),
        );
        req.parent_session_id = parent.map(Into::into);
        req.api_key_scope.api_key_id = "alpha".into();
        req.api_key_scope.allowed_pool_ids = vec![req.origin_pool_id.clone()];
        req.api_key_scope.default_pool_id = Some(req.origin_pool_id.clone());
        req.no_queue = true;
        req
    };
    // The root started while the limit was off, so it has no daily entry; it stays online.
    let root = engine.acquire(request("root", None)).await.unwrap();
    engine.commit(CommitRequest {
        lease_id: root.lease_id,
    });
    assert!(
        engine
            .sync_config(ConfigSyncRequest {
                config_version: 2,
                config_snapshot: snapshot(2, 1),
            })
            .applied
    );
    let other = engine.acquire(request("other", None)).await.unwrap();
    engine.commit(CommitRequest {
        lease_id: other.lease_id,
    });
    assert!(engine.acquire(request("fresh", None)).await.is_err());
    let child = engine
        .acquire(request("root-child", Some("root")))
        .await
        .unwrap();
    engine.commit(CommitRequest {
        lease_id: child.lease_id,
    });
    let rows = engine
        .drain_persistence(DrainRequest {
            max_items: 100,
            ack_batch_id: None,
            ack_only: false,
        })
        .unwrap()
        .daily_session_creations;
    assert_eq!(rows.len(), 1);
}

#[test]
fn pending_retry_keeps_its_reservation_if_the_first_attempt_rolls_back() {
    use scheduler_core::daily_gate::DailySessionLedger;
    let ledger = DailySessionLedger::new();
    let key = CompactString::from("openai:a");
    for lease in ["first", "retry"] {
        assert!(ledger.try_reserve(&key, 1, 0, &lease.into(), &"a".into(), false, "UTC", 1000));
    }
    ledger.rollback(&key, &"first".into());
    assert!(!ledger.try_reserve(&key, 1, 0, &"other".into(), &"b".into(), false, "UTC", 1000));
    ledger.rollback(&key, &"retry".into());
    assert!(ledger.try_reserve(&key, 1, 0, &"other".into(), &"b".into(), false, "UTC", 1000));
}

#[test]
fn verified_claude_read_is_local_to_the_continuing_account() {
    use scheduler_core::admission::filter_members_for;
    use scheduler_proto::{AnthropicQuotaPolicy, VerifiedQuotaRead};

    let mut node = claude_node("home");
    node.account_session_key = Some("account-a".into());
    let mut peer = claude_node("other");
    peer.account_session_key = Some("account-b".into());
    let mut pool = pool_with(node.clone());
    pool.members.push(pool_with(peer.clone()).members.remove(0));
    let snap = IndexedSnapshot::from_config(ConfigSnapshot {
        config_version: 1,
        anthropic_quota: Some(AnthropicQuotaPolicy::default()),
        pools: vec![pool.clone()],
        nodes: vec![node.clone(), peer.clone()],
        ..Default::default()
    });
    let nodes = DashMap::new();
    for n in [&node, &peer] {
        seed_node(
            &nodes,
            &n.node_key,
            NodeTelemetryUpdate {
                node_key: n.node_key.clone(),
                quota_util_5h_pct: Some(82.0),
                ..Default::default()
            },
        );
    }
    let mut req = make_req("claude-sonnet-4-6", ModelFamily::Claude);
    req.is_large_cold = true;
    req.estimated_uncached_tokens = Some(120_018);
    req.continuing_node_keys.push(peer.node_key.clone());
    let admitted = |req: &AcquireRequest, now, home: bool| {
        filter_members_for(
            &snap,
            &pool,
            req,
            &nodes,
            now,
            home.then_some(&node.node_key),
            None,
        )
        .0
        .into_iter()
        .map(|n| n.node_key)
        .collect::<Vec<_>>()
    };
    assert!(admitted(&req, 5000, true).is_empty());
    let read = VerifiedQuotaRead {
        node_key: node.node_key.clone(),
        account_id: "account-a".into(),
        expires_at_ms: 6000,
        uncached_tokens: 23,
    };
    req.verified_quota_read = Some(read.clone());
    assert_eq!(admitted(&req, 5000, true), vec![node.node_key.clone()]);
    assert!(admitted(&req, 6000, true).is_empty());
    assert!(admitted(&req, 5000, false).is_empty());
    for invalid in [
        VerifiedQuotaRead {
            account_id: "account-b".into(),
            ..read.clone()
        },
        VerifiedQuotaRead {
            uncached_tokens: 100_000,
            ..read.clone()
        },
        VerifiedQuotaRead {
            node_key: peer.node_key.clone(),
            ..read.clone()
        },
    ] {
        req.verified_quota_read = Some(invalid);
        assert!(admitted(&req, 5000, true).is_empty());
    }
    req.verified_quota_read = Some(read);
    req.origin_pool_id = "other-pool".into();
    assert!(admitted(&req, 5000, true).is_empty());
    req.origin_pool_id = pool.id.clone();
    seed_node(
        &nodes,
        &node.node_key,
        NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            quota_util_5h_pct: Some(99.0),
            ..Default::default()
        },
    );
    assert!(admitted(&req, 5000, true).is_empty());
}
