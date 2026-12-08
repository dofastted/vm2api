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
        }
    }

    pub fn with_exit_id(mut self, exit_id: Option<String>) -> Self {
        self.exit_id = exit_id;
        self
    }

    pub fn set_exit_id(&mut self, exit_id: Option<String>) {
        self.exit_id = exit_id;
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
        })
    }

    /// Atomically switch this lease to another eligible node via `SchedulerEngine::switch`,
    /// preserving the caller's `SessionGate` and returning a fresh `LeaseGuard` for the new lease.
    ///
    /// Cancellation-safe: `self` is only disarmed immediately before calling `engine.switch`,
    /// which synchronously pops the old lease before any `.await` point.
    pub async fn switch_to(
        mut self,
        mut failure: FailureReport,
        next_attempt: AcquireRequest,
    ) -> Result<(AcquireResponse, LeaseGuard), ScheduleError> {
        let engine = Arc::clone(&self.engine);
        let old_lease_id = self.lease_id.clone();
        if failure.exit_id.is_none() {
            failure.exit_id = self.exit_id.clone();
        }
        self.released = true;

        let resp = engine
            .switch(SwitchRequest {
                release_lease_id: old_lease_id,
                failure,
                next_attempt,
            })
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
                exit_id: None,
            });
        }
    }
}
