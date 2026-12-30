use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;

pub(super) fn node_cfg(
    key: &str,
    nt: NodeType,
    id: &str,
    provider: Provider,
    tier: u16,
    max_conc: u32,
    max_sess: u32,
) -> BackendNodeConfig {
    BackendNodeConfig {
        node_key: CompactString::from(key),
        node_type: nt,
        node_id: CompactString::from(id),
        provider,
        protocol: None,
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: tier,
        auto_weight_tier: None,
        sub_weight: 10,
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
        codex_trust_theta: None,
        codex_plan_kappa: None,
    }
}

pub(super) fn member_cfg(key: &str, nt: NodeType, id: &str, order: i32) -> PoolMemberConfig {
    PoolMemberConfig {
        node_key: CompactString::from(key),
        node_type: nt,
        node_id: CompactString::from(id),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: None,
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: order,
    }
}

pub(super) fn base_req(
    req_id: &str,
    pool_id: &str,
    model: &str,
    family: ModelFamily,
    sid: &str,
    mid: Option<&str>,
) -> AcquireRequest {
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
        model_family: family,
        protocol: CompactString::const_new("anthropic"),
        machine_id: mid.map(CompactString::from),
        session_id: CompactString::from(sid),
        raw_session_id: None,
        legacy_session_id: None,
        session_id_source: Some(CompactString::const_new("caller")),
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

pub(super) fn release_ok(engine: &SchedulerEngine, lease_id: &str) {
    engine.release(ReleaseRequest {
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
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
}

// ---------------------------------------------------------------------------------------------
// R7 sticky escape on the in-memory quality EWMA (design §4.2 / §12-3, sub2api thresholds).
// ---------------------------------------------------------------------------------------------

pub(super) fn release_ok_with_ttft(engine: &SchedulerEngine, lease_id: &str, ttft_ms: u64) {
    engine.release(ReleaseRequest {
        lease_id: CompactString::from(lease_id),
        outcome: ReleaseOutcome::Ok,
        ttft_ms: Some(ttft_ms),
        ..Default::default()
    });
}

pub(super) fn escape_pool(id: &str, nodes: &[(&str, &str)]) -> PoolConfig {
    PoolConfig {
        id: CompactString::from(id),
        unbound_idle_first_window_seconds: 0,
        slot_switch_enqueue_buffer_ms: 40,
        members: nodes
            .iter()
            .enumerate()
            .map(|(i, (key, nid))| member_cfg(key, NodeType::ClaudeVm, nid, i as i32 + 1))
            .collect(),
        ..Default::default()
    }
}

pub(super) fn escape_node(key: &str, id: &str, tier: u16) -> BackendNodeConfig {
    node_cfg(key, NodeType::ClaudeVm, id, Provider::Anthropic, tier, 4, 4)
}

pub(super) fn boot_escape_engine(
    pools: Vec<PoolConfig>,
    nodes: Vec<BackendNodeConfig>,
) -> SchedulerEngine {
    let eng = SchedulerEngine::new(EngineOptions::default());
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
