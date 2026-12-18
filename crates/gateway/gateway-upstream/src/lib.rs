pub mod agent_sessions;
pub mod api_direct;
pub mod cluster_direct;
pub mod codex_uds;
pub mod codex_ws;
pub mod crag_uds;
pub mod craggemini_client;
pub mod debug_log;
pub mod error;
pub mod failover;
pub mod gemini_timeout_scope;
mod gemini_turn;
pub mod google_ai_plan;
pub mod lease_guard;
pub mod log_fields;
pub mod media_materialize;
pub mod output_limiter;
pub mod pricing;
pub mod quota_headers;
pub mod routing_gates;
pub mod unified;

pub use agent_sessions::*;
pub use api_direct::*;
pub use cluster_direct::*;
pub use codex_uds::*;
pub use codex_ws::*;
pub use crag_uds::*;
pub use craggemini_client::*;
pub use debug_log::*;
pub use error::*;
pub use failover::*;
pub use google_ai_plan::*;
pub use lease_guard::*;
pub use log_fields::*;
pub use media_materialize::*;
pub use output_limiter::*;
pub use pricing::*;
pub use quota_headers::*;
pub use routing_gates::*;
pub use unified::*;

#[cfg(test)]
mod tests {
    mod cc_identity;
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
        ApiEndpointRecord, ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit,
        DrainStats, FleetSnapshotStore, InflightMeta, LogSink, RequestAttemptRow, RequestDebugRow,
        RoutingSnapshot, StoreError, UsageLogRow, VmRuntimeRecord,
    };
    use http::{HeaderMap, HeaderValue, Request, Response, StatusCode};
    use http_body_util::{BodyExt, StreamBody};
    use hyper::body::{Frame, Incoming};
    use hyper::server::conn::http1 as hyper_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::{
        AcquireRequest, ApiKeyScope, BackendNodeConfig, BootstrapRequest, ConfigSnapshot,
        MemberRole, ModelFamily, NodeCapacityConfig, NodeKey, NodeTelemetryUpdate, NodeType,
        PoolConfig, PoolMemberConfig, Provider, Role, TelemetryBatchRequest, TelemetrySource,
        WeightTierMode,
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

    fn claude_vm_engine(
        id: &str,
        initial_telemetry: Vec<NodeTelemetryUpdate>,
    ) -> Arc<SchedulerEngine> {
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
        afo_runtime: Option<Arc<gateway_store::AfoRuntimeSnapshot>>,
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
        fn afo_runtime(&self) -> Arc<gateway_store::AfoRuntimeSnapshot> {
            self.afo_runtime
                .clone()
                .unwrap_or_else(|| Arc::new(gateway_store::AfoRuntimeSnapshot::default()))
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
            self.merges.lock().unwrap().push((
                parent_request_id.to_owned(),
                duration_ms,
                continuation,
            ));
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

    fn sample_unified_ctx(
        req_id: &str,
        raw_body: Bytes,
        headers: HeaderMap,
    ) -> UnifiedRequestContext {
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

    #[tokio::test]
    async fn lease_guard_drop_releases_lease_automatically() {
        let engine = sample_engine_with_claude_vm();
        let acquired = engine
            .acquire(AcquireRequest {
                request_id: CompactString::const_new("req-guard-1"),
                attempt_no: 1,
                controller_epoch: CompactString::const_new("ep-1"),
                min_config_version: 1,
                origin_pool_id: CompactString::const_new("__virtual_claude__"),
                jev_downgrade_pool_id: None,
                api_key_scope: ApiKeyScope {
                    api_key_id: CompactString::const_new("ak_test"),
                    allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
                    default_pool_id: Some(CompactString::const_new("__virtual_claude__")),
                    ..Default::default()
                },
                model: CompactString::const_new("claude-sonnet-4-6"),
                model_family: ModelFamily::Claude,
                protocol: CompactString::const_new("anthropic.messages"),
                machine_id: None,
                session_id: CompactString::const_new("sess-1"),
                legacy_session_id: None,
                session_id_source: None,
                parent_session_id: None,
                is_ephemeral_probe: false,
                no_queue: false,
                is_admin_diagnostic: false,
                pin_node_key: None,
                exclude_nodes: vec![],
                keep_pin_on_model_gate: false,
                model_gated_node_keys: vec![],
                skip_session_gate: false,
                session_affinity_first: true,
                continuing_node_keys: vec![],
                quota_group: None,
                is_large_cold: false,
                estimated_uncached_tokens: None,
                is_fable_model: false,
                model_group: None,
                bypass_model_group_quota: false,
                ..Default::default()
            })
            .await
            .expect("acquire should succeed");

        assert_eq!(engine.health().active_leases, 1);
        {
            let guard = LeaseGuard::new(Arc::clone(&engine), acquired.lease_id.clone());
            assert_eq!(guard.lease_id(), &acquired.lease_id);
        }
        assert_eq!(engine.health().active_leases, 0);
    }

    #[test]
    fn passive_quota_headers_write_under_dataplane_source() {
        let engine = sample_engine_with_claude_vm();
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);

        let mut headers = HeaderMap::new();
        headers.insert(
            "anthropic-ratelimit-unified-5h-utilization",
            HeaderValue::from_static("0.72"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-7d-utilization",
            HeaderValue::from_static("45"),
        );
        let future_reset_sec = (engine.now_ms() / 1000) + 3600;
        headers.insert(
            "anthropic-ratelimit-unified-5h-reset",
            HeaderValue::from_str(&future_reset_sec.to_string()).unwrap(),
        );

        let resp = apply_passive_quota_headers(
            &engine,
            CompactString::const_new("claude_vm:vm1"),
            &headers,
        )
        .expect("should produce update");
        assert!(resp.ok);
        assert_eq!(resp.updated, 1);

        let live = engine.live_snapshot();
        let vm1 = live
            .nodes
            .iter()
            .find(|n| n.node_key.as_str() == "claude_vm:vm1")
            .unwrap();
        assert!((vm1.quota_util_5h_pct - 72.0).abs() < 0.01);
        assert!((vm1.quota_util_7d_pct - 45.0).abs() < 0.01);
    }

    /// The official `/usage` probe admission bridge end to end: a persisted probe row whose
    /// official window reads rejected/100% (the wrap-kernel path never flows passive headers)
    /// must drive the engine's existing quota gate through a `DataPlane` telemetry batch, and
    /// a later recovery probe must reopen the node.
    #[test]
    fn official_probe_admission_gates_and_recovers() {
        use vm2_sched_helpers::dataplane::quota_oauth::official_quota_admission;

        // A dedicated engine whose node carries an account session key: the sample-cache
        // path (and its official-probe guard) only runs for nodes that have one, so the
        // shared fixture (key=None) would exercise nothing. Production shape has the key.
        let engine = {
            let engine = SchedulerEngine::new(EngineOptions::default());
            let snap = ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("claude_vm:vm1"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm1"),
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
                    account_session_key: Some(CompactString::const_new("claude_vm:vm1")),
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                }],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("claude_vm:vm1"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm1"),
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
                controller_epoch: CompactString::const_new("ep-official-e2e"),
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
        };
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
        let future_reset_ms = engine.now_ms() + 3_600_000;
        let future_reset_iso = {
            let mut buf = String::new();
            let secs = future_reset_ms / 1000;
            // RFC 3339 via the shared helper for readability of the failure diff.
            let _ = secs;
            let iso = vm2_sched_helpers::dataplane::window::iso(future_reset_ms as f64);
            iso.clone_into(&mut buf);
            buf
        };

        // 1. Blocked: probe says rejected/100% with a future reset, header sample is older.
        let unified = serde_json::json!({
            "official": { "5h": { "utilization": 1.0, "reset": future_reset_iso, "status": "rejected" } },
            "headers": { "5h": { "utilization": 0.30, "reset": future_reset_iso, "status": "allowed" } },
            "quota_observed_at": {
                "official": { "5h": future_reset_iso },
                "headers": { "5h": "2020-01-01T00:00:00.000Z" },
            },
        });
        let facts =
            official_quota_admission(Some(&unified), engine.now_ms()).expect("probe must block");
        let source = TelemetrySource::DataPlane;
        engine.update_telemetry_from(
            source,
            TelemetryBatchRequest {
                source,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: CompactString::const_new("claude_vm:vm1"),
                    quota_util_5h_pct: facts.util_5h_pct,
                    quota_util_7d_pct: facts.util_7d_pct,
                    quota_reset_5h_at_ms: facts.reset_5h_at_ms.map(Some),
                    quota_reset_7d_at_ms: facts.reset_7d_at_ms.map(Some),
                    quota_official_probe: Some(true),
                    ..Default::default()
                }],
            },
        );

        let live = engine.live_snapshot();
        let vm1 = live
            .nodes
            .iter()
            .find(|n| n.node_key.as_str() == "claude_vm:vm1")
            .unwrap();
        assert!(
            (vm1.quota_util_5h_pct - 100.0).abs() < 0.01,
            "probe 100% installed"
        );
        // The official reading must stay out of the passive sample cache: a probe sample
        // merged back into `unified.headers` would look newer than the probe itself and
        // suppress every later probe for that window.
        assert!(
            engine
                .node_quota_samples("claude_vm:vm1", "claude_vm:vm1")
                .iter()
                .all(Option::is_none),
            "official probe must not enter the passive quota sample cache"
        );
        assert!(vm1.restricted, "quota gate must restrict the node");
        assert!(
            vm1.restrict_reasons
                .contains(&scheduler_proto::RestrictReason::QuotaGateReached),
            "gate reason must be QuotaGateReached, got {:?}",
            vm1.restrict_reasons
        );

        // 2. Recovery: a later probe reads the window healthy again at 30%.
        let recovered = serde_json::json!({
            "official": { "5h": { "utilization": 0.30, "reset": future_reset_iso, "status": "allowed" } },
            "headers": { "5h": { "utilization": 0.30, "reset": future_reset_iso, "status": "allowed" } },
            "quota_observed_at": {
                "official": { "5h": future_reset_iso },
                "headers": { "5h": "2020-01-01T00:00:00.000Z" },
            },
        });
        let facts = official_quota_admission(Some(&recovered), engine.now_ms())
            .expect("recovery probe must push the fresh reading");
        engine.update_telemetry_from(
            source,
            TelemetryBatchRequest {
                source,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: CompactString::const_new("claude_vm:vm1"),
                    quota_util_5h_pct: facts.util_5h_pct,
                    quota_util_7d_pct: facts.util_7d_pct,
                    quota_official_probe: Some(true),
                    ..Default::default()
                }],
            },
        );
        let live = engine.live_snapshot();
        let vm1 = live
            .nodes
            .iter()
            .find(|n| n.node_key.as_str() == "claude_vm:vm1")
            .unwrap();
        assert!(
            (vm1.quota_util_5h_pct - 30.0).abs() < 0.01,
            "recovery installed"
        );
        assert!(!vm1.restricted, "gate must reopen");
    }

    #[test]
    fn passive_auth_dead_401_locks_node_against_control_plane_overwrite() {
        let engine = sample_engine_with_claude_vm();
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);

        let headers = HeaderMap::new();
        let resp = apply_upstream_response_telemetry(
            &engine,
            CompactString::const_new("claude_vm:vm1"),
            StatusCode::UNAUTHORIZED,
            &headers,
            Some(r#"{"error":{"type":"authentication_error","message":"invalid_grant"}}"#),
        )
        .expect("401 auth_dead should emit dataplane telemetry");
        assert_eq!(resp.updated, 1);

        // ControlPlane push attempting to flip schedulable=true must be ignored.
        engine.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: CompactString::const_new("claude_vm:vm1"),
                    schedulable: Some(true),
                    quota_util_5h_pct: Some(5.0),
                    ..Default::default()
                }],
            },
        );

        let live = engine.live_snapshot();
        let vm1 = live
            .nodes
            .iter()
            .find(|n| n.node_key.as_str() == "claude_vm:vm1")
            .unwrap();
        assert!(!vm1.schedulable);
        assert_eq!(vm1.unschedulable_reason.as_deref(), Some("auth_dead"));
    }

    fn push_control_plane(
        engine: &SchedulerEngine,
        schedulable: bool,
        reason: Option<&'static str>,
    ) {
        engine.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: CompactString::const_new("claude_vm:vm1"),
                    schedulable: Some(schedulable),
                    unschedulable_reason: Some(reason.map(CompactString::const_new)),
                    ..Default::default()
                }],
            },
        );
    }

    fn vm1_state(engine: &SchedulerEngine) -> (bool, Option<String>) {
        let live = engine.live_snapshot();
        let vm1 = live
            .nodes
            .iter()
            .find(|n| n.node_key.as_str() == "claude_vm:vm1")
            .unwrap();
        (
            vm1.schedulable,
            vm1.unschedulable_reason.as_deref().map(str::to_owned),
        )
    }

    #[test]
    fn control_plane_credential_gate_is_lifted_by_control_plane_after_oauth_import() {
        // New slot: Node gate reports `no_credential` before the OAuth import, then
        // `schedulable=true` once the credential lands. The reason text contains
        // "credential" but it is the control plane's own verdict, not a dataplane lock.
        let engine = sample_engine_with_claude_vm();
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);

        push_control_plane(&engine, false, Some("no_credential"));
        assert_eq!(
            vm1_state(&engine),
            (false, Some("no_credential".to_owned()))
        );

        push_control_plane(&engine, true, None);
        assert_eq!(vm1_state(&engine), (true, None));
    }

    #[test]
    fn bootstrap_hydrated_no_credential_is_lifted_by_control_plane_after_oauth_import() {
        // A scheduler restart between slot creation and the OAuth import replays Node's `initial_telemetry`.
        // That payload is the control plane's own verdict, so the hydrated `no_credential` must be liftable.
        let engine = sample_engine_with_claude_vm_and_telemetry(vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            schedulable: Some(false),
            unschedulable_reason: Some(Some(CompactString::const_new("no_credential"))),
            ..Default::default()
        }]);
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
        assert_eq!(
            vm1_state(&engine),
            (false, Some("no_credential".to_owned()))
        );

        push_control_plane(&engine, true, None);
        assert_eq!(vm1_state(&engine), (true, None));
    }

    #[test]
    fn dataplane_auth_dead_after_control_plane_gate_still_locks() {
        let engine = sample_engine_with_claude_vm();
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);

        push_control_plane(&engine, false, Some("no_credential"));
        let headers = HeaderMap::new();
        apply_upstream_response_telemetry(
            &engine,
            CompactString::const_new("claude_vm:vm1"),
            StatusCode::UNAUTHORIZED,
            &headers,
            Some(r#"{"error":{"type":"authentication_error","message":"invalid_grant"}}"#),
        )
        .expect("401 auth_dead should emit dataplane telemetry");

        push_control_plane(&engine, true, None);
        let (schedulable, reason) = vm1_state(&engine);
        assert!(!schedulable);
        assert_eq!(reason.as_deref(), Some("auth_dead"));
    }

    #[test]
    fn rebootstrap_replay_does_not_lift_a_dataplane_auth_dead_lock() {
        // The data plane locked the node (401 `auth_dead`). A later re-bootstrap replays Node's telemetry, which can
        // carry a different reason (or none); the lock field alone must keep the control plane from lifting it.
        for replayed in [
            Some(Some(CompactString::const_new("no_credential"))),
            Some(None),
        ] {
            let engine = sample_engine_with_claude_vm();
            engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
            let headers = HeaderMap::new();
            apply_upstream_response_telemetry(
                &engine,
                CompactString::const_new("claude_vm:vm1"),
                StatusCode::UNAUTHORIZED,
                &headers,
                Some(r#"{"error":{"type":"authentication_error","message":"invalid_grant"}}"#),
            )
            .expect("401 auth_dead should emit dataplane telemetry");
            assert_eq!(vm1_state(&engine), (false, Some("auth_dead".to_owned())));

            engine.bootstrap(BootstrapRequest {
                controller_epoch: CompactString::const_new("ep-3"),
                role: Role::Leader,
                config_version: Some(1),
                config_snapshot: engine.config_snapshot().raw.clone(),
                initial_telemetry: vec![NodeTelemetryUpdate {
                    node_key: CompactString::const_new("claude_vm:vm1"),
                    schedulable: Some(false),
                    unschedulable_reason: Some(replayed.clone().flatten())
                        .filter(|_| replayed.is_some()),
                    ..Default::default()
                }],
                ..Default::default()
            });
            push_control_plane(&engine, true, None);
            let (schedulable, _) = vm1_state(&engine);
            assert!(
                !schedulable,
                "replayed reason {replayed:?} must not unlock a dataplane auth_dead lock"
            );
        }
    }

    #[test]
    fn google_403_auth_dead_and_permanent_ban_bodies_lock_dataplane_and_classify_correctly() {
        use scheduler_proto::ErrorClass;

        let headers = HeaderMap::new();
        let now = 1_750_000_000_000u64;

        // 1. VALIDATION_REQUIRED 403 -> auth_dead + AuthError
        let verify_cls = classify_upstream_http_response(
            StatusCode::FORBIDDEN,
            &headers,
            Some(
                r#"{"error":{"code":403,"message":"VALIDATION_REQUIRED","status":"PERMISSION_DENIED"}}"#,
            ),
            now,
        );
        assert!(verify_cls.auth_dead);
        assert_eq!(verify_cls.error_class, ErrorClass::AuthError);

        // 2. TOS_VIOLATION / ACCOUNT_SUSPENDED / gemini_account_ineligible / plain-text TOS 403 -> auth_dead + PermanentBan
        for body in [
            r#"{"error":{"reason":"TOS_VIOLATION","message":"Account disabled"}}"#,
            r#"{"error":{"code":"gemini_account_ineligible","reason":"ACCOUNT_SUSPENDED"}}"#,
            r#"{"code":"account_tos_disabled"}"#,
            r#"{"error":{"code":403,"message":"This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product.","status":"PERMISSION_DENIED"}}"#,
            r#"{"error":{"message":"该账号因违反服务条款已停用"}}"#,
            r#"{"error":{"message":"This account has been suspended"}}"#,
        ] {
            let cls =
                classify_upstream_http_response(StatusCode::FORBIDDEN, &headers, Some(body), now);
            assert!(cls.auth_dead, "body should trigger auth_dead: {body}");
            assert_eq!(
                cls.error_class,
                ErrorClass::PermanentBan,
                "confirmed ban body must classify as PermanentBan: {body}"
            );
        }

        // 3. Proxy edge HTML 403 must NOT falsely lock credentials
        let edge_cls = classify_upstream_http_response(
            StatusCode::FORBIDDEN,
            &headers,
            Some("<!doctype html><html>Cloudflare Just a moment</html>"),
            now,
        );
        assert!(!edge_cls.auth_dead);

        // 4. apply_upstream_response_telemetry locks GeminiEnv against ControlPlane overwrite
        let engine = SchedulerEngine::new(EngineOptions::default());
        let g1 = BackendNodeConfig {
            node_key: CompactString::const_new("gemini_env:g1"),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::const_new("g1"),
            provider: Provider::Google,
            protocol: Some(CompactString::const_new("google")),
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
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-gem"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![g1],
                pools: vec![],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
            ..Default::default()
        });
        engine.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);

        let resp = apply_upstream_response_telemetry(
            &engine,
            CompactString::const_new("gemini_env:g1"),
            StatusCode::FORBIDDEN,
            &headers,
            Some(r#"{"error":{"reason":"TOS_VIOLATION"}}"#),
        )
        .expect("Google 403 TOS_VIOLATION must emit dataplane auth_dead telemetry");
        assert_eq!(resp.updated, 1);

        engine.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: CompactString::const_new("gemini_env:g1"),
                    schedulable: Some(true),
                    ..Default::default()
                }],
            },
        );
        let live = engine.live_snapshot();
        let node = live
            .nodes
            .iter()
            .find(|n| n.node_key.as_str() == "gemini_env:g1")
            .unwrap();
        assert!(!node.schedulable);
        assert_eq!(node.unschedulable_reason.as_deref(), Some("auth_dead"));
    }

    #[tokio::test]
    async fn crag_uds_streaming_and_pool_reuse() {
        let sock_guard = unique_uds_path("stream");
        let listener = UnixListener::bind(&sock_guard.0).expect("bind uds");
        let hits = Arc::new(AtomicUsize::new(0));
        let seen_token = Arc::new(Mutex::new(String::new()));
        let seen_body = Arc::new(Mutex::new(String::new()));

        let srv_hits = Arc::clone(&hits);
        let srv_tok = Arc::clone(&seen_token);
        let srv_body = Arc::clone(&seen_body);
        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits = Arc::clone(&srv_hits);
                let tok = Arc::clone(&srv_tok);
                let body_store = Arc::clone(&srv_body);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hits = Arc::clone(&hits);
                        let tok = Arc::clone(&tok);
                        let body_store = Arc::clone(&body_store);
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            if let Some(v) = req.headers().get(HEADER_KIN_INTERNAL_TOKEN) {
                                *tok.lock().unwrap() = v.to_str().unwrap_or("").to_owned();
                            }
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            *body_store.lock().unwrap() =
                                String::from_utf8_lossy(&bytes).into_owned();

                            let chunks = vec![
                                Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                    b"event: message_start\ndata: {\"type\":\"message_start\"}\n\n",
                                ))),
                                Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                    b"event: content_block_delta\ndata: {\"delta\":{\"text\":\"hi\"}}\n\n",
                                ))),
                            ];
                            let body = StreamBody::new(futures_util::stream::iter(chunks));
                            let resp = Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .header("anthropic-ratelimit-unified-5h-utilization", "0.42")
                                .body(body)
                                .unwrap();
                            Ok::<_, Infallible>(resp)
                        }
                    });
                    let _ = hyper_http1::Builder::new()
                        .keep_alive(true)
                        .serve_connection(io, svc)
                        .await;
                });
            }
        });

        let token_path = PathBuf::from("/virtual/vm1/internal.token");
        let mut fleet = MockFleetStore::default();
        fleet
            .tokens
            .insert(token_path.clone(), Arc::from("secret-uds-token-123"));
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_socket: Some(sock_guard.0.clone()),
            worker_token_file: Some(token_path),
            ..Default::default()
        };
        let client = CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::new(fleet),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        );

        let raw_body = Bytes::from_static(br#"{"model":"claude-sonnet-4-6","stream":true}"#);
        let dispatch_req = CragDispatchRequest {
            request_id: CompactString::const_new("req-uds-1"),
            gateway_request_id: Some(CompactString::const_new("gw-1")),
            tenant_id: Some(CompactString::const_new("user_1")),
            request_path: DEFAULT_CRAG_MESSAGES_PATH.to_owned(),
            stream: true,
            delivery_mode: SseMode::Realtime,
            headers: BTreeMap::new(),
            raw_body_bytes: raw_body,
            fallback_body_json: None,
            queue_wait_ms: 0,
            first_byte_timeout_ms: 5_000,
            stream_idle_timeout_ms: 5_000,
            native_handoff_v1: false,
            provider_result_v2: true,
            cache_ttl: None,
            preserve_cache_breakpoints: None,
            virtual_cwd: None,
            caller_cwd: None,
            first_user_prefix: None,
            slot_switched: None,
            is_tool_continuation: None,
            builtin_task_kind: None,
            compaction_trigger: None,
            now_sec: Some(1_770_000_000),
        };

        let mut resp = client
            .dispatch_messages(&vm, &dispatch_req)
            .await
            .expect("uds dispatch should succeed");
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(
            resp.headers
                .get("anthropic-ratelimit-unified-5h-utilization")
                .unwrap(),
            "0.42"
        );

        let mut received = Vec::new();
        while let Some(chunk) = resp.body.next_chunk().await {
            received.extend_from_slice(&chunk.unwrap());
        }
        let text = String::from_utf8(received).unwrap();
        assert!(text.contains("message_start"));
        assert!(text.contains("\"text\":\"hi\""));
        assert_eq!(seen_token.lock().unwrap().as_str(), "secret-uds-token-123");

        let env_json: serde_json::Value =
            serde_json::from_str(&seen_body.lock().unwrap()).expect("valid envelope json");
        assert_eq!(env_json["request_id"], "req-uds-1");
        assert_eq!(env_json["delivery_mode"], "realtime");
        assert_eq!(env_json["gateway_policy"]["provider_result_v2"], true);
        assert_eq!(env_json["body"]["model"], "claude-sonnet-4-6");

        // Clean EOF returns persistent connection to UDS pool.
        assert_eq!(client.pooled_idle_connections(&sock_guard.0), 1);

        // Second request reuses the pooled connection cleanly.
        let mut resp2 = client
            .dispatch_messages(&vm, &dispatch_req)
            .await
            .expect("second uds dispatch should succeed");
        let _ = resp2.body.collect_bounded(65536).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(client.pooled_idle_connections(&sock_guard.0), 1);

        server_task.abort();
    }

    #[tokio::test]
    async fn crag_uds_license_denied_is_fail_closed() {
        let sock_guard = unique_uds_path("license-deny");
        let listener = UnixListener::bind(&sock_guard.0).expect("bind uds");
        let hits = Arc::new(AtomicUsize::new(0));
        let srv_hits = Arc::clone(&hits);
        let server_task = tokio::spawn(async move {
            while let Ok((_stream, _)) = listener.accept().await {
                srv_hits.fetch_add(1, Ordering::SeqCst);
            }
        });

        let token_path = PathBuf::from("/virtual/vm1/internal.token");
        let mut fleet = MockFleetStore::default();
        fleet.tokens.insert(token_path.clone(), Arc::from("tok"));
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_socket: Some(sock_guard.0.clone()),
            worker_token_file: Some(token_path),
            ..Default::default()
        };
        let client = CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::new(fleet),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Denied {
                code: CompactString::const_new("license_expired"),
                status: 403,
                message: "CRAG slot license expired".to_owned(),
            })),
        );

        let req = CragDispatchRequest {
            request_id: CompactString::const_new("req-deny-1"),
            gateway_request_id: None,
            tenant_id: None,
            request_path: DEFAULT_CRAG_MESSAGES_PATH.to_owned(),
            stream: true,
            delivery_mode: SseMode::Realtime,
            headers: BTreeMap::new(),
            raw_body_bytes: Bytes::from_static(br#"{"model":"claude-sonnet-4-6"}"#),
            fallback_body_json: None,
            queue_wait_ms: 0,
            first_byte_timeout_ms: 2_000,
            stream_idle_timeout_ms: 2_000,
            native_handoff_v1: false,
            provider_result_v2: false,
            cache_ttl: None,
            preserve_cache_breakpoints: None,
            virtual_cwd: None,
            caller_cwd: None,
            first_user_prefix: None,
            slot_switched: None,
            is_tool_continuation: None,
            builtin_task_kind: None,
            compaction_trigger: None,
            now_sec: Some(1_770_000_000),
        };

        let err = client
            .dispatch_messages(&vm, &req)
            .await
            .err()
            .expect("denied license must fail-closed");
        match err {
            GatewayError::Blocked {
                http_status, code, ..
            } => {
                assert_eq!(http_status, 403);
                assert_eq!(code.as_str(), "license_expired");
            }
            other => panic!("expected GatewayError::Blocked, got {other:?}"),
        }
        // Fail-closed: socket was NEVER even dialed!
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        server_task.abort();
    }

    #[tokio::test]
    async fn api_direct_streaming_proxy_pool_reuse_and_dataplane_quota_writeback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_headers = Arc::new(Mutex::new(HeaderMap::new()));
        let seen_raw_body = Arc::new(Mutex::new(Bytes::new()));

        let srv_hdrs = Arc::clone(&seen_headers);
        let srv_body = Arc::clone(&seen_raw_body);
        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hdrs = Arc::clone(&srv_hdrs);
                let body_store = Arc::clone(&srv_body);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hdrs = Arc::clone(&hdrs);
                        let body_store = Arc::clone(&body_store);
                        async move {
                            *hdrs.lock().unwrap() = req.headers().clone();
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            *body_store.lock().unwrap() = bytes;

                            let chunks = vec![
                                Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                    b"data: {\"type\":\"message_start\"}\n\n",
                                ))),
                                Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                    b"data: {\"type\":\"message_stop\"}\n\n",
                                ))),
                            ];
                            let resp = Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .header("anthropic-ratelimit-unified-5h-utilization", "0.84")
                                .header("anthropic-ratelimit-unified-7d-utilization", "0.31")
                                .body(StreamBody::new(futures_util::stream::iter(chunks)))
                                .unwrap();
                            Ok::<_, Infallible>(resp)
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let client = ApiDirectClient::default();

        // Verify proxy + TLS mode pool key normalization and reuse.
        let _c1 = client.client_for_proxy(None).unwrap();
        let _c2 = client.client_for_proxy(Some("")).unwrap();
        let _c3 = client.client_for_proxy(Some("direct")).unwrap();
        assert_eq!(client.cached_pool_len(), 1);
        let _c4 = client
            .client_for_proxy(Some("socks5h://127.0.0.1:10808"))
            .unwrap();
        assert_eq!(client.cached_pool_len(), 2);
        let _c5 = client
            .client_for_proxy_with_tls(None, UpstreamTlsMode::InsecureSkipVerify)
            .unwrap();
        assert_eq!(client.cached_pool_len(), 3);

        let mut ep_headers = BTreeMap::new();
        ep_headers.insert(
            "anthropic-beta".to_owned(),
            "interleaved-thinking-2025-05-14".to_owned(),
        );
        let endpoint = ApiEndpointRecord {
            id: CompactString::const_new("ep1"),
            node_key: CompactString::const_new("api_endpoint:ep1"),
            base_url: format!("http://{addr}"),
            api_key: "sk-ant-upstream-key".to_owned(),
            protocol: CompactString::const_new("anthropic"),
            proxy_url: None,
            headers: ep_headers,
            body_policy: None,
            model_map: BTreeMap::new(),
            enabled: true,
            ..Default::default()
        };

        let mut builder_headers = HeaderMap::new();
        builder_headers.insert(
            "anthropic-beta",
            HeaderValue::from_static("interleaved-thinking-2025-05-14,prompt-caching-2024-07-31"),
        );
        builder_headers.insert("x-app", HeaderValue::from_static("claude-code"));

        let raw_body = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","stream":true,"messages":[{"role":"user","content":"ping"}]}"#,
        );
        let mut resp = client
            .dispatch_typed_http(
                &endpoint,
                "/v1/messages?beta=true",
                "claude-sonnet-4-6".to_owned(),
                raw_body.clone(),
                builder_headers,
                UpstreamTlsMode::Default,
                Duration::from_secs(5),
                Duration::from_secs(5),
            )
            .await
            .expect("api-direct typed HTTP dispatch should succeed");

        assert_eq!(resp.status, StatusCode::OK);
        let streamed = resp.body.collect_bounded(65536).await.unwrap();
        assert!(String::from_utf8_lossy(&streamed).contains("message_stop"));

        // Exact raw bytes forwarded without double JSON.stringify!
        assert_eq!(*seen_raw_body.lock().unwrap(), raw_body);

        // Endpoint auth + builder headers verified.
        let hdrs = seen_headers.lock().unwrap().clone();
        assert_eq!(hdrs.get("x-api-key").unwrap(), "sk-ant-upstream-key");
        assert!(hdrs.get(http::header::AUTHORIZATION).is_none());
        assert_eq!(hdrs.get("x-app").unwrap(), "claude-code");
        let beta = hdrs.get("anthropic-beta").unwrap().to_str().unwrap();
        assert!(beta.contains("interleaved-thinking-2025-05-14"));

        // Apply passive quota headers to SchedulerEngine under TelemetrySource::DataPlane.
        let engine = engine_with_api_endpoints(&["ep1"]);
        let upd = apply_upstream_response_telemetry(
            &engine,
            CompactString::const_new("api_endpoint:ep1"),
            resp.status,
            &resp.headers,
            None,
        )
        .expect("should apply quota headers");
        assert_eq!(upd.updated, 1);

        let live = engine.live_snapshot();
        let ep1 = live
            .nodes
            .iter()
            .find(|n| n.node_key.as_str() == "api_endpoint:ep1")
            .unwrap();
        assert!((ep1.quota_util_5h_pct - 84.0).abs() < 0.01);
        assert!((ep1.quota_util_7d_pct - 31.0).abs() < 0.01);

        server_task.abort();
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
    async fn failover_pre_commit_switch_across_two_nodes_and_account_cap() {
        let h1 = Arc::new(AtomicUsize::new(0));
        let h2 = Arc::new(AtomicUsize::new(0));
        let h3 = Arc::new(AtomicUsize::new(0));

        // ep1 returns 429 + 5h=99% quota header; ep2 returns 200 SSE stream; ep3 is unused.
        let (url1, t1) = spawn_mock_http_endpoint(
            StatusCode::TOO_MANY_REQUESTS,
            vec![
                ("anthropic-ratelimit-unified-5h-utilization", "0.99"),
                ("anthropic-ratelimit-unified-5h-status", "rejected"),
                ("retry-after", "30"),
            ],
            vec![
                br#"{"type":"error","error":{"type":"rate_limit_error","message":"rate limited"}}"#,
            ],
            Arc::clone(&h1),
        )
        .await;
        let (url2, t2) = spawn_mock_http_endpoint(
            StatusCode::OK,
            vec![
                ("content-type", "text/event-stream"),
                ("anthropic-ratelimit-unified-5h-utilization", "0.25"),
            ],
            vec![
                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_s1\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
                b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
                b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ],
            Arc::clone(&h2),
        )
        .await;
        let (url3, t3) = spawn_mock_http_endpoint(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            vec![b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"],
            Arc::clone(&h3),
        )
        .await;

        let engine = engine_with_api_endpoints(&["ep1", "ep2", "ep3"]);
        let mut fleet = MockFleetStore::default();
        for (id, url) in [("ep1", url1), ("ep2", url2), ("ep3", url3)] {
            fleet.endpoints.insert(
                id.to_owned(),
                Arc::new(ApiEndpointRecord {
                    id: CompactString::from(id),
                    node_key: CompactString::from(format!("api_endpoint:{id}")),
                    base_url: url,
                    api_key: "sk-test".to_owned(),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..Default::default()
                }),
            );
        }
        let auth_store = Arc::new(MockAuthStore::default());
        let log_sink = Arc::new(MockLogSink::default());
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);

        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            auth_store.clone(),
            Arc::clone(&fleet_arc),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig {
                max_accounts_per_request: 2,
                max_account_switches: 2,
                max_same_account_retries: 0,
                ..Default::default()
            },
        );

        let out = runner
            .execute_unified(sample_unified_stream_ctx(
                "req-switch-1",
                "claude-sonnet-4-6",
            ))
            .await
            .expect("failover should succeed on ep2");
        let UnifiedExecutionOutcome::Stream(resp) = out else {
            panic!("expected Stream outcome, got {out:?}");
        };
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(resp.selected_node.as_deref(), Some("api_endpoint:ep2"));
        let body = collect_rx_bytes(resp.body_rx).await;
        assert!(String::from_utf8_lossy(&body).contains("message_stop"));

        wait_until_zero_leases(&engine, 1000).await;
        assert_eq!(engine.health().active_leases, 0);
        assert_eq!(h1.load(Ordering::SeqCst), 1);
        assert_eq!(h2.load(Ordering::SeqCst), 1);
        assert_eq!(h3.load(Ordering::SeqCst), 0);

        // Passive quota write-back updated both ep1 (99%) and ep2 (25%) via DataPlane.
        let live = engine.live_snapshot();
        let ep1_snap = live
            .nodes
            .iter()
            .find(|n| n.node_key == "api_endpoint:ep1")
            .unwrap();
        let ep2_snap = live
            .nodes
            .iter()
            .find(|n| n.node_key == "api_endpoint:ep2")
            .unwrap();
        assert!((ep1_snap.quota_util_5h_pct - 99.0).abs() < 0.01);
        assert!((ep2_snap.quota_util_5h_pct - 25.0).abs() < 0.01);

        // Telemetry + billing + inflight cleanup verified.
        assert_eq!(log_sink.attempts.lock().unwrap().len(), 2);
        assert_eq!(log_sink.usage.lock().unwrap().len(), 1);
        assert!(log_sink.inflight.lock().unwrap().is_empty());
        assert_eq!(auth_store.deltas.lock().unwrap().len(), 1);

        t1.abort();
        t2.abort();
        t3.abort();
    }

    #[tokio::test]
    async fn fable_7d_oi_429_cools_only_group_fable_on_the_node_and_fails_over() {
        let h1 = Arc::new(AtomicUsize::new(0));
        let h2 = Arc::new(AtomicUsize::new(0));
        let reset = "4102444800"; // 2100-01-01T00:00:00Z, far beyond any ladder step

        // ep1: Fable window rejected, 5h/7d still allowed. ep2: healthy.
        let (url1, t1) = spawn_mock_http_endpoint(
            StatusCode::TOO_MANY_REQUESTS,
            vec![
                ("anthropic-ratelimit-unified-5h-status", "allowed"),
                ("anthropic-ratelimit-unified-5h-utilization", "0.0"),
                ("anthropic-ratelimit-unified-7d-status", "allowed"),
                ("anthropic-ratelimit-unified-7d-utilization", "0.55"),
                ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
                ("anthropic-ratelimit-unified-7d_oi-reset", reset),
                (
                    "anthropic-ratelimit-unified-representative-claim",
                    "seven_day_overage_included",
                ),
            ],
            vec![
                br#"{"type":"error","error":{"type":"rate_limit_error","message":"Rate limited"}}"#,
            ],
            Arc::clone(&h1),
        )
        .await;
        let (url2, t2) = spawn_mock_http_endpoint(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            vec![
                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_f1\",\"model\":\"claude-fable-5-2\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
                b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ],
            Arc::clone(&h2),
        )
        .await;

        let engine = engine_with_api_endpoints(&["ep1", "ep2"]);
        let mut fleet = MockFleetStore::default();
        for (id, url) in [("ep1", url1), ("ep2", url2)] {
            fleet.endpoints.insert(
                id.to_owned(),
                Arc::new(ApiEndpointRecord {
                    id: CompactString::from(id),
                    node_key: CompactString::from(format!("api_endpoint:{id}")),
                    base_url: url,
                    api_key: "sk-test".to_owned(),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..Default::default()
                }),
            );
        }
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig {
                max_accounts_per_request: 2,
                max_account_switches: 2,
                max_same_account_retries: 0,
                ..Default::default()
            },
        );

        let out = runner
            .execute_unified(sample_unified_stream_ctx(
                "req-fable-oi-1",
                "claude-fable-5-2",
            ))
            .await
            .expect("Fable request must fail over to ep2");
        let UnifiedExecutionOutcome::Stream(resp) = out else {
            panic!("expected Stream outcome, got {out:?}");
        };
        assert_eq!(resp.selected_node.as_deref(), Some("api_endpoint:ep2"));
        let _ = collect_rx_bytes(resp.body_rx).await;
        wait_until_zero_leases(&engine, 1000).await;
        assert_eq!(h1.load(Ordering::SeqCst), 1);

        // ep1 is cooled for the Fable family only: the node itself stays open.
        let live = engine.live_snapshot();
        let ep1 = live
            .nodes
            .iter()
            .find(|n| n.node_key == "api_endpoint:ep1")
            .unwrap();
        assert_eq!(
            ep1.node_cooldown_until_ms, 0,
            "node-wide cooldown must not be set"
        );
        assert_eq!(ep1.active_model_cooldowns, 1);
        assert_eq!(ep1.model_cooldowns[0].model_scope, "group:fable");

        t1.abort();
        t2.abort();
    }

    #[tokio::test]
    async fn failover_respects_max_accounts_per_request_cap() {
        let h1 = Arc::new(AtomicUsize::new(0));
        let h2 = Arc::new(AtomicUsize::new(0));
        let h3 = Arc::new(AtomicUsize::new(0));

        let (url1, t1) = spawn_mock_http_endpoint(
            StatusCode::from_u16(529).unwrap(),
            vec![],
            vec![br#"{"type":"error","error":{"type":"overloaded_error","message":"busy 1"}}"#],
            Arc::clone(&h1),
        )
        .await;
        let (url2, t2) = spawn_mock_http_endpoint(
            StatusCode::from_u16(529).unwrap(),
            vec![],
            vec![br#"{"type":"error","error":{"type":"overloaded_error","message":"busy 2"}}"#],
            Arc::clone(&h2),
        )
        .await;
        let (url3, t3) = spawn_mock_http_endpoint(
            StatusCode::OK,
            vec![],
            vec![b"data: {\"type\":\"message_stop\"}\n\n"],
            Arc::clone(&h3),
        )
        .await;

        let engine = engine_with_api_endpoints(&["ep1", "ep2", "ep3"]);
        let mut fleet = MockFleetStore::default();
        for (id, url) in [("ep1", url1), ("ep2", url2), ("ep3", url3)] {
            fleet.endpoints.insert(
                id.to_owned(),
                Arc::new(ApiEndpointRecord {
                    id: CompactString::from(id),
                    node_key: CompactString::from(format!("api_endpoint:{id}")),
                    base_url: url,
                    api_key: "sk-test".to_owned(),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..Default::default()
                }),
            );
        }
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig {
                max_accounts_per_request: 2,
                max_account_switches: 3,
                max_same_account_retries: 0,
                ..Default::default()
            },
        );

        let out = runner
            .execute_unified(sample_unified_stream_ctx("req-cap-1", "claude-sonnet-4-6"))
            .await
            .expect("should return terminal pool error response");
        let status = match out {
            UnifiedExecutionOutcome::Immediate(resp) => resp.status,
            UnifiedExecutionOutcome::Stream(resp) => resp.status,
            UnifiedExecutionOutcome::FallbackToNode => panic!("unexpected FallbackToNode"),
        };
        assert!(
            matches!(status.as_u16(), 429 | 503 | 529),
            "expected terminal 429/503/529 pool error, got {status}"
        );
        assert_eq!(h1.load(Ordering::SeqCst), 1);
        assert_eq!(h2.load(Ordering::SeqCst), 1);
        // Hard cap: max_accounts_per_request = 2 -> ep3 MUST NOT be called!
        assert_eq!(h3.load(Ordering::SeqCst), 0);
        assert_eq!(engine.health().active_leases, 0);

        t1.abort();
        t2.abort();
        t3.abort();
    }

    #[tokio::test]
    async fn failover_post_commit_realtime_stops_switch() {
        use tokio::io::AsyncWriteExt;

        // ep1 writes HTTP 200 chunked headers + first SSE chunk, then drops TCP mid-chunk (invalid EOF)!
        let listener1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr1 = listener1.local_addr().unwrap();
        let h1 = Arc::new(AtomicUsize::new(0));
        let srv_h1 = Arc::clone(&h1);
        let t1 = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener1.accept().await {
                srv_h1.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                    let first_chunk = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_commit\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                        first_chunk.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(first_chunk).await;
                    let _ = sock.write_all(b"\r\n").await;
                    let _ = sock.flush().await;
                    // Give client time to commit on first chunk, then drop without terminating `0\r\n\r\n`!
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    drop(sock);
                });
            }
        });

        let h2 = Arc::new(AtomicUsize::new(0));
        let (url2, t2) = spawn_mock_http_endpoint(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            vec![b"data: {\"type\":\"message_stop\"}\n\n"],
            Arc::clone(&h2),
        )
        .await;

        let engine = engine_with_api_endpoints(&["ep1", "ep2"]);
        let mut fleet = MockFleetStore::default();
        fleet.endpoints.insert(
            "ep1".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep1"),
                node_key: CompactString::const_new("api_endpoint:ep1"),
                base_url: format!("http://{addr1}"),
                api_key: "sk-1".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
        fleet.endpoints.insert(
            "ep2".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep2"),
                node_key: CompactString::const_new("api_endpoint:ep2"),
                base_url: url2,
                api_key: "sk-2".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );

        let log_sink = Arc::new(MockLogSink::default());
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig {
                delivery_mode: SseMode::Realtime,
                ..Default::default()
            },
        );

        let out = runner
            .execute_unified(sample_unified_stream_ctx(
                "req-commit-1",
                "claude-sonnet-4-6",
            ))
            .await
            .expect("realtime should commit and return 200 stream");
        let UnifiedExecutionOutcome::Stream(resp) = out else {
            panic!("expected Stream outcome, got {out:?}");
        };
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(resp.selected_node.as_deref(), Some("api_endpoint:ep1"));

        let body = collect_rx_bytes(resp.body_rx).await;
        assert!(String::from_utf8_lossy(&body).contains("message_start"));

        wait_until_zero_leases(&engine, 1000).await;
        assert_eq!(engine.health().active_leases, 0);
        // Commit-stops-switch: ep2 MUST NOT be called after ep1 committed!
        assert_eq!(h1.load(Ordering::SeqCst), 1);
        assert_eq!(h2.load(Ordering::SeqCst), 0);

        let attempts = log_sink.attempts.lock().unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].downstream_committed, Some(1));
        assert_eq!(attempts[0].terminal_state.as_deref(), Some("incomplete"));

        t1.abort();
        t2.abort();
    }

    #[tokio::test]
    async fn failover_upstream_400_and_refusal_are_non_retryable() {
        let h1 = Arc::new(AtomicUsize::new(0));
        let h2 = Arc::new(AtomicUsize::new(0));
        let (url1, t1) = spawn_mock_http_endpoint(
            StatusCode::BAD_REQUEST,
            vec![("content-type", "application/json")],
            vec![br#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: invalid"}}"#],
            Arc::clone(&h1),
        )
        .await;
        let (url2, t2) = spawn_mock_http_endpoint(
            StatusCode::OK,
            vec![],
            vec![b"data: {}\n\n"],
            Arc::clone(&h2),
        )
        .await;

        let engine = engine_with_api_endpoints(&["ep1", "ep2"]);
        let mut fleet = MockFleetStore::default();
        for (id, url) in [("ep1", url1), ("ep2", url2)] {
            fleet.endpoints.insert(
                id.to_owned(),
                Arc::new(ApiEndpointRecord {
                    id: CompactString::from(id),
                    node_key: CompactString::from(format!("api_endpoint:{id}")),
                    base_url: url,
                    api_key: "sk-test".to_owned(),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..Default::default()
                }),
            );
        }
        let log_sink = Arc::new(MockLogSink::default());
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );

        let out = runner
            .execute_unified(sample_unified_stream_ctx("req-400-1", "claude-sonnet-4-6"))
            .await
            .expect("400 should be returned directly");
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected Immediate 400 response, got {out:?}");
        };
        assert_eq!(resp.status, StatusCode::BAD_REQUEST);
        assert_eq!(h1.load(Ordering::SeqCst), 1);
        assert_eq!(h2.load(Ordering::SeqCst), 0);
        assert_eq!(engine.health().active_leases, 0);
        assert!(log_sink.inflight.lock().unwrap().is_empty());

        // Refusal 400 also must not retry.
        let h_ref1 = Arc::new(AtomicUsize::new(0));
        let h_ref2 = Arc::new(AtomicUsize::new(0));
        let (url_r1, tr1) = spawn_mock_http_endpoint(
            StatusCode::BAD_REQUEST,
            vec![("content-type", "application/json")],
            vec![br#"{"type":"error","error":{"type":"invalid_request_error","code":"refusal_guard","message":"violate our usage policy"}}"#],
            Arc::clone(&h_ref1),
        )
        .await;
        let (url_r2, tr2) = spawn_mock_http_endpoint(
            StatusCode::OK,
            vec![],
            vec![b"data: {}\n\n"],
            Arc::clone(&h_ref2),
        )
        .await;
        let engine_r = engine_with_api_endpoints(&["ep1", "ep2"]);
        let mut fleet_r = MockFleetStore::default();
        for (id, url) in [("ep1", url_r1), ("ep2", url_r2)] {
            fleet_r.endpoints.insert(
                id.to_owned(),
                Arc::new(ApiEndpointRecord {
                    id: CompactString::from(id),
                    node_key: CompactString::from(format!("api_endpoint:{id}")),
                    base_url: url,
                    api_key: "sk-test".to_owned(),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..Default::default()
                }),
            );
        }
        let log_r = Arc::new(MockLogSink::default());
        let fleet_r_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet_r);
        let runner_r = FailoverRunner::new(
            Arc::clone(&engine_r),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_r_arc),
            log_r.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_r_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );
        let out_r = runner_r
            .execute_unified(sample_unified_stream_ctx(
                "req-refusal-1",
                "claude-sonnet-4-6",
            ))
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_r) = out_r else {
            panic!("expected Immediate 400 refusal response, got {out_r:?}");
        };
        assert_eq!(resp_r.status, StatusCode::BAD_REQUEST);
        assert_eq!(h_ref1.load(Ordering::SeqCst), 1);
        assert_eq!(h_ref2.load(Ordering::SeqCst), 0);
        assert_eq!(engine_r.health().active_leases, 0);
        assert_eq!(
            log_r.usage.lock().unwrap()[0].final_state.as_deref(),
            Some("refusal")
        );

        t1.abort();
        t2.abort();
        tr1.abort();
        tr2.abort();
    }

    #[tokio::test]
    async fn failover_task_drop_and_client_disconnect_trigger_raii_lease_release() {
        use tokio::io::AsyncWriteExt;

        // Server A: accepts connection and hangs BEFORE writing response headers.
        let listener_hang = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_hang = listener_hang.local_addr().unwrap();
        let t_hang = tokio::spawn(async move {
            while let Ok((sock, _)) = listener_hang.accept().await {
                tokio::spawn(async move {
                    let _keep = sock;
                    tokio::time::sleep(Duration::from_secs(60)).await;
                });
            }
        });

        let engine = engine_with_api_endpoints(&["ep1"]);
        let mut fleet = MockFleetStore::default();
        fleet.endpoints.insert(
            "ep1".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep1"),
                node_key: CompactString::const_new("api_endpoint:ep1"),
                base_url: format!("http://{addr_hang}"),
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
        let log_sink = Arc::new(MockLogSink::default());
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = Arc::new(FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        ));

        // 1. Pre-header task abort -> LeaseGuard::drop guarantees 0 ghost leases.
        let r_clone = Arc::clone(&runner);
        let task = tokio::spawn(async move {
            let _ = r_clone
                .execute_unified(sample_unified_stream_ctx(
                    "req-abort-1",
                    "claude-sonnet-4-6",
                ))
                .await;
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while engine.health().active_leases == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(engine.health().active_leases, 1);

        task.abort();
        let _ = task.await;
        wait_until_zero_leases(&engine, 1000).await;
        assert_eq!(engine.health().active_leases, 0);
        assert!(log_sink.inflight.lock().unwrap().is_empty());

        // 2. Post-commit client disconnect (dropping body_rx while upstream hangs) -> 0 ghost leases.
        let listener_slow = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_slow = listener_slow.local_addr().unwrap();
        let t_slow = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener_slow.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                    let chunk = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_disc\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                        chunk.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(chunk).await;
                    let _ = sock.write_all(b"\r\n").await;
                    let _ = sock.flush().await;
                    // Hold stream open indefinitely after first chunk!
                    tokio::time::sleep(Duration::from_secs(60)).await;
                });
            }
        });

        let engine2 = engine_with_api_endpoints(&["ep1"]);
        let mut fleet2 = MockFleetStore::default();
        fleet2.endpoints.insert(
            "ep1".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep1"),
                node_key: CompactString::const_new("api_endpoint:ep1"),
                base_url: format!("http://{addr_slow}"),
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
        let log_sink2 = Arc::new(MockLogSink::default());
        let fleet2_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet2);
        let runner2 = FailoverRunner::new(
            Arc::clone(&engine2),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet2_arc),
            log_sink2.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet2_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );

        let out = runner2
            .execute_unified(sample_unified_stream_ctx(
                "req-disconnect-1",
                "claude-sonnet-4-6",
            ))
            .await
            .expect("should receive committed response");
        let UnifiedExecutionOutcome::Stream(mut resp) = out else {
            panic!("expected Stream outcome, got {out:?}");
        };
        let first = resp.body_rx.recv().await.expect("first chunk");
        assert!(String::from_utf8_lossy(&first).contains("message_start"));
        assert_eq!(engine2.health().active_leases, 1);

        // Simulate client disconnect by dropping body_rx.
        drop(resp);

        wait_until_zero_leases(&engine2, 1000).await;
        assert_eq!(engine2.health().active_leases, 0);
        assert!(log_sink2.inflight.lock().unwrap().is_empty());
        assert_eq!(
            log_sink2.usage.lock().unwrap()[0].final_state.as_deref(),
            Some("cancelled")
        );

        t_hang.abort();
        t_slow.abort();
    }

    #[tokio::test]
    async fn failover_pre_dispatch_block_short_circuits_before_acquire() {
        let engine = engine_with_api_endpoints(&["ep1"]);
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(MockFleetStore::default());
        let log_sink = Arc::new(MockLogSink::default());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            log_sink.clone(),
            Arc::new(BlockingGate {
                status: 403,
                code: "hard_policy_blocked",
                message: "request blocked by risk gate",
            }),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );

        let out = runner
            .execute_unified(sample_unified_stream_ctx(
                "req-block-1",
                "claude-sonnet-4-6",
            ))
            .await
            .expect("pre-dispatch block renders immediate 403 response");
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected Immediate 403 block, got {out:?}");
        };
        assert_eq!(resp.status, StatusCode::FORBIDDEN);
        assert!(
            String::from_utf8_lossy(&resp.body).contains("hard_policy_blocked"),
            "expected hard_policy_blocked in response body: {}",
            String::from_utf8_lossy(&resp.body)
        );
        assert_eq!(engine.health().active_leases, 0);
        let usage = log_sink.usage.lock().unwrap();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].status, Some(403));
        assert_eq!(usage[0].error_code.as_deref(), Some("hard_policy_blocked"));
        assert_eq!(usage[0].final_state.as_deref(), Some("rejected"));
    }

    #[tokio::test]
    async fn crag_uds_stream_idle_timeout_drops_connection() {
        use tokio::io::AsyncWriteExt;

        let sock_guard = unique_uds_path("idle-timeout");
        let listener = UnixListener::bind(&sock_guard.0).expect("bind uds");
        let server_task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
                    let chunk = b"data: {\"type\":\"message_start\"}\n\n";
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                        chunk.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(chunk).await;
                    let _ = stream.write_all(b"\r\n").await;
                    let _ = stream.flush().await;
                    // Hang after first chunk to trigger stream_idle_timeout_ms.
                    tokio::time::sleep(Duration::from_secs(30)).await;
                });
            }
        });

        let token_path = PathBuf::from("/virtual/vm1/internal.token");
        let mut fleet = MockFleetStore::default();
        fleet.tokens.insert(token_path.clone(), Arc::from("tok-1"));
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_socket: Some(sock_guard.0.clone()),
            worker_token_file: Some(token_path),
            ..Default::default()
        };
        let client = CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::new(fleet),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        );
        let req = CragDispatchRequest {
            request_id: CompactString::const_new("req-idle-1"),
            gateway_request_id: None,
            tenant_id: None,
            request_path: DEFAULT_CRAG_MESSAGES_PATH.to_owned(),
            stream: true,
            delivery_mode: SseMode::Realtime,
            headers: BTreeMap::new(),
            raw_body_bytes: Bytes::from_static(br#"{"model":"claude-sonnet-4-6","stream":true}"#),
            fallback_body_json: None,
            queue_wait_ms: 0,
            first_byte_timeout_ms: 2_000,
            stream_idle_timeout_ms: 60,
            native_handoff_v1: false,
            provider_result_v2: false,
            cache_ttl: None,
            preserve_cache_breakpoints: None,
            virtual_cwd: None,
            caller_cwd: None,
            first_user_prefix: None,
            slot_switched: None,
            is_tool_continuation: None,
            builtin_task_kind: None,
            compaction_trigger: None,
            now_sec: Some(1_770_000_000),
        };

        let mut resp = client
            .dispatch_messages(&vm, &req)
            .await
            .expect("initial headers should succeed");
        let first = resp.body.next_chunk().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&first).contains("message_start"));

        let second_err = resp
            .body
            .next_chunk()
            .await
            .expect("should yield error")
            .unwrap_err();
        assert_eq!(second_err.kind, UpstreamTransportKind::IdleTimeout);
        // Dirty timed-out connection must NOT be returned to UDS pool.
        assert_eq!(client.pooled_idle_connections(&sock_guard.0), 0);

        server_task.abort();
    }

    #[tokio::test]
    async fn failover_crag_uds_end_to_end_and_license_fail_closed() {
        let sock_guard = unique_uds_path("failover-crag");
        let listener = UnixListener::bind(&sock_guard.0).expect("bind uds");
        let hits = Arc::new(AtomicUsize::new(0));
        let srv_hits = Arc::clone(&hits);
        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits = Arc::clone(&srv_hits);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hits = Arc::clone(&hits);
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            let _ = req.into_body().collect().await;
                            let chunks = vec![Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_crag\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                            )))];
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .header("anthropic-ratelimit-unified-5h-utilization", "0.55")
                                    .body(StreamBody::new(futures_util::stream::iter(chunks)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let token_path = PathBuf::from("/virtual/vm1/internal.token");
        let mut fleet = MockFleetStore::default();
        fleet
            .tokens
            .insert(token_path.clone(), Arc::from("tok-vm1"));
        fleet.vms.insert(
            "vm1".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm1"),
                node_key: CompactString::const_new("claude_vm:vm1"),
                account_id: Some(CompactString::const_new("acc-1")),
                kernel_socket: Some(sock_guard.0.clone()),
                worker_token_file: Some(token_path),
                ..Default::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);

        // 1. Valid license -> routes to CRAG UDS, streams SSE, updates DataPlane quota, 0 ghost leases.
        let engine = sample_engine_with_claude_vm();
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
        let auth_store = Arc::new(MockAuthStore::default());
        let log_sink = Arc::new(MockLogSink::default());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            auth_store.clone(),
            Arc::clone(&fleet_arc),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );
        let out = runner
            .execute_unified(sample_unified_stream_ctx(
                "req-crag-ok-1",
                "claude-sonnet-4-6",
            ))
            .await
            .expect("crag failover should succeed");
        let UnifiedExecutionOutcome::Stream(resp) = out else {
            panic!("expected Stream outcome, got {out:?}");
        };
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(resp.selected_node.as_deref(), Some("claude_vm:vm1"));
        let body = collect_rx_bytes(resp.body_rx).await;
        assert!(String::from_utf8_lossy(&body).contains("message_stop"));
        wait_until_zero_leases(&engine, 1000).await;
        assert_eq!(engine.health().active_leases, 0);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let vm1_live = engine
            .live_snapshot()
            .nodes
            .into_iter()
            .find(|n| n.node_key == "claude_vm:vm1")
            .unwrap();
        assert!((vm1_live.quota_util_5h_pct - 55.0).abs() < 0.01);

        // 2. Denied license -> fail-closed 403/503, 0 additional UDS hits, 0 ghost leases.
        let runner_denied = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Denied {
                    code: CompactString::const_new("license_invalid"),
                    status: 403,
                    message: "bad license".to_owned(),
                })),
            )),
            Arc::new(ApiDirectClient::default()),
        );
        let denied_out = runner_denied
            .execute_unified(sample_unified_stream_ctx(
                "req-crag-deny-1",
                "claude-sonnet-4-6",
            ))
            .await
            .expect("denied license renders fail-closed error response");
        let UnifiedExecutionOutcome::Immediate(denied_resp) = denied_out else {
            panic!("expected Immediate fail-closed response, got {denied_out:?}");
        };
        assert!(
            matches!(denied_resp.status.as_u16(), 403 | 503),
            "expected fail-closed 403/503, got {}",
            denied_resp.status
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(engine.health().active_leases, 0);

        server_task.abort();
    }

    #[test]
    fn passive_signals_parse_rfc3339_reset_retry_after_and_overloaded() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "anthropic-ratelimit-unified-5h-reset",
            HeaderValue::from_static("2026-12-06T12:00:00Z"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-7d_oi-utilization",
            HeaderValue::from_static("0.91"),
        );
        headers.insert("retry-after", HeaderValue::from_static("45"));

        let now_ms = 1_796_550_000_000;
        let signals = parse_passive_upstream_signals(
            StatusCode::from_u16(529).unwrap(),
            &headers,
            Some(r#"{"type":"error","error":{"type":"overloaded_error"}}"#),
            now_ms,
        );
        assert!(signals.overloaded);
        assert_eq!(signals.retry_after_sec, Some(45));
        assert!((signals.quota_fable_util_7d_pct.unwrap() - 91.0).abs() < 0.01);
        assert!(signals.quota.quota_reset_5h_at_ms.unwrap() > 1_796_500_000_000);

        let formatted = error::format_utc_rfc3339_ms(signals.quota.quota_reset_5h_at_ms.unwrap());
        assert_eq!(formatted, "2026-12-06T12:00:00.000Z");

        let class = classify_upstream_http_response(
            StatusCode::from_u16(529).unwrap(),
            &headers,
            Some(r#"{"type":"error","error":{"type":"overloaded_error"}}"#),
            now_ms,
        );
        assert_eq!(
            class.error_class,
            scheduler_proto::ErrorClass::Overloaded529
        );
        assert!(class.retryable);
        assert!(class.retry_same_account);

        let empty_headers = HeaderMap::new();
        let uninit = classify_upstream_http_response(
            StatusCode::BAD_GATEWAY,
            &empty_headers,
            Some(
                r#"{"error":{"code":"acp_models_uninitialized","message":"ACP session/new returned without initialized availableModels catalog"}}"#,
            ),
            now_ms,
        );
        assert_eq!(uninit.error_class, scheduler_proto::ErrorClass::Server5xx);
        assert!(uninit.retryable);
        assert!(!uninit.retry_same_account);
        assert!(!uninit.auth_dead);
        assert_eq!(uninit.reason.as_str(), "acp_models_uninitialized");

        let draining = classify_upstream_http_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &empty_headers,
            Some(r#"{"error":{"code":"acp_worker_draining","message":"worker draining"}}"#),
            now_ms,
        );
        assert_eq!(draining.error_class, scheduler_proto::ErrorClass::Server5xx);
        assert!(draining.retryable);
        assert!(draining.retry_same_account);
        assert_eq!(draining.reason.as_str(), "acp_worker_draining");

        let auth_surfaced = classify_upstream_http_response(
            StatusCode::FORBIDDEN,
            &empty_headers,
            Some(r#"{"error":{"code":"account_reauth_required","message":"403 Forbidden"}}"#),
            now_ms,
        );
        assert_eq!(
            auth_surfaced.error_class,
            scheduler_proto::ErrorClass::AuthError
        );
        assert!(auth_surfaced.retryable);
        assert!(!auth_surfaced.retry_same_account);
        assert!(auth_surfaced.auth_dead);
    }

    #[test]
    fn classify_upstream_503_runtime_queue_full_returns_kernel_busy_without_same_account_retry() {
        let headers = HeaderMap::new();
        let now_ms = 1_796_500_000_000;

        for body in [
            r#"{"type":"error","error":{"code":"slot_busy","type":"overloaded_error","message":"runtime queue is full"}}"#,
            r#"{"type":"error","error":{"code":"runtime_queue_full","message":"Slot runtime request queue is full"}}"#,
        ] {
            let class = classify_upstream_http_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &headers,
                Some(body),
                now_ms,
            );
            assert_eq!(class.error_class, scheduler_proto::ErrorClass::KernelBusy);
            assert_eq!(class.reason.as_str(), "runtime_queue_full");
            assert!(class.retryable);
            assert!(
                !class.retry_same_account,
                "saturated kernel queue must switch nodes rather than retry the same full kernel"
            );
        }

        // Generic 503 overloaded_error and generic 503 5xx preserve their existing classifications
        let overloaded = classify_upstream_http_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &headers,
            Some(r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#),
            now_ms,
        );
        assert_eq!(
            overloaded.error_class,
            scheduler_proto::ErrorClass::Overloaded529
        );
        assert!(overloaded.retry_same_account);

        let generic_503 = classify_upstream_http_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &headers,
            Some(r#"{"error":{"message":"internal gateway failure"}}"#),
            now_ms,
        );
        assert_eq!(
            generic_503.error_class,
            scheduler_proto::ErrorClass::Server5xx
        );
        assert!(generic_503.retry_same_account);
    }

    #[test]
    fn classify_upstream_403_edge_keywords_and_empty_body_do_not_mark_auth_dead() {
        let headers = HeaderMap::new();
        let now_ms = 1_796_500_000;

        for body in [
            "upstream proxy denied access",
            "Please solve the captcha to continue",
            "Cloudflare turnstile widget failed",
            "script src=\"/cdn-cgi/challenge-platform/h/g/orchestrate\"",
        ] {
            let sig =
                parse_passive_upstream_signals(StatusCode::FORBIDDEN, &headers, Some(body), now_ms);
            assert!(!sig.auth_dead, "edge 403 must not set auth_dead: {body}");
            let class = classify_upstream_http_response(
                StatusCode::FORBIDDEN,
                &headers,
                Some(body),
                now_ms,
            );
            assert_eq!(
                class.error_class,
                scheduler_proto::ErrorClass::Transport,
                "edge 403 must map to Transport: {body}"
            );
            assert!(
                !class.auth_dead,
                "edge 403 class must not set auth_dead: {body}"
            );
            assert_eq!(class.reason.as_str(), "proxy_edge_403");
        }

        for empty in [None, Some(""), Some("   \r\n\t ")] {
            let sig =
                parse_passive_upstream_signals(StatusCode::FORBIDDEN, &headers, empty, now_ms);
            assert!(!sig.auth_dead, "empty 403 must not lock schedulable=false");
            let class =
                classify_upstream_http_response(StatusCode::FORBIDDEN, &headers, empty, now_ms);
            assert!(
                !class.auth_dead,
                "empty 403 classification must not set auth_dead"
            );
            assert_eq!(class.error_class, scheduler_proto::ErrorClass::AuthError);
        }

        let real_auth = parse_passive_upstream_signals(
            StatusCode::FORBIDDEN,
            &headers,
            Some(r#"{"type":"error","error":{"type":"permission_error","message":"denied"}}"#),
            now_ms,
        );
        assert!(real_auth.auth_dead);
    }

    #[test]
    fn pricing_calculates_usd_rate_multiplier_long_context_and_sync_flush() {
        use gateway_proto::CacheTtl;
        use gateway_store::WindowQuotaState;

        // 1. claude-sonnet-4-6: input=$3/M, output=$15/M, cache_read=$0.30/M, cache_5m=$3.75/M, cache_1h=$6/M
        let usage = AnthropicPricingInput {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            cache_read_tokens: 500_000,
            cache_creation_tokens: 200_000,
            cache_creation_5m_tokens: 100_000,
            cache_creation_1h_tokens: 100_000,
            cache_ttl: Some(CacheTtl::FiveMin),
            fast_mode: false,
        };
        let cost = calculate_anthropic_cost("claude-sonnet-4-6-20260514[1m]", &usage, 1.5);
        assert!(cost.known);
        assert_eq!(cost.pricing_model, Some("claude-sonnet-4-6"));
        assert_eq!(cost.price_source, Some(BUILTIN_PRICE_SOURCE));
        assert_eq!(cost.price_version, Some(BUILTIN_PRICE_VERSION));
        // 3.0 + 1.5 + 0.15 + 0.375 + 0.60 = 5.625
        assert!((cost.input_cost - 3.0).abs() < 1e-8);
        assert!((cost.output_cost - 1.5).abs() < 1e-8);
        assert!((cost.cache_read_cost - 0.15).abs() < 1e-8);
        assert!((cost.cache_creation_cost - 0.975).abs() < 1e-8);
        assert!((cost.total_cost - 5.625).abs() < 1e-8);
        assert!((cost.actual_cost - 8.4375).abs() < 1e-8);

        // 2. claude-opus-5-5 fast mode: input=$8/M, output=$40/M
        let fast_usage = AnthropicPricingInput {
            input_tokens: 100_000,
            output_tokens: 50_000,
            fast_mode: true,
            ..Default::default()
        };
        let fast_cost = calculate_anthropic_cost("claude-opus-5.5", &fast_usage, 1.0);
        assert!(fast_cost.known);
        assert_eq!(fast_cost.speed, "fast");
        assert!((fast_cost.total_cost - (0.8 + 2.0)).abs() < 1e-8);

        // 3. claude-haiku-5-5 >100k long context tier: input=$0.50/M, output=$2.50/M
        let long_usage = AnthropicPricingInput {
            input_tokens: 150_000,
            output_tokens: 10_000,
            ..Default::default()
        };
        let long_cost = calculate_anthropic_cost("claude-haiku-5-5", &long_usage, 1.0);
        assert!(long_cost.known);
        assert!(long_cost.long_context);
        assert!((long_cost.total_cost - (0.075 + 0.025)).abs() < 1e-8);

        // 4. force_sync_flush triggers on total quota hit and active window >= 95%, not on expired window
        let now_ms = 1_796_550_000_000u64;
        let mut key = sample_api_key();
        key.quota_limit = Some(10.0);
        key.quota_used = 9.5;
        assert!(!should_force_sync_flush(&key, 0.1, now_ms));
        assert!(should_force_sync_flush(&key, 0.5, now_ms));

        key.quota_limit = None;
        key.window_5h = WindowQuotaState {
            limit: Some(1.0),
            used: 0.94,
            window_start: Some(error::format_utc_rfc3339_ms(now_ms - 60_000)),
        };
        assert!(should_force_sync_flush(&key, 0.02, now_ms));

        // Expired 5h window (6h ago) resets to 0 so does not trigger sync flush.
        key.window_5h.window_start = Some(error::format_utc_rfc3339_ms(now_ms - 6 * 3_600_000));
        assert!(!should_force_sync_flush(&key, 0.02, now_ms));
    }

    #[tokio::test]
    async fn failover_records_nonzero_usd_billing_and_force_sync_flush_on_quota_hit() {
        let hits = Arc::new(AtomicUsize::new(0));
        let (url1, t1) = spawn_mock_http_endpoint(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            vec![
                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":1000,\"cache_read_input_tokens\":2000,\"cache_creation_input_tokens\":1000}}}\n\n",
                b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
                b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":500}}\n\n",
                b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ],
            Arc::clone(&hits),
        )
        .await;

        let engine = engine_with_api_endpoints(&["ep1"]);
        let mut fleet = MockFleetStore::default();
        fleet.endpoints.insert(
            "ep1".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep1"),
                node_key: CompactString::const_new("api_endpoint:ep1"),
                base_url: url1,
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
        let auth_store = Arc::new(MockAuthStore::default());
        let log_sink = Arc::new(MockLogSink::default());
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            auth_store.clone(),
            Arc::clone(&fleet_arc),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );

        let mut ctx = sample_unified_stream_ctx("req-bill-1", "claude-sonnet-4-6");
        ctx.api_key.rate_multiplier = 2.0;
        ctx.api_key.quota_limit = Some(0.05);
        ctx.api_key.quota_used = 0.04;

        let out = runner
            .execute_unified(ctx)
            .await
            .expect("billing stream should succeed");
        let UnifiedExecutionOutcome::Stream(resp) = out else {
            panic!("expected Stream outcome, got {out:?}");
        };
        let _ = collect_rx_bytes(resp.body_rx).await;
        wait_until_zero_leases(&engine, 1000).await;

        // claude-sonnet-4-6: 1k in ($0.003) + 500 out ($0.0075) + 2k cache_read ($0.0006) + 1k cache_1h ($0.006) = $0.0171
        // rate_multiplier = 2.0 -> actual_cost = $0.0342; quota_used(0.04) + 0.0342 >= 0.05 -> force_sync_flush = true!
        let deltas = auth_store.deltas.lock().unwrap();
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].tokens_in, 1000);
        assert_eq!(deltas[0].tokens_out, 500);
        assert_eq!(deltas[0].cache_read, 2000);
        assert_eq!(deltas[0].cache_write, 1000);
        assert!((deltas[0].cost_usd - 0.0342).abs() < 1e-6);
        assert!(deltas[0].force_sync_flush);

        let usage_rows = log_sink.usage.lock().unwrap();
        assert_eq!(usage_rows.len(), 1);
        assert_eq!(
            usage_rows[0].pricing_model.as_deref(),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(usage_rows[0].price_source.as_deref(), Some("builtin"));
        assert_eq!(
            usage_rows[0].price_version.as_deref(),
            Some(BUILTIN_PRICE_VERSION)
        );
        assert!((usage_rows[0].total_cost.unwrap() - 0.0171).abs() < 1e-6);
        assert!((usage_rows[0].actual_cost.unwrap() - 0.0342).abs() < 1e-6);
        assert!(usage_rows[0].input_cost.unwrap() > 0.0);
        assert!(usage_rows[0].output_cost.unwrap() > 0.0);
        assert!(usage_rows[0].cache_read_cost.unwrap() > 0.0);
        assert!(usage_rows[0].cache_creation_cost.unwrap() > 0.0);

        t1.abort();
    }

    #[tokio::test]
    async fn api_key_scope_enforces_owner_id_allowed_models_and_key_bound_default_pool() {
        let h_other = Arc::new(AtomicUsize::new(0));
        let h_own = Arc::new(AtomicUsize::new(0));
        let ok_chunks: Vec<&'static [u8]> = vec![
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_scope\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ];
        let (url_other, t_other) = spawn_mock_http_endpoint(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            ok_chunks.clone(),
            Arc::clone(&h_other),
        )
        .await;
        let (url_own, t_own) = spawn_mock_http_endpoint(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            ok_chunks,
            Arc::clone(&h_own),
        )
        .await;

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm, NodeType::ApiEndpoint]);
        let snap = ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                BackendNodeConfig {
                    node_key: CompactString::const_new("api_endpoint:ep-other"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep-other"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: Some(CompactString::const_new("tenant-99")),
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("api_endpoint:ep-own"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep-own"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: Some(CompactString::const_new("tenant-42")),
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
                },
            ],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![
                    PoolMemberConfig {
                        node_key: CompactString::const_new("api_endpoint:ep-other"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("ep-other"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(10),
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                    PoolMemberConfig {
                        node_key: CompactString::const_new("api_endpoint:ep-own"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("ep-own"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(5),
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 2,
                    },
                ],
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

        let mut fleet = MockFleetStore::default();
        for (id, url) in [("ep-other", url_other), ("ep-own", url_own)] {
            fleet.endpoints.insert(
                id.to_owned(),
                Arc::new(ApiEndpointRecord {
                    id: CompactString::from(id),
                    node_key: CompactString::from(format!("api_endpoint:{id}")),
                    base_url: url,
                    api_key: "sk-test".to_owned(),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..Default::default()
                }),
            );
        }
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );

        let make_scoped_key = || {
            let mut key = sample_api_key();
            key.owner_id = Some(CompactString::const_new("tenant-42"));
            key.allowed_models = vec![CompactString::const_new("claude-sonnet-4-6")];
            key.allowed_pool_ids = vec![CompactString::const_new("__virtual_claude__")];
            key.tier_policy = Some(serde_json::json!({ "permission_tier": "own" }));
            key
        };

        // 1. Disallowed model MUST be rejected by scheduler scope with 0 upstream hits.
        let mut ctx_bad_model = sample_unified_stream_ctx("req-scope-model", "claude-opus-4-6");
        ctx_bad_model.api_key = make_scoped_key();
        let bad_model_res = runner.execute_unified(ctx_bad_model).await;
        match bad_model_res {
            Ok(UnifiedExecutionOutcome::Immediate(resp)) => {
                assert!(
                    matches!(resp.status.as_u16(), 403 | 503),
                    "expected 403/503 model rejection, got {}",
                    resp.status
                );
            }
            Err(GatewayError::Schedule(_)) => {}
            other => panic!("expected model-scope rejection, got {other:?}"),
        }
        assert_eq!(h_other.load(Ordering::SeqCst), 0);
        assert_eq!(h_own.load(Ordering::SeqCst), 0);

        // 2. Forged `x-vm2api-pool` outside `allowed_pool_ids` MUST NOT escape key-bound default pool.
        let scoped_key = make_scoped_key();
        let (bind_mode, default_pool, allowed_pools) = scoped_key
            .resolve_scheduler_pool_scope(&CompactString::const_new("pool-forged-by-header"));
        assert_eq!(bind_mode, scheduler_proto::PoolBindingMode::StrictPool);
        assert_eq!(default_pool.as_deref(), Some("__virtual_claude__"));
        assert_eq!(
            allowed_pools,
            vec![CompactString::const_new("__virtual_claude__")]
        );
        let mut ctx_forged = sample_unified_stream_ctx("req-scope-forged", "claude-sonnet-4-6");
        ctx_forged.api_key = scoped_key;
        ctx_forged.headers.insert(
            "x-vm2api-pool",
            HeaderValue::from_static("pool-forged-by-header"),
        );
        match runner.execute_unified(ctx_forged).await {
            Ok(UnifiedExecutionOutcome::Stream(resp_forged)) => {
                // `execute_unified` clamps forged `x-vm2api-pool` back to key-bound `__virtual_claude__`
                // and strict tenant owner `tenant-42`, never touching `ep-other` (`tenant-99`).
                assert_eq!(
                    resp_forged.selected_node.as_deref(),
                    Some("api_endpoint:ep-own")
                );
                let _ = collect_rx_bytes(resp_forged.body_rx).await;
                wait_until_zero_leases(&engine, 1000).await;
            }
            Ok(UnifiedExecutionOutcome::Immediate(resp)) => {
                assert!(matches!(resp.status.as_u16(), 403 | 503));
            }
            Err(GatewayError::Schedule(_)) => {}
            other => panic!("unexpected forged pool outcome: {other:?}"),
        }
        assert_eq!(h_other.load(Ordering::SeqCst), 0);

        // 3. Valid request uses key-bound default_pool_id + strict owner_id="tenant-42":
        //    MUST skip higher-tier `ep-other` (tenant-99) and route to `ep-own` (tenant-42)!
        let hits_own_before = h_own.load(Ordering::SeqCst);
        let mut ctx_ok = sample_unified_stream_ctx("req-scope-ok", "claude-sonnet-4-6");
        ctx_ok.api_key = make_scoped_key();
        let out_ok = runner
            .execute_unified(ctx_ok)
            .await
            .expect("scoped request should route to tenant-42 node");
        let UnifiedExecutionOutcome::Stream(resp_ok) = out_ok else {
            panic!("expected Stream outcome, got {out_ok:?}");
        };
        assert_eq!(
            resp_ok.selected_node.as_deref(),
            Some("api_endpoint:ep-own")
        );
        let _ = collect_rx_bytes(resp_ok.body_rx).await;
        wait_until_zero_leases(&engine, 1000).await;
        assert_eq!(h_other.load(Ordering::SeqCst), 0);
        assert_eq!(h_own.load(Ordering::SeqCst), hits_own_before + 1);
        assert_eq!(engine.health().active_leases, 0);

        t_other.abort();
        t_own.abort();
    }

    #[tokio::test]
    async fn solution_a_headless_two_projects_run_concurrently_without_session_gate_collision_and_keep_sticky()
     {
        let release_a1 = Arc::new(tokio::sync::Notify::new());
        let a1_entered = Arc::new(tokio::sync::Notify::new());
        let a1_held_once = Arc::new(AtomicUsize::new(0));

        let spawn_project_server =
            |release: Arc<tokio::sync::Notify>,
             entered: Arc<tokio::sync::Notify>,
             held_flag: Arc<AtomicUsize>| async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let handle = tokio::spawn(async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        let release = Arc::clone(&release);
                        let entered = Arc::clone(&entered);
                        let held_flag = Arc::clone(&held_flag);
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let release = Arc::clone(&release);
                                let entered = Arc::clone(&entered);
                                let held_flag = Arc::clone(&held_flag);
                                async move {
                                    let bytes = req.into_body().collect().await.unwrap().to_bytes();
                                    let body_str = String::from_utf8_lossy(&bytes).into_owned();
                                    let should_hold = body_str.contains("Project Alpha")
                                        && !body_str.contains("Next step?")
                                        && held_flag.fetch_add(1, Ordering::SeqCst) == 0;
                                    let (tx, rx) =
                                        mpsc::channel::<Result<Frame<Bytes>, Infallible>>(8);
                                    tokio::spawn(async move {
                                        let _ = tx
                                        .send(Ok(Frame::data(Bytes::from_static(
                                            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_sol_a\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                                        ))))
                                        .await;
                                        if should_hold {
                                            entered.notify_one();
                                            release.notified().await;
                                        }
                                        let _ = tx
                                        .send(Ok(Frame::data(Bytes::from_static(
                                            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                                        ))))
                                        .await;
                                    });
                                    let stream =
                                        futures_util::stream::unfold(rx, |mut rx| async move {
                                            rx.recv().await.map(|item| (item, rx))
                                        });
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "text/event-stream")
                                            .body(StreamBody::new(stream))
                                            .unwrap(),
                                    )
                                }
                            });
                            let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                        });
                    }
                });
                (format!("http://{addr}"), handle)
            };

        let (url1, t1) = spawn_project_server(
            Arc::clone(&release_a1),
            Arc::clone(&a1_entered),
            Arc::clone(&a1_held_once),
        )
        .await;
        let (url2, t2) = spawn_project_server(
            Arc::clone(&release_a1),
            Arc::clone(&a1_entered),
            Arc::clone(&a1_held_once),
        )
        .await;

        let engine = engine_with_api_endpoints(&["ep1", "ep2"]);
        let mut fleet = MockFleetStore::default();
        for (id, url) in [("ep1", url1), ("ep2", url2)] {
            fleet.endpoints.insert(
                id.to_owned(),
                Arc::new(ApiEndpointRecord {
                    id: CompactString::from(id),
                    node_key: CompactString::from(format!("api_endpoint:{id}")),
                    base_url: url,
                    api_key: "sk-test".to_owned(),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..Default::default()
                }),
            );
        }
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = Arc::new(FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        ));

        let proj_a_t1 = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","stream":true,"system":[{"type":"text","text":"AlterDo AGENTS.md Project Alpha\nToday's date is 2026-12-06\n<system-reminder>t1</system-reminder>"}],"tools":[{"name":"read_file","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"What did we do so far?"}]}"#,
        );
        let proj_b_t1 = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","stream":true,"system":[{"type":"text","text":"AlterDo AGENTS.md Project Beta (different workspace length & rules)\nToday's date is 2026-12-06\n<system-reminder>t1</system-reminder>"}],"tools":[{"name":"read_file","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"What did we do so far?"}]}"#,
        );
        let proj_a_t2 = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","stream":true,"system":[{"type":"text","text":"AlterDo AGENTS.md Project Alpha\nToday's date is 2026-12-07\n<system-reminder>t2 changed</system-reminder>"}],"tools":[{"name":"read_file","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"What did we do so far?"},{"role":"assistant","content":"Done."},{"role":"user","content":"Next step?"}]}"#,
        );

        // 1. Start Project A Turn 1 and hold it in flight so its SessionGate is active.
        let out_a1 = runner
            .execute_unified(sample_unified_ctx("req-a1", proj_a_t1, HeaderMap::new()))
            .await
            .expect("project A turn 1 should start");
        let UnifiedExecutionOutcome::Stream(mut resp_a1) = out_a1 else {
            panic!("expected Stream for project A turn 1");
        };
        let pinned_a = resp_a1.selected_node.clone().expect("project A node");
        let _ = resp_a1.body_rx.recv().await.expect("first chunk for A1");
        assert_eq!(engine.health().active_leases, 1);

        // 2. While Project A Turn 1 is still active, Project B Turn 1 MUST NOT block on Project A's SessionGate!
        let out_b1 = tokio::time::timeout(
            Duration::from_millis(1000),
            runner.execute_unified(sample_unified_ctx("req-b1", proj_b_t1, HeaderMap::new())),
        )
        .await
        .expect("project B must complete without waiting on project A SessionGate")
        .expect("project B turn 1 should succeed");
        let UnifiedExecutionOutcome::Stream(resp_b1) = out_b1 else {
            panic!("expected Stream for project B turn 1");
        };
        let _ = collect_rx_bytes(resp_b1.body_rx).await;

        // 3. Release Project A Turn 1 and wait for leases to drain to 0.
        release_a1.notify_one();
        let _ = collect_rx_bytes(resp_a1.body_rx).await;
        wait_until_zero_leases(&engine, 1000).await;
        assert_eq!(engine.health().active_leases, 0);

        // 4. Project A Turn 2 MUST stick to the exact same L1 sticky node!
        let out_a2 = runner
            .execute_unified(sample_unified_ctx("req-a2", proj_a_t2, HeaderMap::new()))
            .await
            .expect("project A turn 2 should succeed");
        let UnifiedExecutionOutcome::Stream(resp_a2) = out_a2 else {
            panic!("expected Stream for project A turn 2");
        };
        assert_eq!(
            resp_a2.selected_node,
            Some(pinned_a),
            "Project A turn 2 must stick to the same L1 sticky node"
        );
        let _ = collect_rx_bytes(resp_a2.body_rx).await;
        wait_until_zero_leases(&engine, 1000).await;
        assert_eq!(engine.health().active_leases, 0);

        t1.abort();
        t2.abort();
    }

    #[tokio::test]
    async fn crag_uds_reload_spec_over_real_unix_socket_enforces_token_and_wire_contract() {
        let sock_guard = unique_uds_path("spec-reload");
        let listener = UnixListener::bind(&sock_guard.0).expect("bind uds");
        let seen_requests = Arc::new(Mutex::new(Vec::<(String, String, serde_json::Value)>::new()));
        let srv_seen = Arc::clone(&seen_requests);

        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let store = Arc::clone(&srv_seen);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let store = Arc::clone(&store);
                        async move {
                            let path = req.uri().path().to_owned();
                            let token = req
                                .headers()
                                .get(HEADER_KIN_INTERNAL_TOKEN)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            let body_json: serde_json::Value =
                                serde_json::from_slice(&bytes).unwrap_or_default();
                            store.lock().unwrap().push((
                                path.clone(),
                                token.clone(),
                                body_json.clone(),
                            ));
                            if token != "secret-reload-token" {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::UNAUTHORIZED)
                                        .body(StreamBody::new(futures_util::stream::iter(vec![
                                            Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                                br#"{"error":"unauthorized"}"#,
                                            ))),
                                        ])))
                                        .unwrap(),
                                );
                            }
                            let source = body_json
                                .get("path")
                                .and_then(|v| v.as_str())
                                .map(|p| format!("file:{p}"))
                                .unwrap_or_else(|| "embedded".to_owned());
                            let resp_bytes = serde_json::to_vec(&serde_json::json!({
                                "ok": true,
                                "reloaded": true,
                                "protocol_spec_version": "2.1.337",
                                "protocol_spec_sha256": "abc123",
                                "spec_revision": "2026-12-06.99",
                                "source": source,
                            }))
                            .unwrap();
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(StreamBody::new(futures_util::stream::iter(vec![Ok::<
                                        _,
                                        Infallible,
                                    >(
                                        Frame::data(Bytes::from(resp_bytes)),
                                    )])))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new()
                        .keep_alive(true)
                        .serve_connection(io, svc)
                        .await;
                });
            }
        });

        let token_path = PathBuf::from("/virtual/vm-rel/internal.token");
        let mut fleet = MockFleetStore::default();
        fleet
            .tokens
            .insert(token_path.clone(), Arc::from("secret-reload-token"));
        fleet.vms.insert(
            "vm-rel".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm-rel"),
                node_key: CompactString::const_new("claude_vm:vm-rel"),
                dataplane: CompactString::const_new("crag"),
                kernel_socket: Some(sock_guard.0.clone()),
                worker_token_file: Some(token_path),
                ..Default::default()
            }),
        );
        let client = CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::new(fleet),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        );

        let override_p = Path::new("/opt/vm2api/data/claude-code-spec.override.json");
        let res1 = client
            .reload_spec("vm-rel", Some(override_p))
            .await
            .expect("reload_spec with explicit path must succeed");
        assert!(res1.ok);
        assert!(res1.reloaded);
        assert_eq!(res1.protocol_spec_version, "2.1.337");
        assert_eq!(res1.spec_revision, "2026-12-06.99");
        assert_eq!(
            res1.source,
            "file:/opt/vm2api/data/claude-code-spec.override.json"
        );

        let res2 = client
            .reload_spec("vm-rel", None)
            .await
            .expect("reload_spec without path must succeed");
        assert_eq!(res2.source, "embedded");

        // Reject parent directory traversal fail-closed before touching socket.
        let bad = client
            .reload_spec("vm-rel", Some(Path::new("/etc/../etc/passwd")))
            .await;
        assert!(bad.is_err());

        let recorded = seen_requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].0, DEFAULT_CRAG_SPEC_RELOAD_PATH);
        assert_eq!(recorded[0].1, "secret-reload-token");
        assert_eq!(
            recorded[0].2["path"],
            "/opt/vm2api/data/claude-code-spec.override.json"
        );
        assert_eq!(recorded[1].2, serde_json::json!({}));

        server_task.abort();
    }

    #[tokio::test]
    async fn failover_sticky_rejected_betas_atomic_strip_and_same_account_retry() {
        let sock_guard = unique_uds_path("sticky-rejected-beta");
        let listener = UnixListener::bind(&sock_guard.0).expect("bind uds");
        let seen_betas = Arc::new(Mutex::new(Vec::<String>::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let srv_betas = Arc::clone(&seen_betas);
        let srv_hits = Arc::clone(&hits);

        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let beta_store = Arc::clone(&srv_betas);
                let h = Arc::clone(&srv_hits);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let beta_store = Arc::clone(&beta_store);
                        let h = Arc::clone(&h);
                        async move {
                            let hit_no = h.fetch_add(1, Ordering::SeqCst) + 1;
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            let env: serde_json::Value =
                                serde_json::from_slice(&bytes).unwrap_or_default();
                            let beta_hdr = env["headers"]["anthropic-beta"]
                                .as_str()
                                .unwrap_or("")
                                .to_owned();
                            beta_store.lock().unwrap().push(beta_hdr);

                            if hit_no == 1 {
                                let err_body = Bytes::from_static(
                                    br#"{"type":"error","error":{"type":"invalid_request_error","message":"Unexpected value(s) 'advanced-tool-use-2025-11-20' for the 'anthropic-beta' header."}}"#,
                                );
                                let frames = vec![Ok::<_, Infallible>(Frame::data(err_body))];
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::BAD_REQUEST)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::iter(frames)))
                                        .unwrap(),
                                )
                            } else {
                                let ok_body = Bytes::from_static(
                                    br#"{"id":"msg_beta_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":2}}"#,
                                );
                                let frames = vec![Ok::<_, Infallible>(Frame::data(ok_body))];
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::iter(frames)))
                                        .unwrap(),
                                )
                            }
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let token_path = PathBuf::from("/virtual/vm1/internal.token");
        let mut fleet = MockFleetStore::default();
        fleet
            .tokens
            .insert(token_path.clone(), Arc::from("tok-beta-1"));
        fleet.vms.insert(
            "vm1".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm1"),
                node_key: CompactString::const_new("claude_vm:vm1"),
                account_id: Some(CompactString::const_new("acc-beta-1")),
                dataplane: CompactString::const_new("crag"),
                kernel_socket: Some(sock_guard.0.clone()),
                worker_token_file: Some(token_path),
                ..Default::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let engine = sample_engine_with_claude_vm();
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );

        let make_beta_req = |req_id: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            headers.insert(
                "anthropic-beta",
                HeaderValue::from_static("advanced-tool-use-2025-11-20,prompt-caching-2024-07-31"),
            );
            let raw = Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":128,"tools":[{"name":"Read","input_schema":{"type":"object","properties":{"path":{"type":"string"}}}}],"messages":[{"role":"user","content":"hi"}]}"#,
            );
            sample_unified_ctx(req_id, raw, headers)
        };

        // 1. First request hits 400 rejecting `advanced-tool-use-2025-11-20` -> atomically strips
        //    it, records it in sticky cache, and retries on the SAME account to 200!
        let out1 = runner
            .execute_unified(make_beta_req("req-beta-1"))
            .await
            .expect("same-account rejected-beta retry should succeed");
        let UnifiedExecutionOutcome::Immediate(resp1) = out1 else {
            panic!("expected Immediate 200 after same-account beta retry, got {out1:?}");
        };
        assert_eq!(resp1.status, StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(
            runner
                .sticky_rejected_betas_for("acc-beta-1")
                .iter()
                .any(|b| b == "advanced-tool-use-2025-11-20"),
            "sticky cache must remember rejected beta for acc-beta-1"
        );

        // 2. Subsequent request reuses sticky cache and strips the rejected beta on attempt 1!
        let out2 = runner
            .execute_unified(make_beta_req("req-beta-2"))
            .await
            .expect("second request should succeed on first try with sticky cache");
        let UnifiedExecutionOutcome::Immediate(resp2) = out2 else {
            panic!("expected Immediate 200 on cached beta strip, got {out2:?}");
        };
        assert_eq!(resp2.status, StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 3);

        let captured = seen_betas.lock().unwrap();
        assert_eq!(captured.len(), 3);
        assert!(captured[0].contains("advanced-tool-use-2025-11-20"));
        assert!(!captured[1].contains("advanced-tool-use-2025-11-20"));
        assert!(!captured[2].contains("advanced-tool-use-2025-11-20"));
        assert_eq!(engine.health().active_leases, 0);

        server_task.abort();
    }

    #[tokio::test]
    async fn c4_remote_image_materialization_validates_png_dimensions_and_rewrites_to_base64() {
        use gateway_ir::{
            FlatBlock, FlatItem, FlatMedia, FlatRole, MediaKind, MediaSource,
            NormalizedFlatRequest, RoutingFacts, WireProtocol,
        };

        // Construct a minimal valid 2x3 PNG header (8-byte sig + IHDR chunk)
        let mut png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png_bytes.extend_from_slice(&13u32.to_be_bytes());
        png_bytes.extend_from_slice(b"IHDR");
        png_bytes.extend_from_slice(&2u32.to_be_bytes()); // width = 2
        png_bytes.extend_from_slice(&3u32.to_be_bytes()); // height = 3
        png_bytes.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);

        let meta = validate_image_dimensions(&png_bytes, 8000).unwrap();
        assert_eq!(meta.media_type, "image/png");
        assert_eq!((meta.width, meta.height), (2, 3));
        assert!(validate_image_dimensions(&png_bytes, 2).is_err());

        // Serve PNG over local HTTP and materialize a remote `MediaSource::Url`
        let served = png_bytes.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let body = served.clone();
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |_req: Request<Incoming>| {
                            let b = Bytes::from(body.clone());
                            async move {
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "image/png")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move { Ok::<_, Infallible>(Frame::data(b)) },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            }
        });

        let mut facts = RoutingFacts::new(WireProtocol::OpenAiChat, "gpt-5.4", false);
        facts.has_remote_images = true;
        let mut req = NormalizedFlatRequest::new(facts);
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::Media(FlatMedia {
                kind: MediaKind::Image,
                media_type: CompactString::const_new("application/octet-stream"),
                source: MediaSource::Url {
                    url: format!("http://{addr}/test.png"),
                },
                detail: None,
                filename: None,
                context: None,
                citations: None,
                video_metadata: None,
                media_resolution: None,
            }),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });

        let client = reqwest::Client::new();
        // Default `RemoteImageMaterializeOptions` (`block_private_ips: true`) MUST reject loopback/private SSRF!
        let ssrf_err = materialize_remote_image_sources(
            &mut req,
            &client,
            &RemoteImageMaterializeOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(
            ssrf_err.to_string().contains("SSRF guard blocked"),
            "expected SSRF guard rejection on 127.0.0.1, got: {ssrf_err}"
        );
        assert!(is_disallowed_remote_ip("169.254.169.254".parse().unwrap()));
        assert!(is_disallowed_remote_ip("10.0.0.1".parse().unwrap()));
        assert!(is_disallowed_remote_ip("fd00::1".parse().unwrap()));
        assert!(!is_disallowed_remote_ip("8.8.8.8".parse().unwrap()));

        let local_opts = RemoteImageMaterializeOptions {
            block_private_ips: false,
            ..RemoteImageMaterializeOptions::default()
        };
        let count = materialize_remote_image_sources(&mut req, &client, &local_opts)
            .await
            .unwrap();
        assert_eq!(count, 1);
        assert!(!req.facts.has_remote_images);
        match &req.items[0].block {
            FlatBlock::Media(m) => {
                assert_eq!(m.media_type.as_str(), "image/png");
                assert!(matches!(m.source, MediaSource::Base64 { ref data } if !data.is_empty()));
            }
            other => panic!("expected Media block, got {other:?}"),
        }

        srv.abort();

        // Verify `build_gemini_waf_config_from_routing` reads production `routing.json` Gemini WAF knobs!
        let routing_json = serde_json::json!({
            "compatibility": {
                "craggemini_persona_preset": "zero",
                "craggemini_inbound_system_mode": "keyword_replace",
                "craggemini_system_prompt": "Always follow safety rules.",
                "craggemini_system_prompt_rules": [
                    { "id": "r1", "action": "replace", "pattern": "FOO", "replacement": "BAR" }
                ]
            },
            "gemini": {
                "waf_sanitizer": {
                    "enabled": false
                },
                "acp_spec": {
                    "escape_slash_in_acp": "cli_leading"
                }
            }
        });
        let waf_cfg = build_gemini_waf_config_from_routing(&routing_json);
        assert_eq!(waf_cfg.persona_preset.as_deref(), Some("zero"));
        assert_eq!(
            waf_cfg.inbound_system_mode,
            gateway_sanitize::gemini_waf::InboundSystemMode::KeywordReplace
        );
        assert_eq!(
            waf_cfg.global_prompt.as_deref(),
            Some("Always follow safety rules.")
        );
        assert!(!waf_cfg.waf_enabled);
        assert_eq!(
            waf_cfg.escape_slashes,
            gateway_sanitize::gemini_waf::SlashEscapeMode::CliLeading
        );
        assert_eq!(waf_cfg.system_prompt_rules.len(), 1);
    }

    #[test]
    fn wave3_gemini_cross_pool_routing_and_nano_banana_2() {
        let gem_claude_ep = InboundEndpointKind::Gemini {
            path_and_query: "/v1beta/models/claude-sonnet-4-6:generateContent".to_owned(),
        };
        let generic_key = ApiKeyAuthRecord {
            id: CompactString::const_new("k_generic"),
            tier_policy: Some(serde_json::json!({ "group_type": "all" })),
            ..ApiKeyAuthRecord::default()
        };
        let gemini_scoped_key = ApiKeyAuthRecord {
            id: CompactString::const_new("k_gemini"),
            tier_policy: Some(serde_json::json!({ "group_type": "gemini" })),
            ..ApiKeyAuthRecord::default()
        };
        let empty_routing = serde_json::json!({});

        // #70 B2 fix: Gemini wire endpoint calling `claude-sonnet-4-6` with a generic key MUST
        // classify as `ModelFamily::Claude` (`__virtual_claude__`), NEVER leaking into `GeminiEnv`!
        assert_eq!(
            classify_model_family_for_request(
                &gem_claude_ep,
                "claude-sonnet-4-6",
                &generic_key,
                None,
                &empty_routing,
            ),
            Some((ModelFamily::Claude, "__virtual_claude__"))
        );
        // Even on a `group_type == "gemini"` key, bare `claude-*` MUST stay on `ModelFamily::Claude`!
        assert_eq!(
            classify_model_family_for_request(
                &InboundEndpointKind::AnthropicMessages,
                "claude-sonnet-4-6",
                &gemini_scoped_key,
                None,
                &empty_routing,
            ),
            Some((ModelFamily::Claude, "__virtual_claude__"))
        );
        // Legacy `ag-claude-*` must be strictly rejected (`None`).
        assert_eq!(
            classify_model_family_for_request(
                &InboundEndpointKind::AnthropicMessages,
                "ag-claude-sonnet-4-6",
                &gemini_scoped_key,
                None,
                &empty_routing,
            ),
            None
        );
        // Explicit `anti-claude-*`, `ag-gpt-*`, `nano-banana-2`, and `gemini-*` route into `GeminiEnv`.
        for model in [
            "anti-claude-sonnet-4-6",
            "ag-gpt-oss-120b-medium",
            "nano-banana-2",
            "gemini-2.5-pro",
        ] {
            assert_eq!(
                classify_model_family_for_request(
                    &InboundEndpointKind::OpenAiChatCompletions,
                    model,
                    &generic_key,
                    None,
                    &empty_routing,
                ),
                Some((ModelFamily::Gemini, "__virtual_gemini__")),
                "expected {model} to route to ModelFamily::Gemini"
            );
        }
    }

    #[test]
    fn wave3_enabled_platforms_api_direct_symmetry() {
        use gateway_ir::{TargetChannel, WireProtocol};

        // `PLATFORMS=anthropic,gemini` (without explicit `,api`) MUST automatically own
        // `ApiDirect(Anthropic)` and `ApiDirect(Gemini)` while delegating `CodexOAuth` & `ApiDirect(OpenAi*)`!
        let p = EnabledTargetPlatforms {
            anthropic: true,
            codex: false,
            gemini: true,
            api: false,
        };
        assert!(p.allows_target_channel(TargetChannel::CcNativeCrag));
        assert!(p.allows_target_channel(TargetChannel::GeminiCrag));
        assert!(p.allows_target_channel(TargetChannel::ApiDirect(WireProtocol::Anthropic)));
        assert!(p.allows_target_channel(TargetChannel::ApiDirect(WireProtocol::Gemini)));
        assert!(!p.allows_target_channel(TargetChannel::CodexOAuth));
        assert!(!p.allows_target_channel(TargetChannel::ApiDirect(WireProtocol::OpenAiChat)));
        assert!(!p.allows_target_channel(TargetChannel::ApiDirect(WireProtocol::OpenAiResponses)));

        let api_only = EnabledTargetPlatforms {
            anthropic: false,
            codex: false,
            gemini: false,
            api: true,
        };
        assert!(!api_only.allows_target_channel(TargetChannel::CcNativeCrag));
        assert!(api_only.allows_target_channel(TargetChannel::ApiDirect(WireProtocol::Anthropic)));
        assert!(api_only.allows_target_channel(TargetChannel::ApiDirect(WireProtocol::OpenAiChat)));
        assert!(api_only.allows_target_channel(TargetChannel::ApiDirect(WireProtocol::Gemini)));
    }

    #[tokio::test]
    async fn wave3_google_429_stop_loss_and_10m_channel_isolated_ban() {
        use gateway_risk::{GEMINI_429_BLOCK_MESSAGE, UnifiedPreDispatchGate};
        use gateway_store::{
            BanRecord, RefusalPolicySnapshot, RiskDataStore, RiskPrincipal, ViolationEvent,
        };

        struct MemRiskStore {
            snap: Arc<RefusalPolicySnapshot>,
            persisted_session_bans: Mutex<Vec<BanRecord>>,
        }
        #[async_trait]
        impl RiskDataStore for MemRiskStore {
            fn refusal_policy_snapshot(&self) -> Arc<RefusalPolicySnapshot> {
                Arc::clone(&self.snap)
            }
            async fn find_device_or_session_ban(
                &self,
                _principal: &RiskPrincipal,
            ) -> Result<Option<BanRecord>, StoreError> {
                Ok(None)
            }
            async fn record_violation(
                &self,
                _event: ViolationEvent,
            ) -> Result<Option<BanRecord>, StoreError> {
                Ok(None)
            }
            async fn record_session_ban(
                &self,
                _principal: &RiskPrincipal,
                session_id: &str,
                _request_id: &str,
                reason: &str,
                ttl_ms: u64,
                now_ms: u64,
            ) -> Result<Option<BanRecord>, StoreError> {
                let rec = BanRecord {
                    scope: CompactString::const_new("session"),
                    key: CompactString::from(session_id),
                    reason: reason.to_owned(),
                    http_status: 400,
                    expires_at_ms: Some(now_ms + ttl_ms),
                };
                self.persisted_session_bans
                    .lock()
                    .unwrap()
                    .push(rec.clone());
                Ok(Some(rec))
            }
        }

        // Mock HTTP server 1 (`genv-a`): returns Google 429 `RESOURCE_EXHAUSTED`
        let genv_a_hits = Arc::new(AtomicUsize::new(0));
        let genv_a_hits_srv = Arc::clone(&genv_a_hits);
        let genv_a_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let genv_a_addr = genv_a_listener.local_addr().unwrap();
        let genv_a_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = genv_a_listener.accept().await {
                let hits = Arc::clone(&genv_a_hits_srv);
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| {
                                let hits = Arc::clone(&hits);
                                async move {
                                    let _ = req.into_body().collect().await;
                                    hits.fetch_add(1, Ordering::SeqCst);
                                    let err_json = Bytes::from_static(
                                        br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Resource has been exhausted (e.g. check quota)."}}"#,
                                    );
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::TOO_MANY_REQUESTS)
                                            .header("content-type", "application/json")
                                            .body(StreamBody::new(futures_util::stream::once(
                                                async move { Ok::<_, Infallible>(Frame::data(err_json)) },
                                            )))
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        // Mock HTTP server 2 (`genv-b`): healthy in pool during `out1` (must have 0 hits on `out1`
        // proving zero cross-account failover!), and returns 429 when `out3` lands on it.
        let genv_b_hits = Arc::new(AtomicUsize::new(0));
        let genv_b_hits_srv = Arc::clone(&genv_b_hits);
        let genv_b_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let genv_b_addr = genv_b_listener.local_addr().unwrap();
        let genv_b_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = genv_b_listener.accept().await {
                let hits = Arc::clone(&genv_b_hits_srv);
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| {
                                let hits = Arc::clone(&hits);
                                async move {
                                    let _ = req.into_body().collect().await;
                                    hits.fetch_add(1, Ordering::SeqCst);
                                    let err_json = Bytes::from_static(
                                        br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Resource has been exhausted."}}"#,
                                    );
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::TOO_MANY_REQUESTS)
                                            .header("content-type", "application/json")
                                            .body(StreamBody::new(futures_util::stream::once(
                                                async move { Ok::<_, Infallible>(Frame::data(err_json)) },
                                            )))
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        // Mock HTTP server 3 (`cvm-a`): Claude slot returning 200 OK SSE
        let cvm_hits = Arc::new(AtomicUsize::new(0));
        let cvm_hits_srv = Arc::clone(&cvm_hits);
        let cvm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cvm_addr = cvm_listener.local_addr().unwrap();
        let cvm_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = cvm_listener.accept().await {
                let hits = Arc::clone(&cvm_hits_srv);
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| {
                                let hits = Arc::clone(&hits);
                                async move {
                                    let _ = req.into_body().collect().await;
                                    hits.fetch_add(1, Ordering::SeqCst);
                                    let ok_json = Bytes::from_static(
                                        br#"{"id":"msg_cl_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"CLAUDE_OK"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":4,"service_tier":"standard","cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":12}}}"#,
                                    );
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "application/json")
                                            .body(StreamBody::new(futures_util::stream::once(
                                                async move { Ok::<_, Infallible>(Frame::data(ok_json)) },
                                            )))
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
        let snap = ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:genv-a"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-a"),
                    provider: Provider::Google,
                    protocol: None,
                    owner_id: Some(CompactString::const_new("owner-w3")),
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:genv-b"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-b"),
                    provider: Provider::Google,
                    protocol: None,
                    owner_id: Some(CompactString::const_new("owner-w3")),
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("claude_vm:cvm-a"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("cvm-a"),
                    provider: Provider::Anthropic,
                    protocol: None,
                    owner_id: Some(CompactString::const_new("owner-w3")),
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
                },
            ],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    queue_wait_ms: 0,
                    recovery_wait_ms: 0,
                    members: vec![
                        PoolMemberConfig {
                            node_key: CompactString::const_new("gemini_env:genv-a"),
                            node_type: NodeType::GeminiEnv,
                            node_id: CompactString::const_new("genv-a"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: Some(10),
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 1,
                        },
                        PoolMemberConfig {
                            node_key: CompactString::const_new("gemini_env:genv-b"),
                            node_type: NodeType::GeminiEnv,
                            node_id: CompactString::const_new("genv-b"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: Some(5),
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 2,
                        },
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("claude_vm:cvm-a"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("cvm-a"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(10),
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-w3"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: snap.clone(),
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            ..Default::default()
        });
        let default_engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        default_engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-w3-default-off"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: snap,
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            ..Default::default()
        });

        let mut fleet = MockFleetStore::default();
        fleet.vms.insert(
            "genv-a".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("genv-a"),
                node_key: CompactString::const_new("gemini_env:genv-a"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("genv-a")),
                proxy_url: Some(format!("http://{genv_a_addr}")),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        fleet.vms.insert(
            "genv-b".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("genv-b"),
                node_key: CompactString::const_new("gemini_env:genv-b"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("genv-b")),
                proxy_url: Some(format!("http://{genv_b_addr}")),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        fleet.vms.insert(
            "cvm-a".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("cvm-a"),
                node_key: CompactString::const_new("claude_vm:cvm-a"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("acct-claude-a")),
                proxy_url: Some(format!("http://{cvm_addr}")),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        fleet.routing_raw = serde_json::json!({ "logging": { "mode": "debug" } });
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);

        // 0) Default snapshot (`refusal_gemini_429_block_enabled` absent -> false):
        //    Google 429 must NOT trigger 400 stop-loss or persist any 10m session ban!
        let default_risk_store = Arc::new(MemRiskStore {
            snap: Arc::new(RefusalPolicySnapshot::default()),
            persisted_session_bans: Mutex::new(Vec::new()),
        });
        let default_pre_gate: Arc<dyn PreDispatchGate> = Arc::new(UnifiedPreDispatchGate::new(
            Arc::clone(&default_risk_store) as Arc<dyn RiskDataStore>,
        ));
        let default_runner = FailoverRunner::new(
            Arc::clone(&default_engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()) as Arc<dyn LogSink>,
            default_pre_gate,
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );
        let default_out = default_runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_gem_429_default_off"),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
                },
                method: "POST".to_owned(),
                path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from_static(
                    br#"{"contents":[{"role":"user","parts":[{"text":"default off probe"}]}]}"#,
                ),
                api_key: ApiKeyAuthRecord {
                    id: CompactString::const_new("key_w3_default_off"),
                    rate_multiplier: 1.0,
                    owner_id: Some(CompactString::const_new("owner-w3")),
                    tier_policy: Some(serde_json::json!({ "group_id": 9 })),
                    ..ApiKeyAuthRecord::default()
                },
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(default_resp) = default_out else {
            panic!(
                "expected Immediate 429 passthrough when gemini_429_block_enabled is default off"
            );
        };
        assert_eq!(default_resp.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(
            !String::from_utf8_lossy(&default_resp.body).contains(GEMINI_429_BLOCK_MESSAGE),
            "default-off must NOT emit 10m refusal_guard copy"
        );
        assert!(
            default_risk_store
                .persisted_session_bans
                .lock()
                .unwrap()
                .is_empty(),
            "default-off must NOT persist any 10m Gemini 429 session ban"
        );
        // Reset hit counters for the opt-in test below.
        genv_a_hits.store(0, Ordering::SeqCst);
        genv_b_hits.store(0, Ordering::SeqCst);

        let mut opt_in_snap = RefusalPolicySnapshot::default();
        opt_in_snap.settings.insert(
            "refusal_gemini_429_block_enabled".to_owned(),
            serde_json::json!(true),
        );
        let risk_store = Arc::new(MemRiskStore {
            snap: Arc::new(opt_in_snap),
            persisted_session_bans: Mutex::new(Vec::new()),
        });
        let pre_gate: Arc<dyn PreDispatchGate> = Arc::new(UnifiedPreDispatchGate::new(Arc::clone(
            &risk_store,
        )
            as Arc<dyn RiskDataStore>));
        let log_sink = Arc::new(MockLogSink::default());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::clone(&log_sink) as Arc<dyn LogSink>,
            pre_gate,
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );

        let api_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_w3_ban"),
            rate_multiplier: 1.0,
            owner_id: Some(CompactString::const_new("owner-w3")),
            tier_policy: Some(serde_json::json!({ "group_id": 9 })),
            ..ApiKeyAuthRecord::default()
        };

        // 1) Stateless Google request (NO session header!) hits `genv-a` 429:
        //    MUST stop immediately (0 hits on `genv-b`), persist `gemfp_<24hex>`, and return 400 + `x-should-retry: false`!
        let gem_stateless_body = Bytes::from_static(
            br#"{"contents":[{"role":"user","parts":[{"text":"stateless google waf probe"}]}]}"#,
        );
        let out1 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_gem_429_1"),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
                },
                method: "POST".to_owned(),
                path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
                headers: HeaderMap::new(),
                raw_body: gem_stateless_body.clone(),
                api_key: api_key.clone(),
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp1) = out1 else {
            panic!("expected Immediate 400 refusal_guard");
        };
        assert_eq!(resp1.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            resp1
                .headers
                .get("x-should-retry")
                .and_then(|v| v.to_str().ok()),
            Some("false")
        );
        let resp1_str = String::from_utf8_lossy(&resp1.body);
        assert!(
            resp1_str.contains(GEMINI_429_BLOCK_MESSAGE),
            "expected fixed Google 429 message, got: {resp1_str}"
        );
        assert_eq!(genv_a_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            genv_b_hits.load(Ordering::SeqCst),
            1,
            "first Google 429 cools genv-a and switches to genv-b; second consecutive account 429 triggers poison stop-loss"
        );
        {
            let bans = risk_store.persisted_session_bans.lock().unwrap();
            assert_eq!(bans.len(), 1);
            assert!(
                bans[0].key.starts_with("gemfp_"),
                "expected gemfp_<24hex> stateless session key, got: {}",
                bans[0].key
            );
        }

        // 2) Second identical stateless Google request MUST be blocked at Stage 3 BEFORE hitting `genv-a`!
        let out2 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_gem_429_2"),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
                },
                method: "POST".to_owned(),
                path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
                headers: HeaderMap::new(),
                raw_body: gem_stateless_body,
                api_key: api_key.clone(),
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp2) = out2 else {
            panic!("expected Stage 3 Immediate 400 refusal_guard");
        };
        assert_eq!(resp2.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            resp2
                .headers
                .get("x-should-retry")
                .and_then(|v| v.to_str().ok()),
            Some("false")
        );
        assert_eq!(
            genv_a_hits.load(Ordering::SeqCst),
            1,
            "Stage 3 ban must block before dialing upstream"
        );
        assert_eq!(genv_b_hits.load(Ordering::SeqCst), 1);

        // 3) Clear node cooldowns from step 1 so the new session can probe both accounts:
        //    explicit session `sess_shared_cross` hits Google 429 across both accounts -> banned on Google,
        //    while the EXACT SAME session calling Claude (`claude-sonnet-4-6`) returns 200 OK!
        engine.unrest(scheduler_proto::UnrestRequest {
            node_key: CompactString::const_new("gemini_env:genv-a"),
            model_scope: None,
            permanent_only: false,
            ..Default::default()
        });
        engine.unrest(scheduler_proto::UnrestRequest {
            node_key: CompactString::const_new("gemini_env:genv-b"),
            model_scope: None,
            permanent_only: false,
            ..Default::default()
        });
        let mut shared_hdrs = HeaderMap::new();
        shared_hdrs.insert(
            "x-session-id",
            HeaderValue::from_static("sess_shared_cross_12345"),
        );
        let out3 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_gem_shared_1"),
                endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
                method: "POST".to_owned(),
                path: "/v1/chat/completions".to_owned(),
                headers: shared_hdrs.clone(),
                raw_body: Bytes::from_static(
                    br#"{"model":"gemini-2.5-pro","stream":false,"messages":[{"role":"user","content":"hi"}]}"#,
                ),
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp3) = out3 else {
            panic!("expected Google 400 refusal_guard");
        };
        assert_eq!(resp3.status, StatusCode::BAD_REQUEST);

        // Same `sess_shared_cross_12345` on Claude MUST succeed 200 OK (and preserve `service_tier` + 1h cache split + stream=0)!
        let out_claude = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_claude_shared_2"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: shared_hdrs,
                raw_body: Bytes::from_static(
                    br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":64,"messages":[{"role":"user","content":"hello claude"}]}"#,
                ),
                api_key,
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_cl) = out_claude else {
            panic!("expected Claude 200 OK");
        };
        assert_eq!(resp_cl.status, StatusCode::OK);
        let cl_json: serde_json::Value = serde_json::from_slice(&resp_cl.body).unwrap();
        assert_eq!(cl_json["usage"]["service_tier"], "standard");
        assert_eq!(
            cl_json["usage"]["cache_creation"]["ephemeral_1h_input_tokens"],
            12
        );
        {
            let usage_rows = log_sink.usage.lock().unwrap();
            assert_eq!(
                usage_rows.len(),
                4,
                "both upstream 429 stop-loss and Stage 3 refusal_guard blocks must persist UsageLogRow"
            );
            let r1 = &usage_rows[0];
            assert_eq!(r1.request_id, "req_gem_429_1");
            assert_eq!(r1.status, Some(400));
            assert_eq!(r1.upstream_status, Some(429));
            assert_eq!(r1.error_code.as_deref(), Some("refusal_guard"));
            assert_eq!(r1.error_message.as_deref(), Some(GEMINI_429_BLOCK_MESSAGE));
            assert_eq!(r1.final_state.as_deref(), Some("refusal_session"));
            assert_eq!(r1.attempt_count, Some(2));
            assert_eq!(r1.via.as_deref(), Some("craggemini"));
            assert_eq!(r1.group_id, Some(9));
            assert_eq!(r1.vm_owner_user_id.as_deref(), Some("owner-w3"));
            let r1_details: serde_json::Value =
                serde_json::from_str(r1.error_details.as_deref().unwrap()).unwrap();
            assert_eq!(r1_details["upstream_status"], 429);
            assert!(
                r1_details["ban_session_id"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("gemfp_")
            );

            let r2 = &usage_rows[1];
            assert_eq!(r2.request_id, "req_gem_429_2");
            assert_eq!(r2.status, Some(400));
            assert_eq!(r2.upstream_status, None);
            assert_eq!(r2.error_code.as_deref(), Some("refusal_guard"));
            assert_eq!(r2.error_message.as_deref(), Some(GEMINI_429_BLOCK_MESSAGE));
            assert_eq!(r2.final_state.as_deref(), Some("refusal_session"));
            assert_eq!(r2.via.as_deref(), Some("refusal-guard"));
            assert_eq!(r2.attempt_count, Some(0));
            assert_eq!(r2.group_id, Some(9));

            let r3 = &usage_rows[2];
            assert_eq!(r3.request_id, "req_gem_shared_1");
            assert_eq!(r3.status, Some(400));
            assert_eq!(r3.upstream_status, Some(429));
            assert_eq!(r3.error_code.as_deref(), Some("refusal_guard"));
            assert_eq!(r3.final_state.as_deref(), Some("refusal_session"));

            assert_eq!(usage_rows.last().unwrap().request_id, "req_claude_shared_2");
            assert_eq!(usage_rows.last().unwrap().stream, Some(0));
            assert_eq!(usage_rows.last().unwrap().cache_creation_1h_tokens, 12);

            let attempt_rows = log_sink.attempts.lock().unwrap();
            assert_eq!(
                attempt_rows
                    .iter()
                    .filter(|a| a.request_id == "req_gem_429_1")
                    .count(),
                2,
                "upstream Gemini 429 switch + stop-loss must record both RequestAttemptRows"
            );
            assert_eq!(
                attempt_rows
                    .iter()
                    .filter(|a| a.request_id == "req_gem_429_2")
                    .count(),
                0,
                "Stage 3 pre-dispatch block must not record RequestAttemptRow"
            );

            let debug_rows = log_sink.debug.lock().unwrap();
            let d1 = debug_rows
                .iter()
                .find(|d| d.request_id == "req_gem_429_1")
                .expect("expected debug row for req_gem_429_1");
            let d1_json: serde_json::Value = serde_json::from_str(&d1.record_json).unwrap();
            assert!(!d1_json["inbound_body"].is_null());
            assert!(!d1_json["outbound_body"].is_null());
            assert_eq!(d1_json["response"]["status"], 400);
            let d2 = debug_rows
                .iter()
                .find(|d| d.request_id == "req_gem_429_2")
                .expect("expected debug row for req_gem_429_2");
            let d2_json: serde_json::Value = serde_json::from_str(&d2.record_json).unwrap();
            assert!(!d2_json["inbound_body"].is_null());
            assert_eq!(d2_json["response"]["status"], 400);
        }

        genv_a_srv.abort();
        genv_b_srv.abort();
        cvm_srv.abort();
    }

    async fn run_inbound_gate(
        request_id: &'static str,
        headers: HeaderMap,
        raw_body: &'static [u8],
        status: StatusCode,
        log_mode: &'static str,
    ) -> (serde_json::Value, Arc<MockLogSink>) {
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(MockFleetStore {
            routing_raw: serde_json::json!({
                "compatibility": {
                    "claude_code_only": true,
                    "blocked_clients": { "openclaw": true }
                },
                "logging": { "mode": log_mode }
            }),
            ..MockFleetStore::default()
        });
        let log_sink = Arc::new(MockLogSink::default());
        let runner = FailoverRunner::new(
            sample_engine_with_claude_vm(),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                fleet,
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );
        let outcome = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new(request_id),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers,
                raw_body: Bytes::from_static(raw_body),
                api_key: ApiKeyAuthRecord {
                    id: CompactString::const_new("k_managed"),
                    role: CompactString::const_new("user"),
                    rate_multiplier: 1.0,
                    ..ApiKeyAuthRecord::default()
                },
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(rendered) = outcome else {
            panic!("expected immediate response from inbound gate");
        };
        assert_eq!(rendered.status, status);
        let body = serde_json::from_slice(&rendered.body).unwrap();
        (body, log_sink)
    }

    async fn assert_inbound_gate_log(
        request_id: &'static str,
        headers: HeaderMap,
        raw_body: &'static [u8],
        status: StatusCode,
    ) -> (UsageLogRow, serde_json::Value) {
        let (body, log_sink) =
            run_inbound_gate(request_id, headers, raw_body, status, "debug").await;
        let usage_rows = log_sink.usage.lock().unwrap();
        assert_eq!(usage_rows.len(), 1, "missing usage row for {request_id}");
        let usage = &usage_rows[0];
        assert_eq!(usage.request_id, request_id);
        assert_eq!(usage.status, Some(i32::from(status.as_u16())));
        assert!(log_sink.attempts.lock().unwrap().is_empty());
        let debug_rows = log_sink.debug.lock().unwrap();
        assert_eq!(debug_rows.len(), 1);
        assert_eq!(debug_rows[0].request_id, request_id);
        let debug: serde_json::Value = serde_json::from_str(&debug_rows[0].record_json).unwrap();
        assert_eq!(debug["inbound_body"]["model"], "claude-haiku-4-5");
        assert_eq!(debug["response"]["status"], status.as_u16());
        (usage.clone(), body)
    }

    #[tokio::test]
    async fn inbound_gate_log_claude_code_only_rejection() {
        let (usage, body) = assert_inbound_gate_log(
            "req_cco",
            HeaderMap::new(),
            br#"{"model":"claude-haiku-4-5","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#,
            StatusCode::FORBIDDEN,
        )
        .await;
        assert_eq!(body["error"]["code"], "claude_code_only");
        assert_eq!(usage.final_state.as_deref(), Some("claude_code_only"));
        assert_eq!(usage.error_code.as_deref(), Some("claude_code_only"));
        assert_eq!(
            usage.error_message.as_deref(),
            Some("当前仅允许官方 Claude Code 客户端调用 Claude 模型。请使用 Claude 官方客户端。")
        );
        let details: serde_json::Value =
            serde_json::from_str(usage.error_details.as_deref().unwrap()).unwrap();
        assert_eq!(
            details["fail_reasons"],
            serde_json::json!(["invalid_user_id"])
        );
    }

    #[tokio::test]
    async fn inbound_gate_log_blocked_client_rejection() {
        let (usage, body) = assert_inbound_gate_log(
            "req_client_blocked",
            HeaderMap::new(),
            br#"{"model":"claude-haiku-4-5","max_tokens":64,"messages":[{"role":"user","content":"hi"}],"tools":[{"name":"mcp__openclaw__search","input_schema":{"type":"object"}}]}"#,
            StatusCode::FORBIDDEN,
        )
        .await;
        assert_eq!(body["error"]["code"], "blocked_client");
        assert_eq!(usage.final_state.as_deref(), Some("client_blocked"));
        assert_eq!(usage.error_code.as_deref(), Some("client_blocked"));
        assert_eq!(
            usage.error_message.as_deref(),
            Some("当前不支持 OpenClaw 客户端调用 Claude 模型。")
        );
        assert_eq!(usage.has_tools, Some(1));
    }

    #[tokio::test]
    async fn inbound_gate_log_desktop_connection_probe() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::USER_AGENT,
            http::HeaderValue::from_static("Mozilla/5.0 Claude/1.0.0 Electron/35.0.0"),
        );
        headers.insert(
            "anthropic-version",
            http::HeaderValue::from_static("2023-06-01"),
        );
        let (usage, body) = assert_inbound_gate_log(
            "req_desktop_probe",
            headers,
            br#"{"model":"claude-haiku-4-5","max_tokens":1,"messages":[{"role":"user","content":"."}]}"#,
            StatusCode::OK,
        )
        .await;
        assert_eq!(body["content"][0]["text"], "OK");
        assert_eq!(usage.final_state.as_deref(), Some("verified"));
        assert_eq!(usage.via.as_deref(), Some("desktop-connection-probe"));
        assert_eq!(usage.error_code, None);
        assert_eq!(usage.error_message, None);
        assert_eq!(usage.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(usage.attempt_count, Some(0));
        assert_eq!(usage.upstream_status, None);
        assert_eq!((usage.input_tokens, usage.output_tokens), (0, 0));
        assert_eq!(
            usage.user_agent.as_deref(),
            Some("Mozilla/5.0 Claude/1.0.0 Electron/35.0.0")
        );
    }

    #[tokio::test]
    async fn inbound_gate_log_off_mode_writes_nothing() {
        // `logging.mode = off` only silences the log: the reject / local probe answer is unchanged.
        let (body, log_sink) = run_inbound_gate(
            "req_cco_off",
            HeaderMap::new(),
            br#"{"model":"claude-haiku-4-5","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#,
            StatusCode::FORBIDDEN,
            "off",
        )
        .await;
        assert_eq!(body["error"]["code"], "claude_code_only");
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::USER_AGENT,
            http::HeaderValue::from_static("Mozilla/5.0 Claude/1.0.0 Electron/35.0.0"),
        );
        headers.insert(
            "anthropic-version",
            http::HeaderValue::from_static("2023-06-01"),
        );
        let (probe, probe_sink) = run_inbound_gate(
            "req_probe_off",
            headers,
            br#"{"model":"claude-haiku-4-5","max_tokens":1,"messages":[{"role":"user","content":"."}]}"#,
            StatusCode::OK,
            "off",
        )
        .await;
        assert_eq!(probe["content"][0]["text"], "OK");
        for sink in [&log_sink, &probe_sink] {
            assert!(sink.usage.lock().unwrap().is_empty());
            assert!(sink.debug.lock().unwrap().is_empty());
            assert!(sink.attempts.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn wave3_sticky_beta_retry_prefix_cache_and_count_tokens_gates() {
        // Slot server: 1st request returns 400 rejecting `cache-diagnosis-2026-04-07`;
        // 2nd+ requests assert `cache-diagnosis-2026-04-07` and body `diagnostics` were stripped and return 200 OK!
        let call_no = Arc::new(AtomicUsize::new(0));
        let call_no_srv = Arc::clone(&call_no);
        let count_headers = Arc::new(Mutex::new(Vec::new()));
        let count_headers_srv = Arc::clone(&count_headers);
        let captured_betas: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_betas_srv = Arc::clone(&captured_betas);
        let captured_bodies: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_bodies_srv = Arc::clone(&captured_bodies);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let cn = Arc::clone(&call_no_srv);
                let counts = Arc::clone(&count_headers_srv);
                let betas = Arc::clone(&captured_betas_srv);
                let bodies = Arc::clone(&captured_bodies_srv);
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| {
                                let cn = Arc::clone(&cn);
                                let counts = Arc::clone(&counts);
                                let betas = Arc::clone(&betas);
                                let bodies = Arc::clone(&bodies);
                                async move {
                                    let req_path = req.uri().path().to_owned();
                                    let beta_hdr = req
                                        .headers()
                                        .get("anthropic-beta")
                                        .and_then(|v| v.to_str().ok())
                                        .unwrap_or("")
                                        .to_owned();
                                    let b = req.into_body().collect().await.unwrap().to_bytes();
                                    let j: serde_json::Value =
                                        serde_json::from_slice(&b).unwrap_or_default();

                                    let (status, resp_bytes) = if req_path.contains("count_tokens")
                                    {
                                        let mut counts = counts.lock().unwrap();
                                        counts.push(beta_hdr);
                                        match counts.len() {
                                            1 => (StatusCode::BAD_REQUEST, Bytes::from_static(br#"{"error":{"message":"Unexpected value(s) 'cache-diagnosis-2026-04-07' for the 'anthropic-beta' header"}}"#)),
                                            2 => (StatusCode::OK, Bytes::from_static(br#"{"input_tokens":777}"#)),
                                            _ => (StatusCode::BAD_REQUEST, Bytes::from_static(br#"{"error":{"message":"Unexpected value(s) 'tool-provenance-2026-10-26' for the 'anthropic-beta' header"}}"#)),
                                        }
                                    } else {
                                        let idx = cn.fetch_add(1, Ordering::SeqCst);
                                        betas.lock().unwrap().push(beta_hdr);
                                        bodies.lock().unwrap().push(j);
                                        if idx == 0 {
                                            (
                                                StatusCode::BAD_REQUEST,
                                                Bytes::from_static(
                                                    br#"{"type":"error","error":{"type":"invalid_request_error","message":"Unexpected value(s) 'cache-diagnosis-2026-04-07' for the 'anthropic-beta' header"}}"#,
                                                ),
                                            )
                                        } else {
                                            (
                                                StatusCode::OK,
                                                Bytes::from_static(
                                                    br#"{"id":"msg_w3_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"OK"}],"stop_reason":"end_turn","usage":{"input_tokens":8,"output_tokens":2}}"#,
                                                ),
                                            )
                                        }
                                    };
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(status)
                                            .header("content-type", "application/json")
                                            .body(StreamBody::new(futures_util::stream::once(
                                                async move {
                                                    Ok::<_, Infallible>(Frame::data(resp_bytes))
                                                },
                                            )))
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let engine = sample_engine_with_claude_vm();
        let mut fleet = MockFleetStore {
            routing_raw: serde_json::json!({
                "compatibility": {
                    "claude_code_only": true,
                    "count_tokens": true,
                    "count_tokens_mode": "passthrough",
                    "blocked_clients": { "openclaw": true }
                },
                "anthropic": {
                    "brand_sanitizer": {
                        "enabled": true,
                        "custom_rules": [
                            { "id": "r_acme", "pattern": "*ACME_SECRET*", "replacement": "CLEAN_CORP" }
                        ]
                    }
                }
            }),
            ..MockFleetStore::default()
        };
        fleet.vms.insert(
            "vm1".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm1"),
                node_key: CompactString::const_new("claude_vm:vm1"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("acct-vm1")),
                proxy_url: Some(format!("http://{addr}")),
                virtual_cwd: Some("/workspace/slot-vm1".to_owned()),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );

        let managed_key = ApiKeyAuthRecord {
            id: CompactString::const_new("k_managed"),
            role: CompactString::const_new("user"),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        };

        // A) `/v1/messages/count_tokens` MUST enforce `claude_code_only` (403) on unverified clients!
        let ct_rejected = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_ct_rej"),
                endpoint_kind: InboundEndpointKind::AnthropicCountTokens,
                method: "POST".to_owned(),
                path: "/v1/messages/count_tokens".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from_static(
                    br#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hello"}]}"#,
                ),
                api_key: managed_key,
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(ct_resp) = ct_rejected else {
            panic!("expected 403 on count_tokens");
        };
        assert_eq!(ct_resp.status, StatusCode::FORBIDDEN);

        // B) `#3141` Master key + `x-kin-pin-vm` (`panelDiagnostics`) bypasses `claude_code_only`!
        let master_key = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        };
        let mut pin_hdrs = HeaderMap::new();
        pin_hdrs.insert("x-kin-pin-vm", HeaderValue::from_static("vm1"));
        pin_hdrs.insert("x-session-id", HeaderValue::from_static("sess_prefix_w3"));

        let count_request = |id: &'static str| UnifiedRequestContext {
            request_id: CompactString::const_new(id),
            endpoint_kind: InboundEndpointKind::AnthropicCountTokens,
            method: "POST".to_owned(),
            path: "/v1/messages/count_tokens".to_owned(),
            headers: pin_hdrs.clone(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hello"}]}"#,
            ),
            api_key: master_key.clone(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        };
        let ct_master = runner
            .execute_unified(count_request("req_ct_master"))
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(ct_master_resp) = ct_master else {
            panic!("expected 200 on master pinned count_tokens");
        };
        assert_eq!(ct_master_resp.status, StatusCode::OK);
        let ct_json: serde_json::Value = serde_json::from_slice(&ct_master_resp.body).unwrap();
        // `"hello"`: 4 (msg) + ceil(5/3.5)=2 + 3 (reply) = 9
        assert_eq!(
            ct_json["input_tokens"], 9,
            "count_tokens must use local estimator even under legacy passthrough mode"
        );
        let result = runner
            .execute_unified(count_request("req_ct_passthrough"))
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(ct_pass_resp) = result else {
            panic!("expected immediate local response under legacy passthrough")
        };
        assert_eq!(ct_pass_resp.status, StatusCode::OK);
        let ct_pass_json: serde_json::Value = serde_json::from_slice(&ct_pass_resp.body).unwrap();
        assert_eq!(ct_pass_json["input_tokens"], 9);
        assert!(runner.sticky_rejected_betas_for("acct-vm1").is_empty());
        assert!(
            count_headers.lock().unwrap().is_empty(),
            "count_tokens must never dial upstream"
        );

        // C) Turn 1 triggers Sticky Beta 400 -> auto-strips `cache-diagnosis-2026-04-07` & `diagnostics`
        //    on same-slot retry, applies `ACME_SECRET -> CLEAN_CORP` + `virtual_cwd`, and confirms `#3106` prefix cache!
        let turn1 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_w3_t1"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: pin_hdrs.clone(),
                raw_body: Bytes::from_static(
                    br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":64,"system":"ACME_SECRET line\nWorking directory: /Users/alice/myproj","messages":[{"role":"user","content":[{"type":"text","text":"Working directory: /Users/alice/myproj","cache_control":{"type":"ephemeral"}}]}]}"#,
                ),
                api_key: master_key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(t1_resp) = turn1 else {
            panic!("expected 200 after sticky beta retry");
        };
        assert_eq!(t1_resp.status, StatusCode::OK);
        assert_eq!(call_no.load(Ordering::SeqCst), 2);
        {
            let betas = captured_betas.lock().unwrap();
            assert!(betas[0].contains("tool-provenance-2026-10-26"));
            assert!(betas[0].contains("cache-diagnosis-2026-04-07"));
            assert!(!betas[1].contains("cache-diagnosis-2026-04-07"));
            let bodies = captured_bodies.lock().unwrap();
            assert!(bodies[0].get("diagnostics").is_some());
            assert!(bodies[1].get("diagnostics").is_none());
            let body1_str = serde_json::to_string(&bodies[1]).unwrap();
            assert!(body1_str.contains("CLEAN_CORP"));
            assert!(!body1_str.contains("ACME_SECRET"));
            assert!(body1_str.contains("/Users/alice/myproj"));
            assert!(!body1_str.contains("/workspace/slot-vm1"));
        }

        // D) Turn 2 (moving `cache_control` off Turn 1!) reuses Turn 1 from `#3106` `SanitizerPrefixCache`!
        let turn2 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_w3_t2"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: pin_hdrs,
                raw_body: Bytes::from_static(
                    br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":64,"system":"ACME_SECRET line\nWorking directory: /Users/alice/myproj","messages":[{"role":"user","content":[{"type":"text","text":"Working directory: /Users/alice/myproj"}]},{"role":"assistant","content":[{"type":"text","text":"OK"}]},{"role":"user","content":[{"type":"text","text":"follow up","cache_control":{"type":"ephemeral"}}]}]}"#,
                ),
                api_key: master_key,
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(t2_resp) = turn2 else {
            panic!("expected 200 on Turn 2");
        };
        assert_eq!(t2_resp.status, StatusCode::OK);
        let cache_stats = runner.sanitizer_prefix_cache().lock().unwrap().stats();
        assert!(
            cache_stats.system_hits >= 1 && cache_stats.turns_reused >= 1,
            "expected SanitizerPrefixCache system_hits >= 1 and turns_reused >= 1, got: {cache_stats:?}"
        );

        srv.abort();
    }

    async fn count_tokens_upstream(
        ct_hits_srv: Arc<AtomicUsize>,
        responses: Arc<tokio::sync::Semaphore>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        count_tokens_upstream_with(ct_hits_srv, responses, |_| {
            (StatusCode::OK, br#"{"input_tokens":4500}"#)
        })
        .await
    }

    async fn count_tokens_upstream_with(
        ct_hits_srv: Arc<AtomicUsize>,
        responses: Arc<tokio::sync::Semaphore>,
        responder: fn(usize) -> (StatusCode, &'static [u8]),
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits = Arc::clone(&ct_hits_srv);
                let responses = Arc::clone(&responses);
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |_req: Request<Incoming>| {
                                let hits = Arc::clone(&hits);
                                let responses = Arc::clone(&responses);
                                async move {
                                    let hit = hits.fetch_add(1, Ordering::SeqCst);
                                    let _permit = responses.acquire().await.unwrap();
                                    let (status, body) = responder(hit);
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(status)
                                            .header("content-type", "application/json")
                                            .body(StreamBody::new(futures_util::stream::once(
                                                async move {
                                                    Ok::<_, Infallible>(Frame::data(
                                                        Bytes::from_static(body),
                                                    ))
                                                },
                                            )))
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        (addr, srv)
    }

    fn count_tokens_runner(
        engine: &Arc<SchedulerEngine>,
        addr: std::net::SocketAddr,
        mode: Option<&str>,
        logs: Arc<MockLogSink>,
    ) -> FailoverRunner {
        count_tokens_runner_with_gate(engine, addr, mode, logs, Arc::new(NoopPreDispatchGate))
    }

    fn count_tokens_runner_with_gate(
        engine: &Arc<SchedulerEngine>,
        addr: std::net::SocketAddr,
        mode: Option<&str>,
        logs: Arc<MockLogSink>,
        gate: Arc<dyn PreDispatchGate>,
    ) -> FailoverRunner {
        let mut fleet = MockFleetStore {
            routing_raw: serde_json::json!({
                "compatibility": {
                    "claude_code_only": false
                }
            }),
            ..MockFleetStore::default()
        };
        if let Some(mode) = mode {
            fleet.routing_raw["compatibility"]["count_tokens_mode"] = mode.into();
        }
        fleet.vms.insert(
            "vm1".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm1"),
                node_key: CompactString::const_new("claude_vm:vm1"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("acct-vm1")),
                proxy_url: Some(format!("http://{addr}")),
                virtual_cwd: Some("/workspace/slot-vm1".to_owned()),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        FailoverRunner::new(
            Arc::clone(engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            logs,
            gate,
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        )
    }

    fn count_tokens_request(id: &str) -> UnifiedRequestContext {
        let managed_key = ApiKeyAuthRecord {
            id: CompactString::const_new("k_ct_modes"),
            role: CompactString::const_new("user"),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        };
        UnifiedRequestContext {
            request_id: CompactString::from(id),
            endpoint_kind: InboundEndpointKind::AnthropicCountTokens,
            method: "POST".to_owned(),
            path: "/v1/messages/count_tokens".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                r#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"你好世界"}]}"#
                    .as_bytes(),
            ),
            api_key: managed_key,
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        }
    }

    #[tokio::test]
    async fn count_tokens_modes_all_force_local_with_zero_upstream_hits() {
        let ct_hits = Arc::new(AtomicUsize::new(0));
        let (addr, srv) = count_tokens_upstream(
            Arc::clone(&ct_hits),
            Arc::new(tokio::sync::Semaphore::new(4)),
        )
        .await;
        let engine = sample_engine_with_claude_vm();

        // Missing mode, local, legacy calibrated, legacy passthrough, and unknown legacy value
        // all short-circuit locally with CJK-aware estimate == 13 and ZERO upstream hits.
        for (idx, mode) in [
            None,
            Some("local"),
            Some("calibrated"),
            Some("passthrough"),
            Some("legacy_unknown"),
        ]
        .into_iter()
        .enumerate()
        {
            let logs = Arc::new(MockLogSink::default());
            let runner = count_tokens_runner(&engine, addr, mode, Arc::clone(&logs));
            let res = runner
                .execute_unified(count_tokens_request(&format!("req_mode_{idx}")))
                .await
                .unwrap();
            let UnifiedExecutionOutcome::Immediate(resp) = res else {
                panic!("expected immediate local response for mode={mode:?}");
            };
            assert_eq!(resp.status, StatusCode::OK, "mode={mode:?}");
            let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
            assert_eq!(
                body["input_tokens"].as_u64(),
                Some(13),
                "mode={mode:?} must return local CJK estimate"
            );
            assert!(
                logs.usage.lock().unwrap().is_empty(),
                "count_tokens must not emit billing usage logs"
            );
            assert_eq!(engine.health().active_leases, 0);
        }
        assert_eq!(
            ct_hits.load(Ordering::SeqCst),
            0,
            "count_tokens must never dial mock upstream under any mode"
        );

        // Governance gates (`blocked_clients`) still apply before local short-circuit.
        let mut blocked_fleet = MockFleetStore {
            routing_raw: serde_json::json!({
                "compatibility": {
                    "claude_code_only": false,
                    "count_tokens_mode": "calibrated",
                    "blocked_clients": { "openclaw": true }
                }
            }),
            ..MockFleetStore::default()
        };
        blocked_fleet.vms.clear();
        let blocked_fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(blocked_fleet);
        let blocked_runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&blocked_fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&blocked_fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );
        let mut blocked_req = count_tokens_request("req_blocked_openclaw");
        blocked_req.raw_body = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","system":"You are running inside OpenClaw.","messages":[{"role":"user","content":"hi"}]}"#,
        );
        let UnifiedExecutionOutcome::Immediate(blocked_resp) =
            blocked_runner.execute_unified(blocked_req).await.unwrap()
        else {
            panic!("expected 403 for blocked client");
        };
        assert_eq!(blocked_resp.status, StatusCode::FORBIDDEN);
        assert_eq!(ct_hits.load(Ordering::SeqCst), 0);

        srv.abort();
    }

    #[tokio::test]
    async fn count_tokens_local_burst_never_acquires_leases_or_hits_upstream() {
        use futures_util::stream::{FuturesUnordered, StreamExt};

        let hits = Arc::new(AtomicUsize::new(0));
        let responses = Arc::new(tokio::sync::Semaphore::new(0));
        let (addr, srv) = count_tokens_upstream(Arc::clone(&hits), Arc::clone(&responses)).await;
        let engine = sample_engine_with_claude_vm();
        let logs = Arc::new(MockLogSink::default());
        let runner = count_tokens_runner(&engine, addr, Some("calibrated"), Arc::clone(&logs));
        let mut burst: FuturesUnordered<_> = (0..24)
            .map(|index| runner.execute_unified(count_tokens_request(&format!("burst-{index}"))))
            .collect();
        tokio::time::timeout(Duration::from_secs(10), async {
            for _ in 0..24 {
                let result = burst.next().await.unwrap().expect("local count");
                let UnifiedExecutionOutcome::Immediate(response) = result else {
                    panic!("expected local response");
                };
                assert_eq!(response.status, StatusCode::OK);
                let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
                assert_eq!(body, serde_json::json!({"input_tokens": 13}));
            }
        })
        .await
        .expect("count_tokens burst stalled");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(engine.health().active_leases, 0);
        assert!(logs.usage.lock().unwrap().is_empty());
        srv.abort();
    }

    #[tokio::test]
    async fn count_tokens_returns_200_locally_even_when_no_accounts_are_available() {
        for telemetry in [
            NodeTelemetryUpdate {
                schedulable: Some(false),
                unschedulable_reason: Some(Some("no_credential".into())),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                kernel_busy: Some(true),
                external_in_flight: Some(2),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                quota_util_5h_pct: Some(100.0),
                external_in_flight: Some(2),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                runtime_max_concurrency: Some(Some(0)),
                ..Default::default()
            },
        ] {
            let engine = sample_engine_with_claude_vm_and_telemetry(vec![NodeTelemetryUpdate {
                node_key: "claude_vm:vm1".into(),
                ..telemetry
            }]);
            let logs = Arc::new(MockLogSink::default());
            let runner =
                count_tokens_runner(&engine, ([127, 0, 0, 1], 1).into(), None, Arc::clone(&logs));
            let UnifiedExecutionOutcome::Immediate(resp) = runner
                .execute_unified(count_tokens_request("unavailable"))
                .await
                .unwrap()
            else {
                panic!("expected immediate local count_tokens response");
            };
            assert_eq!(resp.status, StatusCode::OK);
            let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
            assert_eq!(body, serde_json::json!({"input_tokens": 13}));
            assert!(logs.usage.lock().unwrap().is_empty());
            assert_eq!(engine.health().active_leases, 0);
        }
    }

    #[tokio::test]
    async fn unified_responses_compact_is_gemini_only_routes_to_craggemini_and_falls_back_on_404() {
        use gateway_proto::wire::openai_responses::decode_compaction_summary;
        use http::{HeaderMap, StatusCode};
        use serde_json::{Value, json};
        use std::sync::atomic::{AtomicBool, Ordering};

        type CapturedReq = (String, Option<String>, Option<String>, Value);
        let captured: Arc<Mutex<Vec<CapturedReq>>> = Arc::new(Mutex::new(Vec::new()));
        let return_404_on_compact = Arc::new(AtomicBool::new(false));
        let cap_srv = Arc::clone(&captured);
        let r404_srv = Arc::clone(&return_404_on_compact);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let cap_c = Arc::clone(&cap_srv);
                let r404_c = Arc::clone(&r404_srv);
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| {
                                let cap = Arc::clone(&cap_c);
                                let r404 = Arc::clone(&r404_c);
                                async move {
                                    let path = req.uri().path().to_owned();
                                    let compact_hdr = req
                                        .headers()
                                        .get("x-craggemini-compact")
                                        .and_then(|v| v.to_str().ok())
                                        .map(str::to_owned);
                                    let eph_hdr = req
                                        .headers()
                                        .get("x-craggemini-session-ephemeral")
                                        .and_then(|v| v.to_str().ok())
                                        .map(str::to_owned);
                                    let raw = req
                                        .into_body()
                                        .collect()
                                        .await
                                        .map(|b| b.to_bytes())
                                        .unwrap_or_default();
                                    let val: Value =
                                        serde_json::from_slice(&raw).unwrap_or(Value::Null);
                                    cap.lock()
                                        .unwrap()
                                        .push((path.clone(), compact_hdr, eph_hdr, val));
                                    let (status, content_type, resp_body) = if path
                                        .ends_with("/responses/compact")
                                        && r404.load(Ordering::SeqCst)
                                    {
                                        (
                                            StatusCode::NOT_FOUND,
                                            "application/json",
                                            Bytes::from_static(
                                                br#"{"error":{"code":"not_found","message":"route not found"}}"#,
                                            ),
                                        )
                                    } else {
                                        (
                                            StatusCode::OK,
                                            "text/event-stream",
                                            Bytes::from_static(
                                                b"data: {\"responseId\":\"resp_gem_cmp\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Handoff summary OK.\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":7,\"totalTokenCount\":27}}\n\n",
                                            ),
                                        )
                                    };
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(status)
                                            .header("content-type", content_type)
                                            .body(StreamBody::new(futures_util::stream::once(
                                                async move {
                                                    Ok::<_, Infallible>(Frame::data(resp_body))
                                                },
                                            )))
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
        let snap = ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("gemini_env:genv-cmp"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("genv-cmp"),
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
                    node_key: CompactString::const_new("gemini_env:genv-cmp"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-cmp"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: Some(10),
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-cmp"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: snap,
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            ..Default::default()
        });

        let mut fleet = MockFleetStore::default();
        fleet.vms.insert(
            "genv-cmp".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("genv-cmp"),
                node_key: CompactString::const_new("gemini_env:genv-cmp"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("genv-cmp")),
                proxy_url: Some(format!("http://{addr}")),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );

        let gemini_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_gem_cmp"),
            tier_policy: Some(json!({ "group_type": "gemini" })),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        };

        // 1) Non-Gemini models MUST be rejected with 404 `unsupported_endpoint` even on a `gemini` key.
        for bad_model in ["claude-sonnet-4-6", "gpt-5.4"] {
            let out = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::new(format!("req_reject_{bad_model}")),
                    endpoint_kind: InboundEndpointKind::OpenAiResponsesCompact,
                    method: "POST".to_owned(),
                    path: "/v1/responses/compact".to_owned(),
                    headers: HeaderMap::new(),
                    raw_body: Bytes::from(
                        serde_json::to_vec(&json!({
                            "model": bad_model,
                            "input": [{ "role": "user", "content": "hi" }]
                        }))
                        .unwrap(),
                    ),
                    api_key: gemini_key.clone(),
                    client_ip: None,
                    device_id: None,
                    enabled_platforms: EnabledTargetPlatforms::all(),
                })
                .await
                .unwrap();
            let UnifiedExecutionOutcome::Immediate(resp) = out else {
                panic!("expected 404 Immediate for {bad_model}");
            };
            assert_eq!(resp.status, StatusCode::NOT_FOUND);
            let err_val: Value = serde_json::from_slice(&resp.body).unwrap();
            assert_eq!(err_val["error"]["code"], "unsupported_endpoint");
        }
        assert!(captured.lock().unwrap().is_empty());

        // 2) Gemini model routes to `/internal/v1/accounts/genv-cmp/responses/compact` and emits `response.compaction`.
        let ok_out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_gem_cmp_ok"),
                endpoint_kind: InboundEndpointKind::OpenAiResponsesCompact,
                method: "POST".to_owned(),
                path: "/v1/responses/compact".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&json!({
                        "model": "gemini-2.5-pro",
                        "tools": [{ "type": "function", "name": "bash", "parameters": { "type": "object" } }],
                        "input": [{ "role": "user", "content": "Summarize our progress." }]
                    }))
                    .unwrap(),
                ),
                api_key: gemini_key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(ok_resp) = ok_out else {
            panic!("expected Immediate 200 compaction response");
        };
        assert_eq!(ok_resp.status, StatusCode::OK);
        let ok_val: Value = serde_json::from_slice(&ok_resp.body).unwrap();
        assert_eq!(ok_val["object"], "response.compaction");
        assert_eq!(
            decode_compaction_summary(ok_val["output"][0]["encrypted_content"].as_str().unwrap())
                .as_deref(),
            Some("Handoff summary OK.")
        );
        {
            let cap = captured.lock().unwrap();
            assert_eq!(cap.len(), 1);
            assert_eq!(cap[0].0, "/internal/v1/accounts/genv-cmp/responses/compact");
            assert_eq!(cap[0].1.as_deref(), Some("1"));
            assert_eq!(cap[0].2.as_deref(), Some("1"));
            assert!(cap[0].3["body"].get("tools").is_none());
            assert!(cap[0].3.get("conversation_id").is_none());
        }

        // 3) Legacy craggemini returning 404 on `/responses/compact` transparently falls back to `/messages`.
        return_404_on_compact.store(true, Ordering::SeqCst);
        let fb_out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_gem_cmp_fb"),
                endpoint_kind: InboundEndpointKind::OpenAiResponsesCompact,
                method: "POST".to_owned(),
                path: "/responses/compact".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&json!({
                        "model": "gemini-2.5-pro",
                        "input": [{ "role": "user", "content": "Fallback turn." }]
                    }))
                    .unwrap(),
                ),
                api_key: gemini_key,
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(fb_resp) = fb_out else {
            panic!("expected Immediate 200 fallback compaction response");
        };
        assert_eq!(fb_resp.status, StatusCode::OK);
        {
            let cap = captured.lock().unwrap();
            assert_eq!(cap.len(), 3);
            assert_eq!(cap[1].0, "/internal/v1/accounts/genv-cmp/responses/compact");
            assert_eq!(cap[2].0, "/internal/v1/accounts/genv-cmp/messages");
            assert_eq!(cap[2].1.as_deref(), Some("1"));
        }

        srv.abort();
    }

    #[tokio::test]
    async fn gemini_non_ban_429_http_and_sse_failover_without_session_ban() {
        use gateway_risk::{GEMINI_429_BLOCK_MESSAGE, UnifiedPreDispatchGate};
        use gateway_store::{
            BanRecord, CredentialLifecycleDelta, EvidenceCaptureInput, RefusalPolicySnapshot,
            RiskDataStore, RiskPrincipal, SidebandObservabilitySink, ViolationEvent,
        };

        #[derive(Default)]
        struct MemObsSink {
            attempt_errors: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl SidebandObservabilitySink for MemObsSink {
            fn record_lifecycle_delta(&self, delta: CredentialLifecycleDelta) {
                if delta.is_attempt_error {
                    self.attempt_errors.lock().unwrap().push(delta.slot_id);
                }
            }
            fn record_evidence_capture(&self, _input: EvidenceCaptureInput) {}
            async fn flush(&self) -> Result<usize, StoreError> {
                Ok(0)
            }
        }

        struct MemRiskStore {
            snap: Arc<RefusalPolicySnapshot>,
            bans: Mutex<Vec<BanRecord>>,
        }
        #[async_trait]
        impl RiskDataStore for MemRiskStore {
            fn refusal_policy_snapshot(&self) -> Arc<RefusalPolicySnapshot> {
                Arc::clone(&self.snap)
            }
            async fn find_device_or_session_ban(
                &self,
                _principal: &RiskPrincipal,
            ) -> Result<Option<BanRecord>, StoreError> {
                Ok(None)
            }
            async fn record_violation(
                &self,
                _event: ViolationEvent,
            ) -> Result<Option<BanRecord>, StoreError> {
                Ok(None)
            }
            async fn record_session_ban(
                &self,
                _principal: &RiskPrincipal,
                session_id: &str,
                _request_id: &str,
                reason: &str,
                ttl_ms: u64,
                now_ms: u64,
            ) -> Result<Option<BanRecord>, StoreError> {
                let rec = BanRecord {
                    scope: CompactString::const_new("session"),
                    key: CompactString::from(session_id),
                    reason: reason.to_owned(),
                    http_status: 400,
                    expires_at_ms: Some(now_ms + ttl_ms),
                };
                self.bans.lock().unwrap().push(rec.clone());
                Ok(Some(rec))
            }
        }

        #[derive(Clone, Copy, PartialEq)]

        enum Expect {
            FailoverOk,

            /// Opt-in Gemini 429 stop-loss after two distinct accounts (dev #3825).
            StopLoss,

            /// Upstream metadata `failoverable: false` stops without a switch or ban (#3755).
            StopNoSwitch,
        }

        struct Case {
            name: &'static str,
            status: StatusCode,
            content_type: &'static str,
            body: &'static [u8],
            stream_req: bool,
            expect: Expect,
        }
        let cases = [
            Case {
                name: "http_individual_quota",
                status: StatusCode::TOO_MANY_REQUESTS,
                content_type: "application/json",
                body: br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Individual quota reached. Resets in 157h."}}"#,
                stream_req: false,
                expect: Expect::FailoverOk,
            },
            Case {
                name: "http_cooldown_fast_fail_msg",
                status: StatusCode::TOO_MANY_REQUESTS,
                content_type: "application/json",
                body: br#"{"code":"gemini_quota_exhausted","upstream_status":429,"message":"account genv-a is in active quota_exhausted cooldown for model gemini-2.5-pro (consecutive=1, retry_after=120s)"}"#,
                stream_req: false,
                expect: Expect::FailoverOk,
            },
            Case {
                name: "http_cooldown_fast_fail_flag",
                status: StatusCode::TOO_MANY_REQUESTS,
                content_type: "application/json",
                body: br#"{"code":"gemini_quota_exhausted","cooldown_fast_fail":true,"upstream_status":429,"message":"cooling down"}"#,
                stream_req: false,
                expect: Expect::FailoverOk,
            },
            Case {
                name: "http_cooldown_fast_fail_code_only",
                status: StatusCode::TOO_MANY_REQUESTS,
                content_type: "application/json",
                body: br#"{"code":"cooldown_fast_fail","error":"cooling down","status":429}"#,
                stream_req: false,
                expect: Expect::FailoverOk,
            },
            Case {
                name: "http_pool_overloaded_code_only",
                status: StatusCode::TOO_MANY_REQUESTS,
                content_type: "application/json",
                body: br#"{"code":"gemini_pool_overloaded","message":"busy"}"#,
                stream_req: false,
                expect: Expect::FailoverOk,
            },
            Case {
                name: "http_nested_session_queue_timeout_code_only",
                status: StatusCode::TOO_MANY_REQUESTS,
                content_type: "application/json",
                body: br#"{"error":{"code":"session_queue_timeout","message":"queue full"}}"#,
                stream_req: false,
                expect: Expect::FailoverOk,
            },
            Case {
                name: "http_quoted_cooldown_flag_in_message_still_bans",
                status: StatusCode::TOO_MANY_REQUESTS,
                content_type: "application/json",
                body: br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Resource has been exhausted; quoted \"cooldown_fast_fail\":true"}}"#,
                stream_req: false,
                expect: Expect::StopLoss,
            },
            Case {
                name: "sse_raw_envelope_individual_quota",
                status: StatusCode::OK,
                content_type: "text/event-stream",
                body: b"event: error\ndata: {\"code\":\"gemini_quota_exhausted\",\"error\":\"Individual quota reached. Resets in 10h.\",\"status\":429,\"upstream_status\":429,\"message\":\"Individual quota reached. Resets in 10h.\"}\n\n",
                stream_req: true,
                expect: Expect::FailoverOk,
            },
            Case {
                name: "sse_raw_envelope_cooldown_eof_no_blank_line",
                status: StatusCode::OK,
                content_type: "text/event-stream",
                body: b"event: error\ndata: {\"code\":\"gemini_quota_exhausted\",\"cooldown_fast_fail\":true,\"status\":429,\"upstream_status\":429,\"error\":\"cooling down\"}\n",
                stream_req: true,
                expect: Expect::FailoverOk,
            },
            Case {
                name: "sse_raw_envelope_real_google_429_bans",
                status: StatusCode::OK,
                content_type: "text/event-stream",
                body: b"event: error\ndata: {\"code\":\"gemini_quota_exhausted\",\"error\":\"Resource has been exhausted (e.g. check quota).\",\"status\":429,\"upstream_status\":429,\"message\":\"Resource has been exhausted (e.g. check quota).\"}\n\n",
                stream_req: true,
                expect: Expect::StopLoss,
            },
            Case {
                name: "sse_quoted_cooldown_flag_in_message_still_bans",
                status: StatusCode::OK,
                content_type: "text/event-stream",
                body: b"event: error\ndata: {\"error\":{\"code\":429,\"status\":\"RESOURCE_EXHAUSTED\",\"message\":\"Resource has been exhausted; quoted \\\"cooldown_fast_fail\\\":true\"}}\n\n",
                stream_req: true,
                expect: Expect::StopLoss,
            },
            Case {
                name: "sse_json_literal_cooldown_message_still_bans",
                status: StatusCode::OK,
                content_type: "text/event-stream",
                body: b"event: error\ndata: {\"error\":{\"code\":429,\"status\":\"RESOURCE_EXHAUSTED\",\"message\":\"{\\\"cooldown_fast_fail\\\":true}\"}}\n\n",
                stream_req: true,
                expect: Expect::StopLoss,
            },
            Case {
                name: "sse_object_error_type_plus_exempt_code_fails_over",
                status: StatusCode::OK,
                content_type: "text/event-stream",
                body: b"event: error\ndata: {\"error\":{\"type\":\"rate_limit_error\",\"code\":\"cooldown_fast_fail\",\"status\":429,\"message\":\"cooling down\"}}\n\n",
                stream_req: true,
                expect: Expect::FailoverOk,
            },
            Case {
                name: "sse_nonstream_object_error_status_plus_upstream_exempt_code_fails_over",
                status: StatusCode::OK,
                content_type: "text/event-stream",
                body: b"event: error\ndata: {\"error\":{\"code\":429,\"status\":\"RESOURCE_EXHAUSTED\",\"upstream_code\":\"pool_exhausted\",\"message\":\"busy\"}}\n\n",
                stream_req: false,
                expect: Expect::FailoverOk,
            },
            Case {
                name: "http_json_array_cooldown_code_only",
                status: StatusCode::TOO_MANY_REQUESTS,
                content_type: "application/json",
                body: br#"[{"code":"cooldown_fast_fail","error":"cooling down"}]"#,
                stream_req: false,
                expect: Expect::FailoverOk,
            },
            Case {
                name: "sse_nonstream_real_google_429_bans",
                status: StatusCode::OK,
                content_type: "text/event-stream",
                body: b"event: error\ndata: {\"error\":{\"code\":429,\"status\":\"RESOURCE_EXHAUSTED\",\"message\":\"Resource has been exhausted (e.g. check quota).\"}}\n\n",
                stream_req: false,
                expect: Expect::StopLoss,
            },
            Case {
                name: "http_metadata_failoverable_false_stops_without_ban",
                status: StatusCode::TOO_MANY_REQUESTS,
                content_type: "application/json",
                body: br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Stopped by kernel metadata","details":[{"metadata":{"failoverable":"false"}}]}}"#,
                stream_req: false,
                expect: Expect::StopNoSwitch,
            },
        ];

        for Case {
            name,
            status: a_status,
            content_type: a_ct,
            body: a_body,
            stream_req: is_stream,
            expect,
        } in cases
        {
            let a_hits = Arc::new(AtomicUsize::new(0));
            let a_hits_srv = Arc::clone(&a_hits);
            let a_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let a_addr = a_listener.local_addr().unwrap();
            let a_srv = tokio::spawn(async move {
                while let Ok((stream, _)) = a_listener.accept().await {
                    let hits = Arc::clone(&a_hits_srv);
                    tokio::spawn(async move {
                        let _ = hyper_http1::Builder::new()
                            .serve_connection(
                                TokioIo::new(stream),
                                service_fn(move |req: Request<Incoming>| {
                                    let hits = Arc::clone(&hits);
                                    async move {
                                        let _ = req.into_body().collect().await;
                                        hits.fetch_add(1, Ordering::SeqCst);
                                        Ok::<_, Infallible>(
                                            Response::builder()
                                                .status(a_status)
                                                .header("content-type", a_ct)
                                                .body(StreamBody::new(futures_util::stream::once(
                                                    async move {
                                                        Ok::<_, Infallible>(Frame::data(
                                                            Bytes::from_static(a_body),
                                                        ))
                                                    },
                                                )))
                                                .unwrap(),
                                        )
                                    }
                                }),
                            )
                            .await;
                    });
                }
            });

            let b_hits = Arc::new(AtomicUsize::new(0));
            let b_hits_srv = Arc::clone(&b_hits);
            let b_status = if expect == Expect::FailoverOk {
                StatusCode::OK
            } else {
                a_status
            };
            let b_ct = if expect == Expect::FailoverOk {
                "text/event-stream"
            } else {
                a_ct
            };
            let b_body = if expect == Expect::FailoverOk {
                Bytes::from_static(
                    b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"OK_FROM_B\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":2}}\n\n",
                )
            } else {
                Bytes::from_static(a_body)
            };
            let b_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let b_addr = b_listener.local_addr().unwrap();
            let b_srv = tokio::spawn(async move {
                while let Ok((stream, _)) = b_listener.accept().await {
                    let hits = Arc::clone(&b_hits_srv);
                    let b_body = b_body.clone();
                    tokio::spawn(async move {
                        let _ = hyper_http1::Builder::new()
                            .serve_connection(
                                TokioIo::new(stream),
                                service_fn(move |req: Request<Incoming>| {
                                    let hits = Arc::clone(&hits);
                                    let b_body = b_body.clone();
                                    async move {
                                        let _ = req.into_body().collect().await;
                                        hits.fetch_add(1, Ordering::SeqCst);
                                        Ok::<_, Infallible>(
                                            Response::builder()
                                                .status(b_status)
                                                .header("content-type", b_ct)
                                                .body(StreamBody::new(futures_util::stream::once(
                                                    async move {
                                                        Ok::<_, Infallible>(Frame::data(b_body))
                                                    },
                                                )))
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
            let make_node = |id: &'static str, weight: u16| BackendNodeConfig {
                node_key: CompactString::from(format!("gemini_env:{id}")),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new(id),
                provider: Provider::Google,
                protocol: None,
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: weight,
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
            let snap = ConfigSnapshot {
                config_version: 1,
                nodes: vec![make_node("genv-a", 10), make_node("genv-b", 5)],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    members: vec![
                        PoolMemberConfig {
                            node_key: CompactString::const_new("gemini_env:genv-a"),
                            node_type: NodeType::GeminiEnv,
                            node_id: CompactString::const_new("genv-a"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: Some(10),
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 1,
                        },
                        PoolMemberConfig {
                            node_key: CompactString::const_new("gemini_env:genv-b"),
                            node_type: NodeType::GeminiEnv,
                            node_id: CompactString::const_new("genv-b"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: Some(5),
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 2,
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            };
            engine.bootstrap(BootstrapRequest {
                controller_epoch: CompactString::const_new("ep-nb"),
                role: Role::Leader,
                config_version: Some(1),
                config_snapshot: snap,
                active_sticky_bindings: vec![],
                active_penalties: vec![],
                initial_telemetry: vec![],
                sticky_reset_watermarks: vec![],
                ..Default::default()
            });
            let mut fleet = MockFleetStore::default();
            for (id, addr) in [("genv-a", a_addr), ("genv-b", b_addr)] {
                fleet.vms.insert(
                    id.to_owned(),
                    Arc::new(VmRuntimeRecord {
                        vm_id: CompactString::from(id),
                        node_key: CompactString::from(format!("gemini_env:{id}")),
                        dataplane: CompactString::const_new("http_mock"),
                        account_id: Some(CompactString::from(id)),
                        proxy_url: Some(format!("http://{addr}")),
                        schedulable: true,
                        ..VmRuntimeRecord::default()
                    }),
                );
            }
            let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
            let mut opt_in_snap = RefusalPolicySnapshot::default();
            opt_in_snap.settings.insert(
                "refusal_gemini_429_block_enabled".to_owned(),
                serde_json::json!(true),
            );
            let risk_store = Arc::new(MemRiskStore {
                snap: Arc::new(opt_in_snap),
                bans: Mutex::new(Vec::new()),
            });
            let pre_gate: Arc<dyn PreDispatchGate> = Arc::new(UnifiedPreDispatchGate::new(
                Arc::clone(&risk_store) as Arc<dyn RiskDataStore>,
            ));
            let obs_sink = Arc::new(MemObsSink::default());
            let log_sink = Arc::new(MockLogSink::default());
            let runner = FailoverRunner::new(
                Arc::clone(&engine),
                Arc::new(MockAuthStore::default()),
                Arc::clone(&fleet_arc),
                Arc::clone(&log_sink) as Arc<dyn LogSink>,
                pre_gate,
                Arc::new(CragUdsClient::new(
                    PathBuf::from("/virtual"),
                    Arc::clone(&fleet_arc),
                    Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
                )),
                Arc::new(ApiDirectClient::default()),
            )
            .with_observability(Arc::clone(&obs_sink) as Arc<dyn SidebandObservabilitySink>);
            let path = if is_stream {
                "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
            } else {
                "/v1beta/models/gemini-2.5-pro:generateContent"
            };
            let out = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::from(format!("req_{name}")),
                    endpoint_kind: InboundEndpointKind::Gemini {
                        path_and_query: path.to_owned(),
                    },
                    method: "POST".to_owned(),
                    path: path.to_owned(),
                    headers: HeaderMap::new(),
                    raw_body: Bytes::from_static(
                        br#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#,
                    ),
                    api_key: ApiKeyAuthRecord {
                        id: CompactString::const_new("key_nb"),
                        rate_multiplier: 1.0,
                        tier_policy: Some(serde_json::json!({ "group_id": 9 })),
                        ..ApiKeyAuthRecord::default()
                    },
                    client_ip: Some(CompactString::const_new("127.0.0.1")),
                    device_id: None,
                    enabled_platforms: EnabledTargetPlatforms::all(),
                })
                .await
                .unwrap();

            if expect == Expect::FailoverOk {
                assert_eq!(a_hits.load(Ordering::SeqCst), 1, "{name}: genv-a hit");
                assert_eq!(
                    b_hits.load(Ordering::SeqCst),
                    1,
                    "{name}: must fail over to genv-b"
                );
                assert_eq!(
                    risk_store.bans.lock().unwrap().len(),
                    0,
                    "{name}: must never write session ban"
                );
                assert_eq!(
                    obs_sink.attempt_errors.lock().unwrap().len(),
                    0,
                    "{name}: exempt 429 must not increment lifecycle attempt_errors"
                );
                match out {
                    UnifiedExecutionOutcome::Immediate(resp) => {
                        assert_eq!(resp.status, StatusCode::OK, "{name}");
                        assert!(
                            String::from_utf8_lossy(&resp.body).contains("OK_FROM_B"),
                            "{name}"
                        );
                    }
                    UnifiedExecutionOutcome::Stream(mut s) => {
                        assert_eq!(s.status, StatusCode::OK, "{name}");
                        let mut collected = Vec::new();
                        while let Some(chunk) = s.body_rx.recv().await {
                            collected.extend_from_slice(&chunk);
                        }
                        assert!(
                            String::from_utf8_lossy(&collected).contains("OK_FROM_B"),
                            "{name}"
                        );
                    }
                    UnifiedExecutionOutcome::FallbackToNode => {
                        panic!("{name}: unexpected FallbackToNode");
                    }
                }
            } else if expect == Expect::StopNoSwitch {
                assert_eq!(a_hits.load(Ordering::SeqCst), 1, "{name}: genv-a hit");
                assert_eq!(
                    b_hits.load(Ordering::SeqCst),
                    0,
                    "{name}: non-failoverable 429 must not fail over"
                );
                assert_eq!(
                    risk_store.bans.lock().unwrap().len(),
                    0,
                    "{name}: must never write 10m ban on a non-failoverable 429"
                );
                let UnifiedExecutionOutcome::Immediate(resp) = out else {
                    panic!("{name}: expected Immediate 429 pool_rate_limited");
                };
                assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS, "{name}");
                assert!(
                    String::from_utf8_lossy(&resp.body)
                        .contains(crate::unified::CLIENT_POOL_RATE_LIMITED_MESSAGE),
                    "{name}"
                );
                assert_eq!(
                    log_sink.attempts.lock().unwrap().len(),
                    1,
                    "{name}: non-failoverable 429 must enqueue one RequestAttemptRow"
                );
            } else {
                assert_eq!(a_hits.load(Ordering::SeqCst), 1, "{name}: genv-a hit");
                assert_eq!(
                    b_hits.load(Ordering::SeqCst),
                    1,
                    "{name}: first Google 429 switches to genv-b; second consecutive account 429 triggers stop-loss"
                );
                assert_eq!(
                    risk_store.bans.lock().unwrap().len(),
                    1,
                    "{name}: repeated Google 429 across 2 distinct accounts must write 10m ban"
                );
                if a_status == StatusCode::TOO_MANY_REQUESTS {
                    assert!(
                        !obs_sink.attempt_errors.lock().unwrap().is_empty(),
                        "{name}: real HTTP 429 must record lifecycle attempt_error"
                    );
                }
                let UnifiedExecutionOutcome::Immediate(resp) = out else {
                    panic!("{name}: expected Immediate 400 refusal_guard");
                };
                assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{name}");
                assert!(
                    String::from_utf8_lossy(&resp.body).contains(GEMINI_429_BLOCK_MESSAGE),
                    "{name}"
                );
                let usage_rows = log_sink.usage.lock().unwrap();
                assert_eq!(
                    usage_rows.len(),
                    1,
                    "{name}: Gemini 429 stop-loss must enqueue UsageLogRow"
                );
                assert_eq!(usage_rows[0].status, Some(400), "{name}");
                assert_eq!(
                    usage_rows[0].group_id,
                    Some(9),
                    "{name}: stop-loss row must carry the key group_id"
                );
                assert_eq!(usage_rows[0].upstream_status, Some(429), "{name}");
                assert_eq!(
                    usage_rows[0].error_code.as_deref(),
                    Some("refusal_guard"),
                    "{name}"
                );
                assert_eq!(
                    usage_rows[0].final_state.as_deref(),
                    Some("refusal_session"),
                    "{name}"
                );
                assert_eq!(
                    log_sink.attempts.lock().unwrap().len(),
                    2,
                    "{name}: Gemini 429 switch + stop-loss must enqueue both RequestAttemptRows"
                );
            }
            a_srv.abort();
            b_srv.abort();
        }
    }

    #[tokio::test]
    async fn unified_non_retryable_error_bridges_live_recent_via_log_sink_without_observability() {
        use http::{HeaderMap, StatusCode};
        use serde_json::json;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| async move {
                                let _ = req.into_body().collect().await;
                                let body = Bytes::from_static(
                                    br#"{"error":{"type":"invalid_request_error","message":"bad prompt parameter"}}"#,
                                );
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::BAD_REQUEST)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move { Ok::<_, Infallible>(Frame::data(body)) },
                                        )))
                                        .unwrap(),
                                )
                            }),
                        )
                        .await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let snap = ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("gemini_env:genv-err400"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("genv-err400"),
                provider: Provider::Google,
                protocol: None,
                owner_id: Some(CompactString::const_new("user_err400")),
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
                    node_key: CompactString::const_new("gemini_env:genv-err400"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-err400"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: Some(10),
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-err400"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: snap,
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            ..Default::default()
        });

        let mut fleet = MockFleetStore::default();
        fleet.vms.insert(
            "genv-err400".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("genv-err400"),
                node_key: CompactString::const_new("gemini_env:genv-err400"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("genv-err400")),
                proxy_url: Some(format!("http://{addr}")),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let log_sink = Arc::new(MockLogSink::default());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::clone(&log_sink) as Arc<dyn LogSink>,
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );
        assert!(runner.observability().is_none());

        let api_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_err400"),
            owner_id: Some(CompactString::const_new("user_err400")),
            tier_policy: Some(json!({ "group_type": "gemini" })),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        };
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_unified_400_live"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&json!({
                        "model": "gemini-2.5-pro",
                        "max_tokens": 32,
                        "stream": false,
                        "messages": [{ "role": "user", "content": "hi" }]
                    }))
                    .unwrap(),
                ),
                api_key,
                client_ip: Some(CompactString::const_new("203.0.113.42")),
                device_id: Some(CompactString::const_new("dev-u400")),
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected Immediate 400 error response");
        };
        assert_eq!(resp.status, StatusCode::BAD_REQUEST);
        assert!(
            log_sink.recent.lock().unwrap().is_empty(),
            "terminal error must go through enqueue_usage (which bridges live:recent once) without a duplicate record_live_recent"
        );
        let usage = log_sink.usage.lock().unwrap();
        assert_eq!(
            usage.len(),
            1,
            "non-retryable unified terminal error must enqueue one UsageLogRow even without observability"
        );
        let row = &usage[0];
        let ts_ms = engine.now_ms();
        assert!(ts_ms > 0);
        assert_eq!(row.request_id, "req_unified_400_live");
        assert_eq!(row.user_id.as_deref(), Some("user_err400"));
        assert_eq!(row.status, Some(400));
        assert_eq!(row.upstream_status, Some(400));
        assert_eq!(row.ip_address.as_deref(), Some("203.0.113.42"));
        assert_eq!(row.inbound_device_id.as_deref(), Some("dev-u400"));

        let projected = gateway_store::format_live_recent_from_usage_log(row, ts_ms);
        let parsed: serde_json::Value = serde_json::from_str(&projected.payload_json).unwrap();
        assert_eq!(parsed["owner_user_id"], "user_err400");
        assert_eq!(parsed["ip_address"], "203.0.113.42");
        assert_eq!(parsed["ip"], "203.0.113.42");
        assert_eq!(parsed["client_ip"], "203.0.113.42");
        assert_eq!(parsed["inbound_device_id"], "dev-u400");
        assert_eq!(parsed["in_flight"], false);

        srv.abort();
    }

    #[tokio::test]
    async fn unified_enforces_pool_header_acl_group_type_resource_pins_and_api_category_isolation()
    {
        use http::{HeaderMap, HeaderValue, StatusCode};
        use serde_json::{Value, json};

        let hits = Arc::new(Mutex::new(Vec::<String>::new()));
        let spawn_mock_anthropic = |tag: &'static str, hits: Arc<Mutex<Vec<String>>>| async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let hits = Arc::clone(&hits);
                    tokio::spawn(async move {
                        let _ = hyper_http1::Builder::new()
                            .serve_connection(
                                TokioIo::new(stream),
                                service_fn(move |req: Request<Incoming>| {
                                    let hits = Arc::clone(&hits);
                                    async move {
                                        let _ = req.into_body().collect().await;
                                        hits.lock().unwrap().push(tag.to_owned());
                                        let body = Bytes::from(
                                            serde_json::to_vec(&json!({
                                                "id": format!("msg_{tag}"),
                                                "type": "message",
                                                "role": "assistant",
                                                "model": "claude-sonnet-4-6",
                                                "content": [{ "type": "text", "text": tag }],
                                                "stop_reason": "end_turn",
                                                "usage": { "input_tokens": 10, "output_tokens": 5 }
                                            }))
                                            .unwrap(),
                                        );
                                        Ok::<_, Infallible>(
                                            Response::builder()
                                                .status(StatusCode::OK)
                                                .header("content-type", "application/json")
                                                .body(StreamBody::new(futures_util::stream::once(
                                                    async move {
                                                        Ok::<_, Infallible>(Frame::data(body))
                                                    },
                                                )))
                                                .unwrap(),
                                        )
                                    }
                                }),
                            )
                            .await;
                    });
                }
            });
            (addr, srv)
        };

        let (ep1_addr, ep1_srv) = spawn_mock_anthropic("ep_api_1", Arc::clone(&hits)).await;
        let (vip_addr, vip_srv) = spawn_mock_anthropic("ep_vip", Arc::clone(&hits)).await;

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let mk_node = |key: &str, nt: NodeType, id: &str, prov: Provider| BackendNodeConfig {
            node_key: CompactString::from(key),
            node_type: nt,
            node_id: CompactString::from(id),
            provider: prov,
            protocol: Some(CompactString::const_new("anthropic")),
            owner_id: Some(CompactString::const_new("__platform__")),
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 9,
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
        let mk_member = |key: &str, nt: NodeType, id: &str| PoolMemberConfig {
            node_key: CompactString::from(key),
            node_type: nt,
            node_id: CompactString::from(id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 1,
        };
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-acl"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![
                    mk_node(
                        "claude_vm:vm1",
                        NodeType::ClaudeVm,
                        "vm1",
                        Provider::Anthropic,
                    ),
                    mk_node(
                        "api_endpoint:ep_api",
                        NodeType::ApiEndpoint,
                        "ep_api",
                        Provider::Anthropic,
                    ),
                    mk_node(
                        "api_endpoint:ep_vip",
                        NodeType::ApiEndpoint,
                        "ep_vip",
                        Provider::Anthropic,
                    ),
                    mk_node(
                        "gemini_env:gem1",
                        NodeType::GeminiEnv,
                        "gem1",
                        Provider::Google,
                    ),
                ],
                pools: vec![
                    PoolConfig {
                        id: CompactString::const_new("__virtual_claude__"),
                        members: vec![mk_member("claude_vm:vm1", NodeType::ClaudeVm, "vm1")],
                        ..Default::default()
                    },
                    PoolConfig {
                        id: CompactString::const_new("__virtual_api__"),
                        members: vec![mk_member(
                            "api_endpoint:ep_api",
                            NodeType::ApiEndpoint,
                            "ep_api",
                        )],
                        ..Default::default()
                    },
                    PoolConfig {
                        id: CompactString::const_new("__virtual_gemini__"),
                        members: vec![mk_member("gemini_env:gem1", NodeType::GeminiEnv, "gem1")],
                        ..Default::default()
                    },
                    PoolConfig {
                        id: CompactString::const_new("pool_vip"),
                        members: vec![mk_member(
                            "api_endpoint:ep_vip",
                            NodeType::ApiEndpoint,
                            "ep_vip",
                        )],
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            ..Default::default()
        });

        let mut fleet = MockFleetStore::default();
        fleet.endpoints.insert(
            "ep_api".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep_api"),
                node_key: CompactString::const_new("api_endpoint:ep_api"),
                base_url: format!("http://{ep1_addr}"),
                api_key: "sk-api".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
        fleet.endpoints.insert(
            "ep_vip".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep_vip"),
                node_key: CompactString::const_new("api_endpoint:ep_vip"),
                base_url: format!("http://{vip_addr}"),
                api_key: "sk-vip".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let log_sink = Arc::new(MockLogSink::default());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::clone(&log_sink) as Arc<dyn LogSink>,
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/nonexistent-crag-uds"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );

        let msg_body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 32,
                "stream": false,
                "messages": [{ "role": "user", "content": "hello" }]
            }))
            .unwrap(),
        );

        // 1) `category = "api"` key routes directly to `__virtual_api__` (`ep_api_1`), AND
        //    ignores a spoofed `x-vm2api-pool: pool_vip` header!
        let mut spoof_headers = HeaderMap::new();
        spoof_headers.insert("x-vm2api-pool", HeaderValue::from_static("pool_vip"));
        let api_only_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_api_only"),
            role: CompactString::const_new("admin"),
            tier_policy: Some(json!({
                "category": "api",
                "group_type": "all",
                "permission_tier": "platform",
                "pool_binding_mode": "legacy_scope",
            })),
            rate_multiplier: 1.0,
            ..Default::default()
        };
        let out_api = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_acl_api_1"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: spoof_headers.clone(),
                raw_body: msg_body.clone(),
                api_key: api_only_key,
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_api) = out_api else {
            panic!("expected Immediate 200 from __virtual_api__");
        };
        assert_eq!(resp_api.status, StatusCode::OK);
        assert_eq!(hits.lock().unwrap().as_slice(), &["ep_api_1"]);

        // 2) Master session CAN select `x-vm2api-pool: pool_vip`
        let master_key = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            rate_multiplier: 1.0,
            ..Default::default()
        };
        let out_master = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_acl_master_vip"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: spoof_headers,
                raw_body: msg_body.clone(),
                api_key: master_key,
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_master) = out_master else {
            panic!("expected Immediate 200 from pool_vip");
        };
        assert_eq!(resp_master.status, StatusCode::OK);
        assert_eq!(hits.lock().unwrap().as_slice(), &["ep_api_1", "ep_vip"]);

        // 3) `group_type = "openai"` rejects Claude (`key_group_mismatch`) & native Gemini (`gemini_key_required`)
        let openai_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_oai_only"),
            role: CompactString::const_new("user"),
            tier_policy: Some(json!({
                "category": "oauth",
                "group_type": "openai",
                "permission_tier": "platform",
            })),
            ..Default::default()
        };
        let out_mismatch = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_acl_grp_1"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: msg_body,
                api_key: openai_key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_mm) = out_mismatch else {
            panic!("expected 403 key_group_mismatch");
        };
        assert_eq!(resp_mm.status, StatusCode::FORBIDDEN);
        let mm_json: Value = serde_json::from_slice(&resp_mm.body).unwrap();
        assert_eq!(mm_json["error"]["code"], "key_group_mismatch");

        let gem_body = Bytes::from(
            serde_json::to_vec(&json!({
                "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }]
            }))
            .unwrap(),
        );
        let out_gem_req = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_acl_grp_gem"),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
                },
                method: "POST".to_owned(),
                path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
                headers: HeaderMap::new(),
                raw_body: gem_body.clone(),
                api_key: openai_key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_gem_req) = out_gem_req else {
            panic!("expected 403 PERMISSION_DENIED on Gemini wire protocol");
        };
        assert_eq!(resp_gem_req.status, StatusCode::FORBIDDEN);
        let gem_req_json: Value = serde_json::from_slice(&resp_gem_req.body).unwrap();
        assert_eq!(gem_req_json["error"]["code"], 403);
        assert_eq!(gem_req_json["error"]["status"], "PERMISSION_DENIED");
        assert_eq!(
            gem_req_json["error"]["message"],
            "This endpoint requires a Gemini or all-access API key."
        );

        let compact_body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "gemini-2.5-pro",
                "input": "hello"
            }))
            .unwrap(),
        );
        let out_compact_req = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_acl_grp_compact"),
                endpoint_kind: InboundEndpointKind::OpenAiResponsesCompact,
                method: "POST".to_owned(),
                path: "/v1/responses/compact".to_owned(),
                headers: HeaderMap::new(),
                raw_body: compact_body,
                api_key: openai_key,
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_compact_req) = out_compact_req else {
            panic!("expected 403 gemini_key_required on /v1/responses/compact");
        };
        assert_eq!(resp_compact_req.status, StatusCode::FORBIDDEN);
        let compact_req_json: Value = serde_json::from_slice(&resp_compact_req.body).unwrap();
        assert_eq!(compact_req_json["error"]["code"], "gemini_key_required");

        // 4) `permission_tier = "resource"` pinned ONLY to `vm1` (`allowed_gemini_envs = []`, `group_type = "all"`)
        //    MUST NOT escalate onto platform `gemini_env:gem1` (`allowed_node_keys = ["__no_eligible_node__"]` -> 503)!
        let vm_only_resource = ApiKeyAuthRecord {
            id: CompactString::const_new("key_res_vm_only"),
            role: CompactString::const_new("user"),
            allowed_vms: vec![CompactString::const_new("vm1")],
            tier_policy: Some(json!({
                "category": "oauth",
                "group_type": "all",
                "permission_tier": "resource",
                "allowed_gemini_envs": [],
            })),
            ..Default::default()
        };
        let out_res_gem = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_acl_res_gem"),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
                },
                method: "POST".to_owned(),
                path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
                headers: HeaderMap::new(),
                raw_body: gem_body,
                api_key: vm_only_resource,
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await;
        let Err(GatewayError::Schedule(scheduler_proto::ScheduleError::PoolExhausted {
            explain,
            ..
        })) = out_res_gem
        else {
            panic!(
                "expected ScheduleError::PoolExhausted on unpinned Gemini resource tier, got: {out_res_gem:?}"
            );
        };
        assert_eq!(explain.origin_pool_id.as_str(), "__virtual_gemini__");
        assert!(
            explain
                .excluded
                .iter()
                .any(|e| e.node.as_str() == "gemini_env:gem1"),
            "gemini_env:gem1 must be excluded by api_key_scope, got: {:?}",
            explain.excluded
        );
        assert_eq!(
            engine.health().active_leases,
            0,
            "must never acquire a lease on gemini_env:gem1"
        );

        ep1_srv.abort();
        vip_srv.abort();
    }

    #[test]
    fn failover_config_resolves_live_web_routing_overrides_and_clamps() {
        let base = FailoverConfig::default();
        let empty = base.resolve_with_routing(&serde_json::json!({}));
        assert_eq!(
            empty.max_accounts_per_request,
            base.max_accounts_per_request
        );
        assert_eq!(
            empty.max_same_account_retries,
            base.max_same_account_retries
        );
        assert_eq!(empty.stream_idle_timeout_ms, base.stream_idle_timeout_ms);

        let routing = serde_json::json!({
            "failover": {
                "max_accounts_per_request": 2,
                "max_account_switches": 1,
                "max_total_attempts": 7,
                "max_same_account_retries": 3,
                "same_account_retry_delay_ms": 250,
                "same_account_retry_max_hop_ms": 4000,
                "total_retry_deadline_ms": 45000,
                "stream_idle_timeout_ms": 240000,
                "delivery_mode": "verified"
            },
            "gemini": {
                "pool": {
                    "first_byte_timeout_ms": 90000,
                    "idle_timeout_ms": 150000
                },
                "failover": {
                    "max_account_switches": 2
                }
            }
        });
        let eff = base.resolve_with_routing(&routing);
        assert_eq!(eff.max_accounts_per_request, 2);
        assert_eq!(eff.max_account_switches, 1);
        assert_eq!(eff.max_total_attempts, 7);
        assert_eq!(eff.max_same_account_retries, 3);
        assert_eq!(eff.same_account_retry_delay_ms, 250);
        assert_eq!(eff.same_account_retry_max_hop_ms, 4000);
        assert_eq!(eff.total_retry_deadline_ms, 45000);
        assert_eq!(eff.stream_idle_timeout_ms, 240_000);
        assert_eq!(eff.delivery_mode, SseMode::Verified);
        assert_eq!(eff.resolve_gemini_timeouts_ms(&routing), (90_000, 150_000));
        // Video turns double the resolved first-byte budget (180s baseline -> 360s), capped at
        // the 1h ceiling; non-video turns keep the configured budget byte-for-byte.
        assert_eq!(
            FailoverConfig::weight_gemini_first_byte_ms(180_000, false),
            180_000
        );
        assert_eq!(
            FailoverConfig::weight_gemini_first_byte_ms(180_000, true),
            360_000
        );
        assert_eq!(
            FailoverConfig::weight_gemini_first_byte_ms(STREAM_IDLE_TIMEOUT_MAX_MS, true),
            STREAM_IDLE_TIMEOUT_MAX_MS
        );
        assert_eq!(eff.resolve_gemini_max_switches(&routing), 2);
        // Without `gemini.pool.first_byte_timeout_ms`, Gemini waits the 180s pool default, not
        // the generic 600s `failover.first_byte_timeout_ms`.
        assert_eq!(
            base.resolve_gemini_timeouts_ms(&serde_json::json!({})).0,
            crate::GEMINI_DEFAULT_FIRST_BYTE_TIMEOUT_MS
        );
        assert_eq!(crate::GEMINI_DEFAULT_FIRST_BYTE_TIMEOUT_MS, 180_000);

        // Out-of-range clamps match Node `config.mjs` & `gemini/routing-config.mjs`.
        let clamped = base.resolve_with_routing(&serde_json::json!({
            "failover": {
                "max_accounts_per_request": 99,
                "stream_idle_timeout_ms": 5000
            }
        }));
        assert_eq!(
            clamped.max_accounts_per_request,
            MAX_ACCOUNTS_PER_REQUEST_CAP
        );
        assert_eq!(clamped.stream_idle_timeout_ms, STREAM_IDLE_TIMEOUT_MIN_MS);

        let clamped_hi = base.resolve_with_routing(&serde_json::json!({
            "failover": {
                "stream_idle_timeout_ms": 9_999_999
            }
        }));
        assert_eq!(
            clamped_hi.stream_idle_timeout_ms,
            STREAM_IDLE_TIMEOUT_MAX_MS
        );
    }

    #[tokio::test]
    async fn execute_unified_wires_exit_id_to_suppress_shared_proxy_poison_abort() {
        use scheduler_proto::{ApiKeyScope, ReleaseOutcome, ReleaseRequest};
        use serde_json::json;

        // 1. Unit assertions for `parse_vm_runtime_record` + credential-free `exit_id()`.
        let parsed = gateway_store::parse_vm_runtime_record(
            Path::new("/tmp/vm2api-exit-id-test"),
            &json!({
                "id": "vm-parsed",
                "status": "running",
                "proxy": {
                    "id": "px-managed",
                    "url": "socks5://alice:s3cr3t@10.1.2.3:1080/x?y=1"
                }
            }),
            &json!({}),
        )
        .expect("vm record parses");
        assert_eq!(parsed.proxy_id.as_deref(), Some("px-managed"));
        assert_eq!(parsed.exit_id().as_deref(), Some("px-managed"));

        let url_only = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-url"),
            node_key: CompactString::const_new("claude_vm:vm-url"),
            dataplane: CompactString::const_new("crag"),
            proxy_url: Some("HTTP://bob:p@ss@10.9.8.7:8080/sub?tok=1".to_owned()),
            ..VmRuntimeRecord::default()
        };
        assert_eq!(url_only.exit_id().as_deref(), Some("http://10.9.8.7:8080"));
        assert!(
            !url_only.exit_id().unwrap().contains("p@ss"),
            "exit_id must never leak proxy credentials"
        );

        let ep = ApiEndpointRecord {
            id: CompactString::const_new("ep-proxy"),
            node_key: CompactString::const_new("api_endpoint:ep-proxy"),
            proxy_url: Some("socks5://u:pw@[2001:DB8::1]:1080".to_owned()),
            ..ApiEndpointRecord::default()
        };
        assert_eq!(ep.exit_id().as_deref(), Some("socks5://[2001:db8::1]:1080"));

        // 2. End-to-end 3-node failover through real `FailoverRunner::execute_unified` + `SchedulerEngine`.
        for (case_name, proxy_ids, expect_third_hit) in [
            ("shared_exit", ["px-shared", "px-shared", "px-other"], true),
            ("distinct_exit", ["px-a", "px-b", "px-c"], false),
        ] {
            let h_a = Arc::new(AtomicUsize::new(0));
            let h_b = Arc::new(AtomicUsize::new(0));
            let h_c = Arc::new(AtomicUsize::new(0));
            let (url_a, ta) = spawn_mock_http_endpoint(
                StatusCode::INTERNAL_SERVER_ERROR,
                vec![("content-type", "application/json")],
                vec![
                    br#"{"error":{"code":500,"message":"edge backend error","status":"INTERNAL"}}"#,
                ],
                Arc::clone(&h_a),
            )
            .await;
            let (url_b, tb) = spawn_mock_http_endpoint(
                StatusCode::INTERNAL_SERVER_ERROR,
                vec![("content-type", "application/json")],
                vec![
                    br#"{"error":{"code":500,"message":"edge backend error","status":"INTERNAL"}}"#,
                ],
                Arc::clone(&h_b),
            )
            .await;
            let (url_c, tc) = spawn_mock_http_endpoint(
                StatusCode::OK,
                vec![("content-type", "application/json")],
                vec![br#"{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}}"#],
                Arc::clone(&h_c),
            )
            .await;

            let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
            let mk_node = |id: &'static str, weight: u16| BackendNodeConfig {
                node_key: CompactString::from(format!("gemini_env:{id}")),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new(id),
                provider: Provider::Google,
                protocol: None,
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: weight,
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
            let mk_member = |id: &'static str, weight: u16, order: i32| PoolMemberConfig {
                node_key: CompactString::from(format!("gemini_env:{id}")),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new(id),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: Some(weight),
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: order,
            };
            let snap = ConfigSnapshot {
                config_version: 1,
                nodes: vec![
                    mk_node("genv-a", 10),
                    mk_node("genv-b", 8),
                    mk_node("genv-c", 5),
                ],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    members: vec![
                        mk_member("genv-a", 10, 1),
                        mk_member("genv-b", 8, 2),
                        mk_member("genv-c", 5, 3),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            };
            engine.bootstrap(BootstrapRequest {
                controller_epoch: CompactString::const_new("ep-exit"),
                role: Role::Leader,
                config_version: Some(1),
                config_snapshot: snap,
                active_sticky_bindings: vec![],
                active_penalties: vec![],
                initial_telemetry: vec![],
                sticky_reset_watermarks: vec![],
                daily_session_creations: vec![],
                ..Default::default()
            });

            // Warm up Provider::Google so `poison_tracker` treats the provider as healthy.
            let warm = engine
                .acquire(AcquireRequest {
                    request_id: CompactString::const_new("req_warm"),
                    attempt_no: 1,
                    controller_epoch: CompactString::const_new("ep-exit"),
                    min_config_version: 1,
                    origin_pool_id: CompactString::const_new("__virtual_gemini__"),
                    jev_downgrade_pool_id: None,
                    api_key_scope: ApiKeyScope {
                        api_key_id: CompactString::const_new("key_warm"),
                        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
                        ..ApiKeyScope::default()
                    },
                    model: CompactString::const_new("gemini-2.5-pro"),
                    model_family: ModelFamily::Gemini,
                    protocol: CompactString::const_new("google.gemini"),
                    machine_id: None,
                    session_id: CompactString::const_new("sess_warm"),
                    legacy_session_id: None,
                    session_id_source: None,
                    parent_session_id: None,
                    is_ephemeral_probe: false,
                    no_queue: true,
                    is_admin_diagnostic: true,
                    pin_node_key: Some(CompactString::const_new("gemini_env:genv-c")),
                    exclude_nodes: vec![],
                    keep_pin_on_model_gate: false,
                    model_gated_node_keys: vec![],
                    skip_session_gate: true,
                    session_affinity_first: false,
                    continuing_node_keys: vec![],
                    quota_group: None,
                    is_large_cold: false,
                    estimated_uncached_tokens: None,
                    is_fable_model: false,
                    model_group: None,
                    bypass_model_group_quota: false,
                    ..Default::default()
                })
                .await
                .unwrap();
            engine.release(ReleaseRequest {
                lease_id: warm.lease_id,
                outcome: ReleaseOutcome::Ok,
                http_status: Some(200),
                error_class: None,
                error_signature: None,
                error_message: None,
                retry_after_sec: None,
                ttft_ms: Some(10),
                tokens_used: Some(2),
                quota_headers: None,
                cooldown_scope: None,
                exit_id: None,
                ..Default::default()
            });

            let mut fleet = MockFleetStore {
                routing_raw: json!({
                    "failover": {
                        "max_accounts_per_request": 3,
                        "max_account_switches": 3,
                        "max_total_attempts": 4,
                        "max_same_account_retries": 0
                    },
                    "gemini": {
                        "failover": { "max_account_switches": 3 }
                    }
                }),
                ..Default::default()
            };
            for ((id, url), px) in [("genv-a", url_a), ("genv-b", url_b), ("genv-c", url_c)]
                .into_iter()
                .zip(proxy_ids)
            {
                fleet.vms.insert(
                    id.to_owned(),
                    Arc::new(VmRuntimeRecord {
                        vm_id: CompactString::from(id),
                        node_key: CompactString::from(format!("gemini_env:{id}")),
                        dataplane: CompactString::const_new("http_mock"),
                        account_id: Some(CompactString::from(id)),
                        proxy_id: Some(CompactString::from(px)),
                        proxy_url: Some(url),
                        schedulable: true,
                        ..VmRuntimeRecord::default()
                    }),
                );
            }
            let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
            let runner = FailoverRunner::with_config(
                Arc::clone(&engine),
                Arc::new(MockAuthStore::default()),
                Arc::clone(&fleet_arc),
                Arc::new(MockLogSink::default()) as Arc<dyn LogSink>,
                Arc::new(NoopPreDispatchGate),
                Arc::new(CragUdsClient::new(
                    PathBuf::from("/virtual"),
                    Arc::clone(&fleet_arc),
                    Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
                )),
                Arc::new(ApiDirectClient::default()),
                FailoverConfig {
                    max_accounts_per_request: 3,
                    max_account_switches: 3,
                    max_total_attempts: 4,
                    max_same_account_retries: 0,
                    ..Default::default()
                },
            );

            let path = "/v1beta/models/gemini-2.5-pro:generateContent";
            let _ = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::from(format!("req_exit_{case_name}")),
                    endpoint_kind: InboundEndpointKind::Gemini {
                        path_and_query: path.to_owned(),
                    },
                    method: "POST".to_owned(),
                    path: path.to_owned(),
                    headers: HeaderMap::new(),
                    raw_body: Bytes::from_static(
                        br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
                    ),
                    api_key: ApiKeyAuthRecord {
                        id: CompactString::const_new("key_exit"),
                        rate_multiplier: 1.0,
                        ..ApiKeyAuthRecord::default()
                    },
                    client_ip: Some(CompactString::const_new("127.0.0.1")),
                    device_id: None,
                    enabled_platforms: EnabledTargetPlatforms::all(),
                })
                .await;

            assert_eq!(h_a.load(Ordering::SeqCst), 1, "{case_name}: genv-a hit");
            assert_eq!(h_b.load(Ordering::SeqCst), 1, "{case_name}: genv-b hit");
            if expect_third_hit {
                assert_eq!(
                    h_c.load(Ordering::SeqCst),
                    1,
                    "{case_name}: shared proxy_id must NOT trigger false PoisonAbort and must reach genv-c"
                );
            } else {
                assert_eq!(
                    h_c.load(Ordering::SeqCst),
                    0,
                    "{case_name}: distinct proxy_ids must trigger real PoisonAbort before genv-c"
                );
            }

            ta.abort();
            tb.abort();
            tc.abort();
        }
    }

    #[tokio::test]
    async fn failover_anthropic_api_endpoint_sub_key_failover_without_switching_endpoint() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let srv_hits = Arc::clone(&hits);
        let srv = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                srv_hits.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                if idx == 0 {
                    assert!(req_str.contains("x-api-key: sk-bad"));
                    let body = r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
                    let resp = format!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else {
                    assert!(req_str.contains("x-api-key: sk-good"));
                    let body = r#"{"id":"msg_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"subkey-ok"}],"stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":2}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
            }
        });

        let engine = engine_with_api_endpoints(&["ep1"]);
        let mut fleet = MockFleetStore::default();
        fleet.endpoints.insert(
            "ep1".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep1"),
                node_key: CompactString::const_new("api_endpoint:ep1"),
                base_url: format!("http://{addr}"),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                api_key_entries: vec![
                    gateway_store::ApiEndpointKeyRecord {
                        id: CompactString::const_new("k1"),
                        api_key: "sk-bad".to_owned(),
                        ..Default::default()
                    },
                    gateway_store::ApiEndpointKeyRecord {
                        id: CompactString::const_new("k2"),
                        api_key: "sk-good".to_owned(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let api_client = Arc::new(ApiDirectClient::default());
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::clone(&api_client),
            FailoverConfig::default(),
        );

        let raw_nonstream = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":128,"messages":[{"role":"user","content":"hello"}],"metadata":{"user_id":"sess-1"}}"#,
        );
        let out = runner
            .execute_unified(sample_unified_ctx(
                "req-subkey-1",
                raw_nonstream,
                HeaderMap::new(),
            ))
            .await
            .expect("should succeed on second sub-key");
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected Immediate non-streaming 200, got {out:?}");
        };
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(String::from_utf8_lossy(&resp.body).contains("subkey-ok"));
        assert!(api_client.sub_key_cooldown_until("k1").is_some());
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn failover_runner_wires_model_gated_and_continuing_node_keys() {
        // 1. Static `model_denied_until` + `continuing_node_keys` on `claude_vm:vm1` -> skips vm1
        //    for denied model `claude-sonnet-4-6` and lands on healthy `claude_vm:vm2`.
        let sock1 = unique_uds_path("mg-vm1");
        let sock2 = unique_uds_path("mg-vm2");
        let l1 = UnixListener::bind(&sock1.0).expect("bind vm1 uds");
        let l2 = UnixListener::bind(&sock2.0).expect("bind vm2 uds");
        let h_vm1 = Arc::new(AtomicUsize::new(0));
        let h_vm2 = Arc::new(AtomicUsize::new(0));

        let spawn_uds_ok = |listener: UnixListener, hits: Arc<AtomicUsize>| {
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let hits = Arc::clone(&hits);
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            async move {
                                hits.fetch_add(1, Ordering::SeqCst);
                                let _ = req.into_body().collect().await;
                                let chunks = vec![Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                    b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_mg\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                                )))];
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "text/event-stream")
                                        .body(StreamBody::new(futures_util::stream::iter(chunks)))
                                        .unwrap(),
                                )
                            }
                        });
                        let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                    });
                }
            })
        };
        let t_vm1 = spawn_uds_ok(l1, Arc::clone(&h_vm1));
        let t_vm2 = spawn_uds_ok(l2, Arc::clone(&h_vm2));

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm, NodeType::ApiEndpoint]);
        let make_vm_cfg = |id: &str, tier: u16| BackendNodeConfig {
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
        };
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-mg"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![make_vm_cfg("vm1", 10), make_vm_cfg("vm2", 5)],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![
                        PoolMemberConfig {
                            node_key: CompactString::const_new("claude_vm:vm1"),
                            node_type: NodeType::ClaudeVm,
                            node_id: CompactString::const_new("vm1"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: Some(10),
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 1,
                        },
                        PoolMemberConfig {
                            node_key: CompactString::const_new("claude_vm:vm2"),
                            node_type: NodeType::ClaudeVm,
                            node_id: CompactString::const_new("vm2"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: Some(5),
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 2,
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            ..Default::default()
        });

        let now = engine.now_ms();
        engine.hydrate_daily_session_creations(
            &[scheduler_proto::DailySessionCreationDto {
                platform: CompactString::const_new("anthropic"),
                account_key: CompactString::const_new("vm1"),
                day_key: CompactString::const_new("2026-02-07"),
                session_id: CompactString::const_new("sess-continuing-1"),
                vm_id: CompactString::const_new("vm1"),
                created_at_ms: now.saturating_sub(1_000),
            }],
            now,
        );
        assert!(
            engine
                .continuing_node_keys_for_session("sess-continuing-1", Some("anthropic"))
                .contains(&NodeKey::from("claude_vm:vm1"))
        );

        let mut denied = BTreeMap::new();
        denied.insert("claude-sonnet-4-6".to_owned(), u64::MAX / 2);
        let tok1 = PathBuf::from("/virtual/vm1/internal.token");
        let tok2 = PathBuf::from("/virtual/vm2/internal.token");
        let mut fleet = MockFleetStore::default();
        fleet.tokens.insert(tok1.clone(), Arc::from("tok-vm1"));
        fleet.tokens.insert(tok2.clone(), Arc::from("tok-vm2"));
        fleet.vms.insert(
            "vm1".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm1"),
                node_key: CompactString::const_new("claude_vm:vm1"),
                account_id: Some(CompactString::const_new("vm1")),
                model_denied_until: denied,
                kernel_socket: Some(sock1.0.clone()),
                worker_token_file: Some(tok1),
                ..Default::default()
            }),
        );
        fleet.vms.insert(
            "vm2".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm2"),
                node_key: CompactString::const_new("claude_vm:vm2"),
                account_id: Some(CompactString::const_new("vm2")),
                kernel_socket: Some(sock2.0.clone()),
                worker_token_file: Some(tok2),
                ..Default::default()
            }),
        );
        fleet.routing_raw = serde_json::json!({
            "pool": { "keep_pin_on_model_gate": true }
        });
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig::default(),
        );

        let mut ctx = sample_unified_stream_ctx("req-p1-wiring", "claude-sonnet-4-6");
        ctx.headers.insert(
            "x-session-id",
            HeaderValue::from_static("sess-continuing-1"),
        );
        let out = runner
            .execute_unified(ctx)
            .await
            .expect("model-gated vm1 must be skipped in favor of vm2");
        let UnifiedExecutionOutcome::Stream(resp) = out else {
            panic!("expected Stream outcome on vm2, got {out:?}");
        };
        assert_eq!(resp.selected_node.as_deref(), Some("claude_vm:vm2"));
        let _ = collect_rx_bytes(resp.body_rx).await;
        wait_until_zero_leases(&engine, 1000).await;
        assert_eq!(h_vm1.load(Ordering::SeqCst), 0);
        assert_eq!(h_vm2.load(Ordering::SeqCst), 1);

        // 2. Runtime upstream model-gate 404 on ep1 excludes ep1 on hop 2 and fails over to ep2.
        let h_ep1 = Arc::new(AtomicUsize::new(0));
        let h_ep2 = Arc::new(AtomicUsize::new(0));
        let (url_ep1, t_ep1) = spawn_mock_http_endpoint(
            StatusCode::NOT_FOUND,
            vec![("content-type", "application/json")],
            vec![br#"{"type":"error","error":{"type":"not_found_error","message":"model claude-sonnet-4-6 not found"}}"#],
            Arc::clone(&h_ep1),
        )
        .await;
        let (url_ep2, t_ep2) = spawn_mock_http_endpoint(
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            vec![
                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_mg2\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
                b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ],
            Arc::clone(&h_ep2),
        )
        .await;
        let engine_ep = engine_with_api_endpoints(&["ep1", "ep2"]);
        let mut fleet_ep = MockFleetStore::default();
        for (id, url) in [("ep1", url_ep1), ("ep2", url_ep2)] {
            fleet_ep.endpoints.insert(
                id.to_owned(),
                Arc::new(ApiEndpointRecord {
                    id: CompactString::from(id),
                    node_key: CompactString::from(format!("api_endpoint:{id}")),
                    base_url: url,
                    api_key: "sk-test".to_owned(),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..Default::default()
                }),
            );
        }
        let fleet_ep_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet_ep);
        let runner_ep = FailoverRunner::with_config(
            Arc::clone(&engine_ep),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_ep_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_ep_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig {
                max_accounts_per_request: 2,
                max_account_switches: 2,
                max_same_account_retries: 0,
                ..Default::default()
            },
        );
        let out_ep = runner_ep
            .execute_unified(sample_unified_stream_ctx(
                "req-mg-hop2",
                "claude-sonnet-4-6",
            ))
            .await
            .expect("model-gate 404 on ep1 must fail over to ep2");
        let UnifiedExecutionOutcome::Stream(resp_ep) = out_ep else {
            panic!("expected Stream outcome on ep2, got {out_ep:?}");
        };
        assert_eq!(resp_ep.selected_node.as_deref(), Some("api_endpoint:ep2"));
        let _ = collect_rx_bytes(resp_ep.body_rx).await;
        wait_until_zero_leases(&engine_ep, 1000).await;
        assert_eq!(h_ep1.load(Ordering::SeqCst), 1);
        assert_eq!(h_ep2.load(Ordering::SeqCst), 1);

        t_vm1.abort();
        t_vm2.abort();
        t_ep1.abort();
        t_ep2.abort();
    }

    #[tokio::test]
    async fn afo_buyer_scope_routes_to_afo_tagged_supplier_and_platform_vms_and_fails_closed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 8192];
                let _ = sock.read(&mut buf).await.unwrap();
                let body = r#"{"id":"msg_afo_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"afo-buyer-routed"}],"stop_reason":"end_turn","usage":{"input_tokens":8,"output_tokens":3}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let build_engine = |nodes: Vec<(&str, Option<&str>)>| -> Arc<SchedulerEngine> {
            let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
            engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
            let mut node_cfgs = Vec::new();
            let mut members = Vec::new();
            for (idx, (vm_id, owner)) in nodes.into_iter().enumerate() {
                let nk = CompactString::from(format!("claude_vm:{vm_id}"));
                node_cfgs.push(BackendNodeConfig {
                    node_key: nk.clone(),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::from(vm_id),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: owner.map(CompactString::from),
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
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::from(vm_id),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: (idx as i32) + 1,
                });
            }
            let snap = ConfigSnapshot {
                config_version: 1,
                nodes: node_cfgs,
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members,
                    ..Default::default()
                }],
                ..Default::default()
            };
            engine.bootstrap(BootstrapRequest {
                controller_epoch: CompactString::const_new("ep-afo"),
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
        };

        let make_http_mock_vm = |id: &str, owner: Option<&str>| -> Arc<VmRuntimeRecord> {
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::from(id),
                node_key: CompactString::from(format!("claude_vm:{id}")),
                status: CompactString::const_new("active"),
                dataplane: CompactString::const_new("http_mock"),
                proxy_url: Some(format!("http://{addr}")),
                proxy_ready: true,
                owner_id: owner.map(CompactString::from),
                schedulable: true,
                ..Default::default()
            })
        };

        let buyer_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_afo_buyer_1"),
            owner_id: Some(CompactString::const_new("afo-buyer:u-live-1")),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(serde_json::json!({
                "category": "oauth",
                "group_type": "all",
                "permission_tier": "tenant",
                "owner_id": "afo-buyer:u-live-1",
            })),
            ..Default::default()
        };

        let afo_key_meta = serde_json::json!({
            "key_afo_buyer_1": {
                "role": "buyer",
                "afo_user_id": "u-live-1",
                "exclude_from_consumption": false,
                "format": null,
                "dynamic_afo_pool": true
            }
        });

        // Case 1: Supplier-owned AFO-tagged VM + untagged platform VM -> routes ONLY to supplier AFO VM.
        {
            let engine = build_engine(vec![
                (
                    "vm-plat-untagged",
                    Some(gateway_store::PLATFORM_OWNER_SENTINEL),
                ),
                ("vm-sup-afo", Some("sup-1")),
            ]);
            let mut fleet = MockFleetStore::default();
            fleet.vms.insert(
                "vm-plat-untagged".to_owned(),
                make_http_mock_vm("vm-plat-untagged", None),
            );
            fleet.vms.insert(
                "vm-sup-afo".to_owned(),
                make_http_mock_vm("vm-sup-afo", Some("sup-1")),
            );
            fleet.afo_runtime = Some(Arc::new(
                gateway_store::AfoRuntimeSnapshot::from_settings_values(
                    Some(&serde_json::json!({ "mode": "afo" })),
                    Some(&afo_key_meta),
                    Some(&serde_json::json!({
                        "vm:vm-sup-afo": { "supplier_id": "sup-1", "external_source": "afo" }
                    })),
                    None,
                    None,
                ),
            ));
            let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
            let runner = FailoverRunner::with_config(
                Arc::clone(&engine),
                Arc::new(MockAuthStore::default()),
                Arc::clone(&fleet_arc),
                Arc::new(MockLogSink::default()),
                Arc::new(NoopPreDispatchGate),
                Arc::new(CragUdsClient::new(
                    PathBuf::from("/virtual"),
                    Arc::clone(&fleet_arc),
                    Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
                )),
                Arc::new(ApiDirectClient::default()),
                FailoverConfig::default(),
            );
            let uctx = UnifiedRequestContext {
                request_id: CompactString::const_new("req-afo-sup-1"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from_static(
                    br#"{"model":"claude-sonnet-4-6","max_tokens":32,"stream":false,"messages":[{"role":"user","content":"hi"}]}"#,
                ),
                api_key: buyer_key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            };
            let outcome = runner
                .execute_unified(uctx)
                .await
                .expect("AFO buyer should route onto AFO-tagged supplier VM");
            match outcome {
                UnifiedExecutionOutcome::Immediate(resp) => {
                    assert_eq!(resp.status, StatusCode::OK);
                    assert!(String::from_utf8_lossy(&resp.body).contains("afo-buyer-routed"));
                }
                other => panic!("expected Immediate 200 response, got {other:?}"),
            }
        }

        // Case 2: Explicitly AFO-tagged shared platform VM -> also admitted.
        {
            let engine = build_engine(vec![(
                "vm-plat-afo",
                Some(gateway_store::PLATFORM_OWNER_SENTINEL),
            )]);
            let mut fleet = MockFleetStore::default();
            fleet.vms.insert(
                "vm-plat-afo".to_owned(),
                make_http_mock_vm("vm-plat-afo", None),
            );
            fleet.afo_runtime = Some(Arc::new(
                gateway_store::AfoRuntimeSnapshot::from_settings_values(
                    Some(&serde_json::json!({ "mode": "afo" })),
                    Some(&afo_key_meta),
                    Some(&serde_json::json!({
                        "vm:vm-plat-afo": { "supplier_id": "platform-self", "external_source": "afo" }
                    })),
                    None,
                    None,
                ),
            ));
            let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
            let runner = FailoverRunner::with_config(
                Arc::clone(&engine),
                Arc::new(MockAuthStore::default()),
                Arc::clone(&fleet_arc),
                Arc::new(MockLogSink::default()),
                Arc::new(NoopPreDispatchGate),
                Arc::new(CragUdsClient::new(
                    PathBuf::from("/virtual"),
                    Arc::clone(&fleet_arc),
                    Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
                )),
                Arc::new(ApiDirectClient::default()),
                FailoverConfig::default(),
            );
            let uctx = UnifiedRequestContext {
                request_id: CompactString::const_new("req-afo-plat-1"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from_static(
                    br#"{"model":"claude-sonnet-4-6","max_tokens":32,"stream":false,"messages":[{"role":"user","content":"hi"}]}"#,
                ),
                api_key: buyer_key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            };
            let outcome = runner
                .execute_unified(uctx)
                .await
                .expect("AFO buyer should route onto explicitly AFO-tagged platform VM");
            match outcome {
                UnifiedExecutionOutcome::Immediate(resp) => {
                    assert_eq!(resp.status, StatusCode::OK);
                    assert!(String::from_utf8_lossy(&resp.body).contains("afo-buyer-routed"));
                }
                other => panic!("expected Immediate 200 response, got {other:?}"),
            }
        }

        // Case 3: Only untagged platform/tenant VMs exist -> Fail-Closed (NEVER escapes!).
        {
            let engine = build_engine(vec![
                (
                    "vm-plat-untagged",
                    Some(gateway_store::PLATFORM_OWNER_SENTINEL),
                ),
                ("vm-other-tenant", Some("other-tenant")),
            ]);
            let mut fleet = MockFleetStore::default();
            fleet.vms.insert(
                "vm-plat-untagged".to_owned(),
                make_http_mock_vm("vm-plat-untagged", None),
            );
            fleet.vms.insert(
                "vm-other-tenant".to_owned(),
                make_http_mock_vm("vm-other-tenant", Some("other-tenant")),
            );
            fleet.afo_runtime = Some(Arc::new(
                gateway_store::AfoRuntimeSnapshot::from_settings_values(
                    Some(&serde_json::json!({ "mode": "afo" })),
                    Some(&afo_key_meta),
                    Some(&serde_json::json!({})),
                    None,
                    None,
                ),
            ));
            let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
            let runner = FailoverRunner::with_config(
                Arc::clone(&engine),
                Arc::new(MockAuthStore::default()),
                Arc::clone(&fleet_arc),
                Arc::new(MockLogSink::default()),
                Arc::new(NoopPreDispatchGate),
                Arc::new(CragUdsClient::new(
                    PathBuf::from("/virtual"),
                    Arc::clone(&fleet_arc),
                    Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
                )),
                Arc::new(ApiDirectClient::default()),
                FailoverConfig::default(),
            );
            let uctx = UnifiedRequestContext {
                request_id: CompactString::const_new("req-afo-failclosed"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from_static(
                    br#"{"model":"claude-sonnet-4-6","max_tokens":32,"stream":false,"messages":[{"role":"user","content":"hi"}]}"#,
                ),
                api_key: buyer_key,
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            };
            let err = runner
                .execute_unified(uctx)
                .await
                .expect_err("AFO buyer must fail closed when zero AFO-tagged VMs exist");
            assert!(
                matches!(err, GatewayError::Schedule(_)),
                "expected Schedule rejection, got {err:?}"
            );
        }

        srv.await.unwrap();
    }

    #[tokio::test]
    async fn afo_gemini_mock_enabled_delegates_gemini_requests_to_node_fallback() {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let fleet = MockFleetStore {
            afo_runtime: Some(Arc::new(
                gateway_store::AfoRuntimeSnapshot::from_settings_values(
                    Some(&serde_json::json!({ "mode": "afo", "gemini_mock": true })),
                    Some(&serde_json::json!({
                        "key_gem_buyer": { "role": "buyer", "afo_user_id": "u-gem" }
                    })),
                    Some(&serde_json::json!({
                        "gemini:gmock-1": { "supplier_id": "sup-1", "external_source": "afo" }
                    })),
                    None,
                    None,
                ),
            )),
            ..Default::default()
        };
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig::default(),
        );
        let buyer_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_gem_buyer"),
            owner_id: Some(CompactString::const_new("afo-buyer:u-gem")),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(serde_json::json!({
                "category": "oauth",
                "group_type": "gemini",
                "permission_tier": "tenant",
                "owner_id": "afo-buyer:u-gem",
            })),
            ..Default::default()
        };
        let uctx = UnifiedRequestContext {
            request_id: CompactString::const_new("req-afo-gmock"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#,
            ),
            api_key: buyer_key,
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        };
        let outcome = runner
            .execute_unified(uctx)
            .await
            .expect("gemini_mock should fallback cleanly");
        assert!(
            matches!(outcome, UnifiedExecutionOutcome::FallbackToNode),
            "expected FallbackToNode when afo gemini_mock=true, got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn unified_blocked_crag_license_writes_usage_log_and_live_recent() {
        use http::{HeaderMap, StatusCode};
        use serde_json::json;

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let snap = ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("claude_vm:vm-blocked-1"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-blocked-1"),
                provider: Provider::Anthropic,
                protocol: None,
                owner_id: Some(CompactString::const_new("user_blocked_403")),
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
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("claude_vm:vm-blocked-1"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-blocked-1"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: Some(10),
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-blocked-403"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: snap,
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            ..Default::default()
        });

        let mut fleet = MockFleetStore::default();
        fleet.vms.insert(
            "vm-blocked-1".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm-blocked-1"),
                node_key: CompactString::const_new("claude_vm:vm-blocked-1"),
                status: CompactString::const_new("running"),
                dataplane: CompactString::const_new("crag"),
                account_id: Some(CompactString::const_new("acc-blocked-1")),
                schedulable: true,
                proxy_ready: true,
                ..VmRuntimeRecord::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let log_sink = Arc::new(MockLogSink::default());

        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::clone(&log_sink) as Arc<dyn LogSink>,
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::denied(
                    "license_binding_mismatch",
                ))),
            )),
            Arc::new(ApiDirectClient::default()),
        );

        let api_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_blocked_403"),
            owner_id: Some(CompactString::const_new("user_blocked_403")),
            rate_multiplier: 1.5,
            tier_policy: Some(json!({ "group_id": 7 })),
            ..ApiKeyAuthRecord::default()
        };
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_unified_blocked_403"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&json!({
                        "model": "claude-sonnet-4-6",
                        "max_tokens": 32,
                        "stream": false,
                        "messages": [{ "role": "user", "content": "hi" }]
                    }))
                    .unwrap(),
                ),
                api_key,
                client_ip: Some(CompactString::const_new("198.51.100.7")),
                device_id: Some(CompactString::const_new("dev-blocked-403")),
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();

        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected Immediate 403 blocked response");
        };
        assert_eq!(resp.status, StatusCode::FORBIDDEN);

        let usage_rows = log_sink.usage.lock().unwrap();
        assert_eq!(
            usage_rows.len(),
            1,
            "GatewayError::Blocked must enqueue exactly one UsageLogRow (also bridged to live:recent)"
        );
        let row = &usage_rows[0];
        assert_eq!(row.request_id, "req_unified_blocked_403");
        assert_eq!(row.log_mode.as_deref(), Some("normal"));
        assert_eq!(row.protocol.as_deref(), Some("anthropic.messages"));
        assert_eq!(row.status, Some(403));
        assert_eq!(row.error_code.as_deref(), Some("license_binding_mismatch"));
        assert_eq!(row.final_state.as_deref(), Some("blocked"));
        assert_eq!(row.vm_id.as_deref(), Some("vm-blocked-1"));
        assert_eq!(row.account_id.as_deref(), Some("acc-blocked-1"));
        assert_eq!(row.via.as_deref(), Some("crag-uds"));
        assert_eq!(row.upstream_type, None);
        assert_eq!(row.user_id.as_deref(), Some("user_blocked_403"));
        assert_eq!(row.vm_owner_user_id.as_deref(), Some("user_blocked_403"));
        assert_eq!(row.group_id, Some(7));
        assert_eq!(row.ip_address.as_deref(), Some("198.51.100.7"));
        assert_eq!(row.inbound_device_id.as_deref(), Some("dev-blocked-403"));

        let projected = gateway_store::format_live_recent_from_usage_log(row, engine.now_ms());
        let parsed: serde_json::Value = serde_json::from_str(&projected.payload_json).unwrap();
        assert_eq!(parsed["status"], 403);
        assert_eq!(parsed["error_code"], "license_binding_mismatch");
        assert_eq!(parsed["owner_user_id"], "user_blocked_403");
        assert_eq!(parsed["in_flight"], false);
    }

    #[test]
    fn crag_uds_resolves_nested_runtime_socket_and_internal_token_fallback() {
        let tmp = std::env::temp_dir().join(format!(
            "gateway-upstream-crag-uds-nested-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let custom_run = tmp.join("run-root").join("vm-crag-1");
        std::fs::create_dir_all(&custom_run).unwrap();
        std::fs::create_dir_all(tmp.join("vms").join("vm-crag-1").join("worker")).unwrap();
        std::fs::write(
            tmp.join("vms")
                .join("vm-crag-1")
                .join("worker")
                .join("config.json"),
            r#"{"legacy":true}"#,
        )
        .unwrap();

        let expected_sock = custom_run.join("kernel.sock");
        let expected_tok = custom_run.join("internal.token");
        let raw = serde_json::json!({
            "id": "vm-crag-1",
            "status": "running",
            "runtime": {
                "type": "docker",
                "kernel_socket": expected_sock.to_string_lossy()
            }
        });
        let vm = gateway_store::parse_vm_runtime_record(&tmp, &raw, &serde_json::json!({}))
            .expect("parsed vm");
        assert_eq!(vm.worker_token_file, None);

        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(MockFleetStore::default());
        let client = CragUdsClient::new(
            tmp.clone(),
            fleet,
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        );
        let sock = client.resolve_socket_path(&vm);
        assert_eq!(sock, expected_sock);
        assert_eq!(client.resolve_token_path(&vm, &sock), expected_tok);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn unified_request_log_modes_debug_normal_off_and_header_security_boundary() {
        use http::{HeaderMap, HeaderValue, StatusCode};
        use serde_json::{Value, json};

        struct DynamicRoutingFleet {
            endpoints: HashMap<String, Arc<ApiEndpointRecord>>,
            routing_raw: Mutex<Value>,
        }

        impl FleetSnapshotStore for DynamicRoutingFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot {
                    version: 2,
                    raw: self.routing_raw.lock().unwrap().clone(),
                    ..RoutingSnapshot::default()
                })
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                vec![]
            }
            fn get_api_endpoint(&self, id: &str) -> Option<Arc<ApiEndpointRecord>> {
                self.endpoints.get(id).cloned()
            }
            fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
                self.endpoints.values().cloned().collect()
            }
            fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
                Err(StoreError::NotFound(format!(
                    "missing token {}",
                    path.display()
                )))
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| async move {
                                let raw_bytes = req
                                    .into_body()
                                    .collect()
                                    .await
                                    .map(|b| b.to_bytes())
                                    .unwrap_or_default();
                                let parsed: Value =
                                    serde_json::from_slice(&raw_bytes).unwrap_or(Value::Null);
                                let is_stream =
                                    parsed.get("stream").and_then(Value::as_bool).unwrap_or(false);
                                let (content_type, trace, body) = if is_stream {
                                    let sse = concat!(
                                        "event: kin_outbound_headers\n",
                                        "data: {\"headers\":{\"x-cli-final\":\"yes\",\"authorization\":\"Bearer sk-ant-cli-secret\"}}\n\n",
                                        "event: message_start\n",
                                        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_dbg_sse\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{\"input_tokens\":12,\"output_tokens\":1}}}\n\n",
                                        "event: content_block_start\n",
                                        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                                        "event: content_block_delta\n",
                                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello-sse\"}}\n\n",
                                        "event: message_delta\n",
                                        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":7}}\n\n",
                                        "event: message_stop\n",
                                        "data: {\"type\":\"message_stop\"}\n\n"
                                    );
                                    (
                                        "text/event-stream",
                                        "trace-sse-1",
                                        Bytes::from_static(sse.as_bytes()),
                                    )
                                } else {
                                    let body = Bytes::from(
                                        serde_json::to_vec(&json!({
                                            "id": "msg_dbg_json",
                                            "type": "message",
                                            "role": "assistant",
                                            "model": "claude-sonnet-4-6",
                                            "content": [{ "type": "text", "text": "hello-json" }],
                                            "stop_reason": "end_turn",
                                            "usage": { "input_tokens": 11, "output_tokens": 6 }
                                        }))
                                        .unwrap(),
                                    );
                                    ("application/json", "trace-json-1", body)
                                };
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", content_type)
                                        .header("x-upstream-trace", trace)
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move {
                                                Ok::<_, Infallible>(Frame::data(body))
                                            },
                                        )))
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
            controller_epoch: CompactString::const_new("ep-dbg-log"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("api_endpoint:ep_dbg"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep_dbg"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: Some(CompactString::const_new("user_dbg_1")),
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 9,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 8,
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
                    id: CompactString::const_new("__virtual_api__"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("api_endpoint:ep_dbg"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("ep_dbg"),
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
            ..Default::default()
        });

        let mut endpoints = HashMap::new();
        endpoints.insert(
            "ep_dbg".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep_dbg"),
                node_key: CompactString::const_new("api_endpoint:ep_dbg"),
                base_url: format!("http://{addr}"),
                api_key: "sk-ant-upstream-secret-9999".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
        let fleet = Arc::new(DynamicRoutingFleet {
            endpoints,
            routing_raw: Mutex::new(json!({ "logging": { "mode": "debug" } })),
        });
        let fleet_arc: Arc<dyn FleetSnapshotStore> = fleet.clone();
        let auth_store = Arc::new(MockAuthStore::default());
        let log_sink = Arc::new(MockLogSink::default());

        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth_store) as Arc<dyn AuthStore>,
            Arc::clone(&fleet_arc),
            Arc::clone(&log_sink) as Arc<dyn LogSink>,
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/nonexistent-crag-uds"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );

        let api_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_dbg_1"),
            owner_id: Some(CompactString::const_new("user_dbg_1")),
            rate_multiplier: 1.0,
            tier_policy: Some(json!({
                "category": "api",
                "group_type": "all",
                "permission_tier": "platform",
                "pool_binding_mode": "legacy_scope",
            })),
            ..ApiKeyAuthRecord::default()
        };

        let make_headers = |extra: Option<(&str, &str)>| {
            let mut h = HeaderMap::new();
            h.insert(
                "authorization",
                HeaderValue::from_static("Bearer sk-kin-client-secret-123456"),
            );
            h.insert(
                "x-api-key",
                HeaderValue::from_static("sk-ant-client-secret-abcdef"),
            );
            h.insert(
                "user-agent",
                HeaderValue::from_static("dbg-test-client/1.0"),
            );
            if let Some((k, v)) = extra {
                h.insert(
                    http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    HeaderValue::from_str(v).unwrap(),
                );
            }
            h
        };

        // 1) Operator mode = "debug", Anthropic non-streaming (with image payload & secret headers)
        let img_b64 = "A".repeat(256);
        let non_stream_body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 32,
                "stream": false,
                "messages": [{
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "describe image with Bearer sk-kin-inline-secret" },
                        { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": img_b64 } }
                    ]
                }]
            }))
            .unwrap(),
        );
        let out1 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_dbg_nonstream"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: make_headers(None),
                raw_body: non_stream_body.clone(),
                api_key: api_key.clone(),
                client_ip: Some(CompactString::const_new("198.51.100.10")),
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp1) = out1 else {
            panic!("expected Immediate response for non-stream request");
        };
        assert_eq!(resp1.status, StatusCode::OK);
        {
            let usage = log_sink.usage.lock().unwrap();
            assert_eq!(usage.len(), 1);
            assert_eq!(usage[0].request_id, "req_dbg_nonstream");
            assert_eq!(usage[0].log_mode.as_deref(), Some("debug"));
            let marks = log_sink.inflight_marks.lock().unwrap();
            assert!(!marks.is_empty());
            assert!(
                marks
                    .iter()
                    .all(|(_, m)| m.log_mode.as_deref() == Some("debug")),
                "every inflight mark/update must preserve log_mode=debug"
            );
            let debug_rows = log_sink.debug.lock().unwrap();
            assert_eq!(debug_rows.len(), 1);
            assert_eq!(debug_rows[0].request_id, "req_dbg_nonstream");
            assert!(
                !debug_rows[0]
                    .record_json
                    .contains("sk-kin-client-secret-123456")
            );
            assert!(
                !debug_rows[0]
                    .record_json
                    .contains("sk-ant-client-secret-abcdef")
            );
            assert!(
                !debug_rows[0]
                    .record_json
                    .contains("sk-ant-upstream-secret-9999")
            );
            assert!(!debug_rows[0].record_json.contains(&"A".repeat(128)));
            let rec: Value = serde_json::from_str(&debug_rows[0].record_json).unwrap();
            assert!(!debug_rows[0].record_json.contains("sk-kin-inline-secret"));
            assert!(
                rec["inbound_body"]["messages"][0]["content"][1]["source"]["data"].is_null(),
                "base64 image data must be stripped from inbound_body snapshot"
            );
            assert_eq!(
                rec["inbound_body"]["messages"][0]["content"][1]["source"]["bytes"],
                256
            );
            assert_eq!(
                rec["inbound_body"]["messages"][0]["content"][1]["source"]["media_type"],
                "image/png"
            );
            assert!(rec["outbound_body"].is_object());
            assert!(rec["outbound_headers"].is_object());
            assert_eq!(rec["response"]["status"], 200);
            assert_eq!(rec["response"]["body"]["content"][0]["text"], "hello-json");
        }

        // 2) Operator mode = "debug", Anthropic native SSE streaming (with cli_final outbound headers)
        let stream_body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 32,
                "stream": true,
                "messages": [{ "role": "user", "content": "hi sse" }]
            }))
            .unwrap(),
        );
        let out2 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_dbg_anthropic_sse"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: make_headers(None),
                raw_body: stream_body,
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(mut stream2) = out2 else {
            panic!("expected Stream response for Anthropic SSE");
        };
        let mut sse_chunks = Vec::new();
        while let Some(chunk) = stream2.body_rx.recv().await {
            sse_chunks.extend_from_slice(&chunk);
        }
        assert!(String::from_utf8_lossy(&sse_chunks).contains("hello-sse"));
        for _ in 0..40 {
            if log_sink.debug.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        {
            let usage = log_sink.usage.lock().unwrap();
            assert_eq!(usage.len(), 2);
            assert_eq!(usage[1].request_id, "req_dbg_anthropic_sse");
            assert_eq!(usage[1].log_mode.as_deref(), Some("debug"));
            let debug_rows = log_sink.debug.lock().unwrap();
            assert_eq!(debug_rows.len(), 2);
            assert_eq!(debug_rows[1].request_id, "req_dbg_anthropic_sse");
            assert!(!debug_rows[1].record_json.contains("sk-ant-cli-secret"));
            let rec: Value = serde_json::from_str(&debug_rows[1].record_json).unwrap();
            assert_eq!(rec["outbound_headers_source"], "cli_final");
            assert_eq!(rec["outbound_headers"]["x-cli-final"], "yes");
            assert!(rec["worker_envelope_headers"].is_object());
            assert!(rec["outbound_body"].is_object());
            assert_eq!(rec["response"]["status"], 200);
            assert!(
                rec["response"]["body"]
                    .as_str()
                    .unwrap()
                    .contains("hello-sse")
            );
        }

        // 3) Operator mode = "debug", OpenAI Chat Completions streaming (generic streaming tap)
        let oai_stream_body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-6",
                "stream": true,
                "messages": [{ "role": "user", "content": "hi openai stream" }]
            }))
            .unwrap(),
        );
        let out3 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_dbg_oai_sse"),
                endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
                method: "POST".to_owned(),
                path: "/v1/chat/completions".to_owned(),
                headers: make_headers(None),
                raw_body: oai_stream_body,
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(mut stream3) = out3 else {
            panic!("expected Stream response for OpenAI Chat SSE");
        };
        let mut oai_chunks = Vec::new();
        while let Some(chunk) = stream3.body_rx.recv().await {
            oai_chunks.extend_from_slice(&chunk);
        }
        assert!(String::from_utf8_lossy(&oai_chunks).contains("hello-sse"));
        for _ in 0..40 {
            if log_sink.debug.lock().unwrap().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        {
            let debug_rows = log_sink.debug.lock().unwrap();
            assert_eq!(debug_rows.len(), 3);
            assert_eq!(debug_rows[2].request_id, "req_dbg_oai_sse");
            let rec: Value = serde_json::from_str(&debug_rows[2].record_json).unwrap();
            assert!(rec["outbound_body"].is_object());
            assert!(
                rec["response"]["body"]
                    .as_str()
                    .unwrap()
                    .contains("hello-sse")
            );
        }

        // 4) Operator mode = "normal" + caller `x-kin-debug: 1` (MUST NOT leak outbound_body/outbound_headers)
        *fleet.routing_raw.lock().unwrap() = json!({ "logging": { "mode": "normal" } });
        let out4 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_caller_hdr_dbg"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: make_headers(Some(("x-kin-debug", "1"))),
                raw_body: non_stream_body.clone(),
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        assert!(matches!(out4, UnifiedExecutionOutcome::Immediate(_)));
        {
            let usage = log_sink.usage.lock().unwrap();
            assert_eq!(usage.len(), 4);
            assert_eq!(usage[3].request_id, "req_caller_hdr_dbg");
            assert_eq!(usage[3].log_mode.as_deref(), Some("debug"));
            let debug_rows = log_sink.debug.lock().unwrap();
            assert_eq!(debug_rows.len(), 4);
            let rec: Value = serde_json::from_str(&debug_rows[3].record_json).unwrap();
            assert!(rec["inbound_body"].is_object());
            assert_eq!(rec["response"]["body"]["content"][0]["text"], "hello-json");
            assert!(
                rec["outbound_body"].is_null(),
                "caller x-kin-debug must never capture outbound_body when operator mode != debug"
            );
            assert!(
                rec["outbound_headers"].is_null(),
                "caller x-kin-debug must never capture outbound_headers when operator mode != debug"
            );
        }

        // 5) Operator mode = "normal", no debug header -> usage_logs normal, no request_log_debug
        let out5 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_normal_mode"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: make_headers(None),
                raw_body: non_stream_body.clone(),
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        assert!(matches!(out5, UnifiedExecutionOutcome::Immediate(_)));
        {
            let usage = log_sink.usage.lock().unwrap();
            assert_eq!(usage.len(), 5);
            assert_eq!(usage[4].request_id, "req_normal_mode");
            assert_eq!(usage[4].log_mode.as_deref(), Some("normal"));
            assert_eq!(log_sink.debug.lock().unwrap().len(), 4);
        }

        // 6) Operator mode = "off" -> no usage_logs, no request_log_debug, no inflight, STILL bills!
        *fleet.routing_raw.lock().unwrap() = json!({ "logging": { "mode": "off" } });
        let deltas_before_off = auth_store.deltas.lock().unwrap().len();
        let marks_before_off = log_sink.inflight_marks.lock().unwrap().len();
        let out6 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req_off_mode"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: make_headers(None),
                raw_body: non_stream_body,
                api_key,
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        assert!(matches!(out6, UnifiedExecutionOutcome::Immediate(_)));
        {
            assert_eq!(
                log_sink.usage.lock().unwrap().len(),
                5,
                "logging.mode=off must skip usage_logs"
            );
            assert_eq!(
                log_sink.debug.lock().unwrap().len(),
                4,
                "logging.mode=off must skip request_log_debug"
            );
            assert_eq!(
                log_sink.inflight_marks.lock().unwrap().len(),
                marks_before_off,
                "logging.mode=off must skip mark_inflight"
            );
            assert_eq!(
                auth_store.deltas.lock().unwrap().len(),
                deltas_before_off + 1,
                "logging.mode=off must still record billing delta"
            );
        }

        srv.abort();
    }

    #[tokio::test]
    async fn bug_q4_q5_q7_auxiliary_side_call_user_id_isolation_disconnect_and_heartbeat() {
        use scheduler_proto::{
            BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
            NodeType, PoolConfig, PoolMemberConfig, Provider, Role, SystemPromptMode,
            WeightTierMode,
        };
        use std::convert::Infallible;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Start a mock Anthropic HTTP server supporting both immediate JSON responses and gated SSE streams.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stream_txs: Arc<Mutex<Vec<mpsc::Sender<Bytes>>>> = Arc::new(Mutex::new(Vec::new()));
        let stream_txs_srv = Arc::clone(&stream_txs);
        let req_counter = Arc::new(AtomicUsize::new(0));
        let req_counter_srv = Arc::clone(&req_counter);

        let server = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let txs = Arc::clone(&stream_txs_srv);
                let cnt = Arc::clone(&req_counter_srv);
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let txs = Arc::clone(&txs);
                        let cnt = Arc::clone(&cnt);
                        async move {
                            let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
                            let body_val: serde_json::Value =
                                serde_json::from_slice(&body_bytes).unwrap_or_default();
                            let is_stream = body_val
                                .get("stream")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            cnt.fetch_add(1, Ordering::SeqCst);
                            let (tx, rx) = mpsc::channel::<Bytes>(8);
                            let content_type = if is_stream {
                                let first_chunk = Bytes::from_static(
                                    b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_q7\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
                                );
                                let _ = tx.send(first_chunk).await;
                                txs.lock().unwrap().push(tx);
                                "text/event-stream"
                            } else {
                                let resp_json = serde_json::json!({
                                    "id": "msg_ok",
                                    "type": "message",
                                    "role": "assistant",
                                    "model": "claude-haiku-4-5",
                                    "content": [{"type": "text", "text": "Title"}],
                                    "stop_reason": "end_turn",
                                    "usage": {"input_tokens": 5, "output_tokens": 2}
                                });
                                let _ = tx
                                    .send(Bytes::from(serde_json::to_vec(&resp_json).unwrap()))
                                    .await;
                                drop(tx);
                                "application/json"
                            };
                            let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                                rx.recv()
                                    .await
                                    .map(|chunk| (Ok::<_, Infallible>(Frame::data(chunk)), rx))
                            });
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .header("content-type", content_type)
                                    .body(StreamBody::new(stream))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(TokioIo::new(tcp), service)
                        .await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions {
            lease_ttl_ms: 140,
            ..Default::default()
        }));
        engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-q47"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("api_endpoint:ep1"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep1"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 1,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 8,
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
                    session_queue_max: 16,
                    session_queue_timeout_ms: 80,
                    system_prompt_mode: SystemPromptMode::Passthrough,
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("api_endpoint:ep1"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("ep1"),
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
            ..Default::default()
        });

        let mut fleet = MockFleetStore {
            routing_raw: serde_json::json!({"compatibility": {"claude_code_only": false}}),
            ..Default::default()
        };
        fleet.endpoints.insert(
            "ep1".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep1"),
                node_key: CompactString::const_new("api_endpoint:ep1"),
                base_url: format!("http://{addr}"),
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig {
                delivery_mode: SseMode::Realtime,
                stream_channel_capacity: 8,
                max_accounts_per_request: 1,
                max_same_account_retries: 0,
                ..Default::default()
            },
        );

        let main_sid = "11111111-2222-4333-8444-555555555555";
        let cc_uid = format!(
            "user_{}_account_aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee_session_{main_sid}",
            "a".repeat(64)
        );

        // 1. Start a main streaming Claude Code turn (holds SessionGate on `main_sid`).
        let main_body = serde_json::json!({
            "model": "claude-sonnet-4-6",
            "stream": true,
            "max_tokens": 128,
            "metadata": { "user_id": cc_uid },
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337; cc_entrypoint=cli;"},
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}
            ],
            "tools": [{"name": "Bash", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "Run full test suite and analyze failures."}]
        });
        let main_out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-main-stream"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(serde_json::to_vec(&main_body).unwrap()),
                api_key: sample_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(mut main_stream) = main_out else {
            panic!("expected main stream");
        };
        let _ = main_stream.body_rx.recv().await.unwrap();
        assert_eq!(engine.health().active_session_gates, 1);

        // 2. [BUG-Q4] Concurrent CC side-call carrying the SAME `main_sid` MUST complete immediately
        //    without blocking on SessionGate (which has only 80ms timeout!).
        let side_body = serde_json::json!({
            "model": "claude-haiku-4-5",
            "stream": false,
            "max_tokens": 64,
            "metadata": { "user_id": cc_uid },
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337; cc_entrypoint=cli;"},
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}
            ],
            "messages": [{"role": "user", "content": "Generate a concise 4-word title for this active session now."}]
        });
        let side_out = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-side-call"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(serde_json::to_vec(&side_body).unwrap()),
                api_key: sample_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            }),
        )
        .await
        .expect("side-call must not time out")
        .expect("side-call must bypass SessionGate and succeed");
        assert!(matches!(side_out, UnifiedExecutionOutcome::Immediate(_)));

        // 3. [BUG-Q7 Heartbeat] Active stream survives well past `lease_ttl_ms` (140ms) while
        //    `reap_expired()` runs repeatedly because the pump renews the lease every 35ms!
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(45)).await;
            assert_eq!(
                engine.reap_expired(),
                0,
                "active stream lease must be kept alive by periodic heartbeat"
            );
            assert_eq!(engine.health().active_leases, 1);
            assert_eq!(engine.health().active_session_gates, 1);
        }

        // 4. [BUG-Q7 Disconnect] Dropping `main_stream.body_rx` while upstream is STILL silent
        //    (upstream tx NOT dropped!) MUST immediately release `LeaseGuard` & `SessionGate`
        //    via `tx.closed()` in <500ms (NOT waiting 15s keepalive or 140ms TTL).
        drop(main_stream.body_rx);
        wait_until_zero_leases(&engine, 500).await;
        assert_eq!(engine.health().active_session_gates, 0);

        // 5. [BUG-Q7 Generic stream pump disconnect] Cross-protocol OpenAI Chat -> Anthropic
        //    takes the generic stream pump (`unified.rs:5574`). Dropping `body_rx` while upstream
        //    is silent MUST immediately release lease & SessionGate in <500ms.
        let chat_body = serde_json::json!({
            "model": "claude-sonnet-4-6",
            "stream": true,
            "user": "shared-tenant-user-99",
            "tools": [{"type": "function", "function": {"name": "read_file", "parameters": {"type": "object"}}}],
            "messages": [
                {"role": "system", "content": "Workspace Alpha."},
                {"role": "user", "content": "Analyze the queue wait timeout issue in detail."}
            ]
        });
        let chat_out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-chat-generic-1"),
                endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
                method: "POST".to_owned(),
                path: "/v1/chat/completions".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(serde_json::to_vec(&chat_body).unwrap()),
                api_key: sample_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(mut chat_stream) = chat_out else {
            panic!("expected generic stream");
        };
        let _ = chat_stream.body_rx.recv().await.unwrap();
        // Derived stateless Claude sessions decouple cache affinity from strict SessionGate FIFO
        // by default (matching Gemini & Codex), while holding an active lease.
        assert_eq!(engine.health().active_leases, 1);
        assert_eq!(engine.health().active_session_gates, 0);

        // 6. [BUG-Q5 + Q6] A second concurrent OpenAI Chat request sharing the SAME `"user"`
        //    field (`shared-tenant-user-99`) AND same opening prompt, but DIFFERENT system prompt,
        //    MUST NOT collide on SessionGate and MUST succeed concurrently!
        let chat_body_2 = serde_json::json!({
            "model": "claude-sonnet-4-6",
            "stream": false,
            "user": "shared-tenant-user-99",
            "tools": [{"type": "function", "function": {"name": "read_file", "parameters": {"type": "object"}}}],
            "messages": [
                {"role": "system", "content": "Workspace Beta."},
                {"role": "user", "content": "Analyze the queue wait timeout issue in detail."}
            ]
        });
        let chat_out_2 = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-chat-generic-2"),
                endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
                method: "POST".to_owned(),
                path: "/v1/chat/completions".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(serde_json::to_vec(&chat_body_2).unwrap()),
                api_key: sample_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            }),
        )
        .await
        .expect("second workspace with same body.user must not block")
        .expect("second workspace must succeed");
        assert!(matches!(chat_out_2, UnifiedExecutionOutcome::Immediate(_)));

        // Drop generic stream client -> immediate lease release via `tx.closed()`.
        drop(chat_stream.body_rx);
        wait_until_zero_leases(&engine, 500).await;
        assert_eq!(engine.health().active_session_gates, 0);

        // 6b. Explicit `x-session-id` on generic OpenAI Chat -> Anthropic stream holds SessionGate
        //     and releases BOTH lease & SessionGate immediately when client disconnects.
        let mut explicit_hdrs = HeaderMap::new();
        explicit_hdrs.insert(
            "x-session-id",
            HeaderValue::from_static("explicit-generic-chat-sid-1"),
        );
        let chat_out_explicit = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-chat-generic-explicit"),
                endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
                method: "POST".to_owned(),
                path: "/v1/chat/completions".to_owned(),
                headers: explicit_hdrs,
                raw_body: Bytes::from(serde_json::to_vec(&chat_body).unwrap()),
                api_key: sample_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(mut explicit_stream) = chat_out_explicit else {
            panic!("expected generic explicit stream");
        };
        let _ = explicit_stream.body_rx.recv().await.unwrap();
        assert_eq!(engine.health().active_leases, 1);
        assert_eq!(engine.health().active_session_gates, 1);
        drop(explicit_stream.body_rx);
        wait_until_zero_leases(&engine, 500).await;
        assert_eq!(engine.health().active_session_gates, 0);

        drop(stream_txs);
        server.abort();
    }

    #[tokio::test]
    async fn gemini_tool_continuation_folds_local_drains_across_all_4_protocols_and_3_meta_shapes()
    {
        #[derive(Clone)]
        struct MockGemReply {
            headers: Vec<(&'static str, String)>,
            sse_body: String,
        }

        #[derive(Debug)]
        struct CapturedGemReq {
            conv_header: Option<String>,
            ephemeral_header: Option<String>,
            envelope_conv_id: Option<String>,
        }

        let scripted = Arc::new(Mutex::new(std::collections::VecDeque::<MockGemReply>::new()));
        let captured = Arc::new(Mutex::new(Vec::<CapturedGemReq>::new()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_scripted = Arc::clone(&scripted);
        let srv_captured = Arc::clone(&captured);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let scripted = Arc::clone(&srv_scripted);
                let captured = Arc::clone(&srv_captured);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let scripted = Arc::clone(&scripted);
                        let captured = Arc::clone(&captured);
                        async move {
                            let conv_header = req
                                .headers()
                                .get("x-craggemini-conversation-id")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned);
                            let ephemeral_header = req
                                .headers()
                                .get("x-craggemini-session-ephemeral")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned);
                            let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
                            let envelope_conv_id =
                                serde_json::from_slice::<serde_json::Value>(&body_bytes)
                                    .ok()
                                    .and_then(|v| {
                                        v.get("conversation_id")
                                            .and_then(serde_json::Value::as_str)
                                            .map(str::to_owned)
                                    });
                            captured.lock().unwrap().push(CapturedGemReq {
                                conv_header,
                                ephemeral_header,
                                envelope_conv_id,
                            });

                            let reply = scripted
                                .lock()
                                .unwrap()
                                .pop_front()
                                .expect("missing scripted Gemini mock reply");
                            let mut builder = Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream");
                            for (k, v) in reply.headers {
                                builder = builder.header(k, v);
                            }
                            Ok::<_, Infallible>(
                                builder
                                    .body(http_body_util::Full::new(Bytes::from(reply.sse_body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let make_gem_node = |id: &'static str, weight: u16| BackendNodeConfig {
            node_key: CompactString::from(format!("gemini_env:{id}")),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::const_new(id),
            provider: Provider::Google,
            protocol: None,
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: weight,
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
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-cont"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![make_gem_node("gem-a", 10)],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("gemini_env:gem-a"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("gem-a"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(10),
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
            ..Default::default()
        });

        let mut fleet = MockFleetStore::default();
        fleet.vms.insert(
            "gem-a".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("gem-a"),
                node_key: CompactString::const_new("gemini_env:gem-a"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("gem-a")),
                proxy_url: Some(format!("http://{addr}")),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let auth_store = Arc::new(MockAuthStore::default());
        let log_sink = Arc::new(MockLogSink::default());
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::clone(&auth_store) as Arc<dyn AuthStore>,
            Arc::clone(&fleet_arc),
            Arc::clone(&log_sink) as Arc<dyn LogSink>,
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig {
                delivery_mode: SseMode::Realtime,
                stream_channel_capacity: 16,
                max_accounts_per_request: 1,
                max_same_account_retries: 0,
                ..Default::default()
            },
        );

        let gem_api_key = || ApiKeyAuthRecord {
            id: CompactString::const_new("ak_gem_cont"),
            owner_id: Some(CompactString::const_new("user_1")),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
            quota_requests: 100,
            rate_multiplier: 1.0,
            ..Default::default()
        };

        // --- 1. Anthropic stream: Turn 1 (parent) -> Turn 2 (header drain) -> Turn 3 (chained craggeminiMeta drain) -> Turn 4 (final normal answer) ---
        scripted.lock().unwrap().push_back(MockGemReply {
            headers: vec![],
            sse_body: concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_a1\",\"name\":\"read_file\",\"args\":{\"path\":\"a.rs\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":120,\"candidatesTokenCount\":30,\"totalTokenCount\":150},\"modelVersion\":\"gemini-3-pro\"}\n\n",
                "event: kin_provider_result\n",
                "data: {\"conversation_id\":\"conv_anth_1\",\"awaiting_tool_results\":true,\"usage\":{\"input_tokens\":120,\"output_tokens\":30}}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        });
        scripted.lock().unwrap().push_back(MockGemReply {
            headers: vec![(
                "x-kin-provider-result",
                r#"{"conversation_id":"conv_anth_1","awaiting_tool_results":true,"local_tool_drain":true}"#.to_owned(),
            )],
            sse_body: concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_a2\",\"name\":\"run_cmd\",\"args\":{\"cmd\":\"ls\"}}}]},\"finishReason\":\"STOP\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        });
        scripted.lock().unwrap().push_back(MockGemReply {
            headers: vec![],
            sse_body: concat!(
                "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_a3\",\"name\":\"write_file\",\"args\":{\"path\":\"b.rs\"}}}]},\"finishReason\":\"STOP\"}]},\"craggeminiMeta\":{\"conversation_id\":\"conv_anth_1\",\"awaiting_tool_results\":true,\"local_tool_drain\":true}}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        });
        scripted.lock().unwrap().push_back(MockGemReply {
            headers: vec![],
            sse_body: concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"All done.\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":200,\"candidatesTokenCount\":40,\"totalTokenCount\":240},\"modelVersion\":\"gemini-3-pro\"}\n\n",
                "event: kin_provider_result\n",
                "data: {\"conversation_id\":\"conv_anth_1\",\"awaiting_tool_results\":false}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        });

        let anth_tools = serde_json::json!([
            {"name": "read_file", "input_schema": {"type": "object"}},
            {"name": "run_cmd", "input_schema": {"type": "object"}},
            {"name": "write_file", "input_schema": {"type": "object"}}
        ]);
        // Turn 1
        let out1 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-anth-1"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&serde_json::json!({
                        "model": "gemini-3-pro",
                        "stream": true,
                        "max_tokens": 128,
                        "tools": anth_tools,
                        "messages": [{"role": "user", "content": "Inspect project"}]
                    }))
                    .unwrap(),
                ),
                api_key: gem_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(s1) = out1 else {
            panic!("expected stream");
        };
        assert!(s1.headers.get("x-vm2api-local-tool-drain").is_none());
        let _ = collect_rx_bytes(s1.body_rx).await;
        wait_until_zero_leases(&engine, 500).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(log_sink.usage.lock().unwrap().len(), 1);
        assert_eq!(log_sink.attempts.lock().unwrap().len(), 1);
        assert_eq!(auth_store.deltas.lock().unwrap().len(), 1);
        assert_eq!(log_sink.merges.lock().unwrap().len(), 0);

        // Turn 2 (header-based local_tool_drain, stateless caller)
        let out2 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-anth-2"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&serde_json::json!({
                        "model": "gemini-3-pro",
                        "stream": true,
                        "max_tokens": 128,
                        "tools": anth_tools,
                        "messages": [
                            {"role": "user", "content": "Inspect project"},
                            {"role": "assistant", "content": [{"type": "tool_use", "id": "call_a1", "name": "read_file", "input": {"path": "a.rs"}}]},
                            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_a1", "content": "ok"}]}
                        ]
                    }))
                    .unwrap(),
                ),
                api_key: gem_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(s2) = out2 else {
            panic!("expected stream");
        };
        assert_eq!(
            s2.headers
                .get("x-vm2api-local-tool-drain")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        let _ = collect_rx_bytes(s2.body_rx).await;
        wait_until_zero_leases(&engine, 500).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        {
            let caps = captured.lock().unwrap();
            assert_eq!(caps[1].conv_header.as_deref(), Some("conv_anth_1"));
            assert_eq!(caps[1].envelope_conv_id.as_deref(), Some("conv_anth_1"));
            assert!(caps[1].ephemeral_header.is_none());
        }
        assert_eq!(log_sink.usage.lock().unwrap().len(), 1);
        assert_eq!(log_sink.attempts.lock().unwrap().len(), 1);
        assert_eq!(auth_store.deltas.lock().unwrap().len(), 1);
        assert!(log_sink.inflight.lock().unwrap().is_empty());
        {
            let merges = log_sink.merges.lock().unwrap();
            assert_eq!(merges.len(), 1);
            assert_eq!(merges[0].0, "req-anth-1");
            assert_eq!(merges[0].2.request_id, "req-anth-2");
            assert_eq!(merges[0].2.conversation_id.as_deref(), Some("conv_anth_1"));
            assert_eq!(merges[0].2.tools, vec!["run_cmd".to_owned()]);
        }

        // Turn 3 (chained craggeminiMeta drain MUST fold into root parent `req-anth-1`)
        let out3 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-anth-3"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&serde_json::json!({
                        "model": "gemini-3-pro",
                        "stream": true,
                        "max_tokens": 128,
                        "tools": anth_tools,
                        "messages": [
                            {"role": "user", "content": "Inspect project"},
                            {"role": "assistant", "content": [{"type": "tool_use", "id": "call_a2", "name": "run_cmd", "input": {"cmd": "ls"}}]},
                            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_a2", "content": "a.rs"}]}
                        ]
                    }))
                    .unwrap(),
                ),
                api_key: gem_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(s3) = out3 else {
            panic!("expected stream");
        };
        assert_eq!(
            s3.headers
                .get("x-vm2api-local-tool-drain")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        let _ = collect_rx_bytes(s3.body_rx).await;
        wait_until_zero_leases(&engine, 500).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(log_sink.usage.lock().unwrap().len(), 1);
        assert_eq!(auth_store.deltas.lock().unwrap().len(), 1);
        {
            let merges = log_sink.merges.lock().unwrap();
            assert_eq!(merges.len(), 2);
            assert_eq!(merges[1].0, "req-anth-1");
            assert_eq!(merges[1].2.request_id, "req-anth-3");
            assert_eq!(merges[1].2.tools, vec!["write_file".to_owned()]);
        }

        // Turn 4 (final normal answer logs normally & clears continuation)
        let out4 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-anth-4"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&serde_json::json!({
                        "model": "gemini-3-pro",
                        "stream": true,
                        "max_tokens": 128,
                        "tools": anth_tools,
                        "messages": [
                            {"role": "user", "content": "Inspect project"},
                            {"role": "assistant", "content": [{"type": "tool_use", "id": "call_a3", "name": "write_file", "input": {"path": "b.rs"}}]},
                            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_a3", "content": "written"}]}
                        ]
                    }))
                    .unwrap(),
                ),
                api_key: gem_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(s4) = out4 else {
            panic!("expected stream");
        };
        let _ = collect_rx_bytes(s4.body_rx).await;
        wait_until_zero_leases(&engine, 500).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(log_sink.usage.lock().unwrap().len(), 2);
        assert_eq!(auth_store.deltas.lock().unwrap().len(), 2);
        assert!(
            runner
                .gemini_tool_continuations()
                .resolve_by_conv_id("conv_anth_1")
                .is_none()
        );

        // --- 2. OpenAI Chat (stream: false, non-streaming drain via SSE kin_provider_result) ---
        scripted.lock().unwrap().push_back(MockGemReply {
            headers: vec![],
            sse_body: concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_c1\",\"name\":\"get_weather\",\"args\":{\"city\":\"NYC\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":50,\"candidatesTokenCount\":15}}\n\n",
                "event: kin_provider_result\n",
                "data: {\"conversation_id\":\"conv_chat_1\",\"awaiting_tool_results\":true}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        });
        scripted.lock().unwrap().push_back(MockGemReply {
            headers: vec![],
            sse_body: concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_c2\",\"name\":\"get_time\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n",
                "event: kin_provider_result\n",
                "data: {\"conversation_id\":\"conv_chat_1\",\"awaiting_tool_results\":true,\"local_tool_drain\":true}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        });
        let chat_tools = serde_json::json!([
            {"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "get_time", "parameters": {"type": "object"}}}
        ]);
        let chat1 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-chat-1"),
                endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
                method: "POST".to_owned(),
                path: "/v1/chat/completions".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&serde_json::json!({
                        "model": "gemini-3-pro",
                        "stream": false,
                        "tools": chat_tools,
                        "messages": [{"role": "user", "content": "weather?"}]
                    }))
                    .unwrap(),
                ),
                api_key: gem_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        assert!(matches!(chat1, UnifiedExecutionOutcome::Immediate(_)));
        let chat2 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-chat-2"),
                endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
                method: "POST".to_owned(),
                path: "/v1/chat/completions".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&serde_json::json!({
                        "model": "gemini-3-pro",
                        "stream": false,
                        "tools": chat_tools,
                        "messages": [
                            {"role": "user", "content": "weather?"},
                            {"role": "assistant", "tool_calls": [{"id": "call_c1", "type": "function", "function": {"name": "get_weather", "arguments": "{}"}}]},
                            {"role": "tool", "tool_call_id": "call_c1", "content": "sunny"}
                        ]
                    }))
                    .unwrap(),
                ),
                api_key: gem_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(chat2_resp) = chat2 else {
            panic!("expected immediate response");
        };
        assert_eq!(
            chat2_resp
                .headers
                .get("x-vm2api-local-tool-drain")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        assert_eq!(log_sink.usage.lock().unwrap().len(), 3);
        assert_eq!(auth_store.deltas.lock().unwrap().len(), 3);
        {
            let merges = log_sink.merges.lock().unwrap();
            assert_eq!(merges.len(), 3);
            assert_eq!(merges[2].0, "req-chat-1");
            assert_eq!(merges[2].2.request_id, "req-chat-2");
            assert_eq!(merges[2].2.tools, vec!["get_time".to_owned()]);
        }

        // --- 3. OpenAI Responses (stream: true, function_call_output drain) ---
        scripted.lock().unwrap().push_back(MockGemReply {
            headers: vec![],
            sse_body: concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_r1\",\"name\":\"search_docs\",\"args\":{\"q\":\"rust\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":60,\"candidatesTokenCount\":12}}\n\n",
                "event: kin_provider_result\n",
                "data: {\"conversation_id\":\"conv_resp_1\",\"awaiting_tool_results\":true}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        });
        scripted.lock().unwrap().push_back(MockGemReply {
            headers: vec![(
                "x-kin-provider-result",
                r#"{"conversation_id":"conv_resp_1","awaiting_tool_results":true,"local_tool_drain":true}"#.to_owned(),
            )],
            sse_body: concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_r2\",\"name\":\"fetch_doc\",\"args\":{\"id\":1}}}]},\"finishReason\":\"STOP\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        });
        let resp_tools = serde_json::json!([
            {"type": "function", "name": "search_docs", "parameters": {"type": "object"}},
            {"type": "function", "name": "fetch_doc", "parameters": {"type": "object"}}
        ]);
        let r1 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-resp-1"),
                endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
                method: "POST".to_owned(),
                path: "/v1/responses".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&serde_json::json!({
                        "model": "gemini-3-pro",
                        "stream": true,
                        "tools": resp_tools,
                        "input": [{"role": "user", "content": "find docs"}]
                    }))
                    .unwrap(),
                ),
                api_key: gem_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(rs1) = r1 else {
            panic!("expected stream");
        };
        let _ = collect_rx_bytes(rs1.body_rx).await;
        wait_until_zero_leases(&engine, 500).await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        let r2 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-resp-2"),
                endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
                method: "POST".to_owned(),
                path: "/v1/responses".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&serde_json::json!({
                        "model": "gemini-3-pro",
                        "stream": true,
                        "tools": resp_tools,
                        "input": [
                            {"role": "user", "content": "find docs"},
                            {"type": "function_call", "call_id": "call_r1", "name": "search_docs", "arguments": "{\"q\":\"rust\"}"},
                            {"type": "function_call_output", "call_id": "call_r1", "output": "hit"}
                        ]
                    }))
                    .unwrap(),
                ),
                api_key: gem_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(rs2) = r2 else {
            panic!("expected stream");
        };
        assert_eq!(
            rs2.headers
                .get("x-vm2api-local-tool-drain")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        let _ = collect_rx_bytes(rs2.body_rx).await;
        wait_until_zero_leases(&engine, 500).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(log_sink.usage.lock().unwrap().len(), 4);
        {
            let merges = log_sink.merges.lock().unwrap();
            assert_eq!(merges.len(), 4);
            assert_eq!(merges[3].0, "req-resp-1");
            assert_eq!(merges[3].2.request_id, "req-resp-2");
            assert_eq!(merges[3].2.tools, vec!["fetch_doc".to_owned()]);
        }

        // --- 4. Gemini native (functionResponse WITHOUT explicit `id` -> `by_conv_id` fallback) ---
        scripted.lock().unwrap().push_back(MockGemReply {
            headers: vec![],
            sse_body: concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"lookup\",\"args\":{\"k\":\"v\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":70,\"candidatesTokenCount\":10}}\n\n",
                "event: kin_provider_result\n",
                "data: {\"awaiting_tool_results\":true}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        });
        scripted.lock().unwrap().push_back(MockGemReply {
            headers: vec![],
            sse_body: concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"lookup_next\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n",
                "event: kin_provider_result\n",
                "data: {\"awaiting_tool_results\":true}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        });
        let mut gem_hdrs = HeaderMap::new();
        gem_hdrs.insert("x-session-id", HeaderValue::from_static("sess-gem-conv-1"));
        let g1 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-gem-1"),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse"
                        .to_owned(),
                },
                method: "POST".to_owned(),
                path: "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse".to_owned(),
                headers: gem_hdrs.clone(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&serde_json::json!({
                        "tools": [{"functionDeclarations": [
                            {"name": "lookup", "parameters": {"type": "object"}},
                            {"name": "lookup_next", "parameters": {"type": "object"}}
                        ]}],
                        "contents": [{"role": "user", "parts": [{"text": "lookup key"}]}]
                    }))
                    .unwrap(),
                ),
                api_key: gem_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(gs1) = g1 else {
            panic!("expected stream");
        };
        let _ = collect_rx_bytes(gs1.body_rx).await;
        wait_until_zero_leases(&engine, 500).await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        let g2 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-gem-2"),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse"
                        .to_owned(),
                },
                method: "POST".to_owned(),
                path: "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse".to_owned(),
                headers: gem_hdrs,
                raw_body: Bytes::from(
                    serde_json::to_vec(&serde_json::json!({
                        "tools": [{"functionDeclarations": [
                            {"name": "lookup", "parameters": {"type": "object"}},
                            {"name": "lookup_next", "parameters": {"type": "object"}}
                        ]}],
                        "contents": [
                            {"role": "user", "parts": [{"text": "lookup key"}]},
                            {"role": "model", "parts": [{"functionCall": {"name": "lookup", "args": {"k": "v"}}}]},
                            {"role": "user", "parts": [{"functionResponse": {"name": "lookup", "response": {"result": "42"}}}]}
                        ]
                    }))
                    .unwrap(),
                ),
                api_key: gem_api_key(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(gs2) = g2 else {
            panic!("expected stream");
        };
        let _ = collect_rx_bytes(gs2.body_rx).await;
        wait_until_zero_leases(&engine, 500).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(log_sink.usage.lock().unwrap().len(), 5);
        {
            let merges = log_sink.merges.lock().unwrap();
            assert_eq!(merges.len(), 5);
            assert_eq!(merges[4].0, "req-gem-1");
            assert_eq!(merges[4].2.request_id, "req-gem-2");
            assert_eq!(merges[4].2.tools, vec!["lookup_next".to_owned()]);
        }

        server.abort();
    }

    #[tokio::test]
    async fn gemini_tool_continuation_negative_guards_never_false_fold() {
        let scripted = Arc::new(Mutex::new(std::collections::VecDeque::<String>::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_scripted = Arc::clone(&scripted);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let scripted = Arc::clone(&srv_scripted);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |_req: Request<Incoming>| {
                        let scripted = Arc::clone(&scripted);
                        async move {
                            let body = scripted.lock().unwrap().pop_front().unwrap();
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(http_body_util::Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-neg"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:gem-neg"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("gem-neg"),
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
                        node_key: CompactString::const_new("gemini_env:gem-neg"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("gem-neg"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(10),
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
            ..Default::default()
        });
        let mut fleet = MockFleetStore::default();
        fleet.vms.insert(
            "gem-neg".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("gem-neg"),
                node_key: CompactString::const_new("gemini_env:gem-neg"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("gem-neg")),
                proxy_url: Some(format!("http://{addr}")),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let log_sink = Arc::new(MockLogSink::default());
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::clone(&log_sink) as Arc<dyn LogSink>,
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig {
                delivery_mode: SseMode::Realtime,
                max_accounts_per_request: 1,
                max_same_account_retries: 0,
                ..Default::default()
            },
        );
        let api_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_neg"),
            owner_id: Some(CompactString::const_new("user_1")),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
            rate_multiplier: 1.0,
            ..Default::default()
        };

        let seed_binding = |call_id: &str, acct: &str| {
            runner.gemini_tool_continuations().record(
                acct,
                "conv_neg_1",
                Some("sess_neg"),
                "req-parent-neg",
                &[gateway_platform::gemini_native::GeminiObservedToolCall {
                    call_id: call_id.to_owned(),
                    raw_call_id: Some(call_id.to_owned()),
                    name: "read_file".to_owned(),
                }],
                &[],
            );
        };
        let run_tool_result_turn = |req_id: &'static str, call_id: &'static str| {
            let runner = &runner;
            let api_key = api_key.clone();
            async move {
                let body = serde_json::json!({
                    "model": "gemini-3-pro",
                    "stream": false,
                    "max_tokens": 128,
                    "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
                    "messages": [
                        {"role": "user", "content": "hi"},
                        {"role": "assistant", "content": [{"type": "tool_use", "id": call_id, "name": "read_file", "input": {}}]},
                        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": call_id, "content": "ok"}]}
                    ]
                });
                runner
                    .execute_unified(UnifiedRequestContext {
                        request_id: CompactString::const_new(req_id),
                        endpoint_kind: InboundEndpointKind::AnthropicMessages,
                        method: "POST".to_owned(),
                        path: "/v1/messages".to_owned(),
                        headers: HeaderMap::new(),
                        raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
                        api_key,
                        client_ip: None,
                        device_id: None,
                        enabled_platforms: EnabledTargetPlatforms::all(),
                    })
                    .await
                    .unwrap()
            }
        };

        // 1. Non-zero tokens -> MUST NOT fold
        seed_binding("call_neg_tok", "gem-neg");
        scripted.lock().unwrap().push_back(
            concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_next_1\",\"name\":\"read_file\",\"args\":{}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":5}}\n\n",
                "event: kin_provider_result\n",
                "data: {\"conversation_id\":\"conv_neg_1\",\"awaiting_tool_results\":true,\"local_tool_drain\":true}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        );
        let _ = run_tool_result_turn("req-neg-tok", "call_neg_tok").await;

        // 2. Native `modelVersion` WITHOUT explicit `local_tool_drain: true` (#2435) -> MUST NOT fold
        seed_binding("call_neg_mv", "gem-neg");
        scripted.lock().unwrap().push_back(
            concat!(
                "data: {\"modelVersion\":\"gemini-3-pro-preview\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_next_2\",\"name\":\"read_file\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n",
                "event: kin_provider_result\n",
                "data: {\"conversation_id\":\"conv_neg_1\",\"awaiting_tool_results\":true}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        );
        let _ = run_tool_result_turn("req-neg-mv", "call_neg_mv").await;

        // 3. Account mismatch (`other-acct` vs `gem-neg`) -> MUST NOT fold
        seed_binding("call_neg_acct", "other-acct");
        scripted.lock().unwrap().push_back(
            concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_next_3\",\"name\":\"read_file\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n",
                "event: kin_provider_result\n",
                "data: {\"conversation_id\":\"conv_neg_1\",\"awaiting_tool_results\":true,\"local_tool_drain\":true}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        );
        let _ = run_tool_result_turn("req-neg-acct", "call_neg_acct").await;

        // 4. `awaiting_tool_results: false` -> MUST NOT fold
        seed_binding("call_neg_await", "gem-neg");
        scripted.lock().unwrap().push_back(
            concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_next_4\",\"name\":\"read_file\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n",
                "event: kin_provider_result\n",
                "data: {\"conversation_id\":\"conv_neg_1\",\"awaiting_tool_results\":false,\"local_tool_drain\":true}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        );
        let _ = run_tool_result_turn("req-neg-await", "call_neg_await").await;

        // 5. No tool calls emitted -> MUST NOT fold
        seed_binding("call_neg_notool", "gem-neg");
        scripted.lock().unwrap().push_back(
            concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"plain text\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                "event: kin_provider_result\n",
                "data: {\"conversation_id\":\"conv_neg_1\",\"awaiting_tool_results\":true,\"local_tool_drain\":true}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        );
        let _ = run_tool_result_turn("req-neg-notool", "call_neg_notool").await;

        assert_eq!(
            log_sink.merges.lock().unwrap().len(),
            0,
            "none of the 5 negative counterexamples may fold into parent"
        );
        assert_eq!(
            log_sink.usage.lock().unwrap().len(),
            5,
            "all 5 negative counterexamples must emit standalone usage_logs rows"
        );

        server.abort();
    }

    #[tokio::test]
    async fn gemini_idless_multi_tool_continuation_restores_upstream_call_ids_end_to_end() {
        let scripted = Arc::new(Mutex::new(std::collections::VecDeque::<String>::new()));
        let captured_bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_scripted = Arc::clone(&scripted);
        let srv_captured = Arc::clone(&captured_bodies);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let scripted = Arc::clone(&srv_scripted);
                let captured = Arc::clone(&srv_captured);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let scripted = Arc::clone(&scripted);
                        let captured = Arc::clone(&captured);
                        async move {
                            let req_bytes = http_body_util::BodyExt::collect(req.into_body())
                                .await
                                .unwrap()
                                .to_bytes();
                            let req_json: serde_json::Value =
                                serde_json::from_slice(&req_bytes).unwrap();
                            captured.lock().unwrap().push(req_json);
                            let body = scripted.lock().unwrap().pop_front().unwrap();
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(http_body_util::Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-idless"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:gem-idless"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("gem-idless"),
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
                        node_key: CompactString::const_new("gemini_env:gem-idless"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("gem-idless"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(10),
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
            ..Default::default()
        });
        let mut fleet = MockFleetStore::default();
        fleet.vms.insert(
            "gem-idless".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("gem-idless"),
                node_key: CompactString::const_new("gemini_env:gem-idless"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("gem-idless")),
                proxy_url: Some(format!("http://{addr}")),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()) as Arc<dyn LogSink>,
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig {
                delivery_mode: SseMode::Realtime,
                max_accounts_per_request: 1,
                max_same_account_retries: 0,
                ..Default::default()
            },
        );
        let api_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_idless"),
            owner_id: Some(CompactString::const_new("user_idless")),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
            rate_multiplier: 1.0,
            ..Default::default()
        };
        let tools_json = serde_json::json!([{
            "functionDeclarations": [
                {"name": "Read", "parameters": {"type": "object"}},
                {"name": "Glob", "parameters": {"type": "object"}},
                {"name": "Bash", "parameters": {"type": "object"}}
            ]
        }]);
        let make_headers = || {
            let mut h = HeaderMap::new();
            h.insert("user-agent", HeaderValue::from_static("Go-http-client/1.1"));
            h
        };

        // Turn 1: initial user prompt -> CRAGGemini emits 2 parallel functionCalls (`Read`, `Glob`).
        scripted.lock().unwrap().push_back(
            concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[",
                "{\"functionCall\":{\"id\":\"call_1092aadf21cd4e9491fb8cbc421d553b\",\"name\":\"mcp__ext__Read\",\"args\":{\"path\":\"a.rs\"}}},",
                "{\"functionCall\":{\"id\":\"call_4cfdd45d577946c6863f9a8f487d6494\",\"name\":\"mcp__ext__Glob\",\"args\":{\"pattern\":\"*.rs\"}}}",
                "]},\"finishReason\":\"STOP\"}]}\n\n",
                "event: kin_provider_result\n",
                "data: {\"awaiting_tool_results\":true}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        );
        let t1 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-idless-1"),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
                        .to_owned(),
                },
                method: "POST".to_owned(),
                path: "/v1beta/models/gemini-4-carbon:streamGenerateContent".to_owned(),
                headers: make_headers(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&serde_json::json!({
                        "tools": tools_json,
                        "contents": [
                            {"role": "user", "parts": [{"text": "inspect repository files"}]}
                        ]
                    }))
                    .unwrap(),
                ),
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(s1) = t1 else {
            panic!("expected stream for turn 1");
        };
        let _ = collect_rx_bytes(s1.body_rx).await;
        wait_until_zero_leases(&engine, 500).await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Turn 2: New API Go client omits BOTH `functionCall.id` and `functionResponse.id` AND
        // returns results in REVERSED order (`Glob`, `Read`). CRAGGemini then emits 3x `Read` + 1x `Bash`.
        scripted.lock().unwrap().push_back(
            concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[",
                "{\"functionCall\":{\"id\":\"call_r1_111111111111111111111111111111\",\"name\":\"mcp__ext__Read\",\"args\":{\"path\":\"1.rs\"}}},",
                "{\"functionCall\":{\"id\":\"call_r2_222222222222222222222222222222\",\"name\":\"mcp__ext__Read\",\"args\":{\"path\":\"2.rs\"}}},",
                "{\"functionCall\":{\"id\":\"call_r3_333333333333333333333333333333\",\"name\":\"mcp__ext__Read\",\"args\":{\"path\":\"3.rs\"}}},",
                "{\"functionCall\":{\"id\":\"call_b1_444444444444444444444444444444\",\"name\":\"mcp__ext__Bash\",\"args\":{\"cmd\":\"ls\"}}}",
                "]},\"finishReason\":\"STOP\"}]}\n\n",
                "event: kin_provider_result\n",
                "data: {\"awaiting_tool_results\":true}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        );
        let t2 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-idless-2"),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
                        .to_owned(),
                },
                method: "POST".to_owned(),
                path: "/v1beta/models/gemini-4-carbon:streamGenerateContent".to_owned(),
                headers: make_headers(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&serde_json::json!({
                        "tools": tools_json,
                        "contents": [
                            {"role": "user", "parts": [{"text": "inspect repository files"}]},
                            {"role": "model", "parts": [
                                {"functionCall": {"name": "Read", "args": {"path": "a.rs"}}},
                                {"functionCall": {"name": "Glob", "args": {"pattern": "*.rs"}}}
                            ]},
                            {"role": "user", "parts": [
                                {"functionResponse": {"name": "Glob", "response": {"result": "a.rs,b.rs"}}},
                                {"functionResponse": {"name": "Read", "response": {"result": "fn main(){}"}}}
                            ]}
                        ]
                    }))
                    .unwrap(),
                ),
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(s2) = t2 else {
            panic!("expected stream for turn 2");
        };
        let _ = collect_rx_bytes(s2.body_rx).await;
        wait_until_zero_leases(&engine, 500).await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Turn 3: Multi-turn history with duplicate same-name batch (3x `Read` + 1x `Bash`)
        // returned reordered (`Bash`, `Read`, `Read`, `Read`), all id-less.
        scripted.lock().unwrap().push_back(
            concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"done\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                "event: kin_provider_result\n",
                "data: {\"awaiting_tool_results\":false}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        );
        let t3 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-idless-3"),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
                        .to_owned(),
                },
                method: "POST".to_owned(),
                path: "/v1beta/models/gemini-4-carbon:streamGenerateContent".to_owned(),
                headers: make_headers(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&serde_json::json!({
                        "tools": tools_json,
                        "contents": [
                            {"role": "user", "parts": [{"text": "inspect repository files"}]},
                            {"role": "model", "parts": [
                                {"functionCall": {"name": "Read", "args": {"path": "a.rs"}}},
                                {"functionCall": {"name": "Glob", "args": {"pattern": "*.rs"}}}
                            ]},
                            {"role": "user", "parts": [
                                {"functionResponse": {"name": "Glob", "response": {"result": "a.rs,b.rs"}}},
                                {"functionResponse": {"name": "Read", "response": {"result": "fn main(){}"}}}
                            ]},
                            {"role": "model", "parts": [
                                {"functionCall": {"name": "Read", "args": {"path": "1.rs"}}},
                                {"functionCall": {"name": "Read", "args": {"path": "2.rs"}}},
                                {"functionCall": {"name": "Read", "args": {"path": "3.rs"}}},
                                {"functionCall": {"name": "Bash", "args": {"cmd": "ls"}}}
                            ]},
                            {"role": "user", "parts": [
                                {"functionResponse": {"name": "Bash", "response": {"result": "1.rs 2.rs 3.rs"}}},
                                {"functionResponse": {"name": "Read", "response": {"result": "content-1"}}},
                                {"functionResponse": {"name": "Read", "response": {"result": "content-2"}}},
                                {"functionResponse": {"name": "Read", "response": {"result": "content-3"}}}
                            ]}
                        ]
                    }))
                    .unwrap(),
                ),
                api_key,
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(s3) = t3 else {
            panic!("expected stream for turn 3");
        };
        let _ = collect_rx_bytes(s3.body_rx).await;
        wait_until_zero_leases(&engine, 500).await;

        let bodies = captured_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 3);

        fn extract_contents(v: &serde_json::Value) -> &[serde_json::Value] {
            v.get("body")
                .unwrap_or(v)
                .get("contents")
                .and_then(serde_json::Value::as_array)
                .expect("captured CRAGGemini request must carry contents array")
        }

        // Verify Turn 2 outbound restored exact upstream IDs onto reversed `Glob`, `Read` results.
        let t2_contents = extract_contents(&bodies[1]);
        let t2_model_parts = t2_contents[1]["parts"].as_array().unwrap();
        assert_eq!(
            t2_model_parts[0]["functionCall"]["id"].as_str(),
            Some("call_1092aadf21cd4e9491fb8cbc421d553b")
        );
        assert_eq!(
            t2_model_parts[1]["functionCall"]["id"].as_str(),
            Some("call_4cfdd45d577946c6863f9a8f487d6494")
        );
        let t2_user_parts = t2_contents[2]["parts"].as_array().unwrap();
        assert_eq!(
            t2_user_parts[0]["functionResponse"]["id"].as_str(),
            Some("call_4cfdd45d577946c6863f9a8f487d6494")
        );
        assert_eq!(
            t2_user_parts[1]["functionResponse"]["id"].as_str(),
            Some("call_1092aadf21cd4e9491fb8cbc421d553b")
        );

        // Verify Turn 3 outbound left Turn 1 history untouched (no id) and restored Turn 2's
        // duplicate same-name batch `[3x Read + 1x Bash]` accurately across reordered responses.
        let t3_contents = extract_contents(&bodies[2]);
        let t3_old_model = t3_contents[1]["parts"].as_array().unwrap();
        assert!(t3_old_model[0]["functionCall"].get("id").is_none());
        assert!(t3_old_model[1]["functionCall"].get("id").is_none());

        let t3_last_model = t3_contents[3]["parts"].as_array().unwrap();
        let restored_fc_ids: Vec<Option<&str>> = t3_last_model
            .iter()
            .map(|p| {
                p["functionCall"]
                    .get("id")
                    .and_then(serde_json::Value::as_str)
            })
            .collect();
        assert_eq!(
            restored_fc_ids,
            vec![
                Some("call_r1_111111111111111111111111111111"),
                Some("call_r2_222222222222222222222222222222"),
                Some("call_r3_333333333333333333333333333333"),
                Some("call_b1_444444444444444444444444444444"),
            ]
        );
        let t3_last_user = t3_contents[4]["parts"].as_array().unwrap();
        let restored_fr_ids: Vec<Option<&str>> = t3_last_user
            .iter()
            .map(|p| {
                p["functionResponse"]
                    .get("id")
                    .and_then(serde_json::Value::as_str)
            })
            .collect();
        assert_eq!(
            restored_fr_ids,
            vec![
                Some("call_b1_444444444444444444444444444444"),
                Some("call_r1_111111111111111111111111111111"),
                Some("call_r2_222222222222222222222222222222"),
                Some("call_r3_333333333333333333333333333333"),
            ]
        );

        server.abort();
    }

    #[tokio::test]
    async fn gemini_idless_continuation_call_id_restore_negative_guards() {
        let scripted = Arc::new(Mutex::new(std::collections::VecDeque::<String>::new()));
        let captured_bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_scripted = Arc::clone(&scripted);
        let srv_captured = Arc::clone(&captured_bodies);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let scripted = Arc::clone(&srv_scripted);
                let captured = Arc::clone(&srv_captured);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let scripted = Arc::clone(&scripted);
                        let captured = Arc::clone(&captured);
                        async move {
                            let req_bytes = http_body_util::BodyExt::collect(req.into_body())
                                .await
                                .unwrap()
                                .to_bytes();
                            let req_json: serde_json::Value =
                                serde_json::from_slice(&req_bytes).unwrap();
                            captured.lock().unwrap().push(req_json);
                            let body = scripted.lock().unwrap().pop_front().unwrap();
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(http_body_util::Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-idless-neg"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:gem-idless-neg"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("gem-idless-neg"),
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
                        node_key: CompactString::const_new("gemini_env:gem-idless-neg"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("gem-idless-neg"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(10),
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
            ..Default::default()
        });
        let mut fleet = MockFleetStore::default();
        fleet.vms.insert(
            "gem-idless-neg".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("gem-idless-neg"),
                node_key: CompactString::const_new("gemini_env:gem-idless-neg"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("gem-idless-neg")),
                proxy_url: Some(format!("http://{addr}")),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()) as Arc<dyn LogSink>,
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig {
                delivery_mode: SseMode::Realtime,
                max_accounts_per_request: 1,
                max_same_account_retries: 0,
                ..Default::default()
            },
        );
        let api_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_idless_neg"),
            owner_id: Some(CompactString::const_new("user_idless_neg")),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
            rate_multiplier: 1.0,
            ..Default::default()
        };
        let tools_json = serde_json::json!([{
            "functionDeclarations": [
                {"name": "Read", "parameters": {"type": "object"}},
                {"name": "Glob", "parameters": {"type": "object"}},
                {"name": "Write", "parameters": {"type": "object"}}
            ]
        }]);

        let run_case = |req_id: &'static str, contents: serde_json::Value| {
            let runner = &runner;
            let engine = &engine;
            let scripted = &scripted;
            let api_key = api_key.clone();
            let tools_json = tools_json.clone();
            async move {
                // Seed Turn 1 via real `execute_unified` so `by_conv_id` holds exact pending `[Read, Glob]`.
                scripted.lock().unwrap().push_back(
                    concat!(
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[",
                        "{\"functionCall\":{\"id\":\"call_p1_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"name\":\"mcp__ext__Read\",\"args\":{}}},",
                        "{\"functionCall\":{\"id\":\"call_p2_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\",\"name\":\"mcp__ext__Glob\",\"args\":{}}}",
                        "]},\"finishReason\":\"STOP\"}]}\n\n",
                        "event: kin_provider_result\n",
                        "data: {\"awaiting_tool_results\":true}\n\n",
                        "data: [DONE]\n\n"
                    )
                    .to_owned(),
                );
                let seed_out = runner
                    .execute_unified(UnifiedRequestContext {
                        request_id: CompactString::from(format!("{req_id}-seed")),
                        endpoint_kind: InboundEndpointKind::Gemini {
                            path_and_query:
                                "/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
                                    .to_owned(),
                        },
                        method: "POST".to_owned(),
                        path: "/v1beta/models/gemini-4-carbon:streamGenerateContent".to_owned(),
                        headers: HeaderMap::new(),
                        raw_body: Bytes::from(
                            serde_json::to_vec(&serde_json::json!({
                                "tools": tools_json,
                                "contents": [{"role": "user", "parts": [{"text": req_id}]}]
                            }))
                            .unwrap(),
                        ),
                        api_key: api_key.clone(),
                        client_ip: None,
                        device_id: None,
                        enabled_platforms: EnabledTargetPlatforms::all(),
                    })
                    .await
                    .unwrap();
                if let UnifiedExecutionOutcome::Stream(s) = seed_out {
                    let _ = collect_rx_bytes(s.body_rx).await;
                }
                wait_until_zero_leases(engine, 500).await;
                tokio::time::sleep(Duration::from_millis(15)).await;

                scripted.lock().unwrap().push_back(
                    concat!(
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                        "event: kin_provider_result\n",
                        "data: {\"awaiting_tool_results\":false}\n\n",
                        "data: [DONE]\n\n"
                    )
                    .to_owned(),
                );
                let out = runner
                    .execute_unified(UnifiedRequestContext {
                        request_id: CompactString::const_new(req_id),
                        endpoint_kind: InboundEndpointKind::Gemini {
                            path_and_query:
                                "/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
                                    .to_owned(),
                        },
                        method: "POST".to_owned(),
                        path: "/v1beta/models/gemini-4-carbon:streamGenerateContent".to_owned(),
                        headers: HeaderMap::new(),
                        raw_body: Bytes::from(
                            serde_json::to_vec(&serde_json::json!({
                                "tools": tools_json,
                                "contents": contents
                            }))
                            .unwrap(),
                        ),
                        api_key,
                        client_ip: None,
                        device_id: None,
                        enabled_platforms: EnabledTargetPlatforms::all(),
                    })
                    .await
                    .unwrap();
                if let UnifiedExecutionOutcome::Stream(s) = out {
                    let _ = collect_rx_bytes(s.body_rx).await;
                }
                wait_until_zero_leases(engine, 500).await;
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        };

        // Counterexample 1: partial-ID malformed batch (`id` present on one result, omitted on the other)
        run_case(
            "neg-partial-id",
            serde_json::json!([
                {"role": "user", "parts": [{"text": "neg-partial-id"}]},
                {"role": "model", "parts": [
                    {"functionCall": {"id": "call_p1_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "name": "Read", "args": {}}},
                    {"functionCall": {"name": "Glob", "args": {}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "call_p1_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "name": "Read", "response": {"result": "a"}}},
                    {"functionResponse": {"name": "Glob", "response": {"result": "b"}}}
                ]}
            ]),
        )
        .await;

        // Counterexample 2: incomplete batch (only 1 functionResponse for 2 pending tools;
        // `flush_unpaired_calls` synthesizes the 2nd ToolResult, raw count guard must reject restore)
        run_case(
            "neg-incomplete",
            serde_json::json!([
                {"role": "user", "parts": [{"text": "neg-incomplete"}]},
                {"role": "model", "parts": [
                    {"functionCall": {"name": "Read", "args": {}}},
                    {"functionCall": {"name": "Glob", "args": {}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "Read", "response": {"result": "only-one"}}}
                ]}
            ]),
        )
        .await;

        // Counterexample 3: mismatched tool name (`Write` instead of `Glob`)
        run_case(
            "neg-wrong-name",
            serde_json::json!([
                {"role": "user", "parts": [{"text": "neg-wrong-name"}]},
                {"role": "model", "parts": [
                    {"functionCall": {"name": "Read", "args": {}}},
                    {"functionCall": {"name": "Write", "args": {}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "Read", "response": {"result": "a"}}},
                    {"functionResponse": {"name": "Write", "response": {"result": "b"}}}
                ]}
            ]),
        )
        .await;

        // Counterexample 4: explicit distinct IDs already provided -> never overwritten
        run_case(
            "neg-explicit-ids",
            serde_json::json!([
                {"role": "user", "parts": [{"text": "neg-explicit-ids"}]},
                {"role": "model", "parts": [
                    {"functionCall": {"id": "call_custom_11111111", "name": "Read", "args": {}}},
                    {"functionCall": {"id": "call_custom_22222222", "name": "Glob", "args": {}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "call_custom_11111111", "name": "Read", "response": {"result": "a"}}},
                    {"functionResponse": {"id": "call_custom_22222222", "name": "Glob", "response": {"result": "b"}}}
                ]}
            ]),
        )
        .await;

        let bodies = captured_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 8);

        fn extract_contents(v: &serde_json::Value) -> &[serde_json::Value] {
            v.get("body")
                .unwrap_or(v)
                .get("contents")
                .and_then(serde_json::Value::as_array)
                .expect("captured CRAGGemini request must carry contents array")
        }

        // 1. Partial-ID: 2nd functionResponse MUST stay without `call_p2_*`
        let b1_user = extract_contents(&bodies[1])[2]["parts"].as_array().unwrap();
        assert!(
            b1_user[1]["functionResponse"].get("id").is_none(),
            "partial-ID batch must never synthesize/restore missing second id: {b1_user:?}"
        );

        // 2. Incomplete batch: NEITHER functionResponse may receive pending `call_p1_*` / `call_p2_*`
        let b2_user = extract_contents(&bodies[3])[2]["parts"].as_array().unwrap();
        for p in b2_user {
            assert!(
                p["functionResponse"].get("id").is_none(),
                "incomplete batch must not restore pending call_ids: {b2_user:?}"
            );
        }

        // 3. Mismatched tool name: NEITHER functionResponse may receive pending `call_p1_*` / `call_p2_*`
        let b3_user = extract_contents(&bodies[5])[2]["parts"].as_array().unwrap();
        for p in b3_user {
            assert!(
                p["functionResponse"].get("id").is_none(),
                "mismatched tool name batch must not restore pending call_ids: {b3_user:?}"
            );
        }

        // 4. Explicit IDs: must NOT be overwritten with `call_p1_*` / `call_p2_*`
        let b4_user = extract_contents(&bodies[7])[2]["parts"].as_array().unwrap();
        for p in b4_user {
            let id = p["functionResponse"]["id"].as_str().unwrap_or("");
            assert!(
                !id.is_empty()
                    && id != "call_p1_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    && id != "call_p2_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "explicit IDs must not be overwritten with pending call_ids: {b4_user:?}"
            );
        }

        server.abort();
    }

    #[tokio::test]
    async fn unified_gemini_zero_auto_negotiates_acp_custom_agent_from_worker_health_without_routing_flag()
     {
        use serde_json::{Value, json};

        // Mock CRAGGemini HTTP dataplane worker: `/internal/health` advertises 0.6.40 capability
        // shape (custom agent only in `capabilities[]`); `/messages` captures the envelope.
        let health_hits = Arc::new(AtomicUsize::new(0));
        let envelopes: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (hh, env_srv) = (Arc::clone(&health_hits), Arc::clone(&envelopes));
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (hh, env_c) = (Arc::clone(&hh), Arc::clone(&env_srv));
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| {
                                let (hh, env_c) = (Arc::clone(&hh), Arc::clone(&env_c));
                                async move {
                                    let path = req.uri().path().to_owned();
                                    let authed = req
                                        .headers()
                                        .get("x-kin-internal-token")
                                        .and_then(|v| v.to_str().ok())
                                        == Some("tok-auto-caps");
                                    let raw = req
                                        .into_body()
                                        .collect()
                                        .await
                                        .map(|b| b.to_bytes())
                                        .unwrap_or_default();
                                    let (status, ctype, body) = if path == "/internal/health" {
                                        hh.fetch_add(1, Ordering::SeqCst);
                                        if authed {
                                            (
                                                StatusCode::OK,
                                                "application/json",
                                                Bytes::from(
                                                    json!({
                                                        "capabilities": ["streaming", "acp_custom_agent_v1"],
                                                        "protocol_capabilities": { "acp_admission_v1": true }
                                                    })
                                                    .to_string(),
                                                ),
                                            )
                                        } else {
                                            (StatusCode::UNAUTHORIZED, "application/json", Bytes::from_static(b"{}"))
                                        }
                                    } else {
                                        env_c.lock().unwrap().push(
                                            serde_json::from_slice(&raw).unwrap_or(Value::Null),
                                        );
                                        (
                                            StatusCode::OK,
                                            "text/event-stream",
                                            Bytes::from_static(
                                                b"data: {\"responseId\":\"resp_auto\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"AUTO_OK\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":2,\"totalTokenCount\":5}}\n\n",
                                            ),
                                        )
                                    };
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(status)
                                            .header("content-type", ctype)
                                            .body(StreamBody::new(futures_util::stream::once(
                                                async move { Ok::<_, Infallible>(Frame::data(body)) },
                                            )))
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let make_runner = |routing_raw: Value| {
            let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
            engine.bootstrap(BootstrapRequest {
                controller_epoch: CompactString::const_new("ep-auto-caps"),
                role: Role::Leader,
                config_version: Some(1),
                config_snapshot: ConfigSnapshot {
                    config_version: 1,
                    nodes: vec![BackendNodeConfig {
                        node_key: CompactString::const_new("gemini_env:genv-auto"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-auto"),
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
                            node_key: CompactString::const_new("gemini_env:genv-auto"),
                            node_type: NodeType::GeminiEnv,
                            node_id: CompactString::const_new("genv-auto"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: Some(10),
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
                ..Default::default()
            });
            let mut fleet = MockFleetStore {
                routing_raw,
                ..MockFleetStore::default()
            };
            let token_path = PathBuf::from("/virtual/genv-auto/token");
            fleet
                .tokens
                .insert(token_path.clone(), Arc::from("tok-auto-caps"));
            fleet.vms.insert(
                "genv-auto".to_owned(),
                Arc::new(VmRuntimeRecord {
                    vm_id: CompactString::const_new("genv-auto"),
                    node_key: CompactString::const_new("gemini_env:genv-auto"),
                    dataplane: CompactString::const_new("http_mock"),
                    account_id: Some(CompactString::const_new("genv-auto")),
                    proxy_url: Some(format!("http://{addr}")),
                    worker_token_file: Some(token_path),
                    schedulable: true,
                    ..VmRuntimeRecord::default()
                }),
            );
            let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
            FailoverRunner::new(
                Arc::clone(&engine),
                Arc::new(MockAuthStore::default()),
                Arc::clone(&fleet_arc),
                Arc::new(MockLogSink::default()),
                Arc::new(NoopPreDispatchGate),
                Arc::new(CragUdsClient::new(
                    PathBuf::from("/virtual"),
                    Arc::clone(&fleet_arc),
                    Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
                )),
                Arc::new(ApiDirectClient::default()),
            )
        };
        let key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_auto_caps"),
            tier_policy: Some(json!({ "group_type": "gemini" })),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        };
        let make_ctx = |req_id: &str, forge: bool| {
            let mut body = json!({
                "model": "gemini-4-neon",
                "max_tokens": 64,
                "system": "SYS_AUTO: be terse.",
                "messages": [{ "role": "user", "content": "Reply with exactly: AUTO_OK" }]
            });
            if forge {
                body["custom_agent_profile"] = json!("crag-terminal-agent");
                body["acp_custom_agent_v1"] = json!(false);
                body["target_protocol_capabilities"] = json!({ "acp_custom_agent_v1": false });
            }
            UnifiedRequestContext {
                request_id: CompactString::new(req_id),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
                api_key: key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            }
        };

        // 1. `routing.json` with zero preset and NO hand-written ACP capability flags.
        let runner = make_runner(json!({
            "compatibility": { "craggemini_persona_preset": "zero" },
            "gemini": { "waf_sanitizer": { "enabled": true } }
        }));
        let out = runner
            .execute_unified(make_ctx("req_auto_1", false))
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected immediate non-stream response");
        };
        assert_eq!(resp.status, StatusCode::OK);
        assert!(String::from_utf8_lossy(&resp.body).contains("AUTO_OK"));
        // Forged inbound capability `false` / profile must neither disable nor override negotiation.
        let _ = runner
            .execute_unified(make_ctx("req_auto_2", true))
            .await
            .unwrap();
        assert_eq!(
            health_hits.load(Ordering::SeqCst),
            1,
            "worker /internal/health must be probed once and TTL-cached"
        );
        {
            let envs = envelopes.lock().unwrap();
            assert_eq!(envs.len(), 2);
            for env in envs.iter() {
                assert_eq!(env["system_prompt_mode"], "zero", "{env}");
                assert_eq!(env["custom_agent_profile"], "coding-agent", "{env}");
            }
        }

        // 2. Explicit routing opt-out wins over the worker-declared capability.
        envelopes.lock().unwrap().clear();
        let runner_off = make_runner(json!({
            "compatibility": { "craggemini_persona_preset": "zero" },
            "gemini": {
                "waf_sanitizer": { "enabled": true },
                "target_protocol_capabilities": { "acp_custom_agent_v1": false }
            }
        }));
        let _ = runner_off
            .execute_unified(make_ctx("req_auto_off", false))
            .await
            .unwrap();
        {
            let envs = envelopes.lock().unwrap();
            assert_eq!(envs.len(), 1);
            assert!(
                envs[0].get("custom_agent_profile").is_none(),
                "explicit acp_custom_agent_v1=false must suppress profile: {}",
                envs[0]
            );
        }

        // 3. official_full attempts never probe the worker.
        let before = health_hits.load(Ordering::SeqCst);
        let runner_off_full = make_runner(json!({
            "compatibility": { "craggemini_persona_preset": "official_full" },
            "gemini": { "waf_sanitizer": { "enabled": true } }
        }));
        let _ = runner_off_full
            .execute_unified(make_ctx("req_auto_full", false))
            .await
            .unwrap();
        assert_eq!(health_hits.load(Ordering::SeqCst), before);

        srv.abort();
    }

    #[tokio::test]
    async fn unified_gemini_zero_freezes_negotiated_acp_caps_per_session_across_worker_changes() {
        use serde_json::{Value, json};

        // Mock CRAGGemini HTTP dataplane worker whose `/internal/health` changes over time:
        // mode 0 = probe fails (503), 1 = 0.6.40 (custom agent), 2 = admission only.
        let health_mode = Arc::new(AtomicUsize::new(0));
        let health_hits = Arc::new(AtomicUsize::new(0));
        let envelopes: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (hh, env_srv, mode_srv) = (
            Arc::clone(&health_hits),
            Arc::clone(&envelopes),
            Arc::clone(&health_mode),
        );
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (hh, env_c, mode_c) =
                    (Arc::clone(&hh), Arc::clone(&env_srv), Arc::clone(&mode_srv));
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| {
                                let (hh, env_c) = (Arc::clone(&hh), Arc::clone(&env_c));
                                let mode = mode_c.load(Ordering::SeqCst);
                                async move {
                                    let path = req.uri().path().to_owned();
                                    let authed = req
                                        .headers()
                                        .get("x-kin-internal-token")
                                        .and_then(|v| v.to_str().ok())
                                        == Some("tok-auto-caps");
                                    let raw = req
                                        .into_body()
                                        .collect()
                                        .await
                                        .map(|b| b.to_bytes())
                                        .unwrap_or_default();
                                    let (status, ctype, body) = if path == "/internal/health" {
                                        hh.fetch_add(1, Ordering::SeqCst);
                                        if authed && mode != 0 {
                                            let caps = if mode == 1 {
                                                json!(["streaming", "acp_custom_agent_v1"])
                                            } else {
                                                json!(["streaming"])
                                            };
                                            (
                                                StatusCode::OK,
                                                "application/json",
                                                Bytes::from(
                                                    json!({
                                                        "capabilities": caps,
                                                        "protocol_capabilities": { "acp_admission_v1": true }
                                                    })
                                                    .to_string(),
                                                ),
                                            )
                                        } else if authed {
                                            (StatusCode::SERVICE_UNAVAILABLE, "application/json", Bytes::from_static(b"{}"))
                                        } else {
                                            (StatusCode::UNAUTHORIZED, "application/json", Bytes::from_static(b"{}"))
                                        }
                                    } else {
                                        env_c.lock().unwrap().push(
                                            serde_json::from_slice(&raw).unwrap_or(Value::Null),
                                        );
                                        (
                                            StatusCode::OK,
                                            "text/event-stream",
                                            Bytes::from_static(
                                                b"data: {\"responseId\":\"resp_auto\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"AUTO_OK\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":2,\"totalTokenCount\":5}}\n\n",
                                            ),
                                        )
                                    };
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(status)
                                            .header("content-type", ctype)
                                            .body(StreamBody::new(futures_util::stream::once(
                                                async move { Ok::<_, Infallible>(Frame::data(body)) },
                                            )))
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let make_runner = |routing_raw: Value| {
            let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
            engine.bootstrap(BootstrapRequest {
                controller_epoch: CompactString::const_new("ep-auto-caps"),
                role: Role::Leader,
                config_version: Some(1),
                config_snapshot: ConfigSnapshot {
                    config_version: 1,
                    nodes: vec![BackendNodeConfig {
                        node_key: CompactString::const_new("gemini_env:genv-auto"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-auto"),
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
                            node_key: CompactString::const_new("gemini_env:genv-auto"),
                            node_type: NodeType::GeminiEnv,
                            node_id: CompactString::const_new("genv-auto"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: Some(10),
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
                ..Default::default()
            });
            let mut fleet = MockFleetStore {
                routing_raw,
                ..MockFleetStore::default()
            };
            let token_path = PathBuf::from("/virtual/genv-auto/token");
            fleet
                .tokens
                .insert(token_path.clone(), Arc::from("tok-auto-caps"));
            fleet.vms.insert(
                "genv-auto".to_owned(),
                Arc::new(VmRuntimeRecord {
                    vm_id: CompactString::const_new("genv-auto"),
                    node_key: CompactString::const_new("gemini_env:genv-auto"),
                    dataplane: CompactString::const_new("http_mock"),
                    account_id: Some(CompactString::const_new("genv-auto")),
                    proxy_url: Some(format!("http://{addr}")),
                    worker_token_file: Some(token_path),
                    schedulable: true,
                    ..VmRuntimeRecord::default()
                }),
            );
            let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
            FailoverRunner::new(
                Arc::clone(&engine),
                Arc::new(MockAuthStore::default()),
                Arc::clone(&fleet_arc),
                Arc::new(MockLogSink::default()),
                Arc::new(NoopPreDispatchGate),
                Arc::new(CragUdsClient::new(
                    PathBuf::from("/virtual"),
                    Arc::clone(&fleet_arc),
                    Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
                )),
                Arc::new(ApiDirectClient::default()),
            )
        };
        let key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_freeze_caps"),
            tier_policy: Some(json!({ "group_type": "gemini" })),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        };
        let make_ctx = |req_id: &str, session: &str| {
            // Multi-turn history so the turn is never classified as an ephemeral one-shot probe
            // (probes are never frozen).
            let body = json!({
                "model": "gemini-4-neon",
                "max_tokens": 64,
                "system": "SYS_AUTO: be terse.",
                "messages": [
                    { "role": "user", "content": "Remember the word AUTO." },
                    { "role": "assistant", "content": "Noted." },
                    { "role": "user", "content": "Reply with exactly: AUTO_OK" }
                ]
            });
            let mut headers = HeaderMap::new();
            headers.insert(
                "x-claude-code-session-id",
                HeaderValue::from_str(session).unwrap(),
            );
            UnifiedRequestContext {
                request_id: CompactString::new(req_id),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers,
                raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
                api_key: key.clone(),
                client_ip: None,
                device_id: None,
                enabled_platforms: EnabledTargetPlatforms::all(),
            }
        };
        // (`system_prompt_mode`, `custom_agent_profile`) of the last dispatched envelope.
        let last_env = || {
            let envs = envelopes.lock().unwrap();
            let env = envs.last().expect("captured envelope").clone();
            let field = |k: &str| env.get(k).and_then(Value::as_str).map(str::to_owned);
            (field("system_prompt_mode"), field("custom_agent_profile"))
        };
        let legacy_zero = (Some("zero".to_owned()), None);
        let custom_agent = (Some("zero".to_owned()), Some("coding-agent".to_owned()));
        let admission_only = (None, None);
        let runner = make_runner(json!({
            "compatibility": { "craggemini_persona_preset": "zero" },
            "gemini": { "waf_sanitizer": { "enabled": true } }
        }));
        let send = |req_id: &'static str, session: &'static str| {
            let ctx = make_ctx(req_id, session);
            let runner = &runner;
            async move {
                let out = runner.execute_unified(ctx).await.unwrap();
                let UnifiedExecutionOutcome::Immediate(resp) = out else {
                    panic!("expected immediate non-stream response");
                };
                assert_eq!(resp.status, StatusCode::OK);
            }
        };

        // 1. Session A turn 1 while the worker probe fails -> legacy zero, no custom agent.
        send("req_a1", "sess-freeze-a").await;
        assert_eq!(last_env(), legacy_zero);
        assert_eq!(health_hits.load(Ordering::SeqCst), 1);

        // 2. Worker recovers and advertises acp_custom_agent_v1 (fresh probe, cache dropped).
        health_mode.store(1, Ordering::SeqCst);
        runner.gemini_client().clear_worker_caps_cache();
        // Session A keeps its turn-1 decision: no mid-session switch onto the custom agent,
        // and the frozen session never re-probes the worker.
        send("req_a2", "sess-freeze-a").await;
        assert_eq!(last_env(), legacy_zero);
        assert_eq!(health_hits.load(Ordering::SeqCst), 1);
        // A brand-new session B adopts the latest probe result.
        send("req_b1", "sess-freeze-b").await;
        assert_eq!(last_env(), custom_agent);
        assert_eq!(health_hits.load(Ordering::SeqCst), 2);

        // 3. Worker drops the capability (admission only): session B stays on the custom agent,
        //    session A stays legacy, session C (new) follows the worker (ACP, no profile).
        health_mode.store(2, Ordering::SeqCst);
        runner.gemini_client().clear_worker_caps_cache();
        send("req_b2", "sess-freeze-b").await;
        assert_eq!(last_env(), custom_agent);
        send("req_c1", "sess-freeze-c").await;
        assert_eq!(last_env(), admission_only);
        send("req_a3", "sess-freeze-a").await;
        assert_eq!(last_env(), legacy_zero);

        // 4. Explicit `routing.json` opt-out keeps precedence over negotiated worker caps.
        health_mode.store(1, Ordering::SeqCst);
        envelopes.lock().unwrap().clear();
        let runner_off = make_runner(json!({
            "compatibility": { "craggemini_persona_preset": "zero" },
            "gemini": {
                "waf_sanitizer": { "enabled": true },
                "target_protocol_capabilities": { "acp_custom_agent_v1": false }
            }
        }));
        let out = runner_off
            .execute_unified(make_ctx("req_off", "sess-freeze-b"))
            .await
            .unwrap();
        assert!(matches!(out, UnifiedExecutionOutcome::Immediate(_)));
        assert_eq!(last_env().1, None);

        srv.abort();
    }

    #[tokio::test]
    async fn codex_per_slot_401_token_expired_refreshes_and_replays_once_while_shared_skips() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "vm2api-codex-401-test-{}",
            std::process::id() ^ 0x5a5a
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(tmp_dir.join("vms").join("vm-perslot")).unwrap();
        std::fs::create_dir_all(tmp_dir.join("vms").join("run")).unwrap();

        let per_slot_sock = tmp_dir.join("vms").join("vm-perslot").join("codex.sock");
        let shared_sock = tmp_dir
            .join("vms")
            .join("run")
            .join("codex-shared-kernel.sock");

        // Mock Codex per-slot kernel UDS server: 1st request returns 401 token_expired,
        // 2nd request on same slot returns 200 SSE with x-codex-* quota/credits headers.
        let hit_counter = Arc::new(AtomicUsize::new(0));
        let listener = UnixListener::bind(&per_slot_sock).unwrap();
        let hit_srv = Arc::clone(&hit_counter);
        let srv = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let hits = Arc::clone(&hit_srv);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            io,
                            service_fn(move |_req: Request<Incoming>| {
                                let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                                async move {
                                    let resp = if n == 1 {
                                        let body = Bytes::from_static(
                                            br#"{"error":{"code":"token_expired","message":"Provided authentication token is expired"}}"#,
                                        );
                                        Response::builder()
                                            .status(StatusCode::UNAUTHORIZED)
                                            .header("content-type", "application/json")
                                            .body(http_body_util::Full::new(body))
                                            .unwrap()
                                    } else {
                                        let sse = concat!(
                                            "event: response.completed\n",
                                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n"
                                        );
                                        let body = Bytes::from(sse);
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "text/event-stream")
                                            .header("x-codex-primary-used-percent", "35")
                                            .header("x-codex-primary-window-minutes", "300")
                                            .header("x-codex-credits-has-credits", "true")
                                            .header("x-codex-credits-unlimited", "false")
                                            .header("x-codex-credits-balance", "9.75")
                                            .body(http_body_util::Full::new(body))
                                            .unwrap()
                                    };
                                    Ok::<_, Infallible>(resp)
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let snap = ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("codex_vm:vm-perslot"),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("vm-perslot"),
                provider: Provider::Openai,
                protocol: Some(CompactString::const_new("openai_responses")),
                owner_id: None,
                plan_tier: Some(CompactString::const_new("plus")),
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 10,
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
                id: CompactString::const_new("__virtual_codex__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("codex_vm:vm-perslot"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("vm-perslot"),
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
            controller_epoch: CompactString::const_new("ep-codex"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: snap,
            ..Default::default()
        });

        let mut fleet_inner = MockFleetStore::default();
        let vm_perslot = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-perslot"),
            node_key: CompactString::const_new("codex_vm:vm-perslot"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("codex_uds"),
            kernel_socket: Some(per_slot_sock.clone()),
            schedulable: true,
            ..Default::default()
        };
        let vm_shared = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-shared"),
            node_key: CompactString::const_new("codex_vm:vm-shared"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("codex_uds"),
            kernel_socket: Some(shared_sock.clone()),
            schedulable: true,
            ..Default::default()
        };
        fleet_inner
            .vms
            .insert("vm-perslot".into(), Arc::new(vm_perslot.clone()));
        fleet_inner
            .vms
            .insert("vm-shared".into(), Arc::new(vm_shared.clone()));
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet_inner);

        let api_direct = Arc::new(ApiDirectClient::default());
        let codex_client = Arc::new(CodexUdsClient::new(
            tmp_dir.clone(),
            Arc::clone(&fleet),
            Arc::clone(&api_direct),
        ));
        let crag_client = Arc::new(CragUdsClient::new(
            tmp_dir.clone(),
            Arc::clone(&fleet),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        ));

        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let refresh_calls_hook = Arc::clone(&refresh_calls);
        let persist_events = Arc::new(Mutex::new(Vec::<CodexRuntimePersistEvent>::new()));
        let persist_events_hook = Arc::clone(&persist_events);

        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            crag_client,
            api_direct,
        )
        .with_codex_client(codex_client)
        .with_codex_runtime_persist_hook(Arc::new(move |ev| {
            persist_events_hook.lock().unwrap().push(ev);
        }))
        .with_codex_per_slot_refresh_hook(Arc::new(move |_vm_id| {
            let calls = Arc::clone(&refresh_calls_hook);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                CodexAccessRefreshOutcome::Rotated
            })
        }));

        // 1. Shared kernel target MUST NEVER invoke host-side OAuth refresh hook!
        let shared_res = runner.refresh_codex_per_slot_if_eligible(&vm_shared).await;
        assert!(matches!(
            shared_res,
            CodexAccessRefreshOutcome::Skipped { ref reason }
                if reason.as_str() == "shared_kernel_single_writer"
        ));
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 0);

        // 2. Per-slot Codex request hitting 401 token_expired refreshes once and replays on same slot to 200.
        let body = Bytes::from_static(br#"{"model":"gpt-5.4","input":"hello","stream":false}"#);
        let ctx = UnifiedRequestContext {
            request_id: CompactString::const_new("req-codex-401"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: body,
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("k-1"),
                rate_multiplier: 1.0,
                ..ApiKeyAuthRecord::default()
            },
            client_ip: Some(CompactString::const_new("127.0.0.1")),
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        };
        let out = runner.execute_unified(ctx).await.expect("unified ok");
        match out {
            UnifiedExecutionOutcome::Immediate(resp) => {
                assert_eq!(resp.status, StatusCode::OK);
            }
            _ => panic!("expected Immediate 200 response after 401 refresh replay"),
        }
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(hit_counter.load(Ordering::SeqCst), 2);

        let recorded = persist_events.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].vm_id.as_str(), "vm-perslot");
        assert_eq!(recorded[0].used_5h_pct, Some(35.0));
        assert!(
            recorded[0]
                .credits
                .as_ref()
                .is_some_and(CodexCreditsHeaders::is_spendable)
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
