//! End-to-End Integration Tests for Rust Google AI Plan (`pi` protocol / Google Interactions):
//! - Standalone public access point (`/v1/google-ai-plan/*`, `/v1beta/interactions:createPerUserQuota`)
//! - Multi-protocol translation (Anthropic Messages, OpenAI Chat, OpenAI Responses, Gemini, native Interactions)
//! - Per-account dual-transport switching (`google_ai_plan` vs `craggemini`) & same-account `auto_fallback`
//! - Native Rust panel management APIs (`/api/panel/gemini/google-ai-plan/*`) + admin auth + secret masking

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use bytes::Bytes;
use compact_str::CompactString;
use gateway_bin::{
    DataplaneMode, DataplanePlatforms, GatewayDataPlane, GatewayHttpState, GatewayRole,
    GatewayRuntimeMeta, HandoverCoordinator, build_gateway_router, encode_base64url_nopad,
};
use gateway_platform::google_interactions::{
    GOOGLE_AI_PLAN_OAUTH_SCOPES, GOOGLE_AI_PLAN_SECRET_MASK, GoogleAiPlanTransportMode,
};
use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
use gateway_store::{
    ApiEndpointRecord, ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit, DrainStats,
    FleetSnapshotStore, InflightMeta, LogSink, MASTER_API_KEY_ID, RequestAttemptRow,
    RequestDebugRow, RoutingSnapshot, RuntimeViewConfig, RuntimeViewStore, StoreError, UsageLogRow,
    VmRuntimeRecord,
};
use gateway_upstream::{
    AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragGeminiClient, CragUdsClient,
    FailoverRunner, GoogleAiPlanClient, GoogleAiPlanStore, PriceCatalog,
    StoredGoogleAiPlanCredential, current_time_ms, current_unix_secs, generate_dpop_key,
};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use parking_lot::RwLock;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    BackendNodeConfig, BootstrapRequest, ConfigSnapshot, ConfigSyncRequest, MemberRole,
    NodeCapacityConfig, NodeType, PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, UnixListener};
use tower::ServiceExt;

struct AllowAllLicense;
impl CragLicenseVerifier for AllowAllLicense {
    fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
        CragLicenseVerdict::Allowed
    }
}

struct FileBackedTestFleet {
    routing_path: PathBuf,
    routing_cache: RwLock<Value>,
}

impl FileBackedTestFleet {
    fn new(routing_path: PathBuf, initial: Value) -> Arc<Self> {
        if let Some(p) = routing_path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        std::fs::write(&routing_path, serde_json::to_vec_pretty(&initial).unwrap()).unwrap();
        Arc::new(Self {
            routing_path,
            routing_cache: RwLock::new(initial),
        })
    }
}

impl FleetSnapshotStore for FileBackedTestFleet {
    fn routing(&self) -> Arc<RoutingSnapshot> {
        Arc::new(RoutingSnapshot {
            raw: self.routing_cache.read().clone(),
            ..RoutingSnapshot::default()
        })
    }
    fn routing_file_path(&self) -> Option<PathBuf> {
        Some(self.routing_path.clone())
    }
    fn reload_routing_now(&self) {
        if let Ok(raw) = std::fs::read_to_string(&self.routing_path) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                *self.routing_cache.write() = v;
            }
        }
    }
    fn get_vm(&self, _: &str) -> Option<Arc<VmRuntimeRecord>> {
        None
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
        Err(StoreError::NotFound("no token".into()))
    }
}

struct TestAuthStore {
    keys: HashMap<String, ApiKeyAuthRecord>,
    billing: Mutex<Vec<BillingDelta>>,
}

impl TestAuthStore {
    fn new() -> Arc<Self> {
        let mut keys = HashMap::new();
        keys.insert(
            "sk-master-admin".to_owned(),
            ApiKeyAuthRecord {
                id: CompactString::const_new(MASTER_API_KEY_ID),
                role: CompactString::const_new("master"),
                status: CompactString::const_new("active"),
                ..Default::default()
            },
        );
        keys.insert(
            "sk-user-all".to_owned(),
            ApiKeyAuthRecord {
                id: CompactString::const_new("ak_user_all"),
                role: CompactString::const_new("user"),
                status: CompactString::const_new("active"),
                ..Default::default()
            },
        );
        keys.insert(
            "sk-user-hydrogen-only".to_owned(),
            ApiKeyAuthRecord {
                id: CompactString::const_new("ak_hydro"),
                role: CompactString::const_new("user"),
                status: CompactString::const_new("active"),
                allowed_models: vec![CompactString::const_new("gemini-4-hydrogen")],
                ..Default::default()
            },
        );
        Arc::new(Self {
            keys,
            billing: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl AuthStore for TestAuthStore {
    async fn authenticate_api_key(
        &self,
        raw_key: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        Ok(self.keys.get(raw_key).cloned())
    }
    async fn acquire_concurrency(
        &self,
        key_id: &str,
        _max: u32,
    ) -> Result<ConcurrencyPermit, StoreError> {
        Ok(ConcurrencyPermit::new(key_id, "slot-1", None))
    }
    async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
        self.billing.lock().unwrap().push(delta);
        Ok(())
    }
}

#[derive(Default)]
struct TestLogSink {
    usage: Mutex<Vec<UsageLogRow>>,
}

#[async_trait]
impl LogSink for TestLogSink {
    fn enqueue_usage(&self, row: UsageLogRow) {
        self.usage.lock().unwrap().push(row);
    }
    fn enqueue_attempt(&self, _: RequestAttemptRow) {}
    fn enqueue_debug(&self, _: RequestDebugRow) {}
    fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
    fn clear_inflight(&self, _: &str) {}
    async fn drain(&self, _: std::time::Duration) -> Result<DrainStats, StoreError> {
        Ok(DrainStats::default())
    }
}

fn temp_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "vm2api-gap-e2e-{tag}-{}-{}",
        std::process::id(),
        current_time_ms()
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn bootstrap_gemini_engine(env_ids: &[&str]) -> Arc<SchedulerEngine> {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);
    let mut nodes = Vec::new();
    let mut members = Vec::new();
    for (i, id) in env_ids.iter().enumerate() {
        let nk = CompactString::from(format!("gemini_env:{id}"));
        nodes.push(BackendNodeConfig {
            node_key: nk.clone(),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::from(*id),
            provider: Provider::Google,
            protocol: Some(CompactString::const_new("gemini")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 10u16.saturating_sub(i as u16).max(1),
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: NodeCapacityConfig {
                max_concurrency: 4,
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
        });
        members.push(PoolMemberConfig {
            node_key: nk,
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::from(*id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: Some(10u16.saturating_sub(i as u16).max(1)),
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: (i as i32) + 1,
        });
    }
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-gap"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    members: members.clone(),
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_all__"),
                    members,
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        ..Default::default()
    });
    engine
}

async fn spawn_mock_google_server(
    fail_interactions: Arc<AtomicBool>,
    expected_nonce: Arc<Mutex<String>>,
) -> (
    String,
    Arc<Mutex<Vec<(String, String, Option<String>, bool, Value)>>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(Vec::<(
        String,
        String,
        Option<String>,
        bool,
        Value,
    )>::new()));
    let cap_srv = Arc::clone(&captured);

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cap = Arc::clone(&cap_srv);
            let fail_flag = Arc::clone(&fail_interactions);
            let nonce_ref = Arc::clone(&expected_nonce);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let cap = Arc::clone(&cap);
                    let fail_flag = Arc::clone(&fail_flag);
                    let nonce_ref = Arc::clone(&nonce_ref);
                    async move {
                        let path = req.uri().path().to_owned();
                        let auth = req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        let ua = req
                            .headers()
                            .get("user-agent")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let has_dpop = req.headers().get("dpop").is_some();
                        let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let body_json =
                            serde_json::from_slice::<Value>(&body_bytes).unwrap_or(Value::Null);
                        cap.lock().unwrap().push((
                            path.clone(),
                            auth,
                            ua,
                            has_dpop,
                            body_json.clone(),
                        ));

                        if path == "/token" {
                            let nonce = nonce_ref.lock().unwrap().clone();
                            let claims = json!({
                                "iss": "https://accounts.google.com",
                                "aud": "e2e-cid",
                                "nonce": nonce,
                                "exp": current_unix_secs() + 3600,
                                "email": "e2e@ultra.dev",
                                "sub": "sub-e2e"
                            });
                            let id_token = format!(
                                "{}.{}.sig",
                                encode_base64url_nopad(br#"{"alg":"RS256"}"#),
                                encode_base64url_nopad(&serde_json::to_vec(&claims).unwrap())
                            );
                            let body = json!({
                                "access_token": "e2e-access-token",
                                "refresh_token": "e2e-refresh-token",
                                "expires_in": 3599,
                                "scope": GOOGLE_AI_PLAN_OAUTH_SCOPES,
                                "id_token": id_token
                            })
                            .to_string();
                            return Ok::<_, Infallible>(
                                axum::http::Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            );
                        }

                        if fail_flag.load(Ordering::SeqCst) {
                            return Ok(axum::http::Response::builder()
                                .status(StatusCode::SERVICE_UNAVAILABLE)
                                .body(Full::new(Bytes::from(
                                    r#"{"error":{"message":"Interactions temporarily unavailable"}}"#,
                                )))
                                .unwrap());
                        }

                        let model = body_json
                            .get("model")
                            .and_then(Value::as_str)
                            .unwrap_or("gemini-4-hydrogen");
                        let sse = format!(
                            concat!(
                                "data: {{\"event_type\":\"step.start\",\"index\":0,\"step\":{{\"type\":\"thought\"}}}}\n\n",
                                "data: {{\"event_type\":\"step.delta\",\"index\":0,\"delta\":{{\"type\":\"thought_summary\",\"content\":{{\"type\":\"text\",\"text\":\"Reasoning on {model}\"}}}}}}\n\n",
                                "data: {{\"event_type\":\"step.delta\",\"index\":0,\"delta\":{{\"type\":\"thought_signature\",\"signature\":\"sig_e2e_1\"}}}}\n\n",
                                "data: {{\"event_type\":\"step.stop\",\"index\":0}}\n\n",
                                "data: {{\"event_type\":\"step.start\",\"index\":1,\"step\":{{\"type\":\"model_output\"}}}}\n\n",
                                "data: {{\"event_type\":\"step.delta\",\"index\":1,\"delta\":{{\"type\":\"text\",\"text\":\"Hello from Google AI Plan ({model})\"}}}}\n\n",
                                "data: {{\"event_type\":\"step.stop\",\"index\":1}}\n\n",
                                "data: {{\"event_type\":\"interaction.completed\",\"interaction\":{{\"id\":\"inter_e2e\",\"status\":\"completed\",\"usage\":{{\"total_input_tokens\":120,\"total_cached_tokens\":20,\"total_output_tokens\":15,\"total_thought_tokens\":5,\"total_tokens\":140}}}}}}\n\n",
                                "data: [DONE]\n\n"
                            ),
                            model = model
                        );
                        Ok(axum::http::Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Full::new(Bytes::from(sse)))
                            .unwrap())
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    (format!("http://127.0.0.1:{port}"), captured)
}

#[cfg(unix)]
async fn spawn_mock_craggemini_uds(sock_path: &Path) -> Arc<AtomicUsize> {
    let _ = std::fs::remove_file(sock_path);
    let listener = UnixListener::bind(sock_path).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let h = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let h = Arc::clone(&h);
                    async move {
                        let _ = req.into_body().collect().await;
                        h.fetch_add(1, Ordering::SeqCst);
                        let sse = concat!(
                            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello from CRAGGemini fallback\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":8,\"totalTokenCount\":28}}\n\n"
                        );
                        Ok::<_, Infallible>(
                            axum::http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    hits
}

async fn json_body(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "failed to parse JSON body ({e}): {}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

#[tokio::test]
async fn standalone_access_point_panel_api_and_dual_transport_auto_fallback_e2e() {
    let dir = temp_test_dir("full");
    let data_dir = dir.join("data");
    let routing_path = data_dir.join("routing.json");
    let fail_interactions = Arc::new(AtomicBool::new(false));
    let expected_nonce = Arc::new(Mutex::new(String::new()));
    let (mock_base, google_hits) =
        spawn_mock_google_server(Arc::clone(&fail_interactions), Arc::clone(&expected_nonce)).await;

    let initial_routing = json!({
        "compatibility": {
            "count_tokens": true
        },
        "gemini": {
            "enabled": true,
            "protocols": {
                "google.gemini": { "mode": "native", "enabled": true },
                "anthropic.messages": { "mode": "convert", "enabled": true },
                "openai.chat": { "mode": "convert", "enabled": true },
                "openai.responses": { "mode": "convert", "enabled": true }
            },
            "official_forward": {
                "enabled": true,
                "default_transport": "craggemini",
                "base_url": format!("{mock_base}/v1beta"),
                "oauth_client_id": "e2e-cid",
                "oauth_client_secret": "e2e-secret",
                "user_agent": "vm2api-pi/1.2.3",
                "custom_headers": { "X-Gateway-Mode": "ultra" },
                "system_prompt_mode": "prepend",
                "system_prompt_text": "Official preamble"
            }
        }
    });

    let fleet = FileBackedTestFleet::new(routing_path, initial_routing);
    let auth_store = TestAuthStore::new();
    let log_sink = Arc::new(TestLogSink::default());
    let engine = bootstrap_gemini_engine(&["env-shared"]);

    let gap_store = GoogleAiPlanStore::new(data_dir.clone(), None).unwrap();
    gap_store.set_token_url_override(Some(format!("{mock_base}/token")));
    gap_store.set_token_url_override(Some(format!("{mock_base}/token")));
    gap_store
        .save_credential(
            "env-shared",
            StoredGoogleAiPlanCredential {
                access_token: "tok-shared".to_owned(),
                refresh_token: "rt-shared".to_owned(),
                expires_at_ms: current_time_ms() + 3_600_000,
                dpop_key: generate_dpop_key().unwrap(),
                dpop_nonce: None,
                granted_scopes: vec!["openid".to_owned()],
                email: Some("shared@ultra.dev".to_owned()),
                sub: Some("sub-shared".to_owned()),
                reauth_required: false,
                last_error: None,
                updated_at_ms: current_time_ms(),
            },
        )
        .await
        .unwrap();
    let gap_client = GoogleAiPlanClient::new(Arc::clone(&gap_store), fleet.clone());

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));

    #[cfg(unix)]
    let craggemini_sock = dir.join("craggemini.sock");
    #[cfg(unix)]
    let craggemini_hits = spawn_mock_craggemini_uds(&craggemini_sock).await;

    #[cfg(unix)]
    let gemini_client = Arc::new(
        CragGeminiClient::new(dir.clone(), fleet.clone(), Arc::clone(&api_direct))
            .with_craggemini_socket(craggemini_sock),
    );
    #[cfg(not(unix))]
    let gemini_client = Arc::new(CragGeminiClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::clone(&api_direct),
    ));

    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            auth_store.clone(),
            fleet.clone(),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
        )
        .with_gemini_client(gemini_client)
        .with_google_ai_plan_client(Arc::clone(&gap_client)),
    );

    let dataplane = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth_store.clone(),
        fleet_store: fleet.clone(),
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink: log_sink.clone(),
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        handover,
        DataplaneMode::Anthropic,
        "127.0.0.1:1",
        Some(dataplane),
    )
    .with_dataplane_platforms(DataplanePlatforms {
        anthropic: true,
        codex: true,
        gemini: true,
        api: true,
    })
    .with_runtime_meta(GatewayRuntimeMeta {
        project_root: Some(dir.clone()),
        data_dir: Some(data_dir.clone()),
        base_url: Some("https://gw.example.test".to_owned()),
        rewrite_enabled: false,
    });
    let app = build_gateway_router(state);

    // 1. Standalone model catalog respects API key `allowed_models`
    let models_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/google-ai-plan/v1/models")
                .header("authorization", "Bearer sk-user-hydrogen-only")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(models_resp.status(), StatusCode::OK);
    let models_json = json_body(models_resp).await;
    assert_eq!(models_json["data"].as_array().unwrap().len(), 1);
    assert_eq!(models_json["data"][0]["id"], "gemini-4-hydrogen");

    // 2. Standalone Anthropic Messages endpoint -> Google Interactions API (with UA, preamble, Bearer, NO DPoP)
    let anth_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "max_tokens": 256,
                        "system": "Caller sys",
                        "messages": [{ "role": "user", "content": "Hello" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anth_resp.status(), StatusCode::OK);
    let anth_json = json_body(anth_resp).await;
    assert_eq!(
        anth_json["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["type"] == "text")
            .unwrap()["text"],
        "Hello from Google AI Plan (gemini-4-hydrogen)"
    );
    {
        let hits = google_hits.lock().unwrap();
        let last = hits.last().unwrap();
        assert_eq!(last.0, "/v1beta/interactions:createPerUserQuota");
        assert_eq!(last.1, "Bearer tok-shared");
        assert_eq!(last.2.as_deref(), Some("vm2api-pi/1.2.3"));
        assert!(!last.3, "Interactions request MUST NOT send DPoP header");
        assert_eq!(
            last.4["system_instruction"],
            "Official preamble\n\nCaller sys"
        );
        assert_eq!(last.4["store"], false);
    }

    // 3. Standalone endpoint rejects unsupported model with 400 (never falls back to CRAGGemini!)
    let bad_model = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/chat/completions")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-2.5-pro",
                        "messages": [{ "role": "user", "content": "Hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_model.status(), StatusCode::BAD_REQUEST);

    // 4. Direct native `pi` Interactions endpoint (`POST /v1/google-ai-plan/v1beta/interactions:createPerUserQuota`)
    let native_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon",
                        "store": true,
                        "stream": true,
                        "generation_config": { "temperature": 0.8, "thinking_level": "xhigh" },
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Native pi test" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(native_resp.status(), StatusCode::OK);
    assert_eq!(
        native_resp.headers().get("x-vm2api-via"),
        Some(&HeaderValue::from_static("google-ai-plan"))
    );
    let sse_text = String::from_utf8(
        native_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(sse_text.contains("Hello from Google AI Plan (gemini-4-carbon)"));
    {
        let hits = google_hits.lock().unwrap();
        let last = hits.last().unwrap();
        assert_eq!(last.4["store"], false);
        assert_eq!(last.4["generation_config"]["thinking_level"], "high");
        assert!(last.4["generation_config"].get("temperature").is_none());
    }

    // 5. Panel API auth guard: regular user key -> 403, admin key -> 200 & masked secret!
    let forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/panel/gemini/google-ai-plan/status")
                .header("authorization", "Bearer sk-user-all")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    let status_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/panel/gemini/google-ai-plan/status")
                .header("authorization", "Bearer sk-master-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json = json_body(status_resp).await;
    assert_eq!(status_json["runtime"], "rust");
    assert_eq!(
        status_json["config"]["oauth_client_secret"],
        GOOGLE_AI_PLAN_SECRET_MASK
    );
    assert_eq!(
        status_json["endpoints"]["interactions"],
        "https://gw.example.test/v1/google-ai-plan/v1beta/interactions:createPerUserQuota"
    );

    // 6. Per-account transport switch via Rust Panel API (`PATCH /environments/env-shared/transport`)
    //    and test same-account `auto_fallback` from failing Google AI Plan -> CRAGGemini!
    let patch_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PATCH)
                .uri("/api/panel/gemini/google-ai-plan/environments/env-shared/transport")
                .header("authorization", "Bearer sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "transport_mode": "auto_fallback" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), StatusCode::OK);
    assert_eq!(
        gap_store.get_transport_mode("env-shared"),
        GoogleAiPlanTransportMode::AutoFallback
    );

    #[cfg(unix)]
    {
        fail_interactions.store(true, Ordering::SeqCst);
        let fallback_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header("authorization", "Bearer sk-user-all")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gemini-4-hydrogen",
                            "stream": false,
                            "messages": [{ "role": "user", "content": "Test fallback" }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fallback_resp.status(), StatusCode::OK);
        let fb_json = json_body(fallback_resp).await;
        assert_eq!(
            fb_json["choices"][0]["message"]["content"],
            "Hello from CRAGGemini fallback"
        );
        assert_eq!(craggemini_hits.load(Ordering::SeqCst), 1);
        fail_interactions.store(false, Ordering::SeqCst);
    }

    // 7. Create standalone Google AI Plan account + complete OAuth login via Rust Panel API!
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments")
                .header("authorization", "Bearer sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "id": "gap-solo", "name": "Standalone Ultra" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::OK);

    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments/gap-solo/oauth/start")
                .header("authorization", "Bearer sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);
    let start_json = json_body(start_resp).await;
    let auth_url = start_json["session"]["auth_url"].as_str().unwrap();
    let redirect_uri = start_json["session"]["redirect_uri"].as_str().unwrap();
    let parsed_auth = reqwest::Url::parse(auth_url).unwrap();
    let state_param = parsed_auth
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let nonce_param = parsed_auth
        .query_pairs()
        .find(|(k, _)| k == "nonce")
        .unwrap()
        .1
        .into_owned();
    *expected_nonce.lock().unwrap() = nonce_param;

    // Bad state must fail 400 before hitting /token!
    let bad_cb = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments/gap-solo/oauth/complete")
                .header("authorization", "Bearer sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "callback_url": format!("{redirect_uri}?code=4%2F0Abad&state=wrong") })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_cb.status(), StatusCode::BAD_REQUEST);

    // Valid state completes OAuth and binds credential!
    let good_cb = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments/gap-solo/oauth/complete")
                .header("authorization", "Bearer sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "callback_url": format!("{redirect_uri}?code=4%2F0Agood&state={state_param}") })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(good_cb.status(), StatusCode::OK);
    let good_json = json_body(good_cb).await;
    assert_eq!(good_json["credential"]["ready"], true);
    assert_eq!(good_json["credential"]["email"], "e2e@ultra.dev");

    // Test-chat via Rust Panel API on the newly bound standalone account!
    let tc_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments/gap-solo/test-chat")
                .header("authorization", "Bearer sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "model": "gemini-3.5-flash-lite", "prompt": "Say OK" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tc_resp.status(), StatusCode::OK);
    let tc_json = json_body(tc_resp).await;
    assert_eq!(tc_json["ok"], true);
    assert_eq!(
        tc_json["text"],
        "Hello from Google AI Plan (gemini-3.5-flash-lite)"
    );

    // Verify usage logs captured `via = "google-ai-plan"`
    {
        let logs = log_sink.usage.lock().unwrap();
        assert!(
            logs.iter()
                .any(|r| r.via.as_deref() == Some("google-ai-plan")),
            "expected at least one usage log with via='google-ai-plan'"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[derive(Clone, Debug)]
enum MockInteractionsMode {
    Normal,
    TruncatedAfterFirstDelta,
    SseErrorFrame,
    QuotaPerDayExhausted,
    QuotaPerDayZero,
    ServiceDisabled,
}

async fn spawn_controllable_google_server(
    mode: Arc<Mutex<MockInteractionsMode>>,
) -> (
    String,
    Arc<Mutex<Vec<(String, Option<String>, Value)>>>,
    Arc<AtomicUsize>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(Vec::<(String, Option<String>, Value)>::new()));
    let interactions_hits = Arc::new(AtomicUsize::new(0));
    let cap_srv = Arc::clone(&captured);
    let hits_srv = Arc::clone(&interactions_hits);

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cap = Arc::clone(&cap_srv);
            let mode_ref = Arc::clone(&mode);
            let hits = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let cap = Arc::clone(&cap);
                    let mode_ref = Arc::clone(&mode_ref);
                    let hits = Arc::clone(&hits);
                    async move {
                        let path = req.uri().path().to_owned();
                        let ua = req
                            .headers()
                            .get("user-agent")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let body_json =
                            serde_json::from_slice::<Value>(&body_bytes).unwrap_or(Value::Null);
                        cap.lock()
                            .unwrap()
                            .push((path.clone(), ua, body_json.clone()));
                        hits.fetch_add(1, Ordering::SeqCst);

                        let current_mode = mode_ref.lock().unwrap().clone();
                        match current_mode {
                            MockInteractionsMode::QuotaPerDayExhausted => {
                                let raw = r#"{"error":{"code":429,"message":"Resource exhausted.","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"GenerateRequestsPerDayPerUserPerModel","quotaValue":"1000000"}]}]}}"#;
                                Ok::<_, Infallible>(
                                    axum::http::Response::builder()
                                        .status(StatusCode::TOO_MANY_REQUESTS)
                                        .header("content-type", "application/json")
                                        .header("retry-after", "3660")
                                        .body(Full::new(Bytes::from(raw)))
                                        .unwrap(),
                                )
                            }
                            MockInteractionsMode::QuotaPerDayZero => {
                                let raw = r#"{"error":{"code":429,"message":"Resource exhausted.","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"GenerateRequestsPerDayPerUserPerModel","quotaValue":"0"}]}]}}"#;
                                Ok(axum::http::Response::builder()
                                    .status(StatusCode::TOO_MANY_REQUESTS)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(raw)))
                                    .unwrap())
                            }
                            MockInteractionsMode::ServiceDisabled => {
                                let raw = r#"[{"error":{"code":403,"message":"Service disabled.","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"SERVICE_DISABLED"}]}}]"#;
                                Ok(axum::http::Response::builder()
                                    .status(StatusCode::FORBIDDEN)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(raw)))
                                    .unwrap())
                            }
                            MockInteractionsMode::TruncatedAfterFirstDelta => {
                                let partial = concat!(
                                    "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"model_output\"}}\n\n",
                                    "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"Partial chunk before drop\"}}\n\n"
                                );
                                Ok(axum::http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(Full::new(Bytes::from(partial)))
                                    .unwrap())
                            }
                            MockInteractionsMode::SseErrorFrame => {
                                let err_sse = concat!(
                                    "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"model_output\"}}\n\n",
                                    "data: {\"event_type\":\"error\",\"error\":{\"code\":\"internal\",\"message\":\"Upstream generation exploded\"}}\n\n"
                                );
                                Ok(axum::http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(Full::new(Bytes::from(err_sse)))
                                    .unwrap())
                            }
                            MockInteractionsMode::Normal => {
                                let model = body_json
                                    .get("model")
                                    .and_then(Value::as_str)
                                    .unwrap_or("gemini-4-hydrogen");
                                let sse = format!(
                                    concat!(
                                        "data: {{\"event_type\":\"step.start\",\"index\":0,\"step\":{{\"type\":\"thought\"}}}}\n\n",
                                        "data: {{\"event_type\":\"step.delta\",\"index\":0,\"delta\":{{\"type\":\"thought_summary\",\"content\":{{\"type\":\"text\",\"text\":\"Thinking\"}}}}}}\n\n",
                                        "data: {{\"event_type\":\"step.delta\",\"index\":0,\"delta\":{{\"type\":\"thought_signature\",\"signature\":\"sig_real_google_e2e\"}}}}\n\n",
                                        "data: {{\"event_type\":\"step.stop\",\"index\":0}}\n\n",
                                        "data: {{\"event_type\":\"step.start\",\"index\":1,\"step\":{{\"type\":\"model_output\"}}}}\n\n",
                                        "data: {{\"event_type\":\"step.delta\",\"index\":1,\"delta\":{{\"type\":\"text\",\"text\":\"Reply ({model})\"}}}}\n\n",
                                        "data: {{\"event_type\":\"step.stop\",\"index\":1}}\n\n",
                                        "data: {{\"event_type\":\"interaction.completed\",\"interaction\":{{\"id\":\"inter_reg\",\"status\":\"completed\",\"usage\":{{\"total_input_tokens\":50,\"total_cached_tokens\":10,\"total_output_tokens\":12,\"total_thought_tokens\":4,\"total_tokens\":62}}}}}}\n\n",
                                        "data: [DONE]\n\n"
                                    ),
                                    model = model
                                );
                                Ok(axum::http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(Full::new(Bytes::from(sse)))
                                    .unwrap())
                            }
                        }
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    (
        format!("http://127.0.0.1:{port}"),
        captured,
        interactions_hits,
    )
}

#[tokio::test]
async fn regression_ssot_routing_overlay_protocols_errors_and_truncation_e2e() {
    let dir = temp_test_dir("reg");
    let data_dir = dir.join("data");
    let routing_path = dir.join("config").join("routing.json");
    std::fs::create_dir_all(routing_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();

    let mock_mode = Arc::new(Mutex::new(MockInteractionsMode::Normal));
    let (mock_base, google_hits, interactions_hits) =
        spawn_controllable_google_server(Arc::clone(&mock_mode)).await;

    let initial_routing = json!({
        "compatibility": {
            "count_tokens": true
        },
        "gemini": {
            "enabled": true,
            "protocols": {
                "google.gemini": { "mode": "native", "enabled": true },
                "anthropic.messages": { "mode": "convert", "enabled": true },
                "openai.chat": { "mode": "convert", "enabled": true },
                "openai.responses": { "mode": "convert", "enabled": true }
            },
            "official_forward": {
                "enabled": true,
                "default_transport": "craggemini",
                "base_url": format!("{mock_base}/v1beta"),
                "user_agent": "vm2api-ua/1.0"
            }
        }
    });
    std::fs::write(
        &routing_path,
        serde_json::to_vec_pretty(&initial_routing).unwrap(),
    )
    .unwrap();

    // Use the REAL RuntimeViewStore watching `<project_root>/config/routing.json`!
    let fleet = RuntimeViewStore::new(
        RuntimeViewConfig {
            project_root: dir.clone(),
            routing_file: routing_path.clone(),
            mtime_fallback_interval: std::time::Duration::from_secs(60),
            enable_watcher: false,
        },
        None,
        None,
    )
    .unwrap();
    let auth_store = TestAuthStore::new();
    let log_sink = Arc::new(TestLogSink::default());

    // Start with a fresh UNBOOTSTRAPPED SchedulerEngine (config_version == 0, bootstrapped == false).
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);

    let gap_store = GoogleAiPlanStore::new(data_dir.clone(), None).unwrap();
    gap_store.set_token_url_override(Some(format!("{mock_base}/token")));
    let make_cred = |tok: &str| StoredGoogleAiPlanCredential {
        access_token: tok.to_owned(),
        refresh_token: format!("rt-{tok}"),
        expires_at_ms: current_time_ms() + 3_600_000,
        dpop_key: generate_dpop_key().unwrap(),
        dpop_nonce: None,
        granted_scopes: vec!["openid".to_owned()],
        email: Some(format!("{tok}@ultra.dev")),
        sub: Some(format!("sub-{tok}")),
        reauth_required: false,
        last_error: None,
        updated_at_ms: current_time_ms(),
    };
    gap_store
        .save_credential("env-shared", make_cred("tok-shared"))
        .await
        .unwrap();

    let gap_client = GoogleAiPlanClient::new(Arc::clone(&gap_store), fleet.clone());
    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));

    #[cfg(unix)]
    let craggemini_sock = dir.join("craggemini-reg.sock");
    #[cfg(unix)]
    let craggemini_hits = spawn_mock_craggemini_uds(&craggemini_sock).await;
    #[cfg(unix)]
    let gemini_client = Arc::new(
        CragGeminiClient::new(dir.clone(), fleet.clone(), Arc::clone(&api_direct))
            .with_craggemini_socket(craggemini_sock),
    );
    #[cfg(not(unix))]
    let gemini_client = Arc::new(CragGeminiClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::clone(&api_direct),
    ));

    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            auth_store.clone(),
            fleet.clone(),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
        )
        .with_gemini_client(gemini_client)
        .with_google_ai_plan_client(Arc::clone(&gap_client)),
    );

    let dataplane = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth_store.clone(),
        fleet_store: fleet.clone(),
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink: log_sink.clone(),
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::Anthropic,
        "127.0.0.1:1",
        Some(dataplane.clone()),
    )
    .with_dataplane_platforms(DataplanePlatforms {
        anthropic: true,
        codex: true,
        gemini: true,
        api: true,
    })
    .with_runtime_meta(GatewayRuntimeMeta {
        project_root: Some(dir.clone()),
        data_dir: Some(data_dir.clone()),
        base_url: Some("https://gw.reg.test".to_owned()),
        rewrite_enabled: false,
    });
    let app = build_gateway_router(state);

    // ------------------------------------------------------------------------
    // 1. Scheduler overlay isolation: standalone sync before Node bootstrap MUST NOT
    //    bump config_version or set control_plane_bootstrapped, and MUST survive
    //    Node bootstrap(v=1) & sync_config(v=2) and vanish immediately on DELETE!
    // ------------------------------------------------------------------------
    let create_solo = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments")
                .header(header::COOKIE, "kin_panel_token=sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "id": "gap-solo-reg", "name": "Solo Reg" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_solo.status(), StatusCode::OK);
    gap_store
        .save_credential("gap-solo-reg", make_cred("tok-solo"))
        .await
        .unwrap();
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    assert!(
        !engine.is_control_plane_bootstrapped(),
        "standalone overlay MUST NOT mark control_plane_bootstrapped"
    );
    assert_eq!(
        engine.config_snapshot().config_version(),
        0,
        "standalone overlay MUST NOT bump config_version"
    );
    assert!(
        engine
            .config_snapshot()
            .raw
            .nodes
            .iter()
            .any(|n| n.node_key == "gemini_env:gap-solo-reg")
    );

    // Simulate Node bootstrap (v=1) pushing `env-shared` -> must preserve `gap-solo-reg`!
    let shared_node = BackendNodeConfig {
        node_key: CompactString::const_new("gemini_env:env-shared"),
        node_type: NodeType::GeminiEnv,
        node_id: CompactString::const_new("env-shared"),
        provider: Provider::Google,
        protocol: Some(CompactString::const_new("gemini")),
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 10,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 4,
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
    };
    let shared_member = PoolMemberConfig {
        node_key: CompactString::const_new("gemini_env:env-shared"),
        node_type: NodeType::GeminiEnv,
        node_id: CompactString::const_new("env-shared"),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: Some(10),
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: 1,
    };
    let node_snapshot = |ver: u64| ConfigSnapshot {
        config_version: ver,
        nodes: vec![shared_node.clone()],
        pools: vec![
            PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![shared_member.clone()],
                ..Default::default()
            },
            PoolConfig {
                id: CompactString::const_new("__virtual_all__"),
                members: vec![shared_member.clone()],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-reg"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: node_snapshot(1),
        ..Default::default()
    });
    assert!(engine.is_control_plane_bootstrapped());
    assert_eq!(engine.config_snapshot().config_version(), 1);
    assert_eq!(engine.config_snapshot().raw.nodes.len(), 2);

    // Subsequent Node config_sync(v=2) MUST be applied (not dropped as stale) AND keep standalone overlay!
    let sync_res = engine.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: node_snapshot(2),
    });
    assert!(sync_res.applied);
    assert_eq!(sync_res.config_version, 2);
    assert!(
        engine
            .config_snapshot()
            .raw
            .nodes
            .iter()
            .any(|n| n.node_key == "gemini_env:gap-solo-reg")
    );

    // Creating a standalone env colliding with existing CRAGGemini `env-shared` MUST return 409!
    let collide_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments")
                .header(header::COOKIE, "kin_panel_token=sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "id": "env-shared", "name": "Collision" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(collide_resp.status(), StatusCode::CONFLICT);

    // Deleting a non-standalone shared account MUST return removed=false and preserve its credential!
    let del_shared = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/panel/gemini/google-ai-plan/environments/env-shared")
                .header(header::COOKIE, "kin_panel_token=sk-master-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_shared.status(), StatusCode::OK);
    assert_eq!(json_body(del_shared).await["removed"], false);
    assert!(gap_store.get_credential_status("env-shared").ready);

    // Deleting standalone `gap-solo-reg` MUST immediately remove it from scheduler nodes & pools!
    let del_solo = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/panel/gemini/google-ai-plan/environments/gap-solo-reg")
                .header(header::COOKIE, "kin_panel_token=sk-master-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_solo.status(), StatusCode::OK);
    assert_eq!(json_body(del_solo).await["removed"], true);
    let snap_after_del = engine.config_snapshot();
    assert!(
        !snap_after_del
            .raw
            .nodes
            .iter()
            .any(|n| n.node_key == "gemini_env:gap-solo-reg"),
        "deleted standalone account MUST be evicted from scheduler immediately"
    );
    assert!(
        !snap_after_del
            .raw
            .pools
            .iter()
            .flat_map(|p| p.members.iter())
            .any(|m| m.node_key == "gemini_env:gap-solo-reg")
    );

    // ------------------------------------------------------------------------
    // 2. SSOT routing.json path (`config/routing.json`) + forced reload on
    //    same-length consecutive PUT /config + Cookie admin auth!
    // ------------------------------------------------------------------------
    let put_cfg_1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/panel/gemini/google-ai-plan/config")
                .header(header::COOKIE, "kin_panel_token=sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "user_agent": "vm2api-ua/2.0" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_cfg_1.status(), StatusCode::OK);
    assert!(
        !data_dir.join("routing.json").exists(),
        "PUT /config MUST NOT write to data/routing.json"
    );
    let disk_routing: Value =
        serde_json::from_str(&std::fs::read_to_string(&routing_path).unwrap()).unwrap();
    assert_eq!(
        disk_routing["gemini"]["official_forward"]["user_agent"],
        "vm2api-ua/2.0"
    );

    // Second immediate same-length save (`vm2api-ua/3.0`, exact same byte length!)
    let put_cfg_2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/panel/gemini/google-ai-plan/config")
                .header(header::COOKIE, "kin_panel_token=sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "user_agent": "vm2api-ua/3.0" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_cfg_2.status(), StatusCode::OK);
    assert_eq!(gap_client.current_config().user_agent, "vm2api-ua/3.0");

    // ------------------------------------------------------------------------
    // 3. Anthropic count_tokens MUST short-circuit locally with ZERO upstream hits!
    // ------------------------------------------------------------------------
    let hits_before_count = interactions_hits.load(Ordering::SeqCst);
    let ct_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages/count_tokens")
                .header("x-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "messages": [{ "role": "user", "content": "Count my tokens please" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ct_resp.status(), StatusCode::OK);
    let ct_json = json_body(ct_resp).await;
    assert!(ct_json["input_tokens"].as_u64().unwrap_or(0) > 0);
    assert_eq!(
        interactions_hits.load(Ordering::SeqCst),
        hits_before_count,
        "count_tokens MUST NOT invoke Google Interactions upstream"
    );

    // ------------------------------------------------------------------------
    // 4. All 4 Wire Protocols through `/v1/google-ai-plan/*` + UA propagation +
    //    Anthropic multi-turn thought signature preservation!
    // ------------------------------------------------------------------------
    // 4a. Anthropic Messages (non-stream) -> records `sig_real_google_e2e`
    let anth_1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "max_tokens": 128,
                        "messages": [{ "role": "user", "content": "Turn 1" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anth_1.status(), StatusCode::OK);
    assert_eq!(
        google_hits.lock().unwrap().last().unwrap().1.as_deref(),
        Some("vm2api-ua/3.0")
    );

    // 4b. Anthropic multi-turn echoing back `sig_real_google_e2e` -> preserved verbatim!
    let anth_2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "max_tokens": 128,
                        "tools": [{
                            "name": "ping",
                            "description": "ping tool",
                            "input_schema": { "type": "object", "properties": {} }
                        }],
                        "messages": [
                            { "role": "user", "content": "Ping" },
                            {
                                "role": "assistant",
                                "content": [
                                    { "type": "thinking", "thinking": "Thinking", "signature": "sig_real_google_e2e" },
                                    { "type": "tool_use", "id": "tu_1", "name": "ping", "input": {} }
                                ]
                            },
                            {
                                "role": "user",
                                "content": [
                                    { "type": "tool_result", "tool_use_id": "tu_1", "content": "pong" }
                                ]
                            }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anth_2.status(), StatusCode::OK);
    {
        let hits = google_hits.lock().unwrap();
        let last_body = &hits.last().unwrap().2;
        let steps = last_body["input"].as_array().unwrap();
        let thought_step = steps.iter().find(|s| s["type"] == "thought").unwrap();
        assert_eq!(thought_step["signature"], "sig_real_google_e2e");
    }

    // 4c. OpenAI Chat Completions (non-stream + stream)
    let oai_chat = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/chat/completions")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "Hello OAI chat" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oai_chat.status(), StatusCode::OK);
    assert_eq!(
        json_body(oai_chat).await["choices"][0]["message"]["content"],
        "Reply (gemini-4-neon)"
    );

    let oai_chat_stream = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/chat/completions")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": true,
                        "messages": [{ "role": "user", "content": "Hello OAI stream" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oai_chat_stream.status(), StatusCode::OK);
    let oai_sse = String::from_utf8(
        oai_chat_stream
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(oai_sse.contains("Reply (gemini-4-neon)"));

    // 4d. OpenAI Responses API
    let oai_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/responses")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon",
                        "stream": false,
                        "input": "Hello Responses"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oai_resp.status(), StatusCode::OK);
    let oai_resp_json = json_body(oai_resp).await;
    assert!(
        oai_resp_json
            .to_string()
            .contains("Reply (gemini-4-carbon)")
    );

    // 4e. Gemini v1beta `:generateContent` & `:streamGenerateContent?alt=sse`
    let gem_nonstream = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/models/gemini-3.5-flash-lite:generateContent")
                .header("x-goog-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "contents": [{ "role": "user", "parts": [{ "text": "Hello Gemini" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gem_nonstream.status(), StatusCode::OK);
    assert!(
        json_body(gem_nonstream)
            .await
            .to_string()
            .contains("Reply (gemini-3.5-flash-lite)")
    );

    let gem_stream = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/models/gemini-3.5-flash-lite:streamGenerateContent?alt=sse")
                .header("x-goog-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "contents": [{ "role": "user", "parts": [{ "text": "Hello Gemini SSE" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gem_stream.status(), StatusCode::OK);
    let gem_sse = String::from_utf8(
        gem_stream
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(gem_sse.contains("Reply (gemini-3.5-flash-lite)"));

    // ------------------------------------------------------------------------
    // 5. Explicit `x-vm2api-gemini-transport: google_ai_plan` MUST work even
    //    when `DataplanePlatforms::off()`!
    // ------------------------------------------------------------------------
    let off_state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::Anthropic,
        "127.0.0.1:1",
        Some(dataplane.clone()),
    )
    .with_dataplane_platforms(DataplanePlatforms::off())
    .with_runtime_meta(GatewayRuntimeMeta {
        project_root: Some(dir.clone()),
        data_dir: Some(data_dir.clone()),
        base_url: None,
        rewrite_enabled: false,
    });
    let off_app = build_gateway_router(off_state);
    let hdr_override = off_app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", "sk-user-all")
                .header("x-vm2api-gemini-transport", "google_ai_plan")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "max_tokens": 64,
                        "messages": [{ "role": "user", "content": "Header override with off platforms" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hdr_override.status(), StatusCode::OK);

    // ------------------------------------------------------------------------
    // 6. Single-pass error classification & raw Google RPC `details` preservation
    // ------------------------------------------------------------------------
    // 6a. Native `:createPerUserQuota` preserves Retry-After + raw QuotaFailure details!
    *mock_mode.lock().unwrap() = MockInteractionsMode::QuotaPerDayExhausted;
    let native_429 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": true,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Hi" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(native_429.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        native_429.headers().get("retry-after"),
        Some(&HeaderValue::from_static("3660"))
    );
    let native_429_json = json_body(native_429).await;
    assert_eq!(
        native_429_json["error"]["details"][0]["@type"],
        "type.googleapis.com/google.rpc.QuotaFailure"
    );

    // 6a-verify: DailyLimitReached MUST cool down exact model `gemini-4-hydrogen` on `env-shared`
    // (0 upstream hits on immediate retry), while leaving `gemini-4-neon` schedulable in 6b!
    let hits_after_hydro_429 = interactions_hits.load(Ordering::SeqCst);
    let hydro_cooled = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": true,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Retry cooled model" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hydro_cooled.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        interactions_hits.load(Ordering::SeqCst),
        hits_after_hydro_429,
        "daily-limited model `gemini-4-hydrogen` MUST be cooled down in scheduler"
    );

    // 6b. Translated protocol gets rich classified message WITHOUT double "429 429" prefix!
    let trans_429 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "max_tokens": 64,
                        "messages": [{ "role": "user", "content": "Hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(trans_429.status(), StatusCode::TOO_MANY_REQUESTS);
    let trans_429_msg = json_body(trans_429).await["error"]["message"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    assert!(
        trans_429_msg.contains("resets in 1h 1m"),
        "expected formatted Retry-After reset window, got: {trans_429_msg}"
    );
    assert!(
        !trans_429_msg.contains("429 429"),
        "must not double-classify error message: {trans_429_msg}"
    );

    // 6c. 403 SERVICE_DISABLED: non-retryable (1 upstream hit) & MUST NOT set reauth_required!
    *mock_mode.lock().unwrap() = MockInteractionsMode::ServiceDisabled;
    let hits_before_sd = interactions_hits.load(Ordering::SeqCst);
    let sd_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon",
                        "max_tokens": 64,
                        "messages": [{ "role": "user", "content": "Hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sd_resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(interactions_hits.load(Ordering::SeqCst), hits_before_sd + 1);
    assert!(
        !gap_store
            .get_credential_status("env-shared")
            .reauth_required
    );

    // 6d. 429 QuotaPerDay=0 (ModelNotOnPlan): non-retryable (1 upstream hit)!
    *mock_mode.lock().unwrap() = MockInteractionsMode::QuotaPerDayZero;
    let hits_before_zero = interactions_hits.load(Ordering::SeqCst);
    let zero_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3.5-flash-lite",
                        "stream": true,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Hi" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(zero_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        interactions_hits.load(Ordering::SeqCst),
        hits_before_zero + 1
    );

    // ------------------------------------------------------------------------
    // 7. Native `:createPerUserQuota` truncated & SSE-error streams MUST fail
    //    closed (502 for stream=false, final_state="truncated" for stream=true)!
    // ------------------------------------------------------------------------
    *mock_mode.lock().unwrap() = MockInteractionsMode::TruncatedAfterFirstDelta;
    let trunc_nonstream = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Trunc test" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        trunc_nonstream.status(),
        StatusCode::BAD_GATEWAY,
        "truncated non-stream native Interactions MUST return 502, never 200/null"
    );

    let log_len_before = log_sink.usage.lock().unwrap().len();
    let trunc_stream = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon",
                        "stream": true,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Trunc SSE" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(trunc_stream.status(), StatusCode::OK);
    let _ = trunc_stream.into_body().collect().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    {
        let logs = log_sink.usage.lock().unwrap();
        assert!(logs.len() > log_len_before);
        let last = logs.last().unwrap();
        assert_eq!(
            last.final_state.as_deref(),
            Some("truncated"),
            "truncated native SSE stream MUST NOT log final_state='verified'"
        );
    }

    *mock_mode.lock().unwrap() = MockInteractionsMode::SseErrorFrame;
    let sse_err_nonstream = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "SSE err" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_err_nonstream.status(), StatusCode::BAD_GATEWAY);
    assert!(
        json_body(sse_err_nonstream)
            .await
            .to_string()
            .contains("Upstream generation exploded")
    );

    // ------------------------------------------------------------------------
    // 8. Mid-stream truncation AFTER first byte under `auto_fallback` MUST NOT
    //    trigger a secondary CRAGGemini UDS fallback!
    // ------------------------------------------------------------------------
    #[cfg(unix)]
    {
        gap_store
            .set_transport_mode("env-shared", GoogleAiPlanTransportMode::AutoFallback)
            .await
            .unwrap();
        *mock_mode.lock().unwrap() = MockInteractionsMode::TruncatedAfterFirstDelta;
        let crag_before = craggemini_hits.load(Ordering::SeqCst);
        let mid_drop = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header("authorization", "Bearer sk-user-all")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gemini-4-carbon",
                            "stream": true,
                            "messages": [{ "role": "user", "content": "Drop mid-stream" }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mid_drop.status(), StatusCode::OK);
        let body_txt = String::from_utf8(
            mid_drop
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(body_txt.contains("Partial chunk before drop"));
        assert_eq!(
            craggemini_hits.load(Ordering::SeqCst),
            crag_before,
            "auto_fallback MUST NEVER fire after first byte has been committed"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

struct MutableTestFleet {
    routing: RwLock<Value>,
    vms: RwLock<HashMap<String, Arc<VmRuntimeRecord>>>,
}

impl MutableTestFleet {
    fn new(routing: Value, vms: Vec<(String, VmRuntimeRecord)>) -> Arc<Self> {
        Arc::new(Self {
            routing: RwLock::new(routing),
            vms: RwLock::new(vms.into_iter().map(|(k, v)| (k, Arc::new(v))).collect()),
        })
    }

    fn set_vm(&self, key: impl Into<String>, rec: VmRuntimeRecord) {
        self.vms.write().insert(key.into(), Arc::new(rec));
    }
}

impl FleetSnapshotStore for MutableTestFleet {
    fn routing(&self) -> Arc<RoutingSnapshot> {
        Arc::new(RoutingSnapshot {
            raw: self.routing.read().clone(),
            ..RoutingSnapshot::default()
        })
    }
    fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
        self.vms.read().get(vm_id).cloned()
    }
    fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
        self.vms.read().values().cloned().collect()
    }
    fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
        None
    }
    fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
        vec![]
    }
    fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
        Err(StoreError::NotFound("no token".into()))
    }
}

async fn spawn_recording_http_proxy(target_origin: String) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&proxy_hits);

    tokio::spawn(async move {
        let forward_client = reqwest::Client::builder().no_proxy().build().unwrap();
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits_srv);
            let fwd = forward_client.clone();
            let origin = target_origin.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    let fwd = fwd.clone();
                    let origin = origin.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let path_q = req
                            .uri()
                            .path_and_query()
                            .map(|pq| pq.as_str())
                            .unwrap_or("/");
                        let url = format!("{origin}{path_q}");
                        let method =
                            reqwest::Method::from_bytes(req.method().as_str().as_bytes()).unwrap();
                        let mut rb = fwd.request(method, &url);
                        for (k, v) in req.headers() {
                            if k != header::HOST && k != header::CONTENT_LENGTH {
                                if let Ok(val) = v.to_str() {
                                    rb = rb.header(k.as_str(), val);
                                }
                            }
                        }
                        let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let up = rb.body(body_bytes).send().await.unwrap();
                        let status = StatusCode::from_u16(up.status().as_u16()).unwrap();
                        let mut builder = axum::http::Response::builder().status(status);
                        for (k, v) in up.headers() {
                            if let Ok(val) = HeaderValue::from_bytes(v.as_bytes()) {
                                builder = builder.header(k.as_str(), val);
                            }
                        }
                        let bytes = up.bytes().await.unwrap();
                        Ok::<_, Infallible>(builder.body(Full::new(bytes)).unwrap())
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    (format!("http://127.0.0.1:{port}"), proxy_hits)
}

#[tokio::test]
async fn shared_account_overlay_proxy_and_key_authz_regressions_e2e() {
    use scheduler_proto::{
        NodeTelemetryUpdate, PoolBindingMode, ProviderScope, TelemetryBatchRequest, TelemetrySource,
    };

    let dir = temp_test_dir("audit-fixes");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let fail_interactions = Arc::new(AtomicBool::new(false));
    let expected_nonce = Arc::new(Mutex::new(String::new()));
    let (mock_base, google_hits) =
        spawn_mock_google_server(Arc::clone(&fail_interactions), Arc::clone(&expected_nonce)).await;
    let (proxy_url, proxy_hits) = spawn_recording_http_proxy(mock_base.clone()).await;

    let routing = json!({
        "gemini": {
            "enabled": true,
            "protocols": {
                "google.gemini": { "mode": "native", "enabled": true },
                "anthropic.messages": { "mode": "convert", "enabled": true },
                "openai.chat": { "mode": "convert", "enabled": true },
                "openai.responses": { "mode": "convert", "enabled": true }
            },
            "official_forward": {
                "enabled": true,
                "default_transport": "craggemini",
                "base_url": format!("{mock_base}/v1beta"),
                "user_agent": "vm2api-audit/1.0"
            }
        }
    });

    // Shared CRAGGemini accounts in FleetSnapshotStore:
    // - `env-shared-proxied`: has inline HTTP proxy URL (Bug 1 + Bug 2).
    // - `env-shared-bad-proxy`: has configured `proxy_id` with no PG (Bug 1 fail-closed).
    // - `env-pin-target`: second shared account for Bug 3 `allowed_gemini_envs` pinning.
    let fleet = MutableTestFleet::new(
        routing,
        vec![
            (
                "gemini_env:env-shared-proxied".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("env-shared-proxied"),
                    node_key: CompactString::const_new("gemini_env:env-shared-proxied"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_url: Some(proxy_url.clone()),
                    proxy_ready: true,
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "gemini_env:env-shared-bad-proxy".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("env-shared-bad-proxy"),
                    node_key: CompactString::const_new("gemini_env:env-shared-bad-proxy"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: Some(CompactString::const_new("px-disabled-or-missing")),
                    proxy_url: None,
                    proxy_ready: true,
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "gemini_env:env-pin-target".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("env-pin-target"),
                    node_key: CompactString::const_new("gemini_env:env-pin-target"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_url: Some(proxy_url.clone()),
                    proxy_ready: true,
                    schedulable: true,
                    ..Default::default()
                },
            ),
        ],
    );

    let mut extra_keys = TestAuthStore::new().keys.clone();
    extra_keys.insert(
        "sk-anth-only".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_anth"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({ "group_type": "anthropic" })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-openai-only".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_openai"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({ "group_type": "openai" })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-api-only".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_api"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({ "category": "api", "group_type": "all" })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-pin-target".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_pin_target"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "group_type": "gemini",
                "allowed_gemini_envs": ["env-pin-target"]
            })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-pin-bad-proxy".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_pin_bad_px"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "group_type": "gemini",
                "allowed_gemini_envs": ["env-shared-bad-proxy"]
            })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-resource-empty".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_res_empty"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "group_type": "gemini",
                "permission_tier": "resource",
                "allowed_gemini_envs": []
            })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-pool-gemini".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_pool_gem"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool-gem-only")],
            tier_policy: Some(json!({
                "group_type": "anthropic",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool-gem-only"
            })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-pool-claude".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_pool_claude"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool-claude-only")],
            tier_policy: Some(json!({
                "group_type": "all",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool-claude-only"
            })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-pool-api-only".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_pool_api_only"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool-gem-only")],
            tier_policy: Some(json!({
                "category": "api",
                "group_type": "all",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool-gem-only"
            })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-pin-shared".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_pin_shared"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "group_type": "gemini",
                "allowed_gemini_envs": ["env-shared-proxied"]
            })),
            ..Default::default()
        },
    );
    let auth_store = Arc::new(TestAuthStore {
        keys: extra_keys,
        billing: Mutex::new(Vec::new()),
    });
    let log_sink = Arc::new(TestLogSink::default());

    // Build SchedulerEngine where `env-shared-proxied` has:
    // - non-empty CRAGGemini `supported_models` OMITTING `gemini-3.5-flash-lite`
    // - CRAG side DISABLED (`enabled = false` on node & virtual pool members)
    // - higher priority (`weight_tier = 10`) than `env-pin-target` (`weight_tier = 5`)
    let build_shared_snapshot = |config_version: u64, shared_enabled: bool| -> ConfigSnapshot {
        let mk_node = |id: &str, tier: u16, enabled: bool, models: Vec<&str>| BackendNodeConfig {
            node_key: CompactString::from(format!("gemini_env:{id}")),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::from(id),
            provider: Provider::Google,
            protocol: Some(CompactString::const_new("gemini")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: tier,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: models.into_iter().map(CompactString::from).collect(),
            capacity: NodeCapacityConfig {
                max_concurrency: 4,
                ..Default::default()
            },
            enabled,
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            quota_override: None,
            model_allowlist: vec![],
            active_hours_window: None,
            account_session_key: None,
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
        };
        let mk_member = |id: &str, tier: u16, enabled: bool, order: i32| PoolMemberConfig {
            node_key: CompactString::from(format!("gemini_env:{id}")),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::from(id),
            enabled,
            member_role: MemberRole::Active,
            weight_tier_override: Some(tier),
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: order,
        };
        let nodes = vec![
            mk_node(
                "env-shared-proxied",
                10,
                shared_enabled,
                vec!["gemini-4-hydrogen", "gemini-4-neon", "gemini-4-carbon"],
            ),
            mk_node(
                "env-pin-target",
                5,
                true,
                vec!["gemini-4-hydrogen", "gemini-4-neon", "gemini-4-carbon"],
            ),
            mk_node("env-shared-bad-proxy", 1, true, vec![]),
        ];
        let virtual_members = vec![
            mk_member("env-shared-proxied", 10, shared_enabled, 1),
            mk_member("env-pin-target", 5, true, 2),
            mk_member("env-shared-bad-proxy", 1, true, 3),
        ];
        ConfigSnapshot {
            config_version,
            nodes,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    provider_scope: ProviderScope::Google,
                    members: virtual_members.clone(),
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_all__"),
                    provider_scope: ProviderScope::Mixed,
                    members: virtual_members,
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool-gem-only"),
                    provider_scope: ProviderScope::Google,
                    members: vec![mk_member("env-pin-target", 5, true, 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool-claude-only"),
                    provider_scope: ProviderScope::Anthropic,
                    members: vec![],
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    };

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-audit"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: build_shared_snapshot(1, false),
        ..Default::default()
    });

    // Also mark `env-shared-proxied` CRAG seat unlicensed (`crag_license_ok = false`) AND
    // CRAG-side disabled via telemetry (`schedulable = false, unschedulable_reason = "disabled"`),
    // matching Node `src/lib/gemini/scheduler.mjs` telemetry for disabled/unauthenticated CRAG accounts!
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:env-shared-proxied"),
                crag_license_ok: Some(false),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("disabled"))),
                ..NodeTelemetryUpdate::default()
            }],
        },
    );
    // Also set a live telemetry override on an unrelated node (`env-pin-target`) to verify
    // `sync_standalone_envs_to_scheduler` NEVER wipes live telemetry on base nodes.
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:env-pin-target"),
                model_allowlist: Some(Some(vec![
                    CompactString::const_new("gemini-3.5-flash-lite"),
                    CompactString::const_new("gemini-4-hydrogen"),
                ])),
                ..NodeTelemetryUpdate::default()
            }],
        },
    );

    let gap_store = GoogleAiPlanStore::new(data_dir.clone(), None).unwrap();
    gap_store.set_token_url_override(Some(format!("{mock_base}/token")));
    let make_cred = |tok: &str| StoredGoogleAiPlanCredential {
        access_token: tok.to_owned(),
        refresh_token: format!("rt-{tok}"),
        expires_at_ms: current_time_ms() + 3_600_000,
        dpop_key: generate_dpop_key().unwrap(),
        dpop_nonce: None,
        granted_scopes: vec!["openid".to_owned()],
        email: Some(format!("{tok}@ultra.dev")),
        sub: Some(format!("sub-{tok}")),
        reauth_required: false,
        last_error: None,
        updated_at_ms: current_time_ms(),
    };
    gap_store
        .save_credential("env-shared-proxied", make_cred("tok-proxied"))
        .await
        .unwrap();
    gap_store
        .save_credential("env-pin-target", make_cred("tok-pin-target"))
        .await
        .unwrap();
    gap_store
        .save_credential("env-shared-bad-proxy", make_cred("tok-bad-proxy"))
        .await
        .unwrap();
    gap_store
        .set_transport_mode(
            "env-shared-proxied",
            GoogleAiPlanTransportMode::GoogleAiPlan,
        )
        .await
        .unwrap();

    let gap_client = GoogleAiPlanClient::new(Arc::clone(&gap_store), fleet.clone());
    // Sync shared-account overlay augmentation WITHOUT bumping `config_version`.
    gap_store.sync_standalone_envs_to_scheduler(&engine);
    assert_eq!(
        engine.config_snapshot().config_version(),
        1,
        "shared account overlay augmentation MUST NOT bump config_version"
    );

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));
    #[cfg(unix)]
    let audit_craggemini_sock = dir.join("craggemini-audit.sock");
    #[cfg(unix)]
    let audit_craggemini_hits = spawn_mock_craggemini_uds(&audit_craggemini_sock).await;
    #[cfg(unix)]
    let gemini_client = Arc::new(
        CragGeminiClient::new(dir.clone(), fleet.clone(), Arc::clone(&api_direct))
            .with_craggemini_socket(audit_craggemini_sock),
    );
    #[cfg(not(unix))]
    let gemini_client = Arc::new(CragGeminiClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::clone(&api_direct),
    ));
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            auth_store.clone(),
            fleet.clone(),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
        )
        .with_gemini_client(gemini_client)
        .with_google_ai_plan_client(Arc::clone(&gap_client)),
    );
    let dataplane = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth_store.clone(),
        fleet_store: fleet.clone(),
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink: log_sink.clone(),
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        handover,
        DataplaneMode::Anthropic,
        "127.0.0.1:1",
        Some(dataplane),
    )
    .with_dataplane_platforms(DataplanePlatforms {
        anthropic: true,
        codex: true,
        gemini: true,
        api: true,
    })
    .with_runtime_meta(GatewayRuntimeMeta {
        project_root: Some(dir.clone()),
        data_dir: Some(data_dir.clone()),
        base_url: Some("https://gw.example.test".to_owned()),
        rewrite_enabled: false,
    });
    let app = build_gateway_router(state);

    // ------------------------------------------------------------------------
    // Bug 1 + Bug 2: Shared CRAGGemini account (`env-shared-proxied`) whose CRAG
    // catalog omitted `gemini-3.5-flash-lite` AND whose CRAG side is disabled +
    // unlicensed MUST schedule `gemini-3.5-flash-lite` via BOTH `/v1/google-ai-plan/*`
    // and normal `/v1/chat/completions` (`transport_mode = google_ai_plan`), AND
    // traffic MUST traverse its bound FleetSnapshotStore proxy (not direct IP)!
    // ------------------------------------------------------------------------
    let proxy_before = proxy_hits.load(Ordering::SeqCst);
    let resp_gap_chat = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/chat/completions")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3.5-flash-lite",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "Shared flash-lite via gap" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_gap_chat.status(), StatusCode::OK);
    let body_gap_chat = json_body(resp_gap_chat).await;
    assert_eq!(
        body_gap_chat["choices"][0]["message"]["content"],
        "Hello from Google AI Plan (gemini-3.5-flash-lite)"
    );
    assert_eq!(
        google_hits.lock().unwrap().last().unwrap().1,
        "Bearer tok-proxied",
        "expected highest-priority augmented shared account `env-shared-proxied` to be selected"
    );
    assert!(
        proxy_hits.load(Ordering::SeqCst) > proxy_before,
        "shared CRAGGemini account request MUST traverse its FleetSnapshotStore proxy, never direct IP"
    );

    // Also verify CRAG-side `auth_unverified` telemetry STILL allows Google AI Plan scheduling,
    // AND model aliases (`gemini-3.5-flash-lite-high`, `models/gemini-3.5-flash-lite`,
    // `google-ai-plan/gemini-4-hydrogen`) schedule cleanly without 503 ModelUnsupported!
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:env-shared-proxied"),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("auth_unverified"))),
                ..NodeTelemetryUpdate::default()
            }],
        },
    );
    for (alias_model, expected_canonical) in [
        ("gemini-3.5-flash-lite-high", "gemini-3.5-flash-lite"),
        ("models/gemini-3.5-flash-lite", "gemini-3.5-flash-lite"),
        ("google-ai-plan/gemini-4-hydrogen", "gemini-4-hydrogen"),
    ] {
        let alias_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/google-ai-plan/v1/chat/completions")
                    .header("authorization", "Bearer sk-user-all")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": alias_model,
                            "stream": false,
                            "messages": [{ "role": "user", "content": format!("Alias {alias_model}") }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            alias_resp.status(),
            StatusCode::OK,
            "model alias '{alias_model}' MUST schedule on augmented shared account (CRAG auth_unverified)"
        );
        let alias_json = json_body(alias_resp).await;
        assert_eq!(
            alias_json["choices"][0]["message"]["content"],
            format!("Hello from Google AI Plan ({expected_canonical})")
        );
        if alias_model == "gemini-3.5-flash-lite-high" {
            let last_hit = google_hits.lock().unwrap().last().unwrap().clone();
            assert_eq!(
                last_hit.4["generation_config"]["thinking_level"], "high",
                "effort suffix from 'gemini-3.5-flash-lite-high' MUST be preserved into Interactions payload"
            );
        }
    }

    // Verify `sync_standalone_envs_to_scheduler` preserved `env-pin-target`'s live `model_allowlist`
    // (which allows `gemini-3.5-flash-lite` & `gemini-4-hydrogen` but NOT `gemini-4-neon`).
    let blocked_by_live_allowlist = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-pin-target")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Allowlist check" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        blocked_by_live_allowlist.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "overlay sync MUST NOT wipe live model_allowlist telemetry on base nodes"
    );

    // Bug 4: `auto_fallback` MUST NOT fall back to CRAGGemini when the requested model
    // (`gemini-3.5-flash-lite`) is only available via Google AI Plan overlay (omitted from CRAG catalog)!
    #[cfg(unix)]
    {
        gap_store
            .set_transport_mode("env-pin-target", GoogleAiPlanTransportMode::AutoFallback)
            .await
            .unwrap();
        gap_store.sync_standalone_envs_to_scheduler(&engine);
        fail_interactions.store(true, Ordering::SeqCst);
        let crag_hits_before = audit_craggemini_hits.load(Ordering::SeqCst);
        let google_hits_before = google_hits.lock().unwrap().len();
        let no_fb_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header("authorization", "Bearer sk-pin-target")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gemini-3.5-flash-lite",
                            "stream": false,
                            "messages": [{ "role": "user", "content": "Must not fallback to CRAG" }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        fail_interactions.store(false, Ordering::SeqCst);
        engine.unrest(scheduler_proto::UnrestRequest {
            node_key: CompactString::const_new("gemini_env:env-pin-target"),
            model_scope: None,
            permanent_only: false,
            clear_ban: true,
            credential_replaced: false,
        });
        assert!(
            google_hits.lock().unwrap().len() > google_hits_before,
            "auto_fallback test must hit mock Google AI Plan upstream (not scheduler-only 503)"
        );
        assert!(
            no_fb_resp.status().is_server_error(),
            "auto_fallback on overlay-only model should fail when Google AI Plan returns 503, got {}",
            no_fb_resp.status()
        );
        assert_eq!(
            audit_craggemini_hits.load(Ordering::SeqCst),
            crag_hits_before,
            "auto_fallback MUST NOT invoke CRAGGemini when model is only from Google AI Plan overlay"
        );
        gap_store
            .set_transport_mode("env-pin-target", GoogleAiPlanTransportMode::Inherit)
            .await
            .unwrap();
        gap_store.sync_standalone_envs_to_scheduler(&engine);
    }

    // Also works on normal `/v1/chat/completions` when `transport_mode = google_ai_plan`!
    let proxy_before_2 = proxy_hits.load(Ordering::SeqCst);
    let resp_normal_chat = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3.5-flash-lite",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "Shared flash-lite via normal route" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_normal_chat.status(), StatusCode::OK);
    assert!(proxy_hits.load(Ordering::SeqCst) > proxy_before_2);

    // Node `sync_config(config_version = 2)` MUST preserve monotonicity AND retain the overlay augmentation!
    let sync_res = engine.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: build_shared_snapshot(2, false),
    });
    assert!(sync_res.applied);
    assert_eq!(sync_res.config_version, 2);
    assert!(
        engine
            .config_snapshot()
            .get_node("gemini_env:env-shared-proxied")
            .unwrap()
            .supported_models
            .iter()
            .any(|m| m.as_str() == "gemini-3.5-flash-lite")
    );

    // Bug 1 fail-closed: shared account with unresolvable `proxy_id` MUST fail closed and NEVER
    // hit the mock Google server directly!
    let direct_hits_before = google_hits.lock().unwrap().len();
    let bad_px_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-pin-bad-proxy")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Must not leak IP" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        bad_px_resp.status().is_server_error(),
        "expected fail-closed 5xx for unresolvable proxy_id, got {}",
        bad_px_resp.status()
    );
    assert_eq!(
        google_hits.lock().unwrap().len(),
        direct_hits_before,
        "unresolvable proxy_id MUST NOT fall back to direct egress to Google"
    );

    // ------------------------------------------------------------------------
    // Bug 3: API key `group_type` platform isolation & `allowed_gemini_envs` pinning
    // on `/v1/google-ai-plan/v1beta/interactions:createPerUserQuota` & `/v1/google-ai-plan/v1/models`
    // ------------------------------------------------------------------------
    for forbidden_key in [
        "sk-anth-only",
        "sk-openai-only",
        "sk-api-only",
        "sk-pool-claude",
        "sk-pool-api-only",
    ] {
        let m_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/google-ai-plan/v1/models")
                    .header("authorization", format!("Bearer {forbidden_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            m_resp.status(),
            StatusCode::FORBIDDEN,
            "key {forbidden_key} MUST be rejected 403 on /v1/google-ai-plan/v1/models"
        );

        let m_single = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/google-ai-plan/v1/models/gemini-4-hydrogen")
                    .header("authorization", format!("Bearer {forbidden_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            m_single.status(),
            StatusCode::FORBIDDEN,
            "key {forbidden_key} MUST be rejected 403 on single model GET"
        );

        let i_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                    .header("authorization", format!("Bearer {forbidden_key}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gemini-4-hydrogen",
                            "stream": false,
                            "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Forbidden" }] }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            i_resp.status(),
            StatusCode::FORBIDDEN,
            "key {forbidden_key} MUST be rejected 403 on native interactions"
        );

        let chat_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/google-ai-plan/v1/chat/completions")
                    .header("authorization", format!("Bearer {forbidden_key}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gemini-4-hydrogen",
                            "stream": false,
                            "messages": [{ "role": "user", "content": "Forbidden chat" }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            chat_resp.status(),
            StatusCode::FORBIDDEN,
            "key {forbidden_key} MUST be rejected 403 on /v1/google-ai-plan/v1/chat/completions"
        );
    }

    // Pool-bound Gemini pool key (even with `group_type: "anthropic"`) IS allowed via its Gemini pool!
    let pool_gem_models = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/google-ai-plan/v1/models")
                .header("authorization", "Bearer sk-pool-gemini")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pool_gem_models.status(), StatusCode::OK);
    assert_eq!(
        json_body(pool_gem_models).await["data"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    let _ = PoolBindingMode::StrictPool; // keep import explicit

    // `allowed_gemini_envs: ["env-pin-target"]` MUST bypass higher-tier `env-shared-proxied`
    // and route strictly to `env-pin-target`!
    let pin_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-pin-target")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3.5-flash-lite",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Pinned env test" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pin_resp.status(), StatusCode::OK);
    assert_eq!(
        pin_resp.headers().get("x-vm2api-gemini-env"),
        Some(&HeaderValue::from_static("env-pin-target"))
    );
    assert_eq!(
        google_hits.lock().unwrap().last().unwrap().1,
        "Bearer tok-pin-target"
    );

    // `permission_tier: "resource"` with empty `allowed_gemini_envs: []` MUST fail closed on BOTH routes!
    let empty_models = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/google-ai-plan/v1/models")
                .header("authorization", "Bearer sk-resource-empty")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_models.status(), StatusCode::OK);
    assert!(
        json_body(empty_models).await["data"]
            .as_array()
            .unwrap()
            .is_empty(),
        "resource-tier key with empty allowed_gemini_envs MUST see zero models"
    );
    let empty_inter = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-resource-empty")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Empty pin" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        empty_inter.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "resource-tier key with empty allowed_gemini_envs MUST fail closed on native interactions"
    );

    // Unbind `env-pin-target` OAuth while `env-shared-proxied` remains ready:
    // `sk-pin-target` MUST now see zero models AND fail closed (never widening to `env-shared-proxied`)!
    gap_store.remove_credential("env-pin-target").await.unwrap();
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    let pin_models_after = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/google-ai-plan/v1/models")
                .header("authorization", "Bearer sk-pin-target")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pin_models_after.status(), StatusCode::OK);
    assert!(
        json_body(pin_models_after).await["data"]
            .as_array()
            .unwrap()
            .is_empty(),
        "pinned key MUST see zero models once its pinned env is no longer ready"
    );
    let pin_inter_after = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-pin-target")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Pinned unready" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        pin_inter_after.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "pinned key MUST NOT fall back to unpinned accounts when its pinned env is unready"
    );

    // ------------------------------------------------------------------------
    // Bug 2 manual disable check: Explicitly setting `schedulable = false` (via
    // FleetSnapshotStore AND/OR scheduler telemetry) MUST still block `env-shared-proxied`
    // even though Google AI Plan OAuth is ready and `transport_mode = google_ai_plan`!
    // ------------------------------------------------------------------------
    gap_store
        .remove_credential("env-shared-bad-proxy")
        .await
        .unwrap();
    // 1) FleetSnapshotStore manual `schedulable = false` removes `force_enable_if_disabled`
    fleet.set_vm(
        "gemini_env:env-shared-proxied",
        VmRuntimeRecord {
            vm_id: CompactString::const_new("env-shared-proxied"),
            node_key: CompactString::const_new("gemini_env:env-shared-proxied"),
            dataplane: CompactString::const_new("crag"),
            proxy_url: Some(proxy_url.clone()),
            proxy_ready: true,
            schedulable: false,
            ..Default::default()
        },
    );
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    let blocked_by_vm_sched = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/chat/completions")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3.5-flash-lite",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "Should be blocked by manual disable" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        blocked_by_vm_sched.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "manual schedulable=false on VmRuntimeRecord MUST block Google AI Plan scheduling"
    );

    // 2) Restore VmRuntimeRecord.schedulable = true, then manually disable via telemetry `schedulable=false`
    fleet.set_vm(
        "gemini_env:env-shared-proxied",
        VmRuntimeRecord {
            vm_id: CompactString::const_new("env-shared-proxied"),
            node_key: CompactString::const_new("gemini_env:env-shared-proxied"),
            dataplane: CompactString::const_new("crag"),
            proxy_url: Some(proxy_url),
            proxy_ready: true,
            schedulable: true,
            ..Default::default()
        },
    );
    gap_store.sync_standalone_envs_to_scheduler(&engine);
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:env-shared-proxied"),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("schedulable_false"))),
                ..NodeTelemetryUpdate::default()
            }],
        },
    );

    let blocked_by_telemetry_sched = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3.5-flash-lite",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Blocked by telemetry schedulable=false" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        blocked_by_telemetry_sched.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "manual schedulable=false telemetry MUST block Google AI Plan scheduling"
    );

    // Pinned key whose pinned env is manually disabled via live telemetry MUST see 0 models!
    let pin_shared_models_disabled = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/google-ai-plan/v1/models")
                .header("authorization", "Bearer sk-pin-shared")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pin_shared_models_disabled.status(), StatusCode::OK);
    assert!(
        json_body(pin_shared_models_disabled).await["data"]
            .as_array()
            .unwrap()
            .is_empty(),
        "pinned key MUST see zero models when its pinned env is manually disabled via telemetry"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn native_gap_interactions_enforces_precommit_deadline_on_non_streaming_drip_without_cutting_committed_stream()
 {
    use futures_util::stream;
    use http_body_util::StreamBody;
    use hyper::body::Frame;

    let dir = temp_test_dir("gap_native_precommit_deadline");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let non_stream_hits = Arc::new(AtomicUsize::new(0));
    let non_stream_chunks = Arc::new(AtomicUsize::new(0));
    let non_2xx_drip_hits = Arc::new(AtomicUsize::new(0));
    let non_2xx_drip_chunks = Arc::new(AtomicUsize::new(0));
    let stream_hits = Arc::new(AtomicUsize::new(0));
    let ns_hits_srv = Arc::clone(&non_stream_hits);
    let ns_chunks_srv = Arc::clone(&non_stream_chunks);
    let n2_hits_srv = Arc::clone(&non_2xx_drip_hits);
    let n2_chunks_srv = Arc::clone(&non_2xx_drip_chunks);
    let st_hits_srv = Arc::clone(&stream_hits);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mock_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let ns_h = Arc::clone(&ns_hits_srv);
            let ns_c = Arc::clone(&ns_chunks_srv);
            let n2_h = Arc::clone(&n2_hits_srv);
            let n2_c = Arc::clone(&n2_chunks_srv);
            let st_h = Arc::clone(&st_hits_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let ns_h = Arc::clone(&ns_h);
                    let ns_c = Arc::clone(&ns_c);
                    let n2_h = Arc::clone(&n2_h);
                    let n2_c = Arc::clone(&n2_c);
                    let st_h = Arc::clone(&st_h);
                    async move {
                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                        let body_s = v.to_string();
                        if body_s.contains("drip-503-test") {
                            n2_h.fetch_add(1, Ordering::SeqCst);
                            let drip_err = stream::unfold((), move |_| {
                                let n2_c = Arc::clone(&n2_c);
                                async move {
                                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                                    n2_c.fetch_add(1, Ordering::SeqCst);
                                    Some((
                                        Ok::<_, Infallible>(Frame::data(Bytes::from_static(b" "))),
                                        (),
                                    ))
                                }
                            });
                            return Ok::<_, Infallible>(
                                hyper::Response::builder()
                                    .status(StatusCode::SERVICE_UNAVAILABLE)
                                    .header("content-type", "application/json")
                                    .body(BodyExt::boxed(StreamBody::new(drip_err)))
                                    .unwrap(),
                            );
                        }
                        let is_stream_test = body_s.contains("committed-stream-test");
                        if !is_stream_test {
                            ns_h.fetch_add(1, Ordering::SeqCst);
                            let drip = stream::unfold((), move |_| {
                                let ns_c = Arc::clone(&ns_c);
                                async move {
                                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                                    ns_c.fetch_add(1, Ordering::SeqCst);
                                    Some((
                                        Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                            b": keepalive\n\n",
                                        ))),
                                        (),
                                    ))
                                }
                            });
                            return Ok::<_, Infallible>(
                                hyper::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(BodyExt::boxed(StreamBody::new(drip)))
                                    .unwrap(),
                            );
                        }
                        st_h.fetch_add(1, Ordering::SeqCst);
                        let committed_sse = stream::unfold(0u8, |step| async move {
                            match step {
                                0 => {
                                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                                    Some((
                                        Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                            b"data: {\"event_type\":\"interaction.start\"}\n\n",
                                        ))),
                                        1,
                                    ))
                                }
                                1 => {
                                    // Sleep longer than 120ms pre-commit deadline, well within 2000ms idle timeout
                                    tokio::time::sleep(std::time::Duration::from_millis(220)).await;
                                    let done = concat!(
                                        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"i-dl\",\"status\":\"completed\",\"outputs\":[{\"type\":\"text\",\"text\":\"ok\"}],\"usage\":{\"total_input_tokens\":5,\"total_output_tokens\":3}}}\n\n",
                                        "data: [DONE]\n\n"
                                    );
                                    Some((
                                        Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                            done.as_bytes(),
                                        ))),
                                        2,
                                    ))
                                }
                                _ => None,
                            }
                        });
                        Ok::<_, Infallible>(
                            hyper::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(BodyExt::boxed(StreamBody::new(committed_sse)))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let fleet = FileBackedTestFleet::new(
        data_dir.join("routing.json"),
        json!({
            "failover": {
                "max_account_switches": 0,
                "total_retry_deadline_ms": 120
            },
            "gemini": {
                "official_forward": {
                    "enabled": true,
                    "base_url": format!("http://127.0.0.1:{port}/v1beta"),
                    "header_timeout_ms": 5000,
                    "stream_idle_timeout_ms": 2000
                }
            }
        }),
    );
    let auth_store = TestAuthStore::new();
    let log_sink = Arc::new(TestLogSink::default());
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-gap-dl"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("gemini_env:env-dl"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("env-dl"),
                provider: Provider::Google,
                protocol: None,
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 10,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: vec![],
                capacity: NodeCapacityConfig {
                    max_concurrency: 4,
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("gemini_env:env-dl"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("env-dl"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    let gap_store = GoogleAiPlanStore::new(data_dir.clone(), None).unwrap();
    gap_store
        .save_credential(
            "env-dl",
            StoredGoogleAiPlanCredential {
                access_token: "tok-dl".to_owned(),
                refresh_token: "rt-dl".to_owned(),
                expires_at_ms: current_time_ms() + 3_600_000,
                dpop_key: generate_dpop_key().unwrap(),
                dpop_nonce: None,
                granted_scopes: vec!["openid".to_owned()],
                email: Some("dl@ultra.dev".to_owned()),
                sub: Some("sub-dl".to_owned()),
                reauth_required: false,
                last_error: None,
                updated_at_ms: current_time_ms(),
            },
        )
        .await
        .unwrap();
    let gap_client = GoogleAiPlanClient::new(Arc::clone(&gap_store), fleet.clone());
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));
    let gemini_client = Arc::new(CragGeminiClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::clone(&api_direct),
    ));
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            auth_store.clone(),
            fleet.clone(),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
        )
        .with_gemini_client(gemini_client)
        .with_google_ai_plan_client(Arc::clone(&gap_client)),
    );
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth_store.clone(),
        fleet_store: fleet.clone(),
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            DataplaneMode::Anthropic,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all())
        .with_runtime_meta(GatewayRuntimeMeta {
            project_root: Some(dir.clone()),
            data_dir: Some(data_dir),
            base_url: Some("https://gw.example.test".to_owned()),
            rewrite_enabled: false,
        }),
    );

    // 1) Non-streaming dripping response MUST stop at 120ms pre-commit deadline with 504 + clean lease release
    let t_ns = std::time::Instant::now();
    let ns_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "drip-non-stream" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ns_resp.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(t_ns.elapsed() < std::time::Duration::from_secs(1));
    assert_eq!(non_stream_hits.load(Ordering::SeqCst), 1);
    assert!(
        non_stream_chunks.load(Ordering::SeqCst) >= 2,
        "expected >= 2 dripped chunks before 504, got {}",
        non_stream_chunks.load(Ordering::SeqCst)
    );
    assert_eq!(engine.health().active_leases, 0);

    // 2) Clear node timeout penalty, verify non-2xx dripping error body respects 120ms pre-commit deadline!
    engine.unrest(scheduler_proto::UnrestRequest {
        node_key: CompactString::const_new("gemini_env:env-dl"),
        model_scope: None,
        permanent_only: false,
        clear_ban: true,
        credential_replaced: false,
    });
    let t_n2 = std::time::Instant::now();
    let n2_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "drip-503-test" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(n2_resp.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(t_n2.elapsed() < std::time::Duration::from_secs(1));
    assert_eq!(non_2xx_drip_hits.load(Ordering::SeqCst), 1);
    assert!(
        non_2xx_drip_chunks.load(Ordering::SeqCst) >= 2,
        "expected >= 2 dripped chunks on non-2xx error body, got {}",
        non_2xx_drip_chunks.load(Ordering::SeqCst)
    );
    assert_eq!(engine.health().active_leases, 0);

    // 3) Clear penalty again, then verify committed streaming (`stream: true`) still runs past 120ms!
    engine.unrest(scheduler_proto::UnrestRequest {
        node_key: CompactString::const_new("gemini_env:env-dl"),
        model_scope: None,
        permanent_only: false,
        clear_ban: true,
        credential_replaced: false,
    });
    let st_resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": true,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "committed-stream-test" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(st_resp.status(), StatusCode::OK);
    let st_bytes = st_resp.into_body().collect().await.unwrap().to_bytes();
    let st_text = String::from_utf8_lossy(&st_bytes);
    assert!(st_text.contains("interaction.completed"), "got: {st_text}");
    assert_eq!(stream_hits.load(Ordering::SeqCst), 1);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(engine.health().active_leases, 0);

    mock_srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn native_gap_non_streaming_slow_billing_respects_deadline_releases_permit_and_finishes_billing()
 {
    use futures_util::stream;
    use http_body_util::StreamBody;
    use hyper::body::Frame;

    struct SlowBillingAuthStore {
        keys: Mutex<HashMap<String, ApiKeyAuthRecord>>,
        overlay_req_used: Mutex<HashMap<String, i64>>,
        persisted_req_used: Mutex<HashMap<String, i64>>,
        active_conc: Arc<AtomicUsize>,
        billing: Arc<Mutex<Vec<BillingDelta>>>,
        billing_done: Arc<AtomicUsize>,
        billing_entered_count: Arc<AtomicUsize>,
        billing_entered: Arc<tokio::sync::Notify>,
        gate_open: Arc<AtomicBool>,
        gate_notify: Arc<tokio::sync::Notify>,
    }

    async fn wait_billing_entered(
        count: &AtomicUsize,
        notify: &tokio::sync::Notify,
        target: usize,
    ) {
        while count.load(Ordering::SeqCst) < target {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if count.load(Ordering::SeqCst) >= target {
                break;
            }
            notified.await;
        }
    }

    impl SlowBillingAuthStore {
        fn build_effective_record(&self, raw_key: &str) -> Option<ApiKeyAuthRecord> {
            let mut rec = self.keys.lock().unwrap().get(raw_key)?.clone();
            let persisted = *self
                .persisted_req_used
                .lock()
                .unwrap()
                .get(rec.id.as_str())
                .unwrap_or(&0);
            let overlay = *self
                .overlay_req_used
                .lock()
                .unwrap()
                .get(rec.id.as_str())
                .unwrap_or(&0);
            rec.quota_requests_used = rec.effective_quota_requests_used() + persisted + overlay;
            let limit = rec.effective_quota_requests();
            if limit > 0 && rec.quota_requests_used >= limit {
                rec.status = CompactString::const_new("quota_exhausted");
            }
            Some(rec)
        }
    }

    #[async_trait]
    impl AuthStore for SlowBillingAuthStore {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            Ok(self.build_effective_record(raw_key))
        }
        async fn acquire_concurrency(
            &self,
            key_id: &str,
            max: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            let cur = self.active_conc.load(Ordering::SeqCst);
            if max > 0 && cur >= max as usize {
                return Err(StoreError::ConcurrencyLimitExceeded {
                    key_id: key_id.to_owned(),
                    max,
                });
            }
            self.active_conc.fetch_add(1, Ordering::SeqCst);
            let active_drop = Arc::clone(&self.active_conc);
            Ok(ConcurrencyPermit::new(
                key_id,
                "slot-1",
                Some(Box::new(move || {
                    active_drop.fetch_sub(1, Ordering::SeqCst);
                })),
            ))
        }
        fn stage_billing_overlay(&self, delta: &BillingDelta) -> bool {
            let mut map = self.overlay_req_used.lock().unwrap();
            *map.entry(delta.api_key_id.to_string()).or_insert(0) += delta.requests as i64;
            true
        }
        async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
            let staged = self.stage_billing_overlay(&delta);
            self.record_billing_delta_with_stage(delta, staged).await
        }
        async fn record_billing_delta_with_stage(
            &self,
            delta: BillingDelta,
            already_staged: bool,
        ) -> Result<(), StoreError> {
            if !already_staged {
                let _ = self.stage_billing_overlay(&delta);
            }
            self.billing_entered_count.fetch_add(1, Ordering::SeqCst);
            self.billing_entered.notify_waiters();
            loop {
                let notified = self.gate_notify.notified();
                if self.gate_open.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
            {
                let mut persisted = self.persisted_req_used.lock().unwrap();
                *persisted.entry(delta.api_key_id.to_string()).or_insert(0) +=
                    delta.requests as i64;
            }
            {
                let mut overlay = self.overlay_req_used.lock().unwrap();
                let entry = overlay.entry(delta.api_key_id.to_string()).or_insert(0);
                *entry = (*entry - delta.requests as i64).max(0);
            }
            self.billing.lock().unwrap().push(delta);
            self.billing_done.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    let dir = temp_test_dir("gap_slow_billing");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let upstream_hits_srv = Arc::clone(&upstream_hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mock_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&upstream_hits_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let body_s = String::from_utf8_lossy(&bytes);
                        let sse = if body_s.contains("fast-failed-with-usage") {
                            concat!(
                                "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"i-fail\",\"status\":\"failed\",\"usage\":{\"total_input_tokens\":18,\"total_output_tokens\":4}}}\n\n",
                                "data: [DONE]\n\n"
                            )
                        } else {
                            concat!(
                                "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"i-ok\",\"status\":\"completed\",\"outputs\":[{\"type\":\"text\",\"text\":\"ok\"}],\"usage\":{\"total_input_tokens\":40,\"total_output_tokens\":10}}}\n\n",
                                "data: [DONE]\n\n"
                            )
                        };
                        let s = stream::once(async move {
                            Ok::<_, Infallible>(Frame::data(Bytes::from(sse)))
                        });
                        Ok::<_, Infallible>(
                            hyper::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(BodyExt::boxed(StreamBody::new(s)))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let fleet = FileBackedTestFleet::new(
        data_dir.join("routing.json"),
        json!({
            "failover": {
                "max_account_switches": 0,
                "total_retry_deadline_ms": 350
            },
            "gemini": {
                "official_forward": {
                    "enabled": true,
                    "base_url": format!("http://127.0.0.1:{port}/v1beta"),
                    "header_timeout_ms": 5000,
                    "stream_idle_timeout_ms": 2000
                }
            }
        }),
    );

    let active_conc = Arc::new(AtomicUsize::new(0));
    let billing = Arc::new(Mutex::new(Vec::new()));
    let billing_done = Arc::new(AtomicUsize::new(0));
    let billing_entered_count = Arc::new(AtomicUsize::new(0));
    let billing_entered = Arc::new(tokio::sync::Notify::new());
    let gate_open = Arc::new(AtomicBool::new(false));
    let gate_notify = Arc::new(tokio::sync::Notify::new());
    let mut keys = HashMap::new();
    keys.insert(
        "sk-slow-billing".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_slow_billing"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            max_concurrency: Some(1),
            ..Default::default()
        },
    );
    keys.insert(
        "sk-capped-slow".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_capped_slow"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            max_concurrency: Some(1),
            quota_requests: 1,
            quota_requests_used: 0,
            ..Default::default()
        },
    );
    let auth_store: Arc<dyn AuthStore> = Arc::new(SlowBillingAuthStore {
        keys: Mutex::new(keys),
        overlay_req_used: Mutex::new(HashMap::new()),
        persisted_req_used: Mutex::new(HashMap::new()),
        active_conc: Arc::clone(&active_conc),
        billing: Arc::clone(&billing),
        billing_done: Arc::clone(&billing_done),
        billing_entered_count: Arc::clone(&billing_entered_count),
        billing_entered: Arc::clone(&billing_entered),
        gate_open: Arc::clone(&gate_open),
        gate_notify: Arc::clone(&gate_notify),
    });
    let log_sink = Arc::new(TestLogSink::default());
    let engine = bootstrap_gemini_engine(&["env-sb"]);

    let gap_store = GoogleAiPlanStore::new(data_dir.clone(), None).unwrap();
    gap_store
        .save_credential(
            "env-sb",
            StoredGoogleAiPlanCredential {
                access_token: "tok-sb".to_owned(),
                refresh_token: "rt-sb".to_owned(),
                expires_at_ms: current_time_ms() + 3_600_000,
                dpop_key: generate_dpop_key().unwrap(),
                dpop_nonce: None,
                granted_scopes: vec!["openid".to_owned()],
                email: Some("sb@ultra.dev".to_owned()),
                sub: Some("sub-sb".to_owned()),
                reauth_required: false,
                last_error: None,
                updated_at_ms: current_time_ms(),
            },
        )
        .await
        .unwrap();
    let gap_client = GoogleAiPlanClient::new(Arc::clone(&gap_store), fleet.clone());
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));
    let gemini_client = Arc::new(CragGeminiClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::clone(&api_direct),
    ));
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth_store),
            fleet.clone(),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
        )
        .with_gemini_client(gemini_client)
        .with_google_ai_plan_client(Arc::clone(&gap_client)),
    );
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store,
        fleet_store: fleet,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink: log_sink.clone(),
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::clone(&handover),
            DataplaneMode::Anthropic,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all())
        .with_runtime_meta(GatewayRuntimeMeta {
            project_root: Some(dir.clone()),
            data_dir: Some(data_dir),
            base_url: Some("https://gw.example.test".to_owned()),
            rewrite_enabled: false,
        }),
    );

    // Subcase A: Concurrency permit (max_concurrency=1) is released BEFORE bounded billing wait ends,
    // AND InflightGuard keeps graceful shutdown drain blocked until detached billing completes!
    let app1 = app.clone();
    let t1 = std::time::Instant::now();
    let req1_fut = tokio::spawn(async move {
        app1.oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-slow-billing")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "fast-ok" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
    });
    // Wait until Req 1's detached billing task enters slow `record_billing_delta_with_stage`
    // (Req 1 is STILL waiting inside its 350ms bounded wait and has NOT returned HTTP 200 yet!).
    wait_billing_entered(&billing_entered_count, &billing_entered, 1).await;
    assert!(
        !req1_fut.is_finished(),
        "Req 1 HTTP future must still be pending inside its bounded billing wait"
    );
    assert_eq!(active_conc.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);

    // Fire Req 2 immediately while Req 1 is still pending in its bounded wait on max_concurrency=1!
    let app2 = app.clone();
    let req2_fut = tokio::spawn(async move {
        app2.oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-slow-billing")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "fast-ok" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
    });
    wait_billing_entered(&billing_entered_count, &billing_entered, 2).await;
    // Prove Req 2 acquired the max_concurrency=1 permit, completed upstream, and entered billing
    // BEFORE Req 1 finished its bounded billing wait!
    assert!(
        !req1_fut.is_finished(),
        "Req 2 must run and release permit while Req 1 HTTP future is still waiting for bounded billing deadline"
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 2);
    assert_eq!(active_conc.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);

    let resp2 = req2_fut.await.unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let resp1 = req1_fut.await.unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    assert!(t1.elapsed() < std::time::Duration::from_millis(900));
    assert_eq!(active_conc.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(log_sink.usage.lock().unwrap().len(), 2);

    // Both detached billing tasks are still blocked and tracked by HandoverCoordinator::wait_inflight_drain!
    assert_eq!(handover.in_flight_count(), 2);
    {
        let mut drain_fut =
            Box::pin(handover.wait_inflight_drain(std::time::Duration::from_secs(2)));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(60), &mut drain_fut)
                .await
                .is_err(),
            "shutdown drain must wait while detached GAP billing tasks remain in flight"
        );
        gate_open.store(true, Ordering::SeqCst);
        gate_notify.notify_waiters();
        assert!(drain_fut.await);
    }
    assert_eq!(handover.in_flight_count(), 0);
    assert_eq!(billing_done.load(Ordering::SeqCst), 2);

    // Subcase B: Quota cap visibility under slow sync flush (`quota_requests=1`, `max_concurrency=1`):
    // Next serial request MUST be rejected with 429 BEFORE touching upstream while Req 1 flush is still blocked!
    gate_open.store(false, Ordering::SeqCst);
    let hits_before_cap = upstream_hits.load(Ordering::SeqCst);
    let cap_resp1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-capped-slow")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "fast-ok" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cap_resp1.status(), StatusCode::OK);
    assert_eq!(upstream_hits.load(Ordering::SeqCst), hits_before_cap + 1);
    assert_eq!(handover.in_flight_count(), 1);

    // Slow DB flush is STILL blocked, yet sequential Request 2 MUST immediately see quota exhausted (429) and skip upstream!
    let cap_resp2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-capped-slow")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "fast-ok" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cap_resp2.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(upstream_hits.load(Ordering::SeqCst), hits_before_cap + 1);
    gate_open.store(true, Ordering::SeqCst);
    gate_notify.notify_waiters();
    assert!(
        handover
            .wait_inflight_drain(std::time::Duration::from_secs(2))
            .await
    );
    assert_eq!(billing_done.load(Ordering::SeqCst), 3);

    // Subcase C: Streaming SSE reaches EOF & frees concurrency permit BEFORE slow billing finishes,
    // while keeping InflightGuard alive until billing finishes!
    gate_open.store(false, Ordering::SeqCst);
    let t_stream = std::time::Instant::now();
    let stream_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-slow-billing")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": true,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "fast-ok" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stream_resp.status(), StatusCode::OK);
    let stream_bytes = stream_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(
        t_stream.elapsed() < std::time::Duration::from_millis(300),
        "slow billing delayed streaming SSE EOF: {:?}",
        t_stream.elapsed()
    );
    assert!(String::from_utf8_lossy(&stream_bytes).contains("interaction.completed"));
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert_eq!(active_conc.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(handover.in_flight_count(), 1);
    gate_open.store(true, Ordering::SeqCst);
    gate_notify.notify_waiters();
    assert!(
        handover
            .wait_inflight_drain(std::time::Duration::from_secs(2))
            .await
    );
    assert_eq!(billing_done.load(Ordering::SeqCst), 4);

    // Subcase D: Non-streaming error arm with non-zero usage also respects deadline, frees permit, and finishes billing!
    gate_open.store(false, Ordering::SeqCst);
    let t3 = std::time::Instant::now();
    let resp3 = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-slow-billing")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "fast-failed-with-usage" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp3.status(), StatusCode::BAD_GATEWAY);
    assert!(t3.elapsed() < std::time::Duration::from_millis(700));
    assert_eq!(active_conc.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(handover.in_flight_count(), 1);
    assert_eq!(billing_done.load(Ordering::SeqCst), 4);
    {
        let mut drain_fut =
            Box::pin(handover.wait_inflight_drain(std::time::Duration::from_secs(2)));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(60), &mut drain_fut)
                .await
                .is_err(),
            "shutdown drain must wait while detached error-arm GAP billing task remains in flight"
        );
        gate_open.store(true, Ordering::SeqCst);
        gate_notify.notify_waiters();
        assert!(drain_fut.await);
    }
    assert_eq!(handover.in_flight_count(), 0);
    assert_eq!(billing_done.load(Ordering::SeqCst), 5);

    let recorded = billing.lock().unwrap();
    assert_eq!(recorded.len(), 5);
    assert_eq!(
        recorded
            .iter()
            .filter(|d| d.tokens_in == 40 && d.tokens_out == 10)
            .count(),
        4
    );
    assert!(
        recorded
            .iter()
            .any(|d| d.tokens_in == 18 && d.tokens_out == 4)
    );
    assert_eq!(
        recorded
            .iter()
            .filter(|d| d.api_key_id.as_str() == "ak_capped_slow")
            .count(),
        1
    );

    mock_srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn native_gap_pre_commit_deadline_bounds_slow_auth_and_slow_concurrency_permit() {
    use futures_util::stream;
    use http_body_util::{StreamBody, combinators::BoxBody};
    use hyper::body::Frame;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::net::TcpListener;

    struct ConfigurableSlowPreCommitAuth {
        auth_delay_ms: AtomicU64,
        conc_delay_ms: AtomicU64,
    }

    #[async_trait]
    impl AuthStore for ConfigurableSlowPreCommitAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            let ms = self.auth_delay_ms.load(Ordering::SeqCst);
            if ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            if raw_key == "sk-gap-deadline" {
                Ok(Some(ApiKeyAuthRecord {
                    id: CompactString::const_new("ak_gap_deadline"),
                    role: CompactString::const_new("user"),
                    status: CompactString::const_new("active"),
                    max_concurrency: Some(1),
                    ..Default::default()
                }))
            } else {
                Ok(None)
            }
        }

        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _max: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            let ms = self.conc_delay_ms.load(Ordering::SeqCst);
            if ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            Ok(ConcurrencyPermit::new(key_id, "slot-1", None))
        }

        async fn record_billing_delta(&self, _delta: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    let dir = temp_test_dir("gap_precommit_deadline");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let upstream_hits_srv = Arc::clone(&upstream_hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mock_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&upstream_hits_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |_req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let sse = concat!(
                            "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"i-ok\",\"status\":\"completed\",\"outputs\":[{\"type\":\"text\",\"text\":\"ok\"}],\"usage\":{\"total_input_tokens\":10,\"total_output_tokens\":5}}}\n\n",
                            "data: [DONE]\n\n"
                        );
                        let s = stream::once(async move {
                            Ok::<_, Infallible>(Frame::data(Bytes::from(sse)))
                        });
                        let body: BoxBody<Bytes, Infallible> = BodyExt::boxed(StreamBody::new(s));
                        Ok::<_, Infallible>(
                            hyper::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(body)
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let fleet = FileBackedTestFleet::new(
        data_dir.join("routing.json"),
        json!({
            "failover": {
                "max_account_switches": 0,
                "total_retry_deadline_ms": 120
            },
            "gemini": {
                "official_forward": {
                    "enabled": true,
                    "base_url": format!("http://127.0.0.1:{port}/v1beta"),
                    "header_timeout_ms": 5000,
                    "stream_idle_timeout_ms": 2000
                }
            }
        }),
    );

    let auth_concrete = Arc::new(ConfigurableSlowPreCommitAuth {
        auth_delay_ms: AtomicU64::new(0),
        conc_delay_ms: AtomicU64::new(0),
    });
    let auth_store: Arc<dyn AuthStore> = auth_concrete.clone();
    let log_sink = Arc::new(TestLogSink::default());
    let engine = bootstrap_gemini_engine(&["env-pd"]);

    let gap_store = GoogleAiPlanStore::new(data_dir.clone(), None).unwrap();
    gap_store
        .save_credential(
            "env-pd",
            StoredGoogleAiPlanCredential {
                access_token: "tok-pd".to_owned(),
                refresh_token: "rt-pd".to_owned(),
                expires_at_ms: current_time_ms() + 3_600_000,
                dpop_key: generate_dpop_key().unwrap(),
                dpop_nonce: None,
                granted_scopes: vec!["openid".to_owned()],
                email: Some("pd@ultra.dev".to_owned()),
                sub: Some("sub-pd".to_owned()),
                reauth_required: false,
                last_error: None,
                updated_at_ms: current_time_ms(),
            },
        )
        .await
        .unwrap();
    let gap_client = GoogleAiPlanClient::new(Arc::clone(&gap_store), fleet.clone());
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));
    let gemini_client = Arc::new(CragGeminiClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::clone(&api_direct),
    ));
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth_store),
            fleet.clone(),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
        )
        .with_gemini_client(gemini_client)
        .with_google_ai_plan_client(Arc::clone(&gap_client)),
    );
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store,
        fleet_store: fleet,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let app = build_gateway_router(
        GatewayHttpState::new(handover, DataplaneMode::Anthropic, "127.0.0.1:1", Some(dp))
            .with_dataplane_platforms(DataplanePlatforms::all())
            .with_runtime_meta(GatewayRuntimeMeta {
                project_root: Some(dir.clone()),
                data_dir: Some(data_dir),
                base_url: Some("https://gw.example.test".to_owned()),
                rewrite_enabled: false,
            }),
    );

    let send_req = || {
        Request::builder()
            .method(Method::POST)
            .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
            .header("authorization", "Bearer sk-gap-deadline")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "model": "gemini-4-hydrogen",
                    "stream": false,
                    "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "hello" }] }]
                })
                .to_string(),
            ))
            .unwrap()
    };

    // Subcase A: Slow auth lookup (> total_retry_deadline_ms) must return 504 with zero upstream dispatches.
    auth_concrete.auth_delay_ms.store(400, Ordering::SeqCst);
    auth_concrete.conc_delay_ms.store(0, Ordering::SeqCst);
    let t_auth = std::time::Instant::now();
    let resp_auth = app.clone().oneshot(send_req()).await.unwrap();
    assert_eq!(resp_auth.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        t_auth.elapsed() < std::time::Duration::from_millis(300),
        "slow auth exceeded pre-commit deadline: {:?}",
        t_auth.elapsed()
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);

    // Subcase B: Slow concurrency permit acquisition (> total_retry_deadline_ms) must return 504 with zero upstream dispatches.
    auth_concrete.auth_delay_ms.store(0, Ordering::SeqCst);
    auth_concrete.conc_delay_ms.store(400, Ordering::SeqCst);
    let t_conc = std::time::Instant::now();
    let resp_conc = app.clone().oneshot(send_req()).await.unwrap();
    assert_eq!(resp_conc.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        t_conc.elapsed() < std::time::Duration::from_millis(300),
        "slow conc exceeded pre-commit deadline: {:?}",
        t_conc.elapsed()
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);

    // Subcase C: Normal fast control dispatches once cleanly.
    auth_concrete.auth_delay_ms.store(0, Ordering::SeqCst);
    auth_concrete.conc_delay_ms.store(0, Ordering::SeqCst);
    let resp_ok = app.oneshot(send_req()).await.unwrap();
    assert_eq!(resp_ok.status(), StatusCode::OK);
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 1);
    assert_eq!(engine.health().active_leases, 0);

    mock_srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn strict_pool_google_ai_plan_exhausted_returns_actionable_hint_with_boundaries() {
    use gateway_upstream::StandaloneGoogleAiPlanEnv;
    use scheduler_proto::{
        NodeTelemetryUpdate, PoolBindingMode, ProviderScope, TelemetryBatchRequest, TelemetrySource,
    };

    let dir = std::env::temp_dir().join(format!(
        "vm2api-gap-strict-pool-hint-{}",
        uuid::Uuid::new_v4()
    ));
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let (mock_base, google_hits) = spawn_mock_google_server(
        Arc::new(AtomicBool::new(false)),
        Arc::new(Mutex::new(String::new())),
    )
    .await;

    let fleet = FileBackedTestFleet::new(
        data_dir.join("routing.json"),
        json!({
            "gemini": {
                "enabled": true,
                "protocols": {
                    "google.gemini": { "mode": "native", "enabled": true },
                    "anthropic.messages": { "mode": "convert", "enabled": true },
                    "openai.chat": { "mode": "convert", "enabled": true },
                    "openai.responses": { "mode": "convert", "enabled": true }
                },
                "official_forward": {
                    "enabled": true,
                    "default_transport": "craggemini",
                    "base_url": format!("{mock_base}/v1beta"),
                    "oauth_client_id": "e2e-cid",
                    "oauth_client_secret": "e2e-csec",
                    "user_agent": "pi/0.68.0"
                }
            }
        }),
    );

    let mut keys = HashMap::new();
    // Strict-pool key bound to custom Gemini pool `pool-gem-no-gap` whose CRAGGemini member lacks Google AI Plan OAuth
    keys.insert(
        "sk-strict-no-gap".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_strict_no_gap"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool-gem-no-gap")],
            tier_policy: Some(json!({
                "group_type": "all",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool-gem-no-gap"
            })),
            ..Default::default()
        },
    );
    // Strict-pool key bound to custom Gemini pool `pool-gem-ready-gap` whose member DOES have ready Google AI Plan OAuth
    keys.insert(
        "sk-strict-ready-gap".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_strict_ready_gap"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool-gem-ready-gap")],
            tier_policy: Some(json!({
                "group_type": "all",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool-gem-ready-gap"
            })),
            ..Default::default()
        },
    );
    // Strict-pool key bound to custom Gemini pool `pool-gem-cooldown` (exhausted non-google-ai-plan route boundary)
    keys.insert(
        "sk-strict-non-gap-exhausted".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_strict_non_gap_exhausted"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool-gem-cooldown")],
            tier_policy: Some(json!({
                "group_type": "all",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool-gem-cooldown"
            })),
            ..Default::default()
        },
    );
    // Legacy-scope key pinned to CRAGGemini member without Google AI Plan OAuth (non-strict_pool boundary)
    keys.insert(
        "sk-legacy-pinned-no-gap".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_legacy_pinned_no_gap"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "group_type": "gemini",
                "pool_binding_mode": "legacy_scope",
                "allowed_gemini_envs": ["env-crag-unbound"]
            })),
            ..Default::default()
        },
    );
    // Legacy-scope unbound key (can schedule standalone Google AI Plan account via built-in virtual pool)
    keys.insert(
        "sk-legacy-unbound".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_legacy_unbound"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "group_type": "gemini",
                "pool_binding_mode": "legacy_scope"
            })),
            ..Default::default()
        },
    );

    let auth_store = Arc::new(TestAuthStore {
        keys,
        billing: Mutex::new(Vec::new()),
    });
    let log_sink = Arc::new(TestLogSink::default());

    let mk_node = |id: &str, enabled: bool| BackendNodeConfig {
        node_key: CompactString::from(format!("gemini_env:{id}")),
        node_type: NodeType::GeminiEnv,
        node_id: CompactString::from(id),
        provider: Provider::Google,
        protocol: Some(CompactString::const_new("gemini")),
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 5,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 4,
            ..Default::default()
        },
        enabled,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: vec![],
        active_hours_window: None,
        account_session_key: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
    };
    let mk_member = |id: &str, order: i32| PoolMemberConfig {
        node_key: CompactString::from(format!("gemini_env:{id}")),
        node_type: NodeType::GeminiEnv,
        node_id: CompactString::from(id),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: Some(5),
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: order,
    };

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-4162"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                mk_node("env-crag-unbound", true),
                mk_node("env-crag-ready-gap", true),
                mk_node("env-crag-cooldown", true),
            ],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    provider_scope: ProviderScope::Google,
                    members: vec![
                        mk_member("env-crag-unbound", 1),
                        mk_member("env-crag-ready-gap", 2),
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_all__"),
                    provider_scope: ProviderScope::Mixed,
                    members: vec![
                        mk_member("env-crag-unbound", 1),
                        mk_member("env-crag-ready-gap", 2),
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool-gem-no-gap"),
                    provider_scope: ProviderScope::Google,
                    members: vec![mk_member("env-crag-unbound", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool-gem-ready-gap"),
                    provider_scope: ProviderScope::Google,
                    members: vec![mk_member("env-crag-ready-gap", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool-gem-cooldown"),
                    provider_scope: ProviderScope::Google,
                    members: vec![mk_member("env-crag-cooldown", 1)],
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        ..Default::default()
    });

    let gap_store = GoogleAiPlanStore::new(data_dir.clone(), None).unwrap();
    gap_store.set_token_url_override(Some(format!("{mock_base}/token")));
    let make_cred = |tok: &str| StoredGoogleAiPlanCredential {
        access_token: tok.to_owned(),
        refresh_token: format!("rt-{tok}"),
        expires_at_ms: current_time_ms() + 3_600_000,
        dpop_key: generate_dpop_key().unwrap(),
        dpop_nonce: None,
        granted_scopes: vec!["openid".to_owned()],
        email: Some(format!("{tok}@ultra.dev")),
        sub: Some(format!("sub-{tok}")),
        reauth_required: false,
        last_error: None,
        updated_at_ms: current_time_ms(),
    };
    // Bind Google AI Plan OAuth on `env-crag-ready-gap`, then mark it temporarily unschedulable (cooldown)
    // so `pool-gem-ready-gap` exhausts despite having a ready Google AI Plan member.
    gap_store
        .save_credential("env-crag-ready-gap", make_cred("tok-ready-gap"))
        .await
        .unwrap();
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![
                NodeTelemetryUpdate {
                    node_key: CompactString::const_new("gemini_env:env-crag-ready-gap"),
                    schedulable: Some(false),
                    unschedulable_reason: Some(Some(CompactString::const_new("cooldown"))),
                    ..NodeTelemetryUpdate::default()
                },
                NodeTelemetryUpdate {
                    node_key: CompactString::const_new("gemini_env:env-crag-cooldown"),
                    schedulable: Some(false),
                    unschedulable_reason: Some(Some(CompactString::const_new("cooldown"))),
                    ..NodeTelemetryUpdate::default()
                },
            ],
        },
    );

    let gap_client = GoogleAiPlanClient::new(Arc::clone(&gap_store), fleet.clone());
    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));
    let gemini_client = Arc::new(CragGeminiClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::clone(&api_direct),
    ));
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            auth_store.clone(),
            fleet.clone(),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
        )
        .with_gemini_client(gemini_client)
        .with_google_ai_plan_client(Arc::clone(&gap_client)),
    );
    let dataplane = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store,
        fleet_store: fleet,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let app = build_gateway_router(
        GatewayHttpState::new(
            handover,
            DataplaneMode::Anthropic,
            "127.0.0.1:1",
            Some(dataplane),
        )
        .with_dataplane_platforms(DataplanePlatforms::all())
        .with_runtime_meta(GatewayRuntimeMeta {
            project_root: Some(dir.clone()),
            data_dir: Some(data_dir),
            base_url: Some("https://gw.example.test".to_owned()),
            rewrite_enabled: false,
        }),
    );

    let _ = PoolBindingMode::StrictPool;

    // Boundary 1: BEFORE any standalone Google AI Plan account exists, `strict_pool` on `pool-gem-no-gap`
    // MUST keep the default `503 pool_exhausted` message without falsely claiming standalone accounts exist.
    let no_standalone_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-strict-no-gap")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "max_tokens": 32,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_standalone_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let no_standalone_json = json_body(no_standalone_resp).await;
    assert_eq!(no_standalone_json["error"]["code"], "pool_exhausted");
    assert_eq!(
        no_standalone_json["error"]["message"],
        "no eligible available node in pool"
    );

    // Now add a ready standalone Google AI Plan account and sync it to built-in virtual pools.
    gap_store
        .upsert_standalone_env(StandaloneGoogleAiPlanEnv {
            id: "gap-solo-1".to_owned(),
            name: "Ultra Solo 01".to_owned(),
            proxy_id: None,
            proxy_url: None,
            schedulable: true,
            schedule_level: 5,
            weight: 10,
            pool_ids: vec![],
            created_at_ms: 0,
            updated_at_ms: 0,
        })
        .await
        .unwrap();
    gap_store
        .save_credential("gap-solo-1", make_cred("tok-solo-1"))
        .await
        .unwrap();
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    // Positive 1: Anthropic Messages on `/v1/google-ai-plan/v1/messages` with `strict_pool` key ->
    // STILL 503 + `pool_exhausted`, with clear actionable hint!
    let msg_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-strict-no-gap")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "max_tokens": 32,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(msg_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let msg_json = json_body(msg_resp).await;
    assert_eq!(msg_json["error"]["code"], "pool_exhausted");
    let msg_text = msg_json["error"]["message"].as_str().unwrap_or("");
    assert!(
        msg_text.starts_with("no eligible available node in pool"),
        "expected backward-compatible prefix, got: {msg_text}"
    );
    assert!(
        msg_text.contains("pool-gem-no-gap")
            && msg_text.contains("__virtual_gemini__")
            && msg_text.contains("strict_pool")
            && msg_text.contains("legacy_scope")
            && msg_text.contains("CRAGGemini"),
        "expected actionable standalone Google AI Plan hint, got: {msg_text}"
    );

    // Positive 2: OpenAI Chat on `/v1/google-ai-plan/v1/chat/completions` with `strict_pool` key ->
    // STILL 503 + `pool_exhausted`, with actionable hint!
    let chat_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/chat/completions")
                .header("authorization", "Bearer sk-strict-no-gap")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let chat_json = json_body(chat_resp).await;
    assert_eq!(chat_json["error"]["code"], "pool_exhausted");
    let chat_text = chat_json["error"]["message"].as_str().unwrap_or("");
    assert!(
        chat_text.contains("pool-gem-no-gap")
            && chat_text.contains("__virtual_gemini__")
            && chat_text.contains("legacy_scope"),
        "expected actionable hint on OpenAI Chat, got: {chat_text}"
    );

    // Positive 2b: OpenAI Responses on `/v1/google-ai-plan/v1/responses` & Gemini v1beta on
    // `/v1/google-ai-plan/v1beta/models/gemini-4-neon:generateContent` -> STILL 503 with actionable hint!
    let resp_api_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/responses")
                .header("authorization", "Bearer sk-strict-no-gap")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": false,
                        "input": "hi"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_api_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let resp_api_json = json_body(resp_api_resp).await;
    assert_eq!(resp_api_json["error"]["code"], "pool_exhausted");
    let resp_api_text = resp_api_json["error"]["message"].as_str().unwrap_or("");
    assert!(
        resp_api_text.contains("pool-gem-no-gap")
            && resp_api_text.contains("__virtual_gemini__")
            && resp_api_text.contains("legacy_scope"),
        "expected actionable hint on OpenAI Responses, got: {resp_api_text}"
    );

    let gemini_v1b_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/models/gemini-4-neon:generateContent")
                .header("x-goog-api-key", "sk-strict-no-gap")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gemini_v1b_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let gemini_v1b_json = json_body(gemini_v1b_resp).await;
    assert_eq!(gemini_v1b_json["error"]["code"], 503);
    assert_eq!(gemini_v1b_json["error"]["status"], "UNAVAILABLE");
    let gemini_v1b_text = gemini_v1b_json["error"]["message"].as_str().unwrap_or("");
    assert!(
        gemini_v1b_text.contains("pool-gem-no-gap")
            && gemini_v1b_text.contains("__virtual_gemini__")
            && gemini_v1b_text.contains("legacy_scope"),
        "expected actionable hint on Gemini v1beta, got: {gemini_v1b_text}"
    );

    // Positive 3: Native Interactions on `/v1/google-ai-plan/v1beta/interactions:createPerUserQuota` ->
    // preserves 503 Gemini `UNAVAILABLE` (`schedule_unavailable` branch) AND includes actionable hint + summary!
    let inter_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-strict-no-gap")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "hi" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inter_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let inter_json = json_body(inter_resp).await;
    assert_eq!(inter_json["error"]["code"], 503);
    assert_eq!(inter_json["error"]["status"], "UNAVAILABLE");
    let inter_text = inter_json["error"]["message"].as_str().unwrap_or("");
    assert!(
        inter_text.contains("pool-gem-no-gap")
            && inter_text.contains("__virtual_gemini__")
            && inter_text.contains("legacy_scope")
            && inter_text.contains("resolved_pool=pool-gem-no-gap"),
        "expected actionable hint + summary on native interactions, got: {inter_text}"
    );

    // Boundary 2: Non-`google-ai-plan` route (`/v1/chat/completions`) with `strict_pool` exhausted pool ->
    // MUST preserve exact default message `"no eligible available node in pool"`.
    let non_gap_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer sk-strict-non-gap-exhausted")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let non_gap_status = non_gap_resp.status();
    let non_gap_json = json_body(non_gap_resp).await;
    assert_eq!(
        non_gap_status,
        StatusCode::SERVICE_UNAVAILABLE,
        "unexpected non_gap_resp: {non_gap_json}"
    );
    assert_eq!(non_gap_json["error"]["code"], "pool_exhausted");
    assert_eq!(
        non_gap_json["error"]["message"],
        "no eligible available node in pool"
    );

    // Boundary 3: Non-`strict_pool` (`legacy_scope`) key on `/v1/google-ai-plan/v1/messages` ->
    // MUST preserve exact default message `"no eligible available node in pool"`.
    let legacy_pin_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-legacy-pinned-no-gap")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "max_tokens": 32,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(legacy_pin_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let legacy_pin_json = json_body(legacy_pin_resp).await;
    assert_eq!(legacy_pin_json["error"]["code"], "pool_exhausted");
    assert_eq!(
        legacy_pin_json["error"]["message"],
        "no eligible available node in pool"
    );

    // Boundary 4: `strict_pool` key whose custom pool DOES have a ready Google AI Plan member
    // (temporarily in cooldown) -> MUST preserve exact default message `"no eligible available node in pool"`.
    let ready_pool_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-strict-ready-gap")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "max_tokens": 32,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ready_pool_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let ready_pool_json = json_body(ready_pool_resp).await;
    assert_eq!(ready_pool_json["error"]["code"], "pool_exhausted");
    assert_eq!(
        ready_pool_json["error"]["message"],
        "no eligible available node in pool"
    );

    // Sanity check (#4162): `legacy_scope` unbound key succeeds 200 on the standalone account.
    let legacy_ok_resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-legacy-unbound")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "max_tokens": 32,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let legacy_ok_status = legacy_ok_resp.status();
    let legacy_ok_json = json_body(legacy_ok_resp).await;
    assert_eq!(
        legacy_ok_status,
        StatusCode::OK,
        "unexpected legacy_ok_resp: {legacy_ok_json}"
    );
    assert!(
        !google_hits.lock().unwrap().is_empty(),
        "legacy_scope key should dispatch to standalone Google AI Plan account"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn audio_transcriptions_route_through_gemini_with_auth_scope_billing_and_guards_e2e() {
    let dir = temp_test_dir("audio-tx");
    let data_dir = dir.join("data");
    let fleet = FileBackedTestFleet::new(
        data_dir.join("routing.json"),
        json!({ "gemini": { "enabled": true } }),
    );
    let auth_store = TestAuthStore::new();
    let log_sink = Arc::new(TestLogSink::default());
    let engine = bootstrap_gemini_engine(&["env-audio"]);

    // CRAGGemini mock: records each envelope; `reply` picks the model output.
    let sock = dir.join("craggemini-audio.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let reply = Arc::new(Mutex::new(String::new()));
    let (cap_srv, reply_srv) = (Arc::clone(&captured), Arc::clone(&reply));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (cap, reply) = (Arc::clone(&cap_srv), Arc::clone(&reply_srv));
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let (cap, reply) = (Arc::clone(&cap), Arc::clone(&reply));
                    async move {
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        cap.lock()
                            .unwrap()
                            .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                        let parts = reply.lock().unwrap().clone();
                        let sse = format!(
                            "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":{parts}}},\"finishReason\":\"STOP\"}}],\"usageMetadata\":{{\"promptTokenCount\":40,\"candidatesTokenCount\":6,\"totalTokenCount\":46}}}}\n\n"
                        );
                        Ok::<_, Infallible>(
                            axum::http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));
    let gemini_client = Arc::new(
        CragGeminiClient::new(dir.clone(), fleet.clone(), Arc::clone(&api_direct))
            .with_craggemini_socket(sock),
    );
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            auth_store.clone(),
            fleet.clone(),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
        )
        .with_gemini_client(gemini_client),
    );
    let dataplane = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth_store.clone(),
        fleet_store: fleet.clone(),
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink: log_sink.clone(),
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let make_app = |platforms: DataplanePlatforms| {
        build_gateway_router(
            GatewayHttpState::new(
                Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
                DataplaneMode::Anthropic,
                "127.0.0.1:1",
                Some(dataplane.clone()),
            )
            .with_dataplane_platforms(platforms),
        )
    };
    let app = make_app(DataplanePlatforms::all());

    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36u32 + 32_000).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00");
    wav.extend_from_slice(&16_000u32.to_le_bytes());
    wav.extend_from_slice(&32_000u32.to_le_bytes());
    wav.extend_from_slice(b"\x02\x00\x10\x00data");
    wav.extend_from_slice(&32_000u32.to_le_bytes());
    wav.resize(44 + 32_000, 0);

    let boundary = "----kinTx42";
    let multipart = |fields: &[(&str, &str)], filename: &str, data: &[u8]| {
        let mut raw = Vec::new();
        for (k, v) in fields {
            raw.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                )
                .as_bytes(),
            );
        }
        raw.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n")
                .as_bytes(),
        );
        raw.extend_from_slice(data);
        raw.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        raw
    };
    let post = |app: axum::Router, key: Option<&str>, path: &str, body: Vec<u8>| {
        let mut b = Request::builder().method(Method::POST).uri(path).header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        );
        if let Some(k) = key {
            b = b.header("authorization", format!("Bearer {k}"));
        }
        let req = b.body(Body::from(body)).unwrap();
        async move {
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            (status, ct, String::from_utf8_lossy(&bytes).into_owned())
        }
    };
    let json_of = |s: &str| serde_json::from_str::<Value>(s).unwrap();
    let wav_fields = [("model", "whisper-1"), ("language", "en")];

    // 1. No API key -> OpenAI-shaped 401 before the upload is inspected (a bogus file would
    //    otherwise be a 400); nothing reaches upstream.
    let (st, _, body) = post(
        app.clone(),
        None,
        "/v1/audio/transcriptions",
        multipart(&wav_fields, "a.wav", b"not audio"),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "{body}");
    assert!(json_of(&body)["error"]["type"].is_string());
    assert!(captured.lock().unwrap().is_empty());

    // 2. whisper-1 -> Gemini Flash with the audio as inlineData; thought parts are dropped.
    *reply.lock().unwrap() =
        r#"[{"thought":true,"text":"Listening"},{"text":"Hello from the meeting."}]"#.to_owned();
    let (st, ct, body) = post(
        app.clone(),
        Some("sk-user-all"),
        "/v1/audio/transcriptions",
        multipart(&wav_fields, "a.wav", &wav),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(ct.starts_with("application/json"));
    let v = json_of(&body);
    assert_eq!(v["text"], "Hello from the meeting.");
    assert_eq!(v["usage"]["input_tokens"], 40);
    {
        let caps = captured.lock().unwrap();
        assert_eq!(caps.len(), 1);
        let env = caps[0].to_string();
        assert!(env.contains("gemini-3.8-flash"), "{env}");
        assert!(env.contains("audio/wav"), "{env}");
        assert!(env.contains(&gateway_bin::encode_base64_std(&wav[..300])[..200]));
    }
    {
        let usage = log_sink.usage.lock().unwrap();
        let row = usage.last().expect("transcription must write a usage row");
        assert_eq!(row.path.as_deref(), Some("/v1/audio/transcriptions"));
        assert_eq!(row.api_key_id.as_deref(), Some("ak_user_all"));
        assert_eq!(row.status, Some(200));
    }

    // 3. Alias path + srt: one cue spanning the exact WAV length (1 s).
    let (st, ct, body) = post(
        app.clone(),
        Some("sk-user-all"),
        "/audio/transcriptions",
        multipart(
            &[("model", "gpt-4o-transcribe"), ("response_format", "srt")],
            "a.wav",
            &wav,
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(ct.starts_with("text/plain"));
    assert_eq!(
        body,
        "1\n00:00:00,000 --> 00:00:01,000\nHello from the meeting.\n\n"
    );

    // 4. A renamed non-audio payload is refused before dispatch.
    let before = captured.lock().unwrap().len();
    let (st, _, body) = post(
        app.clone(),
        Some("sk-user-all"),
        "/v1/audio/transcriptions",
        multipart(&wav_fields, "secret.mp3", br#"{"api_key":"sk-secret"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(json_of(&body)["error"]["code"], "invalid_audio_file");
    assert_eq!(captured.lock().unwrap().len(), before);

    // 5. Key scope: a key limited to another model cannot reach the transcription model.
    let (st, _, body) = post(
        app.clone(),
        Some("sk-user-hydrogen-only"),
        "/v1/audio/transcriptions",
        multipart(&wav_fields, "a.wav", &wav),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(json_of(&body)["error"]["code"], "model_not_allowed");
    assert_eq!(captured.lock().unwrap().len(), before);

    // 6. A short "please provide the audio" reply is a refusal, not a transcript.
    *reply.lock().unwrap() =
        r#"[{"text":"Please provide the audio file you would like me to transcribe."}]"#.to_owned();
    let (st, _, body) = post(
        app.clone(),
        Some("sk-user-all"),
        "/v1/audio/transcriptions",
        multipart(&wav_fields, "a.wav", &wav),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(json_of(&body)["error"]["code"], "transcription_refused");

    // 7. Gemini and API platforms both off -> explicit 503, never a Node fallback.
    let (st, _, body) = post(
        make_app(DataplanePlatforms {
            anthropic: true,
            codex: true,
            gemini: false,
            api: false,
        }),
        Some("sk-user-all"),
        "/v1/audio/transcriptions",
        multipart(&wav_fields, "a.wav", &wav),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        json_of(&body)["error"]["code"],
        "transcription_backend_disabled"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// #4162 (option 2): standalone Google AI Plan accounts join CUSTOM Gemini group pools via
/// the explicit `pool_ids` field, not automatically. A `strict_pool` key whose default pool
/// is a custom Gemini group can then schedule onto them; accounts without explicit
/// memberships stay in the virtual pools only (actionable-hint 503 boundary unchanged).
#[tokio::test]
async fn standalone_accounts_join_custom_gemini_pools() {
    use gateway_upstream::StandaloneGoogleAiPlanEnv;
    let engine = bootstrap_gemini_engine(&["env-a"]);
    // Add two custom Gemini group pools, each with one CRAGGemini member. Only `team-gemini`
    // is opted into below; `other-gemini` must NOT receive the standalone account.
    {
        let mut snap = engine.config_snapshot().raw.clone();
        snap.config_version += 1;
        for (pool_id, order) in [("team-gemini", 1), ("other-gemini", 2)] {
            snap.pools.push(PoolConfig {
                id: CompactString::const_new(pool_id),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("gemini_env:env-a"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("env-a"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: order,
                }],
                ..Default::default()
            });
        }
        let resp = engine.sync_config(scheduler_proto::ConfigSyncRequest {
            config_version: snap.config_version,
            config_snapshot: snap,
        });
        assert!(resp.ok && resp.applied, "custom pools must be synced");
    }

    let dir = temp_test_dir("custom-pool-join");
    let gap_store = GoogleAiPlanStore::new(dir.clone(), None).unwrap();
    gap_store
        .upsert_standalone_env(StandaloneGoogleAiPlanEnv {
            id: "gap-standalone-1".to_owned(),
            name: "standalone-1".to_owned(),
            proxy_id: None,
            proxy_url: None,
            schedulable: true,
            schedule_level: 5,
            weight: 10,
            // Explicit membership; the bogus id exercises the skip-unknown-pool guard.
            pool_ids: vec!["team-gemini".to_owned(), "no-such-pool".to_owned()],
            created_at_ms: current_time_ms(),
            updated_at_ms: current_time_ms(),
        })
        .await
        .unwrap();
    let cred = StoredGoogleAiPlanCredential {
        access_token: "tok-standalone".to_owned(),
        refresh_token: "rt-standalone".to_owned(),
        expires_at_ms: current_time_ms() + 3_600_000,
        dpop_key: generate_dpop_key().unwrap(),
        dpop_nonce: None,
        granted_scopes: vec!["openid".to_owned()],
        email: Some("standalone@ultra.dev".to_owned()),
        sub: Some("sub-standalone".to_owned()),
        reauth_required: false,
        last_error: None,
        updated_at_ms: current_time_ms(),
    };
    gap_store
        .save_credential("gap-standalone-1", cred)
        .await
        .unwrap();

    gap_store.sync_standalone_envs_to_scheduler(&engine);

    let snap = engine.config_snapshot();
    let custom = snap
        .raw
        .pools
        .iter()
        .find(|p| p.id.as_str() == "team-gemini")
        .expect("custom pool present");
    assert!(
        custom
            .members
            .iter()
            .any(|m| m.node_key.as_str() == "gemini_env:gap-standalone-1"),
        "standalone account must join the opted-in custom Gemini group pool: {:?}",
        custom.members
    );
    // Pools that were NOT opted into must not receive the account (no auto-join), and the
    // bogus pool id must have been skipped silently.
    let other = snap
        .raw
        .pools
        .iter()
        .find(|p| p.id.as_str() == "other-gemini")
        .expect("other custom pool present");
    assert!(
        !other
            .members
            .iter()
            .any(|m| m.node_key.as_str() == "gemini_env:gap-standalone-1"),
        "standalone account must NOT auto-join pools without explicit pool_ids membership"
    );
    assert!(
        !snap
            .raw
            .pools
            .iter()
            .any(|p| p.id.as_str() == "no-such-pool"),
        "unknown pool ids must be skipped, never invented"
    );
    // The built-in virtual pools keep it as well.
    let virtual_gemini = snap
        .raw
        .pools
        .iter()
        .find(|p| p.id.as_str() == "__virtual_gemini__")
        .unwrap();
    assert!(
        virtual_gemini
            .members
            .iter()
            .any(|m| m.node_key.as_str() == "gemini_env:gap-standalone-1"),
        "standalone account must stay in __virtual_gemini__"
    );
}
