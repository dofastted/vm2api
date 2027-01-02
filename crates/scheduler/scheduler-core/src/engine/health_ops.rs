use super::SchedulerEngine;
use crate::admission::format_quota_group_scope;
use crate::health::{self, FailureVerdict};
use crate::health_shadow::CredentialHealthTracker;
use crate::lease::ActiveLease;
use crate::node_state::{ModelCooldownEntry, PendingGeminiTest, TransientBanHold};
use crate::snapshot::IndexedSnapshot;
use crate::transient_ban;
use compact_str::CompactString;
use scheduler_proto::{
    CredentialHealthMode, CredentialHealthPolicy, ErrorClass, FailureReport,
    HealthBreakerResetRequest, HealthBreakerResetResponse, HealthCredentialReplacedRequest,
    HealthCredentialReplacedResponse, HealthObserveRequest, HealthObserveResponse,
    HealthShadowReportResponse, NodeKey, NodePenaltyDto, NodeType, PenaltyDeleteKeyDto,
    PersistedCredentialHealthDto, SchedulerEventKind, UnrestRequest, UnrestResponse,
};
use std::collections::HashSet;
use std::sync::Arc;

fn is_gemini_quota_cooldown(entry: &ModelCooldownEntry) -> bool {
    matches!(entry.reason.as_str(), "quota_exhausted" | "rate_limit_429")
}

fn user_action_unschedulable_reason(action: credential_health::UserAction) -> &'static str {
    match action {
        credential_health::UserAction::Reauth => "reauth_required",
        credential_health::UserAction::VerifyAccount => "verification_required",
        credential_health::UserAction::ChangeLocation => "location_unsupported",
        credential_health::UserAction::ChangeClient => "client_unsupported",
        credential_health::UserAction::CheckEligibility => "account_ineligible",
        credential_health::UserAction::NewCredential => "auth_dead",
    }
}

impl SchedulerEngine {
    pub fn uses_gemini_model_test(&self, node_key: &str) -> bool {
        self.health_tracker.uses_gemini_model_test(node_key)
    }

    pub fn request_gemini_recheck(&self, key: &str, model: &str) {
        if self.uses_gemini_model_test(key)
            && let Some(rt) = self.nodes.get(key)
        {
            rt.inner
                .lock()
                .gemini_recheck
                .get_or_insert_with(|| model.into());
        }
    }

    pub fn credential_health_mode_for(&self, node_key: &str) -> CredentialHealthMode {
        let snap = self.config.load();
        snap.get_node(node_key)
            .map(|n| n.node_type)
            .or_else(|| CredentialHealthTracker::infer_node_type_and_id(node_key).map(|(nt, _)| nt))
            .map(|nt| snap.raw.credential_health.mode_for_node_type(nt))
            .unwrap_or(CredentialHealthMode::Off)
    }

    fn apply_credential_lock(&self, node_key: &str, reason: &'static str) {
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            st.schedulable = false;
            st.dataplane_locked_unschedulable = true;
            st.credential_lock_generation = st.credential_lock_generation.wrapping_add(1);
            st.unschedulable_reason = Some(CompactString::const_new(reason));
            st.sync_fast(&rt.fast);
        }
    }

    pub(super) fn apply_health_verdict_to_node(
        &self,
        node_key: &str,
        verdict: &credential_health::Verdict,
    ) -> Option<&'static str> {
        if let Some(health) = &verdict.gemini {
            if let Some(rt) = self.nodes.get(node_key) {
                let mut st = rt.inner.lock();
                st.gemini_health = Some(Arc::new(health.clone()));
                if health.available() && st.node_cooldown_reason.as_deref() == Some("ban_suspected")
                {
                    st.node_cooldown_until_ms = 0;
                    st.node_cooldown_reason = None;
                }
                st.sync_fast(&rt.fast);
            }
            return (!health.available()).then_some(health.status);
        }
        let reason = match verdict.credential {
            credential_health::CredentialState::NeedsUserAction { .. }
                if verdict.has_identity_drift() =>
            {
                "identity_drift"
            }
            credential_health::CredentialState::NeedsUserAction { action } => {
                user_action_unschedulable_reason(action)
            }
            credential_health::CredentialState::Revoked => "oauth_revoked",
            credential_health::CredentialState::Banned => "permanent_ban",
            _ => return None,
        };
        self.apply_credential_lock(node_key, reason);
        Some(reason)
    }

    fn clear_identity_drift_lock(&self, node_key: &str) {
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            if !st.permanent_unschedulable
                && st.dataplane_locked_unschedulable
                && st.unschedulable_reason.as_deref() == Some("identity_drift")
            {
                st.clear_credential_lock();
                st.sync_fast(&rt.fast);
            }
        }
    }

    pub fn clear_identity_drift_after_reauth(&self, node_key: NodeKey) {
        let guard = self.health_tracker.lock_codex(&node_key);
        let now = self.now_ms();
        if !self
            .health_tracker
            .verdict_for(&node_key, now)
            .is_some_and(|v| v.has_identity_drift())
        {
            return;
        }
        let req = HealthCredentialReplacedRequest {
            node_key,
            ..Default::default()
        };
        if self.reset_credential(&req, now).cleared {
            self.clear_identity_drift_lock(&req.node_key);
            drop(guard);
            self.try_handoff_for_node(&req.node_key);
        }
    }

    pub(super) fn replay_enforced_health_verdict(
        &self,
        node_key: &str,
        node_type: NodeType,
        policy: &CredentialHealthPolicy,
        now_ms: u64,
    ) -> Option<&'static str> {
        if !self.health_tracker.uses_gemini_model_test(node_key)
            && policy.mode_for_node_type(node_type) != CredentialHealthMode::Enforce
        {
            self.clear_identity_drift_lock(node_key);
            return None;
        }
        let _guard = self.health_tracker.lock_codex(node_key);
        let verdict = self.health_tracker.verdict_for(node_key, now_ms)?;
        self.apply_health_verdict_to_node(node_key, &verdict)
    }

    pub fn hydrate_credential_health_states(
        &self,
        states: &[PersistedCredentialHealthDto],
    ) -> usize {
        let now = self.now_ms();
        let hydrated = self.health_tracker.hydrate(states, now);
        let snap = self.config.load();
        let mut seen = HashSet::new();
        for key in snap.raw.gemini_turn_bindings.keys() {
            if self.uses_gemini_model_test(key) {
                self.replay_enforced_health_verdict(
                    key,
                    NodeType::GeminiEnv,
                    &snap.raw.credential_health,
                    now,
                );
                seen.insert(key.as_str());
            }
        }
        if hydrated > 0 {
            for dto in states {
                if !seen.insert(dto.node_key.as_str()) {
                    continue;
                }
                if !self.health_tracker.uses_gemini_model_test(&dto.node_key)
                    && snap.raw.credential_health.mode_for_node_type(dto.node_type)
                        != CredentialHealthMode::Enforce
                {
                    continue;
                }
                let _guard = self.health_tracker.lock_codex(&dto.node_key);
                if let Some(v) = self.health_tracker.verdict_for(dto.node_key.as_str(), now) {
                    self.apply_health_verdict_to_node(dto.node_key.as_str(), &v);
                }
            }
        }
        hydrated
    }

    pub fn gemini_recheck_model(&self, key: &str) -> Option<CompactString> {
        self.nodes.get(key)?.inner.lock().gemini_recheck.clone()
    }

    pub fn begin_gemini_model_test(&self, key: &str, model: &str, group: Option<&str>) {
        if let Some(rt) = self.nodes.get(key) {
            rt.inner.lock().pending_gemini_test = Some(Box::new(PendingGeminiTest {
                model: model.into(),
                group_scope: group.and_then(format_quota_group_scope),
                concurrent_quota_until_ms: None,
            }));
        }
    }

    fn reconcile_gemini_test_quota(&self, req: &HealthObserveRequest, now: u64) -> bool {
        let Some(rt) = self.nodes.get(&req.node_key) else {
            return false;
        };
        let mut st = rt.inner.lock();
        let pending = st.pending_gemini_test.take();
        st.gemini_recheck = None;
        let retry = match req.http_status {
            Some(200) if st.effective_schedulable() && !st.permanent_unschedulable => None,
            Some(429) if req.retry_at_ms.is_some_and(|at| at > now) => req.retry_at_ms,
            _ => return false,
        };
        let Some(model) = req
            .raw_json
            .as_ref()
            .and_then(|raw| raw["model"].as_str())
            .filter(|m| !m.is_empty() && m.len() <= 256 && *m != "*" && !m.starts_with("group:"))
        else {
            return false;
        };
        let Some(node_id) = req.node_key.strip_prefix("gemini_env:") else {
            return false;
        };
        let group_scope = req
            .quota_scope_id
            .as_deref()
            .filter(|_| req.quota_scope_kind.as_deref() == Some("quota_group"))
            .and_then(format_quota_group_scope)
            .or_else(|| {
                pending
                    .filter(|t| t.model == model)
                    .and_then(|t| t.group_scope)
            });
        let mut changed = false;
        for scope in [Some(model), group_scope.as_deref()].into_iter().flatten() {
            let Some(entry) = st
                .model_cooldowns
                .get_mut(scope)
                .filter(|e| is_gemini_quota_cooldown(e))
            else {
                continue;
            };
            if let Some(until) = retry {
                entry.until_ms = until;
                self.delta_ring.record_penalty_upsert(NodePenaltyDto {
                    node_key: req.node_key.clone(),
                    node_type: NodeType::GeminiEnv,
                    node_id: node_id.into(),
                    model_scope: scope.into(),
                    reason: entry.reason.clone(),
                    cooldown_until_ms: until,
                    ladder_step: entry.ladder_step,
                    permanent: false,
                    updated_at_ms: now,
                    codex_grant: Default::default(),
                });
            } else {
                st.model_cooldowns.remove(scope);
                self.delta_ring.record_penalty_delete(PenaltyDeleteKeyDto {
                    node_key: req.node_key.clone(),
                    model_scope: scope.into(),
                    codex_grant: Default::default(),
                });
            }
            changed = true;
        }
        if let Some(group) = group_scope
            .as_deref()
            .and_then(|s| s.strip_prefix("group:"))
            && let Some(entry) = st
                .model_group_cooldowns
                .get_mut(group)
                .filter(|e| is_gemini_quota_cooldown(e))
        {
            if let Some(until) = retry {
                entry.until_ms = until;
            } else {
                st.model_group_cooldowns.remove(group);
            }
            changed = true;
        }
        if changed {
            st.sync_fast(&rt.fast);
            self.persistence_wake.notify_one();
        }
        changed && retry.is_none()
    }

    pub fn observe_health(&self, mut req: HealthObserveRequest) -> HealthObserveResponse {
        let guard = self.health_tracker.lock_codex(&req.node_key);
        let host = self.uses_gemini_model_test(&req.node_key);
        let model_test = host && req.source == "model_test";
        let now = self.now_ms();
        let reject_test = model_test
            && self.nodes.get(&req.node_key).is_some_and(|rt| {
                let mut st = rt.inner.lock();
                let last = st.gemini_health.as_ref().and_then(|h| h.last_test.as_ref());
                if let (Some(at), Some(last)) = (req.observed_at_ms, last)
                    && at < last.observed_at_ms
                {
                    return true;
                }
                let model = req.raw_json.as_ref().and_then(|raw| raw["model"].as_str());
                let Some(until) = st
                    .pending_gemini_test
                    .as_ref()
                    .filter(|test| Some(test.model.as_str()) == model)
                    .and_then(|test| test.concurrent_quota_until_ms)
                else {
                    return false;
                };
                if req.http_status == Some(200) {
                    st.pending_gemini_test = None;
                    return true;
                }
                if req.http_status == Some(429) {
                    req.retry_at_ms = req.retry_at_ms.max(Some(until));
                }
                false
            });
        if reject_test || !self.health_tracker.accepts(&req.node_key, &req.codex_grant) {
            return HealthObserveResponse {
                ok: false,
                accepted: 0,
                mode: self.credential_health_mode_for(&req.node_key),
                breaker_tripped: false,
                verdict: None,
            };
        }
        let snap = self.config.load();
        let resp = self
            .health_tracker
            .observe_request(&req, &snap.raw, &self.delta_ring, now);
        if (resp.mode == CredentialHealthMode::Enforce || host) && resp.accepted > 0 {
            if let Some(v) = self.health_tracker.verdict_for(req.node_key.as_str(), now) {
                if !resp.breaker_tripped || (v.gemini.is_some() && !v.quarantined) {
                    self.apply_health_verdict_to_node(req.node_key.as_str(), &v);
                }
            }
        }
        if model_test && resp.ok {
            let cleared = self.reconcile_gemini_test_quota(&req, now);
            drop(guard);
            if cleared {
                self.try_handoff_for_node(&req.node_key);
            } else if req.http_status == Some(429) {
                self.schedule_node_wakeup_if_needed(&req.node_key, now);
            }
        }
        resp
    }

    fn reset_credential(
        &self,
        req: &HealthCredentialReplacedRequest,
        now: u64,
    ) -> HealthCredentialReplacedResponse {
        let resp = self
            .health_tracker
            .credential_replaced_request(req, &self.delta_ring, now);
        if resp.cleared
            && let Some(rt) = self.nodes.get(&req.node_key)
        {
            let mut st = rt.inner.lock();
            st.credential_epoch = st.credential_epoch.wrapping_add(1);
        }
        resp
    }

    fn stale_credential_failure(
        &self,
        lease: &ActiveLease,
        class: ErrorClass,
        status: u16,
    ) -> bool {
        (matches!(class, ErrorClass::AuthError | ErrorClass::PermanentBan)
            || matches!(status, 401 | 403))
            && self
                .nodes
                .get(&lease.node_key)
                .is_some_and(|rt| rt.inner.lock().credential_epoch != lease.credential_epoch)
    }

    pub fn credential_replaced(
        &self,
        req: HealthCredentialReplacedRequest,
    ) -> HealthCredentialReplacedResponse {
        let guard = self.health_tracker.lock_codex(&req.node_key);
        let now = self.now_ms();
        let resp = self.reset_credential(&req, now);
        if self.health_tracker.uses_gemini_model_test(&req.node_key) {
            if let Some(rt) = self.nodes.get(&req.node_key) {
                let mut st = rt.inner.lock();
                st.permanent_unschedulable = false;
                st.permanent_reason = None;
                st.dataplane_locked_unschedulable = false;
                st.node_cooldown_until_ms = 0;
                st.node_cooldown_reason = None;
                st.c_class_backoff_step = 0;
                st.first_byte_timeout_streak = 0;
                st.gemini_recheck = None;
                st.sync_fast(&rt.fast);
            }
            if let Some(v) = self.health_tracker.verdict_for(&req.node_key, now) {
                self.apply_health_verdict_to_node(&req.node_key, &v);
            }
            return resp;
        }
        if resp.cleared
            && self.credential_health_mode_for(&req.node_key) == CredentialHealthMode::Enforce
        {
            let _ = health::unrest_node(
                &self.nodes,
                &self.delta_ring,
                &self.events,
                &req.node_key,
                None,
                false,
            );
            if let Some(rt) = self.nodes.get(&req.node_key) {
                let mut st = rt.inner.lock();
                if st.node_cooldown_reason.as_deref() == Some("ban_suspected") {
                    st.node_cooldown_until_ms = 0;
                    st.node_cooldown_reason = None;
                    st.sync_fast(&rt.fast);
                }
            }
            drop(guard);
            self.try_handoff_for_node(&req.node_key);
        }
        resp
    }

    pub fn health_shadow_report(&self) -> HealthShadowReportResponse {
        let now = self.now_ms();
        let snap = self.config.load();
        self.health_tracker
            .shadow_report(&snap.raw.credential_health, now)
    }

    pub fn reset_health_breaker(
        &self,
        req: HealthBreakerResetRequest,
    ) -> HealthBreakerResetResponse {
        self.health_tracker
            .reset_breaker(req.platform.as_str(), self.now_ms())
    }

    pub(super) fn apply_failure_with_health(
        &self,
        lease: &ActiveLease,
        failure: &FailureReport,
        snap: &IndexedSnapshot,
        now: u64,
    ) -> FailureVerdict {
        if lease.node_type == NodeType::GeminiEnv
            && failure.http_status == 429
            && failure.error_class == ErrorClass::QuotaExhausted
            && failure.error_signature.as_deref() == Some(health::GEMINI_MODEL_QUOTA_EXHAUSTED)
            && failure.retry_after_sec.is_some_and(|delay| delay > 0)
        {
            let _guard = self.health_tracker.lock_codex(&lease.node_key);
            health::apply_gemini_host_scoped_cooldown(
                lease,
                failure,
                failure.error_class,
                Some(snap),
                &self.nodes,
                &self.delta_ring,
                &self.events,
                now,
            );
            self.persistence_wake.notify_one();
            return FailureVerdict::Recorded;
        }
        if self.health_tracker.uses_gemini_model_test(&lease.node_key) {
            let _guard = self.health_tracker.lock_codex(&lease.node_key);
            let eff_class = health::infer_error_class(failure);
            if self.stale_credential_failure(lease, eff_class, failure.http_status) {
                return FailureVerdict::Recorded;
            }
            let (legacy_sched, legacy_reason) = self
                .nodes
                .get(&lease.node_key)
                .map(|rt| {
                    let st = rt.inner.lock();
                    (st.effective_schedulable(), st.unschedulable_reason.clone())
                })
                .unwrap_or((true, None));
            let outcome = self.health_tracker.observe_http_failure(
                lease.node_type,
                &lease.node_key,
                lease.model.as_str(),
                lease.quota_group.as_deref(),
                failure,
                eff_class,
                &snap.raw,
                &self.delta_ring,
                now,
                legacy_sched,
                legacy_reason,
            );
            if outcome.quarantine_suppressed {
                if let Some(rt) = self.nodes.get(&lease.node_key) {
                    let mut st = rt.inner.lock();
                    let until = now.saturating_add(health::ANTI_AVALANCHE_BREAK_MS);
                    if st.node_cooldown_until_ms <= now || until >= st.node_cooldown_until_ms {
                        st.node_cooldown_until_ms = until;
                        st.node_cooldown_reason =
                            Some(CompactString::const_new("fleet_breaker_transient"));
                    }
                    st.sync_fast(&rt.fast);
                }
                self.events.emit(
                    SchedulerEventKind::NodeCooldown,
                    Some(lease.resolved_pool_id.clone()),
                    Some(lease.node_key.clone()),
                    Some(lease.request_id.clone()),
                    Some(format!(
                        "gemini_host_fleet_breaker_transient dur_ms={}",
                        health::ANTI_AVALANCHE_BREAK_MS
                    )),
                );
                return FailureVerdict::Recorded;
            }
            if !outcome.breaker_tripped
                && let Some(ref v) = outcome.verdict
                && let credential_health::CredentialState::SuspectedBan { until_ms, .. } =
                    v.credential
            {
                self.apply_health_verdict_to_node(&lease.node_key, v);
                if let Some(rt) = self.nodes.get(&lease.node_key) {
                    let mut st = rt.inner.lock();
                    st.node_cooldown_until_ms = st.node_cooldown_until_ms.max(until_ms);
                    st.node_cooldown_reason = Some(CompactString::const_new("ban_suspected"));
                    st.sync_fast(&rt.fast);
                }
                self.events.emit(
                    SchedulerEventKind::NodeCooldown,
                    Some(lease.resolved_pool_id.clone()),
                    Some(lease.node_key.clone()),
                    Some(lease.request_id.clone()),
                    Some(format!("gemini_host_ban_suspected until_ms={until_ms}")),
                );
                return FailureVerdict::Recorded;
            }
            if !outcome.breaker_tripped
                && let Some(ref v) = outcome.verdict
                && matches!(
                    v.credential,
                    credential_health::CredentialState::Banned
                        | credential_health::CredentialState::Revoked
                        | credential_health::CredentialState::NeedsUserAction { .. }
                )
            {
                self.apply_health_verdict_to_node(&lease.node_key, v);
                if let Some(rt) = self.nodes.get(&lease.node_key) {
                    let mut st = rt.inner.lock();
                    st.gemini_recheck = None;
                    if v.credential == credential_health::CredentialState::Banned {
                        st.permanent_unschedulable = true;
                        st.permanent_reason = Some(CompactString::const_new("account_banned"));
                    }
                    st.sync_fast(&rt.fast);
                }
                self.events.emit(
                    SchedulerEventKind::NodeCooldown,
                    Some(lease.resolved_pool_id.clone()),
                    Some(lease.node_key.clone()),
                    Some(lease.request_id.clone()),
                    Some(format!("gemini_host_quarantined:{:?}", v.credential)),
                );
                return FailureVerdict::Recorded;
            }
            let is_c_class = health::is_c_class_soft_backoff_failure(lease.node_type, failure);
            if is_c_class && let Some(rt) = self.nodes.get(&lease.node_key) {
                let is_last_dispatchable = !lease.is_probe_one
                    && health::is_last_dispatchable_node_in_pool(
                        lease,
                        Some(snap),
                        &self.nodes,
                        now,
                    );
                health::apply_c_class_stepped_backoff(
                    lease,
                    failure,
                    &rt,
                    &self.events,
                    now,
                    is_last_dispatchable,
                );
            } else if matches!(
                eff_class,
                ErrorClass::QuotaExhausted | ErrorClass::RateLimit429 | ErrorClass::Overloaded529
            ) {
                health::apply_gemini_host_scoped_cooldown(
                    lease,
                    failure,
                    eff_class,
                    Some(snap),
                    &self.nodes,
                    &self.delta_ring,
                    &self.events,
                    now,
                );
            }
            if !is_c_class && failure.http_status != 400 && !lease.is_ephemeral_probe {
                if let Some(rt) = self.nodes.get(&lease.node_key) {
                    let mut st = rt.inner.lock();
                    if st.gemini_health.as_ref().is_some_and(|h| h.available()) {
                        st.gemini_recheck.get_or_insert_with(|| lease.model.clone());
                    }
                }
            }
            return FailureVerdict::Recorded;
        }
        if self.is_stale_rotation_credential_rejection(lease, failure, now) {
            return FailureVerdict::Recorded;
        }
        let verdict = self.apply_failure_with_health_inner(lease, failure, snap, now);
        self.track_transient_ban(&lease.node_key);
        verdict
    }

    /// Ignore 401 from a Claude lease reserved before OAuth rotation (stale token); never lifts an existing lock.
    pub(super) fn is_stale_rotation_credential_rejection(
        &self,
        lease: &ActiveLease,
        failure: &FailureReport,
        now: u64,
    ) -> bool {
        if lease.node_type != NodeType::ClaudeVm {
            return false;
        }
        let revoked = matches!(failure.http_status, 400 | 403)
            && matches!(
                failure.error_signature.as_deref().map(str::trim),
                Some("oauth_revoked" | "invalid_grant" | "oauth_invalid_grant" | "token_revoked")
            );
        if failure.http_status != 401 && !revoked {
            return false;
        }
        if !matches!(
            health::infer_error_class(failure),
            ErrorClass::PermanentBan | ErrorClass::AuthError
        ) {
            return false;
        }
        // Never hold the `nodes` shard lock while taking `NodeMutable`.
        let Some(rt) = self.nodes.get(&lease.node_key).map(|rt| Arc::clone(&rt)) else {
            return false;
        };
        let rotated_at_ms = rt.inner.lock().credential_rotated_at_ms;
        rotated_at_ms.is_some_and(|rotated| lease.created_at_ms < rotated && rotated <= now)
    }

    fn apply_failure_with_health_inner(
        &self,
        lease: &ActiveLease,
        failure: &FailureReport,
        snap: &IndexedSnapshot,
        now: u64,
    ) -> FailureVerdict {
        let _guard = self.health_tracker.lock_codex(&lease.node_key);
        // Resolve both lease and snapshot under the topology stripe lock so rebinding stays atomic.
        let mut bound;
        let lease = if lease.node_type == NodeType::CodexVm {
            let Some(owner) = self
                .health_tracker
                .resolve(&lease.node_key, &lease.codex_grant)
            else {
                return FailureVerdict::Recorded;
            };
            if self
                .config
                .load()
                .codex_grant(&lease.node_key)
                .and_then(|g| owner.resolve(&lease.node_key, &g))
                .is_none()
            {
                return FailureVerdict::Recorded;
            }
            if owner == lease.codex_grant {
                lease
            } else {
                bound = lease.clone();
                bound.codex_grant = owner;
                &bound
            }
        } else {
            lease
        };
        let mode = snap
            .raw
            .credential_health
            .mode_for_node_type(lease.node_type);
        let eff_class = health::infer_error_class(failure);
        if self.stale_credential_failure(lease, eff_class, failure.http_status) {
            return FailureVerdict::Recorded;
        }
        if mode == CredentialHealthMode::Off
            || health::is_request_scoped_failure(lease.node_type, failure)
            || health::is_c_class_soft_backoff_failure(lease.node_type, failure)
            || health::is_kernel_local_cooldown(lease.node_type, failure)
            || (lease.node_type != NodeType::GeminiEnv
                && health::is_single_model_capacity_rate_limit_failure(failure))
        {
            return health::apply_failure(
                lease,
                failure,
                Some(snap),
                &self.nodes,
                &self.poison_tracker,
                &self.provider_last_healthy,
                &self.sink_seq,
                &self.delta_ring,
                &self.events,
                now,
            );
        }

        if mode == CredentialHealthMode::Shadow {
            let fv = health::apply_failure(
                lease,
                failure,
                Some(snap),
                &self.nodes,
                &self.poison_tracker,
                &self.provider_last_healthy,
                &self.sink_seq,
                &self.delta_ring,
                &self.events,
                now,
            );
            let (legacy_sched, legacy_reason) = self
                .nodes
                .get(&lease.node_key)
                .map(|rt| {
                    let st = rt.inner.lock();
                    let sched = st.effective_schedulable()
                        && !st.permanent_unschedulable
                        && st.node_cooldown_until_ms <= now;
                    let reason = st
                        .permanent_reason
                        .clone()
                        .or_else(|| st.node_cooldown_reason.clone())
                        .or_else(|| st.unschedulable_reason.clone());
                    (sched, reason)
                })
                .unwrap_or((true, None));
            let _ = self.health_tracker.observe_http_failure(
                lease.node_type,
                &lease.node_key,
                lease.model.as_str(),
                lease.quota_group.as_deref(),
                failure,
                eff_class,
                &snap.raw,
                &self.delta_ring,
                now,
                legacy_sched,
                legacy_reason,
            );
            return fv;
        }

        // Run health tracker outside `NodeMutable` locks first.
        let (legacy_sched, legacy_reason) = self
            .nodes
            .get(&lease.node_key)
            .map(|rt| {
                let st = rt.inner.lock();
                (st.effective_schedulable(), st.unschedulable_reason.clone())
            })
            .unwrap_or((true, None));
        let outcome = self.health_tracker.observe_http_failure(
            lease.node_type,
            &lease.node_key,
            lease.model.as_str(),
            lease.quota_group.as_deref(),
            failure,
            eff_class,
            &snap.raw,
            &self.delta_ring,
            now,
            legacy_sched,
            legacy_reason,
        );

        if eff_class == ErrorClass::PermanentBan && outcome.breaker_tripped {
            // Fleet breaker tripped: downgrade ban signal to sink-only `Transport` (no 30s transient ban).
            let mut adjusted = failure.clone();
            adjusted.error_class = ErrorClass::Transport;
            adjusted.retry_after_sec = Some(0);
            return health::apply_failure(
                lease,
                &adjusted,
                Some(snap),
                &self.nodes,
                &self.poison_tracker,
                &self.provider_last_healthy,
                &self.sink_seq,
                &self.delta_ring,
                &self.events,
                now,
            );
        }

        if outcome.accepted == 0
            && failure.http_status == 503
            && failure.upstream_reason.as_deref() == Some("MODEL_CAPACITY_EXHAUSTED")
        {
            return FailureVerdict::Recorded;
        }

        if !outcome.breaker_tripped {
            if let Some(ref v) = outcome.verdict {
                match v.credential {
                    credential_health::CredentialState::Revoked
                        if matches!(lease.node_type, NodeType::ClaudeVm | NodeType::CodexVm)
                            && matches!(
                                eff_class,
                                ErrorClass::PermanentBan | ErrorClass::AuthError
                            ) =>
                    {
                        self.apply_health_verdict_to_node(&lease.node_key, v);
                        self.events.emit(
                            SchedulerEventKind::NodeCooldown,
                            Some(lease.resolved_pool_id.clone()),
                            Some(lease.node_key.clone()),
                            Some(lease.request_id.clone()),
                            Some("oauth_revoked".to_owned()),
                        );
                        return FailureVerdict::Recorded;
                    }
                    credential_health::CredentialState::SuspectedBan { until_ms, .. }
                        if matches!(
                            eff_class,
                            ErrorClass::PermanentBan | ErrorClass::AuthError
                        ) =>
                    {
                        if let Some(rt) = self.nodes.get(&lease.node_key) {
                            let mut st = rt.inner.lock();
                            if st
                                .codex_grant
                                .as_ref()
                                .is_some_and(|g| g != &lease.codex_grant)
                            {
                                return FailureVerdict::Recorded;
                            }
                            if st.node_cooldown_until_ms <= now
                                || until_ms >= st.node_cooldown_until_ms
                            {
                                st.node_cooldown_until_ms = until_ms;
                                st.node_cooldown_reason =
                                    Some(CompactString::const_new("ban_suspected"));
                            }
                            st.sync_fast(&rt.fast);
                        }
                        self.events.emit(
                            SchedulerEventKind::NodeCooldown,
                            Some(lease.resolved_pool_id.clone()),
                            Some(lease.node_key.clone()),
                            Some(lease.request_id.clone()),
                            Some(format!("ban_suspected until_ms={until_ms}")),
                        );
                        return FailureVerdict::Recorded;
                    }
                    credential_health::CredentialState::Banned
                        if eff_class == ErrorClass::AuthError =>
                    {
                        if let Some(rt) = self.nodes.get(&lease.node_key) {
                            let mut st = rt.inner.lock();
                            if st
                                .codex_grant
                                .as_ref()
                                .is_some_and(|g| g != &lease.codex_grant)
                            {
                                return FailureVerdict::Recorded;
                            }
                            st.permanent_unschedulable = true;
                            st.permanent_reason = Some(CompactString::const_new("account_banned"));
                            st.sync_fast(&rt.fast);
                        }
                        self.delta_ring
                            .record_penalty_upsert(scheduler_proto::NodePenaltyDto {
                                codex_grant: lease.codex_grant.clone(),
                                node_key: lease.node_key.clone(),
                                node_type: lease.node_type,
                                node_id: lease.node_id.clone(),
                                model_scope: CompactString::const_new("*"),
                                reason: CompactString::const_new("permanent_ban"),
                                cooldown_until_ms: u64::MAX / 2,
                                ladder_step: 0,
                                permanent: true,
                                updated_at_ms: now,
                            });
                        self.events.emit(
                            SchedulerEventKind::NodeCooldown,
                            Some(lease.resolved_pool_id.clone()),
                            Some(lease.node_key.clone()),
                            Some(lease.request_id.clone()),
                            Some("account_banned".to_owned()),
                        );
                        return FailureVerdict::Recorded;
                    }
                    credential_health::CredentialState::NeedsUserAction { action }
                        if matches!(
                            eff_class,
                            ErrorClass::PermanentBan | ErrorClass::AuthError
                        ) =>
                    {
                        self.apply_health_verdict_to_node(&lease.node_key, v);
                        self.events.emit(
                            SchedulerEventKind::NodeCooldown,
                            Some(lease.resolved_pool_id.clone()),
                            Some(lease.node_key.clone()),
                            Some(lease.request_id.clone()),
                            Some("needs_user_action".to_owned()),
                        );
                        if lease.node_type != NodeType::GeminiEnv
                            || action != credential_health::UserAction::Reauth
                        {
                            return FailureVerdict::Recorded;
                        }
                    }
                    _ => {}
                }
            }
        }

        if outcome.verdict.as_ref().is_some_and(|v| !v.quarantined) {
            if let Some(rt) = self.nodes.get(&lease.node_key) {
                let mut st = rt.inner.lock();
                if st.node_cooldown_reason.as_deref() == Some("ban_suspected")
                    && st.node_cooldown_until_ms <= now
                {
                    st.node_cooldown_until_ms = 0;
                    st.node_cooldown_reason = None;
                    st.sync_fast(&rt.fast);
                }
            }
        }

        health::apply_failure(
            lease,
            failure,
            Some(snap),
            &self.nodes,
            &self.poison_tracker,
            &self.provider_last_healthy,
            &self.sink_seq,
            &self.delta_ring,
            &self.events,
            now,
        )
    }

    fn track_transient_ban(&self, node_key: &NodeKey) {
        if self
            .nodes
            .get(node_key)
            .is_some_and(|rt| rt.inner.lock().has_transient_ban())
        {
            self.transient_bans.insert(node_key.clone(), ());
        }
    }

    pub(super) fn sweep_transient_bans(&self, now: u64) {
        let keys: Vec<NodeKey> = self
            .transient_bans
            .iter()
            .map(|e| e.key().clone())
            .collect();
        for nk in keys {
            if self.resolve_transient_ban(&nk, now) {
                self.try_handoff_for_node(&nk);
            }
        }
    }

    pub fn resolve_transient_ban(&self, node_key: &NodeKey, now: u64) -> bool {
        let Some(rt) = self.nodes.get(node_key).map(|r| Arc::clone(&r)) else {
            self.transient_bans.remove(node_key);
            return false;
        };
        let observed_until = {
            let st = rt.inner.lock();
            if !st.has_transient_ban() {
                drop(st);
                self.transient_bans.remove(node_key);
                return false;
            }
            if now < st.transient_ban_until_ms {
                return false;
            }
            st.transient_ban_until_ms
        };
        let snap = self.config.load();
        let node_cfg = snap.get_node(node_key);
        // Lock order: credential-health tracker strictly before `NodeMutable`.
        let enforce_decision = (self.credential_health_mode_for(node_key)
            == CredentialHealthMode::Enforce)
            .then(|| {
                let verdict = self.health_tracker.verdict_for(node_key, now);
                transient_ban::decide_enforce(verdict.as_ref(), now)
            });
        let mut st = rt.inner.lock();
        if st.transient_ban_until_ms != observed_until {
            return false;
        }
        let decision =
            enforce_decision.unwrap_or_else(|| transient_ban::decide_fallback(&st, node_cfg, now));
        let was_half_open = st.transient_ban_hold == Some(TransientBanHold::HalfOpen);
        let before = (
            st.transient_ban_until_ms,
            st.transient_ban_hold.clone(),
            st.transient_ban_wait,
        );
        let became_dispatchable = match decision {
            transient_ban::BanExpiryDecision::Release => {
                st.clear_transient_ban();
                true
            }
            transient_ban::BanExpiryDecision::WaitUntil { until_ms, reason } => {
                st.transient_ban_until_ms = until_ms;
                st.transient_ban_hold = None;
                st.transient_ban_wait = Some(reason);
                st.ban_probe_lease = None;
                false
            }
            transient_ban::BanExpiryDecision::HalfOpen => {
                st.transient_ban_hold = Some(TransientBanHold::HalfOpen);
                !was_half_open
            }
            transient_ban::BanExpiryDecision::Held(reason) => {
                st.transient_ban_hold = Some(TransientBanHold::Held(reason));
                st.ban_probe_lease = None;
                false
            }
        };
        let released = !st.has_transient_ban();
        let changed = before
            != (
                st.transient_ban_until_ms,
                st.transient_ban_hold.clone(),
                st.transient_ban_wait,
            );
        st.sync_fast(&rt.fast);
        drop(st);
        if released {
            self.transient_bans.remove(node_key);
        }
        if let transient_ban::BanExpiryDecision::WaitUntil { until_ms, .. } = decision {
            self.cooldown_wakeups.schedule(until_ms, node_key.clone());
        }
        if changed {
            let detail = match decision {
                transient_ban::BanExpiryDecision::Release => "released".to_owned(),
                transient_ban::BanExpiryDecision::HalfOpen => "half_open".to_owned(),
                transient_ban::BanExpiryDecision::WaitUntil { until_ms, reason } => {
                    format!("wait_until={until_ms} reason={reason}")
                }
                transient_ban::BanExpiryDecision::Held(reason) => format!("held={reason}"),
            };
            self.events.emit(
                SchedulerEventKind::NodeCooldown,
                None,
                Some(node_key.clone()),
                None,
                Some(format!("transient_ban_expiry {detail}")),
            );
        }
        became_dispatchable
    }

    pub(super) fn schedule_node_wakeup_if_needed(&self, node_key: &NodeKey, now_ms: u64) {
        if let Some(rt) = self.nodes.get(node_key) {
            if let Some(until_ms) = health::earliest_wakeup_for_node(&rt, now_ms) {
                self.cooldown_wakeups.schedule(until_ms, node_key.clone());
            }
        }
    }

    pub fn process_due_cooldown_wakeups(&self) -> usize {
        let now = self.now_ms();
        let due = self.cooldown_wakeups.pop_due(now);
        if due.is_empty() {
            return 0;
        }
        for nk in &due {
            self.resolve_transient_ban(nk, now);
            if let Some(rt) = self.nodes.get(nk) {
                let mut st = rt.inner.lock();
                if st.recovery_warmup_until_ms > 0 && st.recovery_warmup_until_ms <= now {
                    st.recovery_warmup_max_concurrency = None;
                    st.recovery_warmup_until_ms = 0;
                    st.sync_fast(&rt.fast);
                }
            }
            self.try_handoff_for_node(nk);
            self.schedule_node_wakeup_if_needed(nk, now);
        }
        self.try_handoff_all_waiting_pools();
        due.len()
    }

    pub fn clear_codex_quota_penalty(
        &self,
        key: &str,
        grant: &scheduler_proto::CodexGrant,
        until: u64,
    ) -> bool {
        let Some(rt) = self.nodes.get(key) else {
            return false;
        };
        let mut st = rt.inner.lock();
        if st.codex_grant.as_ref() != Some(grant)
            || st.permanent_unschedulable
            || st.node_cooldown_until_ms != until
            || st.node_cooldown_reason.as_deref() != Some("quota_exhausted")
        {
            return false;
        }
        st.node_cooldown_until_ms = 0;
        st.node_cooldown_reason = None;
        st.node_cooldown_step = 0;
        if st.sink_is_rate_limit {
            st.sink_seq = 0;
            st.sink_is_rate_limit = false;
            st.sink_expires_at_ms = 0;
        }
        st.sync_fast(&rt.fast);
        drop(st);
        drop(rt);
        let node_key = scheduler_proto::NodeKey::from(key);
        self.delta_ring
            .record_penalty_delete(scheduler_proto::PenaltyDeleteKeyDto {
                node_key: node_key.clone(),
                model_scope: "*".into(),
                codex_grant: grant.clone(),
            });
        self.try_handoff_for_node(&node_key);
        true
    }

    pub fn unrest(&self, req: UnrestRequest) -> UnrestResponse {
        let grant = self
            .config
            .load()
            .codex_grant(&req.node_key)
            .unwrap_or_default();
        self.unrest_for_grant(req, &grant)
    }

    pub fn unrest_for_grant(
        &self,
        req: UnrestRequest,
        grant: &scheduler_proto::CodexGrant,
    ) -> UnrestResponse {
        let guard = self.health_tracker.lock_codex(&req.node_key);
        if !self.health_tracker.accepts(&req.node_key, grant)
            || (!req.credential_replaced && self.identity_drift_locked(&req.node_key))
        {
            return UnrestResponse {
                ok: false,
                node_key: req.node_key,
                cleared_cooldowns: 0,
                sink_cleared: false,
            };
        }
        let now = self.now_ms();
        let resp = health::unrest_node(
            &self.nodes,
            &self.delta_ring,
            &self.events,
            &req.node_key,
            req.model_scope.as_deref(),
            req.permanent_only,
        );
        if req.credential_replaced {
            self.reset_credential(
                &HealthCredentialReplacedRequest {
                    node_key: req.node_key.clone(),
                    channel: None,
                    source: None,
                    observed_at_ms: Some(now),
                },
                now,
            );
            if self.health_tracker.uses_gemini_model_test(&req.node_key)
                && let Some(v) = self.health_tracker.verdict_for(&req.node_key, now)
            {
                self.apply_health_verdict_to_node(&req.node_key, &v);
            }
        } else {
            let clear_ban = req.clear_ban || req.permanent_only;
            let _ = self.health_tracker.clear_recoverable_node(
                &req.node_key,
                clear_ban,
                &self.delta_ring,
                now,
            );
            if self.health_tracker.uses_gemini_model_test(&req.node_key)
                && let Some(v) = self.health_tracker.verdict_for(&req.node_key, now)
            {
                self.apply_health_verdict_to_node(&req.node_key, &v);
            }
        }
        if resp.cleared_cooldowns > 0 {
            self.persistence_wake.notify_one();
        }
        drop(guard);
        self.try_handoff_for_node(&req.node_key);
        resp
    }

    pub fn identity_drift_locked(&self, node_key: &str) -> bool {
        self.nodes.get(node_key).is_some_and(|rt| {
            let st = rt.inner.lock();
            st.dataplane_locked_unschedulable
                && st.unschedulable_reason.as_deref() == Some("identity_drift")
        })
    }
}
