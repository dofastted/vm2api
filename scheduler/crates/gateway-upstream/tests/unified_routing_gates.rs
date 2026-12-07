use async_trait::async_trait;
use bytes::Bytes;
use compact_str::CompactString;
use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
use gateway_store::{
    ApiEndpointRecord, ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit, DrainStats,
    FleetSnapshotStore, InflightMeta, LogSink, RequestAttemptRow, RequestDebugRow, RoutingSnapshot,
    StoreError, UsageLogRow, VmRuntimeRecord,
};
use gateway_upstream::{
    ApiDirectClient, CragUdsClient, EnabledTargetPlatforms, FailoverRunner, InboundEndpointKind,
    UnifiedExecutionOutcome, UnifiedRequestContext,
};
use http::{HeaderMap, HeaderValue, StatusCode};
use parking_lot::RwLock;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig, NodeType,
    PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

struct NoopAuthStore;

#[async_trait]
impl AuthStore for NoopAuthStore {
    async fn authenticate_api_key(
        &self,
        _raw_key: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        Ok(None)
    }

    async fn acquire_concurrency(
        &self,
        api_key_id: &str,
        _max_concurrency: u32,
    ) -> Result<ConcurrencyPermit, StoreError> {
        Ok(ConcurrencyPermit::new(api_key_id, "slot-1", None))
    }

    async fn record_billing_delta(&self, _delta: BillingDelta) -> Result<(), StoreError> {
        Ok(())
    }
}

struct LiveRoutingFleetStore {
    routing: RwLock<Value>,
}

impl LiveRoutingFleetStore {
    fn new(initial: Value) -> Self {
        Self {
            routing: RwLock::new(initial),
        }
    }

    fn set_routing(&self, next: Value) {
        *self.routing.write() = next;
    }
}

impl FleetSnapshotStore for LiveRoutingFleetStore {
    fn routing(&self) -> Arc<RoutingSnapshot> {
        Arc::new(RoutingSnapshot {
            version: 1,
            loaded_at_ms: 0,
            raw: self.routing.read().clone(),
        })
    }

    fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
        None
    }

    fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
        Vec::new()
    }

    fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
        None
    }

    fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
        Vec::new()
    }

    fn read_token_cached(&self, _path: &std::path::Path) -> Result<Arc<str>, StoreError> {
        Err(StoreError::NotFound("unused".into()))
    }
}

struct NoopLogSink;

#[async_trait]
impl LogSink for NoopLogSink {
    fn enqueue_usage(&self, _row: UsageLogRow) {}
    fn enqueue_attempt(&self, _row: RequestAttemptRow) {}
    fn enqueue_debug(&self, _row: RequestDebugRow) {}
    fn mark_inflight(&self, _request_id: &str, _meta: &InflightMeta) {}
    fn clear_inflight(&self, _request_id: &str) {}
    async fn drain(&self, _timeout: std::time::Duration) -> Result<DrainStats, StoreError> {
        Ok(DrainStats::default())
    }
}

#[derive(Default)]
struct RecordingLogSink {
    usage: std::sync::Mutex<Vec<UsageLogRow>>,
}

#[async_trait]
impl LogSink for RecordingLogSink {
    fn enqueue_usage(&self, row: UsageLogRow) {
        self.usage.lock().unwrap().push(row);
    }
    fn enqueue_attempt(&self, _row: RequestAttemptRow) {}
    fn enqueue_debug(&self, _row: RequestDebugRow) {}
    fn mark_inflight(&self, _request_id: &str, _meta: &InflightMeta) {}
    fn clear_inflight(&self, _request_id: &str) {}
    async fn drain(&self, _timeout: std::time::Duration) -> Result<DrainStats, StoreError> {
        Ok(DrainStats::default())
    }
}

struct AllowAllLicense;

impl CragLicenseVerifier for AllowAllLicense {
    fn check_slot(
        &self,
        _project_root: &std::path::Path,
        _vm: &VmRuntimeRecord,
        _now_sec: i64,
    ) -> CragLicenseVerdict {
        CragLicenseVerdict::Allowed
    }
}

fn managed_all_key() -> ApiKeyAuthRecord {
    ApiKeyAuthRecord {
        id: CompactString::const_new("ak-routing-test"),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        rate_multiplier: 1.0,
        ..Default::default()
    }
}

fn build_runner(fleet: Arc<LiveRoutingFleetStore>) -> (Arc<SchedulerEngine>, FailoverRunner) {
    build_runner_with_log_sink(fleet, Arc::new(NoopLogSink))
}

fn build_runner_with_log_sink(
    fleet: Arc<LiveRoutingFleetStore>,
    log_sink: Arc<dyn LogSink>,
) -> (Arc<SchedulerEngine>, FailoverRunner) {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::CodexVm, NodeType::GeminiEnv]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-rg"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                BackendNodeConfig {
                    node_key: CompactString::const_new("codex_vm:cvm-1"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("cvm-1"),
                    provider: Provider::Openai,
                    protocol: None,
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 9,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 2,
                        ..Default::default()
                    },
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: None,
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:genv-1"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-1"),
                    provider: Provider::Google,
                    protocol: None,
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 9,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 2,
                        ..Default::default()
                    },
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: None,
                },
            ],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_codex__"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("codex_vm:cvm-1"),
                        node_type: NodeType::CodexVm,
                        node_id: CompactString::const_new("cvm-1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("gemini_env:genv-1"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
    });

    let fleet_trait: Arc<dyn FleetSnapshotStore> = fleet;
    let crag = Arc::new(CragUdsClient::new(
        PathBuf::from("/nonexistent"),
        Arc::clone(&fleet_trait),
        Arc::new(AllowAllLicense),
    ));
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(NoopAuthStore),
        fleet_trait,
        log_sink,
        Arc::new(NoopPreDispatchGate),
        crag,
        Arc::new(ApiDirectClient::default()),
    );
    (engine, runner)
}

#[tokio::test]
async fn execute_unified_enforces_live_codex_and_gemini_routing_gates_pre_dispatch() {
    let fleet = Arc::new(LiveRoutingFleetStore::new(json!({})));
    let (_engine, runner) = build_runner(Arc::clone(&fleet));

    // 1. Default `codex.clients.claude_code = "reject"` blocks Claude Code UA calling Codex on `/v1/responses`.
    let mut cc_headers = HeaderMap::new();
    cc_headers.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.337 (external, cli)"),
    );
    let outcome = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-cc-codex"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: cc_headers,
            raw_body: Bytes::from_static(br#"{"model":"gpt-5.4","input":"hello"}"#),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(resp) = outcome else {
        panic!("expected immediate 403 rejection");
    };
    assert_eq!(resp.status, StatusCode::FORBIDDEN);
    let body_json: Value = serde_json::from_slice(&resp.body).unwrap();
    assert_eq!(body_json["error"]["code"], "client_not_allowed");

    // 2. Live `codex.enabled = false` blocks `/v1/responses` with 400 `codex_disabled`.
    fleet.set_routing(json!({ "codex": { "enabled": false } }));
    let outcome = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-codex-off"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(br#"{"model":"gpt-5.4","input":"hello"}"#),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(resp) = outcome else {
        panic!("expected immediate 400 rejection");
    };
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    let body_json: Value = serde_json::from_slice(&resp.body).unwrap();
    assert_eq!(body_json["error"]["code"], "codex_disabled");

    // 3. Live `gemini.protocols["openai.chat"].enabled = false` blocks `/v1/chat/completions` -> Gemini with 403 `gemini_protocol_disabled`.
    fleet.set_routing(json!({
        "gemini": {
            "enabled": true,
            "protocols": {
                "openai.chat": { "mode": "convert", "enabled": false }
            }
        }
    }));
    let outcome = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-gem-proto-off"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"gemini-2.5-pro","messages":[{"role":"user","content":"hi"}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(resp) = outcome else {
        panic!("expected immediate 403 rejection");
    };
    assert_eq!(resp.status, StatusCode::FORBIDDEN);
    let body_json: Value = serde_json::from_slice(&resp.body).unwrap();
    assert_eq!(body_json["error"]["code"], "gemini_protocol_disabled");

    // 4. Live `gemini.enabled = false` on native `/v1beta/models/...:generateContent` renders Google RPC 403 `PERMISSION_DENIED`.
    fleet.set_routing(json!({ "gemini": { "enabled": false } }));
    let outcome = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-gem-off"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(resp) = outcome else {
        panic!("expected immediate 403 rejection");
    };
    assert_eq!(resp.status, StatusCode::FORBIDDEN);
    let body_json: Value = serde_json::from_slice(&resp.body).unwrap();
    assert_eq!(body_json["error"]["code"], 403);
    assert_eq!(body_json["error"]["status"], "PERMISSION_DENIED");
    assert!(
        body_json["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Gemini routing is disabled")
    );
}

#[tokio::test]
async fn health_probe_cache_default_short_circuits_probes_across_protocols() {
    let fleet = Arc::new(LiveRoutingFleetStore::new(json!({})));
    let (_engine, runner) = build_runner(Arc::clone(&fleet));

    // 1. Factory default (`cache_default.enabled == false`): "pong" is NOT intercepted.
    let err_default_off = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-off"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"pong"}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await;
    // Empty fleet -> fails scheduling instead of returning a synthetic cache response.
    assert!(
        !matches!(err_default_off, Ok(UnifiedExecutionOutcome::Immediate(ref r)) if r.status == StatusCode::OK),
        "factory default must not intercept pong probes"
    );

    // 2. Enable global `cache_default` with `realtime_probe: false`.
    fleet.set_routing(json!({
        "health_probe": {
            "realtime_probe": false,
            "cache_default": {
                "enabled": true,
                "text": "ok",
                "pong_text": "pong"
            }
        }
    }));

    // Anthropic Messages JSON (`"pong"` -> `"ok"`, non-`msg_health_*` id).
    let out_ant = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-ant"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"pong"}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(resp_ant) = out_ant else {
        panic!("expected immediate Anthropic probe cache");
    };
    assert_eq!(resp_ant.status, StatusCode::OK);
    let ant_val: Value = serde_json::from_slice(&resp_ant.body).unwrap();
    assert_eq!(ant_val["content"][0]["text"], "ok");
    assert!(!ant_val["id"].as_str().unwrap_or("").contains("msg_health_"));

    // Anthropic instructional SSE (`"Reply with exactly one word, pong."` -> `"pong"`).
    let out_ant_sse = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-ant-sse"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-haiku-4-5-20251001","max_tokens":32,"stream":true,"messages":[{"role":"user","content":"Reply with exactly one word, pong."}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(resp_sse) = out_ant_sse else {
        panic!("expected immediate Anthropic SSE probe cache");
    };
    let sse_str = String::from_utf8_lossy(&resp_sse.body);
    assert!(sse_str.contains("event: message_stop"));
    assert!(sse_str.contains("pong"));

    // OpenAI Chat & Responses HTTP + WS.
    let out_chat = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-chat"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"gpt-5.4","messages":[{"role":"user","content":"Reply with pong"}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(resp_chat) = out_chat else {
        panic!("expected immediate OpenAI Chat probe cache");
    };
    let chat_val: Value = serde_json::from_slice(&resp_chat.body).unwrap();
    assert_eq!(chat_val["choices"][0]["message"]["content"], "pong");

    let out_ws = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-ws"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesWs,
            method: "GET".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"type":"response.create","response":{"model":"gpt-5.4","input":"pong"}}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Stream(mut ws_stream) = out_ws else {
        panic!("expected stream WS frames for health probe");
    };
    let mut ws_buf = String::new();
    while let Some(chunk) = ws_stream.body_rx.recv().await {
        ws_buf.push_str(&String::from_utf8_lossy(&chunk));
    }
    assert!(ws_buf.contains("\"response.completed\""));
    assert!(ws_buf.contains("\"ok\""));

    // Gemini native `/v1beta/models/...:streamGenerateContent?alt=sse` without `model` in JSON body.
    let out_gem = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-gem"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
                    .to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-2.5-flash:streamGenerateContent".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                r#"{"contents":[{"role":"user","parts":[{"text":"请回复 pong"}]}]}"#.as_bytes(),
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(resp_gem) = out_gem else {
        panic!("expected immediate Gemini SSE probe cache");
    };
    let gem_str = String::from_utf8_lossy(&resp_gem.body);
    assert!(gem_str.contains("pong"));

    // `x-kin-health-real: 1` bypasses health cache.
    let mut bypass_headers = HeaderMap::new();
    bypass_headers.insert(
        http::header::HeaderName::from_static("x-kin-health-real"),
        HeaderValue::from_static("1"),
    );
    let bypass_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-bypass"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: bypass_headers,
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"pong"}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await;
    assert!(
        !matches!(bypass_out, Ok(UnifiedExecutionOutcome::Immediate(ref r)) if r.status == StatusCode::OK),
        "x-kin-health-real bypass header must skip health cache"
    );

    // Normal conversation mentioning ping-pong is never intercepted.
    let normal_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-normal"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"Write a ping-pong game in Rust"}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await;
    assert!(
        !matches!(normal_out, Ok(UnifiedExecutionOutcome::Immediate(ref r)) if r.status == StatusCode::OK),
        "normal user prompt must never hit health cache"
    );
}

#[tokio::test]
async fn health_probe_cache_short_circuit_is_logged_as_health_cache_and_respects_logging_off() {
    let fleet = Arc::new(LiveRoutingFleetStore::new(json!({
        "health_probe": {
            "realtime_probe": false,
            "cache_default": { "enabled": true, "text": "ok", "pong_text": "pong" }
        }
    })));
    let sink = Arc::new(RecordingLogSink::default());
    let (_engine, runner) = build_runner_with_log_sink(Arc::clone(&fleet), sink.clone());
    let probe = |request_id: &'static str| {
        UnifiedRequestContext {
        request_id: CompactString::const_new(request_id),
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"pong"}]}"#,
        ),
        api_key: managed_all_key(),
        client_ip: None,
        device_id: None,
        enabled_platforms: EnabledTargetPlatforms::all(),
    }
    };

    let out = runner.execute_unified(probe("req-hp-log-1")).await;
    assert!(
        matches!(out, Ok(UnifiedExecutionOutcome::Immediate(ref r)) if r.status == StatusCode::OK),
        "enabled cache_default must answer the pong probe locally"
    );
    {
        let rows = sink.usage.lock().unwrap();
        assert_eq!(
            rows.len(),
            1,
            "an answered probe writes exactly one usage row"
        );
        assert_eq!(rows[0].request_id, "req-hp-log-1");
        assert_eq!(rows[0].via.as_deref(), Some("health-cache"));
        assert_eq!(rows[0].final_state.as_deref(), Some("health-cache"));
        assert_eq!(rows[0].status, Some(200));
        assert_eq!(rows[0].attempt_count, Some(0));
    }

    // `logging.mode = off` still answers the probe but must not write a usage row.
    fleet.set_routing(json!({
        "logging": { "mode": "off" },
        "health_probe": {
            "realtime_probe": false,
            "cache_default": { "enabled": true, "text": "ok", "pong_text": "pong" }
        }
    }));
    let out = runner.execute_unified(probe("req-hp-log-2")).await;
    assert!(
        matches!(out, Ok(UnifiedExecutionOutcome::Immediate(ref r)) if r.status == StatusCode::OK),
        "logging off must not disable the short-circuit itself"
    );
    assert_eq!(
        sink.usage.lock().unwrap().len(),
        1,
        "logging.mode=off must not write a usage row for the short-circuit"
    );
}

mod failover_failure_report_tests {
    use super::*;
    use http::{Request, Response};
    use http_body_util::{BodyExt, StreamBody, combinators::BoxBody};
    use hyper::body::{Frame, Incoming};
    use hyper::server::conn::http1 as hyper_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use scheduler_proto::SchedulerEventKind;
    use std::collections::HashMap;
    use std::convert::Infallible;
    use std::net::SocketAddr;
    use std::path::Path;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    struct TestFleet {
        routing_raw: Value,
        endpoints: HashMap<String, Arc<ApiEndpointRecord>>,
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
    }

    impl Default for TestFleet {
        fn default() -> Self {
            Self {
                routing_raw: json!({}),
                endpoints: HashMap::new(),
                vms: HashMap::new(),
            }
        }
    }

    impl FleetSnapshotStore for TestFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot {
                raw: self.routing_raw.clone(),
                ..RoutingSnapshot::default()
            })
        }

        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.get(vm_id).cloned()
        }

        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.values().cloned().collect()
        }

        fn get_api_endpoint(&self, id: &str) -> Option<Arc<ApiEndpointRecord>> {
            self.endpoints.get(id).cloned()
        }

        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound(path.display().to_string()))
        }
    }

    struct MemoryLogSink;

    #[async_trait]
    impl LogSink for MemoryLogSink {
        fn enqueue_usage(&self, _row: UsageLogRow) {}
        fn record_live_recent(&self, _row: &UsageLogRow, _ts_ms: u64) {}
        fn enqueue_attempt(&self, _row: RequestAttemptRow) {}
        fn enqueue_debug(&self, _row: RequestDebugRow) {}
        fn mark_inflight(&self, _req_id: &str, _meta: &InflightMeta) {}
        fn clear_inflight(&self, _req_id: &str) {}
        async fn drain(&self, _timeout: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    async fn spawn_static_upstream(
        status: StatusCode,
        extra_headers: Vec<(&'static str, &'static str)>,
        body_bytes: &'static [u8],
    ) -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hdrs = extra_headers.clone();
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |_req: Request<Incoming>| {
                                let hdrs = hdrs.clone();
                                async move {
                                    let single = futures_util::stream::once(async move {
                                        Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                            body_bytes,
                                        )))
                                    });
                                    let boxed: BoxBody<Bytes, Infallible> =
                                        BodyExt::boxed(StreamBody::new(single));
                                    let mut builder = Response::builder().status(status);
                                    let has_ct = hdrs
                                        .iter()
                                        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"));
                                    if !has_ct {
                                        builder =
                                            builder.header("content-type", "application/json");
                                    }
                                    for (k, v) in hdrs {
                                        builder = builder.header(k, v);
                                    }
                                    Ok::<_, Infallible>(builder.body(boxed).unwrap())
                                }
                            }),
                        )
                        .await;
                });
            }
        });
        (addr, handle)
    }

    fn make_endpoint_node(id: &str, weight_tier: u16) -> BackendNodeConfig {
        BackendNodeConfig {
            node_key: CompactString::from(format!("api_endpoint:{id}")),
            node_type: NodeType::ApiEndpoint,
            node_id: CompactString::from(id),
            provider: Provider::Anthropic,
            protocol: None,
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier,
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
        }
    }

    fn make_member(id: &str, order: i32) -> PoolMemberConfig {
        PoolMemberConfig {
            node_key: CompactString::from(format!("api_endpoint:{id}")),
            node_type: NodeType::ApiEndpoint,
            node_id: CompactString::from(id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            member_order: order,
        }
    }

    fn make_gemini_env_node(id: &str, weight_tier: u16) -> BackendNodeConfig {
        BackendNodeConfig {
            node_key: CompactString::from(format!("gemini_env:{id}")),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::from(id),
            provider: Provider::Google,
            protocol: None,
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier,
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
        }
    }

    fn make_gemini_member(id: &str, order: i32) -> PoolMemberConfig {
        PoolMemberConfig {
            node_key: CompactString::from(format!("gemini_env:{id}")),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::from(id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            member_order: order,
        }
    }

    fn make_runner(
        engine: Arc<SchedulerEngine>,
        fleet: TestFleet,
    ) -> (FailoverRunner, Arc<MemoryLogSink>) {
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let log_sink = Arc::new(MemoryLogSink);
        let runner = FailoverRunner::new(
            engine,
            Arc::new(NoopAuthStore),
            Arc::clone(&fleet_arc),
            Arc::clone(&log_sink) as Arc<dyn LogSink>,
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/nonexistent-uds"),
                fleet_arc,
                Arc::new(AllowAllLicense),
            )),
            Arc::new(ApiDirectClient::default()),
        );
        (runner, log_sink)
    }

    fn sample_messages_body() -> Bytes {
        Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 32,
                "stream": false,
                "messages": [{ "role": "user", "content": "ping" }]
            }))
            .unwrap(),
        )
    }

    fn master_key() -> ApiKeyAuthRecord {
        ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn unified_503_runtime_queue_full_across_two_nodes_preserves_kernel_busy_without_cooldown_or_422_poison()
     {
        let (addr1, srv1) = spawn_static_upstream(
            StatusCode::SERVICE_UNAVAILABLE,
            vec![],
            br#"{"type":"error","error":{"type":"api_error","code":"runtime_queue_full","message":"CRAG runtime queue is full"}}"#,
        )
        .await;
        let (addr2, srv2) = spawn_static_upstream(
            StatusCode::SERVICE_UNAVAILABLE,
            vec![],
            br#"{"type":"error","error":{"type":"api_error","message":"runtime queue is full"}}"#,
        )
        .await;

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-kb"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![make_endpoint_node("ep1", 10), make_endpoint_node("ep2", 9)],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![make_member("ep1", 1), make_member("ep2", 2)],
                    ..Default::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
        });

        let mut fleet = TestFleet::default();
        for (id, addr) in [("ep1", addr1), ("ep2", addr2)] {
            fleet.endpoints.insert(
                id.to_owned(),
                Arc::new(ApiEndpointRecord {
                    id: CompactString::from(id),
                    node_key: CompactString::from(format!("api_endpoint:{id}")),
                    base_url: format!("http://{addr}"),
                    api_key: "sk-up".to_owned(),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..Default::default()
                }),
            );
        }
        let (runner, _) = make_runner(Arc::clone(&engine), fleet);
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_kb_2node"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: sample_messages_body(),
                api_key: master_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected Immediate error response");
        };
        assert_ne!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            engine.node_health_snapshot("api_endpoint:ep1"),
            (0, 0, false, 0)
        );
        assert_eq!(
            engine.node_health_snapshot("api_endpoint:ep2"),
            (0, 0, false, 0)
        );

        srv1.abort();
        srv2.abort();
    }

    #[tokio::test]
    async fn unified_failover_distinguishes_edge_and_admission_403_from_confirmed_tos_permanent_ban()
     {
        let (addr_edge, srv_edge) = spawn_static_upstream(
            StatusCode::FORBIDDEN,
            vec![("content-type", "text/html")],
            b"<html><title>Just a moment...</title>Cloudflare challenge-platform</html>",
        )
        .await;
        let (addr_adm, srv_adm) = spawn_static_upstream(
            StatusCode::FORBIDDEN,
            vec![],
            br#"{"error":{"code":"license_crag_host_over_quota","message":"forbidden: CRAG host admission busy"}}"#,
        )
        .await;
        let (addr_ban, srv_ban) = spawn_static_upstream(
            StatusCode::FORBIDDEN,
            vec![],
            br#"{"error":{"code":403,"status":"PERMISSION_DENIED","message":"Your account has been disabled for violating Terms of Service (TOS_VIOLATION)"}}"#,
        )
        .await;
        let (addr_ok, srv_ok) = spawn_static_upstream(
            StatusCode::OK,
            vec![],
            br#"{"id":"msg_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"recovered"}],"stop_reason":"end_turn","usage":{"input_tokens":8,"output_tokens":4}}"#,
        )
        .await;

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-403"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![
                    make_endpoint_node("ep_edge", 10),
                    make_endpoint_node("ep_adm", 9),
                    make_endpoint_node("ep_ban", 8),
                    make_endpoint_node("ep_ok", 7),
                ],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![
                        make_member("ep_edge", 1),
                        make_member("ep_adm", 2),
                        make_member("ep_ban", 3),
                        make_member("ep_ok", 4),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
        });

        let mut fleet = TestFleet {
            routing_raw: json!({ "failover": { "max_accounts_per_request": 3, "max_account_switches": 2 } }),
            ..Default::default()
        };
        for (id, addr) in [
            ("ep_edge", addr_edge),
            ("ep_adm", addr_adm),
            ("ep_ban", addr_ban),
            ("ep_ok", addr_ok),
        ] {
            fleet.endpoints.insert(
                id.to_owned(),
                Arc::new(ApiEndpointRecord {
                    id: CompactString::from(id),
                    node_key: CompactString::from(format!("api_endpoint:{id}")),
                    base_url: format!("http://{addr}"),
                    api_key: "sk-up".to_owned(),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..Default::default()
                }),
            );
        }
        let (runner, _) = make_runner(Arc::clone(&engine), fleet);

        // Wave 1 (capped at MAX_ACCOUNTS_PER_REQUEST_CAP = 3): hits ep_edge (Cloudflare 403 -> Transport,
        // cools ep_edge without permanent ban) -> switches to ep_adm (CRAG admission 403 -> KernelBusy,
        // zero cooldown/sink/ban) -> switches to ep_ban (403 TOS_VIOLATION -> terminal PermanentBan!).
        let _ = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_403_wave1"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: sample_messages_body(),
                api_key: master_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        assert_eq!(engine.health().active_leases, 0);
        assert!(
            !engine.node_health_snapshot("api_endpoint:ep_edge").2,
            "Cloudflare 403 must not permanently ban ep_edge"
        );
        assert_eq!(
            engine.node_health_snapshot("api_endpoint:ep_adm"),
            (0, 0, false, 0),
            "CRAG admission 403 must apply zero cooldown/sink/ban"
        );
        assert!(
            engine.node_health_snapshot("api_endpoint:ep_ban").2,
            "confirmed 403 TOS_VIOLATION must mark ep_ban permanent_unschedulable"
        );

        // Dedicated 2-node pool [ep_ban, ep_ok]: ep_ban fails over immediately to ep_ok (200 OK) and marks ep_ban permanently banned.
        let engine_ban = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine_ban.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-ban-2"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![
                    make_endpoint_node("ep_ban", 10),
                    make_endpoint_node("ep_ok", 9),
                ],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![make_member("ep_ban", 1), make_member("ep_ok", 2)],
                    ..Default::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
        });
        let mut fleet_ban = TestFleet::default();
        for (id, addr) in [("ep_ban", addr_ban), ("ep_ok", addr_ok)] {
            fleet_ban.endpoints.insert(
                id.to_owned(),
                Arc::new(ApiEndpointRecord {
                    id: CompactString::from(id),
                    node_key: CompactString::from(format!("api_endpoint:{id}")),
                    base_url: format!("http://{addr}"),
                    api_key: "sk-up".to_owned(),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..Default::default()
                }),
            );
        }
        let (runner_ban, _) = make_runner(Arc::clone(&engine_ban), fleet_ban);
        let out_ok = runner_ban
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_403_ban_to_ok"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: sample_messages_body(),
                api_key: master_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_ok) = out_ok else {
            panic!("expected Immediate 200 after failing over from banned node");
        };
        assert_eq!(resp_ok.status, StatusCode::OK);
        assert!(engine_ban.node_health_snapshot("api_endpoint:ep_ban").2);
        srv_edge.abort();
        srv_adm.abort();
        srv_ban.abort();
        srv_ok.abort();
    }

    #[tokio::test]
    async fn unified_terminal_http_non_2xx_exit_without_switch_releases_lease_with_cooldown_ban_and_timeout_outcome()
     {
        // `max_account_switches: 0` sets `effective_node_cap = 1`, forcing `resolve_unified_pre_commit_failure`
        // directly through the HTTP non-2xx terminal `ReturnImmediate` exit (zero `switch_to` calls!).
        // Removing `release_active_lease_with_failure` there drops the lease as `ReleaseOutcome::Aborted`,
        // leaving `cooldown_until_ms == 0`, `permanent_unschedulable == false`, and `LeaseReleased` instead of `LeaseExpired`.
        let (addr_429, srv_429) = spawn_static_upstream(
            StatusCode::TOO_MANY_REQUESTS,
            vec![
                ("retry-after", "45"),
                ("anthropic-ratelimit-unified-5h-status", "rejected"),
            ],
            br#"{"type":"error","error":{"type":"rate_limit_error","message":"You've hit your limit"}}"#,
        )
        .await;
        let (addr_ban, srv_ban) = spawn_static_upstream(
            StatusCode::FORBIDDEN,
            vec![],
            br#"{"error":{"code":403,"status":"PERMISSION_DENIED","message":"Account disabled for TOS_VIOLATION"}}"#,
        )
        .await;
        let (addr_504, srv_504) = spawn_static_upstream(
            StatusCode::GATEWAY_TIMEOUT,
            vec![],
            br#"{"type":"error","error":{"type":"api_error","message":"upstream timed out"}}"#,
        )
        .await;

        let no_switch_routing = json!({
            "failover": {
                "max_account_switches": 0,
                "max_same_account_retries": 0,
            }
        });

        // 1. HTTP 429 terminal exit -> active_leases == 0, node_cooldown_until_ms >= now + 44s, sink_seq > 0
        let engine_429 = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine_429.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-term-429"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![make_endpoint_node("ep_sole_429", 10)],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![make_member("ep_sole_429", 1)],
                    ..Default::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
        });
        let mut fleet_429 = TestFleet {
            routing_raw: no_switch_routing.clone(),
            ..Default::default()
        };
        fleet_429.endpoints.insert(
            "ep_sole_429".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep_sole_429"),
                node_key: CompactString::const_new("api_endpoint:ep_sole_429"),
                base_url: format!("http://{addr_429}"),
                api_key: "sk-up".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
        let before_429 = engine_429.now_ms();
        let (runner_429, _) = make_runner(Arc::clone(&engine_429), fleet_429);
        let out_429 = runner_429
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_term_http_429"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: sample_messages_body(),
                api_key: master_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_429) = out_429 else {
            panic!("expected Immediate 429");
        };
        assert_eq!(resp_429.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(engine_429.health().active_leases, 0);
        let (cd_429, sink_429, perm_429, _) =
            engine_429.node_health_snapshot("api_endpoint:ep_sole_429");
        assert!(!perm_429);
        assert!(
            cd_429 >= before_429 + 44_000,
            "terminal HTTP 429 release_failure must apply Retry-After cooldown (got {cd_429}, before={before_429})"
        );
        assert_eq!(sink_429, 0);

        // 2. HTTP 403 TOS_VIOLATION terminal exit -> permanent_unschedulable == true
        let engine_ban = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine_ban.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-term-ban"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![make_endpoint_node("ep_sole_ban", 10)],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![make_member("ep_sole_ban", 1)],
                    ..Default::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
        });
        let mut fleet_ban = TestFleet {
            routing_raw: no_switch_routing.clone(),
            ..Default::default()
        };
        fleet_ban.endpoints.insert(
            "ep_sole_ban".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep_sole_ban"),
                node_key: CompactString::const_new("api_endpoint:ep_sole_ban"),
                base_url: format!("http://{addr_ban}"),
                api_key: "sk-up".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
        let (runner_ban, _) = make_runner(Arc::clone(&engine_ban), fleet_ban);
        let _ = runner_ban
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_term_http_ban"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: sample_messages_body(),
                api_key: master_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        assert_eq!(engine_ban.health().active_leases, 0);
        let (_, _, perm_ban, _) = engine_ban.node_health_snapshot("api_endpoint:ep_sole_ban");
        assert!(
            perm_ban,
            "terminal HTTP 403 TOS_VIOLATION must mark permanent_unschedulable"
        );

        // 3. HTTP 504 terminal exit -> ReleaseOutcome::Timeout (SchedulerEventKind::LeaseExpired) + model-scoped timeout cooldown
        let engine_504 = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine_504.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-term-504"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![make_endpoint_node("ep_sole_504", 10)],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![make_member("ep_sole_504", 1)],
                    ..Default::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
        });
        let mut fleet_504 = TestFleet {
            routing_raw: no_switch_routing,
            ..Default::default()
        };
        fleet_504.endpoints.insert(
            "ep_sole_504".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep_sole_504"),
                node_key: CompactString::const_new("api_endpoint:ep_sole_504"),
                base_url: format!("http://{addr_504}"),
                api_key: "sk-up".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
        let (_, mut ev_rx_504) = engine_504.subscribe_events(None).unwrap();
        let (runner_504, _) = make_runner(Arc::clone(&engine_504), fleet_504);
        let _ = runner_504
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_term_http_504"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: sample_messages_body(),
                api_key: master_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        assert_eq!(engine_504.health().active_leases, 0);
        let (node_cd_504, sink_504, _, consec_504) =
            engine_504.node_health_snapshot("api_endpoint:ep_sole_504");
        assert_eq!(
            node_cd_504, 0,
            "first Timeout must apply model-scoped cooldown, not node-wide http_504"
        );
        assert!(sink_504 > 0 && consec_504 == 1);
        let live_504 = engine_504.live_snapshot();
        let n504 = live_504
            .nodes
            .iter()
            .find(|n| n.node_key == "api_endpoint:ep_sole_504")
            .unwrap();
        assert_eq!(n504.model_cooldowns.len(), 1);
        assert_eq!(n504.model_cooldowns[0].reason, "timeout");
        let mut evs_504 = Vec::new();
        while let Ok(ev) = ev_rx_504.try_recv() {
            evs_504.push(ev);
        }
        assert!(
            evs_504
                .iter()
                .any(|e| e.kind == SchedulerEventKind::LeaseExpired),
            "ErrorClass::Timeout must release lease with ReleaseOutcome::Timeout (LeaseExpired)"
        );

        srv_429.abort();
        srv_ban.abort();
        srv_504.abort();
    }

    #[tokio::test]
    async fn unified_terminal_pre_first_frame_stream_and_nonstream_exits_classify_canonical_errors_and_release_leases()
     {
        // HTTP 200 `text/event-stream` responses yielding an SSE error frame BEFORE any content chunk:
        // exercises `hold_until_first_stream_commit` (`stream: true`) and `collect_non_stream` (`stream: false`)
        // -> `PendingAttemptFailure::from_canonical` (`failure_report_from_canonical_error`) -> terminal `release_failure`!
        let (addr_iq, srv_iq) = spawn_static_upstream(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            b"data: {\"error\":{\"code\":429,\"status\":\"RESOURCE_EXHAUSTED\",\"message\":\"Individual quota reached. Resets in 2m0s.\"}}\n\n",
        )
        .await;
        let (addr_to, srv_to) = spawn_static_upstream(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            b"data: {\"error\":{\"code\":504,\"status\":\"DEADLINE_EXCEEDED\",\"message\":\"gateway timeout\"}}\n\n",
        )
        .await;
        let (addr_kb, srv_kb) = spawn_static_upstream(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            b"data: {\"error\":{\"code\":503,\"status\":\"UNAVAILABLE\",\"message\":\"CRAG runtime queue is full\"}}\n\n",
        )
        .await;
        let (addr_503, srv_503) = spawn_static_upstream(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            b"data: {\"error\":{\"code\":503,\"status\":\"UNAVAILABLE\",\"message\":\"generic backend failure\"}}\n\n",
        )
        .await;
        let (addr_ban, srv_ban) = spawn_static_upstream(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            b"data: {\"error\":{\"code\":403,\"status\":\"PERMISSION_DENIED\",\"message\":\"Account disabled for TOS_VIOLATION\"}}\n\n",
        )
        .await;

        let no_switch_routing = json!({
            "failover": {
                "max_account_switches": 0,
                "max_same_account_retries": 0,
            }
        });
        let google_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_google_stream"),
            allowed_pool_ids: vec![CompactString::const_new("pool_google_stream")],
            tier_policy: Some(json!({
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool_google_stream",
            })),
            rate_multiplier: 1.0,
            ..Default::default()
        };

        let run_one_gemini_sse = |id: &'static str, addr: SocketAddr, stream: bool| {
            let routing_raw = no_switch_routing.clone();
            let key = google_key.clone();
            async move {
                let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
                engine.bootstrap(BootstrapRequest {
                    controller_epoch: CompactString::from(format!("ep-{id}")),
                    role: Role::Leader,
                    config_version: Some(1),
                    config_snapshot: ConfigSnapshot {
                        config_version: 1,
                        nodes: vec![make_gemini_env_node(id, 10)],
                        pools: vec![PoolConfig {
                            id: CompactString::const_new("pool_google_stream"),
                            provider_scope: scheduler_proto::ProviderScope::Google,
                            queue_wait_ms: 0,
                            members: vec![make_gemini_member(id, 1)],
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    active_sticky_bindings: vec![],
                    active_penalties: vec![],
                    initial_telemetry: vec![],
                    sticky_reset_watermarks: vec![],
                    daily_session_creations: vec![],
                });
                let mut fleet = TestFleet {
                    routing_raw,
                    ..Default::default()
                };
                fleet.vms.insert(
                    id.to_owned(),
                    Arc::new(VmRuntimeRecord {
                        vm_id: CompactString::from(id),
                        node_key: CompactString::from(format!("gemini_env:{id}")),
                        dataplane: CompactString::const_new("http_mock"),
                        account_id: Some(CompactString::from(id)),
                        proxy_url: Some(format!("http://{addr}")),
                        schedulable: true,
                        ..Default::default()
                    }),
                );
                let before_ms = engine.now_ms();
                let (_, mut ev_rx) = engine.subscribe_events(None).unwrap();
                let (runner, _) = make_runner(Arc::clone(&engine), fleet);
                let body = Bytes::from(
                    serde_json::to_vec(&json!({
                        "model": "claude-sonnet-4-6",
                        "max_tokens": 32,
                        "stream": stream,
                        "messages": [{ "role": "user", "content": "hi" }]
                    }))
                    .unwrap(),
                );
                let out = runner
                    .execute_unified(UnifiedRequestContext {
                        request_id: CompactString::from(format!("req_{id}")),
                        endpoint_kind: InboundEndpointKind::AnthropicMessages,
                        method: "POST".to_owned(),
                        path: "/v1/messages".to_owned(),
                        headers: HeaderMap::new(),
                        raw_body: body,
                        api_key: key,
                        client_ip: Some(CompactString::const_new("127.0.0.1")),
                        device_id: None,
                        enabled_platforms: EnabledTargetPlatforms::all(),
                    })
                    .await
                    .unwrap();
                let mut evs = Vec::new();
                while let Ok(ev) = ev_rx.try_recv() {
                    evs.push(ev);
                }
                (engine, before_ms, out, evs)
            }
        };

        // A. Pre-first-frame `stream = true` 429 Individual quota -> `QuotaExhausted` `group:3p` 120s cooldown
        let (eng_iq, before_iq, out_iq, _) = run_one_gemini_sse("genv_iq", addr_iq, true).await;
        let UnifiedExecutionOutcome::Immediate(resp_iq) = out_iq else {
            panic!("expected pre-commit Immediate 429 on SSE error frame");
        };
        assert_eq!(resp_iq.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(eng_iq.health().active_leases, 0);
        assert_eq!(eng_iq.node_health_snapshot("gemini_env:genv_iq").0, 0);
        let live_iq = eng_iq.live_snapshot();
        let niq = live_iq
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:genv_iq")
            .unwrap();
        assert_eq!(niq.node_cooldown_until_ms, 0);
        assert_eq!(niq.model_cooldowns.len(), 1);
        assert_eq!(niq.model_cooldowns[0].model_scope, "group:3p");
        assert_eq!(niq.model_cooldowns[0].reason, "quota_exhausted");
        assert!(niq.model_cooldowns[0].cooldown_until_ms >= before_iq + 119_000);

        // B. Pre-first-frame `stream = true` 504 -> `ErrorClass::Timeout` + `ReleaseOutcome::Timeout`
        let (eng_to, _, out_to, evs_to) = run_one_gemini_sse("genv_to", addr_to, true).await;
        let UnifiedExecutionOutcome::Immediate(resp_to) = out_to else {
            panic!("expected pre-commit Immediate 504 on SSE timeout frame");
        };
        assert_eq!(resp_to.status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(eng_to.health().active_leases, 0);
        let (node_cd_to, sink_to, _, consec_to) = eng_to.node_health_snapshot("gemini_env:genv_to");
        assert_eq!(node_cd_to, 0);
        assert!(sink_to > 0 && consec_to == 1);
        assert!(
            evs_to
                .iter()
                .any(|e| e.kind == SchedulerEventKind::LeaseExpired),
            "SSE 504 pre-first-frame failure must release with ReleaseOutcome::Timeout"
        );

        // C. Pre-first-frame `stream = true` 503 "runtime queue is full" -> `KernelBusy` (0 cooldown/sink) vs generic 503 -> `Server5xx` (>0 cooldown/sink)
        let (eng_kb, _, _, _) = run_one_gemini_sse("genv_kb", addr_kb, true).await;
        assert_eq!(eng_kb.health().active_leases, 0);
        assert_eq!(
            eng_kb.node_health_snapshot("gemini_env:genv_kb"),
            (0, 0, false, 0),
            "SSE runtime queue is full must map to KernelBusy without cooldown or sink"
        );
        let (eng_503, _, _, _) = run_one_gemini_sse("genv_503", addr_503, true).await;
        assert_eq!(eng_503.health().active_leases, 0);
        let (cd_503, sink_503, _, _) = eng_503.node_health_snapshot("gemini_env:genv_503");
        assert!(
            cd_503 > 0 && sink_503 > 0,
            "generic SSE 503 counterexample must map to Server5xx cooldown"
        );

        // D. Non-streaming `stream = false` SSE 403 TOS_VIOLATION -> `PermanentBan`
        let (eng_ban, _, _, _) = run_one_gemini_sse("genv_ban", addr_ban, false).await;
        assert_eq!(eng_ban.health().active_leases, 0);
        let (_, _, perm_ban, _) = eng_ban.node_health_snapshot("gemini_env:genv_ban");
        assert!(
            perm_ban,
            "non-stream SSE 403 TOS_VIOLATION must mark permanent_unschedulable"
        );
        srv_iq.abort();
        srv_to.abort();
        srv_kb.abort();
        srv_503.abort();
        srv_ban.abort();
    }

    #[tokio::test]
    async fn unified_max_attempts_loop_exhaustion_exit_releases_final_active_lease_with_failure_report()
     {
        // `max_attempts: 2` with `max_account_switches: 4` (`effective_node_cap = 5`) on a 3-node pool:
        // Attempt 1 (`ep_m1`) returns `SwitchToNextNode`; Attempt 2 (`ep_m2`, `attempt_idx == max_attempts`)
        // switches (`ep_m1` released via `switch_to`), then `ep_m2` ALSO returns `SwitchToNextNode`
        // (`distinct_nodes.len() == 2 < 5`) while still holding `ep_m2`'s `active_lease`, exiting the
        // `for attempt_idx in 1..=max_attempts` loop directly into the post-loop `release_active_lease_with_failure`!
        let (addr_m1, srv_m1) = spawn_static_upstream(
            StatusCode::TOO_MANY_REQUESTS,
            vec![("retry-after", "30")],
            br#"{"type":"error","error":{"type":"rate_limit_error","message":"rate limited m1"}}"#,
        )
        .await;
        let (addr_m2, srv_m2) = spawn_static_upstream(
            StatusCode::TOO_MANY_REQUESTS,
            vec![("retry-after", "60")],
            br#"{"type":"error","error":{"type":"rate_limit_error","message":"rate limited m2"}}"#,
        )
        .await;
        let (addr_m3, srv_m3) = spawn_static_upstream(
            StatusCode::OK,
            vec![],
            br#"{"id":"msg_m3","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"unused"}],"stop_reason":"end_turn","usage":{"input_tokens":4,"output_tokens":2}}"#,
        )
        .await;

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-max-att"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![
                    make_endpoint_node("ep_m1", 10),
                    make_endpoint_node("ep_m2", 9),
                    make_endpoint_node("ep_m3", 8),
                ],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![
                        make_member("ep_m1", 1),
                        make_member("ep_m2", 2),
                        make_member("ep_m3", 3),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
        });

        let mut fleet = TestFleet {
            routing_raw: json!({
                "failover": {
                    "max_total_attempts": 2,
                    "max_accounts_per_request": 3,
                    "max_account_switches": 2,
                }
            }),
            ..Default::default()
        };
        for (id, addr) in [("ep_m1", addr_m1), ("ep_m2", addr_m2), ("ep_m3", addr_m3)] {
            fleet.endpoints.insert(
                id.to_owned(),
                Arc::new(ApiEndpointRecord {
                    id: CompactString::from(id),
                    node_key: CompactString::from(format!("api_endpoint:{id}")),
                    base_url: format!("http://{addr}"),
                    api_key: "sk-up".to_owned(),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..Default::default()
                }),
            );
        }
        let before_ms = engine.now_ms();
        let (runner, _) = make_runner(Arc::clone(&engine), fleet);
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_max_attempts_exhaust"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: sample_messages_body(),
                api_key: master_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected Immediate 429 after exhausting max_attempts=2");
        };
        assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(engine.health().active_leases, 0);
        let live_max = engine.live_snapshot();
        let m1 = live_max
            .nodes
            .iter()
            .find(|n| n.node_key == "api_endpoint:ep_m1")
            .unwrap();
        let m2 = live_max
            .nodes
            .iter()
            .find(|n| n.node_key == "api_endpoint:ep_m2")
            .unwrap();
        let m3 = live_max
            .nodes
            .iter()
            .find(|n| n.node_key == "api_endpoint:ep_m3")
            .unwrap();
        assert_eq!(m1.model_cooldowns.len(), 1);
        assert_eq!(m1.model_cooldowns[0].reason, "rate_limit_429");
        assert!(m1.model_cooldowns[0].cooldown_until_ms >= before_ms + 29_000);
        assert_eq!(
            m2.model_cooldowns.len(),
            1,
            "post-loop max_total_attempts exit must explicitly release_failure ep_m2"
        );
        assert_eq!(m2.model_cooldowns[0].reason, "rate_limit_429");
        assert!(
            m2.model_cooldowns[0].cooldown_until_ms >= before_ms + 59_000,
            "post-loop max_total_attempts exit must apply ep_m2 60s cooldown"
        );
        assert!(m3.model_cooldowns.is_empty());
        assert_eq!(
            engine.node_health_snapshot("api_endpoint:ep_m3"),
            (0, 0, false, 0),
            "ep_m3 must not be tried once max_total_attempts=2 is reached"
        );

        srv_m1.abort();
        srv_m2.abort();
        srv_m3.abort();
    }

    #[tokio::test]
    async fn unified_gemini_3p_individual_quota_429_cools_only_3p_group_while_gemini_and_argon_stay_routable()
     {
        let (addr_429, srv_429) = spawn_static_upstream(
            StatusCode::TOO_MANY_REQUESTS,
            vec![],
            br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Individual quota reached. Resets in 71h59m0s."}}"#,
        )
        .await;
        let (addr_ok, srv_ok) = spawn_static_upstream(
            StatusCode::OK,
            vec![],
            br#"{"candidates":[{"content":{"role":"model","parts":[{"text":"GEMINI_STILL_ROUTABLE"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":3,"totalTokenCount":8}}"#,
        )
        .await;

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-gem-3p"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![make_gemini_env_node("genv_1", 10)],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("pool_google_main"),
                    provider_scope: scheduler_proto::ProviderScope::Google,
                    queue_wait_ms: 0,
                    members: vec![make_gemini_member("genv_1", 1)],
                    ..Default::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
        });

        let mut fleet = TestFleet::default();
        fleet.vms.insert(
            "genv_1".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("genv_1"),
                node_key: CompactString::const_new("gemini_env:genv_1"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("genv_1")),
                proxy_url: Some(format!("http://{addr_429}")),
                schedulable: true,
                ..Default::default()
            }),
        );
        let (runner_429, _) = make_runner(Arc::clone(&engine), fleet);
        let before_ms = engine.now_ms();

        let google_bound_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_google_pool"),
            allowed_pool_ids: vec![CompactString::const_new("pool_google_main")],
            tier_policy: Some(json!({
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool_google_main",
            })),
            rate_multiplier: 1.0,
            ..Default::default()
        };

        let out_3p = runner_429
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_gem_3p_iq"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from_static(
                    br#"{"model":"claude-sonnet-4-6","max_tokens":32,"messages":[{"role":"user","content":"hi"}]}"#,
                ),
                api_key: google_bound_key.clone(),
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_3p) = out_3p else {
            panic!("expected Immediate 429 response for exhausted 3p group");
        };
        assert_eq!(resp_3p.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(engine.health().active_leases, 0);

        let live = engine.live_snapshot();
        let g1 = live
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:genv_1")
            .unwrap();
        assert_eq!(g1.node_cooldown_until_ms, 0);
        assert_eq!(g1.model_cooldowns.len(), 1);
        assert_eq!(g1.model_cooldowns[0].model_scope, "group:3p");
        assert_eq!(g1.model_cooldowns[0].reason, "quota_exhausted");
        assert!(g1.model_cooldowns[0].cooldown_until_ms >= before_ms + 259_139_000);

        let mut fleet_ok = TestFleet::default();
        fleet_ok.vms.insert(
            "genv_1".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("genv_1"),
                node_key: CompactString::const_new("gemini_env:genv_1"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("genv_1")),
                proxy_url: Some(format!("http://{addr_ok}")),
                schedulable: true,
                ..Default::default()
            }),
        );
        let (runner_ok, _) = make_runner(Arc::clone(&engine), fleet_ok);

        for (rid, model) in [
            ("req_gem_native", "gemini-2.5-pro"),
            ("req_gem_argon", "ag-gemini-4-argon"),
        ] {
            let path = format!("/v1beta/models/{model}:generateContent");
            let out_gem = runner_ok
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::from(rid),
                    endpoint_kind: InboundEndpointKind::Gemini {
                        path_and_query: path.clone(),
                    },
                    method: "POST".to_owned(),
                    path,
                    headers: HeaderMap::new(),
                    raw_body: Bytes::from_static(
                        br#"{"contents":[{"role":"user","parts":[{"text":"ping"}]}]}"#,
                    ),
                    api_key: google_bound_key.clone(),
                    client_ip: Some(CompactString::const_new("127.0.0.1")),
                    device_id: None,
                    enabled_platforms: EnabledTargetPlatforms::all(),
                })
                .await
                .unwrap();
            let UnifiedExecutionOutcome::Immediate(resp_gem) = out_gem else {
                panic!("{model} expected Immediate 200 response");
            };
            assert_eq!(resp_gem.status, StatusCode::OK);
            assert!(String::from_utf8_lossy(&resp_gem.body).contains("GEMINI_STILL_ROUTABLE"));
        }

        let out_other_3p = runner_ok
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_gem_other_3p"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from_static(
                    br#"{"model":"antigravity-gpt-oss-120b","max_tokens":32,"messages":[{"role":"user","content":"hi"}]}"#,
                ),
                api_key: google_bound_key,
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await;
        match out_other_3p {
            Err(gateway_upstream::GatewayError::Schedule(
                scheduler_proto::ScheduleError::PoolExhausted { explain, .. },
            )) => {
                assert!(
                    explain.excluded.iter().any(|e| {
                        e.node == "gemini_env:genv_1" && e.detail.contains("scope=group:3p")
                    }),
                    "expected group:3p exclusion for antigravity-gpt-oss-120b, got {:?}",
                    explain.excluded
                );
            }
            other => panic!(
                "expected PoolExhausted for antigravity-gpt-oss-120b under group:3p cooldown, got {:?}",
                other.map(|_| "ok")
            ),
        }

        srv_429.abort();
        srv_ok.abort();
    }
}
