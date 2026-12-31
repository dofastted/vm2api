use async_trait::async_trait;
use bytes::Bytes;
use compact_str::CompactString;
use gateway_risk::{
    CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate, PreDispatchDecision,
    PreDispatchGate, PreDispatchInput, RiskError,
};
use gateway_store::{
    ApiEndpointRecord, ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit, DrainStats,
    FleetSnapshotStore, InflightMeta, LogSink, RequestAttemptRow, RequestDebugRow, RoutingSnapshot,
    StoreError, UsageLogRow, VmRuntimeRecord,
};
use gateway_upstream::{
    ApiDirectClient, CragUdsClient, FailoverRunner, InboundEndpointKind, UnifiedExecutionOutcome,
    UnifiedRequestContext,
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
    attempts: std::sync::Mutex<Vec<RequestAttemptRow>>,
    usage: std::sync::Mutex<Vec<UsageLogRow>>,
}

#[async_trait]
impl LogSink for RecordingLogSink {
    fn enqueue_usage(&self, row: UsageLogRow) {
        self.usage.lock().unwrap().push(row);
    }
    fn enqueue_attempt(&self, row: RequestAttemptRow) {
        self.attempts.lock().unwrap().push(row);
    }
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
    fleet: Arc<impl FleetSnapshotStore + 'static>,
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
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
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
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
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
                        prompt_mask_override: None,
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
                        prompt_mask_override: None,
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
        ..Default::default()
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
        assert_eq!(rows[0].final_state.as_deref(), Some("verified"));
        assert_eq!(rows[0].status, Some(200));
        assert_eq!(rows[0].attempt_count, Some(0));
    }

    // `warmup-intercept` short-circuit also keeps `via` distinct while recording `final_state = "verified"`.
    fleet.set_routing(json!({
        "health_probe": {
            "realtime_probe": false,
            "cache_default": { "enabled": false },
            "intercept_warmup": true
        }
    }));
    let warmup_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-warmup-log-1"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","max_tokens":32,"messages":[{"role":"user","content":[{"type":"text","text":"Warmup"}]}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
        })
        .await;
    assert!(
        matches!(warmup_out, Ok(UnifiedExecutionOutcome::Immediate(ref r)) if r.status == StatusCode::OK),
        "enabled warmup-intercept must answer locally with 200"
    );
    {
        let rows = sink.usage.lock().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].request_id, "req-warmup-log-1");
        assert_eq!(rows[1].via.as_deref(), Some("warmup-intercept"));
        assert_eq!(rows[1].final_state.as_deref(), Some("verified"));
        assert_eq!(rows[1].status, Some(200));
        assert_eq!(rows[1].attempt_count, Some(0));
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
        2,
        "logging.mode=off must not write a usage row for the short-circuit"
    );
}

#[tokio::test]
async fn probe_block_hard_rejects_arithmetic_and_tiny_max_tokens_with_403_and_logs_audit() {
    let fleet = Arc::new(LiveRoutingFleetStore::new(json!({
        "logging": { "mode": "summary" },
        "health_probe": { "block": { "enabled": true } }
    })));
    let sink = Arc::new(RecordingLogSink::default());
    let (_engine, runner) = build_runner_with_log_sink(Arc::clone(&fleet), sink.clone());

    // 1. `1+1=` with `max_tokens: 4` on Anthropic Messages -> HTTP 403 + x-vm2api-no-retry + audit log
    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-probe-block-1"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","max_tokens":4,"messages":[{"role":"user","content":"1+1="}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(resp) = out else {
        panic!("expected immediate 403 probe block response");
    };
    assert_eq!(resp.status, StatusCode::FORBIDDEN);
    assert_eq!(
        resp.headers
            .get("x-should-retry")
            .and_then(|v| v.to_str().ok()),
        Some("false")
    );
    let body_str = String::from_utf8_lossy(&resp.body);
    assert!(
        body_str.contains("Probe requests are not allowed"),
        "unexpected error body: {body_str}"
    );
    {
        let rows = sink.usage.lock().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, Some(403));
        assert_eq!(rows[0].via.as_deref(), Some("probe-block"));
        assert_eq!(rows[0].final_state.as_deref(), Some("probe_blocked"));
        assert_eq!(rows[0].error_code.as_deref(), Some("probe_arithmetic"));
    }

    // 2. Non-arithmetic short prompt with `max_tokens: 4` on OpenAI Chat -> HTTP 403 (`probe_tiny_max_tokens`)
    let out_oai = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-probe-block-2"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","max_tokens":4,"messages":[{"role":"user","content":"say ok"}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(resp_oai) = out_oai else {
        panic!("expected immediate 403 tiny max_tokens probe block response");
    };
    assert_eq!(resp_oai.status, StatusCode::FORBIDDEN);
    {
        let rows = sink.usage.lock().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].error_code.as_deref(), Some("probe_tiny_max_tokens"));
    }

    // 3. Spoofed `x-kin-health-real: 1` header + OpenAI Chat inline system message cannot bypass 403.
    let mut spoofed_headers = HeaderMap::new();
    spoofed_headers.insert("x-kin-health-real", HeaderValue::from_static("1"));
    let out_spoof = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-probe-block-3"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: spoofed_headers,
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","max_tokens":4,"messages":[{"role":"system","content":"be brief"},{"role":"user","content":"1+1="}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(resp_spoof) = out_spoof else {
        panic!("expected immediate 403 even with spoofed x-kin-health-real + system message");
    };
    assert_eq!(resp_spoof.status, StatusCode::FORBIDDEN);

    // 4. The Claude Desktop connection test still gets its local 200 while the switch is on.
    let mut desktop_headers = HeaderMap::new();
    desktop_headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("Mozilla/5.0 Claude/1.0.0 Electron/35.0.0"),
    );
    desktop_headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    let out_desktop = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-probe-block-desktop"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: desktop_headers,
            raw_body: Bytes::from_static(
                br#"{"model":"claude-haiku-4-5","max_tokens":1,"messages":[{"role":"user","content":"."}]}"#,
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
        })
        .await
        .expect("execute_unified");
    let UnifiedExecutionOutcome::Immediate(resp_desktop) = out_desktop else {
        panic!("expected the local desktop connection test answer");
    };
    assert_eq!(resp_desktop.status, StatusCode::OK);
    let rows = sink.usage.lock().unwrap();
    assert_eq!(
        rows.last().unwrap().via.as_deref(),
        Some("desktop-connection-probe")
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

mod pre_first_frame_failure_exits {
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
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    struct TestFleet {
        routing_raw: Value,
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
        endpoints: HashMap<String, Arc<ApiEndpointRecord>>,
    }

    impl Default for TestFleet {
        fn default() -> Self {
            Self {
                routing_raw: json!({}),
                vms: HashMap::new(),
                endpoints: HashMap::new(),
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
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            self.endpoints.values().cloned().collect()
        }
        fn read_token_cached(&self, path: &std::path::Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound(path.display().to_string()))
        }
    }

    async fn spawn_static_upstream(
        status: StatusCode,
        extra_headers: Vec<(&'static str, &'static str)>,
        body_bytes: &'static [u8],
    ) -> (SocketAddr, JoinHandle<()>) {
        spawn_chunked_upstream(status, extra_headers, [body_bytes]).await
    }

    async fn spawn_chunked_upstream<const N: usize>(
        status: StatusCode,
        extra_headers: Vec<(&'static str, &'static str)>,
        chunks: [&'static [u8]; N],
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
                                    let frames = futures_util::stream::iter(chunks.map(|bytes| {
                                        Ok::<_, Infallible>(Frame::data(Bytes::from_static(bytes)))
                                    }));
                                    let boxed: BoxBody<Bytes, Infallible> =
                                        BodyExt::boxed(StreamBody::new(frames));
                                    let mut builder = Response::builder().status(status);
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
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
            codex_trust_theta: None,
            codex_plan_kappa: None,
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
            prompt_mask_override: None,
            member_order: order,
        }
    }

    fn make_runner(engine: Arc<SchedulerEngine>, fleet: TestFleet) -> FailoverRunner {
        make_runner_with_gate(engine, fleet, Arc::new(NoopPreDispatchGate))
    }

    /// Risk review that downgrades to the model named in the request's `x-test-downgrade` header.
    struct HeaderDowngradeGate;

    #[async_trait]
    impl PreDispatchGate for HeaderDowngradeGate {
        async fn evaluate(
            &self,
            input: &PreDispatchInput<'_>,
        ) -> Result<PreDispatchDecision, RiskError> {
            Ok(match input.headers.get("x-test-downgrade") {
                Some(model) => PreDispatchDecision::Downgrade {
                    pool_id: None,
                    model: Some(CompactString::from(model.as_str())),
                    reason: CompactString::const_new("jev:model"),
                },
                None => PreDispatchDecision::Allow,
            })
        }
    }

    fn make_runner_with_gate(
        engine: Arc<SchedulerEngine>,
        fleet: TestFleet,
        gate: Arc<dyn PreDispatchGate>,
    ) -> FailoverRunner {
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        FailoverRunner::new(
            engine,
            Arc::new(NoopAuthStore),
            Arc::clone(&fleet_arc),
            Arc::new(NoopLogSink) as Arc<dyn LogSink>,
            gate,
            Arc::new(CragUdsClient::new(
                PathBuf::from("/nonexistent-uds"),
                fleet_arc,
                Arc::new(AllowAllLicense),
            )),
            Arc::new(ApiDirectClient::default()),
        )
    }

    #[tokio::test]
    async fn pre_first_frame_sse_errors_keep_kernel_busy_timeout_and_ban_classes_and_release_the_lease()
     {
        // HTTP 200 `text/event-stream` responses yielding an SSE error frame BEFORE any content chunk:
        // exercises `hold_until_first_stream_commit` (`stream: true`) and `collect_non_stream` (`stream: false`)
        // -> `PendingAttemptFailure::from_canonical` -> terminal `release_failure`.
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
            b"data: {\"error\":{\"code\":503,\"message\":\"generic backend failure\"}}\n\n",
        )
        .await;
        let (addr_503_unavail, srv_503_unavail) = spawn_static_upstream(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            b"data: {\"error\":{\"code\":503,\"status\":\"UNAVAILABLE\",\"message\":\"The service is currently unavailable.\"}}\n\n",
        )
        .await;
        let (addr_503_cap, srv_503_cap) = spawn_static_upstream(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            b"data: {\"error\":{\"code\":503,\"status\":\"UNAVAILABLE\",\"message\":\"Temporary upstream issue\",\"details\":[{\"@type\":\"type.googleapis.com/google.rpc.ErrorInfo\",\"reason\":\"MODEL_CAPACITY_EXHAUSTED\"}]}}\n\n",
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
                    ..Default::default()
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
                let runner = make_runner(Arc::clone(&engine), fleet);
                let body = Bytes::from(
                    serde_json::to_vec(&json!({
                        "model": "anti-claude-sonnet-4-6",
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

        // B. Pre-first-frame `stream = true` 504 -> `ErrorClass::Timeout` + `ReleaseOutcome::Timeout`
        let (eng_to, _, out_to, evs_to) = run_one_gemini_sse("genv_to", addr_to, true).await;
        let UnifiedExecutionOutcome::Immediate(resp_to) = out_to else {
            panic!("expected pre-commit Immediate 504 on SSE timeout frame");
        };
        assert_eq!(resp_to.status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(eng_to.health().active_leases, 0);
        let (node_cd_to, sink_to, _, consec_to) = eng_to.node_health_snapshot("gemini_env:genv_to");
        assert_eq!(node_cd_to, 0);
        // A first pre-commit timeout is model-scoped (ted's Q3 = B): one model cooldown, no sink
        // and no 30s node ban.
        assert!(sink_to == 0 && consec_to == 1);
        assert_eq!(eng_to.transient_ban_snapshot("gemini_env:genv_to").0, 0);
        assert_eq!(eng_to.live_snapshot().nodes[0].active_model_cooldowns, 1);
        assert!(
            evs_to
                .iter()
                .any(|e| e.kind == SchedulerEventKind::LeaseExpired),
            "SSE 504 pre-first-frame failure must release with ReleaseOutcome::Timeout"
        );

        // C. Pre-first-frame `stream = true` 503 "runtime queue is full" -> `KernelBusy`
        //    (0 cooldown, 0 consecutive failures, lightweight expiring sink backoff) vs generic 503 -> `Server5xx` (>0 cooldown/ban)
        let (eng_kb, _, _, _) = run_one_gemini_sse("genv_kb", addr_kb, true).await;
        assert_eq!(eng_kb.health().active_leases, 0);
        assert_eq!(
            eng_kb.node_health_snapshot("gemini_env:genv_kb"),
            (0, 1, false, 0),
            "SSE runtime queue is full must map to KernelBusy with lightweight sink backoff and no cooldown or consecutive failure penalty"
        );
        assert_eq!(
            eng_kb.transient_ban_snapshot("gemini_env:genv_kb"),
            (0, None, None),
            "SSE runtime queue is full must not start a 30s transient ban"
        );
        let (eng_503, _, _, _) = run_one_gemini_sse("genv_503", addr_503, true).await;
        assert_eq!(eng_503.health().active_leases, 0);
        let (cd_503, sink_503, _, _) = eng_503.node_health_snapshot("gemini_env:genv_503");
        assert!(
            cd_503 > 0 && sink_503 == 0,
            "generic SSE 503 counterexample must map to Server5xx cooldown (ban, not sink)"
        );
        assert_eq!(
            eng_503.transient_ban_snapshot("gemini_env:genv_503").1,
            Some(scheduler_proto::TransientBanCause::Server5xx),
            "generic SSE 503 counterexample must start the 30s Server5xx ban"
        );
        let (eng_unavail, _, out_unavail, _) =
            run_one_gemini_sse("genv_unavail", addr_503_unavail, true).await;
        let UnifiedExecutionOutcome::Immediate(resp_unavail) = out_unavail else {
            panic!("expected pre-commit Immediate 429 on SSE UNAVAILABLE frame");
        };
        assert_eq!(resp_unavail.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(String::from_utf8_lossy(&resp_unavail.body).contains("号池负载过高，稍后再试"));
        assert_eq!(eng_unavail.health().active_leases, 0);
        let (cd_unavail, _, perm_unavail, _) =
            eng_unavail.node_health_snapshot("gemini_env:genv_unavail");
        assert_eq!(
            cd_unavail, 0,
            "SSE 503 UNAVAILABLE must map to Overloaded529 without whole-node cooldown"
        );
        assert!(!perm_unavail);
        assert_eq!(
            eng_unavail.transient_ban_snapshot("gemini_env:genv_unavail"),
            (0, None, None),
            "SSE 503 UNAVAILABLE must not start a 30s transient ban"
        );
        let (eng_cap, _, out_cap, _) = run_one_gemini_sse("genv_cap", addr_503_cap, true).await;
        let UnifiedExecutionOutcome::Immediate(resp_cap) = out_cap else {
            panic!("expected pre-commit Immediate 429 on SSE MODEL_CAPACITY_EXHAUSTED frame");
        };
        assert_eq!(resp_cap.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(eng_cap.health().active_leases, 0);
        let (cd_cap, _, perm_cap, _) = eng_cap.node_health_snapshot("gemini_env:genv_cap");
        assert_eq!(
            cd_cap, 0,
            "SSE 503 MODEL_CAPACITY_EXHAUSTED must not apply whole-node cooldown"
        );
        assert!(!perm_cap);
        assert_eq!(
            eng_cap.transient_ban_snapshot("gemini_env:genv_cap"),
            (0, None, None),
            "SSE 503 MODEL_CAPACITY_EXHAUSTED must not start a 30s transient ban"
        );

        // D. Non-streaming `stream = false` SSE 403 TOS_VIOLATION -> `PermanentBan`
        let (eng_ban, _, _, _) = run_one_gemini_sse("genv_ban", addr_ban, false).await;
        assert_eq!(eng_ban.health().active_leases, 0);
        let (_, _, perm_ban, _) = eng_ban.node_health_snapshot("gemini_env:genv_ban");
        assert!(
            perm_ban,
            "non-stream SSE 403 TOS_VIOLATION must mark permanent_unschedulable"
        );
        srv_to.abort();
        srv_kb.abort();
        srv_503.abort();
        srv_503_unavail.abort();
        srv_503_cap.abort();
        srv_ban.abort();
    }

    fn make_claude_node(id: &str, tier: u16) -> BackendNodeConfig {
        BackendNodeConfig {
            node_key: CompactString::from(format!("claude_vm:{id}")),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(id),
            provider: Provider::Anthropic,
            protocol: None,
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: tier,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        }
    }
    fn make_claude_member(id: &str, order: i32) -> PoolMemberConfig {
        PoolMemberConfig {
            node_key: CompactString::from(format!("claude_vm:{id}")),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: order,
        }
    }

    const CLAUDE_OK: &[u8] = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_ok\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-haiku-4-5-20251001\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"OK\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":1}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        )
        .as_bytes();

    #[tokio::test]
    async fn foreign_session_rejects_before_dispatch_and_only_trusts_local_success() {
        #[derive(Default)]
        struct Trust(std::sync::Mutex<std::collections::HashSet<String>>);
        #[async_trait]
        impl AuthStore for Trust {
            async fn authenticate_api_key(
                &self,
                _: &str,
            ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
                unreachable!()
            }
            async fn acquire_concurrency(
                &self,
                _: &str,
                _: u32,
            ) -> Result<ConcurrencyPermit, StoreError> {
                unreachable!()
            }
            async fn record_billing_delta(&self, _: BillingDelta) -> Result<(), StoreError> {
                Ok(())
            }
            async fn claude_session_known(
                &self,
                digest: &str,
                days: i32,
            ) -> Result<bool, StoreError> {
                assert_eq!(days, 30);
                Ok(self.0.lock().unwrap().contains(digest))
            }
            async fn confirm_claude_session(
                &self,
                digest: &str,
                days: i32,
            ) -> Result<(), StoreError> {
                assert_eq!(days, 30);
                self.0.lock().unwrap().insert(digest.to_owned());
                Ok(())
            }
        }
        let (addr, server) = spawn_static_upstream(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            CLAUDE_OK,
        )
        .await;
        let store = Arc::new(Trust::default());
        let logs = Arc::new(RecordingLogSink::default());
        let setup = |mode: &str, auth: Arc<dyn AuthStore>| {
            let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
            engine.bootstrap(BootstrapRequest {
                controller_epoch: "test-foreign".into(),
                role: Role::Leader,
                config_version: Some(1),
                config_snapshot: ConfigSnapshot {
                    config_version: 1,
                    nodes: vec![make_claude_node("vm", 10)],
                    pools: vec![PoolConfig {
                        id: "__virtual_claude__".into(),
                        reject_foreign_session: Some(mode.into()),
                        members: vec![make_claude_member("vm", 1)],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                ..Default::default()
            });
            let fleet = Arc::new(TestFleet {
                routing_raw: json!({"pool":{"reject_foreign_session":"off","foreign_session_retention_days":30}}),
                vms: HashMap::from([(
                    "vm".into(),
                    Arc::new(VmRuntimeRecord {
                        vm_id: "vm".into(),
                        node_key: "claude_vm:vm".into(),
                        account_id: Some("a".into()),
                        schedulable: true,
                        dataplane: "http_mock".into(),
                        proxy_url: Some(format!("http://{addr}")),
                        ..Default::default()
                    }),
                )]),
                ..Default::default()
            });
            FailoverRunner::new(
                engine,
                auth,
                fleet.clone(),
                logs.clone(),
                Arc::new(NoopPreDispatchGate),
                Arc::new(CragUdsClient::new(
                    PathBuf::from("/unused"),
                    fleet,
                    Arc::new(AllowAllLicense),
                )),
                Arc::new(ApiDirectClient::default()),
            )
        };
        let request = |sid: Option<&str>, owner: &str, history: bool, stream: bool| {
            let mut headers = HeaderMap::new();
            if let Some(id) = sid {
                headers.insert(
                    "x-claude-code-session-id",
                    HeaderValue::from_str(id).unwrap(),
                );
            }
            let mut messages = vec![json!({"role":"user","content":"hello"})];
            if history {
                messages.extend([
                    json!({"role":"assistant","content":"OK"}),
                    json!({"role":"user","content":"next"}),
                ]);
            }
            UnifiedRequestContext {
                request_id: uuid::Uuid::new_v4().to_string().into(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".into(),
                path: "/v1/messages".into(),
                headers,
                raw_body: Bytes::from(
                    json!({
                        "model":"claude-haiku-4-5-20251001", "max_tokens":64,
                        "stream":stream, "messages":messages
                    })
                    .to_string(),
                ),
                api_key: ApiKeyAuthRecord {
                    id: if history { "k2" } else { "k1" }.into(),
                    owner_id: Some(owner.into()),
                    ..managed_all_key()
                },
                client_ip: None,
                device_id: None,
            }
        };
        let sid = Some("11111111-2222-4333-8444-555555555555");
        let unknown = || request(sid, "u", true, false);
        let enforcing = setup("enforce", store.clone());
        let UnifiedExecutionOutcome::Immediate(blocked) =
            enforcing.execute_unified(unknown()).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(blocked.status, 400);
        assert_eq!(blocked.headers["x-should-retry"], "false");
        assert_eq!(
            serde_json::from_slice::<Value>(&blocked.body).unwrap()["error"]["code"],
            "foreign_session_rejected"
        );
        assert!(logs.attempts.lock().unwrap().is_empty());
        assert_eq!(enforcing.engine().health().active_leases, 0);

        let observe = setup("observe", store.clone());
        assert!(
            matches!(observe.execute_unified(unknown()).await.unwrap(), UnifiedExecutionOutcome::Immediate(r) if r.status == 200)
        );
        assert!(logs.usage.lock().unwrap().iter().any(|r| {
            r.intercept
                .as_deref()
                .is_some_and(|i| i.contains("unknown_history"))
        }));
        assert!(store.0.lock().unwrap().is_empty());
        assert!(
            matches!(enforcing.execute_unified(unknown()).await.unwrap(), UnifiedExecutionOutcome::Immediate(r) if r.status == 400)
        );
        let unavailable = setup("enforce", Arc::new(NoopAuthStore));
        assert!(
            matches!(unavailable.execute_unified(unknown()).await.unwrap(), UnifiedExecutionOutcome::Immediate(r) if r.status == 503)
        );

        for (id, stream) in [(sid, true), (None, false)] {
            match observe
                .execute_unified(request(id, "u", false, stream))
                .await
                .unwrap()
            {
                UnifiedExecutionOutcome::Stream(mut s) if stream => {
                    while s.body_rx.recv().await.is_some() {}
                }
                UnifiedExecutionOutcome::Immediate(r) if !stream => assert_eq!(r.status, 200),
                other => panic!("{other:?}"),
            }
            assert!(
                matches!(enforcing.execute_unified(request(id,"u",true,false)).await.unwrap(), UnifiedExecutionOutcome::Immediate(r) if r.status == 200)
            );
            assert!(
                matches!(enforcing.execute_unified(request(id,"another",true,false)).await.unwrap(), UnifiedExecutionOutcome::Immediate(r) if r.status == 400)
            );
        }
        assert_eq!(store.0.lock().unwrap().len(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn pinned_diagnostic_request_returns_pinned_vm_error_without_failover_to_other_vm() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        async fn spawn_counting_upstream(
            status: StatusCode,
            extra_headers: Vec<(&'static str, &'static str)>,
            body_bytes: &'static [u8],
        ) -> (SocketAddr, Arc<AtomicUsize>, JoinHandle<()>) {
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_srv = Arc::clone(&hits);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let hdrs = extra_headers.clone();
                    let hits_conn = Arc::clone(&hits_srv);
                    tokio::spawn(async move {
                        let _ = hyper_http1::Builder::new()
                            .serve_connection(
                                TokioIo::new(stream),
                                service_fn(move |_req: Request<Incoming>| {
                                    hits_conn.fetch_add(1, Ordering::SeqCst);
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
            (addr, hits, handle)
        }

        #[derive(Default)]
        struct FullRecordingLogSink {
            usage: std::sync::Mutex<Vec<UsageLogRow>>,
            attempts: std::sync::Mutex<Vec<RequestAttemptRow>>,
        }

        #[async_trait]
        impl LogSink for FullRecordingLogSink {
            fn enqueue_usage(&self, row: UsageLogRow) {
                self.usage.lock().unwrap().push(row);
            }
            fn enqueue_attempt(&self, row: RequestAttemptRow) {
                self.attempts.lock().unwrap().push(row);
            }
            fn enqueue_debug(&self, _row: RequestDebugRow) {}
            fn mark_inflight(&self, _request_id: &str, _meta: &InflightMeta) {}
            fn clear_inflight(&self, _request_id: &str) {}
            async fn drain(&self, _timeout: std::time::Duration) -> Result<DrainStats, StoreError> {
                Ok(DrainStats::default())
            }
        }

        let org_disabled_body: &'static [u8] = br#"{"type":"error","error":{"type":"invalid_request_error","message":"This organization has been disabled. An organization admin can appeal at https://console.anthropic.com/appeal (Reference: TS-01a2607f-8aaa-7103-8541-fae30178ec7a)"}}"#;
        let (bad_addr, bad_hits, srv_bad) = spawn_counting_upstream(
            StatusCode::BAD_REQUEST,
            vec![("content-type", "application/json")],
            org_disabled_body,
        )
        .await;
        let (good_addr, good_hits, srv_good) = spawn_counting_upstream(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            CLAUDE_OK,
        )
        .await;

        let build_env = || {
            let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
            engine.bootstrap(BootstrapRequest {
                controller_epoch: CompactString::const_new("ep-pin-diag"),
                role: Role::Leader,
                config_version: Some(1),
                config_snapshot: ConfigSnapshot {
                    config_version: 1,
                    nodes: vec![make_claude_node("vm-10", 10), make_claude_node("vm-35", 1)],
                    pools: vec![PoolConfig {
                        id: CompactString::const_new("__virtual_claude__"),
                        provider_scope: scheduler_proto::ProviderScope::Anthropic,
                        queue_wait_ms: 0,
                        members: vec![
                            make_claude_member("vm-10", 1),
                            make_claude_member("vm-35", 2),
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
                credential_health_states: vec![],
            });
            let mut fleet = TestFleet {
                routing_raw: json!({
                    "failover": {
                        "max_account_switches": 3,
                        "max_total_attempts": 4,
                        "max_same_account_retries": 0,
                    }
                }),
                ..Default::default()
            };
            fleet.vms.insert(
                "vm-10".to_owned(),
                Arc::new(VmRuntimeRecord {
                    vm_id: CompactString::const_new("vm-10"),
                    node_key: CompactString::const_new("claude_vm:vm-10"),
                    dataplane: CompactString::const_new("http_mock"),
                    account_id: Some(CompactString::const_new("acc-vm-10")),
                    proxy_url: Some(format!("http://{bad_addr}")),
                    schedulable: true,
                    ..Default::default()
                }),
            );
            fleet.vms.insert(
                "vm-35".to_owned(),
                Arc::new(VmRuntimeRecord {
                    vm_id: CompactString::const_new("vm-35"),
                    node_key: CompactString::const_new("claude_vm:vm-35"),
                    dataplane: CompactString::const_new("http_mock"),
                    account_id: Some(CompactString::const_new("acc-vm-35")),
                    proxy_url: Some(format!("http://{good_addr}")),
                    schedulable: true,
                    ..Default::default()
                }),
            );
            let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
            let log_sink = Arc::new(FullRecordingLogSink::default());
            let runner = FailoverRunner::new(
                Arc::clone(&engine),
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
            (engine, runner, log_sink)
        };

        let master_key = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            rate_multiplier: 1.0,
            ..Default::default()
        };

        // 1. Pinned diagnostic (`x-kin-vm: vm-10`, matching production `kin-console-test/1.0`)
        //    must return vm-10's 400 error directly for both stream=true and stream=false,
        //    with ZERO failover hits to healthy vm-35.
        for (idx, stream) in [(1, true), (2, false)] {
            bad_hits.store(0, Ordering::SeqCst);
            good_hits.store(0, Ordering::SeqCst);
            let (engine, runner, log_sink) = build_env();
            let mut headers = HeaderMap::new();
            headers.insert("x-kin-vm", HeaderValue::from_static("vm-10"));
            headers.insert(
                "user-agent",
                HeaderValue::from_static("kin-console-test/1.0"),
            );
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-haiku-4-5-20251001",
                    "max_tokens": 32,
                    "stream": stream,
                    "messages": [{ "role": "user", "content": "hello" }]
                }))
                .unwrap(),
            );
            let out = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::from(format!("req_pin_diag_{idx}")),
                    endpoint_kind: InboundEndpointKind::AnthropicMessages,
                    method: "POST".to_owned(),
                    path: "/v1/messages".to_owned(),
                    headers,
                    raw_body: body,
                    api_key: master_key.clone(),
                    client_ip: Some(CompactString::const_new("127.0.0.1")),
                    device_id: None,
                })
                .await
                .unwrap();

            let UnifiedExecutionOutcome::Immediate(resp) = out else {
                panic!(
                    "pinned diagnostic (stream={stream}) must return vm-10 error immediately, not stream 200 from another VM"
                );
            };
            assert_eq!(resp.status, StatusCode::BAD_REQUEST);
            let resp_text = String::from_utf8_lossy(&resp.body);
            assert!(
                resp_text.contains("This organization has been disabled"),
                "expected vm-10 error body, got: {resp_text}"
            );
            assert_eq!(bad_hits.load(Ordering::SeqCst), 1, "vm-10 must be hit once");
            assert_eq!(
                good_hits.load(Ordering::SeqCst),
                0,
                "healthy vm-35 must NEVER be hit for pinned vm-10 diagnostic (stream={stream})"
            );
            assert_eq!(engine.health().active_leases, 0);

            let attempts = log_sink.attempts.lock().unwrap();
            assert_eq!(attempts.len(), 1);
            assert_eq!(attempts[0].vm_id.as_deref(), Some("vm-10"));
            assert_eq!(attempts[0].action.as_deref(), Some("stop"));
            assert_eq!(attempts[0].upstream_status, Some(400));
            assert_eq!(
                attempts[0].error_code.as_deref(),
                Some("organization_disabled")
            );
            let usage = log_sink.usage.lock().unwrap();
            assert_eq!(
                usage.len(),
                1,
                "terminal pre-commit 400 must enqueue a UsageLogRow (stream={stream})"
            );
            assert_eq!(usage[0].status, Some(400));
            assert_eq!(usage[0].vm_id.as_deref(), Some("vm-10"));
            assert_eq!(
                usage[0].error_code.as_deref(),
                Some("organization_disabled")
            );
        }

        // 2. Counterexample: normal unpinned request still fails over from vm-10 (400) to vm-35 (200).
        bad_hits.store(0, Ordering::SeqCst);
        good_hits.store(0, Ordering::SeqCst);
        let (_engine, runner, _log_sink) = build_env();
        let body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-haiku-4-5-20251001",
                "max_tokens": 32,
                "stream": true,
                "messages": [{ "role": "user", "content": "hello" }]
            }))
            .unwrap(),
        );
        let out_normal = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_unpinned_failover"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: body,
                api_key: master_key,
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(stream_resp) = out_normal else {
            panic!("unpinned request must still fail over to healthy vm-35");
        };
        assert_eq!(stream_resp.status, StatusCode::OK);
        assert_eq!(
            stream_resp.selected_node.as_deref(),
            Some("claude_vm:vm-35")
        );
        assert_eq!(bad_hits.load(Ordering::SeqCst), 1);
        assert_eq!(good_hits.load(Ordering::SeqCst), 1);

        srv_bad.abort();
        srv_good.abort();
    }

    impl TestFleet {
        fn add_codex_vm(&mut self, id: &str, account: &str, addr: SocketAddr) {
            self.vms.insert(
                id.to_owned(),
                Arc::new(VmRuntimeRecord {
                    vm_id: id.into(),
                    node_key: format!("codex_vm:{id}").into(),
                    status: "active".into(),
                    schedulable: true,
                    proxy_ready: true,
                    account_id: Some(account.into()),
                    owner_id: Some("tenant-a".into()),
                    dataplane: "http_mock".into(),
                    proxy_url: Some(format!("http://{addr}")),
                    ..Default::default()
                }),
            );
        }
    }

    fn codex_request(streaming: bool) -> UnifiedRequestContext {
        UnifiedRequestContext {
            request_id: "overload-test".into(),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                json!({"model":"gpt-5.4", "input":"hello", "stream":streaming}).to_string(),
            ),
            api_key: managed_all_key(),
            client_ip: None,
            device_id: None,
        }
    }

    // All data events in one invocation travel in the same HTTP body frame.
    macro_rules! sse_chunk {
        ($($payload:literal),+ $(,)?) => {
            concat!($("data: ", $payload, "\n\n"),+).as_bytes()
        };
    }

    const CREATED: &[u8] =
        sse_chunk!(r#"{"type":"response.created","response":{"id":"resp_first"}}"#);
    const PROGRESS: &[u8] = sse_chunk!(r#"{"type":"response.in_progress"}"#);
    const OVERLOADED: &[u8] = sse_chunk!(
        r#"{"type":"response.failed","response":{"error":{"code":"server_is_overloaded"}}}"#
    );
    const COMPLETED: &[u8] =
        sse_chunk!(r#"{"type":"response.completed","response":{"status":"completed"}}"#);
    const UNSUPPORTED_FILE: &[u8] = sse_chunk!(
        r#"{"type":"response.failed","sequence_number":0,"response":{"id":"resp_file","object":"response","status":"failed","error":{"code":"unsupported_file","message":"The file type you uploaded is not supported. Supported extensions: art, bat, ..."}}}"#
    );

    #[tokio::test]
    async fn codex_response_failed_only_bans_the_slot_for_server_faults() {
        const TEXT: &[u8] =
            sse_chunk!(r#"{"type":"response.output_text.delta","delta":"partial"}"#);
        const SERVER: &[u8] = sse_chunk!(
            r#"{"type":"response.failed","response":{"error":{"code":"server_error","message":"The file type you uploaded is not supported. Supported extensions: art, bat, ..."}}}"#
        );
        const INVALID: &[u8] = sse_chunk!(
            r#"{"type":"response.failed","response":{"error":{"type":"invalid_request_error","code":"bad_field","message":"Bad input"}}}"#
        );
        const STATUS: &[u8] =
            sse_chunk!(r#"{"type":"error","status":422,"error":{"message":"Invalid content"}}"#);
        const CODE: &[u8] = sse_chunk!(
            r#"{"type":"response.failed","response":{"error":{"code":"invalid_value","message":"Bad file"}}}"#
        );
        for (failure, message) in [
            // Same text, different upstream codes. Only the server fault should ban the slot.
            (SERVER, "Supported extensions: art, bat"),
            (UNSUPPORTED_FILE, "Supported extensions: art, bat"),
            (INVALID, "Bad input"),
            (CODE, "Bad file"),
            (STATUS, "Invalid content"),
        ] {
            let (addr, server) = spawn_chunked_upstream(
                StatusCode::OK,
                vec![("content-type", "text/event-stream")],
                [TEXT, failure],
            )
            .await;
            let mut fleet = TestFleet::default();
            fleet.add_codex_vm("cvm-1", "acct-test", addr);
            let sink = Arc::new(RecordingLogSink::default());
            let (engine, runner) = build_runner_with_log_sink(Arc::new(fleet), sink.clone());
            let mut request = codex_request(true);
            if failure == CODE {
                request.endpoint_kind = InboundEndpointKind::OpenAiResponsesWs;
                request.raw_body = Bytes::from_static(
                    br#"{"type":"response.create","model":"gpt-5.4","input":"hello"}"#,
                );
            }
            let (status, body) = run_codex_request(&runner, request).await;
            server.abort();
            assert_eq!(status, StatusCode::OK);
            assert!(body.contains("response.failed"), "{body}");
            if failure == UNSUPPORTED_FILE {
                assert!(body.contains(r#""code":"unsupported_file""#), "{body}");
            }
            assert!(body.contains(message), "{body}");
            assert_eq!(sink.attempts.lock().unwrap().len(), 1);
            assert_eq!(engine.health().active_leases, 0);
            let node = "codex_vm:cvm-1";
            if failure == SERVER {
                assert_eq!(
                    engine.transient_ban_snapshot(node).1,
                    Some(scheduler_proto::TransientBanCause::Server5xx)
                );
            } else {
                assert_eq!(
                    engine.transient_ban_snapshot(node),
                    (0, None, None),
                    "{body}"
                );
                assert_eq!(engine.node_health_snapshot(node), (0, 0, false, 0));
            }
        }
    }

    #[tokio::test]
    async fn codex_overload_tags_the_actual_http_or_stream_attempt_once() {
        const HTTP: &[u8] = br#"{"error":{"code":"server_is_overloaded"}}"#;
        const AFTER_TEXT: &[u8] = sse_chunk!(
            r#"{"type":"response.output_text.delta","delta":"hello","output_index":0,"content_index":0}"#,
            r#"{"type":"response.failed","response":{"error":{"code":"server_is_overloaded"}}}"#,
        );
        for (status, body, streaming, committed, logging) in [
            (503, HTTP, false, false, true),
            (503, HTTP, false, false, false),
            (200, OVERLOADED, false, false, true),
            (200, OVERLOADED, true, false, false),
            (200, AFTER_TEXT, true, true, true),
            (200, AFTER_TEXT, true, true, false),
        ] {
            let (addr, server) = spawn_static_upstream(
                StatusCode::from_u16(status).unwrap(),
                vec![
                    (
                        "content-type",
                        if status == 200 {
                            "text/event-stream"
                        } else {
                            "application/json"
                        },
                    ),
                    ("x-kin-upstream-sent", "1"),
                ],
                body,
            )
            .await;
            let mut fleet = TestFleet {
                routing_raw: json!({
                    "logging": {"mode": if logging {"normal"} else {"off"}},
                    "notify": {"enabled": true, "events": {"account_upstream_error_burst": true}},
                    "failover": {"max_total_attempts": 1, "max_same_account_retries": 0}
                }),
                ..Default::default()
            };
            fleet.add_codex_vm("cvm-1", "acct-test", addr);
            let sink = Arc::new(RecordingLogSink::default());
            let (_engine, runner) = build_runner_with_log_sink(Arc::new(fleet), sink.clone());
            let outcome = runner
                .execute_unified(codex_request(streaming))
                .await
                .unwrap();
            match outcome {
                UnifiedExecutionOutcome::Stream(mut response) => {
                    assert!(committed);
                    while response.body_rx.recv().await.is_some() {}
                }
                UnifiedExecutionOutcome::Immediate(response) => {
                    assert!(!committed, "{:?}", response.body)
                }
                _ => panic!("expected Rust dispatch"),
            }
            server.abort();
            let rows = sink.attempts.lock().unwrap();
            assert_eq!(
                rows.len(),
                1,
                "status={status}, stream={streaming}, committed={committed}, logging={logging}"
            );
            let row = &rows[0];
            assert_eq!(
                row.error_scope.as_deref(),
                Some("codex_upstream_overload"),
                "{row:?}"
            );
            assert_eq!(row.attempt_no, 1);
            assert_eq!(row.upstream_status, Some(i32::from(status)));
            assert_eq!(row.downstream_committed, Some(i32::from(committed)));
            let details: Value =
                serde_json::from_str(row.error_details_json.as_deref().unwrap()).unwrap();
            assert_eq!(details["upstream_code"], "server_is_overloaded");
            // JSON.stringify(['openai', 'tenant-a', 'openai:acct-test']) in the Node PG fixture.
            assert_eq!(
                details["overload_account"],
                "8f6b8815dd3ba0cc7affa4296913a539bd43ac7a6ef4e230c7a5d907931e5044"
            );
            if logging {
                assert_eq!(row.account_id.as_deref(), Some("acct-test"));
            } else {
                assert!(sink.usage.lock().unwrap().is_empty());
                assert_eq!(
                    row.account_id.as_deref(),
                    details["overload_account"].as_str()
                );
                assert!(details.get("upstream_body").is_none());
            }
        }
    }

    async fn run_codex_with_backup<const N: usize>(
        chunks: [&'static [u8]; N],
    ) -> (StatusCode, String, Vec<RequestAttemptRow>) {
        run_codex_with_backup_mode(chunks, true).await
    }

    async fn run_codex_with_backup_mode<const N: usize>(
        chunks: [&'static [u8]; N],
        streaming: bool,
    ) -> (StatusCode, String, Vec<RequestAttemptRow>) {
        // Separate HTTP body frames exercise the read boundary without timing sleeps.
        let headers = vec![("content-type", "text/event-stream")];
        let (first, first_server) =
            spawn_chunked_upstream(StatusCode::OK, headers.clone(), chunks).await;
        let (second, second_server) = spawn_chunked_upstream(
            StatusCode::OK,
            headers,
            [
                sse_chunk!(r#"{"type":"response.created","response":{"id":"resp_second"}}"#),
                sse_chunk!(r#"{"type":"response.output_text.delta","delta":"recovered"}"#),
                COMPLETED,
            ],
        )
        .await;
        let mut fleet = TestFleet {
            routing_raw: json!({"failover": {"max_account_switches": 1, "max_total_attempts": 2}}),
            ..Default::default()
        };
        fleet.add_codex_vm("cvm-1", "acct-primary", first);
        fleet.add_codex_vm("cvm-2", "acct-backup", second);
        let sink = Arc::new(RecordingLogSink::default());
        let (engine, runner) = build_runner_with_log_sink(Arc::new(fleet), sink.clone());
        let mut config = engine.config_snapshot().raw.clone();
        let primary = config
            .nodes
            .iter()
            .find(|n| n.node_key == "codex_vm:cvm-1")
            .unwrap();
        config.nodes.push(BackendNodeConfig {
            node_key: "codex_vm:cvm-2".into(),
            node_id: "cvm-2".into(),
            weight_tier: 1,
            ..primary.clone()
        });
        let pool = config
            .pools
            .iter_mut()
            .find(|p| p.id == "__virtual_codex__")
            .unwrap();
        pool.slot_switch_enqueue_buffer_ms = 0;
        pool.members.push(PoolMemberConfig {
            node_key: "codex_vm:cvm-2".into(),
            node_id: "cvm-2".into(),
            member_order: 2,
            ..pool.members[0].clone()
        });
        let sync = engine.sync_config(scheduler_proto::ConfigSyncRequest {
            config_version: 2,
            config_snapshot: config,
        });
        assert!(sync.applied);

        let (status, body) = run_codex_request(&runner, codex_request(streaming)).await;
        first_server.abort();
        second_server.abort();
        assert_eq!(engine.health().active_leases, 0);
        let attempts = std::mem::take(&mut *sink.attempts.lock().unwrap());
        (status, body, attempts)
    }

    async fn run_codex_request(
        runner: &FailoverRunner,
        request: UnifiedRequestContext,
    ) -> (StatusCode, String) {
        let outcome = runner.execute_unified(request).await.unwrap();
        match outcome {
            UnifiedExecutionOutcome::Stream(mut response) => {
                let mut bytes = Vec::new();
                while let Some(chunk) = response.body_rx.recv().await {
                    bytes.extend_from_slice(&chunk);
                }
                (response.status, String::from_utf8(bytes).unwrap())
            }
            UnifiedExecutionOutcome::Immediate(response) => (
                response.status,
                String::from_utf8(response.body.to_vec()).unwrap(),
            ),
            other => panic!("expected Rust dispatch, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn codex_split_overload_switches_before_output() {
        // Also cover in_progress as the first frame and a final error flushed at EOF.
        for chunks in [
            [CREATED, PROGRESS, OVERLOADED],
            [
                b": ping\n\n",
                b": ping\n\n",
                sse_chunk!(
                    r#"{"type":"response.created","response":{"id":"resp_first"}}"#,
                    r#"{"type":"response.failed","response":{"error":{"code":"server_is_overloaded"}}}"#,
                ),
            ],
            [
                CREATED,
                sse_chunk!(r#"{"type":"response.keepalive"}"#),
                OVERLOADED,
            ],
            [CREATED, b"event: ping\ndata: {}\n\n", OVERLOADED],
            [
                CREATED,
                PROGRESS,
                sse_chunk!(
                    r#"{"type":"response.completed","response":{"status":"failed","error":{"code":"server_is_overloaded"}}}"#
                ),
            ],
            [
                PROGRESS,
                b": ping\n\n",
                OVERLOADED.strip_suffix(b"\n\n").unwrap(),
            ],
        ] {
            let (status, body, rows) = run_codex_with_backup(chunks).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(rows.len(), 2, "{body}");
            assert_eq!(rows[0].vm_id.as_deref(), Some("cvm-1"));
            assert_eq!(rows[0].upstream_status, Some(200));
            assert_eq!(rows[0].downstream_committed, Some(0));
            assert_eq!(rows[0].error_code.as_deref(), Some("server_is_overloaded"));
            assert_eq!(rows[0].action.as_deref(), Some("switch"));
            assert_eq!(rows[1].vm_id.as_deref(), Some("cvm-2"));
            assert_eq!(rows[1].action.as_deref(), Some("complete"));
            let first = body
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap();
            let first: Value = serde_json::from_str(first).unwrap();
            assert_eq!(first["type"], "response.created");
            assert_eq!(first["sequence_number"], 0);
            assert_eq!(first["response"]["id"], "resp_second");
            assert!(body.contains("recovered") && body.contains("response.completed"));
            assert!(!body.contains("resp_first") && !body.contains("response.failed"));
        }
    }

    #[tokio::test]
    async fn codex_single_slot_overload_retries_same_slot_with_default_node_cap() {
        use http_body_util::Full;
        use std::sync::atomic::{AtomicUsize, Ordering};

        async fn spawn_counted_overload_upstream(
            fail_first_n: usize,
        ) -> (SocketAddr, Arc<AtomicUsize>, JoinHandle<()>) {
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_srv = Arc::clone(&hits);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let hits_conn = Arc::clone(&hits_srv);
                    tokio::spawn(async move {
                        let _ = hyper_http1::Builder::new()
                            .serve_connection(
                                TokioIo::new(stream),
                                service_fn(move |_req: Request<Incoming>| {
                                    let hits_req = Arc::clone(&hits_conn);
                                    async move {
                                        let hit = hits_req.fetch_add(1, Ordering::SeqCst) + 1;
                                        if hit <= fail_first_n {
                                            let body: BoxBody<Bytes, Infallible> = BodyExt::boxed(
                                                Full::new(Bytes::from_static(
                                                    br#"{"error":{"code":"server_is_overloaded","message":"overloaded"}}"#,
                                                )),
                                            );
                                            Ok::<_, Infallible>(
                                                Response::builder()
                                                    .status(StatusCode::SERVICE_UNAVAILABLE)
                                                    .header("content-type", "application/json")
                                                    .body(body)
                                                    .unwrap(),
                                            )
                                        } else {
                                            let frames = futures_util::stream::iter(
                                                [
                                                    sse_chunk!(r#"{"type":"response.created","response":{"id":"resp_recovered"}}"#),
                                                    sse_chunk!(r#"{"type":"response.output_text.delta","delta":"recovered"}"#),
                                                    COMPLETED,
                                                ]
                                                .map(|bytes| {
                                                    Ok::<_, Infallible>(Frame::data(
                                                        Bytes::from_static(bytes),
                                                    ))
                                                }),
                                            );
                                            let body: BoxBody<Bytes, Infallible> =
                                                BodyExt::boxed(StreamBody::new(frames));
                                            Ok::<_, Infallible>(
                                                Response::builder()
                                                    .status(StatusCode::OK)
                                                    .header("content-type", "text/event-stream")
                                                    .body(body)
                                                    .unwrap(),
                                            )
                                        }
                                    }
                                }),
                            )
                            .await;
                    });
                }
            });
            (addr, hits, handle)
        }

        // 1. Single-node pool with real default `effective_node_cap = 4`: two transient 503
        //    overloads retry same-slot and recover on the 3rd attempt.
        {
            let (addr, hits, server) = spawn_counted_overload_upstream(2).await;
            let mut fleet = TestFleet {
                routing_raw: json!({
                    "failover": {
                        "max_same_account_retries": 3,
                        "same_account_retry_delay_ms": 1
                    }
                }),
                ..Default::default()
            };
            fleet.add_codex_vm("cvm-1", "acct-only", addr);
            let sink = Arc::new(RecordingLogSink::default());
            let (engine, runner) = build_runner_with_log_sink(Arc::new(fleet), sink.clone());
            let outcome = runner.execute_unified(codex_request(true)).await.unwrap();
            let UnifiedExecutionOutcome::Stream(mut resp) = outcome else {
                panic!("expected single-slot Codex overload to recover via same-slot retry");
            };
            assert_eq!(resp.status, StatusCode::OK);
            let mut body = Vec::new();
            while let Some(chunk) = resp.body_rx.recv().await {
                body.extend_from_slice(&chunk);
            }
            let body_str = String::from_utf8(body).unwrap();
            assert!(body_str.contains("recovered") && body_str.contains("response.completed"));
            assert_eq!(hits.load(Ordering::SeqCst), 3);
            let rows = sink.attempts.lock().unwrap();
            assert_eq!(rows.len(), 3, "{rows:?}");
            assert_eq!(rows[0].action.as_deref(), Some("retry_same_slot"));
            assert_eq!(rows[1].action.as_deref(), Some("retry_same_slot"));
            assert_eq!(rows[2].action.as_deref(), Some("complete"));
            server.abort();
            assert_eq!(engine.health().active_leases, 0);
        }

        // 2. Persistent 503 overload on a single-node pool terminates cleanly after 2 retries (3 hits).
        {
            let (addr, hits, server) = spawn_counted_overload_upstream(10).await;
            let mut fleet = TestFleet {
                routing_raw: json!({
                    "failover": {
                        "max_same_account_retries": 3,
                        "same_account_retry_delay_ms": 1
                    }
                }),
                ..Default::default()
            };
            fleet.add_codex_vm("cvm-1", "acct-only", addr);
            let sink = Arc::new(RecordingLogSink::default());
            let (engine, runner) = build_runner_with_log_sink(Arc::new(fleet), sink.clone());
            let outcome = runner.execute_unified(codex_request(true)).await.unwrap();
            let UnifiedExecutionOutcome::Immediate(resp) = outcome else {
                panic!("expected persistent single-slot overload to terminate with 429");
            };
            assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS);
            assert!(String::from_utf8_lossy(&resp.body).contains("号池负载过高，稍后再试"));
            assert_eq!(hits.load(Ordering::SeqCst), 3);
            let rows = sink.attempts.lock().unwrap();
            assert_eq!(rows.len(), 3, "{rows:?}");
            assert_eq!(rows[0].action.as_deref(), Some("retry_same_slot"));
            assert_eq!(rows[1].action.as_deref(), Some("retry_same_slot"));
            assert_eq!(rows[2].action.as_deref(), Some("stop"));
            server.abort();
            assert_eq!(engine.health().active_leases, 0);
        }

        // 3. Small 2-node pool (`distinct_nodes_count = 2 < default effective_node_cap = 4`)
        //    under pool-wide overload: switches cvm-1 -> cvm-2 immediately, then retries cvm-2
        //    same-slot and recovers instead of failing with 503.
        {
            let (first_addr, first_hits, first_server) = spawn_counted_overload_upstream(10).await;
            let (second_addr, second_hits, second_server) =
                spawn_counted_overload_upstream(1).await;
            let mut fleet = TestFleet {
                routing_raw: json!({
                    "failover": {
                        "max_same_account_retries": 3,
                        "same_account_retry_delay_ms": 1
                    }
                }),
                ..Default::default()
            };
            fleet.add_codex_vm("cvm-1", "acct-primary", first_addr);
            fleet.add_codex_vm("cvm-2", "acct-backup", second_addr);
            let sink = Arc::new(RecordingLogSink::default());
            let (engine, runner) = build_runner_with_log_sink(Arc::new(fleet), sink.clone());
            let mut config = engine.config_snapshot().raw.clone();
            let primary = config
                .nodes
                .iter()
                .find(|n| n.node_key == "codex_vm:cvm-1")
                .unwrap();
            config.nodes.push(BackendNodeConfig {
                node_key: "codex_vm:cvm-2".into(),
                node_id: "cvm-2".into(),
                weight_tier: 1,
                ..primary.clone()
            });
            let pool = config
                .pools
                .iter_mut()
                .find(|p| p.id == "__virtual_codex__")
                .unwrap();
            pool.slot_switch_enqueue_buffer_ms = 0;
            pool.members.push(PoolMemberConfig {
                node_key: "codex_vm:cvm-2".into(),
                node_id: "cvm-2".into(),
                member_order: 2,
                ..pool.members[0].clone()
            });
            assert!(
                engine
                    .sync_config(scheduler_proto::ConfigSyncRequest {
                        config_version: 2,
                        config_snapshot: config,
                    })
                    .applied
            );
            let outcome = runner.execute_unified(codex_request(true)).await.unwrap();
            let UnifiedExecutionOutcome::Stream(mut resp) = outcome else {
                panic!(
                    "expected 2-node pool-wide overload to recover via same-slot retry on last candidate"
                );
            };
            assert_eq!(resp.status, StatusCode::OK);
            let mut body = Vec::new();
            while let Some(chunk) = resp.body_rx.recv().await {
                body.extend_from_slice(&chunk);
            }
            let body_str = String::from_utf8(body).unwrap();
            assert!(body_str.contains("recovered") && body_str.contains("response.completed"));
            assert_eq!(first_hits.load(Ordering::SeqCst), 1);
            assert_eq!(second_hits.load(Ordering::SeqCst), 2);
            let rows = sink.attempts.lock().unwrap();
            assert_eq!(rows.len(), 3, "{rows:?}");
            assert_eq!(rows[0].vm_id.as_deref(), Some("cvm-1"));
            assert_eq!(rows[0].action.as_deref(), Some("switch"));
            assert_eq!(rows[1].vm_id.as_deref(), Some("cvm-2"));
            assert_eq!(rows[1].action.as_deref(), Some("retry_same_slot"));
            assert_eq!(rows[2].vm_id.as_deref(), Some("cvm-2"));
            assert_eq!(rows[2].action.as_deref(), Some("complete"));
            first_server.abort();
            second_server.abort();
            assert_eq!(engine.health().active_leases, 0);
        }
    }

    #[tokio::test]
    async fn codex_split_overload_never_replays_output() {
        const TEXT: &[u8] =
            sse_chunk!(r#"{"type":"response.output_text.delta","delta":"partial"}"#);
        const FAST_TEXT: &[u8] =
            b"event: response.output_text.delta\ndata: {\"delta\":\"fast-path\"}\n\n";
        const REASONING: &[u8] =
            sse_chunk!(r#"{"type":"response.reasoning_summary_text.delta","delta":"thinking"}"#);
        const TOOL: &[u8] = sse_chunk!(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","name":"lookup","call_id":"call_first"}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{}"}"#,
        );

        for (event, marker) in [
            (TEXT, "partial"),
            (FAST_TEXT, "fast-path"),
            (REASONING, "thinking"),
            (TOOL, "call_first"),
        ] {
            let (status, body, rows) = run_codex_with_backup([CREATED, event, OVERLOADED]).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(rows.len(), 1, "{body}");
            assert_eq!(rows[0].downstream_committed, Some(1));
            assert_eq!(rows[0].action.as_deref(), Some("stop"));
            assert!(
                body.contains(marker) && body.contains("response.failed"),
                "{body}"
            );
            assert!(!body.contains("resp_second"));
        }
    }

    #[tokio::test]
    async fn codex_hosted_tool_progress_prevents_replay_even_with_same_chunk_failure() {
        const SEARCH: &[u8] = sse_chunk!(r#"{"type":"response.web_search_call.in_progress"}"#);
        const IMAGE_THEN_FAILURE: &[u8] = sse_chunk!(
            r#"{"type":"response.image_generation_call.in_progress"}"#,
            r#"{"type":"response.failed","response":{"error":{"code":"server_is_overloaded"}}}"#,
        );
        const SEARCH_ITEM: &[u8] = sse_chunk!(
            r#"{"type":"response.output_item.added","item":{"type":"web_search_call"}}"#
        );
        const IMAGE: &[u8] = sse_chunk!(r#"{"type":"response.image_generation_call.generating"}"#);
        for chunks in [
            [SEARCH, OVERLOADED],
            [SEARCH_ITEM, OVERLOADED],
            [IMAGE, OVERLOADED],
            [CREATED, IMAGE_THEN_FAILURE],
        ] {
            let (status, body, rows) = run_codex_with_backup(chunks).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(rows.len(), 1, "{body}");
            assert_eq!(rows[0].vm_id.as_deref(), Some("cvm-1"));
            assert_eq!(rows[0].downstream_committed, Some(1));
            assert_eq!(rows[0].action.as_deref(), Some("stop"));
            assert!(body.contains("response.failed"), "{body}");
            assert!(!body.contains("resp_second"), "{body}");
        }
    }

    #[tokio::test]
    async fn codex_hosted_tool_progress_keeps_the_rest_of_the_stream() {
        const IMAGE_START: &[u8] = sse_chunk!(
            r#"{"type":"response.output_item.added","item":{"type":"image_generation_call","id":"ig_1"}}"#
        );
        const IMAGE_DONE: &[u8] = sse_chunk!(
            r#"{"type":"response.output_item.done","item":{"type":"image_generation_call","id":"ig_1","status":"completed","result":"aW1hZ2U="}}"#
        );
        const SEARCH_START: &[u8] = sse_chunk!(r#"{"type":"response.web_search_call.searching"}"#);
        const SEARCH_ANSWER: &[u8] = sse_chunk!(
            r#"{"type":"response.output_item.done","item":{"type":"web_search_call"}}"#,
            r#"{"type":"response.output_text.delta","delta":"search answer"}"#,
        );

        for (start, result, marker) in [
            (IMAGE_START, IMAGE_DONE, "aW1hZ2U="),
            (SEARCH_START, SEARCH_ANSWER, "search answer"),
        ] {
            let (status, body, rows) =
                run_codex_with_backup([CREATED, start, result, COMPLETED]).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(rows.len(), 1, "{body}");
            assert_eq!(rows[0].action.as_deref(), Some("complete"));
            assert!(
                body.contains(marker) && body.contains("response.completed"),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn codex_hosted_tool_never_retries_a_broken_stream() {
        // Invalid next frame in the same chunk, or a final progress frame flushed at EOF.
        const MALFORMED: &[u8] = sse_chunk!(
            r#"{"type":"response.image_generation_call.generating"}"#,
            r#"{invalid}"#,
        );
        const TRUNCATED: &[u8] = b"data: {\"type\":\"response.web_search_call.searching\"}";
        for frame in [MALFORMED, TRUNCATED] {
            let (status, body, rows) = run_codex_with_backup([CREATED, frame]).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
            assert_eq!(rows.len(), 1, "{body}");
            assert_eq!(rows[0].action.as_deref(), Some("stop"));
        }
    }

    #[tokio::test]
    async fn codex_response_start_preserves_terminal_results() {
        const INVALID: &[u8] = sse_chunk!(
            r#"{"type":"response.failed","response":{"error":{"code":"invalid_request"}}}"#
        );
        let (status, _, rows) = run_codex_with_backup([CREATED, INVALID]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].error_code.as_deref(), Some("invalid_request"));
        assert_eq!(rows[0].downstream_committed, Some(0));
        assert_eq!(rows[0].action.as_deref(), Some("stop"));

        assert_file_error_stops_before_backup(true).await;

        let (status, body, rows) = run_codex_with_backup([CREATED, COMPLETED]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].action.as_deref(), Some("complete"));
        assert!(
            body.contains("resp_first") && body.contains("response.completed"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn codex_response_non_stream_file_error_stops_before_backup() {
        assert_file_error_stops_before_backup(false).await;
    }

    async fn assert_file_error_stops_before_backup(streaming: bool) {
        let (status, body, rows) = run_codex_with_backup_mode([UNSUPPORTED_FILE], streaming).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["error"]["code"], "unsupported_file");
        assert_eq!(
            body["error"]["message"],
            "The file type you uploaded is not supported. Supported extensions: art, bat, ..."
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].error_code.as_deref(), Some("unsupported_file"));
        assert_eq!(rows[0].action.as_deref(), Some("stop"));
    }

    #[tokio::test]
    async fn unified_pre_commit_ping_loop_enforces_total_retry_deadline_and_releases_lease() {
        use scheduler_proto::ProviderScope;
        use std::time::Duration;

        let make_claude_node = |id: &str, tier: u16| BackendNodeConfig {
            node_key: CompactString::from(format!("claude_vm:{id}")),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(id),
            provider: Provider::Anthropic,
            protocol: None,
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: tier,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        };
        let make_claude_member = |id: &str, order: i32| PoolMemberConfig {
            node_key: CompactString::from(format!("claude_vm:{id}")),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: order,
        };

        let ping_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ping_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ping_hits_srv = Arc::clone(&ping_hits);
        let ping_chunks_srv = Arc::clone(&ping_chunks);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ping_addr = listener.local_addr().unwrap();
        let ping_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let ping_hits_c = Arc::clone(&ping_hits_srv);
                let ping_chunks_c = Arc::clone(&ping_chunks_srv);
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |_req: Request<Incoming>| {
                                let ping_hits_c = Arc::clone(&ping_hits_c);
                                let ping_chunks_c = Arc::clone(&ping_chunks_c);
                                async move {
                                    ping_hits_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                    let ping_stream = futures_util::stream::unfold((), move |_| {
                                        let ping_chunks_c = Arc::clone(&ping_chunks_c);
                                        async move {
                                            tokio::time::sleep(Duration::from_millis(20)).await;
                                            ping_chunks_c
                                                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                            Some((
                                                Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                                    b"event: ping\ndata: {\"type\":\"ping\"}\n\n",
                                                ))),
                                                (),
                                            ))
                                        }
                                    });
                                    let boxed: BoxBody<Bytes, Infallible> =
                                        BodyExt::boxed(StreamBody::new(ping_stream));
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "text/event-stream")
                                            .body(boxed)
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep1"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![make_claude_node("vm-ping", 10)],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    provider_scope: ProviderScope::Anthropic,
                    enabled: true,
                    slot_switch_enqueue_buffer_ms: 1,
                    members: vec![make_claude_member("vm-ping", 1)],
                    ..Default::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
            credential_health_states: vec![],
        });

        let mut fleet = TestFleet {
            routing_raw: json!({
                "failover": {
                    "max_account_switches": 1,
                    "max_total_attempts": 1,
                    "max_same_account_retries": 0,
                    "first_byte_timeout_ms": 10000,
                    "stream_idle_timeout_ms": 10000,
                    "total_retry_deadline_ms": 120
                }
            }),
            ..Default::default()
        };
        fleet.vms.insert(
            "vm-ping".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm-ping"),
                node_key: CompactString::const_new("claude_vm:vm-ping"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("acc-vm-ping")),
                proxy_url: Some(format!("http://{ping_addr}")),
                schedulable: true,
                ..Default::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let log_sink = Arc::new(RecordingLogSink::default());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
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
        let master_key = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            rate_multiplier: 1.0,
            ..Default::default()
        };
        let body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-haiku-4-5-20251001",
                "max_tokens": 32,
                "stream": true,
                "messages": [{ "role": "user", "content": "hello" }]
            }))
            .unwrap(),
        );
        let started = std::time::Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(3),
            runner.execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_pre_commit_ping_deadline"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: body,
                api_key: master_key,
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            }),
        )
        .await
        .expect("pre-commit ping loop must obey total_retry_deadline_ms")
        .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("timed-out pre-commit ping loop must return an immediate terminal response");
        };
        let resp_body = String::from_utf8_lossy(&resp.body);
        assert!(
            resp.status.as_u16() >= 500,
            "unexpected status: {} ({resp_body})",
            resp.status
        );
        assert!(
            resp_body.contains("upstream_timeout") || resp_body.contains("deadline"),
            "expected timeout/deadline error payload, got: {resp_body}"
        );
        assert_eq!(ping_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            ping_chunks.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "expected >= 2 dripped ping chunks before deadline, got {}",
            ping_chunks.load(std::sync::atomic::Ordering::SeqCst)
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "took too long: {:?}",
            started.elapsed()
        );
        assert_eq!(
            engine.health().active_leases,
            0,
            "lease must be released when pre-commit ping deadline expires"
        );

        ping_srv.abort();
    }

    #[tokio::test]
    async fn unified_non_streaming_dripping_sse_and_error_body_enforce_total_retry_deadline() {
        use scheduler_proto::ProviderScope;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use std::time::Duration;

        let return_error_body = Arc::new(AtomicBool::new(false));
        let err_flag = Arc::clone(&return_error_body);
        let upstream_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let chunks_emitted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = Arc::clone(&upstream_hits);
        let chunks_srv = Arc::clone(&chunks_emitted);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let err_flag = Arc::clone(&err_flag);
                let hits_c = Arc::clone(&hits_srv);
                let chunks_c = Arc::clone(&chunks_srv);
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |_req: Request<Incoming>| {
                                let is_err = err_flag.load(AtomicOrdering::SeqCst);
                                let hits_c = Arc::clone(&hits_c);
                                let chunks_c = Arc::clone(&chunks_c);
                                async move {
                                    hits_c.fetch_add(1, AtomicOrdering::SeqCst);
                                    let drip_stream = futures_util::stream::unfold(0usize, move |n| {
                                        let chunks_c = Arc::clone(&chunks_c);
                                        async move {
                                            tokio::time::sleep(Duration::from_millis(25)).await;
                                            chunks_c.fetch_add(1, AtomicOrdering::SeqCst);
                                            let bytes = if is_err {
                                                Bytes::from_static(b"slow-error-byte ")
                                            } else if n == 0 {
                                                Bytes::from_static(
                                                    b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_drip\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-haiku-4-5-20251001\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
                                                )
                                            } else {
                                                Bytes::from_static(b"event: ping\ndata: {\"type\":\"ping\"}\n\n")
                                            };
                                            Some((Ok::<_, Infallible>(Frame::data(bytes)), n + 1))
                                        }
                                    });
                                    let boxed: BoxBody<Bytes, Infallible> =
                                        BodyExt::boxed(StreamBody::new(drip_stream));
                                    let builder = if is_err {
                                        Response::builder()
                                            .status(StatusCode::BAD_GATEWAY)
                                            .header("content-type", "text/plain")
                                    } else {
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "text/event-stream")
                                    };
                                    Ok::<_, Infallible>(builder.body(boxed).unwrap())
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep1"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("claude_vm:vm-drip"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-drip"),
                    provider: Provider::Anthropic,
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                }],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    provider_scope: ProviderScope::Anthropic,
                    enabled: true,
                    slot_switch_enqueue_buffer_ms: 1,
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("claude_vm:vm-drip"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-drip"),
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
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
            credential_health_states: vec![],
        });

        let mut fleet = TestFleet {
            routing_raw: json!({
                "failover": {
                    "max_account_switches": 1,
                    "max_total_attempts": 1,
                    "max_same_account_retries": 0,
                    "first_byte_timeout_ms": 10000,
                    "stream_idle_timeout_ms": 10000,
                    "total_retry_deadline_ms": 150
                }
            }),
            ..Default::default()
        };
        fleet.vms.insert(
            "vm-drip".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm-drip"),
                node_key: CompactString::const_new("claude_vm:vm-drip"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("acc-vm-drip")),
                proxy_url: Some(format!("http://{addr}")),
                schedulable: true,
                ..Default::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let log_sink = Arc::new(RecordingLogSink::default());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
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
        let master_key = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            rate_multiplier: 1.0,
            ..Default::default()
        };
        let non_stream_body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-haiku-4-5-20251001",
                "max_tokens": 32,
                "stream": false,
                "messages": [{ "role": "user", "content": "hello" }]
            }))
            .unwrap(),
        );

        // 1. Dripping SSE in non-streaming mode must enforce `total_retry_deadline_ms`.
        let t0 = std::time::Instant::now();
        let out_sse = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_non_stream_drip_sse"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: non_stream_body.clone(),
                api_key: master_key.clone(),
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            }),
        )
        .await
        .expect("non-streaming dripping SSE must obey total_retry_deadline_ms")
        .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_sse) = out_sse else {
            panic!("expected immediate response");
        };
        let sse_body_str = String::from_utf8_lossy(&resp_sse.body);
        assert!(
            resp_sse.status.as_u16() >= 500,
            "unexpected: {sse_body_str}"
        );
        assert!(
            sse_body_str.contains("upstream_timeout") || sse_body_str.contains("deadline"),
            "expected timeout/deadline error payload, got: {sse_body_str}"
        );
        assert_eq!(upstream_hits.load(AtomicOrdering::SeqCst), 1);
        assert!(
            chunks_emitted.load(AtomicOrdering::SeqCst) >= 2,
            "expected >= 2 dripped SSE chunks before timeout, got {}",
            chunks_emitted.load(AtomicOrdering::SeqCst)
        );
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert_eq!(engine.health().active_leases, 0);

        // 2. Dripping non-2xx error body must also enforce `total_retry_deadline_ms`.
        chunks_emitted.store(0, AtomicOrdering::SeqCst);
        engine.unrest(scheduler_proto::UnrestRequest {
            node_key: CompactString::const_new("claude_vm:vm-drip"),
            model_scope: None,
            permanent_only: false,
            clear_ban: true,
            credential_replaced: false,
        });
        return_error_body.store(true, AtomicOrdering::SeqCst);
        let t1 = std::time::Instant::now();
        let out_err = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_non_stream_drip_err"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: non_stream_body,
                api_key: master_key,
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            }),
        )
        .await
        .expect("dripping error body must obey total_retry_deadline_ms")
        .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_err) = out_err else {
            panic!("expected immediate response");
        };
        let err_body_str = String::from_utf8_lossy(&resp_err.body);
        assert_eq!(
            resp_err.status,
            StatusCode::GATEWAY_TIMEOUT,
            "expected 504 on dripping error body timeout, got {} ({err_body_str})",
            resp_err.status
        );
        assert!(
            err_body_str.contains("upstream_timeout") || err_body_str.contains("deadline"),
            "expected timeout/deadline error payload, got: {err_body_str}"
        );
        assert_eq!(upstream_hits.load(AtomicOrdering::SeqCst), 2);
        assert!(
            chunks_emitted.load(AtomicOrdering::SeqCst) >= 2,
            "expected >= 2 dripped error chunks before timeout, got {}",
            chunks_emitted.load(AtomicOrdering::SeqCst)
        );
        assert!(t1.elapsed() < Duration::from_secs(1));
        assert_eq!(engine.health().active_leases, 0);

        srv.abort();
    }

    #[tokio::test]
    async fn pre_commit_deadline_abandons_slot_switch_when_enqueue_buffer_cannot_fit() {
        use scheduler_proto::ProviderScope;
        use std::sync::atomic::Ordering as AtomicOrdering;
        use std::time::Duration;

        let upstream_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = Arc::clone(&upstream_hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits_c = Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |_req: Request<Incoming>| {
                                let hits_c = Arc::clone(&hits_c);
                                async move {
                                    hits_c.fetch_add(1, AtomicOrdering::SeqCst);
                                    tokio::time::sleep(Duration::from_millis(15)).await;
                                    let boxed: BoxBody<Bytes, Infallible> = BodyExt::boxed(
                                        http_body_util::Full::new(Bytes::from_static(
                                            b"{\"error\":{\"message\":\"upstream 502\"}}",
                                        )),
                                    );
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::BAD_GATEWAY)
                                            .header("content-type", "application/json")
                                            .body(boxed)
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let mk_node = |id: &str| BackendNodeConfig {
            node_key: CompactString::from(format!("claude_vm:{id}")),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(id),
            provider: Provider::Anthropic,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        };
        let mk_member = |id: &str, order: i32| PoolMemberConfig {
            node_key: CompactString::from(format!("claude_vm:{id}")),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: order,
        };

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep1"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![mk_node("vm-sw-1"), mk_node("vm-sw-2")],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    provider_scope: ProviderScope::Anthropic,
                    enabled: true,
                    slot_switch_enqueue_buffer_ms: 600,
                    members: vec![mk_member("vm-sw-1", 1), mk_member("vm-sw-2", 2)],
                    ..Default::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
            credential_health_states: vec![],
        });

        let mut fleet = TestFleet {
            routing_raw: json!({
                "failover": {
                    "max_account_switches": 2,
                    "max_total_attempts": 2,
                    "max_same_account_retries": 0,
                    "first_byte_timeout_ms": 5000,
                    "stream_idle_timeout_ms": 5000,
                    "total_retry_deadline_ms": 120
                }
            }),
            ..Default::default()
        };
        for id in ["vm-sw-1", "vm-sw-2"] {
            fleet.vms.insert(
                id.to_owned(),
                Arc::new(VmRuntimeRecord {
                    vm_id: CompactString::from(id),
                    node_key: CompactString::from(format!("claude_vm:{id}")),
                    dataplane: CompactString::const_new("http_mock"),
                    account_id: Some(CompactString::from(format!("acc-{id}"))),
                    proxy_url: Some(format!("http://{addr}")),
                    schedulable: true,
                    ..Default::default()
                }),
            );
        }
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let log_sink = Arc::new(RecordingLogSink::default());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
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
        let master_key = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            rate_multiplier: 1.0,
            ..Default::default()
        };
        let body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-haiku-4-5-20251001",
                "max_tokens": 32,
                "stream": false,
                "messages": [{ "role": "user", "content": "hello" }]
            }))
            .unwrap(),
        );

        let t0 = std::time::Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_switch_deadline_abort"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: body,
                api_key: master_key,
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            }),
        )
        .await
        .expect("switch must fail fast when remaining deadline < slot_switch_enqueue_buffer_ms")
        .unwrap();
        let elapsed = t0.elapsed();

        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected immediate response after aborted slot switch");
        };
        assert_eq!(resp.status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            upstream_hits.load(AtomicOrdering::SeqCst),
            1,
            "must not dispatch a second attempt when switch buffer cannot fit in deadline"
        );
        assert!(
            elapsed < Duration::from_millis(350),
            "slot switch slept past pre-commit deadline: {elapsed:?}"
        );
        assert_eq!(engine.health().active_leases, 0);
        let usage = log_sink.usage.lock().unwrap();
        assert_eq!(
            usage.len(),
            1,
            "terminal pre-commit 502 must enqueue a UsageLogRow instead of dropping from usage_logs"
        );
        assert_eq!(usage[0].request_id, "req_switch_deadline_abort");
        assert_eq!(usage[0].status, Some(502));
        assert!(matches!(
            usage[0].vm_id.as_deref(),
            Some("vm-sw-1" | "vm-sw-2")
        ));

        srv.abort();
    }

    #[tokio::test]
    async fn unified_non_streaming_active_sse_past_pre_commit_deadline_succeeds_and_stalled_times_out()
     {
        use scheduler_proto::ProviderScope;
        use std::sync::atomic::{AtomicU8, Ordering as AtomicOrdering};
        use std::time::Duration;

        // Mode 0: active SSE stream exceeding `total_retry_deadline_ms` (150ms) -> 200 OK.
        // Mode 1: sends 1 substantive delta then stalls on pings past `stream_idle_timeout_ms` (220ms) -> 504.
        let mode = Arc::new(AtomicU8::new(0));
        let mode_srv = Arc::clone(&mode);
        let upstream_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = Arc::clone(&upstream_hits);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mode_c = Arc::clone(&mode_srv);
                let hits_c = Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |_req: Request<Incoming>| {
                                let cur_mode = mode_c.load(AtomicOrdering::SeqCst);
                                let hits_c = Arc::clone(&hits_c);
                                async move {
                                    hits_c.fetch_add(1, AtomicOrdering::SeqCst);
                                    let sse_stream =
                                        futures_util::stream::unfold(0usize, move |step| async move {
                                            if cur_mode == 0 {
                                                // Total duration ~260ms (> 150ms pre-commit deadline),
                                                // spacing 35ms (< 220ms stream_idle_timeout_ms).
                                                let bytes = match step {
                                                    0 => {
                                                        tokio::time::sleep(Duration::from_millis(10))
                                                            .await;
                                                        Bytes::from_static(
                                                            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_long_ns\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-haiku-4-5-20251001\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
                                                        )
                                                    }
                                                    1 => {
                                                        tokio::time::sleep(Duration::from_millis(20))
                                                            .await;
                                                        Bytes::from_static(
                                                            b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                                                        )
                                                    }
                                                    2..=7 => {
                                                        tokio::time::sleep(Duration::from_millis(35))
                                                            .await;
                                                        Bytes::from_static(
                                                            b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                                                        )
                                                    }
                                                    8 => {
                                                        tokio::time::sleep(Duration::from_millis(15))
                                                            .await;
                                                        Bytes::from_static(
                                                            b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":12}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                                                        )
                                                    }
                                                    _ => return None,
                                                };
                                                Some((Ok::<_, Infallible>(Frame::data(bytes)), step + 1))
                                            } else {
                                                // One substantive delta, then endless pings -> must idle-timeout.
                                                tokio::time::sleep(Duration::from_millis(25)).await;
                                                let bytes = match step {
                                                    0 => Bytes::from_static(
                                                        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_stall_ns\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-haiku-4-5-20251001\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
                                                    ),
                                                    1 => Bytes::from_static(
                                                        b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
                                                    ),
                                                    _ => Bytes::from_static(
                                                        b"event: ping\ndata: {\"type\":\"ping\"}\n\n",
                                                    ),
                                                };
                                                Some((Ok::<_, Infallible>(Frame::data(bytes)), step + 1))
                                            }
                                        });
                                    let boxed: BoxBody<Bytes, Infallible> =
                                        BodyExt::boxed(StreamBody::new(sse_stream));
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "text/event-stream")
                                            .body(boxed)
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep1"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("claude_vm:vm-long-ns"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-long-ns"),
                    provider: Provider::Anthropic,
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                }],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    provider_scope: ProviderScope::Anthropic,
                    enabled: true,
                    slot_switch_enqueue_buffer_ms: 1,
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("claude_vm:vm-long-ns"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-long-ns"),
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
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
            credential_health_states: vec![],
        });

        let mut fleet = TestFleet {
            routing_raw: json!({
                "failover": {
                    "max_account_switches": 1,
                    "max_total_attempts": 2,
                    "max_same_account_retries": 1,
                    "first_byte_timeout_ms": 5000,
                    "total_retry_deadline_ms": 150
                }
            }),
            ..Default::default()
        };
        fleet.vms.insert(
            "vm-long-ns".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm-long-ns"),
                node_key: CompactString::const_new("claude_vm:vm-long-ns"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("acc-vm-long-ns")),
                proxy_url: Some(format!("http://{addr}")),
                schedulable: true,
                ..Default::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let log_sink = Arc::new(RecordingLogSink::default());
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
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
            gateway_upstream::FailoverConfig {
                stream_idle_timeout_ms: 220,
                ..Default::default()
            },
        );
        let master_key = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            rate_multiplier: 1.0,
            ..Default::default()
        };

        // 1a. Native Anthropic non-streaming SSE active past `total_retry_deadline_ms` (150ms) -> 200 OK.
        // Use `max_tokens: 64000` (>= CC native baseline) so `ClientOutputLimiter` is inactive and
        // this request genuinely exercises `native_anthropic_nonstream_eligible`.
        let native_body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-haiku-4-5-20251001",
                "max_tokens": 64000,
                "stream": false,
                "messages": [{ "role": "user", "content": "hello" }]
            }))
            .unwrap(),
        );
        let t0 = std::time::Instant::now();
        let out_native = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_long_ns_native"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: native_body.clone(),
                api_key: master_key.clone(),
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            }),
        )
        .await
        .expect("active non-streaming native SSE must complete")
        .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_native) = out_native else {
            panic!("expected immediate JSON response");
        };
        assert_eq!(
            resp_native.status,
            StatusCode::OK,
            "active non-streaming SSE past 150ms deadline must succeed, got: {}",
            String::from_utf8_lossy(&resp_native.body)
        );
        let native_json: Value = serde_json::from_slice(&resp_native.body).unwrap();
        assert_eq!(native_json["content"][0]["text"], "okokokokokok");
        assert!(
            t0.elapsed() >= Duration::from_millis(160),
            "test must actually span past total_retry_deadline_ms (150ms), took {:?}",
            t0.elapsed()
        );
        assert_eq!(upstream_hits.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(engine.health().active_leases, 0);

        // 1b. Non-native (`collect_full_response_from_upstream` via `stop_sequences` limiter) active past 150ms -> 200 OK.
        let limited_body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-haiku-4-5-20251001",
                "max_tokens": 32,
                "stop_sequences": ["NEVER_MATCH"],
                "stream": false,
                "messages": [{ "role": "user", "content": "hello" }]
            }))
            .unwrap(),
        );
        let out_limited = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_long_ns_collector"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: limited_body,
                api_key: master_key.clone(),
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            }),
        )
        .await
        .expect("active collector non-streaming SSE must complete")
        .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_limited) = out_limited else {
            panic!("expected immediate JSON response");
        };
        assert_eq!(
            resp_limited.status,
            StatusCode::OK,
            "active collector non-streaming SSE past 150ms deadline must succeed, got: {}",
            String::from_utf8_lossy(&resp_limited.body)
        );
        let limited_json: Value = serde_json::from_slice(&resp_limited.body).unwrap();
        assert_eq!(limited_json["content"][0]["text"], "okokokokokok");
        assert_eq!(upstream_hits.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(engine.health().active_leases, 0);

        // 2. Paired stall test: after substantive output, endless pings MUST time out at `stream_idle_timeout_ms` (220ms) without retrying.
        mode.store(1, AtomicOrdering::SeqCst);
        let t_stall = std::time::Instant::now();
        let out_stall = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_stall_ns_idle"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: native_body,
                api_key: master_key,
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            }),
        )
        .await
        .expect("post-progress ping stall must hit stream_idle_timeout_ms")
        .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_stall) = out_stall else {
            panic!("expected immediate 504 response");
        };
        let stall_body = String::from_utf8_lossy(&resp_stall.body);
        assert_eq!(
            resp_stall.status,
            StatusCode::GATEWAY_TIMEOUT,
            "expected 504 on post-progress idle timeout, got {} ({stall_body})",
            resp_stall.status
        );
        assert!(
            stall_body.contains("idle timeout"),
            "expected idle timeout message, got: {stall_body}"
        );
        assert_eq!(
            upstream_hits.load(AtomicOrdering::SeqCst),
            3,
            "post-progress idle timeout must be non-retryable (only 1 hit for this request)"
        );
        assert!(
            t_stall.elapsed() >= Duration::from_millis(200)
                && t_stall.elapsed() < Duration::from_secs(1),
            "unexpected stall duration: {:?}",
            t_stall.elapsed()
        );
        assert_eq!(engine.health().active_leases, 0);

        srv.abort();
    }

    #[tokio::test]
    async fn unified_crag_terminal_409_and_410_relay_headers_and_allowlisted_details() {
        use scheduler_proto::ProviderScope;
        use std::sync::atomic::{AtomicU8, Ordering as AtomicOrdering};
        use std::time::Duration;

        let case_no = Arc::new(AtomicU8::new(0));
        let case_srv = Arc::clone(&case_no);
        let upstream_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = Arc::clone(&upstream_hits);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let case_c = Arc::clone(&case_srv);
                let hits_c = Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |_req: Request<Incoming>| {
                                let cur = case_c.load(AtomicOrdering::SeqCst);
                                let hits_c = Arc::clone(&hits_c);
                                async move {
                                    hits_c.fetch_add(1, AtomicOrdering::SeqCst);
                                    let (status, payload) = match cur {
                                        0 => (
                                            StatusCode::CONFLICT,
                                            json!({
                                                "type": "error",
                                                "error": {
                                                    "type": "partial_provider_output_nonretryable",
                                                    "message": "Provider output for this continuation was interrupted and cannot be replayed immediately. Wait 16s before retrying.",
                                                    "details": {
                                                        "retryable": false,
                                                        "prior_reason": "client_disconnected",
                                                        "interrupted_at": 1797234903,
                                                        "retry_after_sec": 16,
                                                        "recovery_attempts": 0,
                                                        "max_recoveries": 2,
                                                        "internal_secret": "must-not-leak"
                                                    }
                                                }
                                            }),
                                        ),
                                        1 => (
                                            StatusCode::CONFLICT,
                                            json!({
                                                "type": "error",
                                                "error": {
                                                    "type": "refused_continuation_conflict",
                                                    "message": "Continuation was refused and cannot be replayed."
                                                }
                                            }),
                                        ),
                                        _ => (
                                            StatusCode::GONE,
                                            json!({
                                                "type": "error",
                                                "error": {
                                                    "type": "continuation_gone",
                                                    "message": "Continuation expired.",
                                                    "details": {
                                                        "reason": "waiting_expired",
                                                        "internal_secret": "must-not-leak"
                                                    }
                                                }
                                            }),
                                        ),
                                    };
                                    let body = Bytes::from(serde_json::to_vec(&payload).unwrap());
                                    let boxed: BoxBody<Bytes, Infallible> =
                                        BodyExt::boxed(http_body_util::Full::new(body));
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(status)
                                            .header("content-type", "application/json")
                                            .body(boxed)
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep1"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("claude_vm:vm-409"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-409"),
                    provider: Provider::Anthropic,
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                }],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    provider_scope: ProviderScope::Anthropic,
                    enabled: true,
                    slot_switch_enqueue_buffer_ms: 1,
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("claude_vm:vm-409"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-409"),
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
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
            credential_health_states: vec![],
        });

        let mut fleet = TestFleet {
            routing_raw: json!({
                "failover": {
                    "max_account_switches": 2,
                    "max_total_attempts": 3,
                    "max_same_account_retries": 2,
                    "first_byte_timeout_ms": 5000,
                    "stream_idle_timeout_ms": 5000,
                    "total_retry_deadline_ms": 5000
                }
            }),
            ..Default::default()
        };
        fleet.vms.insert(
            "vm-409".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm-409"),
                node_key: CompactString::const_new("claude_vm:vm-409"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("acc-vm-409")),
                proxy_url: Some(format!("http://{addr}")),
                schedulable: true,
                ..Default::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let log_sink = Arc::new(RecordingLogSink::default());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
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
        let master_key = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            rate_multiplier: 1.0,
            ..Default::default()
        };
        let req_body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-haiku-4-5-20251001",
                "max_tokens": 32,
                "stream": true,
                "messages": [{ "role": "user", "content": "resume" }]
            }))
            .unwrap(),
        );

        // Case 0: CRAG 409 `partial_provider_output_nonretryable`.
        let out0 = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_409_partial"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: req_body.clone(),
                api_key: master_key.clone(),
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            }),
        )
        .await
        .unwrap()
        .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp0) = out0 else {
            panic!("expected immediate 409 response");
        };
        assert_eq!(resp0.status, StatusCode::CONFLICT);
        assert_eq!(
            resp0
                .headers
                .get("x-should-retry")
                .and_then(|v| v.to_str().ok()),
            Some("false"),
            "409 partial_provider_output_nonretryable must set x-should-retry: false"
        );
        assert_eq!(
            resp0
                .headers
                .get(http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("16"),
            "409 with details.retry_after_sec must forward Retry-After header"
        );
        let j0: Value = serde_json::from_slice(&resp0.body).unwrap();
        assert_eq!(j0["error"]["type"], "partial_provider_output_nonretryable");
        assert_eq!(j0["error"]["details"]["retryable"], false);
        assert_eq!(
            j0["error"]["details"]["prior_reason"],
            "client_disconnected"
        );
        assert_eq!(j0["error"]["details"]["interrupted_at"], 1797234903);
        assert_eq!(j0["error"]["details"]["retry_after_sec"], 16);
        assert_eq!(j0["error"]["details"]["recovery_attempts"], 0);
        assert_eq!(j0["error"]["details"]["max_recoveries"], 2);
        assert!(
            j0["error"]["details"].get("internal_secret").is_none(),
            "non-allowlisted details must be stripped: {j0}"
        );
        assert_eq!(upstream_hits.load(AtomicOrdering::SeqCst), 1);

        // Case 1: CRAG 409 `refused_continuation_conflict`.
        case_no.store(1, AtomicOrdering::SeqCst);
        let out1 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_409_refused"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: req_body.clone(),
                api_key: master_key.clone(),
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp1) = out1 else {
            panic!("expected immediate 409 response");
        };
        assert_eq!(resp1.status, StatusCode::CONFLICT);
        assert_eq!(
            resp1
                .headers
                .get("x-should-retry")
                .and_then(|v| v.to_str().ok()),
            Some("false")
        );
        let j1: Value = serde_json::from_slice(&resp1.body).unwrap();
        assert_eq!(j1["error"]["type"], "refused_continuation_conflict");
        assert_eq!(j1["error"]["details"]["retryable"], false);
        assert_eq!(upstream_hits.load(AtomicOrdering::SeqCst), 2);

        // Case 2: CRAG 410 `continuation_gone`.
        case_no.store(2, AtomicOrdering::SeqCst);
        let out2 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_410_gone"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: req_body,
                api_key: master_key,
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp2) = out2 else {
            panic!("expected immediate 410 response");
        };
        assert_eq!(resp2.status, StatusCode::GONE);
        assert_eq!(
            resp2
                .headers
                .get("x-should-retry")
                .and_then(|v| v.to_str().ok()),
            Some("false")
        );
        let j2: Value = serde_json::from_slice(&resp2.body).unwrap();
        assert_eq!(j2["error"]["details"]["retryable"], false);
        assert_eq!(j2["error"]["details"]["reason"], "waiting_expired");
        assert!(j2["error"]["details"].get("internal_secret").is_none());
        assert_eq!(upstream_hits.load(AtomicOrdering::SeqCst), 3);
        assert_eq!(engine.health().active_leases, 0);

        srv.abort();
    }

    #[tokio::test]
    async fn unified_non_raw_sse_buffered_compaction_emits_message_start_and_keepalive_without_starving()
     {
        use scheduler_proto::ProviderScope;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |_req: Request<Incoming>| async move {
                                // Emit `message_start`, then 6 `compaction_delta` chunks every 30ms
                                // (180ms total > 60ms keepalive interval) before `content_block_stop`.
                                // Previously, each buffered `compaction_delta` reset `keepalive_interval`
                                // while emitting 0 bytes downstream, starving keepalives completely.
                                let sse_stream =
                                    futures_util::stream::unfold(0usize, move |step| async move {
                                        let bytes = match step {
                                            0 => Bytes::from_static(
                                                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_cmp_ka\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-haiku-4-5-20251001\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":55,\"output_tokens\":0}}}\n\n",
                                            ),
                                            1 => {
                                                tokio::time::sleep(Duration::from_millis(20)).await;
                                                Bytes::from_static(
                                                    b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"compaction\",\"content\":\"\"}}\n\n",
                                                )
                                            }
                                            2..=7 => {
                                                tokio::time::sleep(Duration::from_millis(30)).await;
                                                Bytes::from_static(
                                                    b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"compaction_delta\",\"content\":\"chunk \"}}\n\n",
                                                )
                                            }
                                            8 => {
                                                tokio::time::sleep(Duration::from_millis(20)).await;
                                                Bytes::from_static(
                                                    b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":5}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                                                )
                                            }
                                            _ => return None,
                                        };
                                        Some((Ok::<_, Infallible>(Frame::data(bytes)), step + 1))
                                    });
                                let boxed: BoxBody<Bytes, Infallible> =
                                    BodyExt::boxed(StreamBody::new(sse_stream));
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "text/event-stream")
                                        .body(boxed)
                                        .unwrap(),
                                )
                            }),
                        )
                        .await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep1"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("claude_vm:vm-ka"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-ka"),
                    provider: Provider::Anthropic,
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                }],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    provider_scope: ProviderScope::Anthropic,
                    enabled: true,
                    slot_switch_enqueue_buffer_ms: 1,
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("claude_vm:vm-ka"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-ka"),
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
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
            credential_health_states: vec![],
        });

        let mut fleet = TestFleet {
            routing_raw: json!({
                "failover": {
                    "max_account_switches": 1,
                    "max_total_attempts": 1,
                    "max_same_account_retries": 0,
                    "first_byte_timeout_ms": 5000,
                    "stream_idle_timeout_ms": 5000,
                    "total_retry_deadline_ms": 5000,
                    "stream_keepalive_ms": 60
                }
            }),
            ..Default::default()
        };
        fleet.vms.insert(
            "vm-ka".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm-ka"),
                node_key: CompactString::const_new("claude_vm:vm-ka"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("acc-vm-ka")),
                proxy_url: Some(format!("http://{addr}")),
                schedulable: true,
                ..Default::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let log_sink = Arc::new(RecordingLogSink::default());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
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
        let master_key = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            rate_multiplier: 1.0,
            ..Default::default()
        };
        // `stop_sequences` engages `ClientOutputLimiter`, routing through non-raw-SSE `AnthropicStreamEncoder`.
        let req_body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-haiku-4-5-20251001",
                "max_tokens": 32,
                "stop_sequences": ["NEVER_MATCH"],
                "stream": true,
                "messages": [{ "role": "user", "content": "compact please" }]
            }))
            .unwrap(),
        );

        let out = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_nonraw_compaction_ka"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: req_body,
                api_key: master_key,
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            }),
        )
        .await
        .expect("stream must commit promptly")
        .unwrap();
        let UnifiedExecutionOutcome::Stream(mut stream_resp) = out else {
            panic!("expected streaming outcome");
        };

        let mut all_sse = String::new();
        while let Some(chunk) =
            tokio::time::timeout(Duration::from_secs(2), stream_resp.body_rx.recv())
                .await
                .expect("stream chunk timeout")
        {
            all_sse.push_str(&String::from_utf8_lossy(&chunk));
        }

        let ms_pos = all_sse
            .find("event: message_start\n")
            .expect("must emit message_start");
        let ping_pos = all_sse
            .find("event: ping\n")
            .expect("must emit keepalive ping during buffered compaction_delta window");
        assert!(
            ms_pos < ping_pos,
            "message_start must precede first keepalive ping (no orphan 41-byte ping stream): {all_sse}"
        );
        assert!(
            all_sse.contains("\"type\":\"compaction\"") && all_sse.contains("chunk chunk "),
            "buffered compaction block must still flush intact: {all_sse}"
        );
        assert!(
            all_sse.contains("\"text\":\"done\"") && all_sse.contains("event: message_stop\n"),
            "stream must complete cleanly with text + message_stop: {all_sse}"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn gemini_individual_quota_429_cools_only_matching_quota_group_on_gemini_env() {
        use http_body_util::Full;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        for sse_mode in [false, true] {
            let claude_hits = Arc::new(AtomicUsize::new(0));
            let gemini_hits = Arc::new(AtomicUsize::new(0));
            let claude_hits_srv = Arc::clone(&claude_hits);
            let gemini_hits_srv = Arc::clone(&gemini_hits);

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let ch = Arc::clone(&claude_hits_srv);
                    let gh = Arc::clone(&gemini_hits_srv);
                    tokio::spawn(async move {
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let ch = Arc::clone(&ch);
                            let gh = Arc::clone(&gh);
                            async move {
                                let uri_path = req.uri().path().to_owned();
                                let body_bytes =
                                    req.into_body().collect().await.unwrap().to_bytes();
                                let body_str = String::from_utf8_lossy(&body_bytes);
                                if uri_path.contains("claude") || body_str.contains("claude") {
                                    ch.fetch_add(1, AtomicOrdering::SeqCst);
                                    if sse_mode {
                                        Ok::<_, Infallible>(
                                            Response::builder()
                                                .status(StatusCode::OK)
                                                .header("content-type", "text/event-stream")
                                                .body(Full::new(Bytes::from_static(
                                                    b"event: error\ndata: {\"code\":\"gemini_quota_exhausted\",\"status\":429,\"upstream_status\":429,\"message\":\"Individual quota reached. Resets in 2h.\"}\n\n",
                                                )))
                                                .unwrap(),
                                        )
                                    } else {
                                        Ok(Response::builder()
                                            .status(StatusCode::TOO_MANY_REQUESTS)
                                            .header("content-type", "application/json")
                                            .body(Full::new(Bytes::from_static(
                                                br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Individual quota reached. Resets in 2h."}}"#,
                                            )))
                                            .unwrap())
                                    }
                                } else {
                                    gh.fetch_add(1, AtomicOrdering::SeqCst);
                                    Ok(Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .body(Full::new(Bytes::from_static(
                                            br#"{"candidates":[{"content":{"role":"model","parts":[{"text":"GEMINI_BUCKET_OK"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2}}"#,
                                        )))
                                        .unwrap())
                                }
                            }
                        });
                        let _ = hyper_http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            });

            let id = if sse_mode {
                "genv_qg_sse"
            } else {
                "genv_qg_http"
            };
            let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
            engine.bootstrap(BootstrapRequest {
                controller_epoch: CompactString::from(format!("ep-{id}")),
                role: Role::Leader,
                config_version: Some(1),
                config_snapshot: ConfigSnapshot {
                    config_version: 1,
                    nodes: vec![make_gemini_env_node(id, 10)],
                    pools: vec![PoolConfig {
                        id: CompactString::const_new("pool_qg"),
                        provider_scope: scheduler_proto::ProviderScope::Google,
                        queue_wait_ms: 0,
                        members: vec![make_gemini_member(id, 1)],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                ..Default::default()
            });
            let mut fleet = TestFleet {
                routing_raw: json!({
                    "failover": {
                        "max_account_switches": 0,
                        "max_same_account_retries": 0,
                    }
                }),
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
            let runner = make_runner(Arc::clone(&engine), fleet);
            let key = ApiKeyAuthRecord {
                id: CompactString::const_new("ak_qg"),
                allowed_pool_ids: vec![CompactString::const_new("pool_qg")],
                tier_policy: Some(json!({
                    "pool_binding_mode": "strict_pool",
                    "default_pool_id": "pool_qg",
                })),
                rate_multiplier: 1.0,
                ..Default::default()
            };

            // 1) 3P request (`anti-claude-sonnet-4-6` -> `group:3p`) hits "Individual quota reached".
            let body_3p = Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "anti-claude-sonnet-4-6",
                    "max_tokens": 32,
                    "stream": sse_mode,
                    "messages": [{ "role": "user", "content": "hi" }]
                }))
                .unwrap(),
            );
            let out_3p = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::from(format!("req_3p_1_{id}")),
                    endpoint_kind: InboundEndpointKind::AnthropicMessages,
                    method: "POST".to_owned(),
                    path: "/v1/messages".to_owned(),
                    headers: HeaderMap::new(),
                    raw_body: body_3p.clone(),
                    api_key: key.clone(),
                    client_ip: Some(CompactString::const_new("127.0.0.1")),
                    device_id: None,
                })
                .await
                .unwrap();
            let UnifiedExecutionOutcome::Immediate(resp_3p) = out_3p else {
                panic!("expected pre-commit Immediate 429 for 3p individual quota");
            };
            assert_eq!(resp_3p.status, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(claude_hits.load(AtomicOrdering::SeqCst), 1);

            // Node-wide cooldown MUST stay 0; only `group:3p` is cooled.
            let (node_cd, _, _, _) = engine.node_health_snapshot(&format!("gemini_env:{id}"));
            assert_eq!(
                node_cd, 0,
                "sse={sse_mode}: Gemini individual quota must not apply node-wide '*' cooldown"
            );
            let live_node = &engine.live_snapshot().nodes[0];
            assert_eq!(live_node.active_model_cooldowns, 1);
            assert!(
                live_node
                    .model_cooldowns
                    .iter()
                    .any(|c| c.model_scope == "group:3p"),
                "sse={sse_mode}: expected group:3p cooldown, got {:?}",
                live_node.model_cooldowns
            );

            // 2) Second 3P request is rejected at scheduler admission (`scope=group:3p`) without hitting upstream.
            let out_3p_second = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::from(format!("req_3p_2_{id}")),
                    endpoint_kind: InboundEndpointKind::AnthropicMessages,
                    method: "POST".to_owned(),
                    path: "/v1/messages".to_owned(),
                    headers: HeaderMap::new(),
                    raw_body: body_3p,
                    api_key: key.clone(),
                    client_ip: Some(CompactString::const_new("127.0.0.1")),
                    device_id: None,
                })
                .await;
            assert!(
                matches!(
                    out_3p_second,
                    Err(gateway_upstream::GatewayError::Schedule(_))
                ),
                "sse={sse_mode}: expected Schedule(PoolExhausted) while group:3p is cooled"
            );
            assert_eq!(
                claude_hits.load(AtomicOrdering::SeqCst),
                1,
                "sse={sse_mode}: cooled group:3p must not dispatch upstream"
            );

            // 3) Gemini-family request (`gemini-2.5-pro` -> `group:gemini`) on the SAME node succeeds!
            let out_gem = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::from(format!("req_gem_{id}")),
                    endpoint_kind: InboundEndpointKind::Gemini {
                        path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
                    },
                    method: "POST".to_owned(),
                    path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
                    headers: HeaderMap::new(),
                    raw_body: Bytes::from_static(
                        br#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#,
                    ),
                    api_key: key,
                    client_ip: Some(CompactString::const_new("127.0.0.1")),
                    device_id: None,
                })
                .await
                .unwrap();
            let UnifiedExecutionOutcome::Immediate(resp_gem) = out_gem else {
                panic!("expected Immediate 200 for group:gemini on same GeminiEnv node");
            };
            assert_eq!(resp_gem.status, StatusCode::OK, "sse={sse_mode}");
            assert!(
                String::from_utf8_lossy(&resp_gem.body).contains("GEMINI_BUCKET_OK"),
                "sse={sse_mode}"
            );
            assert_eq!(gemini_hits.load(AtomicOrdering::SeqCst), 1);

            srv.abort();
        }
    }

    /// One Google account behind a counting upstream, with the panel's policy: the seed plus
    /// `gemini-3.8-flash` (with two aliases) and `anti-claude-opus-4-6` switched off.
    /// `endpoint` puts a Gemini API endpoint next to the account, one weight tier below it.
    async fn gemini_policy_rig(
        id: &str,
        endpoint: Option<std::net::SocketAddr>,
    ) -> (
        Arc<SchedulerEngine>,
        FailoverRunner,
        ApiKeyAuthRecord,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use http_body_util::Full;
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits = Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hits = Arc::clone(&hits);
                        async move {
                            req.into_body().collect().await.unwrap();
                            hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from_static(
                                        br#"{"candidates":[{"content":{"role":"model","parts":[{"text":"OK"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2}}"#,
                                    )))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let mut fleet = TestFleet::default();
        let mut nodes = vec![make_gemini_env_node(id, 10)];
        let mut members = vec![make_gemini_member(id, 1)];
        if let Some(addr) = endpoint {
            nodes.push(BackendNodeConfig {
                node_key: CompactString::const_new("api_endpoint:ep_gem"),
                node_type: NodeType::ApiEndpoint,
                protocol: Some(CompactString::const_new("gemini")),
                ..make_gemini_env_node("ep_gem", 5)
            });
            members.push(PoolMemberConfig {
                node_key: CompactString::const_new("api_endpoint:ep_gem"),
                node_type: NodeType::ApiEndpoint,
                ..make_gemini_member("ep_gem", 2)
            });
            fleet.endpoints.insert(
                "ep_gem".to_owned(),
                Arc::new(ApiEndpointRecord {
                    id: CompactString::const_new("ep_gem"),
                    node_key: CompactString::const_new("api_endpoint:ep_gem"),
                    base_url: format!("http://{addr}"),
                    api_key: "sk-ep".to_owned(),
                    protocol: CompactString::const_new("gemini"),
                    enabled: true,
                    ..Default::default()
                }),
            );
        }
        let pool = |id: &'static str, members| PoolConfig {
            id: CompactString::const_new(id),
            provider_scope: scheduler_proto::ProviderScope::Google,
            queue_wait_ms: 0,
            members,
            ..Default::default()
        };
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::from(format!("ep-{id}")),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes,
                pools: vec![
                    pool("pool_policy", members),
                    pool("pool_accounts", vec![make_gemini_member(id, 1)]),
                ],
                ..Default::default()
            },
            ..Default::default()
        });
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
        let runner =
            make_runner_with_gate(Arc::clone(&engine), fleet, Arc::new(HeaderDowngradeGate));
        let mut policy = vm2_catalog::gemini_policy::policy::ModelPolicy::seed();
        for row in &mut policy.rows {
            if row.id == "gemini-nano-banana-3" {
                row.enabled = false;
            }
        }
        let mut upsert_row = |row: vm2_catalog::gemini_policy::policy::PolicyRow| {
            if let Some(existing) = policy.rows.iter_mut().find(|r| r.id == row.id) {
                *existing = row;
            } else {
                policy.rows.push(row);
            }
        };
        upsert_row(vm2_catalog::gemini_policy::policy::PolicyRow {
            id: "gemini-3.8-flash".to_owned(),
            enabled: false,
            aliases: vec!["gemini-flash-now".to_owned(), "my-flash".to_owned()],
            supports_thinking: true,
            supports_effort: true,
            thinking_mode: "level".to_owned(),
            supported_efforts: vec!["low".into(), "medium".into(), "high".into()],
            default_effort: "medium".to_owned(),
            effort_overrides: Vec::new(),
        });
        upsert_row(vm2_catalog::gemini_policy::policy::PolicyRow {
            id: "anti-claude-opus-4-6".to_owned(),
            enabled: false,
            aliases: Vec::new(),
            supports_thinking: true,
            supports_effort: true,
            thinking_mode: "adaptive_or_enabled".to_owned(),
            supported_efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            default_effort: "medium".to_owned(),
            effort_overrides: Vec::new(),
        });
        upsert_row(vm2_catalog::gemini_policy::policy::PolicyRow {
            id: "anti-claude-sonnet-4-6".to_owned(),
            enabled: true,
            aliases: Vec::new(),
            supports_thinking: true,
            supports_effort: true,
            thinking_mode: "adaptive_or_enabled".to_owned(),
            supported_efforts: vec!["low".into(), "medium".into(), "high".into()],
            default_effort: "medium".to_owned(),
            effort_overrides: vec![("medium".to_owned(), false, vec![])],
        });
        let set = runner.gemini_model_disabled.set(Arc::new(move |model| {
            vm2_catalog::gemini_policy::catalog::gemini_model_switch(&policy, model, None)
                == Some(false)
        }));
        assert!(set.is_ok());
        let key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_policy"),
            allowed_pool_ids: vec![CompactString::const_new("pool_policy")],
            tier_policy: Some(json!({
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool_policy",
            })),
            rate_multiplier: 1.0,
            ..Default::default()
        };
        (engine, runner, key, hits)
    }

    fn gemini_policy_requests(
        model: &str,
        stream: bool,
        key: &ApiKeyAuthRecord,
    ) -> [UnifiedRequestContext; 4] {
        let chat = json!([{ "role": "user", "content": "hi" }]);
        let method = if stream {
            "streamGenerateContent?alt=sse"
        } else {
            "generateContent"
        };
        let native = format!("/v1beta/models/{model}:{method}");
        [
            (
                InboundEndpointKind::AnthropicMessages,
                "/v1/messages".to_owned(),
                json!({"model": model, "max_tokens": 32, "stream": stream, "messages": chat}),
            ),
            (
                InboundEndpointKind::OpenAiChatCompletions,
                "/v1/chat/completions".to_owned(),
                json!({"model": model, "stream": stream, "messages": chat}),
            ),
            (
                InboundEndpointKind::OpenAiResponsesHttp,
                "/v1/responses".to_owned(),
                json!({"model": model, "stream": stream, "input": "hi"}),
            ),
            (
                InboundEndpointKind::Gemini {
                    path_and_query: native.clone(),
                },
                native,
                json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]}),
            ),
        ]
        .map(|(endpoint_kind, path, body)| UnifiedRequestContext {
            request_id: CompactString::from(uuid::Uuid::new_v4().to_string()),
            endpoint_kind,
            method: "POST".to_owned(),
            path,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            api_key: key.clone(),
            client_ip: Some(CompactString::const_new("127.0.0.1")),
            device_id: None,
        })
    }

    #[tokio::test]
    async fn gemini_model_switched_off_is_rejected_in_every_spelling_and_protocol() {
        let (engine, runner, key, hits) = gemini_policy_rig("genv_policy_off", None).await;
        for model in [
            "gemini-3.8-flash",
            "Gemini-3.8-Flash",
            "gemini-3.8-flash-high",
            "gemini-3.8-flash(high)",
            "gemini-3.8-flash[1m]",
            "gemini-3.8-flash[1m](high)",
            "gemini-3.8-flash(-1)",
            "gemini-3.8-flash(bogus)",
            "gemini-3.8-flash()",
            "gemini-3.8-flash(-1)[1m]",
            // The sender drops the parentheses, however long their content is.
            &format!("gemini-3.8-flash({})", "x".repeat(4096)),
            "models/gemini-3.8-flash",
            "google/gemini-3.8-flash",
            "ag-gemini-3.8-flash",
            "antigravity-gemini-3.8-flash",
            "gemini-flash-now",
            "my-flash",
            "anti-claude-opus-4-6",
            "anti-claude-opus-4.6",
            "anti-claude-opus-4-6-thinking",
            "anti-claude-opus-4-6-high",
            "gemini-2.5-flash",
            "gemini-2.5-pro",
            "gemini-2.5-flash-lite",
            "gemini-nano-banana-3",
            "nano-banana-3",
            // Old names that only the account's kernel turns into the model.
            "anti-claude-4-6-opus",
            "anti-claude-4-6-opus-high",
            "anti-claude-4.6-opus",
            "nano-banana-3-preview",
            "nano-banana-3-high",
            // Only the medium tier is off, which is what the kernel makes of `auto`.
            "anti-claude-4-6-sonnet-medium",
            "anti-claude-4-6-sonnet(auto)",
        ] {
            for stream in [false, true] {
                for ctx in gemini_policy_requests(model, stream, &key) {
                    // Only the native path routes an alias without a `gemini-` name to Google.
                    if model == "my-flash" && !ctx.path.starts_with("/v1beta/") {
                        continue;
                    }
                    let entry = format!("{model} stream={stream} {}", ctx.path);
                    let out = runner.execute_unified(ctx).await.unwrap();
                    let UnifiedExecutionOutcome::Immediate(resp) = out else {
                        panic!("{entry}: expected an error reply");
                    };
                    let body = String::from_utf8_lossy(&resp.body);
                    assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{entry}: {body}");
                    assert!(
                        body.contains("disabled by the administrator"),
                        "{entry}: {body}"
                    );
                    if !entry.contains("/v1beta/") {
                        assert!(body.contains("model_disabled"), "{entry}: {body}");
                    }
                }
            }
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let live = engine.live_snapshot();
        assert_eq!(live.nodes[0].in_flight, 0);
        assert_eq!(live.nodes[0].active_model_cooldowns, 0);
        assert_eq!(live.nodes[0].node_cooldown_until_ms, 0);
    }

    #[tokio::test]
    async fn gemini_model_switched_off_stays_on_the_api_endpoints_of_a_mixed_pool() {
        let (addr, endpoint) = spawn_static_upstream(
            StatusCode::OK,
            vec![("content-type", "application/json")],
            br#"{"candidates":[{"content":{"role":"model","parts":[{"text":"FROM_ENDPOINT"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2}}"#,
        )
        .await;
        let (_engine, runner, key, hits) = gemini_policy_rig("genv_policy_mixed", Some(addr)).await;
        let calls = || hits.load(std::sync::atomic::Ordering::SeqCst);
        for category in ["oauth", "all", "api"] {
            let bound = |pool: &str| ApiKeyAuthRecord {
                allowed_pool_ids: vec![CompactString::from(pool)],
                tier_policy: Some(json!({
                    "category": category,
                    "pool_binding_mode": "strict_pool",
                    "default_pool_id": pool,
                })),
                ..key.clone()
            };
            let (on, off) = ("gemini-3.1-pro", "gemini-3.8-flash");
            let (endpoint, blocked) = ("FROM_ENDPOINT", "disabled by the administrator");
            // (pool, model, risk downgrade, status, reply, Google account used)
            for (pool, model, downgrade, status, reply, google) in [
                ("pool_policy", on, None, 200, "OK", true),
                ("pool_policy", off, None, 200, endpoint, false),
                ("pool_accounts", on, None, 200, "OK", true),
                ("pool_accounts", off, None, 400, blocked, false),
                ("pool_policy", on, Some(off), 200, endpoint, false),
                ("pool_policy", off, Some(on), 200, "OK", true),
                ("pool_accounts", on, Some(off), 0, "PoolExhausted", false),
            ] {
                for mut ctx in gemini_policy_requests(model, false, &bound(pool)) {
                    if let Some(to) = downgrade {
                        ctx.headers.insert("x-test-downgrade", to.parse().unwrap());
                    }
                    let before = calls();
                    let entry = format!("{category} {pool} {model}->{downgrade:?} {}", ctx.path);
                    let (code, body) = match runner.execute_unified(ctx).await {
                        Ok(UnifiedExecutionOutcome::Immediate(resp)) => (
                            resp.status.as_u16(),
                            String::from_utf8_lossy(&resp.body).into_owned(),
                        ),
                        Ok(_) => panic!("{entry}: expected a buffered reply"),
                        // No account left to schedule.
                        Err(e) => (0, format!("{e:?}")),
                    };
                    assert_eq!(code, status, "{entry}: {body}");
                    assert!(body.contains(reply), "{entry}: {body}");
                    assert_eq!(calls() - before, usize::from(google), "{entry}");
                }
            }
        }
        endpoint.abort();
    }

    #[tokio::test]
    async fn gemini_models_without_a_policy_row_and_model_tests_are_let_through() {
        let (_engine, runner, key, hits) = gemini_policy_rig("genv_policy_on", None).await;
        let calls = || hits.load(std::sync::atomic::Ordering::SeqCst);
        for model in [
            "gemini-9-unseen",
            "anti-claude-opus-5-5-high",
            "gemini-3.1-pro",
            "anti-claude-4-6-sonnet",
            "anti-claude-4-6-sonnet-high",
        ] {
            for ctx in gemini_policy_requests(model, false, &key) {
                let before = calls();
                let entry = format!("{model} {}", ctx.path);
                let UnifiedExecutionOutcome::Immediate(resp) =
                    runner.execute_unified(ctx).await.unwrap()
                else {
                    panic!("{entry}: expected a buffered reply");
                };
                let body = String::from_utf8_lossy(&resp.body);
                assert_eq!(resp.status, StatusCode::OK, "{entry}: {body}");
                assert_eq!(calls(), before + 1, "{entry}");
            }
        }
        // The account's own model test runs with a switched off model.
        let [_, _, _, native] = gemini_policy_requests("gemini-3.8-flash", false, &key);
        let before = calls();
        let out = gateway_upstream::GEMINI_MODEL_TEST
            .scope(Default::default(), runner.execute_unified(native))
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected a buffered reply");
        };
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(calls(), before + 1);
    }
}

#[tokio::test]
async fn codex_responses_blocks_disabled_image_generation_tool_model_and_inherited_tools() {
    struct PolicyAuthStore {
        gpt_policy: Value,
    }

    #[async_trait]
    impl AuthStore for PolicyAuthStore {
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

        async fn read_setting_json(&self, key: &str) -> Result<Option<Value>, StoreError> {
            if key == "gpt_model_policy" {
                return Ok(Some(self.gpt_policy.clone()));
            }
            Ok(None)
        }
    }

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-img-tool-gate"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot::default(),
        ..Default::default()
    });
    let auth_store: Arc<dyn AuthStore> = Arc::new(PolicyAuthStore {
        gpt_policy: json!({
            "image_tools": {
                "gpt-image-2.6-flare": { "enabled": true },
                "gpt-image-2": { "enabled": false },
            }
        }),
    });
    let fleet_trait: Arc<dyn FleetSnapshotStore> = Arc::new(LiveRoutingFleetStore::new(json!({
        "codex": { "enabled": true }
    })));
    let crag = Arc::new(CragUdsClient::new(
        PathBuf::from("/nonexistent"),
        Arc::clone(&fleet_trait),
        Arc::new(AllowAllLicense),
    ));
    let runner = FailoverRunner::new(
        engine,
        auth_store,
        fleet_trait,
        Arc::new(NoopLogSink),
        Arc::new(NoopPreDispatchGate),
        crag,
        Arc::new(ApiDirectClient::default()),
    );

    let key = managed_all_key();

    // 1. Explicit `image_generation` tool referencing disabled `gpt-image-2` is rejected with 400.
    let out_direct = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_img_tool_disabled_1"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                json!({
                    "model": "gpt-5.4",
                    "input": "draw a tree",
                    "tools": [{ "type": "image_generation", "model": "gpt-image-2" }]
                })
                .to_string(),
            ),
            api_key: key.clone(),
            client_ip: Some(CompactString::const_new("127.0.0.1")),
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_direct) = out_direct else {
        panic!("expected Immediate 400 for disabled image_generation model");
    };
    assert_eq!(resp_direct.status, StatusCode::BAD_REQUEST);
    let body_direct: Value = serde_json::from_slice(&resp_direct.body).unwrap();
    assert_eq!(body_direct["error"]["code"], "model_disabled");
    assert_eq!(body_direct["error"]["type"], "invalid_request_error");
    assert!(
        body_direct["error"]["message"]
            .as_str()
            .unwrap()
            .contains("gpt-image-2")
    );

    // 2. Snapshot alias inside `image_gen` tool is also rejected.
    let out_snap = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_img_tool_disabled_2"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                json!({
                    "model": "gpt-5.4",
                    "input": "draw a tree",
                    "tools": [{ "type": "image_gen", "model": "gpt-image-2-2026-04-21" }]
                })
                .to_string(),
            ),
            api_key: key.clone(),
            client_ip: Some(CompactString::const_new("127.0.0.1")),
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_snap) = out_snap else {
        panic!("expected Immediate 400 for disabled image_gen snapshot model");
    };
    assert_eq!(resp_snap.status, StatusCode::BAD_REQUEST);
    let body_snap: Value = serde_json::from_slice(&resp_snap.body).unwrap();
    assert_eq!(body_snap["error"]["code"], "model_disabled");

    // 3. Continuation turn omitting `tools` inherits cached `image_generation` tool and is rejected.
    runner.previous_responses().record_turn_with_metadata(
        "resp_prev_img2",
        Vec::new(),
        Vec::new(),
        vec![gateway_ir::FlatToolDef {
            name: "image_generation".to_owned(),
            description: None,
            input_schema: Value::Null,
            strict: None,
            defer_loading: false,
            eager_input_streaming: None,
            cache_ttl: None,
            cache_scope: None,
            custom_tool: false,
            namespace: None,
            namespace_raw_name: None,
            namespace_description: None,
            server_tool_type: Some(CompactString::const_new("image_generation")),
            raw_server_spec: Some(json!({
                "type": "image_generation",
                "model": "gpt-image-2"
            })),
        }],
        Default::default(),
        Default::default(),
        Default::default(),
        gateway_upstream::ResponseMetadata {
            api_key_id: key.id.clone(),
            ..Default::default()
        },
        true,
    );
    let out_inherited = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_img_tool_inherited"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                json!({
                    "model": "gpt-5.4",
                    "previous_response_id": "resp_prev_img2",
                    "input": "make it taller"
                })
                .to_string(),
            ),
            api_key: key.clone(),
            client_ip: Some(CompactString::const_new("127.0.0.1")),
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_inherited) = out_inherited else {
        panic!("expected Immediate 400 for inherited disabled image_generation model");
    };
    assert_eq!(resp_inherited.status, StatusCode::BAD_REQUEST);
    let body_inherited: Value = serde_json::from_slice(&resp_inherited.body).unwrap();
    assert_eq!(body_inherited["error"]["code"], "model_disabled");

    // 4. Explicit `"tools": []` overrides inherited tools, and enabled `gpt-image-2.6-flare`
    // passes the image-tool gate (proceeding to scheduler, where empty pool yields Schedule error).
    for (req_id, payload) in [
        (
            "req_img_tool_override_empty",
            json!({
                "model": "gpt-5.4",
                "previous_response_id": "resp_prev_img2",
                "input": "just answer in text",
                "tools": []
            }),
        ),
        (
            "req_img_tool_enabled_flare",
            json!({
                "model": "gpt-5.4",
                "input": "draw a tree",
                "tools": [{ "type": "image_generation", "model": "gpt-image-2.6-flare" }]
            }),
        ),
    ] {
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new(req_id),
                endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
                method: "POST".to_owned(),
                path: "/v1/responses".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(payload.to_string()),
                api_key: key.clone(),
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            })
            .await;
        assert!(
            matches!(out, Err(gateway_upstream::GatewayError::Schedule(_))),
            "{req_id}: expected Schedule error past image tool gate, got {out:?}"
        );
    }
}
