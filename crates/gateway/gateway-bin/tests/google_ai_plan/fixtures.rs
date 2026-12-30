use async_trait::async_trait;
use compact_str::CompactString;
use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier};
use gateway_store::{
    ApiEndpointRecord, ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit, DrainStats,
    FleetSnapshotStore, InflightMeta, LogSink, MASTER_API_KEY_ID, RequestAttemptRow,
    RequestDebugRow, RoutingSnapshot, StoreError, UsageLogRow, VmRuntimeRecord,
};
use gateway_upstream::current_time_ms;
use http_body_util::BodyExt;
use parking_lot::RwLock;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig, NodeType,
    PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub(crate) struct AllowAllLicense;
impl CragLicenseVerifier for AllowAllLicense {
    fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
        CragLicenseVerdict::Allowed
    }
}

pub(crate) struct FileBackedTestFleet {
    routing_path: PathBuf,
    routing_cache: RwLock<Value>,
}

impl FileBackedTestFleet {
    pub(crate) fn new(routing_path: PathBuf, initial: Value) -> Arc<Self> {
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

pub(crate) struct TestAuthStore {
    pub(crate) keys: HashMap<String, ApiKeyAuthRecord>,
    pub(crate) billing: Mutex<Vec<BillingDelta>>,
}

impl TestAuthStore {
    pub(crate) fn new() -> Arc<Self> {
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
pub(crate) struct TestLogSink {
    pub(crate) usage: Mutex<Vec<UsageLogRow>>,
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

pub(crate) fn temp_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "vm2api-gap-e2e-{tag}-{}-{}",
        std::process::id(),
        current_time_ms()
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub(crate) fn bootstrap_gemini_engine(env_ids: &[&str]) -> Arc<SchedulerEngine> {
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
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

pub(crate) async fn json_body(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "failed to parse JSON body ({e}): {}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

pub(crate) struct MutableTestFleet {
    pub(crate) routing: RwLock<Value>,
    vms: RwLock<HashMap<String, Arc<VmRuntimeRecord>>>,
}

impl MutableTestFleet {
    pub(crate) fn new(routing: Value, vms: Vec<(String, VmRuntimeRecord)>) -> Arc<Self> {
        Arc::new(Self {
            routing: RwLock::new(routing),
            vms: RwLock::new(vms.into_iter().map(|(k, v)| (k, Arc::new(v))).collect()),
        })
    }

    pub(crate) fn set_vm(&self, key: impl Into<String>, rec: VmRuntimeRecord) {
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
