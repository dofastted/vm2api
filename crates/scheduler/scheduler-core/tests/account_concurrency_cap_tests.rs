//! Optional account-level concurrency cap for Codex slots sharing one upstream account
//! (`codex.quota.account_max_concurrency`).

use compact_str::CompactString;
use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;

#[path = "account_concurrency/execution.rs"]
mod execution;

const ACCOUNT: &str = "openai:0123456789abcdef";
const POOL: &str = "pool_codex";

fn codex_node(id: &str, account_key: Option<&str>, max_conc: u32) -> BackendNodeConfig {
    BackendNodeConfig {
        node_key: NodeKey::from(format!("codex_vm:{id}")),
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
            max_concurrency: max_conc,
            max_sessions: 16,
            ..Default::default()
        },
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: vec![],
        active_hours_window: None,
        account_session_key: account_key.map(CompactString::from),
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
        codex_trust_theta: None,
        codex_plan_kappa: None,
    }
}

fn member(id: &str, order: i32) -> PoolMemberConfig {
    PoolMemberConfig {
        node_key: NodeKey::from(format!("codex_vm:{id}")),
        node_type: NodeType::CodexVm,
        node_id: CompactString::from(id),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: None,
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: order,
    }
}

fn snapshot(account_cap: u32, shared_account: bool, per_node_conc: u32) -> ConfigSnapshot {
    let key = shared_account.then_some(ACCOUNT);
    ConfigSnapshot {
        config_version: 1,
        codex_quota: CodexQuotaPolicy {
            account_max_concurrency: account_cap,
            ..Default::default()
        },
        pools: vec![PoolConfig {
            id: CompactString::const_new(POOL),
            provider_scope: ProviderScope::Openai,
            members: vec![member("vm1", 1), member("vm2", 2)],
            ..Default::default()
        }],
        nodes: vec![
            codex_node("vm1", key, per_node_conc),
            codex_node("vm2", key, per_node_conc),
        ],
        ..Default::default()
    }
}

fn build_engine(config: ConfigSnapshot) -> SchedulerEngine {
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: config,
        ..Default::default()
    });
    engine
}

fn req(id: &str, session: &str) -> AcquireRequest {
    AcquireRequest {
        request_id: CompactString::from(id),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep1"),
        min_config_version: 1,
        origin_pool_id: CompactString::const_new(POOL),
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("key_1"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::const_new(POOL)),
            allowed_pool_ids: vec![CompactString::const_new(POOL)],
            ..Default::default()
        },
        model: CompactString::const_new("gpt-5.1-codex"),
        model_family: ModelFamily::Openai,
        protocol: CompactString::const_new("openai"),
        session_id: CompactString::from(session),
        no_queue: true,
        ..Default::default()
    }
}

fn release(engine: &SchedulerEngine, lease_id: &LeaseId, outcome: ReleaseOutcome) {
    engine.release(ReleaseRequest {
        lease_id: lease_id.clone(),
        outcome,
        ..Default::default()
    });
}

/// (a) Cap unset: the account counter is never touched and both slots get their full
/// per-slot concurrency.
#[tokio::test]
async fn cap_off_leaves_per_slot_concurrency_untouched() {
    let engine = build_engine(snapshot(0, true, 2));
    let mut leases = Vec::new();
    let mut per_node = std::collections::BTreeMap::<String, u32>::new();
    for i in 0..4 {
        let resp = engine
            .acquire(req(&format!("r{i}"), &format!("s{i}")))
            .await
            .unwrap_or_else(|e| panic!("acquire {i} must succeed with the cap off: {e:?}"));
        *per_node
            .entry(resp.selected_node.node_key.to_string())
            .or_default() += 1;
        leases.push(resp.lease_id);
    }
    // Both slots of the shared account ran at their full per-slot concurrency.
    assert_eq!(
        per_node,
        std::collections::BTreeMap::from([
            ("codex_vm:vm1".to_owned(), 2),
            ("codex_vm:vm2".to_owned(), 2)
        ])
    );
    assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 0);
    // A fifth lease must fail on per-node capacity alone, not on the account.
    let err = engine.acquire(req("r4", "s4")).await.unwrap_err();
    assert!(matches!(err, ScheduleError::PoolExhausted { .. }));
    for lid in &leases {
        release(&engine, lid, ReleaseOutcome::Ok);
    }
    assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 0);
}

/// (b) Cap set: the sum across both slots never exceeds it, and the second slot is admitted
/// again as soon as one lease is released.
#[tokio::test]
async fn cap_bounds_the_sum_across_slots_of_one_account() {
    let engine = build_engine(snapshot(2, true, 2));
    let first = engine.acquire(req("r1", "s1")).await.unwrap();
    let second = engine.acquire(req("r2", "s2")).await.unwrap();
    assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 2);

    let blocked = engine.acquire(req("r3", "s3")).await.unwrap_err();
    assert!(matches!(blocked, ScheduleError::PoolExhausted { .. }));
    // Neither slot grew: the third lease was refused before touching any node counter.
    assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 2);

    release(&engine, &first.lease_id, ReleaseOutcome::Ok);
    assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 1);
    let third = engine.acquire(req("r3", "s3")).await.unwrap();
    assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 2);

    release(&engine, &second.lease_id, ReleaseOutcome::Ok);
    release(&engine, &third.lease_id, ReleaseOutcome::Ok);
    assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 0);
}

/// (c) Every release path returns the account counter to zero: success, error, abort, and the
/// lease reaper. A leaked increment would block the account forever.
#[tokio::test]
async fn every_release_path_decrements_the_account_counter() {
    let engine = build_engine(snapshot(3, true, 3));
    for i in 0..20 {
        let outcome = match i % 3 {
            0 => ReleaseOutcome::Ok,
            1 => ReleaseOutcome::Error,
            _ => ReleaseOutcome::Aborted,
        };
        let resp = engine
            .acquire(req(&format!("r{i}"), &format!("s{i}")))
            .await
            .unwrap();
        assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 1);
        release(&engine, &resp.lease_id, outcome);
        assert_eq!(
            engine.account_concurrency_in_flight(ACCOUNT),
            0,
            "iteration {i} with {outcome:?} leaked an account reservation"
        );
    }

    // Reaper: an expired lease must release the account slot too.
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let reaper_engine =
        SchedulerEngine::with_clock(EngineOptions::default(), Arc::clone(&clock) as Arc<_>);
    reaper_engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snapshot(2, true, 2),
        ..Default::default()
    });
    let leaked = reaper_engine
        .acquire(req("r-reap", "s-reap"))
        .await
        .unwrap();
    assert_eq!(reaper_engine.account_concurrency_in_flight(ACCOUNT), 1);
    clock.advance_ms(EngineOptions::default().lease_ttl_ms + 1);
    assert_eq!(reaper_engine.reap_expired(), 1);
    assert_eq!(reaper_engine.account_concurrency_in_flight(ACCOUNT), 0);
    drop(leaked);
}

/// (d) Per-slot fallback keys (`codex_vm:<id>`) are never aggregated.
#[tokio::test]
async fn per_slot_fallback_keys_are_not_aggregated() {
    let engine = build_engine(snapshot(2, false, 2));
    let mut leases = Vec::new();
    for i in 0..4 {
        leases.push(
            engine
                .acquire(req(&format!("r{i}"), &format!("s{i}")))
                .await
                .unwrap_or_else(|e| panic!("acquire {i} must succeed: {e:?}"))
                .lease_id,
        );
    }
    assert_eq!(engine.account_concurrency_in_flight("codex_vm:vm1"), 0);
    assert_eq!(engine.account_concurrency_in_flight("codex_vm:vm2"), 0);
    for lid in &leases {
        release(&engine, lid, ReleaseOutcome::Ok);
    }
}

/// (e) Admin pin / directed calls bypass the cap exactly as they bypass the per-node cap.
#[tokio::test]
async fn admin_pin_bypasses_the_account_cap() {
    let engine = build_engine(snapshot(1, true, 4));
    let held = engine.acquire(req("r1", "s1")).await.unwrap();
    assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 1);
    assert!(engine.acquire(req("r2", "s2")).await.is_err());

    let mut pinned = req("r3", "s3");
    pinned.is_admin_diagnostic = true;
    pinned.pin_node_key = Some(NodeKey::from("codex_vm:vm2"));
    let resp = engine.acquire(pinned).await.unwrap();
    assert_eq!(resp.selected_node.node_key, "codex_vm:vm2");
    // Bypassed: the account counter is above the cap only while the pinned lease lives.
    assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 1);

    release(&engine, &resp.lease_id, ReleaseOutcome::Ok);
    release(&engine, &held.lease_id, ReleaseOutcome::Ok);
    assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 0);
}

/// (f) Explain: when the account cap is what keeps a node out, the decision says so.
#[tokio::test]
async fn explain_reports_the_account_cap_refusal() {
    let engine = build_engine(snapshot(1, true, 4));
    let held = engine.acquire(req("r1", "s1")).await.unwrap();
    let err = engine.acquire(req("r2", "s2")).await.unwrap_err();
    let ScheduleError::PoolExhausted { explain, .. } = err else {
        panic!("expected PoolExhausted");
    };
    let account_entry = explain
        .excluded
        .iter()
        .find(|e| e.detail.contains("account_concurrency="))
        .unwrap_or_else(|| panic!("no account_concurrency detail in {:?}", explain.excluded));
    assert_eq!(account_entry.reason, ExcludeReason::CapacityFull);
    assert_eq!(account_entry.detail, "account_concurrency=1/1");

    // Per-node metrics carry the account view so the order entries show why the node is held.
    assert!(
        explain
            .order
            .iter()
            .all(|o| o.account_max_conc == 1 && o.account_in_flight == 1),
        "order entries must expose the account view: {:?}",
        explain.order
    );

    release(&engine, &held.lease_id, ReleaseOutcome::Ok);
}

#[tokio::test]
async fn codex_interrupted_streams_allow_other_models_but_real_502_still_bans() {
    for class in [
        ErrorClass::Transport,
        ErrorClass::Timeout,
        ErrorClass::Server5xx,
    ] {
        let mut cfg = snapshot(8, true, 8);
        cfg.nodes.truncate(1);
        cfg.pools[0].members.truncate(1);
        let eng = build_engine(cfg);
        let mut leases = Vec::new();
        for id in ["memory1", "memory2"] {
            let mut r = req(id, id);
            r.model = "gpt-6-luna".into();
            let lease = eng.acquire(r).await.unwrap().lease_id;
            eng.commit(CommitRequest {
                lease_id: lease.clone(),
            });
            leases.push(lease);
        }
        for lease_id in leases {
            eng.release(ReleaseRequest {
                lease_id,
                outcome: ReleaseOutcome::Error,
                http_status: Some(if class == ErrorClass::Server5xx {
                    502
                } else {
                    200
                }),
                error_class: Some(class),
                retry_after_sec: Some(0),
                ..Default::default()
            });
        }
        let mut next = req("next", "main");
        next.model = "gpt-6.3-astra".into();
        assert_eq!(
            eng.acquire(next).await.is_ok(),
            class != ErrorClass::Server5xx,
            "{class:?}"
        );
    }
}
