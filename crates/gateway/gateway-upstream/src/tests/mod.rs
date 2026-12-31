mod cc_identity;
mod codex_cancel_billing;
mod codex_ws_fallback;
mod crag_uds_and_direct;
mod dataplane_telemetry;
mod failover_lifecycle;
mod gemini_tool_continuation;
mod google_and_gemini_failover;
mod inbound_gates_and_count_tokens;
mod routing_and_policy;
mod unified_observability_and_codex;
mod unified_raw_sse;
mod wrap_inline_quota;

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

#[derive(Clone, Default)]
struct MockAuthStore {
    deltas: Arc<Mutex<Vec<BillingDelta>>>,
}

#[async_trait]
impl AuthStore for MockAuthStore {
    async fn reserve_request_quota(
        &self,
        _key_id: &str,
        _request_id: &str,
    ) -> Result<Option<Arc<dyn AuthStore>>, StoreError> {
        Ok(Some(Arc::new(self.clone())))
    }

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

#[tokio::test]
async fn lease_guard_drop_releases_lease_automatically() {
    dataplane_telemetry::lease_guard_drop_releases_lease_automatically().await;
}

#[test]
fn passive_quota_headers_write_under_dataplane_source() {
    dataplane_telemetry::passive_quota_headers_write_under_dataplane_source();
}

#[test]
fn official_probe_admission_gates_and_recovers() {
    dataplane_telemetry::official_probe_admission_gates_and_recovers();
}

#[test]
fn passive_auth_dead_401_locks_node_against_control_plane_overwrite() {
    dataplane_telemetry::passive_auth_dead_401_locks_node_against_control_plane_overwrite();
}

#[test]
fn control_plane_credential_gate_is_lifted_by_control_plane_after_oauth_import() {
    dataplane_telemetry::control_plane_credential_gate_is_lifted_by_control_plane_after_oauth_import();
}

#[test]
fn bootstrap_hydrated_no_credential_is_lifted_by_control_plane_after_oauth_import() {
    dataplane_telemetry::bootstrap_hydrated_no_credential_is_lifted_by_control_plane_after_oauth_import();
}

#[test]
fn dataplane_auth_dead_after_control_plane_gate_still_locks() {
    dataplane_telemetry::dataplane_auth_dead_after_control_plane_gate_still_locks();
}

#[test]
fn rebootstrap_replay_does_not_lift_a_dataplane_auth_dead_lock() {
    dataplane_telemetry::rebootstrap_replay_does_not_lift_a_dataplane_auth_dead_lock();
}

#[test]
fn stale_attempt_401_does_not_lock_while_current_attempt_401_does() {
    dataplane_telemetry::stale_attempt_401_does_not_lock_while_current_attempt_401_does();
}

#[test]
fn google_403_auth_dead_and_permanent_ban_bodies_lock_dataplane_and_classify_correctly() {
    dataplane_telemetry::google_403_auth_dead_and_permanent_ban_bodies_lock_dataplane_and_classify_correctly();
}

#[tokio::test]
async fn crag_uds_streaming_and_pool_reuse() {
    crag_uds_and_direct::crag_uds_streaming_and_pool_reuse().await;
}

#[tokio::test]
async fn crag_uds_license_denied_is_fail_closed() {
    crag_uds_and_direct::crag_uds_license_denied_is_fail_closed().await;
}

#[tokio::test]
async fn api_direct_streaming_proxy_pool_reuse_and_dataplane_quota_writeback() {
    crag_uds_and_direct::api_direct_streaming_proxy_pool_reuse_and_dataplane_quota_writeback()
        .await;
}

#[tokio::test]
async fn failover_pre_commit_switch_across_two_nodes_and_account_cap() {
    failover_lifecycle::failover_pre_commit_switch_across_two_nodes_and_account_cap().await;
}

#[tokio::test]
async fn fable_7d_oi_429_cools_only_group_fable_on_the_node_and_fails_over() {
    failover_lifecycle::fable_7d_oi_429_cools_only_group_fable_on_the_node_and_fails_over().await;
}

#[tokio::test]
async fn failover_respects_max_accounts_per_request_cap() {
    failover_lifecycle::failover_respects_max_accounts_per_request_cap().await;
}

#[tokio::test]
async fn failover_post_commit_realtime_stops_switch() {
    failover_lifecycle::failover_post_commit_realtime_stops_switch().await;
}

#[tokio::test]
async fn failover_upstream_400_and_refusal_are_non_retryable() {
    failover_lifecycle::failover_upstream_400_and_refusal_are_non_retryable().await;
}

#[tokio::test]
async fn failover_task_drop_and_client_disconnect_trigger_raii_lease_release() {
    failover_lifecycle::failover_task_drop_and_client_disconnect_trigger_raii_lease_release().await;
}

#[tokio::test]
async fn failover_pre_dispatch_block_short_circuits_before_acquire() {
    failover_lifecycle::failover_pre_dispatch_block_short_circuits_before_acquire().await;
}

#[tokio::test]
async fn crag_uds_stream_idle_timeout_drops_connection() {
    crag_uds_and_direct::crag_uds_stream_idle_timeout_drops_connection().await;
}

#[tokio::test]
async fn failover_crag_uds_end_to_end_and_license_fail_closed() {
    crag_uds_and_direct::failover_crag_uds_end_to_end_and_license_fail_closed().await;
}

#[test]
fn passive_signals_parse_rfc3339_reset_retry_after_and_overloaded() {
    dataplane_telemetry::passive_signals_parse_rfc3339_reset_retry_after_and_overloaded();
}

#[test]
fn classify_upstream_503_runtime_queue_full_returns_kernel_busy_without_same_account_retry() {
    dataplane_telemetry::classify_upstream_503_runtime_queue_full_returns_kernel_busy_without_same_account_retry();
}

#[test]
fn classify_upstream_403_edge_keywords_and_empty_body_do_not_mark_auth_dead() {
    dataplane_telemetry::classify_upstream_403_edge_keywords_and_empty_body_do_not_mark_auth_dead();
}

#[test]
fn pricing_calculates_usd_rate_multiplier_long_context_and_sync_flush() {
    failover_lifecycle::pricing_calculates_usd_rate_multiplier_long_context_and_sync_flush();
}

#[tokio::test]
async fn failover_records_nonzero_usd_billing_and_force_sync_flush_on_quota_hit() {
    failover_lifecycle::failover_records_nonzero_usd_billing_and_force_sync_flush_on_quota_hit()
        .await;
}

#[tokio::test]
async fn api_key_scope_enforces_owner_id_allowed_models_and_key_bound_default_pool() {
    routing_and_policy::api_key_scope_enforces_owner_id_allowed_models_and_key_bound_default_pool()
        .await;
}

#[tokio::test]
async fn solution_a_headless_two_projects_run_concurrently_without_session_gate_collision_and_keep_sticky()
 {
    routing_and_policy::solution_a_headless_two_projects_run_concurrently_without_session_gate_collision_and_keep_sticky().await;
}

#[tokio::test]
async fn crag_uds_reload_spec_over_real_unix_socket_enforces_token_and_wire_contract() {
    crag_uds_and_direct::crag_uds_reload_spec_over_real_unix_socket_enforces_token_and_wire_contract().await;
}

#[tokio::test]
async fn failover_sticky_rejected_betas_atomic_strip_and_same_account_retry() {
    failover_lifecycle::failover_sticky_rejected_betas_atomic_strip_and_same_account_retry().await;
}

#[tokio::test]
async fn c4_remote_image_materialization_validates_png_dimensions_and_rewrites_to_base64() {
    routing_and_policy::c4_remote_image_materialization_validates_png_dimensions_and_rewrites_to_base64().await;
}

#[test]
fn wave3_gemini_cross_pool_routing_and_nano_banana_2() {
    routing_and_policy::wave3_gemini_cross_pool_routing_and_nano_banana_2();
}

#[tokio::test]
async fn wave3_google_429_stop_loss_and_10m_channel_isolated_ban() {
    google_and_gemini_failover::wave3_google_429_stop_loss_and_10m_channel_isolated_ban().await;
}

#[tokio::test]
async fn inbound_gate_log_claude_code_only_rejection() {
    inbound_gates_and_count_tokens::inbound_gate_log_claude_code_only_rejection().await;
}

#[tokio::test]
async fn inbound_gate_log_blocked_client_rejection() {
    inbound_gates_and_count_tokens::inbound_gate_log_blocked_client_rejection().await;
}

#[tokio::test]
async fn inbound_gate_log_desktop_connection_probe() {
    inbound_gates_and_count_tokens::inbound_gate_log_desktop_connection_probe().await;
}

#[tokio::test]
async fn inbound_gate_log_off_mode_writes_nothing() {
    inbound_gates_and_count_tokens::inbound_gate_log_off_mode_writes_nothing().await;
}

#[tokio::test]
async fn wave3_sticky_beta_retry_prefix_cache_and_count_tokens_gates() {
    inbound_gates_and_count_tokens::wave3_sticky_beta_retry_prefix_cache_and_count_tokens_gates()
        .await;
}

#[tokio::test]
async fn count_tokens_modes_all_force_local_with_zero_upstream_hits() {
    inbound_gates_and_count_tokens::count_tokens_modes_all_force_local_with_zero_upstream_hits()
        .await;
}

#[tokio::test]
async fn count_tokens_local_burst_never_acquires_leases_or_hits_upstream() {
    inbound_gates_and_count_tokens::count_tokens_local_burst_never_acquires_leases_or_hits_upstream().await;
}

#[tokio::test]
async fn count_tokens_returns_200_locally_even_when_no_accounts_are_available() {
    inbound_gates_and_count_tokens::count_tokens_returns_200_locally_even_when_no_accounts_are_available().await;
}

#[tokio::test]
async fn unified_responses_compact_is_gemini_only_routes_to_craggemini_and_falls_back_on_404() {
    google_and_gemini_failover::unified_responses_compact_is_gemini_only_routes_to_craggemini_and_falls_back_on_404().await;
}

#[tokio::test]
async fn gemini_non_ban_429_http_and_sse_failover_without_session_ban() {
    google_and_gemini_failover::gemini_non_ban_429_http_and_sse_failover_without_session_ban()
        .await;
}

#[tokio::test]
async fn unified_non_retryable_error_bridges_live_recent_via_log_sink_without_observability() {
    unified_observability_and_codex::unified_non_retryable_error_bridges_live_recent_via_log_sink_without_observability().await;
}

#[tokio::test]
async fn unified_enforces_pool_header_acl_group_type_resource_pins_and_api_category_isolation() {
    routing_and_policy::unified_enforces_pool_header_acl_group_type_resource_pins_and_api_category_isolation().await;
}

#[tokio::test]
async fn unified_cross_platform_group_type_and_strict_pool_isolation_matrix() {
    routing_and_policy::unified_cross_platform_group_type_and_strict_pool_isolation_matrix().await;
}

#[test]
fn failover_config_resolves_live_web_routing_overrides_and_clamps() {
    failover_lifecycle::failover_config_resolves_live_web_routing_overrides_and_clamps();
}

#[tokio::test]
async fn execute_unified_wires_exit_id_to_suppress_shared_proxy_poison_abort() {
    routing_and_policy::execute_unified_wires_exit_id_to_suppress_shared_proxy_poison_abort().await;
}

#[tokio::test]
async fn api_endpoint_with_no_usable_key_proxy_sends_nothing_and_is_not_penalized() {
    failover_lifecycle::api_endpoint_with_no_usable_key_proxy_sends_nothing_and_is_not_penalized()
        .await;
}

#[tokio::test]
async fn failover_anthropic_api_endpoint_sub_key_failover_without_switching_endpoint() {
    failover_lifecycle::failover_anthropic_api_endpoint_sub_key_failover_without_switching_endpoint().await;
}

#[tokio::test]
async fn failover_runner_wires_model_gated_and_continuing_node_keys() {
    routing_and_policy::failover_runner_wires_model_gated_and_continuing_node_keys().await;
}

#[tokio::test]
async fn unified_blocked_crag_license_writes_usage_log_and_live_recent() {
    unified_observability_and_codex::unified_blocked_crag_license_writes_usage_log_and_live_recent(
    )
    .await;
}

#[test]
fn crag_uds_resolves_nested_runtime_socket_and_internal_token_fallback() {
    crag_uds_and_direct::crag_uds_resolves_nested_runtime_socket_and_internal_token_fallback();
}

#[tokio::test]
async fn unified_request_log_modes_debug_normal_off_and_header_security_boundary() {
    unified_observability_and_codex::unified_request_log_modes_debug_normal_off_and_header_security_boundary().await;
}

#[tokio::test]
async fn bug_q4_q5_q7_auxiliary_side_call_user_id_isolation_disconnect_and_heartbeat() {
    unified_observability_and_codex::bug_q4_q5_q7_auxiliary_side_call_user_id_isolation_disconnect_and_heartbeat().await;
}

#[tokio::test]
async fn gemini_tool_continuation_folds_local_drains_across_all_4_protocols_and_3_meta_shapes() {
    gemini_tool_continuation::gemini_tool_continuation_folds_local_drains_across_all_4_protocols_and_3_meta_shapes().await;
}

#[tokio::test]
async fn gemini_tool_continuation_negative_guards_never_false_fold() {
    gemini_tool_continuation::gemini_tool_continuation_negative_guards_never_false_fold().await;
}

#[tokio::test]
async fn gemini_idless_multi_tool_continuation_restores_upstream_call_ids_end_to_end() {
    gemini_tool_continuation::gemini_idless_multi_tool_continuation_restores_upstream_call_ids_end_to_end().await;
}

#[tokio::test]
async fn gemini_idless_continuation_call_id_restore_negative_guards() {
    gemini_tool_continuation::gemini_idless_continuation_call_id_restore_negative_guards().await;
}

#[tokio::test]
async fn gemini_lineage_isolates_concurrent_branches_and_preserves_multi_turn_continuity() {
    gemini_tool_continuation::gemini_lineage_isolates_concurrent_branches_and_preserves_multi_turn_continuity().await;
}

#[tokio::test]
async fn gemini_cold_start_400_self_heals_once_on_same_slot_without_reset_or_ban() {
    gemini_tool_continuation::gemini_cold_start_400_self_heals_once_on_same_slot_without_reset_or_ban().await;
}

#[tokio::test]
async fn gemini_validator_rejects_broken_histories_without_reactive_retry() {
    gemini_tool_continuation::gemini_validator_rejects_broken_histories_without_reactive_retry()
        .await;
}

#[tokio::test]
async fn gemini_lineage_isolates_concurrent_inflight_requests_before_settlement() {
    gemini_tool_continuation::gemini_lineage_isolates_concurrent_inflight_requests_before_settlement()
        .await;
}

#[test]
fn gemini_lineage_digest_distinguishes_same_length_base64_media() {
    gemini_tool_continuation::gemini_lineage_digest_distinguishes_same_length_base64_media();
}

#[tokio::test]
async fn gemini_mutated_batch_split_tool_call_proactively_isolates_with_fresh_call_ids() {
    gemini_tool_continuation::gemini_mutated_batch_split_tool_call_proactively_isolates_with_fresh_call_ids().await;
}

#[tokio::test]
async fn gemini_cold_start_400_retry_isolates_trailing_call_ids_against_real_ownership_guard() {
    gemini_tool_continuation::gemini_cold_start_400_retry_isolates_trailing_call_ids_against_real_ownership_guard().await;
}

#[tokio::test]
async fn gemini_stand_in_session_hits_do_not_repeat_the_switch_reset() {
    gemini_tool_continuation::gemini_stand_in_session_hits_do_not_repeat_the_switch_reset().await;
}

#[tokio::test]
async fn gemini_lineage_state_transitions_branch_isolation_and_stream_settlement_ordering() {
    gemini_tool_continuation::gemini_lineage_state_transitions_branch_isolation_and_stream_settlement_ordering().await;
}

#[tokio::test]
async fn gemini_partial_overlap_broken_batch_never_proactively_isolates_or_retries() {
    gemini_tool_continuation::gemini_partial_overlap_broken_batch_never_proactively_isolates_or_retries().await;
}

#[test]
fn gemini_isolate_trailing_branch_ids_unit_edge_cases() {
    gemini_tool_continuation::gemini_isolate_trailing_branch_ids_unit_edge_cases();
}

#[test]
fn gemini_lineage_avoid_conv_id_fallback_and_prefix_route_idless_continuation() {
    gemini_tool_continuation::gemini_lineage_avoid_conv_id_fallback_and_prefix_route_idless_continuation();
}

#[tokio::test]
async fn gemini_cold_start_400_sse_error_retries_both_nonstream_and_stream_paths() {
    gemini_tool_continuation::gemini_cold_start_400_sse_error_retries_both_nonstream_and_stream_paths().await;
}

#[tokio::test]
async fn gemini_stream_terminal_disconnect_marks_conv_conflicted_and_clears_continuation() {
    gemini_tool_continuation::gemini_stream_terminal_disconnect_marks_conv_conflicted_and_clears_continuation().await;
}

#[tokio::test]
async fn gemini_stream_lost_after_stop_keeps_stop_reason_without_continuation() {
    gemini_tool_continuation::gemini_stream_lost_after_stop_keeps_stop_reason_without_continuation(
    )
    .await;
}

#[tokio::test]
async fn unified_gemini_zero_auto_negotiates_acp_custom_agent_from_worker_health_without_routing_flag()
 {
    google_and_gemini_failover::unified_gemini_zero_auto_negotiates_acp_custom_agent_from_worker_health_without_routing_flag().await;
}

#[tokio::test]
async fn gemini_media_options_negotiate_for_new_and_legacy_workers() {
    google_and_gemini_failover::gemini_media_options_negotiate_for_new_and_legacy_workers().await;
}

#[tokio::test]
async fn unified_gemini_zero_freezes_negotiated_acp_caps_per_session_across_worker_changes() {
    google_and_gemini_failover::unified_gemini_zero_freezes_negotiated_acp_caps_per_session_across_worker_changes().await;
}

#[tokio::test]
async fn codex_in_stream_rate_limit_frames_update_scheduler_and_runtime_over_stale_headers() {
    unified_observability_and_codex::codex_in_stream_rate_limit_frames_update_scheduler_and_runtime_over_stale_headers().await;
}

#[tokio::test]
async fn codex_per_slot_401_token_expired_refreshes_and_replays_once_while_shared_skips() {
    unified_observability_and_codex::codex_per_slot_401_token_expired_refreshes_and_replays_once_while_shared_skips().await;
}

#[tokio::test]
async fn anthropic_over_1m_context_rejected_locally_before_dispatch_while_count_tokens_passes() {
    inbound_gates_and_count_tokens::anthropic_over_1m_context_rejected_locally_before_dispatch_while_count_tokens_passes().await;
}

#[tokio::test]
async fn pre_dispatch_context_limit_uses_per_model_window_and_formats_all_protocols() {
    inbound_gates_and_count_tokens::pre_dispatch_context_limit_uses_per_model_window_and_formats_all_protocols().await;
}

#[tokio::test]
async fn pre_dispatch_context_limit_middle_zone_prior_turn_delta_and_compact_recovery() {
    inbound_gates_and_count_tokens::pre_dispatch_context_limit_middle_zone_prior_turn_delta_and_compact_recovery().await;
}

#[tokio::test]
async fn pre_dispatch_context_limit_bypasses_shrinking_context_management_and_skips_baseline() {
    inbound_gates_and_count_tokens::pre_dispatch_context_limit_bypasses_shrinking_context_management_and_skips_baseline().await;
}

#[tokio::test]
async fn pre_dispatch_context_limit_prior_response_delta_no_double_count_and_ignores_reasoning() {
    inbound_gates_and_count_tokens::pre_dispatch_context_limit_prior_response_delta_no_double_count_and_ignores_reasoning().await;
}

#[tokio::test]
async fn pre_dispatch_context_limit_runtime_calibration_observe_mode_and_compaction_bypass() {
    inbound_gates_and_count_tokens::pre_dispatch_context_limit_runtime_calibration_observe_mode_and_compaction_bypass().await;
}

#[tokio::test]
async fn claude_tool_continuation_breaker_stops_retry_storm_after_unauthorized_400_and_allows_fresh_turn()
 {
    inbound_gates_and_count_tokens::claude_tool_continuation_breaker_stops_retry_storm_after_unauthorized_400_and_allows_fresh_turn().await;
}

#[tokio::test]
async fn codex_sealed_history_waits_for_its_account_and_then_goes_on() {
    routing_and_policy::codex_sealed_history_waits_for_its_account_and_then_goes_on().await;
}

#[tokio::test]
async fn codex_sealed_history_stays_with_the_account_that_issued_it() {
    routing_and_policy::codex_sealed_history_stays_with_the_account_that_issued_it().await;
}

#[tokio::test]
async fn codex_sealed_history_finds_its_account_after_a_restart() {
    routing_and_policy::codex_sealed_history_finds_its_account_after_a_restart().await;
}

#[tokio::test]
async fn codex_sealed_history_opens_no_account_the_key_may_not_use() {
    routing_and_policy::codex_sealed_history_opens_no_account_the_key_may_not_use().await;
}

#[tokio::test]
async fn openai_api_direct_gets_no_ciphertext_of_another_account() {
    routing_and_policy::openai_api_direct_gets_no_ciphertext_of_another_account().await;
}

#[tokio::test]
async fn codex_sealed_history_of_unknown_origin_goes_to_one_account_only() {
    routing_and_policy::codex_sealed_history_of_unknown_origin_goes_to_one_account_only().await;
}

#[tokio::test]
async fn codex_sealed_argument_stays_known_to_its_session_without_the_label() {
    routing_and_policy::codex_sealed_argument_stays_known_to_its_session_without_the_label().await;
}

#[tokio::test]
async fn codex_sealed_history_survives_single_node_queue_wait_on_home_account() {
    routing_and_policy::codex_sealed_history_survives_single_node_queue_wait_on_home_account()
        .await;
}
