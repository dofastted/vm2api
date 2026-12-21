//! AFO buyer-scope tests for P2 action routes (moved out of the inline `mod tests`
//! when v2.0.228 split `p2_routes.rs` into submodules).

use super::*;
use crate::proxy::GatewayDataPlane;
use gateway_risk::LocalCragLicenseVerifier;
use gateway_store::{
    AfoRuntimeSnapshot, ApiEndpointRecord, BillingDelta, ConcurrencyPermit, DrainStats,
    InflightMeta, NO_ELIGIBLE_NODE_SENTINEL, RequestAttemptRow, RequestDebugRow, RoutingSnapshot,
    StoreError, UNOWNED_DENY_SENTINEL, UsageLogRow, VmRuntimeRecord,
};
use gateway_upstream::{
    AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragUdsClient, FailoverRunner,
    PriceCatalog,
};
use scheduler_core::{EngineOptions, SchedulerEngine};
use std::path::{Path, PathBuf};
use std::time::Duration;

struct DummyAuth;
#[async_trait::async_trait]
impl gateway_store::AuthStore for DummyAuth {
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
        Ok(ConcurrencyPermit::new(key_id, "s1", None))
    }
    async fn record_billing_delta(&self, _delta: BillingDelta) -> Result<(), StoreError> {
        Ok(())
    }
}

struct DummyLogs;
#[async_trait::async_trait]
impl gateway_store::LogSink for DummyLogs {
    fn enqueue_usage(&self, _row: UsageLogRow) {}
    fn enqueue_attempt(&self, _row: RequestAttemptRow) {}
    fn enqueue_debug(&self, _row: RequestDebugRow) {}
    fn mark_inflight(&self, _req_id: &str, _meta: &InflightMeta) {}
    fn clear_inflight(&self, _req_id: &str) {}
    async fn drain(&self, _timeout: Duration) -> Result<DrainStats, StoreError> {
        Ok(DrainStats::default())
    }
}

struct DummyPreDispatch;
#[async_trait::async_trait]
impl gateway_risk::PreDispatchGate for DummyPreDispatch {
    async fn evaluate(
        &self,
        _input: &gateway_risk::PreDispatchInput<'_>,
    ) -> Result<gateway_risk::PreDispatchDecision, gateway_risk::RiskError> {
        Ok(gateway_risk::PreDispatchDecision::Allow)
    }
}

struct TestAfoFleet {
    vms: Vec<Arc<VmRuntimeRecord>>,
    afo: Arc<AfoRuntimeSnapshot>,
}
impl gateway_store::FleetSnapshotStore for TestAfoFleet {
    fn routing(&self) -> Arc<RoutingSnapshot> {
        Arc::new(RoutingSnapshot::default())
    }
    fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
        self.vms.iter().find(|v| v.vm_id == vm_id).cloned()
    }
    fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
        self.vms.clone()
    }
    fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
        None
    }
    fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
        Err(StoreError::NotFound(path.display().to_string()))
    }
    fn afo_runtime(&self) -> Arc<AfoRuntimeSnapshot> {
        Arc::clone(&self.afo)
    }
}

fn make_test_dataplane(fleet: Arc<dyn gateway_store::FleetSnapshotStore>) -> GatewayDataPlane {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let auth_store: Arc<dyn gateway_store::AuthStore> = Arc::new(DummyAuth);
    let log_sink: Arc<dyn gateway_store::LogSink> = Arc::new(DummyLogs);
    let pre_dispatch: Arc<dyn gateway_risk::PreDispatchGate> = Arc::new(DummyPreDispatch);
    let crag_client = Arc::new(CragUdsClient::new(
        PathBuf::from("/virtual"),
        Arc::clone(&fleet),
        Arc::new(LocalCragLicenseVerifier::new()),
    ));
    let api_client = Arc::new(ApiDirectClient::default());
    let failover = Arc::new(FailoverRunner::new(
        Arc::clone(&engine),
        Arc::clone(&auth_store),
        Arc::clone(&fleet),
        Arc::clone(&log_sink),
        Arc::clone(&pre_dispatch),
        Arc::clone(&crag_client),
        api_client,
    ));
    GatewayDataPlane {
        engine,
        auth_store,
        fleet_store: fleet,
        pre_dispatch,
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::new()),
        observability: None,
    }
}

#[test]
fn p2_action_acquire_applies_afo_buyer_scope_for_codex_and_gemini_and_fails_closed() {
    let afo_snap = Arc::new(AfoRuntimeSnapshot::from_settings_values(
        Some(&json!({ "mode": "afo" })),
        Some(&json!({
            "key_p2_buyer": { "role": "buyer", "afo_user_id": "u-p2", "format": "all" }
        })),
        Some(&json!({
            "vm:cx-sup": { "supplier_id": "sup-1", "external_source": "afo" },
            "gemini:gem-sup": { "supplier_id": "sup-2", "external_source": "afo" }
        })),
        None,
        None,
    ));
    let fleet: Arc<dyn gateway_store::FleetSnapshotStore> = Arc::new(TestAfoFleet {
        vms: vec![
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("cx-sup"),
                node_key: CompactString::const_new("codex_vm:cx-sup"),
                owner_id: Some(CompactString::const_new("sup-1")),
                schedulable: true,
                ..Default::default()
            }),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("cx-untagged"),
                node_key: CompactString::const_new("codex_vm:cx-untagged"),
                owner_id: None,
                schedulable: true,
                ..Default::default()
            }),
        ],
        afo: afo_snap,
    });
    let dp = make_test_dataplane(fleet);
    let buyer_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_p2_buyer"),
        owner_id: Some(CompactString::const_new("afo-buyer:u-p2")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        tier_policy: Some(json!({
            "category": "oauth",
            "group_type": "all",
            "permission_tier": "tenant",
            "owner_id": "afo-buyer:u-p2"
        })),
        ..Default::default()
    };

    let codex_acq = build_action_acquire_request(
        &dp,
        &buyer_key,
        &HeaderMap::new(),
        ActionAcquireSpec {
            image_route: None,
            request_id: CompactString::const_new("req-img-1"),
            image_route: None,
            codex_body: None,
            attempt_no: 1,
            model_family: ModelFamily::Openai,
            protocol: "openai.images",
            model: "gpt-image-1",
            default_pool: "__virtual_codex__",
            jev_downgrade_pool_id: None,
            exclude_nodes: vec![],
            transient_tried_nodes: vec![],
            force_no_queue: false,
            session_id_override: None,
            max_wait_ms: None,
        },
    )
    .expect("standard Codex buyer scope");
    assert_eq!(codex_acq.api_key_scope.owner_id, None);
    assert!(!codex_acq.api_key_scope.strict_tenant_only);
    assert_eq!(
        codex_acq.api_key_scope.allowed_node_keys,
        vec![CompactString::const_new("codex_vm:cx-sup")]
    );

    let gem_acq = build_action_acquire_request(
        &dp,
        &buyer_key,
        &HeaderMap::new(),
        ActionAcquireSpec {
            image_route: None,
            request_id: CompactString::const_new("req-search-1"),
            image_route: None,
            codex_body: None,
            attempt_no: 1,
            model_family: ModelFamily::Gemini,
            protocol: "google.gemini",
            model: "gemini-2.5-flash",
            default_pool: "__virtual_gemini__",
            jev_downgrade_pool_id: None,
            exclude_nodes: vec![],
            transient_tried_nodes: vec![],
            force_no_queue: false,
            session_id_override: None,
            max_wait_ms: None,
        },
    )
    .expect("standard Gemini buyer scope");
    assert_eq!(gem_acq.api_key_scope.owner_id, None);
    assert_eq!(
        gem_acq.api_key_scope.allowed_node_keys,
        vec![CompactString::const_new("gemini_env:gem-sup")]
    );

    // Fail-closed when buyer has zero AFO-tagged resources.
    let empty_fleet: Arc<dyn gateway_store::FleetSnapshotStore> = Arc::new(TestAfoFleet {
        vms: vec![],
        afo: Arc::new(AfoRuntimeSnapshot::from_settings_values(
            Some(&json!({ "mode": "afo" })),
            Some(&json!({
                "key_p2_buyer": { "role": "buyer", "afo_user_id": "u-p2" }
            })),
            Some(&json!({})),
            None,
            None,
        )),
    });
    let empty_dp = make_test_dataplane(empty_fleet);
    let denied_acq = build_action_acquire_request(
        &empty_dp,
        &buyer_key,
        &HeaderMap::new(),
        ActionAcquireSpec {
            image_route: None,
            request_id: CompactString::const_new("req-img-deny"),
            image_route: None,
            codex_body: None,
            attempt_no: 1,
            model_family: ModelFamily::Openai,
            protocol: "openai.images",
            model: "gpt-image-1",
            default_pool: "__virtual_codex__",
            jev_downgrade_pool_id: None,
            exclude_nodes: vec![],
            transient_tried_nodes: vec![],
            force_no_queue: false,
            session_id_override: None,
            max_wait_ms: None,
        },
    )
    .expect("empty buyer scope still produces an acquire request");
    assert_eq!(
        denied_acq.api_key_scope.owner_id.as_deref(),
        Some(UNOWNED_DENY_SENTINEL)
    );
    assert!(denied_acq.api_key_scope.strict_tenant_only);
    assert_eq!(
        denied_acq.api_key_scope.allowed_node_keys,
        vec![CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL)]
    );
}
