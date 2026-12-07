use compact_str::CompactString;
use scheduler_proto::{NodeKey, PoolId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

/// Maximum UTF-8 byte length persisted in `request_log_debug.record_json` (512 KiB).
pub const MAX_DEBUG_RECORD_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WindowQuotaState {
    pub limit: Option<f64>,
    pub used: f64,
    pub window_start: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ApiKeyAuthRecord {
    pub id: CompactString,
    pub key_hash: CompactString,
    pub owner_id: Option<CompactString>,
    pub role: CompactString,
    pub status: CompactString,
    pub allowed_vms: Vec<CompactString>,
    pub allowed_pool_ids: Vec<PoolId>,
    pub allowed_models: Vec<CompactString>,
    pub tier_policy: Option<serde_json::Value>,
    pub rate_multiplier: f64,
    pub quota_limit: Option<f64>,
    pub quota_used: f64,
    pub window_5h: WindowQuotaState,
    pub window_1d: WindowQuotaState,
    pub window_7d: WindowQuotaState,
    pub max_concurrency: Option<u32>,
}

pub struct ConcurrencyPermit {
    pub key_id: CompactString,
    pub slot_token: CompactString,
    on_drop: Option<Box<dyn FnOnce() + Send>>,
}

impl ConcurrencyPermit {
    pub fn new(
        key_id: impl Into<CompactString>,
        slot_token: impl Into<CompactString>,
        on_drop: Option<Box<dyn FnOnce() + Send>>,
    ) -> Self {
        Self {
            key_id: key_id.into(),
            slot_token: slot_token.into(),
            on_drop,
        }
    }
}

impl fmt::Debug for ConcurrencyPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConcurrencyPermit")
            .field("key_id", &self.key_id)
            .field("slot_token", &self.slot_token)
            .finish()
    }
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        if let Some(cb) = self.on_drop.take() {
            cb();
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VmRuntimeRecord {
    pub vm_id: CompactString,
    pub node_key: NodeKey,
    pub status: CompactString,
    pub dataplane: CompactString,
    pub crag_kernel_version: Option<CompactString>,
    pub kernel_socket: Option<PathBuf>,
    pub worker_token_file: Option<PathBuf>,
    pub credentials_file: Option<PathBuf>,
    pub account_id: Option<CompactString>,
    pub plan_tier: Option<CompactString>,
    pub proxy_url: Option<String>,
    pub proxy_ready: bool,
    pub owner_id: Option<CompactString>,
    pub schedulable: bool,
    pub fingerprint_machine_id: Option<CompactString>,
    #[serde(default)]
    pub virtual_cwd: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ApiEndpointRecord {
    pub id: CompactString,
    pub node_key: NodeKey,
    pub base_url: String,
    pub api_key: String,
    pub protocol: CompactString,
    pub proxy_url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub body_policy: Option<serde_json::Value>,
    pub model_map: BTreeMap<String, String>,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RoutingSnapshot {
    pub version: u64,
    pub loaded_at_ms: u64,
    pub raw: serde_json::Value,
}

/// 77-column `usage_logs` row aligned 1:1 with `src/lib/db/pg/pg-log-writer.mjs` (`USAGE_LOG_COLUMN_SPECS`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UsageLogRow {
    pub id: String,
    pub request_id: String,
    pub created_at: String,
    pub log_mode: Option<String>,
    pub method: Option<String>,
    pub path: Option<String>,
    pub protocol: Option<String>,
    pub model: Option<String>,
    pub stream: Option<i32>,
    pub status: Option<i32>,
    pub duration_ms: Option<i64>,
    pub api_key_kind: Option<String>,
    pub api_key_id: Option<String>,
    pub vm_id: Option<String>,
    pub account_id: Option<String>,
    pub workspace: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub user_agent: Option<String>,
    pub ip_address: Option<String>,
    pub api_key_presented: Option<String>,
    pub has_tools: Option<i32>,
    pub via: Option<String>,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: Option<i64>,
    pub cache_creation_5m_tokens: i64,
    pub cache_creation_1h_tokens: i64,
    pub requested_model: Option<String>,
    pub upstream_model: Option<String>,
    pub model_mismatch: Option<i32>,
    pub first_token_ms: Option<i64>,
    pub first_byte_ms: Option<i64>,
    pub generation_ms: Option<i64>,
    pub stop_reason: Option<String>,
    pub attempt_count: Option<i32>,
    pub final_state: Option<String>,
    pub final_account_id: Option<String>,
    pub usage_account_id: Option<String>,
    pub input_cost: Option<f64>,
    pub output_cost: Option<f64>,
    pub cache_read_cost: Option<f64>,
    pub cache_creation_cost: Option<f64>,
    pub web_search_requests: i32,
    pub web_search_cost: Option<f64>,
    pub total_cost: Option<f64>,
    pub pricing_model: Option<String>,
    pub price_source: Option<String>,
    pub price_version: Option<String>,
    pub user_id: Option<String>,
    pub group_id: Option<i64>,
    pub actual_cost: Option<f64>,
    pub rate_multiplier: Option<f64>,
    pub service_tier: Option<String>,
    pub upstream_service_tier: Option<String>,
    pub speed: Option<String>,
    pub long_context: Option<i32>,
    pub session_id: Option<String>,
    pub outbound_session_id: Option<String>,
    pub scheduler_session_id: Option<String>,
    pub reasoning_effort: Option<String>,
    pub inbound_device_id: Option<String>,
    pub upstream_status: Option<i32>,
    pub upstream_400_message: Option<String>,
    pub intercept: Option<String>,
    pub jev_state: Option<String>,
    pub vm_owner_user_id: Option<String>,
    pub image_model: Option<String>,
    pub image_usage: Option<String>,
    pub image_input_tokens: i64,
    pub image_output_tokens: i64,
    pub image_cost: Option<f64>,
    pub advisor_usage: Option<String>,
    pub advisor_cost: Option<f64>,
    pub upstream_type: Option<String>,
    pub error_details: Option<String>,
}

/// 29-column `request_attempts` row aligned 1:1 with `src/lib/db/pg/pg-log-writer.mjs` (`REQUEST_ATTEMPT_COLUMN_SPECS`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RequestAttemptRow {
    pub request_id: String,
    pub attempt_no: i32,
    pub vm_id: Option<String>,
    pub account_id: Option<String>,
    pub model: Option<String>,
    pub selection_reason: Option<String>,
    pub selection_notes_json: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub upstream_status: Option<i32>,
    pub error_scope: Option<String>,
    pub action: Option<String>,
    pub cooldown_until: Option<i64>,
    pub downstream_committed: Option<i32>,
    pub terminal_state: Option<String>,
    pub usage_json: Option<String>,
    pub wait_ms: Option<i64>,
    pub ttft_ms: Option<i64>,
    pub latency_ms: Option<i64>,
    pub queue_wait_ms: Option<i64>,
    pub scheduling_ms: Option<i64>,
    pub error_code: Option<String>,
    pub upstream_type: Option<String>,
    pub error_details_json: Option<String>,
    pub hop_request_id: Option<String>,
    pub provider_run_id: Option<String>,
    pub provider_turn_id: Option<String>,
    pub provider_attempt_id: Option<i64>,
    pub provider_request_id: Option<String>,
}

/// 3-column `request_log_debug` row (`request_id`, `ts`, `record_json` UTF-8 truncated to 512 KiB).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RequestDebugRow {
    pub request_id: String,
    pub ts: String,
    pub record_json: String,
}

impl RequestDebugRow {
    pub fn with_truncated_json(request_id: String, ts: String, record_json: &str) -> Self {
        Self {
            request_id,
            ts,
            record_json: truncate_utf8_bytes(record_json, MAX_DEBUG_RECORD_BYTES).to_owned(),
        }
    }
}

/// Truncate a UTF-8 string to at most `max_bytes` bytes without splitting a multi-byte scalar.
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InflightMeta {
    pub request_id: CompactString,
    pub api_key_id: Option<CompactString>,
    pub owner_id: Option<CompactString>,
    pub protocol: CompactString,
    pub model: CompactString,
    pub session_id: Option<CompactString>,
    pub vm_id: Option<CompactString>,
    pub started_at_ms: u64,
    pub phase: CompactString,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DrainStats {
    pub usage_flushed: usize,
    pub attempts_flushed: usize,
    pub debug_flushed: usize,
    pub errors: usize,
    pub timed_out: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BillingDelta {
    pub api_key_id: CompactString,
    pub requests: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost_usd: f64,
    pub now_ms: u64,
    pub force_sync_flush: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RefusalPolicySnapshot {
    pub settings: BTreeMap<String, serde_json::Value>,
    pub refusal_guards: Vec<serde_json::Value>,
    pub distill_rules: Vec<serde_json::Value>,
    pub jev_config: serde_json::Value,
    pub loaded_at_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RiskPrincipal {
    pub api_key_id: Option<CompactString>,
    pub owner_id: Option<CompactString>,
    pub session_id: Option<CompactString>,
    pub device_id: Option<CompactString>,
    pub client_ip: Option<CompactString>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BanRecord {
    pub scope: CompactString,
    pub key: CompactString,
    pub reason: String,
    pub http_status: u16,
    pub expires_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ViolationEvent {
    pub request_id: CompactString,
    pub principal: RiskPrincipal,
    pub kind: CompactString,
    pub rule_id: Option<CompactString>,
    pub detail: Option<String>,
    pub occurred_at_ms: u64,
}
