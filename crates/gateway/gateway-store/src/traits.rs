use crate::error::StoreError;
use crate::models::{
    ApiEndpointRecord, ApiKeyAuthRecord, BanRecord, BillingDelta, ConcurrencyPermit, DrainStats,
    GeminiEnvHostProfile, InflightMeta, KeyRecentCursor, KeyRecentRequestsPage,
    KeyUsagePeriodBucket, KeyUsagePeriodSpec, RefusalPolicySnapshot, RequestAttemptRow,
    RequestDebugRow, RiskDynamicRuleRecord, RiskPrincipal, RoutingSnapshot, RpmCheckResult,
    RpmReservation, ToolContinuationRecord, UpsertDynamicRuleInput, UsageLogRow, ViolationEvent,
    VmRuntimeRecord,
};
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

#[async_trait]
pub trait AuthStore: Send + Sync {
    /// Only successful, locally started Claude conversations establish trust.
    async fn claude_session_known(&self, _digest: &str, _days: i32) -> Result<bool, StoreError> {
        Err(StoreError::NotImplemented("Claude session trust"))
    }

    async fn confirm_claude_session(&self, _digest: &str, _days: i32) -> Result<(), StoreError> {
        Err(StoreError::NotImplemented("Claude session trust"))
    }

    fn requires_request_reservation(&self, key: &ApiKeyAuthRecord) -> bool {
        key.needs_request_hold()
    }

    /// The outcome of this handle's own reserved request, for as long as it is billed.
    fn settlement_receipt(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<crate::auth::SettlementOutcome>> {
        None
    }

    fn has_request_reservation(&self) -> bool {
        false
    }

    async fn reserve_for_dispatch(
        &self,
        key_id: &str,
        request_id: &str,
        _scheduler_id: &str,
        hint_clear: bool,
    ) -> Result<Option<Arc<dyn AuthStore>>, StoreError> {
        self.reserve_after_admission(key_id, request_id, hint_clear)
            .await
    }

    /// A request-scoped billing handle. None means the last unit is already held or used.
    /// Implementations without a durable arbiter must not grant a capped request.
    async fn reserve_request_quota(
        &self,
        _key_id: &str,
        _request_id: &str,
    ) -> Result<Option<Arc<dyn AuthStore>>, StoreError> {
        Err(StoreError::NotImplemented("request quota reservations"))
    }

    fn image_billing_pool(&self) -> Option<&crate::PgPool> {
        None
    }

    /// A clear Redis hint can save a read, never the durable reservation.
    async fn reserve_after_admission(
        &self,
        key_id: &str,
        request_id: &str,
        _hint_clear: bool,
    ) -> Result<Option<Arc<dyn AuthStore>>, StoreError> {
        self.reserve_request_quota(key_id, request_id).await
    }

    /// Only a returned permit replaces the ordinary concurrency step.
    async fn admit_ingress(
        &self,
        key: &ApiKeyAuthRecord,
        now_ms: u64,
        _request_id: &str,
    ) -> Result<(RpmCheckResult, Option<ConcurrencyPermit>), StoreError> {
        let rpm = self
            .check_and_incr_rpm(&key.id, key.effective_rpm(), now_ms)
            .await?;
        Ok((rpm, None))
    }

    async fn authenticate_api_key(
        &self,
        raw_key: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError>;

    async fn acquire_concurrency(
        &self,
        key_id: &str,
        max: u32,
    ) -> Result<ConcurrencyPermit, StoreError>;

    async fn acquire_key_and_user_concurrency(
        &self,
        key_id: &str,
        key_max: u32,
        _user_id: Option<&str>,
        _user_max: u32,
    ) -> Result<ConcurrencyPermit, StoreError> {
        self.acquire_concurrency(key_id, key_max).await
    }

    async fn check_and_incr_rpm(
        &self,
        _key_id: &str,
        _limit: u32,
        now_ms: u64,
    ) -> Result<RpmCheckResult, StoreError> {
        Ok(RpmCheckResult::allowed_unlimited(now_ms))
    }

    async fn peek_rpm_count(&self, _key_id: &str, _now_ms: u64) -> u32 {
        0
    }

    async fn check_rpm_peek(
        &self,
        key_id: &str,
        limit: u32,
        now_ms: u64,
    ) -> Result<RpmCheckResult, StoreError> {
        if limit == 0 || key_id.is_empty() {
            return Ok(RpmCheckResult::allowed_unlimited(now_ms));
        }
        const WIN_SEC: u64 = 60;
        let now_sec = now_ms / 1_000;
        let bucket = now_sec / WIN_SEC;
        let reset_sec = (bucket + 1) * WIN_SEC;
        let retry_after_sec = reset_sec.saturating_sub(now_sec).max(1);
        let current = self.peek_rpm_count(key_id, now_ms).await;
        if current >= limit {
            return Ok(RpmCheckResult {
                allowed: false,
                current,
                limit,
                retry_after_sec,
                reset_at_ms: reset_sec * 1_000,
                reservation: None,
            });
        }
        Ok(RpmCheckResult {
            allowed: true,
            current,
            limit,
            retry_after_sec: 0,
            reset_at_ms: reset_sec * 1_000,
            reservation: None,
        })
    }

    async fn rollback_rpm(&self, _key_id: &str, _reset_at_ms: u64) {}

    async fn rollback_rpm_reservation(&self, key_id: &str, reservation: RpmReservation) {
        self.rollback_rpm(key_id, reservation.reset_at_ms).await;
    }

    async fn active_concurrency_counts(
        &self,
        _key_id: &str,
        _user_id: Option<&str>,
    ) -> (usize, usize) {
        (0, 0)
    }

    async fn key_usage_periods(
        &self,
        _key_id: &str,
        periods: &[KeyUsagePeriodSpec],
    ) -> Result<BTreeMap<String, KeyUsagePeriodBucket>, StoreError> {
        let mut out = BTreeMap::new();
        for p in periods {
            out.insert(
                p.name.clone(),
                KeyUsagePeriodBucket {
                    since: p.since.clone(),
                    ..Default::default()
                },
            );
        }
        Ok(out)
    }

    async fn key_recent_requests(
        &self,
        _key_id: &str,
        _limit: usize,
        _before: Option<&KeyRecentCursor>,
    ) -> Result<KeyRecentRequestsPage, StoreError> {
        Ok(KeyRecentRequestsPage::default())
    }

    async fn image_model_policies(
        &self,
    ) -> Result<(Option<serde_json::Value>, Option<serde_json::Value>), StoreError> {
        Ok((
            self.read_setting_json("gpt_model_policy").await?,
            self.read_setting_json("gemini_model_policy").await?,
        ))
    }

    async fn read_setting_json(&self, _key: &str) -> Result<Option<serde_json::Value>, StoreError> {
        Ok(None)
    }

    async fn load_account_extra_json(
        &self,
        _account_id: Option<&str>,
        _vm_id: Option<&str>,
    ) -> Result<Option<serde_json::Value>, StoreError> {
        Ok(None)
    }

    /// Synchronously stage a completed request's billing delta into the local quota overlay
    /// BEFORE releasing concurrency permits or returning the HTTP response, so subsequent
    /// `authenticate_api_key` calls immediately observe cap/window consumption even while
    /// async DB persistence is still in flight. Returns `true` when staged locally.
    fn stage_billing_overlay(&self, _delta: &BillingDelta) -> bool {
        false
    }

    async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError>;

    /// Persist a billing delta whose local quota overlay may already have been staged
    /// synchronously via [`Self::stage_billing_overlay`] (`already_staged == true`).
    async fn record_billing_delta_with_stage(
        &self,
        delta: BillingDelta,
        _already_staged: bool,
    ) -> Result<(), StoreError> {
        self.record_billing_delta(delta).await
    }
}

/// Resolve from a live snapshot; a missing overlay preserves normal authorization.
pub trait KeyScopeOverlay: Send + Sync {
    fn resolve(
        &self,
        _key: &ApiKeyAuthRecord,
        _snapshot: &scheduler_proto::ConfigSnapshot,
    ) -> Option<crate::resource_scope::ScopeOverride> {
        None
    }
    fn delegate_to_node(&self, _family: scheduler_proto::ModelFamily) -> bool {
        false
    }
}

pub trait FleetSnapshotStore: Send + Sync {
    fn scope_overlay(&self) -> Option<&dyn KeyScopeOverlay> {
        None
    }
    fn key_scope(
        &self,
        key: &ApiKeyAuthRecord,
        snapshot: &scheduler_proto::ConfigSnapshot,
    ) -> Option<crate::resource_scope::ScopeOverride> {
        self.scope_overlay()?.resolve(key, snapshot)
    }
    fn routing(&self) -> Arc<RoutingSnapshot>;
    fn routing_for_vendor(
        &self,
        snapshot: Arc<RoutingSnapshot>,
        vendor: &str,
    ) -> Arc<RoutingSnapshot> {
        snapshot.for_vendor(vendor)
    }
    /// Authoritative path to the live `routing.json` watched by this store (SSOT).
    fn routing_file_path(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// Immediate forced reload of `routing.json` after local control-plane writes.
    fn reload_routing_now(&self) {}
    fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>>;
    fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>>;
    fn list_gemini_envs(&self) -> Vec<Arc<VmRuntimeRecord>> {
        self.list_vms()
            .into_iter()
            .filter(|vm| vm.node_key.starts_with("gemini_env:"))
            .collect()
    }
    fn get_api_endpoint(&self, id: &str) -> Option<Arc<ApiEndpointRecord>>;
    fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
        Vec::new()
    }
    fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError>;
    /// Identity and plan of the account behind a node, as the panel's risk scope shows it
    /// (`id`, `account_id`, `email`, `name`, `platform`, plan). `None` before the first topology
    /// sync and for nodes without a slot.
    fn scope_account(&self, _node_key: &str) -> Option<Arc<serde_json::Value>> {
        None
    }
    /// Raw model ids the last probe of a Google account returned (`gemini_env:*`). `None` when it
    /// has not been probed or the operator switched the account off.
    fn gemini_models(&self, _node_key: &str) -> Option<Arc<Vec<String>>> {
        None
    }
    /// Runtime OS family and guest home/work paths reported by the Gemini host (`POST /list`)
    /// for a `gemini_env:*` node. `None` before the first host sync or for non-Gemini nodes.
    fn gemini_host_profile(&self, _node_key: &str) -> Option<Arc<GeminiEnvHostProfile>> {
        None
    }
}

#[async_trait]
pub trait LogSink: Send + Sync {
    fn enqueue_usage(&self, row: UsageLogRow);
    /// Bridge a completed request summary directly into Redis `live:recent` without
    /// enqueueing a DB `usage_logs` row (for non-persisted terminal error paths).
    fn record_live_recent(&self, _row: &UsageLogRow, _completed_at_ms: u64) {}
    fn enqueue_attempt(&self, row: RequestAttemptRow);
    fn enqueue_debug(&self, row: RequestDebugRow);
    /// Fold a zero-token Gemini local tool-continuation drain turn into its parent
    /// token-bearing request (`usage_logs.duration_ms += duration_ms` and append to
    /// `request_log_debug.hop_meta.tool_continuations`).
    fn merge_tool_continuation(
        &self,
        _parent_request_id: &str,
        _duration_ms: i64,
        _continuation: ToolContinuationRecord,
    ) {
    }
    fn mark_inflight(&self, req_id: &str, meta: &InflightMeta);
    fn clear_inflight(&self, req_id: &str);
    async fn drain(&self, timeout: Duration) -> Result<DrainStats, StoreError>;
    /// Flush everything queued so far but keep accepting rows. Blue/green handover (`SIGUSR1`)
    /// uses this: the draining instance still finishes in-flight streams and must log them;
    /// only the final `SIGTERM` path closes the sink with [`LogSink::drain`].
    async fn flush_pending(&self, _timeout: Duration) -> Result<DrainStats, StoreError> {
        Ok(DrainStats::default())
    }
}

#[async_trait]
pub trait RiskDataStore: Send + Sync {
    fn refusal_policy_snapshot(&self) -> Arc<RefusalPolicySnapshot>;

    /// A cached match alone cannot authorize skipping review after a revocation.
    async fn confirm_jev_only_exemption(&self, _key_id: &str) -> bool {
        false
    }

    async fn find_device_or_session_ban(
        &self,
        principal: &RiskPrincipal,
    ) -> Result<Option<BanRecord>, StoreError>;

    async fn record_violation(
        &self,
        event: ViolationEvent,
    ) -> Result<Option<BanRecord>, StoreError>;

    /// Take back what the refusal of `request_id` cost its sender, once it is judged a false
    /// positive: the identity bans and the device cooldown `cooldown` stands for.
    async fn lift_refusal_penalties(
        &self,
        _request_id: &str,
        _cooldown: Option<&crate::vm2_risk_repo::policy_device_cooldowns::UpstreamMarkerReceipt>,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    async fn record_session_ban(
        &self,
        _principal: &RiskPrincipal,
        _session_id: &str,
        _request_id: &str,
        _reason: &str,
        _ttl_ms: u64,
        _now_ms: u64,
    ) -> Result<Option<BanRecord>, StoreError> {
        Ok(None)
    }

    async fn upsert_dynamic_rule(
        &self,
        _input: &UpsertDynamicRuleInput,
    ) -> Result<Option<RiskDynamicRuleRecord>, StoreError> {
        Ok(None)
    }

    async fn record_dynamic_rule_hit(
        &self,
        _rule_id: &str,
        _is_shadow: bool,
        _principal_hash: Option<&str>,
        _now_ms: u64,
    ) -> Result<Option<RiskDynamicRuleRecord>, StoreError> {
        Ok(None)
    }

    async fn trip_dynamic_rule_circuit_breaker(
        &self,
        _rule_id: &str,
        _detail: &str,
        _now_ms: u64,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    async fn trip_chunk_guard(&self, _turn_sha256: &str) -> Result<(), StoreError> {
        Ok(())
    }

    /// Delete a provisional `refusal_guards` record (e.g., after an LLM judge adjudicates an
    /// upstream `stop_reason="refusal"` as a benign false positive).
    async fn remove_refusal_guard(&self, _fingerprint: &str) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// Delete a `refusal_session_blocks` row associated with a false-positive refusal.
    async fn remove_refusal_session_block(&self, _session_id: &str) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// Delete a `policy_device_cooldowns` row associated with a false-positive refusal.
    async fn remove_policy_device_cooldown(&self, _device_id: &str) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// Whether an unexpired `refusal_guards` row exists under `fingerprint`. A store that cannot
    /// tell answers yes, so that nothing of someone else's gets deleted.
    async fn has_live_guard(&self, _fingerprint: &str) -> Result<bool, StoreError> {
        Ok(true)
    }

    /// Delete the chunk row `request_id` wrote, unless a later refusal has written it again.
    async fn remove_chunk_guard(
        &self,
        _fingerprint: &str,
        _request_id: &str,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    async fn remember_chunk_guard(
        &self,
        _fingerprint: &str,
        _model: &str,
        _chunk_signatures_json: &str,
        _error_message: Option<&str>,
        _preview: Option<&str>,
        _request_id: Option<&str>,
        _now_ms: u64,
    ) -> Result<(), StoreError> {
        Ok(())
    }
}

pub trait CacheInvalidator: Send + Sync + 'static {
    fn invalidate_prefixes(&self, prefixes: &[String], reason: Option<&str>) -> usize;
}
