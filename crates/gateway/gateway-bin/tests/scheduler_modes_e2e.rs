use compact_str::CompactString;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, BootstrapRequest, CommitRequest, ConfigSyncRequest,
    IntraTierStrategy, ModelFamily, NodeTelemetryUpdate, PoolBindingMode, PoolId, ReleaseOutcome,
    ReleaseRequest, Role, TelemetryBatchRequest, TelemetrySource,
};
use vm2_panel::p10::pools::validate_pool_input;
use vm2_panel::routing::{NoRoutingHooks, RoutingRuntime};
use vm2_schedcfg::{TopologyInput, build_config_snapshot, drift};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1_700_000_000_000)
}

fn db_pool_row(
    id: &str,
    scope: &str,
    intra_tier_strategy: Option<&str>,
    member_nodes: &[(&str, &str)],
    routing: &Value,
) -> Value {
    let mut body = json!({
        "id": id,
        "name": id,
        "slug": id,
        "provider_scope": scope,
        "enabled": true,
    });
    if let Some(s) = intra_tier_strategy {
        body["intra_tier_strategy"] = json!(s);
    }
    let mut normalized = validate_pool_input(&body, None, routing).expect("pool must validate");
    normalized.insert("id".into(), json!(id));
    let members: Vec<Value> = member_nodes
        .iter()
        .enumerate()
        .map(|(idx, (nt, nid))| {
            json!({
                "pool_id": id,
                "node_type": nt,
                "node_id": nid,
                "enabled": true,
                "member_role": "active",
                "member_order": idx,
            })
        })
        .collect();
    normalized.insert("members".into(), Value::Array(members));
    Value::Object(normalized)
}

fn build_input(
    config_version: u64,
    routing: Value,
    db_pools: Vec<Value>,
    now: u64,
) -> TopologyInput {
    TopologyInput {
        config_version,
        now_ms: now as f64,
        routing,
        db_pools,
        vms: vec![
            json!({
                "id": "claude-hi",
                "status": "running",
                "dataplane": "crag",
                "proxy_id": "px-1",
                "schedulable": true,
                "policy": { "priority": 5, "weight": 30, "max_concurrency": 8, "max_sessions": 8 }
            }),
            json!({
                "id": "claude-lo",
                "status": "running",
                "dataplane": "crag",
                "proxy_id": "px-1",
                "schedulable": true,
                "policy": { "priority": 5, "weight": 10, "max_concurrency": 8, "max_sessions": 8 }
            }),
            json!({
                "id": "codex-hi",
                "status": "running",
                "platform": "openai",
                "kind": "codex",
                "proxy_id": "px-1",
                "schedulable": true,
                "policy": { "priority": 5, "weight": 30, "max_concurrency": 8, "max_sessions": 8 }
            }),
            json!({
                "id": "codex-lo",
                "status": "running",
                "platform": "openai",
                "kind": "codex",
                "proxy_id": "px-1",
                "schedulable": true,
                "policy": { "priority": 5, "weight": 10, "max_concurrency": 8, "max_sessions": 8 }
            }),
        ],
        gemini_envs: vec![
            json!({
                "id": "gem-hi",
                "enabled": true,
                "weight": 30,
                "schedule_level": 5,
                "max_concurrency": 8,
                "max_sessions": 16
            }),
            json!({
                "id": "gem-lo",
                "enabled": true,
                "weight": 10,
                "schedule_level": 5,
                "max_concurrency": 8,
                "max_sessions": 16
            }),
        ],
        ..Default::default()
    }
}

fn telemetry_with_headroom(
    claude_hi_util: f32,
    claude_lo_util: f32,
    codex_hi_util: f32,
    codex_lo_util: f32,
    gem_hi_util: f32,
    gem_lo_util: f32,
) -> TelemetryBatchRequest {
    let entries = [
        ("claude_vm:claude-hi", claude_hi_util),
        ("claude_vm:claude-lo", claude_lo_util),
        ("codex_vm:codex-hi", codex_hi_util),
        ("codex_vm:codex-lo", codex_lo_util),
        ("gemini_env:gem-hi", gem_hi_util),
        ("gemini_env:gem-lo", gem_lo_util),
    ];
    TelemetryBatchRequest {
        source: TelemetrySource::ControlPlane,
        nodes: entries
            .into_iter()
            .map(|(nk, util_pct)| NodeTelemetryUpdate {
                node_key: CompactString::const_new(nk),
                schedulable: Some(true),
                active_hours_ok: Some(true),
                proxy_ready: Some(true),
                crag_license_ok: Some(true),
                quota_util_5h_pct: Some(util_pct),
                quota_util_7d_pct: Some((util_pct - 5.0).max(0.0)),
                ..Default::default()
            })
            .collect(),
    }
}

async fn acquire_commit_release(
    engine: &SchedulerEngine,
    pool_id: &str,
    family: ModelFamily,
    model: &str,
    session_id: &str,
    machine_id: Option<&str>,
    req_id: &str,
) -> (String, scheduler_proto::DecisionExplain) {
    let scope = if pool_id.starts_with("db-") {
        ApiKeyScope {
            api_key_id: CompactString::const_new("ak-e2e"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(PoolId::from(pool_id)),
            allowed_pool_ids: vec![PoolId::from(pool_id)],
            ..Default::default()
        }
    } else {
        ApiKeyScope {
            api_key_id: CompactString::const_new("ak-e2e"),
            pool_binding_mode: PoolBindingMode::LegacyScope,
            allowed_pool_ids: vec![PoolId::from(pool_id)],
            ..Default::default()
        }
    };
    let protocol = match family {
        ModelFamily::Claude => "anthropic",
        ModelFamily::Openai => "openai",
        _ => "google",
    };
    let resp = engine
        .acquire(AcquireRequest {
            request_id: CompactString::from(req_id),
            origin_pool_id: PoolId::from(pool_id),
            api_key_scope: scope,
            model: CompactString::from(model),
            model_family: family,
            protocol: CompactString::const_new(protocol),
            machine_id: machine_id.map(CompactString::from),
            session_id: CompactString::from(session_id),
            ..Default::default()
        })
        .await
        .expect("acquire must succeed");
    let nk = resp.selected_node.node_key.to_string();
    let explain = resp.explain;
    let commit = engine.commit(CommitRequest {
        lease_id: resp.lease_id.clone(),
    });
    assert!(commit.ok);
    let release = engine.release(ReleaseRequest {
        lease_id: resp.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    assert!(release.ok);
    (nk, explain)
}

fn pool_strategy(snap: &scheduler_proto::ConfigSnapshot, pool_id: &str) -> IntraTierStrategy {
    snap.pools
        .iter()
        .find(|p| p.id.as_str() == pool_id)
        .unwrap_or_else(|| panic!("missing pool {pool_id}"))
        .intra_tier_strategy
        .canonical()
}

#[test]
fn fable_plan_gate_uses_verified_seats_and_allows_explicit_promotion() {
    use scheduler_core::{admission::filter_members, snapshot::IndexedSnapshot};
    use vm2_panel::handlers::slots::quota::slot_denies_fable_for_plan;

    let mut vms = Vec::new();
    let mut records = Vec::new();
    for (id, plan, seat, eligible) in [
        ("max", "max", "", true),
        ("pro", "pro", "", false),
        ("standard", "team", "team_standard", false),
        ("premium", "team", "team_premium", true),
        ("program", "team", "team_program_premium", true),
        ("tier1", "team", "team_tier_1", true),
        ("enterprise", "enterprise", "team_premium", false),
        ("free", "free", "", false),
        ("unknown", "", "", false),
    ] {
        vms.push(json!({"id":id, "status":"running", "claude":{
            "account_uuid":id, "org_uuid":"org", "subscription_type":plan,
            "subscription_profile":{"account_uuid":id, "org_uuid":"org",
                "subscription_type":plan, "seat_tier":seat}
        }}));
        records.push((id, eligible));
    }
    for (mode, eligible) in [
        ("apikey", true),
        ("api-key", true),
        ("console", true),
        ("console-key", true),
        ("setup-token", false),
        ("official-setup-token", false),
        ("oauth", false),
    ] {
        vms.push(json!({"id":mode, "status":"running", "claude":{"mode":mode}}));
        records.push((mode, eligible));
    }
    for (pool, gated) in [
        (json!({}), true),
        (json!({"fable_requires_max":true}), true),
        (json!({"fable_requires_max":false}), false),
    ] {
        let normalized = vm2_core::routing::normalize::normalize_pool_routing(Some(&pool));
        assert_eq!(normalized["fable_requires_max"], gated);
        let routing = json!({"pool":pool});
        let input = TopologyInput {
            vms: vm2_schedcfg::list_vms(&vms, &routing, 0.),
            routing: routing.clone(),
            ..Default::default()
        };
        let config = build_config_snapshot(&input).config_snapshot().unwrap();
        assert_eq!(
            config
                .anthropic_quota
                .as_ref()
                .unwrap()
                .quota
                .fable_requires_max,
            gated
        );
        let snap = IndexedSnapshot::from_config(config);
        let pool = snap
            .raw
            .pools
            .iter()
            .find(|p| p.id == "__virtual_claude__")
            .unwrap();
        let nodes = dashmap::DashMap::new();
        for (i, &(id, eligible)) in records.iter().enumerate() {
            let summary = &input.vms[i];
            let update =
                vm2_schedcfg::telemetry::claude_update(summary, None, 0., false, None, None)
                    .unwrap();
            assert_eq!(
                update["quota_override"]["fable_plan_eligible"], eligible,
                "{id}"
            );
            for vm in [&vms[i], summary] {
                assert_eq!(
                    slot_denies_fable_for_plan(vm, None, &routing),
                    gated && !eligible,
                    "{id}"
                );
            }
        }
        for model in [
            "claude-fable-5-2",
            "claude-sonnet-5-6",
            "claude-opus-5-6",
            "claude-haiku-5-5",
        ] {
            let req = AcquireRequest {
                origin_pool_id: pool.id.clone(),
                model: model.into(),
                model_family: ModelFamily::Claude,
                ..Default::default()
            };
            let (admitted, excluded) = filter_members(&snap, pool, &req, &nodes, 1000);
            for &(id, eligible) in &records {
                let key = format!("claude_vm:{id}");
                assert_eq!(
                    admitted.iter().any(|n| n.node_key == key),
                    !gated || eligible || model != "claude-fable-5-2",
                    "{key} {model} {excluded:?}"
                );
            }
        }
        let premium = snap
            .raw
            .nodes
            .iter()
            .find(|n| n.node_id == "premium")
            .unwrap();
        assert_eq!(premium.plan_tier.as_deref(), Some("team"));
        assert!(!scheduler_proto::AnthropicQuotaPolicy::is_max_plan(
            premium.plan_tier.as_deref()
        ));
    }
    let mut switched = json!({"id":"switched", "claude":{"mode":"apikey"}});
    assert!(!slot_denies_fable_for_plan(&switched, None, &json!({})));
    switched["claude"]["mode"] = json!("oauth");
    switched["claude"]["subscription_type"] = json!("pro");
    assert!(slot_denies_fable_for_plan(&switched, None, &json!({})));
}

#[tokio::test]
async fn codex_pool_quota_balanced_overrides_default_for_new_sessions_only() {
    let routing = json!({"pool": {"strategy": "balanced"}});
    let mut pool = db_pool_row(
        "db-quota",
        "openai",
        Some("quota_balanced"),
        &[("codex_vm", "codex-hi"), ("codex_vm", "codex-lo")],
        &routing,
    );
    pool["unbound_idle_first_window_seconds"] = json!(0);
    let input = build_input(1, routing, vec![pool], now_ms());
    let snapshot = build_config_snapshot(&input).config_snapshot().unwrap();
    assert_eq!(
        pool_strategy(&snapshot, "__virtual_codex__"),
        IntraTierStrategy::Balanced
    );
    assert_eq!(
        json!(pool_strategy(&snapshot, "db-quota")),
        "quota_balanced"
    );
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "quota".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snapshot,
        ..Default::default()
    });
    let turn = |session, request| {
        acquire_commit_release(
            &engine,
            "db-quota",
            ModelFamily::Openai,
            "gpt-6",
            session,
            None,
            request,
        )
    };
    let (first, _) = turn("s1", "r1").await;
    assert_eq!(first, "codex_vm:codex-hi");
    let mut batch = telemetry_with_headroom(0., 0., 75., 10., 0., 0.);
    batch.source = TelemetrySource::DataPlane;
    engine.update_telemetry_from(TelemetrySource::DataPlane, batch);
    let (kept, exp) = turn("s1", "r2").await;
    assert_eq!(kept, first);
    assert_eq!(
        exp.affinity.why,
        Some(scheduler_proto::AffinityWhy::SessionHit)
    );
    let (next, exp) = turn("s2", "r3").await;
    assert_eq!(next, "codex_vm:codex-lo");
    assert_eq!(
        exp.order.iter().map(|c| c.sub_weight).collect::<Vec<_>>(),
        [8, 2]
    );
}

#[tokio::test]
async fn routing_modes_propagate_from_config_through_schedcfg_and_drive_scheduler_engine() {
    let dir = std::env::temp_dir().join(format!("vm2-sched-modes-e2e-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let routing_path = dir.join("routing.json");

    let repo_routing_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config/routing.json");
    let repo_routing_text =
        std::fs::read_to_string(&repo_routing_path).expect("read config/routing.json");
    let repo_routing: Value = serde_json::from_str(&repo_routing_text).expect("parse routing.json");
    assert_eq!(repo_routing["pool"]["strategy"], json!("balanced"));
    assert_eq!(repo_routing["gemini"]["pool"]["strategy"], Value::Null);

    std::fs::write(&routing_path, repo_routing_text).unwrap();
    let rt = RoutingRuntime::load(routing_path.clone(), Arc::new(NoRoutingHooks)).unwrap();
    let init_view = rt.view().await;
    assert_eq!(init_view["data"]["applied"], false);
    for name in ["anthropic", "openai", "google"] {
        assert_eq!(
            rt.current()["vendors"][name]["scheduler"]["strategy"],
            "balanced"
        );
    }

    let db_pools = vec![
        db_pool_row(
            "db-claude",
            "anthropic",
            None, // defaults to "inherit"
            &[("claude_vm", "claude-hi"), ("claude_vm", "claude-lo")],
            &rt.current(),
        ),
        db_pool_row(
            "db-codex",
            "openai",
            Some("inherit"),
            &[("codex_vm", "codex-hi"), ("codex_vm", "codex-lo")],
            &rt.current(),
        ),
        db_pool_row(
            "db-gemini",
            "google",
            Some(""),
            &[("gemini_env", "gem-hi"), ("gemini_env", "gem-lo")],
            &rt.current(),
        ),
        db_pool_row(
            "db-ordered",
            "anthropic",
            Some("ordered"),
            &[("claude_vm", "claude-hi"), ("claude_vm", "claude-lo")],
            &rt.current(),
        ),
    ];

    let t0 = now_ms();
    let engine = SchedulerEngine::new(EngineOptions::default());

    let input1 = build_input(1, (*rt.current()).clone(), db_pools.clone(), t0);
    let out1 = build_config_snapshot(&input1);
    assert_eq!(drift::detect(&out1, &input1, false), None);
    let snap1 = out1.config_snapshot().expect("snapshot v1");
    for pid in [
        "__virtual_claude__",
        "__virtual_codex__",
        "__virtual_gemini__",
        "db-claude",
        "db-codex",
        "db-gemini",
    ] {
        assert_eq!(
            pool_strategy(&snap1, pid),
            IntraTierStrategy::Balanced,
            "v1 {pid}"
        );
    }
    assert_eq!(
        pool_strategy(&snap1, "db-ordered"),
        IntraTierStrategy::Ordered
    );

    let phase_ab_telemetry = || telemetry_with_headroom(50.0, 5.0, 50.0, 5.0, 50.0, 5.0);

    let boot = engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-modes-e2e"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap1,
        initial_telemetry: phase_ab_telemetry().nodes,
        ..Default::default()
    });
    assert!(boot.ok);
    for key in ["gemini_env:gem-hi", "gemini_env:gem-lo"] {
        engine.observe_health(scheduler_proto::HealthObserveRequest {
            node_key: key.into(),
            source: "model_test".into(),
            http_status: Some(200),
            raw_json: Some(json!({"model":"gemini-2.5-pro"})),
            ..Default::default()
        });
    }

    let mut counts: HashMap<String, usize> = HashMap::new();
    for i in 0..4 {
        let (nk, _) = acquire_commit_release(
            &engine,
            "__virtual_claude__",
            ModelFamily::Claude,
            "claude-sonnet-4-6",
            &format!("s-bal-c-{i}"),
            None,
            &format!("req-bal-c-{i}"),
        )
        .await;
        *counts.entry(nk).or_default() += 1;
    }
    assert_eq!(counts.get("claude_vm:claude-hi").copied().unwrap_or(0), 3);
    assert_eq!(counts.get("claude_vm:claude-lo").copied().unwrap_or(0), 1);

    let mut gem_counts: HashMap<String, usize> = HashMap::new();
    for i in 0..4 {
        let (nk, _) = acquire_commit_release(
            &engine,
            "db-gemini",
            ModelFamily::Gemini,
            "gemini-2.5-pro",
            &format!("s-bal-g-{i}"),
            None,
            &format!("req-bal-g-{i}"),
        )
        .await;
        *gem_counts.entry(nk).or_default() += 1;
    }
    assert_eq!(gem_counts.get("gemini_env:gem-hi").copied().unwrap_or(0), 3);
    assert_eq!(gem_counts.get("gemini_env:gem-lo").copied().unwrap_or(0), 1);

    rt.put(json!({
        "vendors": {
            "anthropic": { "scheduler": { "strategy": "fill" } },
            "openai": { "scheduler": { "strategy": "cache_first" } },
            "google": { "scheduler": { "strategy": "fill" } }
        }
    }))
    .await
    .expect("routing put Phase B");

    let input2 = build_input(2, (*rt.current()).clone(), db_pools.clone(), t0 + 1_000);
    assert_eq!(
        drift::detect(&out1, &input2, false),
        Some(drift::DriftReason::PoolRoutingChanged)
    );
    let out2 = build_config_snapshot(&input2);
    let snap2 = out2.config_snapshot().expect("snapshot v2");
    for pid in [
        "__virtual_claude__",
        "__virtual_gemini__",
        "db-claude",
        "db-gemini",
    ] {
        assert_eq!(
            pool_strategy(&snap2, pid),
            IntraTierStrategy::Fill,
            "v2 {pid}"
        );
    }
    for pid in ["__virtual_codex__", "db-codex"] {
        assert_eq!(
            pool_strategy(&snap2, pid),
            IntraTierStrategy::CacheFirst,
            "v2 {pid}"
        );
    }
    assert_eq!(
        pool_strategy(&snap2, "db-ordered"),
        IntraTierStrategy::Ordered
    );

    let sync2 = engine.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: snap2,
    });
    assert!(sync2.ok && sync2.applied);
    engine.update_telemetry_from(TelemetrySource::ControlPlane, phase_ab_telemetry());

    for i in 0..4 {
        let (c_nk, c_exp) = acquire_commit_release(
            &engine,
            "__virtual_claude__",
            ModelFamily::Claude,
            "claude-sonnet-4-6",
            &format!("s-fill-c-{i}"),
            None,
            &format!("req-fill-c-{i}"),
        )
        .await;
        assert_eq!(
            c_nk, "claude_vm:claude-hi",
            "fill claude i={i} explain={c_exp:?}"
        );

        let (g_nk, g_exp) = acquire_commit_release(
            &engine,
            "__virtual_gemini__",
            ModelFamily::Gemini,
            "gemini-2.5-pro",
            &format!("s-fill-g-{i}"),
            None,
            &format!("req-fill-g-{i}"),
        )
        .await;
        assert_eq!(
            g_nk, "gemini_env:gem-hi",
            "fill gemini i={i} explain={g_exp:?}"
        );
    }

    let (home, _) = acquire_commit_release(
        &engine,
        "__virtual_codex__",
        ModelFamily::Openai,
        "gpt-5.4",
        "s-oai-home",
        Some("mach-oai-1"),
        "req-oai-home",
    )
    .await;
    assert_eq!(home, "codex_vm:codex-hi");

    let active_load = engine
        .acquire(AcquireRequest {
            request_id: CompactString::const_new("req-oai-load"),
            origin_pool_id: PoolId::from("__virtual_codex__"),
            api_key_scope: ApiKeyScope {
                api_key_id: CompactString::const_new("ak-e2e"),
                pool_binding_mode: PoolBindingMode::LegacyScope,
                allowed_pool_ids: vec![PoolId::from("__virtual_codex__")],
                ..Default::default()
            },
            model: CompactString::const_new("gpt-5.4"),
            model_family: ModelFamily::Openai,
            protocol: CompactString::const_new("openai"),
            machine_id: Some(CompactString::const_new("mach-oai-1")),
            session_id: CompactString::const_new("s-oai-load"),
            ..Default::default()
        })
        .await
        .expect("load lease acquire");
    assert_eq!(
        active_load.selected_node.node_key.as_str(),
        "codex_vm:codex-hi"
    );
    assert!(
        engine
            .commit(CommitRequest {
                lease_id: active_load.lease_id.clone()
            })
            .ok
    );

    let (second_same_mach, _) = acquire_commit_release(
        &engine,
        "__virtual_codex__",
        ModelFamily::Openai,
        "gpt-5.4",
        "s-oai-second",
        Some("mach-oai-1"),
        "req-oai-second",
    )
    .await;
    assert_eq!(second_same_mach, "codex_vm:codex-hi");

    assert!(
        engine
            .release(ReleaseRequest {
                lease_id: active_load.lease_id,
                outcome: ReleaseOutcome::Ok,
                ..Default::default()
            })
            .ok
    );

    rt.put(json!({
        "vendors": {
            "anthropic": { "scheduler": { "strategy": "cache_first" } },
            "google": { "scheduler": { "strategy": "balanced" } }
        }
    }))
    .await
    .expect("routing put Phase C");

    let input3 = build_input(3, (*rt.current()).clone(), db_pools, t0 + 2_000);
    let out3 = build_config_snapshot(&input3);
    let snap3 = out3.config_snapshot().expect("snapshot v3");
    for pid in [
        "__virtual_claude__",
        "__virtual_codex__",
        "db-claude",
        "db-codex",
    ] {
        assert_eq!(
            pool_strategy(&snap3, pid),
            IntraTierStrategy::CacheFirst,
            "v3 {pid}"
        );
    }
    for pid in ["__virtual_gemini__", "db-gemini"] {
        assert_eq!(
            pool_strategy(&snap3, pid),
            IntraTierStrategy::Balanced,
            "v3 {pid}"
        );
    }

    let sync3 = engine.sync_config(ConfigSyncRequest {
        config_version: 3,
        config_snapshot: snap3,
    });
    assert!(sync3.ok && sync3.applied);
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        telemetry_with_headroom(5.0, 45.0, 50.0, 5.0, 50.0, 5.0),
    );

    for node in ["claude_vm:claude-hi", "claude_vm:claude-lo"] {
        engine.delete_sticky(&scheduler_proto::StickyQuery {
            node_key: Some(node.into()),
            ..Default::default()
        });
    }
    let (foreign, _) = acquire_commit_release(
        &engine,
        "db-claude",
        ModelFamily::Claude,
        "claude-sonnet-4-6",
        "s-foreign-c",
        Some("mach-foreign"),
        "req-foreign-c",
    )
    .await;
    assert_eq!(foreign, "claude_vm:claude-hi");

    let (unbound, unbound_exp) = acquire_commit_release(
        &engine,
        "db-claude",
        ModelFamily::Claude,
        "claude-sonnet-4-6",
        "s-unbound-c",
        Some("mach-fresh"),
        "req-unbound-c",
    )
    .await;
    assert_eq!(
        unbound, "claude_vm:claude-lo",
        "unbound_exp={unbound_exp:?}"
    );

    let mut gem_c_counts: HashMap<String, usize> = HashMap::new();
    for i in 0..6 {
        let (nk, _) = acquire_commit_release(
            &engine,
            "db-gemini",
            ModelFamily::Gemini,
            "gemini-2.5-pro",
            &format!("s-bal-c-g-{i}"),
            None,
            &format!("req-bal-c-g-{i}"),
        )
        .await;
        *gem_c_counts.entry(nk).or_default() += 1;
    }
    assert_eq!(
        gem_c_counts.get("gemini_env:gem-hi").copied().unwrap_or(0),
        4
    );
    assert_eq!(
        gem_c_counts.get("gemini_env:gem-lo").copied().unwrap_or(0),
        2
    );

    let _ = std::fs::remove_dir_all(&dir);
}
