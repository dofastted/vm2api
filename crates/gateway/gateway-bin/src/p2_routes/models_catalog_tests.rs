use super::*;
use crate::proxy::{GatewayDataPlane, GatewayHttpState};
use serde_json::Value;
use std::collections::BTreeMap;

fn catalog_fixture() -> (GatewayHttpState, GatewayDataPlane) {
    use crate::handover::{GatewayRole, HandoverCoordinator};
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, AuthStore, BillingDelta, ConcurrencyPermit, DrainStats, ImageBilling,
        InflightMeta, KeyMode, LogSink, RequestAttemptRow, RequestDebugRow, RoutingSnapshot,
        StoreError, UsageLogRow,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, CragUdsClient, FailoverRunner, PriceCatalog,
    };
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::{BootstrapRequest, ConfigSnapshot, ProviderScope, Role};

    struct Store;
    #[async_trait::async_trait]
    impl AuthStore for Store {
        async fn read_setting_json(&self, key: &str) -> Result<Option<Value>, StoreError> {
            match key {
                "gpt_model_policy" => Ok(Some(json!({"models": {
                    "gpt-a": {"display_name":"A", "expose_fast":true, "catalog": {
                        "service_tiers":[{"id":"priority", "name":"Fast"}],
                        "supported_reasoning_levels":["low", "high"], "default_reasoning_level":"high",
                        "input_modalities":["text", "image", "future"], "supports_search_tool":true
                    }},
                    "gpt-b": {}, "gpt-c": {}, "gpt-disabled": {"enabled":false}
                }}))),
                "gemini_model_policy" => {
                    let mut policy = vm2_catalog::gemini::seed("");
                    policy["models"]["gemini-custom-override"] = json!({
                        "id": "gemini-custom-override",
                        "display_name": "Gemini Custom High",
                        "family": "gemini",
                        "enabled": true,
                        "sort": 99,
                        "capabilities": {
                            "context_window": 1000000,
                            "supports_thinking": true,
                            "supports_effort": true,
                            "supported_efforts": ["low", "LOW", "unsupported", "high", "off"]
                        },
                        "params": {
                            "default_effort": "high"
                        }
                    });
                    policy["models"]["gemini-custom-first"] = json!({
                        "id": "gemini-custom-first",
                        "display_name": "Gemini Custom First",
                        "family": "gemini",
                        "enabled": true,
                        "sort": 100,
                        "capabilities": {
                            "context_window": 1000000,
                            "supports_thinking": true,
                            "supports_effort": true,
                            "supported_efforts": ["low", "high"]
                        },
                        "params": {
                            "default_effort": "off"
                        }
                    });
                    Ok(Some(policy))
                }
                _ => Ok(None),
            }
        }
        async fn authenticate_api_key(
            &self,
            token: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            let mut key = ApiKeyAuthRecord {
                id: token.into(),
                status: "active".into(),
                tier_policy: Some(json!({"category":"oauth", "group_type":"all"})),
                ..Default::default()
            };
            match token {
                "mixed" => {
                    key.allowed_models = [
                        "gpt-a*",
                        "claude-sonnet-5-6",
                        "gemini-3.8-flash",
                        "gpt-image-2.6-flare",
                    ]
                    .map(CompactString::from)
                    .into();
                }
                "scoped" => {
                    key.allowed_models = ["gpt-a", "gpt-b", "gpt-disabled"]
                        .map(CompactString::from)
                        .into();
                    key.allowed_pool_ids = vec!["pool_catalog1".into()];
                    key.tier_policy = Some(
                        json!({"pool_binding_mode":"strict_pool", "default_pool_id":"pool_catalog1"}),
                    );
                }
                "images" => {
                    key.key_mode = KeyMode::ImageOnly;
                    key.image_billing = Some(ImageBilling::PerRequest {
                        unit_price_usd: Some(0.1),
                        model_prices_usd: BTreeMap::new(),
                    });
                    key.allowed_models = vec!["gpt-image-2.6-flare".into()];
                    key.tier_policy = Some(json!({
                        "category":"oauth", "group_type":"all", "permission_tier":"platform",
                        "pool_binding_mode":"all_resources"
                    }));
                }
                "gemini_codex" => {
                    key.allowed_models = [
                        "gpt-a",
                        "gemini-4-carbon",
                        "gemini-4-neon",
                        "gemini-4-hydrogen",
                        "gemini-helium",
                        "gemini-pro-orchestrator",
                        "gemini-pro-orchestrator-neon",
                        "gemini-3.1-flash-image",
                        "gemini-nano-banana-3",
                        "gemini-custom-override",
                        "gemini-custom-first",
                    ]
                    .map(CompactString::from)
                    .into();
                }
                _ => return Ok(None),
            }
            Ok(Some(key))
        }
        async fn acquire_concurrency(
            &self,
            _: &str,
            _: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            unreachable!()
        }
        async fn record_billing_delta(&self, _: BillingDelta) -> Result<(), StoreError> {
            unreachable!()
        }
    }
    impl FleetSnapshotStore for Store {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::default()
        }
        fn get_vm(&self, id: &str) -> Option<Arc<VmRuntimeRecord>> {
            Some(Arc::new(VmRuntimeRecord {
                vm_id: id.into(),
                node_key: "codex_vm:test".into(),
                schedulable: true,
                account_id: Some("account".into()),
                plan_tier: Some("pro".into()),
                ..Default::default()
            }))
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            unreachable!()
        }
    }
    impl CragLicenseVerifier for Store {
        fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
            unreachable!()
        }
    }
    #[async_trait::async_trait]
    impl LogSink for Store {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: std::time::Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }
    let node = json!({"node_key":"codex_vm:test", "node_type":NodeType::CodexVm, "node_id":"test", "provider":Provider::Openai});
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "catalog".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![serde_json::from_value(node.clone()).unwrap()],
            pools: vec![PoolConfig {
                id: "pool_catalog1".into(),
                enabled: true,
                provider_scope: ProviderScope::Openai,
                allowed_models: ["gpt-a", "gpt-c", "gpt-disabled", "gpt-image-2.6-flare"]
                    .map(CompactString::from)
                    .into(),
                members: vec![serde_json::from_value(node).unwrap()],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });
    let store = Arc::new(Store);
    let crag = Arc::new(CragUdsClient::new(
        std::env::temp_dir(),
        store.clone(),
        store.clone(),
    ));
    let failover = Arc::new(FailoverRunner::new(
        engine.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        Arc::new(NoopPreDispatchGate),
        crag.clone(),
        Arc::new(ApiDirectClient::default()),
    ));
    let dp = GatewayDataPlane {
        engine,
        auth_store: store.clone(),
        fleet_store: store.clone(),
        log_sink: store,
        failover,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        agent_sessions: Arc::new(AgentSessionClient::new(crag)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::default(),
        observability: None,
    };
    let state = GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(dp.clone()),
    );
    (state, dp)
}

async fn catalog_get(
    (state, dp): &(GatewayHttpState, GatewayDataPlane),
    key: &str,
    path: &str,
) -> Value {
    let uri: http::Uri = path.parse().unwrap();
    let (route, single) = parse_models_route(uri.path()).unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        format!("Bearer {key}").parse().unwrap(),
    );
    let resp = handle_models_route(state, dp, route, single, &headers, &uri).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn codex_catalog_is_additive_and_preserves_filtered_order() {
    let fixture = catalog_fixture();
    let plain = catalog_get(&fixture, "mixed", "/v1/models").await;
    assert!(plain.get("models").is_none());
    for path in ["/v1/models?limit=1000", "/v1/models?client_version="] {
        assert_eq!(catalog_get(&fixture, "mixed", path).await, plain);
    }
    let mut native = catalog_get(&fixture, "mixed", "/v1/models?client_version=0.180.0").await;
    let models = native
        .as_object_mut()
        .unwrap()
        .remove("models")
        .expect("missing Codex models");
    assert_eq!(native, plain);
    let models = models.as_array().unwrap();
    let data = plain["data"].as_array().unwrap();
    assert!(
        models
            .iter()
            .map(|m| &m["slug"])
            .eq(data.iter().map(|m| &m["id"]))
    );
    for m in models {
        assert!(m["display_name"].is_string());
        assert_eq!(m["visibility"], "list");
        assert_eq!(m["supported_in_api"], true);
        assert!(m["base_instructions"].is_string());
        assert_eq!(m["shell_type"], "unified_exec");
        assert!(m["priority"].is_i64());
        assert!(m["support_verbosity"].is_boolean());
        assert!(m["experimental_supported_tools"].is_array());
        assert_eq!(
            m["truncation_policy"],
            json!({"mode":"tokens", "limit":10000})
        );
    }
    assert_eq!(models[0]["display_name"], "A");
    assert_eq!(models[1]["slug"], "gpt-a-fast");
    for m in &models[..2] {
        assert_eq!(m["supported_reasoning_levels"][0]["effort"], "low");
        assert!(m["supported_reasoning_levels"][0]["description"].is_string());
        assert_eq!(m["default_reasoning_level"], "high");
        assert_eq!(m["input_modalities"], json!(["text", "image"]));
        assert_eq!(m["supports_search_tool"], true);
    }
}

#[tokio::test]
async fn codex_discovery_respects_key_pool_and_policy_and_image_only_scope() {
    let fixture = catalog_fixture();
    let scoped = catalog_get(&fixture, "scoped", "/models?limit=1&client_version=dev").await;
    assert_eq!(scoped["data"].as_array().unwrap().len(), 1);
    assert_eq!(scoped["models"].as_array().unwrap().len(), 1);
    assert_eq!(scoped["models"][0]["slug"], "gpt-a");
    let images = catalog_get(&fixture, "images", "/v1/models?client_version=dev").await;
    assert!(images.get("source").is_none());
    assert_eq!(images["data"][0]["id"], "gpt-image-2.6-flare");
    assert_eq!(images["models"].as_array().unwrap().len(), 1);
    assert_eq!(images["models"][0]["slug"], images["data"][0]["id"]);
}

#[tokio::test]
async fn codex_hint_does_not_change_google_or_single_model_routes() {
    let fixture = catalog_fixture();
    for path in ["/v1beta/models", "/v1/gemini/sessions", "/v1/models/gpt-a"] {
        let plain = catalog_get(&fixture, "mixed", path).await;
        let query = format!("{path}?client_version=0.180.0");
        assert_eq!(catalog_get(&fixture, "mixed", &query).await, plain);
    }
}

#[tokio::test]
async fn codex_catalog_exposes_gemini_reasoning_levels_and_preserves_gpt_and_image_models() {
    let fixture = catalog_fixture();
    let plain = catalog_get(&fixture, "gemini_codex", "/v1/models").await;
    let mut body = catalog_get(
        &fixture,
        "gemini_codex",
        "/v1/models?client_version=0.180.0",
    )
    .await;
    let models = body
        .as_object_mut()
        .unwrap()
        .remove("models")
        .expect("models array");
    assert_eq!(body, plain);
    let models = models.as_array().expect("models array");
    let find_model = |slug: &str| {
        models
            .iter()
            .find(|m| m["slug"] == slug)
            .unwrap_or_else(|| panic!("missing model {slug} in {models:?}"))
    };
    fn effort_names(m: &Value) -> Vec<&str> {
        m["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|lvl| {
                let effort = lvl["effort"].as_str().unwrap();
                assert_eq!(lvl["description"].as_str(), Some(effort));
                effort
            })
            .collect()
    }

    for (slug, expected_efforts, expected_default) in [
        (
            "gemini-4-carbon",
            vec!["low", "medium", "high"],
            Some("medium"),
        ),
        (
            "gemini-4-neon",
            vec!["low", "medium", "high", "xhigh"],
            Some("medium"),
        ),
        (
            "gemini-4-hydrogen",
            vec!["low", "medium", "high", "xhigh"],
            Some("medium"),
        ),
        (
            "gemini-helium",
            vec!["minimal", "low", "medium", "high", "xhigh"],
            Some("medium"),
        ),
        (
            "gemini-pro-orchestrator",
            vec!["low", "medium", "high"],
            Some("medium"),
        ),
        (
            "gemini-pro-orchestrator-neon",
            vec!["low", "medium", "high", "xhigh"],
            Some("medium"),
        ),
        ("gemini-custom-override", vec!["low", "high"], Some("high")),
        ("gemini-custom-first", vec!["low", "high"], Some("low")),
        ("gemini-3.1-flash-image", vec![], None),
        ("gemini-nano-banana-3", vec![], None),
        ("gpt-a", vec!["low", "high"], Some("high")),
    ] {
        let m = find_model(slug);
        assert_eq!(effort_names(m), expected_efforts, "levels for {slug}");
        assert_eq!(
            m["default_reasoning_level"].as_str(),
            expected_default,
            "default for {slug}"
        );
    }
}

fn make_endpoint(
    id: &str,
    base_url: &str,
    protocol: &str,
    prefix: Option<&str>,
    aliases: &[&str],
) -> Arc<gateway_store::ApiEndpointRecord> {
    let mut model_map = BTreeMap::new();
    let mut model_aliases = BTreeMap::new();
    for a in aliases {
        model_map.insert((*a).to_owned(), (*a).to_owned());
        model_aliases.insert((*a).to_owned(), vec![(*a).to_owned()]);
    }
    Arc::new(gateway_store::ApiEndpointRecord {
        id: CompactString::from(id),
        node_key: CompactString::from(format!("api_endpoint:{id}")),
        base_url: base_url.to_owned(),
        api_key: "sk-test".to_owned(),
        protocol: CompactString::from(protocol),
        proxy_url: None,
        headers: BTreeMap::new(),
        body_policy: None,
        model_map,
        enabled: true,
        api_key_entries: Vec::new(),
        disable_cooling: false,
        prefix: prefix.map(str::to_owned),
        model_aliases,
        max_concurrency: None,
    })
}

#[test]
fn api_endpoints_catalog_respects_prefix_force_prefix_and_official_only_expansion() {
    let gpt_policy = json!({
        "models": {
            "gpt-5.4": {
                "id": "gpt-5.4",
                "display_name": "GPT-5.4",
                "family": "codex",
                "enabled": true,
                "sort": 10,
                "expose_fast": true,
                "catalog": { "service_tiers": [{ "id": "priority", "name": "Priority" }] }
            },
            "gpt-5.4-mini": {
                "id": "gpt-5.4-mini",
                "display_name": "GPT-5.4 Mini",
                "family": "codex",
                "enabled": true,
                "sort": 20,
                "expose_fast": false
            }
        }
    });
    let (gpt_public, gpt_images) = build_gpt_public_and_image_models(&gpt_policy, &[]);
    let gpt_ids: Vec<&str> = gpt_public.iter().filter_map(|m| m["id"].as_str()).collect();
    assert_eq!(gpt_ids, vec!["gpt-5.4", "gpt-5.4-mini", "gpt-5.4-fast"]);
    assert!(gpt_images.iter().any(|m| m["id"] == "gpt-image-2.6-flare"));

    let claude = vec![json!({ "id": "claude-sonnet-4-6" })];
    let gemini = vec![json!({ "id": "gemini-2.5-flash" })];

    let third_party = make_endpoint(
        "relay-1",
        "https://relay.example.com/v1",
        "openai",
        Some("acme"),
        &["deepseek-v3"],
    );
    let ids_unforced =
        model_ids_for_api_endpoint(&third_party, &claude, &gpt_public, &gemini, false);
    assert_eq!(ids_unforced, vec!["deepseek-v3", "acme/deepseek-v3"]);

    let ids_forced = model_ids_for_api_endpoint(&third_party, &claude, &gpt_public, &gemini, true);
    assert_eq!(ids_forced, vec!["acme/deepseek-v3"]);

    let official_openai = make_endpoint(
        "official-oai",
        "https://api.openai.com/v1",
        "openai",
        Some("oai"),
        &["o3-custom"],
    );
    let official_ids_forced =
        model_ids_for_api_endpoint(&official_openai, &claude, &gpt_public, &gemini, true);
    assert_eq!(
        official_ids_forced,
        vec![
            "oai/o3-custom",
            "oai/gpt-5.4",
            "oai/gpt-5.4-mini",
            "oai/gpt-5.4-fast",
        ]
    );

    let eps = vec![third_party, official_openai];
    let pin = vec![CompactString::const_new("api_endpoint:relay-1")];
    let pinned_cat = build_api_endpoints_catalog(
        &eps,
        "all",
        Some(&pin),
        &claude,
        &gpt_public,
        &gemini,
        false,
    );
    let pinned_ids: Vec<&str> = pinned_cat.iter().filter_map(|m| m["id"].as_str()).collect();
    assert_eq!(pinned_ids, vec!["deepseek-v3", "acme/deepseek-v3"]);
}

#[test]
fn gpt_fast_alias_skips_codex_model_mapping_collisions() {
    let gpt_policy = json!({
        "models": {
            "gpt-5.4": {
                "id": "gpt-5.4",
                "display_name": "GPT-5.4",
                "family": "codex",
                "enabled": true,
                "sort": 10,
                "expose_fast": true,
                "catalog": { "service_tiers": [{ "id": "priority", "name": "Priority" }] }
            }
        }
    });
    let mappings = vec!["gpt-5.4-fast".to_owned()];
    let (gpt_public, _) = build_gpt_public_and_image_models(&gpt_policy, &mappings);
    let ids: Vec<&str> = gpt_public.iter().filter_map(|m| m["id"].as_str()).collect();
    assert_eq!(ids, vec!["gpt-5.4"]);
}

#[test]
fn default_claude_seed_models_advertise_image_and_multimodal_capabilities() {
    let models = super::models_catalog::default_claude_seed_models();
    for id in ["claude-opus-5-5", "claude-opus-5-6", "claude-sonnet-5-6"] {
        let row = models
            .iter()
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("missing {id}"));
        assert_eq!(
            row["capabilities"]["image_input"]["supported"], true,
            "{id}"
        );
        assert_eq!(row["capabilities"]["pdf_input"]["supported"], true, "{id}");
        assert_eq!(
            row["capabilities"]["structured_outputs"]["supported"], true,
            "{id}"
        );
        assert_eq!(
            row["capabilities"]["context_management"]["supported"], true,
            "{id}"
        );
    }
    let haiku45 = models
        .iter()
        .find(|m| m["id"] == "claude-haiku-4-5")
        .expect("missing claude-haiku-4-5");
    assert_eq!(haiku45["capabilities"]["image_input"]["supported"], true);
    assert_eq!(
        haiku45["capabilities"]["context_management"]["supported"],
        false
    );
}
