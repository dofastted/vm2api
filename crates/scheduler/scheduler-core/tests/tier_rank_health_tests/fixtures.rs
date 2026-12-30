use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;

pub(super) const BAN_T0: u64 = 1_800_000_000_000;

pub(super) fn node_cfg(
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
        codex_trust_theta: None,
        codex_plan_kappa: None,
    }
}

pub(super) fn member(key: &str, id: &str, role: MemberRole, order: i32) -> PoolMemberConfig {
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

pub(super) fn req(req_id: &str, pool_id: &str, model: &str, sid: &str) -> AcquireRequest {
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

pub(super) fn release_ok(eng: &SchedulerEngine, lid: &str) {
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

pub(super) fn boot_pool(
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

pub(super) fn release_err(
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
