use crate::codex_rate_limits::{FrameQuotaCell, overlay_frame_quota};
use scheduler_core::SchedulerEngine;
use scheduler_proto::{
    AcquireRequest, AcquireResponse, CommitRequest, CommitResponse, FailureReport, LeaseId,
    NodeKey, QuotaHeaders, ReleaseOutcome, ReleaseRequest, ReleaseResponse, ScheduleError,
    SwitchRequest,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// RAII guard for an acquired `SchedulerEngine` lease.
///
/// Holds `(engine, lease_id, node_key, committed)` and guarantees ZERO ghost leases:
/// if dropped before explicit `release()` or `switch_to()` / `disarm()`, `Drop`
/// synchronously invokes `engine.release(..., ReleaseOutcome::Aborted)` — covering
/// task cancellation, client disconnect, early `?` return, and panic unwinds.
pub struct LeaseGuard {
    engine: Arc<SchedulerEngine>,
    lease_id: LeaseId,
    node_key: Option<NodeKey>,
    exit_id: Option<String>,
    committed: AtomicBool,
    released: bool,
    /// Quota reading parsed from this attempt's in-stream rate-limit frames (#4496). It is newer
    /// than the response headers captured at dispatch, so it is overlaid on whatever
    /// `quota_headers` the release or switch carries.
    frame_quota: Option<FrameQuotaCell>,
}

impl LeaseGuard {
    pub fn new(engine: Arc<SchedulerEngine>, lease_id: LeaseId) -> Self {
        Self {
            engine,
            lease_id,
            node_key: None,
            exit_id: None,
            committed: AtomicBool::new(false),
            released: false,
            frame_quota: None,
        }
    }

    pub fn with_node(engine: Arc<SchedulerEngine>, lease_id: LeaseId, node_key: NodeKey) -> Self {
        Self {
            engine,
            lease_id,
            node_key: Some(node_key),
            exit_id: None,
            committed: AtomicBool::new(false),
            released: false,
            frame_quota: None,
        }
    }

    pub fn with_exit_id(mut self, exit_id: Option<String>) -> Self {
        self.exit_id = exit_id;
        self
    }

    pub fn set_exit_id(&mut self, exit_id: Option<String>) {
        self.exit_id = exit_id;
    }

    /// Attach the attempt's in-stream quota reading (see [`FrameQuotaCell`]).
    pub fn set_frame_quota(&mut self, cell: Option<FrameQuotaCell>) {
        self.frame_quota = cell;
    }

    fn overlay_frame_quota(&self, quota_headers: Option<QuotaHeaders>) -> Option<QuotaHeaders> {
        let Some(cell) = self.frame_quota.as_ref() else {
            return quota_headers;
        };
        overlay_frame_quota(quota_headers, cell.lock().as_ref())
    }

    pub fn exit_id(&self) -> Option<&str> {
        self.exit_id.as_deref()
    }

    pub fn lease_id(&self) -> &LeaseId {
        &self.lease_id
    }

    pub fn node_key(&self) -> Option<&NodeKey> {
        self.node_key.as_ref()
    }

    pub fn is_committed(&self) -> bool {
        self.committed.load(Ordering::Acquire)
    }

    pub fn is_released(&self) -> bool {
        self.released
    }

    /// Idempotently commit the lease on first emitted downstream byte.
    pub fn commit(&self) -> CommitResponse {
        let resp = self.engine.commit(CommitRequest {
            lease_id: self.lease_id.clone(),
        });
        if resp.committed || resp.already_committed {
            self.committed.store(true, Ordering::Release);
        }
        resp
    }

    /// Explicitly release the lease with a custom `ReleaseRequest`.
    pub fn release(mut self, mut req: ReleaseRequest) -> ReleaseResponse {
        req.lease_id = self.lease_id.clone();
        req.quota_headers = self.overlay_frame_quota(req.quota_headers.take());
        if req.exit_id.is_none() {
            req.exit_id = self.exit_id.take();
        }
        self.released = true;
        self.engine.release(req)
    }

    /// Release the lease as successful (`ReleaseOutcome::Ok`).
    pub fn release_ok(
        self,
        ttft_ms: Option<u64>,
        tokens_used: Option<u64>,
        quota_headers: Option<QuotaHeaders>,
    ) -> ReleaseResponse {
        self.release(ReleaseRequest {
            lease_id: LeaseId::default(),
            outcome: ReleaseOutcome::Ok,
            http_status: Some(200),
            error_class: None,
            error_signature: None,
            error_message: None,
            retry_after_sec: None,
            ttft_ms,
            tokens_used,
            quota_headers,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        })
    }

    /// Release the lease as aborted (`ReleaseOutcome::Aborted`).
    pub fn release_aborted(self, reason: Option<String>) -> ReleaseResponse {
        self.release(ReleaseRequest {
            lease_id: LeaseId::default(),
            outcome: ReleaseOutcome::Aborted,
            http_status: None,
            error_class: None,
            error_signature: None,
            error_message: reason,
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        })
    }

    /// Release the lease with a failure report (`ReleaseOutcome::Error` or `Timeout`).
    pub fn release_failure(
        self,
        outcome: ReleaseOutcome,
        failure: FailureReport,
        ttft_ms: Option<u64>,
    ) -> ReleaseResponse {
        let exit_id = failure.exit_id.or_else(|| self.exit_id.clone());
        self.release(ReleaseRequest {
            lease_id: LeaseId::default(),
            outcome,
            http_status: if failure.http_status > 0 {
                Some(failure.http_status)
            } else {
                None
            },
            error_class: Some(failure.error_class),
            error_signature: failure.error_signature,
            error_message: failure.error_message,
            retry_after_sec: failure.retry_after_sec,
            ttft_ms,
            tokens_used: None,
            quota_headers: failure.quota_headers,
            cooldown_scope: failure.cooldown_scope,
            exit_id,
            wording_only_ban: failure.wording_only_ban,
            upstream_reason: failure.upstream_reason,
            action_url: failure.action_url,
            html_or_edge_403: failure.html_or_edge_403,
            quota_exhausted_confirmed: failure.quota_exhausted_confirmed,
        })
    }

    /// Atomically switch this lease to another eligible node via `SchedulerEngine::switch`,
    /// preserving the caller's `SessionGate` and returning a fresh `LeaseGuard` for the new lease.
    ///
    /// Cancellation-safe: `self` is only disarmed immediately before calling `engine.switch`,
    /// which synchronously pops the old lease before any `.await` point.
    pub async fn switch_to(
        self,
        failure: FailureReport,
        next_attempt: AcquireRequest,
    ) -> Result<(AcquireResponse, LeaseGuard), ScheduleError> {
        self.switch_to_inner(failure, next_attempt, None).await
    }

    /// Atomically switch this lease bounded by an explicit caller deadline.
    pub async fn switch_to_before(
        self,
        failure: FailureReport,
        next_attempt: AcquireRequest,
        deadline: tokio::time::Instant,
    ) -> Result<(AcquireResponse, LeaseGuard), ScheduleError> {
        self.switch_to_inner(failure, next_attempt, Some(deadline))
            .await
    }

    async fn switch_to_inner(
        mut self,
        mut failure: FailureReport,
        next_attempt: AcquireRequest,
        explicit_deadline: Option<tokio::time::Instant>,
    ) -> Result<(AcquireResponse, LeaseGuard), ScheduleError> {
        let engine = Arc::clone(&self.engine);
        let old_lease_id = self.lease_id.clone();
        if failure.exit_id.is_none() {
            failure.exit_id = self.exit_id.clone();
        }
        failure.quota_headers = self.overlay_frame_quota(failure.quota_headers.take());
        self.released = true;

        let resp = engine
            .switch_with_deadline(
                SwitchRequest {
                    release_lease_id: old_lease_id,
                    failure,
                    next_attempt,
                },
                explicit_deadline,
            )
            .await?;

        let next_guard = LeaseGuard::with_node(
            engine,
            resp.lease_id.clone(),
            resp.selected_node.node_key.clone(),
        );
        Ok((resp, next_guard))
    }

    /// Disarm the guard when ownership of the lease is transferred (e.g. atomic `switch`).
    pub fn disarm(mut self) -> LeaseId {
        self.released = true;
        self.lease_id.clone()
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            let _ = self.engine.release(ReleaseRequest {
                lease_id: self.lease_id.clone(),
                outcome: ReleaseOutcome::Aborted,
                http_status: None,
                error_class: None,
                error_signature: None,
                error_message: Some("lease_guard_dropped".to_owned()),
                retry_after_sec: None,
                ttft_ms: None,
                tokens_used: None,
                quota_headers: None,
                cooldown_scope: None,
                exit_id: self.exit_id.take(),
                ..Default::default()
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compact_str::CompactString;
    use scheduler_core::EngineOptions;
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, ErrorClass, MemberRole,
        NodeCapacityConfig, NodeType, PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };

    fn test_engine_two_nodes() -> Arc<SchedulerEngine> {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
        let mut nodes = Vec::new();
        let mut members = Vec::new();
        for (idx, id) in ["ep1", "ep2"].iter().enumerate() {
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
                weight_tier: 10u16.saturating_sub(idx as u16),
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
                weight_tier_override: Some(10u16.saturating_sub(idx as u16)),
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: (idx as i32) + 1,
            });
        }
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-lg"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes,
                pools: vec![PoolConfig {
                    id: CompactString::const_new("pool-lg"),
                    members,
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
        engine
    }

    #[tokio::test]
    async fn direct_release_inherits_guard_exit_id_preventing_false_poison_rollback() {
        let engine = test_engine_two_nodes();
        let acq1: AcquireRequest = serde_json::from_value(serde_json::json!({
            "request_id": "req-shared-proxy",
            "origin_pool_id": "pool-lg",
            "api_key_scope": {
                "api_key_id": "ak_lg",
                "allowed_pool_ids": ["pool-lg"]
            },
            "model": "claude-sonnet-4-6",
            "session_id": "sess-lg-1",
            "skip_session_gate": true
        }))
        .unwrap();
        let lease1 = engine.acquire(acq1).await.unwrap();
        let key1 = lease1.selected_node.node_key.clone();
        let guard1 = LeaseGuard::with_node(Arc::clone(&engine), lease1.lease_id, key1.clone())
            .with_exit_id(Some("proxy-exit-shared".to_owned()));
        guard1.release(ReleaseRequest {
            lease_id: LeaseId::default(),
            outcome: ReleaseOutcome::Error,
            http_status: Some(403),
            error_class: Some(ErrorClass::Transport),
            error_signature: Some("edge_403".to_owned()),
            error_message: Some("proxy blocked".to_owned()),
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });

        let acq2: AcquireRequest = serde_json::from_value(serde_json::json!({
            "request_id": "req-shared-proxy",
            "attempt_no": 2,
            "origin_pool_id": "pool-lg",
            "api_key_scope": {
                "api_key_id": "ak_lg",
                "allowed_pool_ids": ["pool-lg"]
            },
            "model": "claude-sonnet-4-6",
            "session_id": "sess-lg-1",
            "exclude_nodes": [key1],
            "skip_session_gate": true
        }))
        .unwrap();
        let lease2 = engine.acquire(acq2).await.unwrap();
        let key2 = lease2.selected_node.node_key.clone();
        let guard2 = LeaseGuard::with_node(Arc::clone(&engine), lease2.lease_id, key2.clone())
            .with_exit_id(Some("proxy-exit-shared".to_owned()));
        guard2.release(ReleaseRequest {
            lease_id: LeaseId::default(),
            outcome: ReleaseOutcome::Error,
            http_status: Some(403),
            error_class: Some(ErrorClass::Transport),
            error_signature: Some("edge_403".to_owned()),
            error_message: Some("proxy blocked".to_owned()),
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });

        // Because both guards propagated the same `proxy-exit-shared` exit_id, PoisonTracker
        // must NOT treat this as 2 independent node poison hits and must NOT roll back failures.
        let (_, _, _, fails1) = engine.node_health_snapshot(key1.as_str());
        let (_, _, _, fails2) = engine.node_health_snapshot(key2.as_str());
        assert_eq!(fails1, 1);
        assert_eq!(fails2, 1);
    }
}
