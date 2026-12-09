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

#[tokio::test]
async fn global_cache_default_serves_all_platforms_and_custom_models_before_gates_while_preserving_key_authz()
 {
    let fleet = Arc::new(LiveRoutingFleetStore::new(json!({
        "claude_code_only": true,
        "blocked_clients": ["curl"],
        "codex": { "enabled": false },
        "gemini": { "enabled": false, "protocols": { "openai-chat": false } },
        "health_probe": {
            "realtime_probe": false,
            "cache_model": "legacy-override-model",
            "cache_models": ["only-pinned-model"],
            "cache_default": { "enabled": true, "text": "ok", "pong_text": "pong" }
        }
    })));
    let (_engine, runner) = build_runner(Arc::clone(&fleet));

    // 1. Custom/unrecognized model on Chat Completions returns 200 and echoes requested model.
    let custom_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-all-custom"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"deepseek-chat","messages":[{"role":"user","content":"Reply with pong"}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(custom_resp) = custom_out else {
        panic!("expected immediate custom model probe response");
    };
    assert_eq!(custom_resp.status, StatusCode::OK);
    let custom_val: Value = serde_json::from_slice(&custom_resp.body).unwrap();
    assert_eq!(custom_val["model"], "deepseek-chat");
    assert_eq!(custom_val["choices"][0]["message"]["content"], "pong");

    // 2. Anthropic non-CC probe bypasses claude_code_only + blocked_clients even at max_tokens=1024.
    let mut blocked_headers = HeaderMap::new();
    blocked_headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("curl/8.5.0"),
    );
    let ant_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-all-ant"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: blocked_headers,
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","max_tokens":1024,"messages":[{"role":"user","content":"pong"}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(ant_resp) = ant_out else {
        panic!(
            "expected immediate Anthropic probe response before claude_code_only/blocked_clients"
        );
    };
    assert_eq!(ant_resp.status, StatusCode::OK);
    let ant_val: Value = serde_json::from_slice(&ant_resp.body).unwrap();
    assert_eq!(ant_val["model"], "claude-sonnet-4-6");
    assert_eq!(ant_val["content"][0]["text"], "ok");

    // 3. Codex & Gemini probes bypass disabled codex/gemini platform switches.
    let codex_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-all-codex"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(br#"{"model":"gpt-5.4","input":"pong"}"#),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(codex_resp) = codex_out else {
        panic!("expected immediate OpenAI Responses probe response before codex gate");
    };
    assert_eq!(codex_resp.status, StatusCode::OK);

    let gem_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-all-gem"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-flash:generateContent".to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-2.5-flash:generateContent".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"contents":[{"role":"user","parts":[{"text":"pong"}]}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(gem_resp) = gem_out else {
        panic!("expected immediate Gemini probe response before gemini gate");
    };
    assert_eq!(gem_resp.status, StatusCode::OK);

    // 4. API Key permission boundaries (`allowed_models` and `group_type`) remain enforced.
    let mut restricted_models_key = managed_all_key();
    restricted_models_key.allowed_models = vec![CompactString::const_new("claude-sonnet-4-6")];
    let disallowed_model_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-all-deny-model"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"deepseek-chat","messages":[{"role":"user","content":"pong"}]}"#,
            ),
            api_key: restricted_models_key,
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    assert!(
        matches!(
            disallowed_model_out,
            UnifiedExecutionOutcome::Immediate(ref r) if r.status != StatusCode::OK
        ),
        "allowed_models restriction must remain enforced when cache_default is enabled"
    );

    let mut anthropic_only_key = managed_all_key();
    anthropic_only_key.tier_policy = Some(json!({ "group_type": "anthropic" }));
    let mismatched_group_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hp-all-deny-group"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(br#"{"model":"gpt-5.4","input":"pong"}"#),
            api_key: anthropic_only_key,
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .expect("execute_unified");
    assert!(
        matches!(
            mismatched_group_out,
            UnifiedExecutionOutcome::Immediate(ref r) if r.status == StatusCode::FORBIDDEN
        ),
        "group_type platform boundary must remain enforced when cache_default is enabled"
    );
}
