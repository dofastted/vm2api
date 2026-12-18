mod cc_identity;
mod crag_uds_and_direct;
mod dataplane_telemetry;
mod failover_lifecycle;
mod gemini_tool_continuation;
mod google_and_gemini_failover;
mod inbound_gates_and_count_tokens;
mod routing_and_policy;
mod unified_observability_and_codex;
mod unified_raw_sse;

use super::*;
use async_trait::async_trait;
use bytes::Bytes;
use compact_str::CompactString;
use gateway_proto::SseMode;
use gateway_risk::{
    CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate, PreDispatchDecision,
    PreDispatchGate, PreDispatchInput, RiskError,
};
use gateway_store::{
    ApiEndpointRecord, ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit, DrainStats,
    FleetSnapshotStore, InflightMeta, LogSink, RequestAttemptRow, RequestDebugRow, RoutingSnapshot,
    StoreError, UsageLogRow, VmRuntimeRecord,
};
use http::{HeaderMap, HeaderValue, Request, Response, StatusCode};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1 as hyper_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use inbound_gates_and_count_tokens::count_tokens_runner;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole,
    ModelFamily, NodeCapacityConfig, NodeKey, NodeTelemetryUpdate, NodeType, PoolConfig,
    PoolMemberConfig, Provider, Role, TelemetryBatchRequest, TelemetrySource, WeightTierMode,
};
use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::mpsc;

fn sample_engine_with_claude_vm() -> Arc<SchedulerEngine> {
    sample_engine_with_claude_vm_and_telemetry(vec![])
}

/// Same engine, but the bootstrap replays `initial_telemetry` (what Node sends on a scheduler restart).
fn sample_engine_with_claude_vm_and_telemetry(
    initial_telemetry: Vec<NodeTelemetryUpdate>,
) -> Arc<SchedulerEngine> {
    claude_vm_engine("vm1", initial_telemetry)
}

fn claude_vm_engine(id: &str, initial_telemetry: Vec<NodeTelemetryUpdate>) -> Arc<SchedulerEngine> {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let key = CompactString::from(format!("claude_vm:{id}"));
    let snap = ConfigSnapshot {
        config_version: 1,
        nodes: vec![BackendNodeConfig {
            node_key: key.clone(),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(id),
            provider: Provider::Anthropic,
            protocol: None,
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 1,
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
        }],
        pools: vec![PoolConfig {
            id: CompactString::const_new("__virtual_claude__"),
            members: vec![PoolMemberConfig {
                node_key: key,
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::from(id),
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
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry,
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });
    engine
}

fn engine_with_api_endpoints(ids: &[&str]) -> Arc<SchedulerEngine> {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm, NodeType::ApiEndpoint]);
    let mut nodes = Vec::new();
    let mut members = Vec::new();
    for (idx, id) in ids.iter().enumerate() {
        let node_key = CompactString::from(format!("api_endpoint:{id}"));
        nodes.push(BackendNodeConfig {
            node_key: node_key.clone(),
            node_type: NodeType::ApiEndpoint,
            node_id: CompactString::from(*id),
            provider: Provider::Anthropic,
            protocol: Some(CompactString::const_new("anthropic")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            // Deterministic priority order (higher tier = higher priority): ep1 (10) -> ep2 (9) -> ep3 (8)
            weight_tier: 10u16.saturating_sub(idx as u16).max(1),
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
            node_key,
            node_type: NodeType::ApiEndpoint,
            node_id: CompactString::from(*id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: Some(10u16.saturating_sub(idx as u16).max(1)),
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: (idx as i32) + 1,
        });
    }
    let snap = ConfigSnapshot {
        config_version: 1,
        nodes,
        pools: vec![PoolConfig {
            id: CompactString::const_new("__virtual_claude__"),
            members,
            ..Default::default()
        }],
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });
    engine
}

#[derive(Default)]
struct MockFleetStore {
    vms: HashMap<String, Arc<VmRuntimeRecord>>,
    endpoints: HashMap<String, Arc<ApiEndpointRecord>>,
    tokens: HashMap<PathBuf, Arc<str>>,
    routing_raw: serde_json::Value,
}

impl FleetSnapshotStore for MockFleetStore {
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
    fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
        self.tokens
            .get(path)
            .cloned()
            .ok_or_else(|| StoreError::NotFound(format!("missing token {}", path.display())))
    }
}

#[derive(Default)]
struct MockAuthStore {
    deltas: Mutex<Vec<BillingDelta>>,
}

#[async_trait]
impl AuthStore for MockAuthStore {
    async fn authenticate_api_key(
        &self,
        _raw_key: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        Ok(None)
    }
    async fn acquire_concurrency(
        &self,
        key_id: &str,
        _max: u32,
    ) -> Result<ConcurrencyPermit, StoreError> {
        Ok(ConcurrencyPermit::new(key_id, "slot-1", None))
    }
    async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
        self.deltas.lock().unwrap().push(delta);
        Ok(())
    }
}

#[derive(Default)]
struct MockLogSink {
    usage: Mutex<Vec<UsageLogRow>>,
    recent: Mutex<Vec<(UsageLogRow, u64)>>,
    attempts: Mutex<Vec<RequestAttemptRow>>,
    debug: Mutex<Vec<RequestDebugRow>>,
    merges: Mutex<Vec<(String, i64, gateway_store::ToolContinuationRecord)>>,
    inflight: Mutex<HashMap<String, InflightMeta>>,
    inflight_marks: Mutex<Vec<(String, InflightMeta)>>,
}

#[async_trait]
impl LogSink for MockLogSink {
    fn enqueue_usage(&self, row: UsageLogRow) {
        self.usage.lock().unwrap().push(row);
    }
    fn record_live_recent(&self, row: &UsageLogRow, completed_at_ms: u64) {
        self.recent
            .lock()
            .unwrap()
            .push((row.clone(), completed_at_ms));
    }
    fn enqueue_attempt(&self, row: RequestAttemptRow) {
        self.attempts.lock().unwrap().push(row);
    }
    fn enqueue_debug(&self, row: RequestDebugRow) {
        self.debug.lock().unwrap().push(row);
    }
    fn merge_tool_continuation(
        &self,
        parent_request_id: &str,
        duration_ms: i64,
        continuation: gateway_store::ToolContinuationRecord,
    ) {
        self.merges
            .lock()
            .unwrap()
            .push((parent_request_id.to_owned(), duration_ms, continuation));
    }
    fn mark_inflight(&self, req_id: &str, meta: &InflightMeta) {
        self.inflight
            .lock()
            .unwrap()
            .insert(req_id.to_owned(), meta.clone());
        self.inflight_marks
            .lock()
            .unwrap()
            .push((req_id.to_owned(), meta.clone()));
    }
    fn clear_inflight(&self, req_id: &str) {
        self.inflight.lock().unwrap().remove(req_id);
    }
    async fn drain(&self, _timeout: Duration) -> Result<DrainStats, StoreError> {
        Ok(DrainStats::default())
    }
}

struct StaticLicenseVerifier(CragLicenseVerdict);

impl CragLicenseVerifier for StaticLicenseVerifier {
    fn check_slot(
        &self,
        _project_root: &Path,
        _vm: &VmRuntimeRecord,
        _now_sec: i64,
    ) -> CragLicenseVerdict {
        self.0.clone()
    }
}

struct BlockingGate {
    status: u16,
    code: &'static str,
    message: &'static str,
}

#[async_trait]
impl PreDispatchGate for BlockingGate {
    async fn evaluate(
        &self,
        _input: &PreDispatchInput<'_>,
    ) -> Result<PreDispatchDecision, RiskError> {
        Ok(PreDispatchDecision::Block {
            http_status: self.status,
            code: CompactString::const_new(self.code),
            message: self.message.to_owned(),
        })
    }
}

fn sample_api_key() -> ApiKeyAuthRecord {
    ApiKeyAuthRecord {
        id: CompactString::const_new("ak_test"),
        owner_id: Some(CompactString::const_new("user_1")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
        rate_multiplier: 1.0,
        ..Default::default()
    }
}

fn sample_unified_ctx(req_id: &str, raw_body: Bytes, headers: HeaderMap) -> UnifiedRequestContext {
    UnifiedRequestContext {
        request_id: CompactString::from(req_id),
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        headers,
        raw_body,
        api_key: sample_api_key(),
        client_ip: Some(CompactString::const_new("127.0.0.1")),
        device_id: Some(CompactString::const_new("dev-1")),
        enabled_platforms: EnabledTargetPlatforms::all(),
    }
}

fn sample_unified_stream_ctx(req_id: &str, model: &str) -> UnifiedRequestContext {
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("prompt-caching-2024-07-31"),
    );
    headers.insert(
        http::header::AUTHORIZATION,
        HeaderValue::from_static("Bearer caller-secret-must-not-leak"),
    );
    let raw = Bytes::from(format!(
        r#"{{"model":"{model}","stream":true,"max_tokens":128,"messages":[{{"role":"user","content":"hello"}}],"metadata":{{"user_id":"sess-1"}}}}"#
    ));
    sample_unified_ctx(req_id, raw, headers)
}

struct TempSocketGuard(PathBuf);

impl Drop for TempSocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn unique_uds_path(tag: &str) -> TempSocketGuard {
    let p = std::env::temp_dir().join(format!("gw-uds-{tag}-{}.sock", uuid::Uuid::new_v4()));
    let _ = std::fs::remove_file(&p);
    TempSocketGuard(p)
}

async fn collect_rx_bytes(mut rx: mpsc::Receiver<Bytes>) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(chunk) = rx.recv().await {
        out.extend_from_slice(&chunk);
    }
    out
}

async fn wait_until_zero_leases(engine: &SchedulerEngine, timeout_ms: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    while engine.health().active_leases > 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn spawn_mock_http_endpoint(
    status: StatusCode,
    extra_headers: Vec<(&'static str, &'static str)>,
    chunks: Vec<&'static [u8]>,
    hits: Arc<AtomicUsize>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits);
            let hdrs = extra_headers.clone();
            let body_chunks = chunks.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    let hdrs = hdrs.clone();
                    let body_chunks = body_chunks.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let _ = req.into_body().collect().await;
                        let mut builder = Response::builder().status(status);
                        for (k, v) in hdrs {
                            builder = builder.header(k, v);
                        }
                        let frames: Vec<Result<Frame<Bytes>, Infallible>> = body_chunks
                            .into_iter()
                            .map(|b| Ok(Frame::data(Bytes::from_static(b))))
                            .collect();
                        Ok::<_, Infallible>(
                            builder
                                .body(StreamBody::new(futures_util::stream::iter(frames)))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}"), handle)
}
