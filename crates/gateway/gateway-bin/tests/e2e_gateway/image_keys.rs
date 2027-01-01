use super::fixtures::TempDir;
use super::fixtures::http::resp_json_and_status;
use super::fixtures::pg::{TestPg, seed_e2e_pg};
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, request::Builder};
use gateway_bin::{
    DATAPLANE_NODE_TYPES, GatewayConfig, GatewayHttpState, GatewayRole, HandoverCoordinator,
    WiredGatewayRuntime, build_gateway_router,
};
use gateway_store::{
    ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit, DbBackend, FleetSnapshotStore,
    KeyMode, PgPool, StoreError, VmRuntimeRecord, build_pg_pool, hmac_sha256_hex,
    resolve_api_key_hash_secret,
};
use scheduler_core::{EngineOptions, SchedulerEngine};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const IMAGE: &str = "sk-vm-image-test";
const STANDARD: &str = "sk-vm-standard-test";
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const MIGRATION: &str = include_str!("../../../../../migrations/042_api_keys_image_policy.sql");

struct ImageFleet(Arc<dyn FleetSnapshotStore>, bool);

impl FleetSnapshotStore for ImageFleet {
    fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
        self.0.routing()
    }
    fn get_vm(&self, id: &str) -> Option<Arc<VmRuntimeRecord>> {
        let kind = match id {
            "g" | "g1" | "g2" | "g3" | "g4" => "gemini_env",
            "o" | "free" | "plat" => "codex_vm",
            _ => return None,
        };
        Some(Arc::new(VmRuntimeRecord {
            vm_id: id.into(),
            node_key: format!("{kind}:{id}").into(),
            schedulable: true,
            kernel_capabilities: if id == "o" || (id == "g" && self.1) {
                vec!["image_usage_v1".into()]
            } else {
                Vec::new()
            },
            account_id: Some(format!("account-{id}").into()),
            plan_tier: Some(if id == "free" { "free" } else { "plus" }.into()),
            ..Default::default()
        }))
    }
    fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
        ["o", "g", "free"]
            .into_iter()
            .filter_map(|id| self.get_vm(id))
            .collect()
    }
    fn get_api_endpoint(&self, id: &str) -> Option<Arc<gateway_store::ApiEndpointRecord>> {
        self.0.get_api_endpoint(id)
    }
    fn read_token_cached(
        &self,
        path: &std::path::Path,
    ) -> Result<Arc<str>, gateway_store::StoreError> {
        self.0.read_token_cached(path)
    }
}

fn image_topology(engine: &SchedulerEngine, mixed: bool) {
    let member = |kind: &str, id: &str| json!({"node_key":format!("{kind}:{id}"),"node_type":kind,"node_id":id});
    let o = member("codex_vm", "o");
    let g = member("gemini_env", "g");
    let free = member("codex_vm", "free");
    let pools = if mixed {
        json!([{"id":"p1","members":[o,g,free]}])
    } else {
        json!([
            {"id":"p1","provider_scope":"openai","members":[o,free]},
            {"id":"p2","provider_scope":"google","members":[g],"allowed_models":["nano-banana-2"]},
            {"id":"p3","members":[free]}, {"id":"p4","enabled":false,"members":[o]}
        ])
    };
    let mut nodes = vec![o, g, free];
    for n in &mut nodes {
        if n["node_id"] == "g" {
            n["provider"] = json!("google");
            n["supported_models"] = json!(["nano-banana-2"]);
        } else {
            n["provider"] = json!("openai");
            n["plan_tier"] = json!("plus");
        }
    }
    let version = engine.config_snapshot().config_version() + 1;
    assert!(
        engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: version,
                config_snapshot: serde_json::from_value(
                    json!({"config_version":version,"pools":pools,"nodes":nodes})
                )
                .unwrap(),
            })
            .applied
    );
}

fn virtual_topology(engine: &SchedulerEngine) {
    let version = engine.config_snapshot().config_version() + 1;
    let input = vm2_schedcfg::TopologyInput {
        config_version: version,
        vms: vm2_schedcfg::list_vms(
            &[
                json!({"id":"o","status":"running","platform":"openai","kind":"codex",
                "schedulable":true,"plan_type":"plus"}),
            ],
            &json!({}),
            1_800_000_000_000.0,
        ),
        gemini_envs: vec![json!({"id":"host-g","enabled":true})],
        ..Default::default()
    };
    let snapshot = vm2_schedcfg::build_config_snapshot(&input)
        .config_snapshot()
        .unwrap();
    assert!(
        snapshot
            .pools
            .iter()
            .all(|p| p.id.starts_with("__virtual_"))
    );
    assert!(
        snapshot
            .nodes
            .iter()
            .any(|n| n.node_key == "gemini_env:host-g")
    );
    assert!(
        engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: version,
                config_snapshot: snapshot,
            })
            .applied
    );
    super::fixtures::seed_gemini_model_test(engine, "gemini_env:host-g", "gemini-3.1-flash-image");
}

#[test]
fn google_seed_matches_image_registry() {
    let seed = vm2_catalog::gemini::seed("2026-12-19T00:00:00Z");
    for spec in gateway_ir::IMAGE_MODELS
        .iter()
        .filter(|m| m.provider == gateway_ir::ImageProvider::Google)
    {
        let row = &seed["models"][spec.id];
        assert_eq!(row["id"], spec.id);
        assert_eq!(row["display_name"], spec.display_name);
        assert_eq!(row["aliases"], json!(spec.aliases));
        assert_eq!(row["sort"], spec.sort);
    }
}

async fn seed(pg: &TestPg) {
    seed_e2e_pg(&pg.pool, STANDARD, "http://127.0.0.1:1").await;
    let client = pg.pool.get().await.unwrap();
    client
        .batch_execute("UPDATE api_keys SET allowed_models = 'legacy,not-json'")
        .await
        .unwrap();
    client.batch_execute(MIGRATION).await.unwrap();
    client
        .batch_execute("ALTER TABLE usage_logs DROP COLUMN image_billing_snapshot")
        .await
        .unwrap();
    client
        .batch_execute(include_str!(
            "../../../../../migrations/008_scheduler_center.sql"
        ))
        .await
        .unwrap();
    client
        .batch_execute(include_str!(
            "../../../../../migrations/044_image_billing.sql"
        ))
        .await
        .unwrap();
    let row = client
        .query_one(
            "SELECT key_mode, allowed_models, image_billing IS NULL FROM api_keys",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "standard");
    assert_eq!(row.get::<_, String>(1), "legacy,not-json");
    assert!(row.get::<_, bool>(2));
    let hash = hmac_sha256_hex(
        resolve_api_key_hash_secret(None).as_bytes(),
        IMAGE.as_bytes(),
    );
    client
        .execute(
            r#"INSERT INTO api_keys (id, key, key_hash, key_mode, allowed_models,
                                 pool_binding_mode, default_pool_id, image_billing, rpm)
           VALUES ('images', 'redacted', $1, 'image_only',
                   '["gpt-image-2.6-flare","gemini-3.1-flash-image","gpt-image-2"]',
                   'strict_pool', 'p1', '{"mode":"per_image","unit_price_usd":0.04}', 1)"#,
            &[&hash],
        )
        .await
        .unwrap();
    client.batch_execute(
        "INSERT INTO api_key_pool_bindings (api_key_id,pool_id,is_default) VALUES ('images','p1',1)",
    ).await.unwrap();
}

#[tokio::test]
async fn image_key_migration_preserves_legacy_text_and_enforces_exclusive_policy() {
    let Some(pg) = TestPg::open("image_policy").await else {
        return;
    };
    seed(&pg).await;
    let client = pg.pool.get().await.unwrap();
    for assignment in [
        "key_mode='standard'",
        "key_mode='unknown'",
        "default_pool_id=NULL",
        "default_pool_id=' '",
        "pool_binding_mode='legacy_scope'",
        "vm_pool_id='vm'",
        "permission_tier='resource'",
        r#"allowed_vms='["vm"]'"#,
        r#"allowed_gemini_envs='["env"]'"#,
        r#"allowed_endpoints='["ep"]'"#,
        "allowed_models='[]'",
        "image_billing=NULL",
        "image_billing='{}'",
        r#"image_billing='{"mode":"actual","unit_price_usd":1}'"#,
        r#"image_billing='{"mode":"per_request","model_prices_usd":[]}'"#,
        r#"image_billing='{"mode":"per_image","unit_price_usd":"1"}'"#,
        r#"image_billing='{"mode":"per_image","extra":1}'"#,
    ] {
        let err = client
            .execute(
                &format!("UPDATE api_keys SET {assignment} WHERE id='images'"),
                &[],
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.as_db_error().unwrap().constraint(),
            Some("api_keys_image_policy_ck"),
            "{assignment}"
        );
    }
    client
        .batch_execute(include_str!(
            "../../../../../migrations/059_image_key_all_resources.sql"
        ))
        .await
        .unwrap();
    for assignment in [
        "pool_binding_mode='all_resources'",
        "pool_binding_mode='other',default_pool_id=NULL",
        "default_pool_id=NULL",
    ] {
        let err = client
            .execute(
                &format!("UPDATE api_keys SET {assignment} WHERE id='images'"),
                &[],
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.as_db_error().unwrap().constraint(),
            Some("api_keys_image_policy_ck"),
            "{assignment}"
        );
    }
    client
        .execute(
            "UPDATE api_keys SET pool_binding_mode='all_resources',default_pool_id=NULL WHERE id='images'",
            &[],
        )
        .await
        .unwrap();
    for billing in [
        r#"{"mode":"actual"}"#,
        r#"{"mode":"per_request","model_prices_usd":{"gpt-image-2":0.1}}"#,
        r#"{"mode":"per_image"}"#,
    ] {
        client
            .execute(
                "UPDATE api_keys SET image_billing=$1::text::jsonb WHERE id='images'",
                &[&billing],
            )
            .await
            .unwrap();
    }
    drop(client);
    pg.cleanup().await;
}

async fn image_runtime(pg: &TestPg, tmp: &TempDir) -> WiredGatewayRuntime {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    image_runtime_with_engine(pg, tmp, engine).await
}

async fn image_runtime_with_engine(
    pg: &TestPg,
    tmp: &TempDir,
    engine: Arc<SchedulerEngine>,
) -> WiredGatewayRuntime {
    std::fs::write(tmp.path.join("routing.json"), "{}").unwrap();
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: tmp.path.clone(),
        routing_file: tmp.path.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        redis_url: std::env::var("TEST_REDIS_URL").ok(),
        redis_key_prefix: format!("{}:", pg.schema),
        external_topology: true,
        ..Default::default()
    };
    let mut wired = WiredGatewayRuntime::open(&cfg, engine).await.unwrap();
    wired.dataplane.fleet_store = Arc::new(ImageFleet(wired.dataplane.fleet_store.clone(), false));
    wired
}

async fn migrated_store(pg: &TestPg) -> vm2_store::Store {
    use vm2_store::migrations::{LockScope, MigrateOptions, MigrationSource, apply_migrations};
    apply_migrations(
        &gateway_store::StoreConfig {
            database_url: Some(pg.url.clone()),
            ..Default::default()
        },
        &MigrateOptions {
            source: MigrationSource::Embedded,
            lock_scope: LockScope::Schema,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    vm2_store::Store::new(
        vm2_store::pool::Db::from_pool(pg.pool.clone()),
        Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    )
}

async fn aggregate(
    deps: &vm2_panel::usage::UsageDeps,
    state: &vm2_panel::aggregator::AggState,
    full_backfill: bool,
) -> vm2_panel::aggregator::AggResult {
    use vm2_panel::aggregator::{AggOptions, run_aggregation};
    loop {
        let opts = AggOptions {
            full_backfill,
            ..Default::default()
        };
        let r = run_aggregation(deps, state, opts).await.unwrap();
        if r.reason != Some("lock_busy") {
            return r;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn settled_spend_matches_key_logs_slots_and_rollups() {
    use gateway_store::{
        ApiKeyAuthRecord, AuthStore, BillingDelta, CredentialLifecycleDelta, KeyUsagePeriodSpec,
        LogSink, SidebandObservabilitySink, UsageLogRow,
    };
    use gateway_upstream::{PriceCatalog, UnifiedPricingInput};
    use vm2_panel::{
        aggregator,
        billing_stats::{BillingStats, shanghai_day_start_iso},
        handlers::{request_logs, statistics, usage_logs},
        slot_usage,
        usage::UsageDeps,
        usage_stats::UsageStats,
    };
    let Some(pg) = TestPg::open("settled_spend").await else {
        return;
    };
    let store = migrated_store(&pg).await;
    let tmp = TempDir::new("settled-spend");
    let mut wired = image_runtime(&pg, &tmp).await;
    wired.stop_background_jobs();
    let now = store.now_ms();
    let deps = Arc::new(UsageDeps::new(store.clone()));
    let stats = UsageStats::new(store.clone());
    let catalog = PriceCatalog::new();
    catalog.update_from_settings_json(
        Some(&json!({"openai/deepseek-chat":{"input":1,"output":2,"cache_read":0.1}})),
        None,
    );
    let key = ApiKeyAuthRecord {
        rate_multiplier: 1.5,
        ..Default::default()
    };
    let today = shanghai_day_start_iso(now);
    let mut expected_today = 0.0;
    let mut expected = 0.0;
    for (model, via, status, stream, usage, want) in [
        (
            "claude-sonnet-4-6",
            "crag-uds",
            200,
            false,
            json!({
                "input_tokens":800000, "output_tokens":20000, "cache_read_input_tokens":100000,
                "cache_creation_input_tokens":72000, "cache_creation":{"ephemeral_5m_input_tokens":72000},
                "server_tool_use":{"web_search_requests":2}
            }),
            4.53,
        ),
        (
            "gpt-5.4",
            "codex-uds",
            499,
            true,
            json!({
                "input_tokens":1028,"output_tokens":10,"input_tokens_details":{"cached_tokens":112},
                "service_tier":"flex"
            }),
            0.00185184,
        ),
        (
            "gemini-4-carbon",
            "craggemini",
            200,
            true,
            json!({"input_tokens":200000,"output_tokens":10000}),
            4.5,
        ),
        (
            "gemini-3.1-flash-image",
            "gemini-images",
            200,
            false,
            json!({"promptTokenCount":20,"candidatesTokenCount":80,"totalTokenCount":100,
                   "candidatesTokensDetails":[{"modality":"IMAGE","tokenCount":80}]}),
            0.007215,
        ),
        (
            "video_understanding",
            "codex-video",
            200,
            false,
            Value::Null,
            0.03,
        ),
        (
            "sound.generate_audio",
            "codex-sound",
            200,
            false,
            Value::Null,
            0.21,
        ),
        (
            "deepseek-chat",
            "api-direct",
            200,
            false,
            json!({"prompt_tokens":400000,"completion_tokens":50000}),
            0.75,
        ),
        ("failed", "api-direct", 502, false, Value::Null, 0.0),
    ] {
        let mut input = UnifiedPricingInput::from_wire_usage_json(&usage);
        input.channel.via = Some(via.into());
        let (base, charged) = match via {
            "codex-video" => (0.02, 0.03),
            "codex-sound" => (0.14, 0.21),
            _ if status >= 500 => (0.0, 0.0),
            _ => {
                let cost = if via == "gemini-images" {
                    catalog
                        .standard_image_cost(&key, model, &usage, now)
                        .unwrap()
                } else {
                    catalog.calculate_cost(model, &input, key.rate_multiplier, now)
                };
                assert!(cost.known, "{model}");
                (cost.total_cost, cost.actual_cost)
            }
        };
        assert_eq!(charged, want, "{model}");
        pg.pool
            .get()
            .await
            .unwrap()
            .execute("INSERT INTO api_keys(id,key) VALUES($1,$1)", &[&model])
            .await
            .unwrap();
        let row = UsageLogRow {
            id: model.into(),
            request_id: model.into(),
            model: Some(model.into()),
            via: Some(via.into()),
            status: Some(status),
            stream: Some(i32::from(stream)),
            created_at: vm2_store::jscompat_local::iso_from_ms(
                now - if stream { 7_200_000 } else { 1 },
            ),
            api_key_id: Some(model.into()),
            vm_id: Some(model.into()),
            account_id: Some(format!("acct-{model}")),
            input_tokens: input.input_tokens as i64,
            output_tokens: input.output_tokens as i64,
            cache_read_tokens: input.cache_read_tokens as i64,
            cache_creation_tokens: Some(input.cache_creation_tokens as i64),
            cache_creation_5m_tokens: input.cache_creation_5m_tokens as i64,
            service_tier: input.service_tier,
            rate_multiplier: Some(key.rate_multiplier),
            total_cost: Some(base),
            actual_cost: Some(charged),
            ..Default::default()
        };
        if row.created_at >= today {
            expected_today += charged;
        }
        wired
            .store
            .observability
            .record_lifecycle_delta(CredentialLifecycleDelta::from_usage_log(&row).unwrap());
        wired.store.logs.enqueue_usage(row);
        if charged > 0.0 {
            wired
                .store
                .auth
                .record_billing_delta(BillingDelta {
                    api_key_id: model.into(),
                    requests: 1,
                    cost_usd: charged,
                    now_ms: now as u64,
                    force_sync_flush: true,
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        expected += charged;
    }
    wired
        .store
        .logs
        .drain(std::time::Duration::from_secs(5))
        .await
        .unwrap();
    wired.store.observability.flush().await.unwrap();
    wired.store.auth.drain_billing().await.unwrap();
    let check = |place: &str, got: f64, want: f64| {
        assert!((got - want).abs() < 1e-9, "{place}: {got} vs {want}")
    };
    let rows = pg
        .pool
        .get()
        .await
        .unwrap()
        .query(
            "SELECT k.id, k.quota_used, u.actual_cost, l.actual_cost AS lifecycle_cost, u.total_cost FROM api_keys k
         JOIN usage_logs u ON u.api_key_id=k.id
         LEFT JOIN credential_lifecycles l ON l.external_account_id=u.account_id",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 8);
    let billed = statistics::billing_data(&deps, None, None, None, true)
        .await
        .unwrap();
    for row in &rows {
        let model: &str = row.get(0);
        let debit: f64 = row.get(1);
        check(model, row.get(2), debit);
        check("lifecycle", row.get(3), debit);
        let detail = vm2_panel::logview::to_usage_log_row(
            &vm2_panel::pgrow::row_json(row),
            &Default::default(),
            vec![],
            &[],
            &[],
        );
        check(
            "log detail",
            detail["actualCostUsd"].as_f64().unwrap(),
            debit,
        );
        let key = stats.key_usage_stats(Some(model), 7.0).await.unwrap();
        let slot = slot_usage::cost_by_model(&store, Some(model), None, None)
            .await
            .unwrap();
        let usage = wired
            .store
            .auth
            .key_usage_periods(
                model,
                &[KeyUsagePeriodSpec {
                    name: "week".into(),
                    since: vm2_store::jscompat_local::iso_from_ms(now - 604_800_000),
                }],
            )
            .await
            .unwrap();
        check(
            "key stats",
            key["history"][0]["total_cost"].as_f64().unwrap(),
            debit,
        );
        check("slot", slot[0]["total_cost"].as_f64().unwrap(), debit);
        check("self usage", usage["week"].cost, debit);
        let item = billed["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["api_key_id"] == model)
            .unwrap();
        check("billing", item["cost_usd"].as_f64().unwrap(), debit);
        eprintln!("{model} ${debit:.8}");
    }
    let summary = usage_logs::summary_data(&deps, &Default::default())
        .await
        .unwrap();
    check(
        "summary",
        summary["totalActualCost"].as_f64().unwrap(),
        expected,
    );
    let overview = usage_logs::overview_data(&deps, "Asia/Shanghai", None, now)
        .await
        .unwrap();
    check(
        "today",
        overview["todayActualCost"].as_f64().unwrap(),
        expected_today,
    );
    let tomorrow = usage_logs::overview_data(&deps, "Asia/Shanghai", None, now + 86_400_000)
        .await
        .unwrap();
    check(
        "yesterday",
        tomorrow["yesterdayActualCost"].as_f64().unwrap(),
        expected_today,
    );
    for sealed in [false, true] {
        if sealed {
            aggregate(&deps, &aggregator::AggState::new(), true).await;
            assert!(
                aggregator::totals_from_rollup(&deps)
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        let dashboard = BillingStats::new(deps.clone())
            .compute(&[], now, true)
            .await
            .unwrap();
        let totals = request_logs::totals(&deps).await.unwrap();
        let chart =
            statistics::statistics_data(&deps, "7days", "model", "Asia/Shanghai", None, now)
                .await
                .unwrap();
        let leaders =
            statistics::leaderboard_data(&deps, "7days", "model", 8, "Asia/Shanghai", None, now)
                .await
                .unwrap();
        for row in &rows {
            let model: &str = row.get(0);
            let debit: f64 = row.get(1);
            let by_id = |r: &&Value| r["id"] == model;
            let leader = leaders["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(by_id)
                .unwrap();
            let series = chart["series"]
                .as_array()
                .unwrap()
                .iter()
                .find(by_id)
                .unwrap();
            let key = series["dataKey"].as_str().unwrap();
            let account = dashboard["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["account_id"] == format!("acct-{model}"))
                .unwrap();
            check(
                "leaderboard",
                leader["totalActualCost"].as_f64().unwrap(),
                debit,
            );
            check(
                "model",
                chart["seriesTotals"][key]["actualCost"].as_f64().unwrap(),
                debit,
            );
            check("account", account["total_cost"].as_f64().unwrap(), debit);
        }
        check(
            "dashboard",
            dashboard["total"]["total_cost"].as_f64().unwrap(),
            expected,
        );
        check(
            "request logs",
            totals["total_cost"].as_f64().unwrap(),
            expected,
        );
        check(
            "statistics",
            chart["totals"]["actualCost"].as_f64().unwrap(),
            expected,
        );
        check(
            "series",
            chart["seriesTotals"]
                .as_object()
                .unwrap()
                .values()
                .map(|v| v["actualCost"].as_f64().unwrap())
                .sum(),
            expected,
        );
    }
    drop(wired);
    pg.cleanup().await;
}

#[tokio::test]
async fn statistics_reconcile_with_usage_logs_across_rollup_boundaries() {
    use vm2_panel::{
        aggregator::{self, AggState},
        handlers::{statistics, usage_logs},
        usage::UsageDeps,
    };
    const TZ: &str = "Asia/Shanghai";
    const NOW: &str = "2026-12-17T03:20:00.000Z";
    const WINDOWS: [(&str, &str); 4] = [
        ("today", "2026-12-16T16:00:00.000Z"),
        ("7days", "2026-12-10T16:00:00.000Z"),
        ("30days", "2026-11-17T16:00:00.000Z"),
        ("thisMonth", "2026-11-30T16:00:00.000Z"),
    ];
    const SCOPES: [(Option<&str>, &str); 3] = [
        (None, "TRUE"),
        (
            Some("u1"),
            "(user_id = 'u1' OR api_key_id = 'k1' OR vm_owner_user_id = 'u1')",
        ),
        (Some("keys:k0,k2"), "api_key_id IN ('k0', 'k2')"),
    ];
    fn near(path: &str, a: &Value, b: &Value) {
        match (a, b) {
            (Value::Object(x), Value::Object(y)) => {
                assert!(x.keys().eq(y.keys()), "{path}: {a} vs {b}");
                x.iter()
                    .for_each(|(k, v)| near(&format!("{path}.{k}"), v, &y[k]));
            }
            (Value::Array(x), Value::Array(y)) => {
                assert_eq!(x.len(), y.len(), "{path}");
                x.iter()
                    .zip(y)
                    .enumerate()
                    .for_each(|(i, (v, w))| near(&format!("{path}[{i}]"), v, w));
            }
            _ => match (a.as_f64(), b.as_f64()) {
                (Some(x), Some(y)) => assert!((x - y).abs() < 1e-6, "{path}: {x} vs {y}"),
                _ => assert_eq!(a, b, "{path}"),
            },
        }
    }
    let sum = |rows: &Value, key: &str| -> f64 {
        let add = |v: &Value| v[key].as_f64().unwrap();
        match rows {
            Value::Array(a) => a.iter().map(add).sum(),
            v => v.as_object().unwrap().values().map(add).sum(),
        }
    };
    let Some(pg) = TestPg::open("stats_reconcile").await else {
        return;
    };
    let deps = UsageDeps::new(migrated_store(&pg).await);
    let now = vm2_store::jscompat_local::parse_date_ms(NOW).unwrap();
    let c = pg.pool.get().await.unwrap();
    c.batch_execute(&format!(
        "INSERT INTO api_keys (id, key, user_id) VALUES ('k0','k0','u0'), ('k1','k1','u1'), ('k2','k2','u2');
         INSERT INTO vms (id, name, owner_user_id, vm_json) VALUES ('vm-1','one','u1','{{}}'), ('vm-2','two','u2','{{}}');
         INSERT INTO gemini_environment_owners (env_id, owner_user_id) VALUES ('env', 'u1');
         INSERT INTO usage_logs (id, request_id, created_at, status, error_code, user_id, api_key_id, vm_id,
           vm_owner_user_id, via, model, input_tokens, output_tokens, cache_read_tokens,
           cache_creation_tokens, duration_ms, first_token_ms, total_cost, actual_cost)
         SELECT 'r'||g, 'r'||g,
           COALESCE((ARRAY['2026-12-16T16:00:00.000Z','2026-12-16T15:59:59.999Z','2026-12-17T00:00:00.000Z',
             '2026-12-16T23:59:59.999Z','2026-11-30T16:00:00.000Z','2026-11-30T15:59:59.999Z'])[g],
             to_char(to_timestamp({now} / 1000.0 - (g - 6) * 2820) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')),
           CASE WHEN g % 17 = 0 THEN 502 WHEN g % 19 = 0 THEN NULL ELSE 200 END,
           CASE WHEN g % 23 = 0 THEN 'upstream_error' END,
           CASE WHEN g % 13 = 0 THEN NULL ELSE 'u'||(g % 3) END,
           CASE WHEN g % 29 = 0 THEN NULL ELSE 'k'||(g / 3 % 3) END,
           (ARRAY['vm-1','vm-2','env','gemini:env',NULL])[g % 5 + 1],
           (ARRAY['u1','u2','u1','u1',NULL])[g % 5 + 1],
           (ARRAY['crag-uds','crag-uds','gemini-images','craggemini','api-direct'])[g % 5 + 1],
           CASE WHEN g % 31 = 0 THEN NULL WHEN g % 37 = 0 THEN '' ELSE 'model-'||(g % 11) END,
           100 + g, 10 + g % 7, g % 300, g % 40, CASE WHEN g % 7 > 0 THEN 900 + g END,
           CASE WHEN g % 9 > 0 THEN 80 + g % 50 END, 0.01 * (g % 97) + 0.5, 0.013 * (g % 89) + 0.0001 * g
         FROM generate_series(1, 1070) g"
    ))
    .await
    .unwrap();
    let agg = AggState::new();
    let mut before: Vec<Value> = Vec::new();
    let mut month = Value::Null;
    for phase in ["raw", "rollup", "late row", "retention", "re-aggregated"] {
        match phase {
            "rollup" => {
                let r = aggregate(&deps, &agg, false).await;
                assert_eq!(r.latest_at, "2026-12-17T02:33:00.000Z");
            }
            "late row" => c
                .batch_execute(
                    "INSERT INTO usage_logs (id, request_id, created_at, status, user_id, api_key_id, vm_id, via, model, total_cost, actual_cost)
                     VALUES ('late', 'late', '2026-12-17T01:40:00.000Z', 200, 'u1', 'k1', 'env', 'gemini-images', 'model-3', 2, 7)",
                )
                .await
                .unwrap(),
            "retention" => {
                aggregate(&deps, &agg, false).await;
                month = statistics::statistics_data(&deps, "thisMonth", "model", TZ, None, now)
                    .await
                    .unwrap();
                c.batch_execute(
                    "DELETE FROM usage_logs WHERE created_at < '2026-12-10T06:30:00.000Z';
                     INSERT INTO settings (key, value) VALUES ('usage_logs_pruned_through', '\"2026-12-10T06:30:00.000Z\"')",
                )
                .await
                .unwrap();
                let since = vm2_store::jscompat_local::parse_date_ms("2026-12-10T00:00:00.000Z");
                assert!(
                    aggregator::reset_watermark_before(&deps, &agg, since)
                        .await
                        .unwrap()
                );
            }
            "re-aggregated" => {
                aggregate(&deps, &agg, false).await;
            }
            _ => {}
        }
        let pruned = matches!(phase, "retention" | "re-aggregated");
        if pruned {
            let kept = statistics::statistics_data(&deps, "thisMonth", "model", TZ, None, now)
                .await
                .unwrap();
            near(phase, &kept, &month);
        }
        let mut seen: Vec<Value> = Vec::new();
        for (owner, scope) in SCOPES {
            for (range, since) in WINDOWS {
                let row = c
                    .query_one(
                        &format!(
                            "SELECT COALESCE(SUM(actual_cost), 0), COALESCE(SUM(total_cost), 0), COUNT(*)::float8
                             FROM usage_logs WHERE created_at >= $1 AND created_at < $2 AND {scope}"
                        ),
                        &[&since, &NOW],
                    )
                    .await
                    .unwrap();
                let (actual, base, requests): (f64, f64, f64) =
                    (row.get(0), row.get(1), row.get(2));
                assert!((actual - base).abs() > 0.01);
                let long = matches!(range, "30days" | "thisMonth");
                if owner.is_none() {
                    eprintln!(
                        "{phase} {range}: requests={requests} actual={actual:.4} base={base:.4}"
                    );
                }
                if range == "today" {
                    let o = usage_logs::overview_data(&deps, TZ, owner, now)
                        .await
                        .unwrap();
                    near("overview", &o["todayActualCost"], &json!(actual));
                    near("overview", &o["todayRequests"], &json!(requests));
                }
                if owner != Some("keys:k0,k2") {
                    let billed =
                        statistics::billing_data(&deps, owner, Some(since), Some(NOW), true).await;
                    near(
                        "billing",
                        &billed.unwrap()["totals"]["cost_usd"],
                        &json!(actual),
                    );
                }
                for dim in ["user", "key", "model", "vm"] {
                    let at = format!("{phase} {owner:?} {range} {dim}");
                    let chart = statistics::statistics_data(&deps, range, dim, TZ, owner, now)
                        .await
                        .unwrap();
                    let board =
                        statistics::leaderboard_data(&deps, range, dim, 100, TZ, owner, now)
                            .await
                            .unwrap();
                    let rolled = owner.is_none() && dim == "model";
                    let partial = pruned && long && !rolled;
                    assert_eq!(chart["detailSince"].is_string(), partial, "{at}");
                    assert_eq!(board["detailSince"].is_string(), partial, "{at}");
                    if !(pruned && long && rolled) {
                        let (series, entries) = (&chart["seriesTotals"], &board["entries"]);
                        near(&at, &json!(sum(series, "actualCost")), &json!(actual));
                        near(&at, &json!(sum(series, "requests")), &json!(requests));
                        near(&at, &json!(sum(entries, "totalActualCost")), &json!(actual));
                        near(&at, &json!(sum(entries, "totalCost")), &json!(base));
                        near(&at, &json!(sum(entries, "totalRequests")), &json!(requests));
                    }
                    if !(pruned && long && owner.is_none()) {
                        near(&at, &chart["totals"]["actualCost"], &json!(actual));
                    }
                    let points: f64 = chart["metrics"]["actualCost"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .flat_map(|p| p.as_object().unwrap().values().filter_map(Value::as_f64))
                        .sum();
                    let series = sum(&chart["seriesTotals"], "actualCost");
                    near(&at, &json!(points), &json!(series));
                    if dim == "vm" {
                        let ids: Vec<&str> = board["entries"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|e| e["id"].as_str().unwrap())
                            .collect();
                        assert!(ids.contains(&"gemini:env") && !ids.contains(&"env"), "{at}");
                        assert_eq!(ids.contains(&"vm-2"), owner != Some("u1"), "{at}");
                    }
                    seen.push(json!([chart, board]));
                }
            }
        }
        if phase == "rollup" {
            near(phase, &json!(seen), &json!(before));
        }
        before = seen;
    }
    drop(c);
    pg.cleanup().await;
}

#[tokio::test]
async fn image_key_pool_writes_require_an_atomic_editor_transaction() {
    use vm2_panel::{
        config::{Env, PanelConfig},
        p7,
        state::PanelStateBuilder,
        store::{MemorySessions, MemorySettings, MemoryUsers},
    };
    let Some(pg) = TestPg::open("image_pools").await else {
        return;
    };
    let store = migrated_store(&pg).await;
    let client = pg.pool.get().await.unwrap();
    client.batch_execute("INSERT INTO scheduler_pools (id,slug,name,description,enabled,provider_scope,created_at,updated_at) VALUES ('p1','p1','first','',1,'mixed','now','now'), ('p2','p2','second','',1,'google','now','now')").await.unwrap();
    let image = vm2_store::repos::api_keys::ApiKeyRecord {
        id: "image-test".into(),
        key: "redacted".into(),
        key_mode: "image_only".into(),
        name: Some("fixture".into()),
        status: Some("active".into()),
        category: Some("oauth".into()),
        group_type: Some("all".into()),
        permission_tier: Some("platform".into()),
        pool_binding_mode: Some("strict_pool".into()),
        default_pool_id: Some("p1".into()),
        allowed_models: Some(r#"["gpt-image-2"]"#.into()),
        image_billing: Some(json!({"mode":"per_image","unit_price_usd":0.04})),
        created_at: Some(store.now_iso()),
        updated_at: Some(store.now_iso()),
        max_concurrency: Some(1),
        ..Default::default()
    };
    client.batch_execute("UPDATE scheduler_pools SET provider_scope='openai' WHERE id='p1';
        UPDATE scheduler_pools SET allowed_models_json='[\"nano-banana-2\"]' WHERE id='p2';
        INSERT INTO scheduler_pool_members (pool_id,node_type,node_id,created_at,updated_at) VALUES
        ('p1','codex_vm','o','now','now'), ('p1','codex_vm','free','now','now'), ('p2','gemini_env','g','now','now')").await.unwrap();
    let tmp = TempDir::new("image-editor");
    let mut wired = image_runtime(&pg, &tmp).await;
    image_topology(&wired.dataplane.engine, false);
    let mut p10 = vm2_panel::p10::P10Deps::new(&tmp.path);
    p10.image_keys = Some(Arc::new(wired.dataplane.clone()));
    let save = |pools: Vec<String>| {
        let store = store.clone();
        let image = image.clone();
        let dp = wired.dataplane.clone();
        async move {
            gateway_bin::validate_and_save_image_policy(&dp, &store, &image, &pools, true).await
        }
    };
    assert_eq!(save(vec!["p2".into()]).await.unwrap_err().status, Some(422));
    client.batch_execute("ALTER TABLE api_key_pool_bindings ADD CONSTRAINT fail_second_binding CHECK (pool_id <> 'p2')").await.unwrap();
    assert!(save(vec!["p1".into(), "p2".into()]).await.is_err());
    assert!(
        store
            .api_keys()
            .get_by_id(&image.id)
            .await
            .unwrap()
            .is_none()
    );
    client
        .batch_execute("ALTER TABLE api_key_pool_bindings DROP CONSTRAINT fail_second_binding")
        .await
        .unwrap();
    let created = save(vec!["p1".into(), "p2".into()]).await.unwrap();
    assert!(created.vm_pool_id.is_none());
    drop(client);
    let state = PanelStateBuilder::new(
        PanelConfig::from_env(Env::from_pairs([
            ("KIN_API_KEY", "sk-pools-master"),
            (
                "KIN_API_KEY_HASH_SECRET",
                resolve_api_key_hash_secret(None).as_str(),
            ),
            ("VM2API_ADMIN_PASSWORD", "test-password"),
        ])),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .p10(Arc::new(p10))
    .p7(Arc::new(p7::P7Deps {
        store: store.clone(),
        slots: Arc::new(p7::NoSlotViews),
        gemini: Arc::new(p7::NoGemini),
        scheduler: Arc::new(p7::NoSchedulerHooks),
        routing: Arc::new(p7::DefaultRouting),
        proxies: None,
        cluster: None,
        cluster_cache: Default::default(),
        machines: None,
    }))
    .data(vm2_panel::services::PanelData::new(
        store.clone(),
        Arc::new(vm2_panel::services::NoSlots),
    ))
    .usage(Arc::new(
        vm2_panel::usage::UsageDeps::new(store.clone()).with_price_engine(Arc::new(
            gateway_bin::cp_wire::panelwb::GatewayPriceEngine(
                wired.dataplane.price_catalog.clone(),
            ),
        )),
    ))
    .build();
    let app = vm2_panel::app::panel_app(state);
    let client = pg.pool.get().await.unwrap();
    client.batch_execute(r#"INSERT INTO image_billing_holds VALUES ('hold','image-test',0.08,now()+interval '1 minute','{}',NULL);
        INSERT INTO usage_logs(id,request_id,created_at,image_billing_snapshot,total_cost,actual_cost) VALUES
        ('locked','locked','2026-12-19T00:00:01.000Z','{"v":1,"locked":true,"mode":"per_image"}',0.08,0.08);
        INSERT INTO usage_logs(id,request_id,created_at,model,pricing_model,price_source,total_cost,actual_cost) VALUES
        ('media','media','2026-12-19T00:00:02.000Z','video_understanding.video_view','video_understanding.video_view','media_per_call',0.02,0.03),
        ('chat','chat','2026-12-19T00:00:03.000Z','gpt-5.4','gpt-5.4','builtin',9,9),
        ('old-chat','old-chat','2026-12-19T00:00:04.000Z','gpt-5.4','gpt-5.4',NULL,9,9)"#).await.unwrap();
    for (method, suffix, body) in [
        ("DELETE", "", "{}"),
        ("POST", "/reset-quota", "{}"),
        ("PATCH", "", r#"{"quota":0.01}"#),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(format!("/api/panel/api-keys/image-test{suffix}"))
            .header("authorization", "Bearer sk-pools-master")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let (status, _, resp) = resp_json_and_status(app.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(status, 409, "{method} {resp}");
        assert_eq!(resp["error"]["code"], "image_billing_inflight");
    }
    let locked = "SELECT to_jsonb(u)::text FROM usage_logs u WHERE id='locked'";
    let before: String = client.query_one(locked, &[]).await.unwrap().get(0);
    assert!(
        client
            .execute("UPDATE usage_logs SET actual_cost=1 WHERE id='locked'", &[])
            .await
            .is_err()
    );
    assert!(
        client
            .execute(
                "UPDATE usage_logs SET image_billing_snapshot=NULL WHERE id='locked'",
                &[]
            )
            .await
            .is_err()
    );
    for _ in 0..2 {
        let req = Request::post("/api/panel/pricing/reprice")
            .header("authorization", "Bearer sk-pools-master")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"since":"2026-12-19T00:00:00Z","until":"2026-12-19T00:01:00Z"}"#,
            ))
            .unwrap();
        let (status, _, body) = resp_json_and_status(app.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["data"]["skipped_locked"], 2);
        assert_eq!(body["data"]["rows"], 2);
        let costs = client
            .query(
                "SELECT total_cost, actual_cost FROM usage_logs WHERE id IN ('old-chat','media','chat') ORDER BY id",
                &[],
            )
            .await
            .unwrap();
        assert_eq!((costs[1].get(0), costs[1].get(1)), (Some(0.02), Some(0.03)));
        for chat in [&costs[0], &costs[2]] {
            assert_ne!(chat.get::<_, Option<f64>>(0), Some(9.0));
        }
        assert_eq!(
            client
                .query_one(locked, &[])
                .await
                .unwrap()
                .get::<_, String>(0),
            before
        );
    }
    client
        .batch_execute("DELETE FROM image_billing_holds; DELETE FROM usage_logs WHERE id IN ('locked','media','chat','old-chat')")
        .await
        .unwrap();
    drop(client);
    for (method, path) in [
        ("POST", "/api/panel/pools/p2/keys"),
        ("DELETE", "/api/panel/pools/p1/keys/image-test"),
        ("DELETE", "/api/panel/pools/p2?force=1"),
        ("DELETE", "/api/panel/pools/p1?migrate_to_pool_id=p2"),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer sk-pools-master")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"api_key_id":"image-test"}"#))
            .unwrap();
        let (status, _, body) = resp_json_and_status(app.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{method} {path} {body}");
        assert_eq!(body["error"]["code"], "image_key_binding_conflict");
    }
    let bindings = store
        .scheduler_pools()
        .list_bindings_by_key(&image.id)
        .await
        .unwrap();
    assert_eq!(bindings.len(), 2);
    assert!(bindings[0].is_default && !bindings[1].is_default);
    assert_eq!(bindings[0].pool_id, "p1");
    let edit = |key: &vm2_store::repos::api_keys::ApiKeyRecord| {
        let key = key.clone();
        let store = store.clone();
        let dp = wired.dataplane.clone();
        async move {
            gateway_bin::validate_and_save_image_policy(&dp, &store, &key, &["p1".into()], false)
                .await
        }
    };
    let mut invalid = created.clone();
    invalid.allowed_models = Some(r#"["gemini-3.1-flash-image"]"#.into());
    let error = edit(&invalid).await.unwrap_err();
    assert_eq!(error.code.as_deref(), Some("image_model_unroutable"));
    assert_eq!(error.status, Some(422));
    pg.pool
        .get()
        .await
        .unwrap()
        .batch_execute("UPDATE api_keys SET status='disabled',requests=42 WHERE id='image-test'")
        .await
        .unwrap();
    let updated = edit(&created).await.unwrap();
    assert_eq!(updated.status.as_deref(), Some("disabled"));
    assert_eq!(updated.requests, Some(42));
    assert!(updated.vm_pool_id.is_none());
    assert_eq!(
        store
            .scheduler_pools()
            .list_bindings_by_key(&image.id)
            .await
            .unwrap()
            .len(),
        1
    );
    panel_issue_and_call(&pg, &app, &mut wired, &tmp).await;
    wired.stop_background_jobs();
    pg.cleanup().await;
}

#[tokio::test]
async fn strict_pool_keeps_legacy_member_rules() {
    use vm2_panel::handlers::keys::image::ImageKeys;
    let Some(pg) = TestPg::open("image_strict").await else {
        return;
    };
    let store = migrated_store(&pg).await;
    pg.pool.get().await.unwrap().batch_execute("INSERT INTO scheduler_pools (id,slug,name,description,enabled,provider_scope,created_at,updated_at) VALUES ('p1','p1','strict','',1,'mixed','now','now');
        INSERT INTO scheduler_pool_members (pool_id,node_type,node_id,created_at,updated_at) VALUES
        ('p1','codex_vm','o','now','now'), ('p1','codex_vm','plat','now','now'), ('p1','gemini_env','host-g','now','now')").await.unwrap();
    let tmp = TempDir::new("image-strict");
    let mut wired = image_runtime(&pg, &tmp).await;
    let dp = &wired.dataplane;
    let member = |kind: &str, id: &str| json!({"node_key":format!("{kind}:{id}"),"node_type":kind,"node_id":id});
    let mut nodes = [
        member("codex_vm", "o"),
        member("codex_vm", "plat"),
        member("gemini_env", "host-g"),
    ];
    let pools = json!([{"id":"p1","members":nodes.clone()}]);
    for n in &mut nodes[..2] {
        n["provider"] = json!("openai");
        n["plan_tier"] = json!("plus");
    }
    nodes[1]["owner_id"] = json!("__platform__");
    nodes[2]["provider"] = json!("google");
    let version = dp.engine.config_snapshot().config_version() + 1;
    assert!(
        dp.engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: version,
                config_snapshot: serde_json::from_value(
                    json!({"config_version":version,"pools":pools,"nodes":nodes})
                )
                .unwrap(),
            })
            .applied
    );
    assert!(dp.fleet_store.get_vm("plat").unwrap().owner_id.is_none());
    assert!(dp.fleet_store.get_vm("host-g").is_none());
    let gpt = "gpt-image-2.6-flare";
    let record = vm2_store::repos::api_keys::ApiKeyRecord {
        id: "image-strict".into(),
        key: "redacted".into(),
        key_mode: "image_only".into(),
        name: Some("strict".into()),
        max_concurrency: Some(1),
        status: Some("active".into()),
        category: Some("oauth".into()),
        group_type: Some("all".into()),
        permission_tier: Some("platform".into()),
        pool_binding_mode: Some("strict_pool".into()),
        default_pool_id: Some("p1".into()),
        allowed_models: Some(format!(r#"["{gpt}"]"#)),
        image_billing: Some(json!({"mode":"actual"})),
        created_at: Some(store.now_iso()),
        updated_at: Some(store.now_iso()),
        ..Default::default()
    };
    let catalog = dp.candidates(&record, &["p1".into()], 1.0).await.unwrap();
    let model = |id: &str| {
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap()
            .clone()
    };
    let codex = model(gpt);
    assert_eq!(codex["pool_ids"], json!(["p1"]), "{codex}");
    assert_eq!(codex["actual_available"], true, "{codex}");
    let gemini = model("gemini-3.1-flash-image");
    assert_eq!(gemini["reason"], "no_eligible_pool", "{gemini}");
    let saved =
        gateway_bin::validate_and_save_image_policy(dp, &store, &record, &["p1".into()], true)
            .await
            .unwrap();
    assert_eq!(saved.image_billing, Some(json!({"mode":"actual"})));
    let saved =
        gateway_bin::validate_and_save_image_policy(dp, &store, &saved, &["p1".into()], false)
            .await
            .unwrap();
    let mut gemini_key = saved;
    gemini_key.allowed_models = Some(r#"["gemini-3.1-flash-image"]"#.into());
    let error =
        gateway_bin::validate_and_save_image_policy(dp, &store, &gemini_key, &["p1".into()], false)
            .await
            .unwrap_err();
    assert_eq!(error.code.as_deref(), Some("image_model_unroutable"));
    wired.stop_background_jobs();
    pg.cleanup().await;
}

fn wire_image_clients(wired: &mut WiredGatewayRuntime, tmp: &TempDir) {
    wire_image_clients_with_config(wired, tmp, Default::default());
}

fn wire_image_clients_with_config(
    wired: &mut WiredGatewayRuntime,
    tmp: &TempDir,
    config: gateway_upstream::FailoverConfig,
) {
    let dir = tmp.path.join("data/run");
    let dp = &mut wired.dataplane;
    let gemini = gateway_upstream::CragGeminiClient::new(
        tmp.path.clone(),
        dp.fleet_store.clone(),
        dp.failover.api_direct_client().clone(),
    )
    .with_host_socket(dir.join("craggemini.sock"))
    .with_craggemini_socket(dir.join("craggemini.sock"));
    dp.failover = Arc::new(
        gateway_upstream::FailoverRunner::with_config(
            dp.engine.clone(),
            dp.auth_store.clone(),
            dp.fleet_store.clone(),
            dp.log_sink.clone(),
            dp.pre_dispatch.clone(),
            dp.failover.crag_client().clone(),
            dp.failover.api_direct_client().clone(),
            config,
        )
        .with_codex_client(dp.failover.codex_client().clone())
        .with_gemini_client(Arc::new(gemini)),
    );
    wired
        .dataplane
        .engine
        .set_dataplane_owned_node_types(&DATAPLANE_NODE_TYPES);
}

async fn panel_request(app: &Router, req: Builder, body: Value) -> (u16, Value) {
    let req = req
        .header("authorization", "Bearer sk-pools-master")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (status, _, result) = resp_json_and_status(app.clone().oneshot(req).await.unwrap()).await;
    (status.as_u16(), result)
}

fn codex_image_response() -> Value {
    json!({
        "created": 1, "model": "gpt-image-2-codex", "size": "1024x1024",
        "quality": "low", "output_format": "png", "background": "opaque",
        "data": [{"b64_json": PNG}],
        "usage": {
            "input_tokens": 10, "output_tokens": 100, "total_tokens": 110,
            "input_tokens_details": {"text_tokens": 10, "image_tokens": 0},
            "output_tokens_details": {"image_tokens": 100}
        }
    })
}

#[cfg(unix)]
fn restrict_image_slot(engine: &SchedulerEngine, pause: bool) {
    engine.update_telemetry(scheduler_proto::TelemetryBatchRequest {
        source: scheduler_proto::TelemetrySource::ControlPlane,
        nodes: vec![scheduler_proto::NodeTelemetryUpdate {
            node_key: "codex_vm:o".into(),
            openai_degraded_restricted: Some(true),
            restrict_images_on_degraded: Some(pause),
            ..Default::default()
        }],
    });
}

#[cfg(unix)]
#[tokio::test]
async fn standard_image_stream_bills_json_only_when_an_image_is_delivered() {
    use axum::{Json, response::IntoResponse, routing::post};
    use futures_util::{StreamExt, stream};
    use gateway_store::LogSink;
    use http_body_util::BodyExt;
    use std::time::Duration;

    let Some(pg) = TestPg::open("standard_image_stream").await else {
        return;
    };
    seed(&pg).await;
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(
        "DELETE FROM api_key_pool_bindings WHERE api_key_id='ak_e2e_1';
        UPDATE api_keys SET allowed_models='[]' WHERE id='ak_e2e_1'",
    )
    .await
    .unwrap();
    let tmp = TempDir::new("standard-images");
    let dir = tmp.path.join("data/run");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = tokio::net::UnixListener::bind(dir.join("codex-kernel.sock")).unwrap();
    let expected = codex_image_response();
    let fixture = expected.clone();
    let mock = Router::new().route(
        "/internal/v1/accounts/o/ops/{op}",
        post(move |Json(v): Json<Value>| async move {
            let mut response = fixture;
            if v["body"]["prompt"] == "hang" {
                let image = format!(
                    "data: {{\"type\":\"image_generation.completed\",\"b64_json\":\"{PNG}\"}}\n\n"
                );
                let image = stream::once(async move { Ok::<_, std::io::Error>(image) });
                let body = Body::from_stream(image.chain(stream::pending()));
                return ([("content-type", "text/event-stream")], body).into_response();
            }
            if v["body"]["prompt"] == "empty" {
                response["data"] = json!([]);
            }
            ([("x-image-gen-primary-used-percent", "37")], Json(response)).into_response()
        }),
    );
    let server = tokio::spawn(async move { axum::serve(socket, mock).await.unwrap() });
    let mut wired = image_runtime(&pg, &tmp).await;
    wire_image_clients(&mut wired, &tmp);
    let engine = &wired.dataplane.engine;
    virtual_topology(engine);
    let app = build_gateway_router(GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(wired.dataplane.clone()),
    ));

    restrict_image_slot(engine, true);
    for stream in [false, true] {
        let request = Request::post("/v1/images/generations")
            .header("x-api-key", STANDARD)
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"model":"gpt-image-2","prompt":"draw","stream":stream}).to_string(),
            ))
            .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(2), app.clone().oneshot(request))
            .await
            .unwrap()
            .unwrap();
        let (status, _, body) = resp_json_and_status(response).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["error"]["code"], "openai_degraded_images_paused");
    }
    restrict_image_slot(engine, false);
    let mut baseline = None;
    for (kind, stream, prompt) in [
        ("generations", false, "draw"),
        ("generations", true, "draw"),
        ("edits", true, "edit"),
        ("generations", true, "empty"),
    ] {
        let mut body = json!({"model":"gpt-image-2", "prompt":prompt, "stream":stream});
        if kind == "edits" {
            body["images"] = json!([{"image_url":format!("data:image/png;base64,{PNG}")}]);
        }
        let request = Request::post(format!("/v1/images/{kind}"))
            .header("x-api-key", STANDARD)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let (parts, body) = app.clone().oneshot(request).await.unwrap().into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        let text = std::str::from_utf8(&bytes).unwrap();
        let mime = parts.headers["content-type"].to_str().unwrap();
        let id = parts.headers["x-request-id"].to_str().unwrap();
        wired
            .store
            .logs
            .flush_pending(Duration::from_secs(5))
            .await
            .unwrap();
        let row = db
            .query_one(
                "SELECT status, error_code, image_usage, actual_cost FROM usage_logs WHERE request_id=$1",
                &[&id],
            )
            .await
            .unwrap();
        let status = row.get::<_, i32>(0);
        let error = row.get::<_, Option<String>>(1);
        let usage = row
            .get::<_, Option<String>>(2)
            .map(|s| serde_json::from_str::<Value>(&s).unwrap());
        let cost = row.get::<_, Option<f64>>(3);
        let live = engine.live_snapshot();
        let node = live
            .nodes
            .iter()
            .find(|n| n.node_key == "codex_vm:o")
            .unwrap();
        assert_eq!(engine.health().active_leases, 0);
        assert_eq!(parts.headers["x-image-gen-primary-used-percent"], "37");
        if prompt == "empty" {
            assert_eq!(parts.status, StatusCode::BAD_GATEWAY);
            assert_eq!(status, 502);
            assert_eq!(error.as_deref(), Some("invalid_image_response"));
            assert!(usage.is_none() && cost.is_none());
            assert_eq!(node.consecutive_failures, 1);
            continue;
        }
        assert_eq!(parts.status, StatusCode::OK, "{text}");
        if stream {
            assert!(mime.starts_with("text/event-stream"));
            let event = if kind == "edits" {
                "image_edit.completed"
            } else {
                "image_generation.completed"
            };
            let data = text
                .strip_prefix(&format!("event: {event}\ndata: "))
                .unwrap();
            let completed: Value = serde_json::from_str(data).unwrap();
            assert_eq!(completed["b64_json"], PNG);
            assert_eq!(completed["usage"], expected["usage"]);
        } else {
            assert_eq!(serde_json::from_str::<Value>(text).unwrap(), expected);
            baseline = cost;
        }
        assert_eq!(node.consecutive_failures, 0);
        assert_eq!(status, 200);
        assert!(error.is_none());
        let mut logged = expected["usage"].clone();
        logged["image_usage_incomplete"] = json!(true);
        assert_eq!(usage.unwrap(), logged);
        assert!(cost.unwrap() > 0.0);
        assert_eq!(cost, baseline);
    }

    engine.unrest(scheduler_proto::UnrestRequest {
        node_key: "codex_vm:o".into(),
        model_scope: None,
        permanent_only: false,
        clear_ban: true,
        credential_replaced: false,
    });
    std::fs::write(
        tmp.path.join("routing.json"),
        r#"{"failover":{"total_retry_deadline_ms":2000,"stream_keepalive_ms":50}}"#,
    )
    .unwrap();
    wired.store.runtime_view.reload_routing_now();
    let request = Request::post("/v1/images/generations")
        .header("x-api-key", STANDARD)
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"model":"gpt-image-2","prompt":"hang","stream":true}"#,
        ))
        .unwrap();
    let (parts, body) = app.clone().oneshot(request).await.unwrap().into_parts();
    assert_eq!(parts.status, StatusCode::OK);
    let bytes = body.collect().await.unwrap().to_bytes();
    let text = std::str::from_utf8(&bytes).unwrap();
    let (image, rest) = text.split_once("\n\n").unwrap();
    assert!(image.contains(PNG), "{text}");
    let (beats, error) = rest.split_once("event: error\n").unwrap();
    assert!(beats.len() > 13 && beats.replace(": keepalive\n\n", "").is_empty());
    assert!(error.contains("image_stream_failed"), "{error}");
    until("the stalled stream is logged as failed", async || {
        wired
            .store
            .logs
            .flush_pending(Duration::from_secs(5))
            .await
            .unwrap();
        let id = parts.headers["x-request-id"].to_str().unwrap();
        db.query_opt(
            "SELECT 1 FROM usage_logs WHERE request_id=$1 AND status=502 AND COALESCE(actual_cost,0)=0",
            &[&id],
        )
        .await
        .unwrap()
        .is_some()
    })
    .await;
    assert_eq!(engine.health().active_leases, 0);
    wired.store.auth.drain_billing().await.unwrap();
    let key = db
        .query_one(
            "SELECT requests, quota_used FROM api_keys WHERE id='ak_e2e_1'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(key.get::<_, i64>(0), 3);
    assert!((key.get::<_, f64>(1) - 3.0 * baseline.unwrap()).abs() < 1e-9);
    server.abort();
    wired.stop_background_jobs();
    drop(db);
    pg.cleanup().await;
}

async fn panel_issue_and_call(
    pg: &TestPg,
    app: &Router,
    wired: &mut WiredGatewayRuntime,
    tmp: &TempDir,
) {
    use axum::{Json, routing::post};
    use gateway_bin::image_transport::{GatewayConnection, GatewayListener};
    use tokio::net::{TcpListener, UnixListener};
    let db = pg.pool.get().await.unwrap();
    db.batch_execute("UPDATE groups SET rate_multiplier=0 WHERE id=1")
        .await
        .unwrap();
    let (status, candidates) = panel_request(
        app,
        Request::get("/api/panel/models?purpose=image_only&pool_ids=p1,p2"),
        json!({}),
    )
    .await;
    assert_eq!(status, 200, "{}", candidates["error"]);
    assert_eq!(candidates["data"]["rate_multiplier"], 1.0);
    assert!(
        candidates["data"]["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["id"] == 1 && g["rate_multiplier"] == 1.0)
    );
    let (status, created) = panel_request(app, Request::post("/api/panel/api-keys"), json!({
        "name":"zero-rate", "key_mode":"image_only", "group_id":1, "pool_binding_mode":"strict_pool",
        "default_pool_id":"p1", "allowed_pool_ids":["p1"], "allowed_models":["gpt-image-2.6-flare"],
        "image_billing":{"mode":"actual"}
    })).await;
    assert_eq!(status, 201, "{}", created["error"]);
    let key = wired
        .dataplane
        .auth_store
        .authenticate_api_key(created["item"]["key"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(key.rate_multiplier, 1.0);
    assert_eq!(
        db.query_one("SELECT rate_multiplier FROM groups WHERE id=1", &[])
            .await
            .unwrap()
            .get::<_, f64>(0),
        0.0
    );
    db.batch_execute("UPDATE groups SET rate_multiplier=1.2 WHERE id=1")
        .await
        .unwrap();
    drop(db);
    let path = "/api/panel/api-keys";
    let (status, candidates) = panel_request(
        app,
        Request::get("/api/panel/models?purpose=image_only&pool_ids=p1,p2"),
        json!({}),
    )
    .await;
    assert_eq!(status, 200, "{}", candidates["error"]);
    let models = candidates["data"]["models"].as_array().unwrap();
    assert_eq!(candidates["data"]["rate_multiplier"], 1.2);
    assert!(
        models
            .iter()
            .any(|m| m["id"] == "gpt-image-2.6-flare" && m["actual_available"] == true)
    );
    assert!(models.iter().any(|m| m["id"] == "gemini-3.1-flash-image"
        && m["available"] == true
        && m["actual_available"] == false));
    let payload = json!({"name":"images","key_mode":"image_only","pool_binding_mode":"strict_pool","default_pool_id":"p1","allowed_pool_ids":["p1","p2"],"allowed_models":["gpt-image-2.6-flare"," MODELS/NANO-BANANA-2 "],"image_billing":{"mode":"per_image","unit_price_usd":0.04,"model_prices_usd":{"nano-banana-2":0.08}}});
    for (field, value, status) in [
        ("allowed_models", json!(["gpt-image-2.6"]), 400),
        ("allowed_pool_ids", json!(["p1"]), 422),
        ("image_billing", json!({"mode":"actual"}), 422),
        ("key", json!("invalid"), 400),
        ("image_billing", Value::Null, 400),
        ("group_id", json!(99999), 400),
    ] {
        let mut bad = payload.clone();
        bad[field] = value;
        assert_eq!(
            panel_request(app, Request::post(path), bad).await.0,
            status,
            "{field}"
        );
    }
    let (status, plain) = panel_request(app, Request::post(path), json!({"name":"standard"})).await;
    assert_eq!(status, 201, "{}", plain["error"]);
    assert_eq!(plain["item"]["key_mode"], "standard");
    assert!(plain["item"]["image_billing"].is_null());
    let normal_url = format!("{path}/{}", plain["item"]["id"].as_str().unwrap());
    assert_eq!(
        panel_request(
            app,
            Request::patch(&normal_url),
            json!({"key_mode":"image_only"})
        )
        .await
        .0,
        409
    );
    let (status, created) = panel_request(app, Request::post(path), payload.clone()).await;
    assert_eq!(status, 201, "{}", created["error"]);
    let item = &created["item"];
    let token = item["key"].as_str().unwrap();
    let key_id = item["id"].as_str().unwrap();
    let uri = format!("{path}/{key_id}");
    let version = item["image_config_version"].as_str().unwrap();
    let (status, list) = panel_request(app, Request::get(path), json!({})).await;
    assert_eq!(status, 200);
    let listed = list["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == key_id)
        .unwrap();
    assert!(listed["key"] != token);
    assert_eq!(listed["image_config_version"], version);
    assert_eq!(
        listed["image_billing"]["model_prices_usd"]["gemini-3.1-flash-image"],
        0.08
    );
    assert_eq!(listed["allowed_pool_ids"], json!(["p1", "p2"]));
    assert!(listed["vm_pool_id"].is_null());
    let patch = || Request::patch(&uri).header("if-match", format!("\"{version}\""));
    for field in [
        "allowed_pool_ids",
        "allowed_models",
        "image_billing",
        "default_pool_id",
    ] {
        assert_eq!(
            panel_request(app, patch(), json!({(field):null})).await.0,
            400
        );
    }
    assert_eq!(
        panel_request(app, patch(), json!({"key_mode":"standard"}))
            .await
            .0,
        409
    );
    let dir = tmp.path.join("data/run");
    std::fs::create_dir_all(&dir).unwrap();
    let codex = UnixListener::bind(dir.join("codex-kernel.sock")).unwrap();
    let google = UnixListener::bind(dir.join("craggemini.sock")).unwrap();
    let images = || async {
        Json(
            json!({"data":[{"b64_json":PNG}],"usage":{"input_tokens":10,"output_tokens":100,"input_tokens_details":{"text_tokens":10,"image_tokens":0},"output_tokens_details":{"image_tokens":100}}}),
        )
    };
    let mock = Router::new().route(
        "/internal/v1/accounts/o/ops/{op}",
        post(|| async { Json(codex_image_response()) }),
    );
    let gem = Router::new()
        .route(
            "/infer-admit",
            post(|| async { Json(json!({"allowed":true})) }),
        )
        .route("/internal/v1/accounts/account-g/images/{op}", post(images))
        .route(
            "/internal/v1/images/{op}",
            post(|headers: axum::http::HeaderMap| async move {
                assert_eq!(headers["x-account-id"], "host-g");
                Json(
                    json!({"data":[{"b64_json":PNG}],"usage":{"input_tokens":10,"output_tokens":100}}),
                )
            }),
        );
    let a = tokio::spawn(async move { axum::serve(codex, mock).await.unwrap() });
    let b = tokio::spawn(async move { axum::serve(google, gem).await.unwrap() });
    wire_image_clients(wired, tmp);
    let state = GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(wired.dataplane.clone()),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            GatewayListener(listener),
            build_gateway_router(state).into_make_service_with_connect_info::<GatewayConnection>(),
        )
        .await
        .unwrap()
    });
    let http = reqwest::Client::new();
    let list = || {
        http.get(format!("http://{addr}/v1/models"))
            .bearer_auth(token)
    };
    let res = list().send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(
        res.json::<Value>().await.unwrap()["data"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let post = |path: &str| {
        http.post(format!("http://{addr}/v1/{path}"))
            .bearer_auth(token)
    };
    let gpt = "gpt-image-2.6-flare";
    for body in [
        json!({"model":"gpt-image-2.6-sunburst","prompt":"draw"}),
        json!({"model":"gpt-5","prompt":"chat"}),
        json!({"model":gpt,"tools":[],"prompt":"draw"}),
    ] {
        assert!(
            post("images/generations")
                .json(&body)
                .send()
                .await
                .unwrap()
                .status()
                .is_client_error()
        );
    }
    let send = async |model: &str, op: &str| {
        let mut body = json!({"model":model,"prompt":"draw"});
        if op == "edits" {
            body["image"] = json!(format!("data:image/png;base64,{PNG}"));
        }
        let res = post(&format!("images/{op}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = res.status();
        let id = res.headers()["x-request-id"].to_str().unwrap().to_owned();
        let out = res.json::<Value>().await.unwrap();
        assert_eq!(status, 200, "{}", out["error"]);
        let db = pg.pool.get().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(row) = db
                    .query_opt(
                        "SELECT image_billing_snapshot FROM usage_logs WHERE request_id=$1",
                        &[&id],
                    )
                    .await
                    .unwrap()
                {
                    break row.get::<_, Value>(0);
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    };
    for op in ["generations", "edits"] {
        for (model, amount) in [(gpt, 0.04), ("nano-banana-2", 0.08)] {
            let snap = send(model, op).await;
            assert_eq!(snap["actual_usd"], amount);
            assert_eq!(snap["charged_requests"], 1);
        }
    }
    let change = || {
        panel_request(
            app,
            patch(),
            json!({"image_billing":{"mode":"per_request","unit_price_usd":0.12}}),
        )
    };
    let (left, right) = tokio::join!(change(), change());
    assert!(
        matches!((left.0, right.0), (200, 409) | (409, 200)),
        "{} {}",
        left.0,
        right.0
    );
    let updated = if left.0 == 200 { left.1 } else { right.1 };
    assert_eq!(send(gpt, "generations").await["actual_usd"], 0.12);
    let db = pg.pool.get().await.unwrap();
    let totals = db
        .query_one(
            "SELECT quota_used,quota_requests_used FROM api_keys WHERE id=$1",
            &[&key_id],
        )
        .await
        .unwrap();
    assert_eq!(totals.get::<_, f64>(0), 0.36);
    assert_eq!(totals.get::<_, i64>(1), 5);
    let fresh = updated["item"]["image_config_version"].as_str().unwrap();
    let (status, _) = panel_request(
        app,
        Request::patch(&uri).header("if-match", fresh),
        json!({"allowed_models":[gpt],"image_billing":{"mode":"actual"}}),
    )
    .await;
    assert_eq!(status, 200);
    let snap = send(gpt, "generations").await;
    assert_eq!(snap["rate_multiplier"], 1.2);
    assert!(snap["actual_usd"].as_f64().unwrap() > 0.);
    let history = "SELECT jsonb_agg(image_billing_snapshot ORDER BY request_id) FROM usage_logs WHERE api_key_id=$1";
    let before = db
        .query_one(history, &[&key_id])
        .await
        .unwrap()
        .get::<_, Value>(0);
    for _ in 0..2 {
        let (status, body) = panel_request(
            app,
            Request::post("/api/panel/pricing/reprice"),
            json!({"since":"2020-01-01T00:00:00Z","until":"2035-01-01T00:00:00Z"}),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["skipped_locked"], 6);
        assert_eq!(
            db.query_one(history, &[&key_id])
                .await
                .unwrap()
                .get::<_, Value>(0),
            before
        );
    }
    db.batch_execute(
        "UPDATE scheduler_pools SET provider_scope='mixed' WHERE id='p1';
        INSERT INTO scheduler_pool_members(pool_id,node_type,node_id,created_at,updated_at)
        VALUES('p1','gemini_env','g','now','now')",
    )
    .await
    .unwrap();
    image_topology(&wired.dataplane.engine, true);
    let mut mixed = payload;
    mixed["allowed_pool_ids"] = json!(["p1"]);
    let (status, mixed) = panel_request(app, Request::post(path), mixed).await;
    assert_eq!(status, 201, "{}", mixed["error"]);
    let models = http
        .get(format!("http://{addr}/v1/models"))
        .bearer_auth(mixed["item"]["key"].as_str().unwrap())
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(models["data"].as_array().unwrap().len(), 2);
    db.batch_execute("UPDATE scheduler_pools SET enabled=0")
        .await
        .unwrap();
    assert_eq!(
        panel_request(app, Request::patch(&uri), json!({"status":"disabled"}))
            .await
            .0,
        200
    );
    assert!(list().send().await.unwrap().status().is_client_error());
    virtual_topology(&wired.dataplane.engine);
    let catalog = async |query: &str| {
        let (status, body) = panel_request(
            app,
            Request::get(format!("/api/panel/models?purpose=image_only{query}")),
            json!({}),
        )
        .await;
        assert_eq!(status, 200, "{}", body["error"]);
        body["data"]["models"].as_array().unwrap().clone()
    };
    let strict = catalog("").await;
    assert!(strict.iter().all(|m| m["reason"] == "select_pool"));
    let all = catalog("&pool_binding_mode=all_resources").await;
    for (id, pool) in [
        (gpt, "__virtual_codex__"),
        ("gemini-3.1-flash-image", "__virtual_gemini__"),
    ] {
        let model = all.iter().find(|m| m["id"] == id).unwrap();
        assert_eq!(model["available"], true, "{model}");
        assert_eq!(model["pool_ids"][0], pool, "{model}");
    }
    assert!(
        all.iter()
            .any(|m| m["id"] == gpt && m["actual_available"] == true)
    );
    let mut payload = json!({"name":"all","key_mode":"image_only","pool_binding_mode":"all_resources","allowed_models":[gpt,"nano-banana-2"],"image_billing":{"mode":"per_image","unit_price_usd":0.04}});
    for (field, value) in [
        ("default_pool_id", json!("__virtual_codex__")),
        ("allowed_pool_ids", json!(["__virtual_codex__"])),
        ("allowed_pool_ids", json!(["p1"])),
    ] {
        let mut bad = payload.clone();
        bad[field] = value;
        assert_eq!(
            panel_request(app, Request::post(path), bad).await.0,
            422,
            "{field}"
        );
    }
    let standard = json!({"name":"plain","pool_binding_mode":"all_resources"});
    assert_eq!(
        panel_request(app, Request::post(path), standard).await.0,
        400
    );
    payload["default_pool_id"] = Value::Null;
    let (status, created) = panel_request(app, Request::post(path), payload).await;
    assert_eq!(status, 201, "{}", created["error"]);
    let item = &created["item"];
    assert_eq!(item["pool_binding_mode"], "all_resources");
    assert_eq!(item["allowed_pool_ids"], json!([]));
    assert!(item["default_pool_id"].is_null());
    let token = item["key"].as_str().unwrap().to_owned();
    let key_id = item["id"].as_str().unwrap().to_owned();
    let models = http
        .get(format!("http://{addr}/v1/models"))
        .bearer_auth(&token)
        .header("connection", "upgrade")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(models["data"].as_array().unwrap().len(), 2, "{models}");
    for (model, pool, code) in [
        (gpt, "__virtual_gemini__", "image_pool_not_allowed"),
        (gpt, "p1", "image_pool_not_allowed"),
    ] {
        let res = http
            .post(format!("http://{addr}/v1/images/generations"))
            .bearer_auth(&token)
            .header("x-vm2api-pool", pool)
            .json(&json!({"model":model,"prompt":"draw"}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403, "{pool}");
        assert_eq!(res.json::<Value>().await.unwrap()["error"]["code"], code);
    }
    assert!(wired.dataplane.fleet_store.get_vm("host-g").is_none());
    for (model, vm, account, stream) in [
        (gpt, "o", "account-o", false),
        (gpt, "o", "account-o", true),
        ("nano-banana-2", "gemini:host-g", "host-g", false),
    ] {
        let res = http
            .post(format!("http://{addr}/v1/images/generations"))
            .bearer_auth(&token)
            .json(&json!({"model":model,"prompt":"draw","stream":stream}))
            .send()
            .await
            .unwrap();
        let id = res.headers()["x-request-id"].to_str().unwrap().to_owned();
        assert_eq!(res.status(), 200, "{model} stream={stream}");
        if stream {
            assert_eq!(
                res.headers()["content-type"],
                "text/event-stream; charset=utf-8"
            );
            let text = res.text().await.unwrap();
            assert!(!text.contains("gpt-image-2-codex"));
            let data = text
                .strip_prefix("event: image_generation.completed\ndata: ")
                .unwrap()
                .strip_suffix("\n\n")
                .unwrap();
            let event: Value = serde_json::from_str(data).unwrap();
            assert_eq!(event["type"], "image_generation.completed");
            assert_eq!(event["b64_json"], PNG);
            assert_eq!(event["created_at"], 1);
            assert_eq!(event["usage"], codex_image_response()["usage"]);
        } else {
            assert!(res.json::<Value>().await.unwrap()["data"][0]["b64_json"] == PNG);
        }
        let row = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(row) = db
                    .query_opt(
                        "SELECT image_billing_snapshot, vm_id, account_id, total_cost FROM usage_logs WHERE request_id=$1",
                        &[&id],
                    )
                    .await
                    .unwrap()
                {
                    break row;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(row.get::<_, Value>(0)["actual_usd"], 0.04, "{model}");
        assert_eq!(row.get::<_, f64>(3), 0.04, "{model}");
        assert_eq!(
            row.get::<_, Option<String>>(1).as_deref(),
            Some(vm),
            "{model}"
        );
        assert_eq!(
            row.get::<_, Option<String>>(2).as_deref(),
            Some(account),
            "{model}"
        );
    }
    let holds = db
        .query_one(
            "SELECT count(*) FROM image_billing_holds WHERE api_key_id=$1",
            &[&key_id],
        )
        .await
        .unwrap();
    assert_eq!(holds.get::<_, i64>(0), 0);
    let version = item["image_config_version"].as_str().unwrap();
    let (status, edited) = panel_request(
        app,
        Request::patch(format!("{path}/{key_id}")).header("if-match", version),
        json!({"image_billing":{"mode":"per_request","unit_price_usd":0.1}}),
    )
    .await;
    assert_eq!(status, 200, "{}", edited["error"]);
    assert_eq!(edited["item"]["pool_binding_mode"], "all_resources");
    server.abort();
    a.abort();
    b.abort();
}

async fn check(
    app: &Router,
    req: Builder,
    body: impl Into<Body>,
    status: u16,
    code: &str,
) -> Value {
    let req = req
        .header("authorization", format!("Bearer {IMAGE}"))
        .body(body.into())
        .unwrap();
    let path = req.uri().path().to_owned();
    let response = app.clone().oneshot(req).await.unwrap();
    if (path.starts_with("/v1/models") || path.starts_with("/v1beta/models")) && status == 200 {
        assert_eq!(response.headers()["cache-control"], "private, no-store");
    }
    let (actual, _, json) = resp_json_and_status(response).await;
    assert_eq!(actual.as_u16(), status, "{path} {json}");
    if !code.is_empty() {
        assert_eq!(json["error"]["code"], code, "{path} {json}");
    }
    json
}

#[tokio::test]
async fn image_holds_serialize_independent_pools_and_replay_once() {
    use gateway_store::{
        UsageLogRow, build_pg_pool, recover_image_holds, reserve_image, settle_image,
    };
    let Some(pg) = TestPg::open("image_hold").await else {
        return;
    };
    seed(&pg).await;
    let tmp = TempDir::new("img-holds");
    let mut wired = image_runtime(&pg, &tmp).await;
    let other = build_pg_pool(&pg.url, 2).unwrap();
    let key = wired
        .dataplane
        .auth_store
        .authenticate_api_key(IMAGE)
        .await
        .unwrap()
        .unwrap();
    let quote = json!({"model":"gpt-image-2","mode":"per_image","locked":true,"v":1});
    let client = other.get().await.unwrap();
    for (idx, caps) in [
        "quota_requests=1",
        "quota_requests=0,quota=0.10",
        "quota=0,rate_limit_5h=0.1",
    ]
    .iter()
    .enumerate()
    {
        client
            .batch_execute(&format!("UPDATE api_keys SET {caps} WHERE id='images'"))
            .await
            .unwrap();
        let a = format!("a-{idx}");
        let b = format!("b-{idx}");
        let (left, right) = tokio::join!(
            reserve_image(&pg.pool, &key, &a, &quote, Some(8_000_000), 30000),
            reserve_image(&other, &key, &b, &quote, Some(8_000_000), 30000)
        );
        assert_ne!(left.is_ok(), right.is_ok(), "{left:?} {right:?}");
        let (winner, loser) = if left.is_ok() { (a, b) } else { (b, a) };
        let mut snapshot = quote.clone();
        snapshot["charged_requests"] = json!(0);
        let row = UsageLogRow {
            id: winner.clone(),
            request_id: winner,
            api_key_id: Some("images".into()),
            created_at: "2026-12-19T10:00:00.000Z".into(),
            image_billing_snapshot: Some(snapshot),
            actual_cost: Some(0.),
            ..Default::default()
        };
        assert!(settle_image(&pg.pool, &row).await.unwrap());
        reserve_image(&pg.pool, &key, &loser, &quote, Some(8_000_000), -1)
            .await
            .unwrap();
        assert_eq!(recover_image_holds(&pg.pool).await.unwrap(), 1);
    }
    assert!(
        client
            .query_one(
                "SELECT window_5h_start IS NULL FROM api_keys WHERE id='images'",
                &[]
            )
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    reserve_image(&pg.pool, &key, "debit", &quote, Some(8_000_000), 30000)
        .await
        .unwrap();
    client
        .batch_execute("UPDATE api_keys SET status='disabled' WHERE id='images'")
        .await
        .unwrap();
    let mut snapshot = quote.clone();
    snapshot["charged_requests"] = json!(1);
    let row = UsageLogRow {
        id: "debit".into(),
        request_id: "debit".into(),
        api_key_id: Some("images".into()),
        created_at: "2026-12-19T10:00:01.000Z".into(),
        image_billing_snapshot: Some(snapshot),
        actual_cost: Some(0.08),
        ..Default::default()
    };
    let (a, b) = tokio::join!(settle_image(&pg.pool, &row), settle_image(&other, &row));
    assert_ne!(a.unwrap(), b.unwrap());
    let totals=client.query_one("SELECT requests::bigint,quota_requests_used::bigint,status,quota_used,usage_5h,usage_1d,usage_7d FROM api_keys WHERE id='images'",&[]).await.unwrap();
    assert_eq!(totals.get::<_, i64>(0), 1);
    assert_eq!(totals.get::<_, i64>(1), 1);
    assert_eq!(totals.get::<_, String>(2), "disabled");
    for i in 3..7 {
        assert_eq!(totals.get::<_, f64>(i), 0.08);
    }
    client
        .batch_execute(
            "UPDATE api_keys SET status='active',rate_limit_5h=0,quota=0.16 WHERE id='images'",
        )
        .await
        .unwrap();
    reserve_image(&pg.pool, &key, "replay", &quote, Some(8_000_000), 30000)
        .await
        .unwrap();
    let replay = UsageLogRow {
        id: "replay".into(),
        request_id: "replay".into(),
        ..row
    };
    client.execute("UPDATE image_billing_holds SET evidence=$1,deadline_at=now()-interval '1 second' WHERE request_id='replay'",&[&json!(replay)]).await.unwrap();
    assert_eq!(recover_image_holds(&pg.pool).await.unwrap(), 1);
    assert!(!settle_image(&pg.pool, &replay).await.unwrap());
    let total = client
        .query_one(
            "SELECT quota_used,status FROM api_keys WHERE id='images'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(total.get::<_, f64>(0), 0.16);
    assert_eq!(total.get::<_, String>(1), "quota_exhausted");
    client
        .batch_execute("UPDATE api_keys SET status='active',quota=1 WHERE id='images'")
        .await
        .unwrap();
    reserve_image(&pg.pool, &key, "late", &quote, Some(8_000_000), -1)
        .await
        .unwrap();
    let late = UsageLogRow {
        id: "late".into(),
        request_id: "late".into(),
        ..replay
    };
    assert!(settle_image(&pg.pool, &late).await.unwrap());
    assert_eq!(recover_image_holds(&pg.pool).await.unwrap(), 0);
    assert!(!settle_image(&other, &late).await.unwrap());
    let used: f64 = client
        .query_one("SELECT quota_used FROM api_keys WHERE id='images'", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(used, 0.24);
    drop(client);
    other.close();
    wired.stop_background_jobs();
    pg.cleanup().await;
}

#[cfg(unix)]
#[tokio::test]
async fn degraded_image_pause_rejects_before_dispatch_and_billing() {
    use axum::{Json, routing::post};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let Some(gateway) = HoldGateway::open("img_pause").await else {
        return;
    };
    let dir = gateway.tmp.path.join("vms/run");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = tokio::net::UnixListener::bind(dir.join("codex-shared-kernel.sock")).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let mock = Router::new().route(
        "/internal/v1/accounts/{slot}/ops/images_generate",
        post(move || async move {
            seen.fetch_add(1, Ordering::SeqCst);
            Json(codex_image_response())
        }),
    );
    let kernel = tokio::spawn(async move { axum::serve(socket, mock).await.unwrap() });
    let engine = &gateway.wired.dataplane.engine;
    restrict_image_slot(engine, true);
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/images/generations", gateway.addr))
        .bearer_auth(IMAGE)
        .json(&json!({"model":"gpt-image-2","prompt":"draw"}))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.json::<Value>().await.unwrap();
    let db = gateway.pg.pool.get().await.unwrap();
    until("image settlement", async || {
        db.query_opt("SELECT 1 FROM image_billing_holds", &[])
            .await
            .unwrap()
            .is_none()
    })
    .await;
    let row = db
        .query_one(
            "SELECT (SELECT count(*) FROM committed), quota_used FROM api_keys WHERE id='images'",
            &[],
        )
        .await
        .unwrap();
    let counts = (
        calls.load(Ordering::SeqCst),
        row.get::<_, i64>(0),
        row.get::<_, f64>(1),
    );
    assert_eq!(engine.health().active_leases, 0);
    drop(db);
    kernel.abort();
    gateway.close().await;
    assert_eq!(
        counts,
        (0, 0, 0.0),
        "upstream, committed holds, quota used at {status}"
    );
    assert_eq!(status, 503);
    assert_eq!(body["error"]["code"], "openai_degraded_images_paused");
    assert!(body["error"]["message"].as_str().unwrap().contains("生图"));
    assert!(!body.to_string().contains("codex_vm:"));
}

#[cfg(unix)]
#[tokio::test]
async fn paused_images_wait_for_peer_then_report_its_daily_limit() {
    use axum::{Json, extract::Path, routing::post};
    let Some(gateway) = HoldGateway::open("img_peer").await else {
        return;
    };
    let dir = gateway.tmp.path.join("vms/run");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = tokio::net::UnixListener::bind(dir.join("codex-shared-kernel.sock")).unwrap();
    let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen = calls.clone();
    let mock = Router::new().route(
        "/internal/v1/accounts/{slot}/ops/images_generate",
        post(move |Path(slot): Path<String>| async move {
            seen.lock().push(slot);
            Json(codex_image_response())
        }),
    );
    let kernel = tokio::spawn(async move { axum::serve(socket, mock).await.unwrap() });
    let engine = &gateway.wired.dataplane.engine;
    let mut nodes = ["o", "plat"]
        .map(|id| json!({"node_key":format!("codex_vm:{id}"),"node_id":id,"node_type":"codex_vm"}));
    let pools = json!([{"id":"p1","provider_scope":"openai","members":nodes,"queue_wait_ms":2500,"recovery_wait_ms":2500}]);
    for node in &mut nodes {
        node["provider"] = json!("openai");
        node["plan_tier"] = json!("plus");
    }
    let version = engine.config_snapshot().config_version() + 1;
    assert!(engine.sync_config(scheduler_proto::ConfigSyncRequest {
        config_version: version,
        config_snapshot: serde_json::from_value(json!({"config_version":version,"pools":pools,"nodes":nodes,"codex_quota":{"daily_image_limit":1}})).unwrap(),
    }).applied);
    restrict_image_slot(engine, true);
    let client = reqwest::Client::new();
    let draw = || {
        client
            .post(format!("http://{}/v1/images/generations", gateway.addr))
            .bearer_auth(IMAGE)
            .json(&json!({"model":"gpt-image-2","prompt":"draw"}))
            .timeout(Duration::from_secs(4))
            .send()
    };
    let snap = engine.config_snapshot();
    let rt = snap.get_node_rt("codex_vm:plat").unwrap();
    {
        let mut st = rt.inner.lock();
        st.node_cooldown_until_ms = engine.now_ms() + 500;
        st.node_cooldown_reason = Some("rate_limit_429".into());
        st.sync_fast(&rt.fast);
    }
    let started = std::time::Instant::now();
    let response = draw().await.unwrap();
    let status = response.status();
    let retry = response.headers().get("retry-after").cloned();
    let body = response.json::<Value>().await.unwrap();
    eprintln!(
        "mixed status={status} retry-after={retry:?} elapsed_ms={} calls={:?} images={} error={}",
        started.elapsed().as_millis(),
        calls.lock(),
        body["data"].as_array().map_or(0, Vec::len),
        body["error"]
    );
    assert_eq!(status, 200);
    assert_eq!(body["data"][0]["b64_json"], PNG);
    assert_eq!(*calls.lock(), ["plat"]);
    let exhausted = draw().await.unwrap();
    eprintln!(
        "daily status={} retry-after={:?}",
        exhausted.status(),
        exhausted.headers().get("retry-after")
    );
    assert_eq!(exhausted.status(), 429);
    assert!(exhausted.headers().contains_key("retry-after"));
    assert_eq!(
        exhausted.json::<Value>().await.unwrap()["error"]["code"],
        "daily_image_limit"
    );
    assert_eq!(*calls.lock(), ["plat"]);
    kernel.abort();
    gateway.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn image_only_codex_reauth_requires_new_credentials() {
    check_image_rejections(false, &[(401, "access_token_expired", Some("0"), 503)]).await;
}

#[cfg(unix)]
#[tokio::test]
async fn image_only_switches_only_on_confirmed_unsent_codex_auth_failure() {
    check_image_rejections(
        true,
        &[
            (401, "access_token_expired", Some("0"), 200),
            (401, "reauth_required", Some("0"), 200),
            (401, "reauth_required", Some("1"), 503),
            (401, "reauth_required", Some("unknown"), 503),
            (401, "reauth_required", None, 503),
            (401, "internal_unauthorized", Some("0"), 503),
            (401, "token_expired", Some("0"), 503),
            (401, "access_token_expired", Some("1"), 503),
            (409, "credential_busy", Some("0"), 409),
            (502, "upstream_transport", Some("0"), 502),
        ],
    )
    .await;
}

#[cfg(unix)]
async fn check_image_rejections(spare: bool, cases: &[(u16, &str, Option<&str>, u16)]) {
    use axum::{Json, extract::Path, response::IntoResponse, routing::post};
    use tokio::net::UnixListener;

    let clock = Arc::new(scheduler_core::ManualClock::new(1_800_000_000_000));
    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));
    let Some(gateway) = HoldGateway::with_engine("img_auth", engine.clone()).await else {
        return;
    };
    let db = gateway.pg.pool.get().await.unwrap();
    db.batch_execute(include_str!(
        "../../../../../migrations/013_codex_slot_runtime.sql"
    ))
    .await
    .unwrap();
    let dir = gateway.tmp.path.join("vms/run");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = UnixListener::bind(dir.join("codex-shared-kernel.sock")).unwrap();
    let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen = calls.clone();
    let rejection = Arc::new(parking_lot::Mutex::new(None));
    let reply = rejection.clone();
    let reject_first = move |Path(slot): Path<String>| {
        seen.lock().push(slot);
        let first = reply.lock().take();
        async move { first.unwrap_or_else(|| Json(codex_image_response()).into_response()) }
    };
    let mock = Router::new().route(
        "/internal/v1/accounts/{slot}/ops/images_generate",
        post(reject_first),
    );
    let kernel = tokio::spawn(async move { axum::serve(socket, mock).await.unwrap() });
    let mut nodes = vec![json!({"node_key":"codex_vm:o","node_id":"o","node_type":"codex_vm"})];
    if spare {
        nodes.push(json!({"node_key":"codex_vm:plat","node_id":"plat","node_type":"codex_vm"}));
    }
    let pools = json!([{"id":"p1","provider_scope":"openai","members":nodes}]);
    for node in &mut nodes {
        node["provider"] = json!("openai");
        node["plan_tier"] = json!("plus");
    }
    let version = engine.config_snapshot().config_version() + 1;
    assert!(
        engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: version,
                config_snapshot: serde_json::from_value(json!({
                    "config_version":version,"pools":pools,"nodes":nodes,
                    "codex_quota":{"daily_image_limit":1}
                }))
                .unwrap(),
            })
            .applied
    );
    let addr = gateway.addr;
    let client = reqwest::Client::new();
    let draw = || {
        client
            .post(format!("http://{addr}/v1/images/generations"))
            .bearer_auth(IMAGE)
            .header("x-no-queue", "1")
            .json(&json!({"model":"gpt-image-2","prompt":"draw"}))
            .send()
    };
    let mut total = 0.0;
    for (i, &(status, code, sent, expected)) in cases.iter().enumerate() {
        clock.advance_ms(86_400_000);
        calls.lock().clear();
        let message = match code {
            "access_token_expired" => "access token expired and no refresh token is available",
            "reauth_required" => "account requires reauthorization",
            _ => "rejected",
        };
        let kind = if status == 401 {
            "authentication_error"
        } else {
            "api_error"
        };
        let error = json!({"error":{"code":code,"type":kind,"message":message}});
        let mut upstream = (StatusCode::from_u16(status).unwrap(), Json(error)).into_response();
        if let Some(sent) = sent {
            upstream
                .headers_mut()
                .insert("x-kin-upstream-sent", sent.parse().unwrap());
        }
        *rejection.lock() = Some(upstream);
        let response = draw().await.unwrap();
        let id = response.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let reauth =
            code == "reauth_required" || (code == "access_token_expired" && sent == Some("0"));
        let switched = expected == 200;
        assert_eq!(
            response.status(),
            expected,
            "{code} {sent:?} {:?}",
            calls.lock()
        );
        let body = response.json::<Value>().await.unwrap();
        if expected == 503 {
            assert_eq!(body["error"]["code"], "pool_unavailable");
        }
        let attempts = calls.lock().clone();
        assert_eq!(attempts.len(), 1 + usize::from(switched));
        if switched {
            assert_ne!(attempts[0], attempts[1]);
            assert_eq!(body["data"][0]["b64_json"], PNG);
        }
        let key = format!("codex_vm:{}", attempts[0]);
        assert_eq!(
            engine.daily_image_counts(&key, "UTC", engine.now_ms()),
            (0, 0)
        );
        if switched {
            let winner = format!("codex_vm:{}", attempts[1]);
            assert_eq!(
                engine.daily_image_counts(&winner, "UTC", engine.now_ms()),
                (1, 0)
            );
        }
        if !spare {
            assert!(!draw().await.unwrap().status().is_success());
            clock.advance_ms(601_000);
            assert!(
                !draw().await.unwrap().status().is_success(),
                "expired credential was selected again"
            );
            assert_eq!(calls.lock().len(), 1);
        }
        let live = engine
            .live_snapshot()
            .nodes
            .into_iter()
            .find(|n| n.node_key == key.as_str())
            .unwrap();
        assert_eq!(live.schedulable, !reauth, "{code} {sent:?}");
        if reauth {
            assert_eq!(
                live.unschedulable_reason.as_deref(),
                Some("reauth_required")
            );
            assert_eq!(
                live.health_verdict.unwrap()["credential"]["action"],
                "reauth"
            );
        }
        assert_eq!(engine.health().active_leases, 0);
        until("image settlement", async || {
            db.query_opt("SELECT 1 FROM image_billing_holds", &[])
                .await
                .unwrap()
                .is_none()
        })
        .await;
        assert_eq!(
            db.query_one("SELECT count(*) FROM committed", &[])
                .await
                .unwrap()
                .get::<_, i64>(0),
            (i + 1) as i64
        );
        let row = db
            .query_one(
                "SELECT vm_id,final_account_id,attempt_count,actual_cost,image_billing_snapshot,
                (SELECT quota_used FROM api_keys WHERE id='images')
           FROM usage_logs WHERE api_key_id='images' AND request_id=$1",
                &[&id],
            )
            .await
            .unwrap();
        let last = attempts.last().unwrap();
        let cost = if switched { 0.04 } else { 0.0 };
        assert_eq!(row.get::<_, String>(0), *last);
        assert_eq!(row.get::<_, String>(1), format!("account-{last}"));
        assert_eq!(row.get::<_, i32>(2), attempts.len() as i32);
        assert_eq!(row.get::<_, f64>(3), cost);
        assert_eq!(
            row.get::<_, Value>(4)["charged_requests"],
            u32::from(switched)
        );
        total += cost;
        assert_eq!(row.get::<_, f64>(5), total);
        let credential = "SELECT code FROM scheduler_credential_health_states
                      WHERE node_type='codex_vm' AND node_id=$1 AND axis='credential'";
        gateway.wired.flush_scheduler_and_observability().await;
        let saved = db.query_opt(credential, &[&attempts[0]]).await.unwrap();
        assert_eq!(
            saved.map(|r| r.get::<_, String>(0)).as_deref(),
            reauth.then_some("reauth")
        );
        if status == 401 {
            clock.advance_ms(1);
            assert!(
                engine
                    .credential_replaced(scheduler_proto::HealthCredentialReplacedRequest {
                        node_key: key.into(),
                        ..Default::default()
                    })
                    .cleared
            );
            gateway.wired.flush_scheduler_and_observability().await;
            assert!(
                db.query_opt(credential, &[&attempts[0]])
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        if !spare {
            assert_eq!(draw().await.unwrap().status(), 200);
        }
    }
    drop(db);
    kernel.abort();
    gateway.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn gemini_image_quota_parallel_routes() {
    use axum::{Json, response::IntoResponse, routing::post};
    use scheduler_proto::{AcquireRequest, ApiKeyScope, ModelFamily};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    const MODEL: &str = "gemini-nano-banana-3";
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Case {
        Draw(usize),
        Exhausted,
        Banned,
        ManualOff,
        ShortCooldown,
        QueueTimeout,
        NoQueue,
        SwitchLimit,
        SwitchDeadline,
        EmptyQuotaEmpty,
    }
    #[derive(Default)]
    struct Hits {
        by_account: [AtomicUsize; 4],
        active: AtomicUsize,
        peak: AtomicUsize,
        rejected: AtomicUsize,
        successful: std::sync::Mutex<Vec<String>>,
    }
    let mut failures = Vec::new();
    for (route, stream, dedicated) in [
        ("images", false, true),
        ("images", false, false),
        ("images", true, false),
        ("native", false, false),
        ("native", true, false),
    ] {
        for case in [1, 2, 4, 8]
            .map(Case::Draw)
            .into_iter()
            .chain([
                Case::Exhausted,
                Case::Banned,
                Case::ManualOff,
                Case::ShortCooldown,
                Case::QueueTimeout,
                Case::NoQueue,
                Case::SwitchLimit,
                Case::SwitchDeadline,
            ])
            .chain((route == "native" && stream).then_some(Case::EmptyQuotaEmpty))
        {
            let count = if let Case::Draw(n) = case { n } else { 0 };
            let occupied = matches!(case, Case::QueueTimeout | Case::NoQueue);
            let fourth_unavailable =
                matches!(case, Case::Banned | Case::ManualOff | Case::ShortCooldown);
            let Some(pg) = TestPg::open("gem_img").await else {
                return;
            };
            seed(&pg).await;
            let db = pg.pool.get().await.unwrap();
            db.batch_execute(
                r#"UPDATE api_keys SET rpm=0,max_concurrency=16,allowed_models='["gemini-nano-banana-3"]';
                UPDATE api_key_pool_bindings SET pool_id='p1' WHERE api_key_id='ak_e2e_1'"#,
            ).await.unwrap();
            let tmp = TempDir::new("gi");
            let dir = tmp.path.join("data/run");
            std::fs::create_dir_all(&dir).unwrap();
            let socket = tokio::net::UnixListener::bind(dir.join("craggemini.sock")).unwrap();
            let hits = Arc::new(Hits::default());
            let log = hits.clone();
            let mock = Router::new()
                .route("/infer-admit", post(|| async { Json(json!({"allowed":true})) }))
                .fallback(post(move |uri: axum::http::Uri, Json(body): Json<Value>| {
                    let log = log.clone();
                    async move {
                        if let Some(reason @ ("partial" | "veto")) = body["prompt"].as_str() {
                            log.rejected.fetch_add(1, SeqCst);
                            let mut denial = json!({
                                "error":"You have exhausted your capacity on this model. Your quota will reset after 1h.",
                                "failoverable":reason != "veto"
                            });
                            if reason == "partial" {
                                denial["data"] = json!([{"b64_json":PNG}]);
                            }
                            return (StatusCode::TOO_MANY_REQUESTS, Json(denial)).into_response();
                        }
                        let i = (1..=4).find(|i| uri.path().contains(&format!("g{i}/")))
                            .unwrap_or_else(|| panic!("{uri}")) - 1;
                        log.by_account[i].fetch_add(1, SeqCst);
                        if case == Case::EmptyQuotaEmpty && matches!(i, 0 | 2) {
                            let sse = concat!(
                                "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[]}}]}}\n\n",
                                "data: {\"response\":{\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":0}}}\n\n",
                                "event: kin_provider_result\ndata: {\"finish_reason\":null,\"provider_complete\":true,\"visible_output\":false}\n\n",
                            );
                            return ([("content-type", "text/event-stream")], sse).into_response();
                        }
                        if i < 2 || case == Case::Exhausted || (fourth_unavailable && i == 2) {
                            let delay = ["3h55m24s", "55h37m48s", "45s", "1d"][i];
                            let denial = json!({
                                "code":"rate_limit_exceeded", "retryable":true,
                                "failoverable":true, "source":"upstream_http",
                                "error":format!("You have exhausted your capacity on this model. Your quota will reset after {delay}."),
                            });
                            return (StatusCode::TOO_MANY_REQUESTS, Json(denial)).into_response();
                        }
                        let active = log.active.fetch_add(1, SeqCst) + 1;
                        log.peak.fetch_max(active, SeqCst);
                        tokio::time::sleep(Duration::from_millis(90)).await;
                        log.active.fetch_sub(1, SeqCst);
                        let text = body.to_string();
                        let prompt = (0..count.max(1)).map(|j| format!("draw-{j}"))
                            .find(|p| text.contains(p)).unwrap();
                        log.successful.lock().unwrap().push(prompt);
                        if uri.path().contains("/images/") {
                            return Json(json!({
                                "data":[{"b64_json":PNG}],
                                "usage":{"input_tokens":5,"output_tokens":40,"total_tokens":45}
                            })).into_response();
                        }
                        let frame = json!({
                            "candidates":[{"content":{"role":"model", "parts":[
                                {"inlineData":{"mimeType":"image/png","data":PNG}}
                            ]},"finishReason":"STOP"}],
                            "usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":40,"totalTokenCount":45}
                        });
                        ([("content-type", "text/event-stream")], format!("data: {frame}\n\n")).into_response()
                    }
                }));
            let server = tokio::spawn(async move { axum::serve(socket, mock).await.unwrap() });
            let mut wired = image_runtime(&pg, &tmp).await;
            let mut failover = gateway_upstream::FailoverConfig::default();
            if case == Case::SwitchLimit {
                failover.max_account_switches = 1;
            }
            wire_image_clients_with_config(&mut wired, &tmp, failover);
            let engine = &wired.dataplane.engine;
            let nodes: Vec<_> = (1..=4).map(|i| json!({
                "node_key":format!("gemini_env:g{i}"),"node_type":"gemini_env",
                "node_id":format!("g{i}"),"provider":"google", "weight_tier":100-i*10,
                "weight_tier_mode":"manual","capacity":{"max_concurrency":2},"supported_models":[MODEL]
            })).collect();
            let version = engine.config_snapshot().config_version() + 1;
            let mut config = json!({
                "config_version":version, "nodes":nodes,
                "pools":[{"id":"p1","provider_scope":"google","members":nodes}]
            });
            let queue_ms = if case == Case::NoQueue { 2_000 } else { 100 };
            if occupied || fourth_unavailable {
                config["pools"][0]["queue_wait_ms"] = json!(queue_ms);
                config["pools"][0]["recovery_wait_ms"] = json!(queue_ms);
            } else if case == Case::SwitchDeadline {
                config["pools"][0]["slot_switch_enqueue_buffer_ms"] = json!(600_000);
            }
            assert!(
                engine
                    .sync_config(scheduler_proto::ConfigSyncRequest {
                        config_version: version,
                        config_snapshot: serde_json::from_value(config).unwrap()
                    })
                    .applied
            );
            let reserve = async |node: &str, id: String| {
                let lease = engine
                    .acquire(AcquireRequest {
                        request_id: id.into(),
                        attempt_no: 1,
                        origin_pool_id: "p1".into(),
                        model: MODEL.into(),
                        model_family: ModelFamily::Gemini,
                        protocol: "openai.images".into(),
                        api_key_scope: ApiKeyScope {
                            default_pool_id: Some("p1".into()),
                            allowed_node_keys: vec![node.into()],
                            ..Default::default()
                        },
                        no_queue: true,
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                assert_eq!(lease.selected_node.node_key, node);
                lease
            };
            let short_until = engine.now_ms() + 10_000;
            if fourth_unavailable {
                use scheduler_proto::{
                    ErrorClass, NodeTelemetryUpdate, ReleaseOutcome, ReleaseRequest,
                    TelemetryBatchRequest, TelemetrySource,
                };
                let node = "gemini_env:g4";
                if case == Case::Banned {
                    let lease = reserve(node, "ban".into()).await;
                    engine.release(ReleaseRequest {
                        lease_id: lease.lease_id,
                        outcome: ReleaseOutcome::Error,
                        http_status: Some(403),
                        error_class: Some(ErrorClass::PermanentBan),
                        error_signature: Some("gemini_account_suspended".into()),
                        upstream_reason: Some("TOS_VIOLATION".into()),
                        ..Default::default()
                    });
                    assert!(engine.node_health_snapshot(node).2);
                } else {
                    let mut update = NodeTelemetryUpdate {
                        node_key: node.into(),
                        ..Default::default()
                    };
                    if case == Case::ManualOff {
                        update.schedulable = Some(false);
                        update.unschedulable_reason = Some(Some("manual_off".into()));
                    } else {
                        update.temp_unschedulable_until_ms = Some(Some(short_until));
                        update.temp_unschedulable_reason = Some(Some("short_pause".into()));
                    }
                    engine.update_telemetry_from(
                        TelemetrySource::ControlPlane,
                        TelemetryBatchRequest {
                            source: TelemetrySource::ControlPlane,
                            nodes: vec![update],
                        },
                    );
                }
            }
            let mut blockers = Vec::new();
            if occupied {
                for i in [3, 4] {
                    for slot in 0..2 {
                        let node = format!("gemini_env:g{i}");
                        let lease = reserve(&node, format!("occupied-{i}-{slot}")).await;
                        blockers.push(gateway_upstream::LeaseGuard::with_node(
                            engine.clone(),
                            lease.lease_id,
                            lease.selected_node.node_key,
                        ));
                    }
                }
                assert_eq!(engine.health().active_leases, 4);
            }
            let state = GatewayHttpState::new(
                Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
                Some(wired.dataplane.clone()),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            use gateway_bin::image_transport::{GatewayConnection, GatewayListener};
            let gateway = tokio::spawn(async move {
                axum::serve(
                    GatewayListener(listener),
                    build_gateway_router(state)
                        .into_make_service_with_connect_info::<GatewayConnection>(),
                )
                .await
                .unwrap()
            });
            let client = reqwest::Client::new();
            let mut calls = tokio::task::JoinSet::new();
            for j in 0..count.max(1) {
                let prompt = format!("draw-{j}");
                let (path, body) = if route == "images" {
                    (
                        "/v1/images/generations".to_owned(),
                        json!({"model":MODEL,"prompt":prompt,"stream":stream}),
                    )
                } else {
                    let op = if stream {
                        "streamGenerateContent?alt=sse"
                    } else {
                        "generateContent"
                    };
                    (
                        format!("/v1beta/models/{MODEL}:{op}"),
                        json!({"contents":[{"role":"user","parts":[{"text":prompt}]}],"generationConfig":{"responseModalities":["TEXT","IMAGE"]}}),
                    )
                };
                let req = client
                    .post(format!("http://{addr}{path}"))
                    .header(
                        "accept",
                        if stream {
                            "text/event-stream"
                        } else {
                            "application/json"
                        },
                    )
                    .bearer_auth(if dedicated { IMAGE } else { STANDARD })
                    .json(&body)
                    .timeout(Duration::from_secs(15));
                if count == 0 && case != Case::Exhausted && !fourth_unavailable {
                    let req = if case == Case::NoQueue {
                        req.header("x-no-queue", "1")
                    } else {
                        req
                    };
                    if dedicated {
                        let mut streaming = body.clone();
                        streaming["stream"] = json!(true);
                        let rejected = req
                            .try_clone()
                            .unwrap()
                            .json(&streaming)
                            .send()
                            .await
                            .unwrap();
                        assert_eq!(rejected.status(), 400);
                        assert!(!rejected.headers().contains_key("retry-after"));
                        assert!(
                            rejected
                                .text()
                                .await
                                .unwrap()
                                .contains("image_stream_unsupported")
                        );
                        assert_eq!(hits.by_account.each_ref().map(|v| v.load(SeqCst)), [0; 4]);
                    }
                    let start = engine.now_ms();
                    let res = req.send().await.unwrap();
                    let status = res.status();
                    let delay = res
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<u64>().ok());
                    let text = res.text().await.unwrap();
                    let elapsed = engine.now_ms().saturating_sub(start);
                    let dist = hits.by_account.each_ref().map(|v| v.load(SeqCst));
                    let cooldowns = [1, 2, 3, 4].map(|i| {
                        engine
                            .model_cooldown_until_ms(&format!("gemini_env:g{i}"), MODEL)
                            .saturating_sub(start)
                    });
                    let second = case != Case::SwitchDeadline;
                    let result = format!(
                        "{case:?} {route} stream={stream} dedicated={dedicated} status={status} delay={delay:?} elapsed_ms={elapsed} dist={dist:?} cooldown_ms={cooldowns:?} body={text}"
                    );
                    eprintln!("{result}");
                    if case == Case::EmptyQuotaEmpty {
                        assert_eq!(status, 502);
                        assert_eq!(dist, [1, 1, 1, 0]);
                        assert_eq!(cooldowns[0], 0);
                        assert!((200_268_000..=200_268_000 + elapsed).contains(&cooldowns[1]));
                        assert_eq!(cooldowns[2..], [0, 0]);
                        break;
                    }
                    if status != 429
                        || delay != Some(1)
                        || !text.contains(gateway_upstream::CLIENT_POOL_BUSY_MESSAGE)
                        || text.contains("额度已用完")
                        || text.contains("最早恢复")
                        || dist != [1, usize::from(second), 0, 0]
                        || (case == Case::QueueTimeout && elapsed < queue_ms)
                        || (case == Case::NoQueue && elapsed >= queue_ms)
                        || !(14_124_000..=14_124_000 + elapsed).contains(&cooldowns[0])
                        || (second
                            && !(200_268_000..=200_268_000 + elapsed).contains(&cooldowns[1]))
                        || (!second && cooldowns[1] != 0)
                        || cooldowns[2..] != [0, 0]
                    {
                        failures.push(result);
                    }
                    break;
                }
                if case == Case::Exhausted || fourth_unavailable {
                    for pass in 0..2 {
                        let start = engine.now_ms();
                        let res = req.try_clone().unwrap().send().await.unwrap();
                        let status = res.status();
                        let delay = res
                            .headers()
                            .get("retry-after")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|v| v.parse::<u64>().ok());
                        let text = res.text().await.unwrap();
                        let dist = hits.by_account.each_ref().map(|v| v.load(SeqCst));
                        let result = format!(
                            "{case:?} {route} stream={stream} dedicated={dedicated} pass={pass} status={status} delay={delay:?} dist={dist:?} body={text}"
                        );
                        eprintln!("{result}");
                        let expected = if case == Case::ShortCooldown {
                            let remaining =
                                |now| short_until.saturating_sub(now).div_ceil(1000).max(1);
                            text.contains(gateway_upstream::CLIENT_POOL_BUSY_MESSAGE)
                                && !text.contains("最早恢复")
                                && if pass == 0 {
                                    delay == Some(1)
                                } else {
                                    delay.is_some_and(|sec| {
                                        (remaining(engine.now_ms())..=remaining(start))
                                            .contains(&sec)
                                    })
                                }
                        } else {
                            text.contains("最早恢复") && matches!(delay, Some(43..=45))
                        };
                        if status != 429
                            || !expected
                            || dist != [1, 1, 1, usize::from(case == Case::Exhausted)]
                        {
                            failures.push(result);
                        }
                    }
                    break;
                }
                calls.spawn(async move {
                    let res = req.send().await.unwrap();
                    let status = res.status();
                    let is_sse = res
                        .headers()
                        .get("content-type")
                        .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"));
                    let text = res.text().await.unwrap();
                    (status, text, is_sse)
                });
            }
            let mut delivered = 0;
            let mut error = None;
            while let Some(call) = calls.join_next().await {
                let (status, text, is_sse) = call.unwrap();
                if status == 200 && text.matches(PNG).count() == 1 {
                    delivered += 1;
                    if is_sse != stream {
                        failures.push(format!("{route} stream={stream} got sse={is_sse}"));
                    }
                } else {
                    error = Some((status, text.chars().take(220).collect::<String>()));
                }
            }
            if count == 1 && route == "images" {
                for (index, reason) in ["partial", "veto"].into_iter().enumerate() {
                    let denial = client
                        .post(format!("http://{addr}/v1/images/generations"))
                        .bearer_auth(if dedicated { IMAGE } else { STANDARD })
                        .json(&json!({"model":MODEL, "prompt":reason, "stream":stream}))
                        .timeout(Duration::from_secs(5))
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(denial.status(), 429);
                    assert_eq!(hits.rejected.load(SeqCst), index + 1);
                    assert!(!denial.text().await.unwrap().contains(PNG));
                }
            }
            if dedicated {
                until("image settlement", async || {
                    db.query_one("SELECT NOT EXISTS (SELECT FROM image_billing_holds)", &[])
                        .await
                        .unwrap()
                        .get(0)
                })
                .await;
            } else {
                until("request settlement", async || {
                    db.query_one("SELECT NOT EXISTS (SELECT FROM request_quota_holds)", &[])
                        .await
                        .unwrap()
                        .get(0)
                })
                .await;
            }
            wired
                .dataplane
                .log_sink
                .drain(Duration::from_secs(3))
                .await
                .unwrap();
            let row = db
                .query_one(
                    "SELECT (SELECT count(*) FROM billing_applied_ops),
                        (SELECT count(*) FROM image_billing_holds),
                        (SELECT count(*) FROM usage_logs WHERE status=200),
                        (SELECT max(attempt_count) FROM usage_logs),
                        (SELECT count(*) FROM request_quota_holds),
                        (SELECT count(*) FROM api_keys WHERE quota_requests_used <> 0 OR quota_used <> 0)",
                    &[],
                )
                .await
                .unwrap();
            let (ops, holds, usage, attempts) = (
                row.get::<_, i64>(0),
                row.get::<_, i64>(1),
                row.get::<_, i64>(2),
                row.get::<_, Option<i32>>(3),
            );
            let dist = hits.by_account.each_ref().map(|x| x.load(SeqCst));
            let request_holds = row.get::<_, i64>(4);
            if count == 0 {
                assert_eq!(row.get::<_, i64>(5), 0);
            }
            drop(blockers);
            assert_eq!(engine.health().active_leases, 0);
            let peak = hits.peak.load(SeqCst);
            let mut successful = hits.successful.lock().unwrap().clone();
            successful.sort();
            let result = format!(
                "{route} stream={stream} dedicated={dedicated} n={count} delivered={delivered} dist={dist:?} peak={peak} ops={ops} holds={holds} usage={usage} attempts={attempts:?} request_holds={request_holds} case={case:?} error={error:?}"
            );
            eprintln!("{result}");
            if delivered != count
                || successful != (0..count).map(|j| format!("draw-{j}")).collect::<Vec<_>>()
                || holds != 0
                || request_holds != 0
                || ops != count as i64
                || usage != count as i64
                || (count == 1 && (attempts != Some(3) || dist != [1, 1, 1, 0]))
                || (count >= 4 && (peak < 2 || dist[2] == 0 || dist[3] == 0))
                || peak > 4
            {
                failures.push(result);
            }
            server.abort();
            gateway.abort();
            wired.stop_background_jobs();
            drop(db);
            pg.cleanup().await;
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[cfg(unix)]
#[tokio::test]
async fn image_only_bridges_and_images_use_native_image_ops_and_confirmed_tcp_writes() {
    use axum::{Json, response::IntoResponse, routing::post};
    use gateway_bin::image_transport::{GatewayConnection, GatewayListener};
    use std::time::Duration;
    use tokio::net::{TcpListener, UnixListener};
    let Some(pg) = TestPg::open("image_bridge").await else {
        return;
    };
    seed(&pg).await;
    let tmp = TempDir::new("img-bridge");
    let dir = tmp.path.join("data/run");
    std::fs::create_dir_all(&dir).unwrap();
    let codex = UnixListener::bind(dir.join("codex-kernel.sock")).unwrap();
    let google = UnixListener::bind(dir.join("craggemini.sock")).unwrap();
    static CODEX_HITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static OUTAGE_ENTERED: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
    static OUTAGE_ANSWER: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
    async fn codex_images(Json(v): Json<Value>) -> axum::response::Response {
        CODEX_HITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let body = &v["body"];
        assert!(body.get("messages").is_none() && body.get("input").is_none());
        let prompt = body["prompt"].as_str().unwrap();
        let expected_model = match prompt {
            "codex base" => "gpt-image-2",
            _ => "gpt-image-2.6-flare",
        };
        assert_eq!(body["model"], expected_model);
        if prompt.starts_with("outage") {
            OUTAGE_ENTERED.add_permits(1);
            OUTAGE_ANSWER.acquire().await.unwrap().forget();
        }
        let usage = json!({"input_tokens":10,"output_tokens":100,"input_tokens_details":{"text_tokens":10,"image_tokens":0},"output_tokens_details":{"image_tokens":100}});
        if body["stream"] == true && prompt != "wrong model" {
            if matches!(prompt, "usage" | "usage then null") {
                let frame =
                    json!({"type":"image_generation.completed","b64_json":PNG,"usage":usage});
                let tail = if prompt == "usage then null" {
                    "data: {\"type\":\"image_generation.in_progress\",\"usage\":null}\n\n"
                } else {
                    ""
                };
                return (
                    [("content-type", "text/event-stream")],
                    format!("data: {frame}\n\n{tail}data: [DONE]\n\n"),
                )
                    .into_response();
            }
            if prompt == "empty stream" {
                return ([("content-type", "text/event-stream")], "data: [DONE]\n\n")
                    .into_response();
            }
            let frame = format!(
                "event: image_generation.completed\r\ndata: {{\"type\":\"image_generation.completed\",\r\ndata: \"b64_json\":\"{PNG}\"}}\r\n\r\n"
            );
            let end = match prompt {
                "fail" => "event: image_generation.failed\ndata: {}\n\n".into(),
                "disconnect" => format!(
                    "data: {{\"type\":\"image_generation.in_progress\",\"padding\":\"{}\"}}\n\n",
                    "a".repeat(8 * 1024 * 1024)
                ),
                _ => "data: [DONE]\n\n".into(),
            };
            return (
                [("content-type", "text/event-stream")],
                format!("{frame}{frame}{end}"),
            )
                .into_response();
        }
        let n = if prompt == "partial" {
            2
        } else {
            body["n"].as_u64().unwrap_or(1)
        };
        let output = match prompt {
            "codex base" | "codex flare" => codex_image_response(),
            "wrong model" => json!({"model":"gpt-image-2","data":[{"b64_json":PNG}]}),
            "empty" | "outage empty" => json!({"data":[]}),
            "error" => json!({"error":{"message":"failed"},"data":[{"b64_json":PNG}]}),
            "disconnect" => {
                json!({"data":[{"b64_json":PNG,"revised_prompt":"x".repeat(8*1024*1024)}],"usage":usage})
            }
            _ => json!({"data":vec![json!({"b64_json":PNG});n as usize],"usage":usage}),
        };
        Json(output).into_response()
    }
    let mock = Router::new().route("/internal/v1/accounts/o/ops/{op}", post(codex_images));
    let gem=Router::new()
        .route("/infer-admit",post(||async {Json(json!({"allowed":true}))}))
        .route("/internal/v1/accounts/account-g/images/{op}",post(|Json(v):Json<Value>|async move {
            assert_eq!(v["model"],"gemini-3.1-flash-image");
            assert!(matches!(v["prompt"].as_str(),Some("draw"|"usage_incomplete")));
            Json(json!({"data":[{"b64_json":PNG}],"usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}}))
        }));
    let a = tokio::spawn(async move { axum::serve(codex, mock).await.unwrap() });
    let b = tokio::spawn(async move { axum::serve(google, gem).await.unwrap() });
    let mut wired = image_runtime(&pg, &tmp).await;
    if std::env::var_os("TEST_REDIS_URL").is_some() {
        assert!(wired.store.health_stats().redis_connected);
    }
    wired.dataplane.fleet_store = Arc::new(ImageFleet(wired.dataplane.fleet_store.clone(), true));
    wire_image_clients(&mut wired, &tmp);
    image_topology(&wired.dataplane.engine, true);
    let state = GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(wired.dataplane.clone()),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            GatewayListener(listener),
            build_gateway_router(state).into_make_service_with_connect_info::<GatewayConnection>(),
        )
        .await
        .unwrap()
    });
    let db = pg.pool.get().await.unwrap();
    db.batch_execute("UPDATE api_keys SET rpm=0 WHERE id='images'")
        .await
        .unwrap();
    let http = reqwest::Client::new();
    let h2 = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();
    let unsupported = h2
        .post(format!("http://{addr}/v1/images/generations"))
        .bearer_auth(IMAGE)
        .json(&json!({"model":"gpt-image-2.6-flare","prompt":"draw"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unsupported.status(), 505);
    assert_eq!(
        db.query_one("SELECT count(*) FROM image_billing_holds", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    let mut ids = std::collections::HashSet::new();
    let wait_log = async |id: &str| {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(row) = db
                    .query_opt(
                        "SELECT image_billing_snapshot FROM usage_logs WHERE request_id=$1",
                        &[&id],
                    )
                    .await
                    .unwrap()
                {
                    break row.get::<_, Value>(0);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    };
    let gpt = "gpt-image-2.6-flare";
    let image = "images/generations";
    for (path, body, status, delivered) in [
        (
            image,
            json!({"model":gpt,"prompt":"codex flare","n":1}),
            200,
            1,
        ),
        (
            image,
            json!({"model":"gpt-image-2","prompt":"codex base","n":1}),
            200,
            1,
        ),
        (image, json!({"model":gpt,"prompt":"wrong model"}), 502, 0),
        (
            image,
            json!({"model":gpt,"prompt":"wrong model","stream":true}),
            502,
            0,
        ),
        (
            "chat/completions",
            json!({"model":gpt,"messages":[{"role":"user","content":"draw"}]}),
            200,
            1,
        ),
        ("responses", json!({"model":gpt,"input":"draw"}), 200, 1),
        (
            "responses",
            json!({"model":gpt,"input":"draw","stream":true}),
            200,
            1,
        ),
        (
            "chat/completions",
            json!({"model":"nano-banana-2","messages":[{"role":"user","content":"draw"}]}),
            200,
            1,
        ),
        (
            "responses",
            json!({"model":"nano-banana-2","input":"draw"}),
            200,
            1,
        ),
        (
            "images/edits",
            json!({"model":gpt,"prompt":"edit","image":format!("data:image/png;base64,{PNG}")}),
            200,
            1,
        ),
        (image, json!({"model":gpt,"prompt":"draw","n":4}), 200, 4),
        (image, json!({"model":gpt,"prompt":"partial","n":4}), 200, 2),
        (image, json!({"model":gpt,"prompt":"empty","n":4}), 502, 0),
        (image, json!({"model":gpt,"prompt":"error"}), 502, 0),
        (
            image,
            json!({"model":gpt,"prompt":"empty stream","stream":true}),
            502,
            0,
        ),
        (
            image,
            json!({"model":gpt,"prompt":"draw","stream":true}),
            200,
            1,
        ),
        (
            image,
            json!({"model":gpt,"prompt":"fail","stream":true}),
            502,
            0,
        ),
    ] {
        let result = http
            .post(format!("http://{addr}/v1/{path}"))
            .bearer_auth(IMAGE)
            .header("connection", "keep-alive, Upgrade")
            .header("x-request-id", "client-reused")
            .json(&body)
            .send()
            .await
            .unwrap();
        let id = result.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(id.starts_with("img_") && ids.insert(id.clone()));
        let code = result.status();
        let text = result.text().await.unwrap();
        assert_eq!(code, status, "{path} {}", body["model"]);
        let log = wait_log(&id).await;
        if body["prompt"] == "wrong model" {
            let error: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(error["error"]["code"], "invalid_image_response");
        }
        if matches!(body["prompt"].as_str(), Some("codex base" | "codex flare")) {
            let result: Value = serde_json::from_str(&text).unwrap();
            assert!(result["data"][0]["b64_json"] == PNG);
            let row = db
                .query_one(
                    "SELECT model, total_cost FROM usage_logs WHERE request_id=$1",
                    &[&id],
                )
                .await
                .unwrap();
            assert_eq!(row.get::<_, String>(0), body["model"]);
            assert_eq!(row.get::<_, f64>(1), 0.04);
        }
        if path == "chat/completions" {
            assert!(text.contains("data:image/png;base64,"), "{text}");
        }
        if path == "responses" {
            assert!(text.contains("image_generation_call"));
        }
        assert_eq!(log["delivered_images"], delivered, "{body} {log}");
        assert_eq!(log["actual_usd"], 0.04 * delivered as f64);
        assert_eq!(log["charged_requests"], delivered.min(1));
        let held: i64 = db
            .query_one("SELECT count(*) FROM image_billing_holds", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(held, 0, "{body}");
    }
    let request = |body: Value| {
        http.post(format!("http://{addr}/v1/{image}"))
            .bearer_auth(IMAGE)
            .json(&body)
    };
    let used = async || -> f64 {
        db.query_one("SELECT quota_used FROM api_keys WHERE id='images'", &[])
            .await
            .unwrap()
            .get(0)
    };
    let before = used().await;
    let (one, none) = tokio::join!(
        request(json!({"model":gpt,"prompt":"outage"})).send(),
        async {
            let failed = request(json!({"model":gpt,"prompt":"outage empty"})).send();
            let outage = async {
                OUTAGE_ENTERED.acquire_many(2).await.unwrap().forget();
                db.batch_execute("ALTER TABLE image_billing_holds RENAME TO image_holds_away")
                    .await
                    .unwrap();
                OUTAGE_ANSWER.add_permits(2);
            };
            tokio::join!(failed, outage).0
        }
    );
    let mut outage_ids = Vec::new();
    for (response, status) in [(one.unwrap(), 200), (none.unwrap(), 502)] {
        assert_eq!(response.status(), status);
        let id = response.headers()["x-request-id"].to_str().unwrap();
        outage_ids.push(id.to_owned());
        response.bytes().await.unwrap();
    }
    tokio::time::sleep(Duration::from_secs(17)).await;
    assert_eq!(used().await, before);
    db.batch_execute("ALTER TABLE image_holds_away RENAME TO image_billing_holds")
        .await
        .unwrap();
    for (id, delivered) in outage_ids.iter().zip([1, 0]) {
        let log = wait_log(id).await;
        assert_eq!(log["delivered_images"], delivered, "{log}");
        assert_eq!(log["charged_requests"], delivered, "{log}");
    }
    assert!((used().await - before - 0.04).abs() < 1e-9);
    let row = db
        .query_one(
            "SELECT (SELECT count(*) FROM image_billing_holds),
             (SELECT count(*) FROM billing_applied_ops WHERE op_id=ANY($1::text[]))",
            &[&outage_ids
                .iter()
                .map(|id| format!("img:{id}"))
                .collect::<Vec<_>>()],
        )
        .await
        .unwrap();
    assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (0, 1));
    let jev_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jev_addr = jev_listener.local_addr().unwrap();
    let jev = tokio::spawn(async move {
        let app = Router::new().route(
            "/v1/systemone",
            post(|| async { Json(json!({"answers":{"nsfw":{"noul":0.51}}})) }),
        );
        axum::serve(jev_listener, app).await.unwrap()
    });
    let put_setting = async |key: &str, value: Value| {
        db.execute(
            "INSERT INTO settings (key, value) VALUES ($1, $2)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&key, &value.to_string()],
        )
        .await
        .unwrap();
    };
    put_setting(
        "jev_intercept",
        json!({
            "enabled": true, "openai_platform_enabled": true, "fail_open": false,
            "questions": [{"id": "nsfw", "instructions": "Is this content safe for work?"}],
            "base_url": format!("http://{jev_addr}"), "api_key": "jev-test",
            "safety_threshold": 0.5, "block_if_below": true
        }),
    )
    .await;
    for (case, audit, status) in [
        ("other model", json!({"downgrade_model":gpt}), 403),
        ("other pool", json!({"downgrade_pool":"p9"}), 403),
        ("same pool", json!({"downgrade_pool":"p1"}), 200),
    ] {
        put_setting("risk_audit_policy", audit).await;
        wired.store.risk.refresh_all().await.unwrap();
        let model = if status == 200 { gpt } else { "gpt-image-2" };
        let hits = CODEX_HITS.load(std::sync::atomic::Ordering::SeqCst);
        let result = request(
            json!({"model":model,"prompt":format!("a quiet harbour at dawn, {case} variation")}),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(result.status(), status, "{case}");
        let id = result.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let body: Value = result.json().await.unwrap();
        let sent = CODEX_HITS.load(std::sync::atomic::Ordering::SeqCst) - hits;
        assert_eq!(sent, usize::from(status == 200), "{case} {body}");
        if status == 403 {
            assert_eq!(body["error"]["code"], "image_policy_conflict", "{case}");
        } else {
            wait_log(&id).await;
        }
        assert_eq!(
            wired.dataplane.engine.node_inflight("codex_vm:o"),
            0,
            "{case}"
        );
    }
    db.batch_execute("DELETE FROM settings WHERE key IN ('jev_intercept','risk_audit_policy')")
        .await
        .unwrap();
    wired.store.risk.refresh_all().await.unwrap();
    jev.abort();
    for (stream, actual, expected) in [
        (false, false, 0.0),
        (true, false, 0.04),
        (false, true, 0.00305),
    ] {
        if actual {
            db.batch_execute(
                r#"UPDATE api_keys SET image_billing='{"mode":"actual"}' WHERE id='images'"#,
            )
            .await
            .unwrap();
        }
        let mut result = request(json!({"model":gpt,"prompt":"disconnect","stream":stream}))
            .send()
            .await
            .unwrap();
        let id = result.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(result.status(), 200);
        assert!(result.chunk().await.unwrap().is_some());
        drop(result);
        let log = wait_log(&id).await;
        assert_eq!(log["outcome"], "cancelled", "{log}");
        let sql = format!(
            "SELECT status::bigint, error_code, {} FROM usage_logs WHERE request_id=$1",
            vm2_store::usage_health::sla_error_pred()
        );
        let row = db.query_one(&sql, &[&id]).await.unwrap();
        let noted: (i64, String, bool) = (row.get(0), row.get(1), row.get(2));
        assert_eq!(noted, (499, "client_cancelled".to_owned(), false));
        assert_eq!(log["delivered_images"], u32::from(stream));
        assert_eq!(log["charged_requests"], u32::from(stream));
        assert_eq!(log["actual_usd"], expected);
    }
    for prompt in ["usage", "usage then null"] {
        let before = used().await;
        let response = request(json!({"model":gpt,"prompt":prompt,"stream":true}))
            .send()
            .await
            .unwrap();
        let id = response.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let status = response.status();
        let body = response.text().await.unwrap();
        let log = wait_log(&id).await;
        assert_eq!(status, 200, "{prompt} {body} {log}");
        assert!(body.contains("image_generation.completed"));
        assert_eq!(log["delivered_images"], 1);
        assert_eq!(log["charged_requests"], 1);
        assert_eq!(log["actual_usd"], 0.00305);
        assert_eq!(((used().await - before) * 1e8).round(), 305_000.0);
    }
    db.batch_execute("UPDATE api_keys SET quota=quota_used+0.001 WHERE id='images'")
        .await
        .unwrap();
    for (model, code, outcome) in [
        (gpt, 429, "image_budget_exceeded"),
        ("nano-banana-2", 502, "usage_incomplete"),
    ] {
        let response = request(json!({"model":model,"prompt":outcome}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            code,
            "{model} {}",
            response.text().await.unwrap()
        );
        let id = response.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let log = wait_log(&id).await;
        assert_eq!(log["outcome"], outcome);
        assert_eq!(log["charged_requests"], 0);
        assert_eq!(log["delivered_images"], 0);
    }
    db.batch_execute(
        r#"UPDATE api_keys SET image_billing='{"mode":"per_request"}',quota=0 WHERE id='images'"#,
    )
    .await
    .unwrap();
    let list: Value = http
        .get(format!("http://{addr}/v1/models"))
        .bearer_auth(IMAGE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["data"], json!([]));
    let missing = request(json!({"model":gpt,"prompt":"draw"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 503);
    assert_eq!(
        missing.json::<Value>().await.unwrap()["error"]["code"],
        "image_price_unavailable"
    );
    drop(db);
    server.abort();
    a.abort();
    b.abort();
    wired.stop_background_jobs();
    pg.cleanup().await;
}

#[cfg(unix)]
#[tokio::test]
async fn image_stream_failing_midway_charges_only_confirmed_images() {
    use axum::{Json, routing::post};
    use futures_util::{StreamExt, stream};
    use gateway_bin::image_transport::{GatewayConnection, GatewayListener};
    use std::time::Duration;
    use tokio::net::{TcpListener, UnixListener};
    use tokio::sync::Semaphore;
    let Some(pg) = TestPg::open("image_midway").await else {
        return;
    };
    seed(&pg).await;
    let tmp = TempDir::new("img-midway");
    let dir = tmp.path.join("data/run");
    std::fs::create_dir_all(&dir).unwrap();
    let codex = UnixListener::bind(dir.join("codex-kernel.sock")).unwrap();
    static FAIL: Semaphore = Semaphore::const_new(0);
    static ANSWER: Semaphore = Semaphore::const_new(0);
    async fn codex_images(Json(v): Json<Value>) -> Body {
        let prompt = v["body"]["prompt"].as_str().unwrap().to_owned();
        let first = if prompt == "none" {
            "data: {\"type\":\"image_generation.in_progress\"}\n\n".to_owned()
        } else {
            format!("data: {{\"type\":\"image_generation.completed\",\"b64_json\":\"{PNG}\"}}\n\n")
        };
        let end = async move {
            if prompt == "hang" {
                std::future::pending::<()>().await;
            }
            FAIL.acquire().await.unwrap().forget();
            Ok("event: image_generation.failed\ndata: {}\n\n".to_owned())
        };
        let first = stream::once(async move { Ok::<_, std::io::Error>(first) });
        Body::from_stream(first.chain(stream::once(end)))
    }
    let mock = Router::new().route(
        "/internal/v1/accounts/o/ops/{op}",
        post(|body: Json<Value>| async move {
            let prompt = body.0["body"]["prompt"].as_str().unwrap().to_owned();
            if prompt.starts_with("slow") {
                ANSWER.acquire().await.unwrap().forget();
            }
            let sse = [("content-type", "text/event-stream")];
            match prompt.as_str() {
                "slow" => {
                    let image = format!("data: {{\"type\":\"image_generation.completed\",\"b64_json\":\"{PNG}\"}}\n\n");
                    (StatusCode::OK, sse, Body::from(image))
                }
                "slow refusal" => (StatusCode::BAD_REQUEST, sse, Body::empty()),
                _ => (StatusCode::OK, sse, codex_images(body).await),
            }
        }),
    );
    let upstream = tokio::spawn(async move { axum::serve(codex, mock).await.unwrap() });
    let mut wired = image_runtime(&pg, &tmp).await;
    std::fs::write(
        tmp.path.join("routing.json"),
        r#"{"failover":{"total_retry_deadline_ms":5000,"queue_keepalive_delay_ms":500,"stream_keepalive_ms":50}}"#,
    )
    .unwrap();
    wired.store.runtime_view.reload_routing_now();
    wire_image_clients(&mut wired, &tmp);
    image_topology(&wired.dataplane.engine, true);
    let state = GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(wired.dataplane.clone()),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            GatewayListener(listener),
            build_gateway_router(state).into_make_service_with_connect_info::<GatewayConnection>(),
        )
        .await
        .unwrap()
    });
    let db = pg.pool.get().await.unwrap();
    db.batch_execute("UPDATE api_keys SET rpm=0 WHERE id='images'")
        .await
        .unwrap();
    let http = reqwest::Client::new();
    let begin = async |prompt: &str| {
        let mut response = http
            .post(format!("http://{addr}/v1/images/generations"))
            .bearer_auth(IMAGE)
            .json(&json!({"model":"gpt-image-2.6-flare","prompt":prompt,"stream":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{prompt}");
        let mut text = Vec::new();
        while !text.ends_with(b"\n\n") {
            text.extend_from_slice(&response.chunk().await.unwrap().unwrap());
        }
        (response, String::from_utf8(text).unwrap())
    };
    let (failed, hung, none, slow, refused) = tokio::join!(
        begin("fail"),
        begin("hang"),
        begin("none"),
        begin("slow"),
        begin("slow refusal")
    );
    for (_, first) in [&slow, &refused] {
        assert!(first.starts_with(": keepalive\n\n"), "{first}");
    }
    ANSWER.add_permits(2);
    tokio::time::sleep(Duration::from_millis(300)).await;
    FAIL.add_permits(2);
    for ((response, _), delivered, state, status, last) in [
        (failed, 1, "failed", 502, "image_stream_failed"),
        (none, 0, "failed", 502, "image_stream_failed"),
        (hung, 1, "failed", 502, "image_stream_failed"),
        (slow, 1, "success", 200, PNG),
        (refused, 0, "failed", 400, "event: error\ndata: "),
    ] {
        let id = response.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let rest = response.text().await.unwrap();
        assert!(rest.contains(last), "{rest}");
        assert!(state == "success" || rest.contains(": keepalive\n\n") || status == 400);
        let row = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let row = db
                    .query_opt(
                        "SELECT image_billing_snapshot,status::bigint,final_state,actual_cost,
                         (SELECT count(*) FROM image_billing_holds WHERE request_id=$1)
                         FROM usage_logs WHERE request_id=$1",
                        &[&id],
                    )
                    .await
                    .unwrap();
                if let Some(row) = row {
                    break row;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let log: Value = row.get(0);
        let cost = 0.04 * f64::from(delivered);
        assert_eq!(log["outcome"], state, "{log}");
        assert_eq!(log["delivered_images"], delivered, "{log}");
        assert_eq!(log["charged_requests"], delivered, "{log}");
        assert_eq!(log["actual_usd"], cost, "{log}");
        assert_eq!(row.get::<_, i64>(1), status);
        assert_eq!(row.get::<_, String>(2), state);
        assert_eq!(row.get::<_, f64>(3), cost);
        assert_eq!(row.get::<_, i64>(4), 0, "{log}");
    }
    let used: f64 = db
        .query_one("SELECT quota_used FROM api_keys WHERE id='images'", &[])
        .await
        .unwrap()
        .get(0);
    assert!((used - 0.12).abs() < 1e-9, "{used}");
    drop(db);
    server.abort();
    upstream.abort();
    wired.stop_background_jobs();
    pg.cleanup().await;
}

struct OwnBillingPool(Arc<dyn AuthStore>, PgPool);

#[async_trait]
impl AuthStore for OwnBillingPool {
    fn image_billing_pool(&self) -> Option<&PgPool> {
        Some(&self.1)
    }
    async fn authenticate_api_key(
        &self,
        raw: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        self.0.authenticate_api_key(raw).await
    }
    async fn acquire_concurrency(
        &self,
        key: &str,
        max: u32,
    ) -> Result<ConcurrencyPermit, StoreError> {
        self.0.acquire_concurrency(key, max).await
    }
    async fn acquire_key_and_user_concurrency(
        &self,
        key: &str,
        key_max: u32,
        user: Option<&str>,
        user_max: u32,
    ) -> Result<ConcurrencyPermit, StoreError> {
        self.0
            .acquire_key_and_user_concurrency(key, key_max, user, user_max)
            .await
    }
    async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
        self.0.record_billing_delta(delta).await
    }
}

const CLOSE_GATE: &str = "BEGIN; LOCK TABLE committed IN SHARE MODE";
const BLOCKED: &str = "SELECT EXISTS (SELECT FROM pg_locks
                       WHERE relation='committed'::regclass AND NOT granted)";

struct HoldGateway {
    pg: TestPg,
    tmp: TempDir,
    wired: WiredGatewayRuntime,
    handover: Arc<HandoverCoordinator>,
    billing: PgPool,
    addr: std::net::SocketAddr,
    server: tokio::task::JoinHandle<()>,
}

impl HoldGateway {
    async fn open(tag: &str) -> Option<Self> {
        Self::with_engine(
            tag,
            Arc::new(SchedulerEngine::new(EngineOptions::default())),
        )
        .await
    }

    async fn with_engine(tag: &str, engine: Arc<SchedulerEngine>) -> Option<Self> {
        use gateway_bin::image_transport::{GatewayConnection, GatewayListener};
        let pg = TestPg::open(tag).await?;
        seed(&pg).await;
        let tmp = TempDir::new(tag);
        let mut wired = image_runtime_with_engine(&pg, &tmp, engine).await;
        wire_image_clients(&mut wired, &tmp);
        image_topology(&wired.dataplane.engine, true);
        let billing = build_pg_pool(&pg.url, 2).unwrap();
        let auth = wired.dataplane.auth_store.clone();
        wired.dataplane.auth_store = Arc::new(OwnBillingPool(auth, billing.clone()));
        let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
        let state = GatewayHttpState::new(handover.clone(), Some(wired.dataplane.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                GatewayListener(listener),
                build_gateway_router(state)
                    .into_make_service_with_connect_info::<GatewayConnection>(),
            )
            .await
            .unwrap()
        });
        let db = pg.pool.get().await.unwrap();
        db.batch_execute(
            "UPDATE api_keys SET rpm=0 WHERE id='images';
             CREATE TABLE committed (request_id TEXT NOT NULL);
             CREATE FUNCTION note_commit() RETURNS trigger LANGUAGE plpgsql SET lock_timeout=0 AS $$
             BEGIN INSERT INTO committed VALUES (NEW.request_id); RETURN NULL; END $$;
             CREATE CONSTRAINT TRIGGER note_commit AFTER INSERT ON image_billing_holds
                DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION note_commit()",
        )
        .await
        .unwrap();
        drop(db);
        Some(Self {
            pg,
            tmp,
            wired,
            handover,
            billing,
            addr,
            server,
        })
    }

    async fn send(&self) -> tokio::net::TcpStream {
        use tokio::io::AsyncWriteExt;
        let text = json!({"model":"gpt-image-2.6-flare","prompt":"draw"}).to_string();
        let mut client = tokio::net::TcpStream::connect(self.addr).await.unwrap();
        client
            .write_all(
                format!(
                    "POST /v1/images/generations HTTP/1.1\r\nhost: {}\r\n\
                     authorization: Bearer {IMAGE}\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\n\r\n{text}",
                    self.addr,
                    text.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        client
    }

    async fn refused(&self, status: u16, code: &str) {
        let response = reqwest::Client::new()
            .post(format!("http://{}/v1/images/generations", self.addr))
            .bearer_auth(IMAGE)
            .json(&json!({"model":"gpt-image-2.6-flare","prompt":"draw"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{code}");
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["error"]["code"], code, "{error}");
    }

    async fn close(mut self) {
        self.server.abort();
        self.wired.stop_background_jobs();
        self.pg.cleanup().await;
    }
}

async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never true: {what}"))
}

async fn committed_log(db: &PgPool) -> ((i64, String, String, bool), Value) {
    let sql = format!(
        "SELECT status::bigint, final_state, error_code, {}, image_billing_snapshot
         FROM usage_logs JOIN committed USING (request_id)",
        vm2_store::usage_health::sla_error_pred()
    );
    let db = db.get().await.unwrap();
    let row = db.query_one(&sql, &[]).await.unwrap();
    ((row.get(0), row.get(1), row.get(2), row.get(3)), row.get(4))
}

#[tokio::test]
async fn image_hold_is_released_when_the_client_leaves_during_its_commit() {
    let Some(gateway) = HoldGateway::open("image_leave").await else {
        return;
    };
    let engine = gateway.wired.dataplane.engine.clone();
    let handover = gateway.handover.clone();
    let db = gateway.pg.pool.get().await.unwrap();
    let gate = gateway.billing.get().await.unwrap();
    let wait = async |sql: &str| {
        until(sql, async || {
            db.query_one(sql, &[]).await.unwrap().get::<_, bool>(0)
        })
        .await;
    };
    gate.batch_execute(CLOSE_GATE).await.unwrap();
    let client = gateway.send().await;
    wait(BLOCKED).await;
    assert_eq!(engine.node_inflight("codex_vm:o"), 1);
    drop(client);
    until("the gateway noticed the disconnect", async || {
        engine.node_inflight("codex_vm:o") == 0
    })
    .await;
    let tracked = handover.in_flight_count();
    gate.batch_execute("ROLLBACK").await.unwrap();
    wait("SELECT EXISTS (SELECT FROM committed)").await;
    assert!(handover.wait_inflight_drain(Duration::from_secs(10)).await);
    let row = db
        .query_one(
            "SELECT (SELECT count(*) FROM image_billing_holds),
                    (SELECT count(*) FROM usage_logs),
                    (SELECT count(*) FROM billing_applied_ops),
                    requests::bigint, quota_requests_used::bigint, quota_used
             FROM api_keys WHERE id='images'",
            &[],
        )
        .await
        .unwrap();
    let counts: Vec<i64> = (0..5_usize).map(|i| row.get::<_, i64>(i)).collect();
    assert_eq!(
        counts,
        [0_i64, 1, 0, 0, 0],
        "holds, logs, debits, requests, requests used"
    );
    assert_eq!(row.get::<_, f64>(5), 0.0);
    assert_eq!(tracked, 1);
    let (noted, log) = committed_log(&gateway.billing).await;
    assert_eq!(log["delivered_images"], 0, "{log}");
    assert_eq!(log["charged_requests"], 0, "{log}");
    assert_eq!(log["actual_usd"], 0.0, "{log}");
    let cancelled = (
        499_i64,
        "cancelled".to_owned(),
        "client_cancelled".to_owned(),
        false,
    );
    assert_eq!(noted, cancelled);

    db.batch_execute("UPDATE api_keys SET quota=0.03 WHERE id='images'")
        .await
        .unwrap();
    gateway.refused(429, "quota_exhausted").await;
    drop((db, gate));
    gateway.close().await;
}

#[tokio::test]
async fn image_hold_of_a_timed_out_request_is_released_or_ended_in_pg() {
    let Some(gateway) = HoldGateway::open("image_late").await else {
        return;
    };
    let handover = &gateway.handover;
    let auth = gateway.wired.dataplane.auth_store.clone();
    let turn = async || {
        auth.acquire_key_and_user_concurrency("images", 1, None, 0)
            .await
            .is_ok()
    };
    std::fs::write(
        gateway.tmp.path.join("routing.json"),
        r#"{"failover":{"total_retry_deadline_ms":3000}}"#,
    )
    .unwrap();
    gateway.wired.store.runtime_view.reload_routing_now();
    let db = gateway.pg.pool.get().await.unwrap();
    let gate = gateway.pg.pool.get().await.unwrap();

    gate.batch_execute(CLOSE_GATE).await.unwrap();
    gateway.refused(504, "gateway_timeout").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!((handover.in_flight_count(), turn().await), (1, false));
    gate.batch_execute("ROLLBACK").await.unwrap();
    assert!(handover.wait_inflight_drain(Duration::from_secs(10)).await);
    assert!(turn().await, "the key still counts the request");
    let (noted, log) = committed_log(&gateway.billing).await;
    let failed = (502_i64, "failed".to_owned(), "failed".to_owned(), true);
    assert_eq!(noted, failed);
    assert_eq!(log["charged_requests"], 0, "{log}");
    assert_eq!(log["actual_usd"], 0.0, "{log}");
    let row = db
        .query_one(
            "SELECT (SELECT count(*) FROM image_billing_holds), quota_used
             FROM api_keys WHERE id='images'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!((row.get::<_, i64>(0), row.get::<_, f64>(1)), (0, 0.0));

    let before = gateway.billing.status().size;
    gate.batch_execute(CLOSE_GATE).await.unwrap();
    gateway.refused(504, "gateway_timeout").await;
    assert_eq!(handover.in_flight_count(), 1);
    assert!(handover.wait_inflight_drain(Duration::from_secs(20)).await);
    let mut blocked = true;
    for _ in 0..60 {
        blocked = db.query_one(BLOCKED, &[]).await.unwrap().get(0);
        if !blocked {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let closed = before - gateway.billing.status().size;
    assert_eq!((blocked, closed), (false, 1), "COMMIT left in PG, closed");
    gate.batch_execute("ROLLBACK").await.unwrap();
    drop((db, gate));
    gateway.close().await;
}

#[tokio::test]
async fn image_request_which_ended_leaves_the_queue_for_a_connection() {
    let Some(gateway) = HoldGateway::open("image_queue").await else {
        return;
    };
    let billing = &gateway.billing;
    let busy = (billing.get().await.unwrap(), billing.get().await.unwrap());
    let client = gateway.send().await;
    until("the hold waits for a connection", async || {
        billing.status().waiting == 1
    })
    .await;
    assert!(gateway.handover.in_flight_count() > 0);
    drop(client);
    let left = gateway.handover.wait_inflight_drain(Duration::from_secs(4));
    assert!(left.await, "it still waits for a connection");
    drop(busy);
    let db = billing.get().await.unwrap();
    let row = db
        .query_one(
            "SELECT (SELECT count(*) FROM image_billing_holds),
                    (SELECT count(*) FROM committed), (SELECT count(*) FROM usage_logs)",
            &[],
        )
        .await
        .unwrap();
    let counts: [i64; 3] = std::array::from_fn(|i| row.get(i));
    assert_eq!(counts, [0, 0, 0], "holds, committed holds, logs");
    drop(db);
    gateway.close().await;
}

#[tokio::test]
async fn image_key_router_matrix_stops_before_rpm_leases_and_fallback() {
    let Some(pg) = TestPg::open("image_gate").await else {
        return;
    };
    seed(&pg).await;
    let tmp = TempDir::new("image-gate");
    let mut wired = image_runtime(&pg, &tmp).await;
    let engine = wired.dataplane.engine.clone();
    image_topology(&engine, true);
    let auth = &wired.dataplane.auth_store;
    let client = pg.pool.get().await.unwrap();
    client.batch_execute(r#"UPDATE api_keys SET image_billing='{"mode":"per_image","model_prices_usd":{"gpt-image-2":-1}}' WHERE id='images'"#).await.unwrap();
    assert!(auth.authenticate_api_key(IMAGE).await.is_err());
    client.batch_execute(r#"UPDATE api_keys SET image_billing='{"mode":"per_image","unit_price_usd":0.04}' WHERE id='images'"#).await.unwrap();
    drop(client);
    assert_eq!(
        auth.authenticate_api_key(STANDARD)
            .await
            .unwrap()
            .unwrap()
            .key_mode,
        KeyMode::Standard
    );
    assert_eq!(
        auth.authenticate_api_key(IMAGE)
            .await
            .unwrap()
            .unwrap()
            .key_mode,
        KeyMode::ImageOnly
    );
    let state = GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(wired.dataplane.clone()),
    );
    let ownership = state.route_ownership.clone();
    let before = ownership.snapshot();
    let app = build_gateway_router(state);
    let denied = "image_only_key_forbidden";
    for path in [
        "/v1/messages",
        "/v1/messages/count_tokens",
        "/v1/completions",
        "/v1/responses/compact",
        "/v1/responses/input_tokens",
        "/v1beta/models/nano-banana-2:generateContent",
        "/v1beta/models/nano-banana-2:streamGenerateContent",
        "/v1beta/models/nano-banana-2:countTokens",
        "/v1/agent/sessions",
        "/v1/alpha/search",
        "/v1/audio/transcriptions",
        "/v1/files",
        "/v1/openai/backend-api/files",
        "/v1/openai/backend-api/files/f/uploaded",
        "/v1/openai/backend-api/ps/mcp",
        "/v1/realtime/calls",
        "/v1/realtime/calls/a/hangup",
        "/v1/gemini/sessions/a",
        "/v1/google-ai-plan/interactions",
        "/v1beta/interactions:createPerUserQuota",
        "/images/generations",
        "/images/edits",
        "/v1/images/variations",
        "/chat/completions",
        "/responses",
        "/v1//responses",
        "/v1/./responses",
        "/v1/a/../responses",
        "/v1/responses?_method=GET",
    ] {
        check(&app, Request::post(path), "{}", 403, denied).await;
    }
    for path in [
        "/v1/responses",
        "/v1/realtime",
        "/v1/realtime/calls/a",
        "/v1/usage",
        "/v1/gemini/sessions",
        "/v1/google-ai-plan/models",
        "/models",
        "/models/x",
        "/v1/models/..",
        "/v1/models/a%2Fb",
        "/api/panel/api-keys",
        "/api/integration/v1/keys",
        "/admin/health",
        "/internal/v1/gateway/stats",
    ] {
        check(&app, Request::get(path), "", 403, denied).await;
    }
    for path in [
        "/v1/responses",
        "/v1/realtime",
        "/v1/models",
        "/v1/me/quota",
    ] {
        check(
            &app,
            Request::get(path)
                .header("connection", "Upgrade")
                .header("upgrade", "websocket"),
            "",
            403,
            denied,
        )
        .await;
    }
    for name in [
        "x-http-method-override",
        "x-vm2api-gemini-transport",
        "upgrade",
    ] {
        check(
            &app,
            Request::post("/v1/responses").header(name, "test"),
            "{}",
            403,
            denied,
        )
        .await;
    }
    for req in [
        Request::get("/v1/models").header("x-api-key", STANDARD),
        Request::get("/v1/models").header("x-goog-api-key", STANDARD),
        Request::get(format!("/v1/models?key={STANDARD}")),
        Request::get("/v1/models").header("authorization", format!("Bearer {STANDARD}")),
        Request::get("/v1/models").header("x-api-key", IMAGE),
    ] {
        check(&app, req, "", 400, "conflicting_credentials").await;
    }
    let hidden = app
        .clone()
        .oneshot(
            Request::post("/v1/messages?key=sk%2Dvm-image-test")
                .header("x-api-key", STANDARD)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hidden.status(), StatusCode::BAD_REQUEST);
    for path in [
        "/v1/images/generations",
        "/v1/images/edits",
        "/v1/chat/completions",
        "/v1/responses",
    ] {
        let post = || Request::post(path).header("content-type", "application/json");
        check(&app, post(), "{", 400, "invalid_image_request").await;
        check(&app, post(), "{}", 400, "image_model_required").await;
        for n in ["0", "5", "1.5", "1,\"n\":2"] {
            check(
                &app,
                post(),
                format!(r#"{{"model":"gpt-image-2","n":{n}}}"#),
                400,
                "invalid_image_request",
            )
            .await;
        }
        check(
            &app,
            post(),
            r#"{"model":"nano-banana-2","stream":true}"#,
            400,
            "image_stream_unsupported",
        )
        .await;
        check(
            &app,
            post(),
            r#"{"model":"text","model":"gpt-image-2"}"#,
            400,
            "invalid_image_request",
        )
        .await;
        check(
            &app,
            post(),
            r#"{"model":"gpt-image-2.6-sunburst"}"#,
            403,
            "model_not_allowed",
        )
        .await;
        check(&app, post(), r#"{"model":"gpt-5"}"#, 403, denied).await;
        check(
            &app,
            post(),
            r#"{"model":"gpt-5","tools":[{"type":"image_generation"}]}"#,
            403,
            denied,
        )
        .await;
        for field in [
            "tools",
            "tool_choice",
            "functions",
            "function_call",
            "previous_response_id",
            "audio",
        ] {
            check(
                &app,
                post(),
                json!({"model":"nano-banana-2", (field):null}).to_string(),
                403,
                denied,
            )
            .await;
        }
        for model in [
            "gpt-image-2.6-flare",
            "nano-banana-2",
            "models/GPT-IMAGE-2-2026-04-21",
        ] {
            let mut payload = match path {
                "/v1/chat/completions" => json!({"messages":[{"role":"user","content":"draw"}]}),
                "/v1/responses" => json!({"input":"draw"}),
                _ => json!({"prompt":"draw"}),
            };
            payload["model"] = json!(model);
            check(
                &app,
                post(),
                payload.to_string(),
                if path.ends_with("edits") { 400 } else { 503 },
                if path.ends_with("edits") {
                    "invalid_image_request"
                } else {
                    "image_transport_unavailable"
                },
            )
            .await;
        }
    }
    let multipart = "--abc\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nnano-banana-2\r\n--abc--\r\n";
    check(
        &app,
        Request::post("/v1/images/edits")
            .header("content-type", "multipart/form-data; boundary=abc"),
        multipart,
        400,
        "invalid_image_request",
    )
    .await;
    let list = check(&app, Request::get("/v1/models"), "", 200, "").await;
    assert_eq!(list["data"].as_array().unwrap().len(), 3);
    let client = pg.pool.get().await.unwrap();
    client.batch_execute("INSERT INTO api_key_pool_bindings (api_key_id,pool_id,is_default) VALUES ('images','p2',0), ('images','p3',0), ('images','p4',0)").await.unwrap();
    image_topology(&engine, false);
    let both = check(&app, Request::get("/v1/models"), "", 200, "").await;
    assert_eq!(both, list);
    let scoped = |pool: &str| Request::get("/v1/models").header("x-vm2api-pool", pool);
    let filtered = check(&app, scoped("p2"), "", 200, "").await;
    assert_eq!(filtered["data"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["data"][0]["id"], "gemini-3.1-flash-image");
    for bad in ["", "p1,p2", "p1/p2", "p 1"] {
        check(&app, scoped(bad), "", 400, "invalid_pool_header").await;
    }
    check(
        &app,
        scoped("p1").header("x-vm2api-pool", "p1"),
        "",
        400,
        "invalid_pool_header",
    )
    .await;
    check(&app, scoped("p9"), "", 403, "image_pool_not_allowed").await;
    assert_eq!(
        check(&app, scoped("p3"), "", 200, "").await["data"],
        json!([])
    );
    let key = auth.authenticate_api_key(IMAGE).await.unwrap().unwrap();
    for (pool, model, status, code) in [
        (None, "nano-banana-2", 200, "p2"),
        (None, "gpt-image-2-2026-04-21", 200, "p1"),
        (Some("p1"), "nano-banana-2", 403, "image_pool_not_allowed"),
        (
            Some("p3"),
            "gpt-image-2",
            403,
            "image_generation_unavailable",
        ),
        (Some("p4"), "gpt-image-2", 503, "image_route_unavailable"),
    ] {
        let mut headers = http::HeaderMap::new();
        if let Some(id) = pool {
            headers.insert("x-vm2api-pool", id.parse().unwrap());
        }
        let result = gateway_bin::prepare_image_acquire(
            &wired.dataplane,
            &key,
            &headers,
            &json!({"model":model,"prompt":"draw"}),
            "/v1/images/generations",
            format!("plan-{model}").into(),
            tokio::time::Instant::now() + std::time::Duration::from_secs(300),
        )
        .await;
        if status != 200 {
            let (actual, _, error) = resp_json_and_status(result.unwrap_err()).await;
            assert_eq!(actual.as_u16(), status, "{error}");
            assert_eq!(error["error"]["code"], code);
            continue;
        }
        let req = result.unwrap();
        assert_eq!(req.origin_pool_id, code);
        assert_eq!(req.max_wait_ms, Some(55_000));
        assert_eq!(
            req.min_config_version,
            engine.config_snapshot().config_version()
        );
        let scope = &req.api_key_scope;
        assert_eq!(scope.allowed_pool_ids, [code]);
        assert_eq!(scope.default_pool_id.as_deref(), Some(code));
        assert_eq!(scope.allowed_node_keys.len(), 1);
        assert_eq!(scope.allowed_models, std::slice::from_ref(&req.model));
        assert_eq!(
            scope.image_model_ids.as_ref().unwrap()[0],
            req.model.as_str()
        );
        assert!(scope.strict_tenant_only);
        assert_eq!(scope.owner_id.as_deref(), Some("__platform__"));
        for (path, payload) in [
            ("/v1/images/edits", json!({"model":model,"prompt":"edit"})),
            (
                "/v1/chat/completions",
                json!({"model":model,"messages":[{"role":"user","content":"draw"}]}),
            ),
            ("/v1/responses", json!({"model":model,"input":"draw"})),
        ] {
            let bridge = gateway_bin::prepare_image_acquire(
                &wired.dataplane,
                &key,
                &headers,
                &payload,
                path,
                format!("bridge-{model}").into(),
                tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            )
            .await
            .unwrap();
            assert_eq!(bridge.api_key_scope, req.api_key_scope);
        }
        let explain = engine.explain(req).await.unwrap();
        assert!(explain.ok, "{explain:?}");
        assert_eq!(explain.resolved_pool_id.as_deref(), Some(code));
    }
    drop(client);
    let google = check(&app, Request::get("/v1beta/models"), "", 200, "").await;
    assert_eq!(google["models"].as_array().unwrap().len(), 1);
    assert_eq!(google["models"][0]["supportedGenerationMethods"], json!([]));
    assert_eq!(
        google["models"][0]["imageOperations"],
        json!(["/v1/images/generations", "/v1/images/edits"])
    );
    assert_eq!(
        check(
            &app,
            Request::get("/v1beta/models/nano-banana-2"),
            "",
            200,
            ""
        )
        .await,
        google["models"][0]
    );
    let single = check(&app, Request::get("/v1/models/nano-banana-2"), "", 200, "").await;
    assert_eq!(single["id"], "gemini-3.1-flash-image");
    for path in [
        "/v1/models/gpt-5",
        "/v1/models/nano-banana-3",
        "/v1beta/models/gpt-image-2",
    ] {
        check(&app, Request::get(path), "", 404, "model_not_found").await;
    }
    for path in ["/v1/me/quota", "/v1/me/usage", "/api/usage/token"] {
        check(
            &app,
            Request::get(path).header("x-vm2api-pool", "p1"),
            "",
            400,
            "invalid_pool_header",
        )
        .await;
        check(&app, Request::get(path), "", 200, "").await;
    }
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(ownership.snapshot(), before);
    assert_eq!(auth.peek_rpm_count("images", engine.now_ms()).await, 0);
    let client = pg.pool.get().await.unwrap();
    client.batch_execute(r#"INSERT INTO settings (key,value) VALUES ('gemini_model_policy','{"models":{"nano-banana-2":{"enabled":false}}}')"#).await.unwrap();
    check(
        &app,
        Request::get("/v1/models/nano-banana-2"),
        "",
        404,
        "model_not_found",
    )
    .await;
    client
        .batch_execute("UPDATE settings SET value='{' WHERE key='gemini_model_policy'")
        .await
        .unwrap();
    check(
        &app,
        Request::get("/v1/models"),
        "",
        503,
        "image_policy_unavailable",
    )
    .await;
    client
        .batch_execute("DELETE FROM api_key_pool_bindings WHERE api_key_id='images'")
        .await
        .unwrap();
    check(
        &app,
        Request::get("/v1/models"),
        "",
        503,
        "auth_store_unavailable",
    )
    .await;
    assert_eq!(
        client
            .query_one("SELECT count(*) FROM usage_logs", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    drop(client);
    wired.stop_background_jobs();
    pg.cleanup().await;
}
