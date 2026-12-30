use crate::codex_rate_limits::{
    FrameQuotaCell, FrameQuotaObservation, failure_classification_quota, overlay_frame_quota,
};
use crate::unified::{ActiveLeaseHeartbeatGuard, renew_lease};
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
    pub(crate) codex_turn: Option<[u8; 32]>,
    released: bool,
    pub(crate) after_attribution: Option<Box<dyn FnOnce() + Send + Sync>>,
    /// Quota reading parsed from this attempt's in-stream rate-limit frames (#4496), already
    /// pushed live by the tap. See [`Self::success_quota`] and [`Self::overlay_frame_quota`] for
    /// how releases and switches treat it.
    frame_quota: Option<FrameQuotaCell>,
    heartbeat: Option<ActiveLeaseHeartbeatGuard>,
}

impl LeaseGuard {
    pub fn new(engine: Arc<SchedulerEngine>, lease_id: LeaseId) -> Self {
        Self {
            engine,
            lease_id,
            node_key: None,
            exit_id: None,
            committed: AtomicBool::new(false),
            codex_turn: None,
            released: false,
            after_attribution: None,
            frame_quota: None,
            heartbeat: None,
        }
    }

    pub fn with_node(engine: Arc<SchedulerEngine>, lease_id: LeaseId, node_key: NodeKey) -> Self {
        Self {
            engine,
            lease_id,
            node_key: Some(node_key),
            exit_id: None,
            committed: AtomicBool::new(false),
            codex_turn: None,
            released: false,
            after_attribution: None,
            frame_quota: None,
            heartbeat: None,
        }
    }

    /// Keep the lease, and the one of every later switch, alive for as long as its guard. For
    /// requests outside the unified path, which can outlast the lease TTL.
    pub fn renewing(mut self) -> Self {
        self.heartbeat = Some(renew_lease(Arc::clone(&self.engine), self.lease_id.clone()));
        self
    }

    #[cfg(test)]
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

    /// Snapshot the attempt's latest in-stream frame observation, if any.
    pub fn frame_observation(&self) -> Option<FrameQuotaObservation> {
        self.frame_quota
            .as_ref()
            .and_then(|cell| cell.lock().clone())
    }

    /// Failure / switch reports: once the tap has already ingested live quota telemetry in real
    /// time for this attempt, NEVER replay utilization/window telemetry onto live scheduler state
    /// (which would clobber newer concurrent turns). Instead, forward only failure-classification
    /// metadata (rejected window flags, cooldown reset targets, and `Retry-After`) (#4590).
    fn failure_quota_and_retry(
        &self,
        quota_headers: Option<QuotaHeaders>,
        retry_after_sec: Option<u64>,
    ) -> (Option<QuotaHeaders>, Option<u64>) {
        let Some(obs) = self.frame_observation() else {
            return (quota_headers, retry_after_sec);
        };
        let merged = overlay_frame_quota(quota_headers, obs.quota.as_ref());
        let classification = merged.and_then(failure_classification_quota);
        (classification, retry_after_sec.or(obs.retry_after_sec))
    }

    /// Successful releases only write quota state. Once the tap has pushed an in-stream reading
    /// for this attempt, that live write was the attempt's newest observation, and the response
    /// headers it saw at dispatch (already applied then) are older still. Replaying either at
    /// release would land out of order and could overwrite a newer reading from a concurrent turn
    /// on the same node, so the release carries no quota reading at all (#4496).
    fn success_quota(&self, quota_headers: Option<QuotaHeaders>) -> Option<QuotaHeaders> {
        match self.frame_quota.as_ref() {
            Some(cell) if cell.lock().is_some() => None,
            _ => quota_headers,
        }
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

    /// Idempotently commit an image lease with the exact generated image count.
    /// Passing `0` (e.g. non-failoverable HTTP 400) clears slot cooldown without charging the
    /// account's daily image quota.
    pub fn commit_images(&self, actual_images: u32) -> CommitResponse {
        let resp = self
            .engine
            .commit_with_images(self.lease_id.clone(), Some(actual_images));
        if resp.committed || resp.already_committed {
            self.committed.store(true, Ordering::Release);
        }
        resp
    }

    /// Explicitly release the lease with a custom `ReleaseRequest`.
    pub fn release(mut self, mut req: ReleaseRequest) -> ReleaseResponse {
        req.lease_id = self.lease_id.clone();
        if matches!(req.outcome, ReleaseOutcome::Ok | ReleaseOutcome::Aborted) {
            req.quota_headers = self.success_quota(req.quota_headers.take());
        } else {
            let (qh, retry) =
                self.failure_quota_and_retry(req.quota_headers.take(), req.retry_after_sec.take());
            req.quota_headers = qh;
            req.retry_after_sec = retry;
        }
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

    pub(crate) fn client_disconnected(mut self, interrupted: bool) {
        if interrupted && let Some(history) = self.codex_turn {
            self.released = true;
            self.engine.cancel_codex_turn(&self.lease_id, history);
            return;
        }
        self.release_aborted(Some("client_disconnected".into()));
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
        let (qh, retry) = self
            .failure_quota_and_retry(failure.quota_headers.take(), failure.retry_after_sec.take());
        failure.quota_headers = qh;
        failure.retry_after_sec = retry;
        self.released = true;

        let resp = engine
            .switch_with_observer(
                SwitchRequest {
                    release_lease_id: old_lease_id,
                    failure,
                    next_attempt,
                },
                explicit_deadline,
                || self.finish_attempt(),
            )
            .await?;

        let next_guard = LeaseGuard::with_node(
            engine,
            resp.lease_id.clone(),
            resp.selected_node.node_key.clone(),
        );
        let next_guard = if self.heartbeat.is_some() {
            next_guard.renewing()
        } else {
            next_guard
        };
        Ok((resp, next_guard))
    }

    fn finish_attempt(&mut self) {
        if let Some(emit) = self.after_attribution.take() {
            emit();
        }
    }

    /// Disarm the guard when ownership of the lease is transferred (e.g. atomic `switch`).
    pub fn disarm(mut self) -> LeaseId {
        self.released = true;
        self.lease_id.clone()
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        // Only armed while awaiting dispatch / first output. After commit the
        // stream task reports a disconnect explicitly, before draining usage.
        if !self.released
            && !self.is_committed()
            && !std::thread::panicking()
            && let Some(history) = self.codex_turn
        {
            self.released = true;
            self.engine.cancel_codex_turn(&self.lease_id, history);
        }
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
        // A cancelled switch, early rejection or explicit release still owns its log row.
        self.finish_attempt();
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
        two_nodes_on(SchedulerEngine::new(EngineOptions::default()))
    }

    fn two_nodes_on(engine: SchedulerEngine) -> Arc<SchedulerEngine> {
        let engine = Arc::new(engine);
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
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

    fn codex_quota(pct_5h: f32, reset_5h_at_ms: u64) -> QuotaHeaders {
        let rejected = pct_5h >= 100.0;
        QuotaHeaders {
            quota_util_5h_pct: Some(pct_5h),
            reset_5h_at_ms: Some(reset_5h_at_ms),
            resets_at_ms: rejected.then_some(reset_5h_at_ms),
            rejected_5h: rejected,
            ..Default::default()
        }
    }

    /// What `FailoverRunner::codex_rate_limit_tap` does per frame: push the reading live, then
    /// remember it for the attempt's lease.
    fn tap_frame(
        engine: &SchedulerEngine,
        node_key: &NodeKey,
        cell: &FrameQuotaCell,
        q: QuotaHeaders,
    ) {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "x-codex-secondary-used-percent",
            q.quota_util_5h_pct.unwrap().to_string().parse().unwrap(),
        );
        headers.insert("x-codex-secondary-window-minutes", "300".parse().unwrap());
        headers.insert(
            "x-codex-secondary-reset-at",
            q.reset_5h_at_ms.unwrap().to_string().parse().unwrap(),
        );
        let _ = crate::quota_headers::apply_upstream_response_telemetry(
            engine,
            node_key.clone(),
            http::StatusCode::OK,
            &headers,
            None,
        );
        *cell.lock() = Some(FrameQuotaObservation {
            quota: Some(q),
            retry_after_sec: None,
        });
    }

    fn quota_5h(engine: &SchedulerEngine, node_key: &str) -> f32 {
        engine
            .live_snapshot()
            .nodes
            .iter()
            .find(|n| n.node_key == node_key)
            .unwrap()
            .quota_util_5h_pct
    }

    async fn acquire_on(engine: &Arc<SchedulerEngine>, req_id: &str, exclude: &str) -> LeaseGuard {
        let acq: AcquireRequest = serde_json::from_value(serde_json::json!({
            "request_id": req_id,
            "origin_pool_id": "pool-lg",
            "api_key_scope": { "api_key_id": "ak_lg", "allowed_pool_ids": ["pool-lg"] },
            "model": "claude-sonnet-4-6",
            "session_id": req_id,
            "exclude_nodes": [exclude],
            "skip_session_gate": true
        }))
        .unwrap();
        let lease = engine.acquire(acq).await.unwrap();
        let key = lease.selected_node.node_key.clone();
        LeaseGuard::with_node(Arc::clone(engine), lease.lease_id, key)
    }

    #[tokio::test(start_paused = true)]
    async fn a_renewing_lease_and_its_switch_outlive_the_ttl_until_dropped() {
        let clock = Arc::new(scheduler_core::ManualClock::new(1_800_000_000_000));
        let engine = two_nodes_on(SchedulerEngine::with_clock(
            EngineOptions::default(),
            clock.clone(),
        ));
        let pass = async |secs: u64| {
            let mut reaped = 0;
            for _ in 0..secs {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                clock.advance_ms(1_000);
                reaped += engine.reap_expired();
            }
            reaped
        };
        let lease = acquire_on(&engine, "req-image", "api_endpoint:ep2").await;
        let lease = lease.renewing();
        assert_eq!(pass(310).await, 0);
        let next: AcquireRequest = serde_json::from_value(serde_json::json!({
            "request_id": "req-image", "attempt_no": 2, "origin_pool_id": "pool-lg",
            "api_key_scope": { "api_key_id": "ak_lg", "allowed_pool_ids": ["pool-lg"] },
            "model": "claude-sonnet-4-6", "session_id": "req-image", "skip_session_gate": true
        }))
        .unwrap();
        let (_, lease) = lease
            .switch_to(FailureReport::default(), next)
            .await
            .unwrap();
        assert_eq!(pass(310).await, 0);
        assert_eq!(engine.health().active_leases, 1);
        drop(lease);
        assert_eq!(engine.health().active_leases, 0);

        // Without renewal the same wait loses the lease.
        let _lease = acquire_on(&engine, "req-plain", "api_endpoint:ep2").await;
        assert_eq!(pass(310).await, 1);
    }

    /// #4496 review: two concurrent turns on one node. A's frame (5h=50) arrives first, B's
    /// (5h=60) later; B finishes first, A last. A's success release must not move the node back
    /// to 50, neither with its frame reading nor with its even older opening response header.
    #[tokio::test]
    async fn success_release_never_replays_an_older_quota_reading_over_a_concurrent_turn() {
        let engine = test_engine_two_nodes();
        let node = "api_endpoint:ep1";
        let node_key: NodeKey = CompactString::const_new(node);
        let reset = engine.now_ms() + 3_600_000;

        let mut a = acquire_on(&engine, "req-a", "api_endpoint:ep2").await;
        let mut b = acquire_on(&engine, "req-b", "api_endpoint:ep2").await;
        assert_eq!(a.node_key().map(|k| k.as_str()), Some(node));
        assert_eq!(b.node_key().map(|k| k.as_str()), Some(node));
        let (cell_a, cell_b): (FrameQuotaCell, FrameQuotaCell) = (Arc::default(), Arc::default());
        a.set_frame_quota(Some(Arc::clone(&cell_a)));
        b.set_frame_quota(Some(Arc::clone(&cell_b)));

        tap_frame(&engine, &node_key, &cell_a, codex_quota(50.0, reset));
        tap_frame(&engine, &node_key, &cell_b, codex_quota(60.0, reset));
        assert!((quota_5h(&engine, node) - 60.0).abs() < 0.01);

        // Each release carries its dispatch-time opening header reading (older than its frames).
        let _ = b.release_ok(None, None, Some(codex_quota(30.0, reset)));
        assert!(
            (quota_5h(&engine, node) - 60.0).abs() < 0.01,
            "B's opening header"
        );
        let _ = a.release_ok(None, None, Some(codex_quota(40.0, reset)));
        assert!(
            (quota_5h(&engine, node) - 60.0).abs() < 0.01,
            "A's late release regressed 5h to {}",
            quota_5h(&engine, node)
        );

        // Window reset: A saw the pre-reset 99% reading, B the post-reset 2%. A finishing last
        // must not re-trip the gate.
        let next_reset = reset + 18_000_000;
        let mut a = acquire_on(&engine, "req-a2", "api_endpoint:ep2").await;
        let mut b = acquire_on(&engine, "req-b2", "api_endpoint:ep2").await;
        let (cell_a, cell_b): (FrameQuotaCell, FrameQuotaCell) = (Arc::default(), Arc::default());
        a.set_frame_quota(Some(Arc::clone(&cell_a)));
        b.set_frame_quota(Some(Arc::clone(&cell_b)));
        tap_frame(&engine, &node_key, &cell_a, codex_quota(99.0, reset));
        tap_frame(&engine, &node_key, &cell_b, codex_quota(2.0, next_reset));
        let _ = b.release_ok(None, None, None);
        let _ = a.release_ok(None, None, Some(codex_quota(99.0, reset)));
        assert!((quota_5h(&engine, node) - 2.0).abs() < 0.01);
    }

    /// A Codex attempt whose stream carried no rate-limit frame keeps the pre-#4496 behavior:
    /// the success release applies the response-header reading.
    #[tokio::test]
    async fn success_release_without_a_frame_still_applies_response_headers() {
        let engine = test_engine_two_nodes();
        let reset = engine.now_ms() + 3_600_000;
        let mut a = acquire_on(&engine, "req-hdr", "api_endpoint:ep2").await;
        a.set_frame_quota(Some(Arc::default()));
        let _ = a.release_ok(None, None, Some(codex_quota(33.0, reset)));
        assert!((quota_5h(&engine, "api_endpoint:ep1") - 33.0).abs() < 0.01);
    }

    /// Failure reports still carry the attempt's freshest reading (frame over header) so the
    /// scheduler classifies quota exhaustion from it.
    #[tokio::test]
    async fn failure_release_reports_the_frame_reading_over_the_opening_header() {
        let engine = test_engine_two_nodes();
        let node_key: NodeKey = CompactString::const_new("api_endpoint:ep1");
        let reset = engine.now_ms() + 3_600_000;
        let mut a = acquire_on(&engine, "req-fail", "api_endpoint:ep2").await;
        let cell: FrameQuotaCell = Arc::default();
        a.set_frame_quota(Some(Arc::clone(&cell)));
        tap_frame(&engine, &node_key, &cell, codex_quota(100.0, reset));
        let _ = a.release_failure(
            ReleaseOutcome::Error,
            FailureReport {
                http_status: 502,
                error_class: ErrorClass::Server5xx,
                quota_headers: Some(codex_quota(10.0, reset)),
                ..FailureReport::default()
            },
            None,
        );
        assert!((quota_5h(&engine, "api_endpoint:ep1") - 100.0).abs() < 0.01);
    }

    /// #4590 review P1-1: concurrent turn A observes 42%, concurrent turn B observes 100%, then
    /// A fails (e.g. truncated 502) or switches. Replaying A's older frame reading on failure/switch
    /// must NEVER overwrite B's newer live 100% reading in scheduler state.
    #[tokio::test]
    async fn failure_release_and_switch_never_replay_stale_quota_over_concurrent_turn() {
        let engine = test_engine_two_nodes();
        let node = "api_endpoint:ep1";
        let node_key: NodeKey = CompactString::const_new(node);
        let reset = engine.now_ms() + 3_600_000;

        // 1. Failure release path: A(42%) -> B(100%) -> A fails 502 -> stays 100%.
        let mut a = acquire_on(&engine, "req-fail-a", "api_endpoint:ep2").await;
        let mut b = acquire_on(&engine, "req-fail-b", "api_endpoint:ep2").await;
        let (cell_a, cell_b): (FrameQuotaCell, FrameQuotaCell) = (Arc::default(), Arc::default());
        a.set_frame_quota(Some(Arc::clone(&cell_a)));
        b.set_frame_quota(Some(Arc::clone(&cell_b)));

        tap_frame(&engine, &node_key, &cell_a, codex_quota(42.0, reset));
        tap_frame(&engine, &node_key, &cell_b, codex_quota(100.0, reset));
        assert!((quota_5h(&engine, node) - 100.0).abs() < 0.01);

        let _ = a.release_failure(
            ReleaseOutcome::Error,
            FailureReport {
                http_status: 502,
                error_class: ErrorClass::Server5xx,
                quota_headers: Some(codex_quota(10.0, reset)),
                ..FailureReport::default()
            },
            None,
        );
        assert!(
            (quota_5h(&engine, node) - 100.0).abs() < 0.01,
            "A's failure release regressed live 5h quota from 100% to {}",
            quota_5h(&engine, node)
        );
        let _ = b.release_ok(None, None, None);

        // 2. Switch path: C(42%) -> D(100%) -> C switches away on 502 -> stays 100%.
        let engine = test_engine_two_nodes();
        let reset = engine.now_ms() + 3_600_000;
        let mut c = acquire_on(&engine, "req-switch-c", "api_endpoint:ep2").await;
        let mut d = acquire_on(&engine, "req-switch-d", "api_endpoint:ep2").await;
        let (cell_c, cell_d): (FrameQuotaCell, FrameQuotaCell) = (Arc::default(), Arc::default());
        c.set_frame_quota(Some(Arc::clone(&cell_c)));
        d.set_frame_quota(Some(Arc::clone(&cell_d)));

        tap_frame(&engine, &node_key, &cell_c, codex_quota(42.0, reset));
        tap_frame(&engine, &node_key, &cell_d, codex_quota(100.0, reset));
        assert!((quota_5h(&engine, node) - 100.0).abs() < 0.01);

        let next_attempt: AcquireRequest = serde_json::from_value(serde_json::json!({
            "request_id": "req-switch-c",
            "attempt_no": 2,
            "origin_pool_id": "pool-lg",
            "api_key_scope": { "api_key_id": "ak_lg", "allowed_pool_ids": ["pool-lg"] },
            "model": "claude-sonnet-4-6",
            "session_id": "req-switch-c",
            "exclude_nodes": [node],
            "skip_session_gate": true
        }))
        .unwrap();
        let (resp, next_guard) = c
            .switch_to(
                FailureReport {
                    http_status: 502,
                    error_class: ErrorClass::Server5xx,
                    quota_headers: Some(codex_quota(15.0, reset)),
                    ..FailureReport::default()
                },
                next_attempt,
            )
            .await
            .unwrap();
        assert_eq!(
            resp.selected_node.node_key.as_str(),
            "api_endpoint:ep2",
            "switch_to must genuinely switch to ep2 rather than idempotently returning ep1"
        );
        assert_eq!(
            next_guard.node_key().map(|k| k.as_str()),
            Some("api_endpoint:ep2")
        );
        assert!(
            (quota_5h(&engine, node) - 100.0).abs() < 0.01,
            "C's switch_to regressed live 5h quota from 100% to {}",
            quota_5h(&engine, node)
        );
        let _ = next_guard.release_ok(None, None, None);
        let _ = d.release_ok(None, None, None);
    }
}
