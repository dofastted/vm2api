use super::{
    CodexTurn, SELECTION_PROBE_LIMIT, SchedulerEngine, SelectionProbeBudget, WaitablePoolPlan,
    combine_req_deadline, compute_dynamic_retry_after, remaining_deadline_ms,
};
use crate::admission::{self, AdmittedCandidate};
use crate::affinity;
use crate::health::{self, FailureVerdict};
use crate::idle_first::{self, Occupancy};
use crate::lease::SessionAncestor;
use crate::quality_stats::{self, NodeQuality, QualityStats};
use crate::session_gate::GateHoldGuard;
use crate::snapshot::IndexedSnapshot;
use crate::tier_rank;
use compact_str::CompactString;
use scheduler_proto::{
    AcquireRequest, AcquireResponse, AffinityWhy, DecisionExplain, ExcludeReason, ExcludedEntry,
    ExplainResponse, IntraTierStrategy, LeaseId, MemberRole, ModelFamily, NodeKey, NodeType,
    PoolConfig, PoolId, PoolMemberConfig, QueueKind, RequestId, ScheduleError, SchedulerEventKind,
    ScopedMachineKey, ScopedSessionKey, SessionOverflowPolicy, SlotSwitchCause, SlotSwitchExplain,
    StickyEscapeExplain, StickyEscapeReason, SwitchRequest,
};
use smallvec::SmallVec;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct SharedDepth(Arc<crate::pool_queue::PoolAdmissionQueue>);
impl Drop for SharedDepth {
    fn drop(&mut self) {
        self.0.release_depth_slot();
    }
}

fn should_wait_for_credit_check(req: &AcquireRequest, explain: &DecisionExplain) -> bool {
    // Image-only grants cannot be replanned across a topology sync caused by the read.
    !req.no_queue && req.api_key_scope.image_model_ids.is_none() && !explain.admitted_before_rank
}

impl SchedulerEngine {
    fn prioritize_session_account(
        &self,
        snap: &IndexedSnapshot,
        passes: &mut [PoolConfig],
        req: &AcquireRequest,
        now: u64,
    ) {
        let latest = passes
            .iter()
            .enumerate()
            .filter_map(|(index, pool)| {
                if !pool.session_sticky_enabled {
                    return None;
                }
                let (stick, _) = affinity::get_live_session_stick_with_legacy(
                    &self.session_sticks,
                    &pool.id,
                    req.model_family,
                    &req.api_key_scope.api_key_id,
                    &req.session_id,
                    req.legacy_session_id.as_ref(),
                    now,
                )?;
                if stick.node_type == NodeType::ApiEndpoint
                    || affinity::is_pool_node_hard_unavailable(
                        snap,
                        pool,
                        &stick.pinned_node,
                        &self.nodes,
                        now,
                    )
                {
                    return None;
                }
                Some((stick.generation, stick.last_seen_ms, index))
            })
            .max();
        if let Some((_, _, index)) = latest {
            passes[..=index].rotate_right(1);
        }
    }

    /// Turn the rows loaded at startup back into this session's sticky records.
    /// They carry no caller, so the first authorized session with that ID takes
    /// each row once. Child agents need a verified parent and stay on hints.
    fn restore_session_sticks(&self, snap: &IndexedSnapshot, req: &AcquireRequest, now: u64) {
        if self.route_hints.is_empty()
            || req.is_ephemeral_probe
            || req.session_id.is_empty()
            || req
                .parent_session_id
                .as_deref()
                .is_some_and(|p| !p.is_empty())
        {
            return;
        }
        for pool in &snap.raw.pools {
            if !snap.request_pool(pool, req).session_sticky_enabled
                || snap
                    .resolve_authorized_pool(&pool.id, &req.api_key_scope)
                    .is_err()
            {
                continue;
            }
            let hint = ScopedSessionKey::new(&pool.id, req.model_family, &req.session_id);
            let Some((_, row)) = self.route_hints.remove(&hint) else {
                continue;
            };
            if row.expires_at_ms <= now || !snap.is_enabled_member(&pool.id, &row.node_key) {
                continue;
            }
            let key = ScopedSessionKey::for_api_key(
                &pool.id,
                req.model_family,
                &req.api_key_scope.api_key_id,
                &req.session_id,
            );
            self.session_sticks
                .entry(key)
                .or_insert_with(|| affinity::SessionStick::from_dto(&row));
        }
    }

    fn check_image_attempt(
        &self,
        req: &AcquireRequest,
        lease_id: &LeaseId,
    ) -> Result<(), ScheduleError> {
        if let Some(lease) = self.leases.get(lease_id) {
            let scope = req
                .api_key_scope
                .image_model_ids
                .as_ref()
                .map(|_| &req.api_key_scope);
            if lease.image_scope.as_deref() != scope
                || (scope.is_some()
                    && (lease.resolved_pool_id != req.origin_pool_id
                        || lease.model != req.model
                        || lease.model_family != req.model_family))
            {
                return Err(ScheduleError::Forbidden("image_policy_conflict".into()));
            }
        }
        Ok(())
    }

    /// `/internal/v1/schedule/acquire`
    pub async fn acquire(&self, req: AcquireRequest) -> Result<AcquireResponse, ScheduleError> {
        self.acquire_with_deadline(req, None).await
    }

    /// `/internal/v1/schedule/acquire` bounded by an explicit caller deadline.
    pub async fn acquire_with_deadline(
        &self,
        req: AcquireRequest,
        explicit_deadline: Option<tokio::time::Instant>,
    ) -> Result<AcquireResponse, ScheduleError> {
        self.acquire_inner(req, false, explicit_deadline, None)
            .await
    }

    pub async fn acquire_with_codex_turn(
        &self,
        req: AcquireRequest,
        deadline: tokio::time::Instant,
        turn: Option<CodexTurn>,
    ) -> Result<AcquireResponse, ScheduleError> {
        self.acquire_inner(req, false, Some(deadline), turn).await
    }

    /// `/internal/v1/schedule/explain` (strictly read-only dry-run; never blocks SessionGate).
    pub async fn explain(&self, req: AcquireRequest) -> Result<ExplainResponse, ScheduleError> {
        match self.acquire_inner(req, true, None, None).await {
            Ok(resp) => Ok(ExplainResponse {
                ok: true,
                selected_node: Some(resp.selected_node),
                resolved_pool_id: Some(resp.resolved_pool_id),
                prompt_policy: Some(resp.prompt_policy),
                stood_in: resp.stood_in,
                preserve_machine_home: resp.preserve_machine_home,
                error_code: None,
                explain: resp.explain,
            }),
            Err(err) => {
                let code = err.code();
                match err {
                    ScheduleError::PoolExhausted { explain, .. }
                    | ScheduleError::PoolQueueFull { explain }
                    | ScheduleError::SessionNodeBusy { explain, .. }
                    | ScheduleError::NodeBusy { explain, .. } => Ok(ExplainResponse {
                        ok: false,
                        selected_node: None,
                        resolved_pool_id: None,
                        prompt_policy: None,
                        stood_in: false,
                        preserve_machine_home: false,
                        error_code: Some(code),
                        explain: *explain,
                    }),
                    other => Err(other),
                }
            }
        }
    }

    fn cached_acquire_reply(
        &self,
        req: &AcquireRequest,
    ) -> Result<Option<AcquireResponse>, ScheduleError> {
        let now = self.now_ms();
        let Some(hit) = self
            .idempotency
            .get(&(req.request_id.clone(), req.attempt_no))
        else {
            return Ok(None);
        };
        if now > hit.expires_at_ms {
            return Ok(None);
        }
        if self
            .leases
            .get(&hit.response.lease_id)
            .is_none_or(|lease| now >= lease.expires_at_ms)
        {
            return Err(ScheduleError::LeaseNotFound(
                "Cached attempt lease is no longer active; use a new request or attempt".to_owned(),
            ));
        }
        self.check_image_attempt(req, &hit.response.lease_id)?;
        if hit.response.keep_session_pin && self.is_codex_branch(&hit.response.lease_id) {
            let snap = self.config_snapshot();
            let pool = snap.resolve_authorized_pool(&req.origin_pool_id, &req.api_key_scope)?;
            let node = &hit.response.selected_node.node_key;
            if !self
                .leases
                .get(&hit.response.lease_id)
                .is_some_and(|lease| {
                    lease.session_key
                        == ScopedSessionKey::for_api_key(
                            &pool.id,
                            req.model_family,
                            &req.api_key_scope.api_key_id,
                            &req.session_id,
                        )
                        && lease.model == req.model
                        && lease.machine_id == req.machine_id
                        && snap.codex_grant(node).as_ref() == Some(&lease.codex_grant)
                })
                || !snap.get_node(node).is_some_and(|cfg| {
                    pool.members.iter().any(|member| {
                        member.node_key == *node
                            && admission::request_matches_static_node(pool, member, cfg, req)
                    })
                })
            {
                return Err(ScheduleError::Forbidden(
                    "codex_branch_scope_conflict".into(),
                ));
            }
        }
        let routes = &req.api_key_scope.resource_routes;
        if !routes.is_empty() {
            let id = &hit.response.resolved_pool_id;
            let key = &hit.response.selected_node.node_key;
            let allowed = if let Some(target) =
                req.jev_downgrade_pool_id.as_ref().filter(|p| !p.is_empty())
            {
                let snap = self.config_snapshot();
                let pool = snap.resolve_trusted_downgrade_pool(target, &req.api_key_scope)?;
                id == target
                    && hit.response.explain.is_downgraded
                    && snap.get_node(key).is_some_and(|node| {
                        pool.members.iter().any(|member| {
                            member.node_key == *key
                                && snap
                                    .excluded_from_virtual_by_exclusive_pool(
                                        &pool.id,
                                        &node.node_key,
                                        req,
                                    )
                                    .is_none()
                                && admission::request_matches_static_node(pool, member, node, req)
                        })
                    })
            } else {
                !hit.response.explain.is_downgraded
                    && routes
                        .iter()
                        .any(|route| route.pool_id == *id && route.node_keys.contains(key))
            };
            if !allowed {
                return Err(ScheduleError::Forbidden("resource_scope_conflict".into()));
            }
        }
        if req.api_key_scope.image_model_ids.is_some()
            && hit.response.explain.config_version != self.config_snapshot().config_version()
        {
            return Err(ScheduleError::Forbidden("image_policy_conflict".into()));
        }
        Ok(Some(hit.response.clone()))
    }

    pub(super) fn verified_parent(
        &self,
        req: &AcquireRequest,
        pool: &PoolConfig,
        now: u64,
    ) -> Option<ScopedSessionKey> {
        self.verified_lineage(req, pool, now).map(|(root, _)| root)
    }

    pub(super) fn verified_lineage(
        &self,
        req: &AcquireRequest,
        pool: &PoolConfig,
        now: u64,
    ) -> Option<(ScopedSessionKey, Option<Arc<SessionAncestor>>)> {
        let parent = req.parent_session_id.as_deref()?;
        if parent.is_empty() || parent == req.session_id {
            return None;
        }
        let key = ScopedSessionKey::for_api_key(
            &pool.id,
            req.model_family,
            &req.api_key_scope.api_key_id,
            parent,
        );
        // Removed VMs can still have draining leases, but no longer own parents in this pool.
        let config = self.config.load();
        // Before commit only the lease can link the caller's raw ID to a derived ID.
        for lease in self.leases.iter() {
            if lease.is_ephemeral_probe
                || lease.expires_at_ms <= now
                || lease.session_key.pool_id != key.pool_id
                || lease.session_key.model_family != key.model_family
                || lease.session_key.api_key_id != key.api_key_id
                || !config.is_enabled_member(&pool.id, &lease.node_key)
            {
                continue;
            }
            let root = lease
                .parent_session_key
                .as_ref()
                .unwrap_or(&lease.session_key);
            let path = if root == &key {
                None
            } else if lease.session_key == key || lease.raw_session_id.as_deref() == Some(parent) {
                Some(Arc::new(SessionAncestor {
                    session_id: lease.session_key.session_id.clone(),
                    raw: lease.raw_session_id.clone(),
                    parent: lease.ancestors.clone(),
                }))
            } else if let Some(ancestor) = lease.ancestors.as_ref().and_then(|p| p.find(parent)) {
                // A sibling inherits only the path up from its declared parent.
                Some(ancestor)
            } else {
                continue;
            };
            return (root.session_id != req.session_id).then(|| (root.clone(), path));
        }
        // A completed intermediate is only a link. Authority comes from the
        // root's live leases (including descendants) or its recently finished turn.
        let (root, path) = self
            .session_links
            .get(&key)
            .filter(|link| link.expires_at_ms > now)
            .map(|link| (link.root.clone(), Some(link.path.clone())))
            .unwrap_or((key, None));
        if root.session_id == req.session_id {
            return None;
        }
        if self.leases.iter().any(|lease| {
            !lease.is_ephemeral_probe
                && lease.expires_at_ms > now
                && (lease.session_key == root || lease.parent_session_key.as_ref() == Some(&root))
                && config.is_enabled_member(&pool.id, &lease.node_key)
        }) {
            return Some((root, path));
        }
        let retained = self.session_sticks.get(&root).is_some_and(|stick| {
            let serving = stick.stand_in_node.as_ref().unwrap_or(&stick.pinned_node);
            pool.session_sticky_enabled
                && config.is_enabled_member(&pool.id, serving)
                && stick.is_primary
                && stick.idle
                && stick.expires_at_ms > now
                && stick.last_seen_ms.saturating_add(pool.idle_window_ms()) > now
                && self.nodes.get(serving).is_some_and(|node| {
                    !node.inner.lock().active_session_parents.contains_key(&root)
                })
        });
        retained.then_some((root, path))
    }

    // Consume even on an uncontended retry. Another turn with the same session
    // but different history cannot take this one-shot hint.
    fn take_cancelled_turn(&self, key: &ScopedSessionKey, turn: Option<CodexTurn>) -> bool {
        let Some(CodexTurn::Text { current, previous }) = turn else {
            return false;
        };
        let now = self.now_ms();
        let mut turns = self.cancelled_turns.lock();
        let Some(cancelled) = turns.get(key) else {
            return false;
        };
        if cancelled.holder.is_some()
            || (cancelled.history != current && Some(cancelled.history) != previous)
        {
            return false;
        }
        let live = cancelled.expires_at_ms > now;
        turns.remove(key);
        live
    }

    // Message IDs can name server output. The only parallel destination is the
    // very same grant, on a separate kernel connection, with ordinary capacity.
    #[allow(clippy::too_many_arguments)]
    async fn try_codex_branch(
        &self,
        snap: &IndexedSnapshot,
        pool: &PoolConfig,
        key: &ScopedSessionKey,
        req: &AcquireRequest,
        turn: CodexTurn,
        started: Instant,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Option<AcquireResponse>, ScheduleError> {
        let CodexTurn::Cli {
            current,
            prefix: Some(prefix),
            interrupted,
        } = turn
        else {
            return Ok(None);
        };
        let now = self.now_ms();
        let proof = {
            let mut turns = self.cancelled_turns.lock();
            let Some(saved) = turns.get(key) else {
                return Ok(None);
            };
            if saved.history != prefix || saved.holder.is_none() != interrupted {
                return Ok(None);
            }
            // A matching uncontended request consumes the proof as well.
            turns
                .remove(key)
                .expect("entry checked under the same lock")
        };
        if proof.expires_at_ms <= now
            || pool.session_overflow_policy == SessionOverflowPolicy::Strict
            || !pool.session_sticky_enabled
            || req.is_admin_diagnostic
            || req.jev_downgrade_pool_id.is_some()
            || req.api_key_scope.image_model_ids.is_some()
            || remaining_deadline_ms(deadline) == Some(0)
            || !proof.grant.account_key.starts_with("openai:")
            || snap.codex_grant(&proof.node).as_ref() != Some(&proof.grant)
            || (!req.api_key_scope.resource_routes.is_empty()
                && !req
                    .api_key_scope
                    .resource_routes
                    .iter()
                    .any(|route| route.pool_id == pool.id && route.node_keys.contains(&proof.node)))
        {
            return Ok(None);
        }
        let Some(holder) = self.session_gates.holder_without_waiters(key) else {
            return Ok(None);
        };
        if proof.holder.is_some_and(|h| h != holder) {
            return Ok(None);
        }
        let owns_gate = |lease: &super::ActiveLease| {
            lease.committed
                && !lease.strict_session_overflow
                && lease.session_key == *key
                && lease.node_key == proof.node
                && lease.codex_grant == proof.grant
                && lease
                    .gate_hold
                    .as_ref()
                    .is_some_and(|(k, t)| k == key && *t == holder)
                && lease.expires_at_ms > self.now_ms()
        };
        let Some(id) = self
            .leases
            .iter()
            .find_map(|l| owns_gate(&l).then(|| l.lease_id.clone()))
        else {
            return Ok(None);
        };
        let (candidates, _, _) = admission::filter_members_detailed_with_recovery_window(
            snap,
            pool,
            req,
            &self.nodes,
            Some(&self.daily_ledger),
            Some(&self.daily_image_ledger),
            now,
            None,
            None,
            self.pool_last_probe_ts(&pool.id),
            0,
            false,
            Some(&self.account_caps),
        );
        if self.reserved_headroom_blocks_request(req, &candidates, false) {
            return Ok(None);
        }
        let Some(candidate) = candidates
            .into_iter()
            .find(|c| c.node_key == proof.node && Self::healthy_codex_stand_in(c))
        else {
            return Ok(None);
        };
        // The board and local CAS both consult this limit. A parallel branch
        // cannot spend sticky overflow, evict seats, or join a capacity queue.
        let mut node = candidate.node_cfg.clone();
        node.capacity.sticky_overflow = 0;
        let cand = AdmittedCandidate {
            node_cfg: &node,
            ..candidate
        };
        let mut explain = DecisionExplain::new(
            &req.request_id,
            snap.config_version(),
            &req.origin_pool_id,
            &pool.id,
            &req.model,
            false,
            req.machine_id.is_some(),
            req.session_id_source.clone(),
        );
        let mut budget = SelectionProbeBudget::default();
        let reserve = self.try_reserve_candidate(
            &mut budget,
            &mut explain,
            snap,
            pool,
            &cand,
            req,
            key,
            false,
            true,
            false,
            false,
            now,
        );
        let slot = match deadline {
            Some(until) => tokio::time::timeout_at(until, reserve)
                .await
                .map_err(|_| ScheduleError::SessionQueueTimeout)?,
            None => reserve.await,
        };
        let mut slot = match slot {
            Ok(Some(slot)) => slot,
            Ok(None) | Err(ScheduleError::PoolExhausted { .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        if self.session_gates.holder_without_waiters(key) != Some(holder)
            || !self.leases.get(&id).is_some_and(|l| owns_gate(&l))
            || self.config_snapshot().config_version() != snap.config_version()
            || remaining_deadline_ms(deadline) == Some(0)
        {
            self.rollback_reserved_slot(&slot);
            return Ok(None);
        }
        slot.publication = crate::lease::SessionPublication::CodexBranch {
            holder,
            followup: interrupted.then_some(current),
        };
        explain.set_affinity(AffinityWhy::SessionHit, &proof.node);
        Ok(Some(self.finalize_reserved_slot(
            slot,
            &node,
            snap,
            pool,
            req,
            true,
            &mut None,
            0,
            explain,
            false,
            started,
            SchedulerEventKind::LeaseAcquired,
        )))
    }

    async fn acquire_inner(
        &self,
        mut req: AcquireRequest,
        dry_run: bool,
        explicit_deadline: Option<tokio::time::Instant>,
        turn: Option<CodexTurn>,
    ) -> Result<AcquireResponse, ScheduleError> {
        let t_total = Instant::now();
        let req_deadline = combine_req_deadline(explicit_deadline, req.max_wait_ms);

        if !admission::valid_image_scope(&req) {
            return Err(ScheduleError::Forbidden("image_policy_conflict".into()));
        }
        if !dry_run {
            if let Some(reply) = self.cached_acquire_reply(&req)? {
                return Ok(reply);
            }
        }

        let snap = self
            .ensure_fresh_snapshot(req.min_config_version, req_deadline)
            .await?;

        // 1. Fail-Closed authorization on origin_pool_id + trusted JEV downgrade pool check.
        let origin_pool = snap.resolve_authorized_pool(&req.origin_pool_id, &req.api_key_scope)?;
        let (start_pool, is_downgraded) = match req
            .jev_downgrade_pool_id
            .as_deref()
            .filter(|_| req.api_key_scope.image_model_ids.is_none())
        {
            Some(dp_id) if !dp_id.is_empty() => (
                snap.resolve_trusted_downgrade_pool(dp_id, &req.api_key_scope)?,
                true,
            ),
            _ => (origin_pool, false),
        };

        let start_pool = snap.request_pool(start_pool, &req);
        // The gate is scoped to the entry pool. Preserve the declared ID for every
        // fallback, switch and queue handoff to verify in its own namespace.
        let gate_parent = self
            .verified_parent(&req, start_pool, self.now_ms())
            .map(|key| key.session_id);

        // 2. Admin diagnostic pin_node_key bypass (strictly requires is_admin_diagnostic=true).
        if let Some(pin_key) = req.pin_node_key.as_deref().filter(|s| !s.is_empty()) {
            if !req.is_admin_diagnostic {
                return Err(ScheduleError::Forbidden(
                    "pin_node_key requires is_admin_diagnostic=true".to_owned(),
                ));
            }
            return self
                .acquire_pinned(&snap, start_pool, pin_key, &req, dry_run, t_total)
                .await;
        }

        // 3. Entry Atomic FIFO SessionGate (before any slot reservation).
        //    Empty/whitespace `session_id` bypasses SessionGate (matching sticky/recent-session
        //    guards) so sessionless requests never serialize an entire `(pool, model_family)`.
        let has_session_id = !req.session_id.trim().is_empty();
        let gate_key = ScopedSessionKey::for_api_key(
            &start_pool.id,
            req.model_family,
            &req.api_key_scope.api_key_id,
            &req.session_id,
        );
        let t_gate = tokio::time::Instant::now();
        let is_claude_tool_continuation =
            req.model_family == ModelFamily::Claude && req.has_trailing_tool_results;
        let gate_timeout_ms = if start_pool.session_queue_timeout_ms == 0 {
            scheduler_proto::DEFAULT_SESSION_QUEUE_TIMEOUT_MS
        } else {
            start_pool.session_queue_timeout_ms
        };
        let gate_deadline = combine_req_deadline(req_deadline, Some(gate_timeout_ms));
        let mut gate_wait_ms = 0u64;
        let mut session_gate_overflow_node: Option<NodeKey> = None;
        let mut early_spill = false;
        let mut gate_guard: Option<GateHoldGuard> = if !dry_run
            && !req.is_ephemeral_probe
            && !req.skip_session_gate
            && has_session_id
        {
            const SESSION_GATE_OVERFLOW_WAIT_CAP_MS: u64 = 15_000;
            let responses =
                req.model_family == ModelFamily::Openai && req.protocol == "openai_responses";
            if responses
                && req.attempt_no == 1
                && !req.is_tool_continuation
                && !req.has_trailing_tool_results
                && !req.input_audio
                && req.codex_response_node.is_none()
                && req.parent_session_id.is_none()
                && let Some(cli @ CodexTurn::Cli { .. }) = turn
                && let Some(reply) = self
                    .try_codex_branch(
                        &snap,
                        start_pool,
                        &gate_key,
                        &req,
                        cli,
                        t_total,
                        req_deadline,
                    )
                    .await?
            {
                return Ok(reply);
            }
            let serial = responses
                && (matches!(turn, Some(CodexTurn::Serial | CodexTurn::Cli { .. }))
                    || req.is_tool_continuation
                    || req.has_trailing_tool_results
                    || req.codex_response_node.is_some());
            let resuming = responses
                && !serial
                && req.attempt_no == 1
                && !req.input_audio
                && req.parent_session_id.is_none()
                && self.take_cancelled_turn(&gate_key, turn);
            req.self_contained_responses |= resuming;
            let gate_rem = remaining_deadline_ms(req_deadline);
            let g = if gate_rem == Some(0) {
                match self.session_gates.try_acquire(&gate_key) {
                    Some(g) => Some(g),
                    None => {
                        self.session_gates.record_timeout();
                        self.log_session_queue_timeout(
                            &req,
                            &gate_key,
                            0,
                            t_gate.elapsed().as_millis() as u64,
                        );
                        return Err(ScheduleError::SessionQueueTimeout);
                    }
                }
            } else {
                let timeout_ms = match gate_rem {
                    Some(rem) if is_claude_tool_continuation => rem,
                    Some(rem) => gate_timeout_ms.min(rem),
                    None => gate_timeout_ms,
                };
                let allow_gate_overflow =
                    !serial && start_pool.session_overflow_policy != SessionOverflowPolicy::Strict;
                let normal_wait_ms = if allow_gate_overflow {
                    timeout_ms.min(SESSION_GATE_OVERFLOW_WAIT_CAP_MS)
                } else {
                    timeout_ms
                };
                let first_wait_ms = self
                    .early_spill_wait_ms(&snap, start_pool, &gate_key, &req)
                    .filter(|_| allow_gate_overflow)
                    // Keep the normal FIFO enqueue and the mandatory switch buffer.
                    .map(|wait| if resuming { 1 } else { wait })
                    .filter(|wait| {
                        wait.saturating_add(start_pool.slot_switch_enqueue_buffer_ms.max(1))
                            < normal_wait_ms
                    })
                    .unwrap_or(normal_wait_ms);
                match self
                    .session_gates
                    .acquire_for_parent(
                        &gate_key,
                        gate_parent.as_deref(),
                        false,
                        start_pool.session_queue_max,
                        first_wait_ms,
                    )
                    .await
                {
                    Ok(g) => Some(g),
                    Err(ScheduleError::SessionQueueTimeout) => {
                        let remaining_ms = match remaining_deadline_ms(req_deadline) {
                            Some(rem) => timeout_ms.saturating_sub(first_wait_ms).min(rem),
                            None => timeout_ms.saturating_sub(first_wait_ms),
                        };
                        let overflow_holder = if allow_gate_overflow {
                            self.find_committed_session_gate_overflow_holder(
                                &snap, start_pool, &gate_key, &req,
                            )
                        } else {
                            None
                        };
                        if let Some(holder_nk) = overflow_holder {
                            let wait_ms = t_gate.elapsed().as_millis() as u64;
                            tracing::warn!(
                                request_id = %req.request_id,
                                gate_key = %gate_key,
                                holder_node_key = %holder_nk,
                                timeout_ms,
                                wait_ms,
                                "session FIFO queue waited on committed long turn; overflowing to stand-in slot"
                            );
                            session_gate_overflow_node = Some(holder_nk);
                            early_spill = first_wait_ms < normal_wait_ms;
                            None
                        } else if remaining_ms > 0 {
                            match self
                                .session_gates
                                .acquire_for_parent(
                                    &gate_key,
                                    gate_parent.as_deref(),
                                    false,
                                    start_pool.session_queue_max,
                                    remaining_ms,
                                )
                                .await
                            {
                                Ok(g) => Some(g),
                                Err(ScheduleError::SessionQueueTimeout) => {
                                    let late_overflow_holder = if allow_gate_overflow {
                                        self.find_committed_session_gate_overflow_holder(
                                            &snap, start_pool, &gate_key, &req,
                                        )
                                    } else {
                                        None
                                    };
                                    if let Some(holder_nk) = late_overflow_holder {
                                        let wait_ms = t_gate.elapsed().as_millis() as u64;
                                        tracing::warn!(
                                            request_id = %req.request_id,
                                            gate_key = %gate_key,
                                            holder_node_key = %holder_nk,
                                            timeout_ms,
                                            wait_ms,
                                            "session FIFO queue timed out on committed holder; overflowing to stand-in slot"
                                        );
                                        session_gate_overflow_node = Some(holder_nk);
                                        None
                                    } else {
                                        self.log_session_queue_timeout(
                                            &req,
                                            &gate_key,
                                            timeout_ms,
                                            t_gate.elapsed().as_millis() as u64,
                                        );
                                        return Err(ScheduleError::SessionQueueTimeout);
                                    }
                                }
                                Err(err) => return Err(err),
                            }
                        } else {
                            self.log_session_queue_timeout(
                                &req,
                                &gate_key,
                                timeout_ms,
                                t_gate.elapsed().as_millis() as u64,
                            );
                            return Err(ScheduleError::SessionQueueTimeout);
                        }
                    }
                    Err(err) => return Err(err),
                }
            };
            gate_wait_ms = t_gate.elapsed().as_millis() as u64;
            g
        } else {
            None
        };

        // R5: a SessionGate overflow moves the turn onto a stand-in slot, so it is a slot switch
        // and waits out the enqueue buffer before it may be dispatched.
        if let Some(holder_node) = session_gate_overflow_node {
            let Some(sw) = self
                .enter_slot_switch(
                    start_pool,
                    SlotSwitchCause::SessionGateOverflow,
                    req_deadline,
                )
                .await
            else {
                return Err(ScheduleError::SessionQueueTimeout);
            };
            let mut overflow_req = req.clone();
            overflow_req.no_queue |= early_spill;
            overflow_req.self_contained_responses &= early_spill;
            if !overflow_req.exclude_nodes.contains(&holder_node) {
                overflow_req.exclude_nodes.push(holder_node.clone());
            }
            let overflow = self
                .plan_and_reserve_holding_gate(
                    &snap,
                    start_pool,
                    is_downgraded,
                    &overflow_req,
                    None,
                    gate_wait_ms,
                    Some(holder_node),
                    dry_run,
                    t_total,
                    SchedulerEventKind::LeaseAcquired,
                    Some(sw),
                    req_deadline,
                )
                .await;
            if !matches!(overflow, Err(ScheduleError::PoolExhausted { .. })) {
                return overflow;
            }

            // A statically eligible stand-in can still be rejected at runtime. Resume the
            // original FIFO wait with the remaining budget (caller deadline for Claude tool
            // continuations when set, otherwise the SessionGate budget).
            let wait_deadline = if is_claude_tool_continuation {
                req_deadline.or(gate_deadline)
            } else {
                gate_deadline
            };
            let remaining_ms = remaining_deadline_ms(wait_deadline).unwrap_or(0);
            if remaining_ms == 0 {
                return Err(ScheduleError::SessionQueueTimeout);
            }
            gate_guard = Some(
                self.session_gates
                    .acquire_for_parent(
                        &gate_key,
                        gate_parent.as_deref(),
                        false,
                        start_pool.session_queue_max,
                        remaining_ms,
                    )
                    .await?,
            );
            gate_wait_ms = t_gate.elapsed().as_millis() as u64;
        }

        self.plan_and_reserve_holding_gate(
            &snap,
            start_pool,
            is_downgraded,
            &req,
            gate_guard,
            gate_wait_ms,
            None,
            dry_run,
            t_total,
            SchedulerEventKind::LeaseAcquired,
            None,
            req_deadline,
        )
        .await
    }

    /// `/internal/v1/schedule/switch`: Single-RTT atomic slot switch during Try Loop.
    /// Releases ONLY the old VM slot, records error / runs poison detection, triggers O(1) handoff,
    /// and inherits the exact immutable `(gate_key, gate_token)` WITHOUT releasing SessionGate!
    pub async fn switch(&self, req: SwitchRequest) -> Result<AcquireResponse, ScheduleError> {
        self.switch_with_deadline(req, None).await
    }

    /// `/internal/v1/schedule/switch` bounded by an explicit caller deadline.
    pub async fn switch_with_deadline(
        &self,
        req: SwitchRequest,
        explicit_deadline: Option<tokio::time::Instant>,
    ) -> Result<AcquireResponse, ScheduleError> {
        self.switch_with_observer(req, explicit_deadline, || {})
            .await
    }

    /// Snapshot attempt diagnostics after attribution, before the next lease may wait
    /// for the very cooldown that the failed attempt created.
    pub async fn switch_with_observer(
        &self,
        mut req: SwitchRequest,
        explicit_deadline: Option<tokio::time::Instant>,
        after_attribution: impl FnOnce(),
    ) -> Result<AcquireResponse, ScheduleError> {
        let t_total = Instant::now();
        let now = self.now_ms();
        let req_deadline = combine_req_deadline(explicit_deadline, req.next_attempt.max_wait_ms);
        if !admission::valid_image_scope(&req.next_attempt) {
            return Err(ScheduleError::Forbidden("image_policy_conflict".into()));
        }
        self.check_image_attempt(&req.next_attempt, &req.release_lease_id)?;
        if let Some(reply) = self.cached_acquire_reply(&req.next_attempt)? {
            return Ok(reply);
        }

        // 1. Pop old lease, free ONLY its node slot, and re-arm its immutable GateHoldGuard.
        let (old_lease, gate_guard) = self.release_node_slot_keeping_gate(&req.release_lease_id)?;
        if matches!(
            *old_lease.lifecycle.lock(),
            crate::lease::SessionPublication::CodexBranch { .. }
        ) {
            self.try_handoff_for_node(&old_lease.node_key);
            return Err(ScheduleError::SessionInFlight);
        }

        // 2. Apply failure attribution & poison detection BEFORE waking waiters on the failed node
        //    so any new cooldown/sink is already visible to woken waiters!
        let failure_snap = self.config.load();
        if let FailureVerdict::PoisonAbort(reason) =
            self.apply_failure_with_health(&old_lease, &req.failure, failure_snap.as_ref(), now)
        {
            self.try_handoff_for_node(&old_lease.node_key);
            return Err(ScheduleError::PoisonAbort { reason });
        }

        after_attribution();
        // Now schedule any new cooldown wakeup & trigger O(1) handoff for the freed node.
        self.schedule_node_wakeup_if_needed(&old_lease.node_key, now);
        self.try_handoff_for_node(&old_lease.node_key);

        // If failure made the node permanently/auth-unavailable (permanent ban / auth_error /
        // unschedulable), disconnect all sticky sessions and machine bindings pinned to it
        // immediately. A transient ban (30s on 5xx) is a slot switch for *this* request only: the
        // node comes back by itself, so the other sessions pinned to it keep their affinity. Same
        // rule as the release path (#4495); the switching lease's own pins are unbound below.
        let hard_unavail = self.is_node_hard_exclude_unavailable(
            &old_lease.node_key,
            Some(failure_snap.as_ref()),
            now,
        );
        if hard_unavail {
            self.unbind_sticks_for_unavailable_node(None, &old_lease.node_key);
        }

        // Transient ban is read before any later bookkeeping so the switch cause reflects the
        // failure that was just applied (R4: ban-triggered switches go through the switch queue).
        let old_node_banned = self
            .nodes
            .get(&old_lease.node_key)
            .is_some_and(|rt| rt.inner.lock().has_transient_ban());

        // 4-in-1 atomic sticky unbind (L1 session + held_seats + L2 machine) + watermark bump on node faults.
        let eff_class = health::infer_error_class(&req.failure);
        let is_c_class_soft =
            health::is_c_class_soft_backoff_failure(old_lease.node_type, &req.failure);
        let node_fault = !health::is_request_scoped_failure(old_lease.node_type, &req.failure)
            // A 401 from a lease that began before the slot's latest OAuth rotation reports the
            // token that rotation replaced (#4740), so it is not a fault of this node.
            && !self.is_stale_rotation_credential_rejection(&old_lease, &req.failure, now);
        // A slot that is only parked or in C-class soft backoff keeps its quality score and sticky pins.
        let penalise = node_fault
            && !is_c_class_soft
            && !health::is_kernel_local_cooldown(old_lease.node_type, &req.failure);
        if penalise {
            // R7: the failed attempt counts against the old node's quality EWMA.
            self.record_quality(&old_lease.node_key, false, None);
        }
        if penalise && !old_lease.strict_session_overflow && !old_lease.is_ephemeral_probe {
            self.unbind_lease_sticks_on_fault(&old_lease, now);
        }

        // Exclude the failed node on the next attempt:
        // - Hard faults (`PermanentBan`, `AuthError`, hard-unschedulable, or request/model mismatch)
        //   go into permanent `exclude_nodes`.
        // - Transient faults (429/529/503/timeout/quota, including R1 30s transient bans) go into
        //   `transient_tried_nodes` so Pass 1 skips them across all pools, while Pass 2
        //   (`PoolAdmissionQueue` wait) clears `transient_tried_nodes` to allow cooled/unbanned
        //   accounts to wake and serve the request!
        let hard_exclude_unavail = self.is_node_hard_exclude_unavailable(
            &old_lease.node_key,
            Some(failure_snap.as_ref()),
            now,
        );
        let hard_exclude = hard_exclude_unavail
            || matches!(
                eff_class,
                scheduler_proto::ErrorClass::PermanentBan | scheduler_proto::ErrorClass::AuthError
            )
            || !node_fault;
        if hard_exclude {
            if !req.next_attempt.exclude_nodes.contains(&old_lease.node_key) {
                req.next_attempt
                    .exclude_nodes
                    .push(old_lease.node_key.clone());
            }
        } else if !req.next_attempt.exclude_nodes.contains(&old_lease.node_key)
            && !req
                .next_attempt
                .transient_tried_nodes
                .contains(&old_lease.node_key)
        {
            req.next_attempt
                .transient_tried_nodes
                .push(old_lease.node_key.clone());
        }

        // 3. Plan & reserve holding the EXACT same SessionGate!
        let snap = self
            .ensure_fresh_snapshot(req.next_attempt.min_config_version, req_deadline)
            .await?;
        let origin_pool = snap.resolve_authorized_pool(
            &req.next_attempt.origin_pool_id,
            &req.next_attempt.api_key_scope,
        )?;
        let (start_pool, is_downgraded) = match req
            .next_attempt
            .jev_downgrade_pool_id
            .as_deref()
            .filter(|_| req.next_attempt.api_key_scope.image_model_ids.is_none())
        {
            Some(dp_id) if !dp_id.is_empty() => (
                snap.resolve_trusted_downgrade_pool(dp_id, &req.next_attempt.api_key_scope)?,
                true,
            ),
            _ => (origin_pool, false),
        };

        let start_pool = snap.request_pool(start_pool, &req.next_attempt);
        // Admin diagnostic `pin_node_key` must never fail over to another node during `switch()`.
        if let Some(pin_key) = req
            .next_attempt
            .pin_node_key
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            if !req.next_attempt.is_admin_diagnostic {
                return Err(ScheduleError::Forbidden(
                    "pin_node_key requires is_admin_diagnostic=true".to_owned(),
                ));
            }
            if req
                .next_attempt
                .exclude_nodes
                .iter()
                .any(|k| k.as_str() == pin_key)
            {
                let mut explain = DecisionExplain::new(
                    &req.next_attempt.request_id,
                    snap.config_version(),
                    &req.next_attempt.origin_pool_id,
                    &start_pool.id,
                    &req.next_attempt.model,
                    is_downgraded,
                    req.next_attempt.machine_id.is_some(),
                    req.next_attempt.session_id_source.clone(),
                );
                explain.excluded.push(ExcludedEntry {
                    pool_id: start_pool.id.clone(),
                    node: CompactString::from(pin_key),
                    reason: ExcludeReason::ExplicitExclude,
                    detail: "pinned_diagnostic_no_failover".to_owned(),
                    transient_ban: None,
                });
                explain.decide_us = t_total.elapsed().as_micros() as u64;
                return Err(ScheduleError::PoolExhausted {
                    retry_after_sec: None,
                    explain: Box::new(explain),
                });
            }
            return self
                .acquire_pinned(
                    &snap,
                    start_pool,
                    pin_key,
                    &req.next_attempt,
                    false,
                    t_total,
                )
                .await;
        }

        // R4/R5: the switch ticket waits out the enqueue buffer (after the 4-in-1 reset above)
        // before it may be dispatched to a new slot.
        let cause = if old_node_banned {
            SlotSwitchCause::TransientBan
        } else if eff_class == scheduler_proto::ErrorClass::RateLimit429
            || req.failure.http_status == 429
        {
            SlotSwitchCause::RateLimited
        } else {
            SlotSwitchCause::Failover
        };
        let Some(slot_switch) = self
            .enter_slot_switch(start_pool, cause, req_deadline)
            .await
        else {
            let mut explain = DecisionExplain::new(
                &req.next_attempt.request_id,
                snap.config_version(),
                &req.next_attempt.origin_pool_id,
                &start_pool.id,
                &req.next_attempt.model,
                is_downgraded,
                req.next_attempt.machine_id.is_some(),
                req.next_attempt.session_id_source.clone(),
            );
            explain.decide_us = t_total.elapsed().as_micros() as u64;
            return Err(ScheduleError::PoolExhausted {
                retry_after_sec: None,
                explain: Box::new(explain),
            });
        };

        self.plan_and_reserve_holding_gate(
            &snap,
            start_pool,
            is_downgraded,
            &req.next_attempt,
            gate_guard,
            0,
            None,
            false,
            t_total,
            SchedulerEventKind::LeaseSwitched,
            Some(slot_switch),
            req_deadline,
        )
        .await
    }

    /// R5 enqueue buffer: a slot-switch ticket is not dispatchable until
    /// `slot_switch_enqueue_buffer_ms` (never less than 1ms) has passed. The ticket sits in no
    /// queue while buffering, so no handoff can pick it up early.
    async fn enter_slot_switch(
        &self,
        pool: &PoolConfig,
        cause: SlotSwitchCause,
        req_deadline: Option<tokio::time::Instant>,
    ) -> Option<SlotSwitchExplain> {
        let entered_at_ms = self.now_ms();
        let buffer_ms = pool.slot_switch_enqueue_buffer_ms.max(1);
        let buffer = Duration::from_millis(buffer_ms);
        if let Some(deadline) = req_deadline {
            let now = tokio::time::Instant::now();
            if deadline.saturating_duration_since(now) < buffer {
                return None;
            }
            if tokio::time::timeout_at(deadline, tokio::time::sleep(buffer))
                .await
                .is_err()
            {
                return None;
            }
        } else {
            tokio::time::sleep(buffer).await;
        }
        Some(SlotSwitchExplain {
            cause,
            buffer_ms,
            entered_at_ms,
            dispatchable_at_ms: entered_at_ms.saturating_add(buffer_ms),
        })
    }

    fn find_session_gate_holder(
        &self,
        gate_key: &ScopedSessionKey,
    ) -> Option<(LeaseId, RequestId, NodeKey, bool, u64, u64)> {
        let now = self.now_ms();
        self.leases.iter().find_map(|entry| {
            let lease = entry.value();
            if lease
                .gate_hold
                .as_ref()
                .is_some_and(|(gk, _)| gk == gate_key)
            {
                Some((
                    lease.lease_id.clone(),
                    lease.request_id.clone(),
                    lease.node_key.clone(),
                    lease.committed,
                    now.saturating_sub(lease.created_at_ms),
                    lease.expires_at_ms.saturating_sub(now),
                ))
            } else {
                None
            }
        })
    }

    fn healthy_codex_stand_in(candidate: &AdmittedCandidate<'_>) -> bool {
        candidate.node_type == NodeType::CodexVm
            && !candidate.is_probe_one
            && !candidate.is_ban_probe
            && candidate.restricted_band == 0
            && candidate.metrics.has_free_seat()
    }

    fn early_spill_wait_ms(
        &self,
        snap: &IndexedSnapshot,
        pool: &PoolConfig,
        gate_key: &ScopedSessionKey,
        req: &AcquireRequest,
    ) -> Option<u64> {
        const FIRST_SPILL_MS: u64 = 3_000;
        const REUSE_STAND_IN_MS: u64 = 1;
        let codex = req.model_family == ModelFamily::Openai
            && req.self_contained_responses
            && !req.has_trailing_tool_results
            && req.codex_response_node.is_none()
            && req.pin_node_key.is_none()
            && pool.session_overflow_policy != SessionOverflowPolicy::Strict;
        let claude = req.model_family == ModelFamily::Claude
            && pool.session_overflow_policy == SessionOverflowPolicy::SpillImmediately;
        if !(codex || claude)
            || req.is_tool_continuation
            || self.session_gates.peek(gate_key) != (true, 0)
        {
            return None;
        }
        let (_, _, holder, true, _, _) = self.find_session_gate_holder(gate_key)? else {
            return None;
        };
        if codex && snap.get_node(&holder)?.node_type != NodeType::CodexVm {
            return None;
        }
        let now = self.now_ms();
        let stick = affinity::get_live_session_stick(&self.session_sticks, gate_key, now)
            .filter(|stick| pool.session_sticky_enabled && stick.pinned_node == holder);
        let (admitted, _, _) = admission::filter_members_detailed_with_recovery_window(
            snap,
            pool,
            req,
            &self.nodes,
            Some(&self.daily_ledger),
            Some(&self.daily_image_ledger),
            now,
            None,
            None,
            self.pool_last_probe_ts(&pool.id),
            0,
            false,
            Some(&self.account_caps),
        );
        if codex {
            // Same-session FIFO, not Scenario C (other sessions occupying a sticky node).
            // Only a matched cancellation can shorten this grace period.
            return admitted
                .iter()
                .any(|candidate| {
                    candidate.node_key != holder && Self::healthy_codex_stand_in(candidate)
                })
                .then_some(FIRST_SPILL_MS);
        }
        let stand_in = stick.and_then(|entry| entry.stand_in_node);
        admitted
            .iter()
            .filter(|candidate| {
                candidate.node_key != holder
                    && candidate.restricted_band == 0
                    && candidate.metrics.has_free_seat()
            })
            .map(|candidate| {
                if stand_in.as_ref() == Some(&candidate.node_key) {
                    REUSE_STAND_IN_MS
                } else {
                    FIRST_SPILL_MS
                }
            })
            .min()
    }

    fn find_committed_session_gate_overflow_holder(
        &self,
        snap: &IndexedSnapshot,
        start_pool: &PoolConfig,
        gate_key: &ScopedSessionKey,
        req: &AcquireRequest,
    ) -> Option<NodeKey> {
        let (_, _, holder_node_key, holder_committed, _, _) =
            self.find_session_gate_holder(gate_key)?;
        if !holder_committed {
            return None;
        }
        let mut visited = SmallVec::<[PoolId; 4]>::new();
        let mut cur_pool = start_pool;
        loop {
            visited.push(cur_pool.id.clone());
            let has_other_member = cur_pool.members.iter().any(|m| {
                m.node_key != holder_node_key
                    && snap.get_node(&m.node_key).is_some_and(|node| {
                        snap.excluded_from_virtual_by_exclusive_pool(
                            &cur_pool.id,
                            &node.node_key,
                            req,
                        )
                        .is_none()
                            && admission::request_matches_static_node(cur_pool, m, node, req)
                    })
            });
            if has_other_member {
                return Some(holder_node_key);
            }
            if let Some(next_id) = cur_pool
                .fallback_pool_id
                .as_ref()
                .filter(|_| req.api_key_scope.image_model_ids.is_none())
            {
                if visited.len() < 3 && !visited.contains(next_id) {
                    if let Ok(next_pool) = snap.resolve_authorized_pool(next_id, &req.api_key_scope)
                    {
                        if snap.fallback_prompt_allowed(cur_pool, next_pool) {
                            cur_pool = next_pool;
                            continue;
                        }
                    }
                }
            }
            return None;
        }
    }

    fn log_session_queue_timeout(
        &self,
        req: &AcquireRequest,
        gate_key: &ScopedSessionKey,
        timeout_ms: u64,
        wait_ms: u64,
    ) {
        let (gate_busy, queue_depth) = self.session_gates.peek(gate_key);
        let holder = self.find_session_gate_holder(gate_key);
        match holder {
            Some((
                holder_lease_id,
                holder_request_id,
                holder_node_key,
                holder_committed,
                holder_age_ms,
                holder_ttl_left_ms,
            )) => {
                tracing::warn!(
                    request_id = %req.request_id,
                    gate_key = %gate_key,
                    timeout_ms,
                    wait_ms,
                    gate_busy,
                    queue_depth,
                    holder_lease_id = %holder_lease_id,
                    holder_request_id = %holder_request_id,
                    holder_node_key = %holder_node_key,
                    holder_committed,
                    holder_age_ms,
                    holder_ttl_left_ms,
                    "session FIFO queue wait timed out"
                );
            }
            None => {
                tracing::warn!(
                    request_id = %req.request_id,
                    gate_key = %gate_key,
                    timeout_ms,
                    wait_ms,
                    gate_busy,
                    queue_depth,
                    "session FIFO queue wait timed out (no active holder lease in leases map)"
                );
            }
        }
    }

    async fn acquire_pinned(
        &self,
        snap: &IndexedSnapshot,
        start_pool: &PoolConfig,
        pin_key: &str,
        req: &AcquireRequest,
        dry_run: bool,
        t_total: Instant,
    ) -> Result<AcquireResponse, ScheduleError> {
        let node = snap
            .get_node(pin_key)
            .ok_or_else(|| ScheduleError::NodeNotFound(format!("node '{pin_key}' not found")))?;

        let mut explain = DecisionExplain::new(
            &req.request_id,
            snap.config_version(),
            &req.origin_pool_id,
            &start_pool.id,
            &req.model,
            false,
            req.machine_id.is_some(),
            req.session_id_source.clone(),
        );

        let rt = snap
            .get_node_rt(&node.node_key)
            .cloned()
            .unwrap_or_else(|| self.get_or_ensure_node_state(&node.node_key));
        let synthetic_member = PoolMemberConfig {
            node_key: node.node_key.clone(),
            node_type: node.node_type,
            node_id: node.node_id.clone(),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 0,
        };
        let s_key = ScopedSessionKey::for_api_key(
            &start_pool.id,
            req.model_family,
            &req.api_key_scope.api_key_id,
            &req.session_id,
        );
        let now = self.now_ms();
        let mut no_gate: Option<GateHoldGuard> = None;

        let auth = self
            .authorize_candidate(
                node,
                &rt,
                0,
                dry_run,
                super::reserve::Claimant {
                    request_id: &req.request_id,
                    ticket: 0,
                    offered: false,
                },
                None,
            )
            .await
            .map_err(|_| ScheduleError::NodeBusy {
                node_key: pin_key.to_owned(),
                explain: Box::new(explain.clone()),
            })?;
        if matches!(
            auth,
            super::reserve::Authorization::Busy | super::reserve::Authorization::LocalBusy
        ) {
            return Err(ScheduleError::NodeBusy {
                node_key: pin_key.to_owned(),
                explain: Box::new(explain),
            });
        }
        let slot = self.try_reserve_slot(
            snap,
            start_pool,
            &synthetic_member,
            node,
            &rt,
            req,
            &s_key,
            false,
            true,
            false,
            false,
            false,
            false,
            true,
            &mut false,
            dry_run,
            Some(&mut explain),
            now,
        );
        let bound = self
            .bind_execution(auth, slot)
            .await
            .map_err(|_| ScheduleError::NodeBusy {
                node_key: pin_key.to_owned(),
                explain: Box::new(explain.clone()),
            })?;
        if let Some(slot) = bound {
            explain.set_affinity(AffinityWhy::PinnedDiagnostic, &slot.node_key);
            Ok(self.finalize_reserved_slot(
                slot,
                node,
                snap,
                start_pool,
                req,
                false,
                &mut no_gate,
                0,
                explain,
                dry_run,
                t_total,
                SchedulerEventKind::LeaseAcquired,
            ))
        } else {
            Err(ScheduleError::NodeBusy {
                node_key: pin_key.to_owned(),
                explain: Box::new(explain),
            })
        }
    }

    /// The daily image limit is what keeps every account in `pools` from taking `req`, so neither
    /// a queue nor a retry before the day resets can help. False while any account is usable,
    /// cooling down, or blocked by something that lifts on its own.
    fn daily_image_limit_exhausted(
        &self,
        snap: &IndexedSnapshot,
        pools: &[&PoolConfig],
        req: &AcquireRequest,
    ) -> bool {
        use scheduler_proto::ExcludeReason as R;
        if req.requested_image_count == 0 {
            return false;
        }
        let mut req = req.clone();
        req.transient_tried_nodes.clear();
        let mut limited = false;
        for pool in pools {
            let (admitted, excluded, until) =
                admission::filter_members_detailed_with_recovery_window(
                    snap,
                    pool,
                    &req,
                    &self.nodes,
                    Some(&self.daily_ledger),
                    Some(&self.daily_image_ledger),
                    self.now_ms(),
                    None,
                    None,
                    self.pool_last_probe_ts(&pool.id),
                    0,
                    true,
                    Some(&self.account_caps),
                );
            if !admitted.is_empty()
                || until.is_some()
                || excluded.iter().any(|e| {
                    matches!(
                        e.reason,
                        R::NodeCooldown
                            | R::ModelCooldown
                            | R::MemoryPressure
                            | R::NewSessionBlocked
                            | R::ProxyNotReady
                    )
                })
            {
                return false;
            }
            limited |= excluded.iter().any(|e| {
                e.reason == R::QuotaExhausted && e.detail.starts_with("daily_image_limit=")
            });
        }
        limited
    }

    #[allow(clippy::too_many_arguments)]
    async fn plan_and_reserve_holding_gate(
        &self,
        snap: &IndexedSnapshot,
        start_pool: &PoolConfig,
        is_downgraded: bool,
        req: &AcquireRequest,
        mut gate_guard: Option<GateHoldGuard>,
        gate_wait_ms: u64,
        session_gate_overflow_node: Option<NodeKey>,
        dry_run: bool,
        t_total: Instant,
        event_kind: SchedulerEventKind,
        slot_switch: Option<SlotSwitchExplain>,
        req_deadline: Option<tokio::time::Instant>,
    ) -> Result<AcquireResponse, ScheduleError> {
        // With a shared board only one queue may grant capacity. Keep the session
        // gate across wakeups, but never hold a node slot while asleep.
        let board = self.execution.get().filter(|_| !dry_run);
        let mut events = board.map(|b| b.listen());
        let mut immediate;
        let probe_req = if board.is_some() {
            immediate = req.clone();
            immediate.no_queue = true;
            &immediate
        } else {
            req
        };
        let mut depth = None;
        let mut waiter: Option<Box<dyn crate::execution::ExecutionWait + '_>> = None;
        let mut turns = Vec::new();
        let mut waited = Duration::ZERO;
        let mut queue_deadline = None;
        let mut refreshed = false;
        let mut spill_waited = false;
        let mut carried = None;
        let mut allow_credit_check = !dry_run && !req.is_ephemeral_probe;
        loop {
            if let Some(w) = waiter.as_mut() {
                turns.append(&mut w.take_turns());
            }
            let mut probes = SelectionProbeBudget {
                allow_credit_check,
                carried: carried.take(),
                spill_waited,
                queue_on_snapshot_change: spill_waited && refreshed,
                ticket: waiter.as_ref().map_or(0, |w| w.ticket()),
                turns: std::mem::take(&mut turns),
                ..Default::default()
            };
            let round = self.plan_round(
                snap,
                start_pool,
                is_downgraded,
                probe_req,
                &mut gate_guard,
                gate_wait_ms,
                session_gate_overflow_node.clone(),
                dry_run,
                t_total,
                event_kind,
                slot_switch.clone(),
                req_deadline,
                &mut probes,
            );
            let result = match queue_deadline.or(req_deadline) {
                Some(deadline) if board.is_some() || refreshed || spill_waited => {
                    tokio::time::timeout_at(deadline, round)
                        .await
                        .map_err(|_| ScheduleError::PoolExhausted {
                            retry_after_sec: Some(1),
                            explain: Box::new(DecisionExplain::new(
                                &req.request_id,
                                snap.config_version(),
                                &req.origin_pool_id,
                                &start_pool.id,
                                &req.model,
                                is_downgraded,
                                req.machine_id.is_some(),
                                req.session_id_source.clone(),
                            )),
                        })?
                }
                _ => round.await,
            };
            if let Some(mut check) = probes.credit_check.take() {
                allow_credit_check = false;
                if let Err(ScheduleError::PoolExhausted { explain, .. }) = &result
                    && should_wait_for_credit_check(req, explain)
                {
                    let budget = queue_deadline.or(req_deadline);
                    let end = tokio::time::Instant::now() + Duration::from_secs(3);
                    let deadline = budget.map_or(end, |d| d.min(end));
                    // Even a negative, closed or timed-out read must restore the recovery
                    // queue skipped on the first pass. Admission checks the live balance.
                    let _ = tokio::time::timeout_at(deadline, check.changed()).await;
                    if budget.is_some_and(|d| tokio::time::Instant::now() >= d) {
                        return result;
                    }
                    continue;
                }
            }
            if probes.deferred_seats > 0 {
                tracing::debug!(target: "gateway_execution::deferred_seats",
                    request_id = %req.request_id, count = probes.deferred_seats);
            }
            // The local home wait can span many syncs. Replan once after that
            // wait, keeping the ordinary single refresh for a race during selection.
            let just_waited = probes.spill_waited && !spill_waited;
            if probes.snapshot_changed
                && (just_waited || !refreshed)
                && req.api_key_scope.image_model_ids.is_none()
                && queue_deadline
                    .or(req_deadline)
                    .is_none_or(|d| tokio::time::Instant::now() < d)
            {
                if !just_waited {
                    refreshed = true;
                }
                spill_waited = probes.spill_waited;
                carried = probes.carried.take();
                // The replan may still use them, and nobody offers them again soon.
                turns = std::mem::take(&mut probes.turns);
                tracing::debug!(target: "gateway_execution::replan", request_id = %req.request_id);
                continue;
            }
            let Some(rx) = events.as_mut() else {
                return result;
            };
            if probes.snapshot_changed {
                return result;
            }
            let failure = match result {
                Ok(mut response) => {
                    if !waited.is_zero() {
                        response.explain.pool_queue_wait_ms = Some(waited.as_millis() as u64);
                        response.explain.queue_kind = Some(QueueKind::Capacity);
                    }
                    return Ok(response);
                }
                Err(err @ ScheduleError::PoolExhausted { .. })
                    if !req.no_queue
                        && start_pool.queue_wait_ms > 0
                        && !probes.blocked.is_empty() =>
                {
                    err
                }
                other => return other,
            };
            let deadline = *queue_deadline.get_or_insert_with(|| {
                let end =
                    tokio::time::Instant::now() + Duration::from_millis(start_pool.queue_wait_ms);
                req_deadline.map_or(end, |d| d.min(end))
            });
            // A replan can find only blocked nodes. Return the unbound slot
            // before sleeping, within the same deadline as the next claim.
            if probes.carried.is_some()
                && !matches!(
                    tokio::time::timeout_at(deadline, probes.release_carried()).await,
                    Ok(Ok(()))
                )
            {
                return Err(failure);
            }
            if depth.is_none() {
                let queue = self.pool_queues.get_or_create(&start_pool.id);
                if !queue.try_acquire_depth_slot(start_pool.queue_max) {
                    if let ScheduleError::PoolExhausted { explain, .. } = failure {
                        return Err(ScheduleError::PoolQueueFull { explain });
                    }
                    return Err(failure);
                }
                depth = Some(SharedDepth(queue));
                waiter = board.and_then(|b| b.waiter());
            }
            if let Some(w) = waiter.as_mut() {
                // Joining the line checks the board again, so an unprobed node
                // with a free unit is offered at once.
                for key in std::mem::take(&mut probes.unprobed) {
                    probes.block_full(&key);
                }
                w.update_full(&probes.blocked, &probes.full);
            }
            // Subscribe before probing. A release between the last failed
            // command and recv remains queued. Lag requires one fresh scan.
            let began = Instant::now();
            let (mut unrelated, mut deferred) = (0_u64, 0_u64);
            let cause = loop {
                if tokio::time::Instant::now() >= deadline {
                    return Err(failure);
                }
                use tokio::sync::broadcast::error::RecvError;
                // Pending local probes have no Redis owner yet. Cancellation
                // must wake only requests waiting on a relevant node, without
                // consuming a second queue position or extending the deadline.
                let notice = if probes.pending_roots.is_empty() {
                    tokio::time::timeout_at(deadline, rx.recv()).await
                } else {
                    tokio::select! {
                        notice = tokio::time::timeout_at(deadline, rx.recv()) => notice,
                        _ = std::future::poll_fn(|cx| {
                            if probes.pending_roots.iter_mut().any(|w| w.as_mut().poll(cx).is_ready()) {
                                std::task::Poll::Ready(())
                            } else {
                                std::task::Poll::Pending
                            }
                        }) => break NodeKey::default(),
                    }
                };
                match notice {
                    Ok(Ok(key)) if !key.is_empty() && !probes.is_blocked(&key) => {
                        unrelated += 1;
                    }
                    // A returning session may fit where the waiter chosen for this
                    // release cannot, so it does not wait for its turn.
                    Ok(Ok(key))
                        if !key.is_empty()
                            && !probes.returning.contains(&key)
                            && waiter.as_ref().is_some_and(|w| !w.retry_ready(&key)) =>
                    {
                        deferred += 1;
                    }
                    Ok(Ok(key)) => break key,
                    Ok(Err(RecvError::Lagged(_))) => break NodeKey::default(),
                    Ok(Err(RecvError::Closed)) | Err(_) => return Err(failure),
                }
            };
            let elapsed = began.elapsed();
            waited += elapsed;
            tracing::debug!(target: "gateway_execution::wake", node = %cause,
                wait_us = elapsed.as_micros() as u64, blocked = probes.blocked.len() as u64,
                unrelated, deferred);
            *rx = rx.resubscribe();
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn plan_round(
        &self,
        snap: &IndexedSnapshot,
        start_pool: &PoolConfig,
        is_downgraded: bool,
        req: &AcquireRequest,
        gate_guard: &mut Option<GateHoldGuard>,
        gate_wait_ms: u64,
        session_gate_overflow_node: Option<NodeKey>,
        dry_run: bool,
        t_total: Instant,
        event_kind: SchedulerEventKind,
        slot_switch: Option<SlotSwitchExplain>,
        req_deadline: Option<tokio::time::Instant>,
        probe_budget: &mut SelectionProbeBudget,
    ) -> Result<AcquireResponse, ScheduleError> {
        // A gate or spill wait can span a control-plane sync. Keep the gate's
        // namespace, but re-authorize and plan against the published snapshot.
        let current = self.config_snapshot();
        let (snap, start_pool) = if snap.config_version() == current.config_version() {
            (snap, start_pool)
        } else {
            if req.api_key_scope.image_model_ids.is_some() {
                return Err(ScheduleError::Forbidden("image_policy_conflict".into()));
            }
            let origin =
                current.resolve_authorized_pool(&req.origin_pool_id, &req.api_key_scope)?;
            let pool = if is_downgraded {
                current.resolve_trusted_downgrade_pool(&start_pool.id, &req.api_key_scope)?
            } else {
                origin
            };
            (current.as_ref(), current.request_pool(pool, req))
        };
        let is_slot_switch = slot_switch.is_some();
        let mut explain = DecisionExplain::new(
            &req.request_id,
            snap.config_version(),
            &req.origin_pool_id,
            &start_pool.id,
            &req.model,
            is_downgraded,
            req.machine_id.is_some(),
            req.session_id_source.clone(),
        );
        explain.session_gate.wait_ms = gate_wait_ms;
        explain.slot_switch = slot_switch;

        if dry_run
            && !req.is_ephemeral_probe
            && !req.skip_session_gate
            && !req.session_id.trim().is_empty()
        {
            let gk = ScopedSessionKey::for_api_key(
                &start_pool.id,
                req.model_family,
                &req.api_key_scope.api_key_id,
                &req.session_id,
            );
            let (busy, depth) = self.session_gates.peek(&gk);
            explain.set_gate_peek(busy, depth);
        }

        if !dry_run {
            self.process_due_cooldown_wakeups();
        }
        let now = self.now_ms();
        if !dry_run {
            self.restore_session_sticks(snap, req, now);
        }
        // The issuing slot can be in an authorized fallback pool even after the
        // parent's seat expires. Use the declared parent for routing only, and
        // keep the independently verified root for admission and queue counts.
        let continuation_home = req.codex_response_node.clone().or_else(|| {
            req.parent_session_id
                .as_deref()
                .filter(|id| {
                    !id.is_empty()
                        && req.model_family == ModelFamily::Openai
                        && req.is_tool_continuation
                })
                .and_then(|id| {
                    let key = ScopedSessionKey::for_api_key(
                        &start_pool.id,
                        req.model_family,
                        &req.api_key_scope.api_key_id,
                        id,
                    );
                    self.resolve_parent_node_key(Some(&key), &req.origin_pool_id, now)
                })
        });
        // Keep the actual pool's admission, model and prompt policy on every pass.
        // Never follow a configured fallback outside this key's explicit union.
        let routes = &req.api_key_scope.resource_routes;
        let mut passes = Vec::with_capacity(routes.len());
        if is_downgraded && !routes.is_empty() {
            // Only the independently verified JEV pool participates. Admission checks
            // channel grants, owner and model for both initial selection and queue wakes.
            for channel in [false, true] {
                let mut pass = start_pool.clone();
                pass.members
                    .retain(|m| m.enabled && (m.node_type == NodeType::ApiEndpoint) == channel);
                if !pass.members.is_empty() {
                    passes.push(pass);
                }
            }
        } else {
            let mut preferred = 0;
            for route in routes {
                let Ok(pool) = snap.resolve_authorized_pool(&route.pool_id, &req.api_key_scope)
                else {
                    continue;
                };
                let mut pass = snap.request_pool(pool, req).clone();
                pass.members
                    .retain(|member| member.enabled && route.node_keys.contains(&member.node_key));
                if !pass.members.is_empty() {
                    preferred += usize::from(route.preferred);
                    passes.push(pass);
                }
            }
            if !req.is_ephemeral_probe
                && continuation_home.is_none()
                && passes.len() > preferred + 1
            {
                self.prioritize_session_account(snap, &mut passes[preferred..], req, now);
            }
        }
        let mut passes = passes.iter();
        let mut cur_pool = if !routes.is_empty() {
            passes
                .next()
                .ok_or_else(|| ScheduleError::Forbidden("resource_scope_conflict".into()))?
        } else if !is_downgraded
            && !req.is_ephemeral_probe
            && continuation_home.is_none()
            && req.api_key_scope.image_model_ids.is_none()
        {
            affinity::locate_existing_session_pool(
                snap,
                start_pool,
                req,
                &self.session_sticks,
                &self.nodes,
                now,
            )
        } else {
            start_pool
        };

        let mut visited_pools = SmallVec::<[PoolId; 4]>::new();
        let mut scanned_pools = SmallVec::<[&PoolConfig; 4]>::new();
        let mut earliest_restricted_until_ms: Option<u64> = None;
        let mut waiting_on_in_flight = false;
        let mut waitable_pools: SmallVec<[WaitablePoolPlan; 3]> = SmallVec::new();

        loop {
            if req.api_key_scope.image_model_ids.is_some()
                && snap.config_version() != self.config_snapshot().config_version()
            {
                return Err(ScheduleError::Forbidden("image_policy_conflict".into()));
            }
            visited_pools.push(cur_pool.id.clone());
            scanned_pools.push(cur_pool);
            explain.resolved_pool_id = cur_pool.id.clone();

            let s_key = ScopedSessionKey::for_api_key(
                &cur_pool.id,
                req.model_family,
                &req.api_key_scope.api_key_id,
                &req.session_id,
            );
            let legacy_key_opt = req
                .legacy_session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != req.session_id.as_str())
                .map(|lid| {
                    ScopedSessionKey::for_api_key(
                        &cur_pool.id,
                        req.model_family,
                        &req.api_key_scope.api_key_id,
                        lid,
                    )
                })
                .filter(|lk| *lk != s_key);
            let (own_stick, hit_legacy_stick) = if cur_pool.session_sticky_enabled {
                match affinity::get_live_session_stick_with_legacy(
                    &self.session_sticks,
                    &cur_pool.id,
                    req.model_family,
                    &req.api_key_scope.api_key_id,
                    &req.session_id,
                    req.legacy_session_id.as_ref(),
                    now,
                ) {
                    Some((stick, is_legacy)) => (Some(stick), is_legacy),
                    None => (None, false),
                }
            } else {
                (None, false)
            };
            if hit_legacy_stick {
                tracing::debug!(
                    request_id = %req.request_id,
                    pool_id = %cur_pool.id,
                    session_id = %req.session_id,
                    legacy_session_id = %req.legacy_session_id.as_deref().unwrap_or(""),
                    "sticky lookup hit legacy v1 session binding; migrating on commit"
                );
            }
            let own_continuing_node = own_stick.as_ref().map(|s| s.pinned_node.clone());
            let own_stick_stood_in = own_stick.as_ref().is_some_and(|s| s.stood_in);
            let parent_key = self.verified_parent(req, cur_pool, now);
            let parent_stick = if own_continuing_node.is_none() && cur_pool.session_sticky_enabled {
                parent_key.as_ref().and_then(|key| {
                    affinity::get_live_session_stick(&self.session_sticks, key, now)
                })
            } else {
                None
            };
            let continuing_node = continuation_home
                .clone()
                .or_else(|| own_continuing_node.clone())
                .or_else(|| parent_stick.as_ref().map(|s| s.pinned_node.clone()));
            let bound_here = admission::bound_continuation_home(req, continuing_node.as_ref())
                .is_some_and(|home| {
                    continuation_home.is_none()
                        || cur_pool.members.iter().any(|m| m.node_key == *home)
                });

            let eff_recovery_wait_ms = if !dry_run && !req.no_queue && cur_pool.queue_wait_ms > 0 {
                cur_pool.recovery_wait_ms
            } else {
                0
            };
            let (mut admitted, excluded, pool_earliest_until) =
                admission::filter_members_for_selection(
                    snap,
                    cur_pool,
                    req,
                    &self.nodes,
                    Some(&self.daily_ledger),
                    Some(&self.daily_image_ledger),
                    now,
                    continuing_node.as_ref(),
                    own_continuing_node.as_ref(),
                    self.pool_last_probe_ts(&cur_pool.id),
                    eff_recovery_wait_ms,
                    true,
                    Some(&self.account_caps),
                    |node| {
                        if probe_budget.allow_credit_check
                            && probe_budget.credit_check.is_none()
                            && let Some(check) = self.codex_credit_recheck.get()
                            && let Some(grant) = snap.codex_grant(&node.node_key)
                        {
                            probe_budget.credit_check = check(&node.node_id, grant);
                        }
                    },
                );
            // Recheck after the FIFO grace period and switch buffer. Losing a free seat
            // must resume FIFO, not select a degraded account or a fallback pool early.
            if let Some(holder) = &session_gate_overflow_node
                && req.self_contained_responses
            {
                let still_busy = cur_pool.id == start_pool.id
                    && start_pool.session_overflow_policy != SessionOverflowPolicy::Strict
                    && self
                        .find_session_gate_holder(&s_key)
                        .is_some_and(|(_, _, node, committed, _, _)| committed && node == *holder);
                admitted.retain(|candidate| still_busy && Self::healthy_codex_stand_in(candidate));
            }
            // Exempt the request's own (or parent's) already-held idle seat from its per-request
            // `occupied_seats` view so a session family never treats its own seat as foreign-full.
            if !req.is_ephemeral_probe && !admitted.is_empty() {
                for cand in &mut admitted {
                    if cand.metrics.occupied_seats > 0 {
                        if let Some(rt) = cand.node_rt.as_deref() {
                            let st = rt.inner.lock();
                            let owns_idle_seat = (!st.active_sessions.contains_key(&s_key)
                                && st
                                    .held_seats
                                    .get(&s_key)
                                    .is_some_and(|h| h.held_until_ms > now))
                                || legacy_key_opt.as_ref().is_some_and(|lk| {
                                    !st.active_sessions.contains_key(lk)
                                        && st
                                            .held_seats
                                            .get(lk)
                                            .is_some_and(|h| h.held_until_ms > now)
                                })
                                || parent_key.as_ref().is_some_and(|pk| {
                                    !st.active_sessions.contains_key(pk)
                                        && st
                                            .held_seats
                                            .get(pk)
                                            .is_some_and(|h| h.held_until_ms > now)
                                });
                            if owns_idle_seat {
                                cand.metrics.occupied_seats =
                                    cand.metrics.occupied_seats.saturating_sub(1);
                            }
                        }
                    }
                }
            }
            if let Some(u) = pool_earliest_until.filter(|&t| t > now) {
                earliest_restricted_until_ms = Some(match earliest_restricted_until_ms {
                    Some(prev) => prev.min(u),
                    None => u,
                });
            }
            let pool_excluded_start = explain.excluded.len();
            if !excluded.is_empty() {
                explain.excluded.extend(excluded);
            }
            explain.admitted_before_rank |= !admitted.is_empty();

            // Codex three-scale prefill pressure guard & 2x2 RCT arm enforcement.
            // Never blocks skydive/transcribe/image/audio or diagnostic probes.
            {
                let prefill_cfg = &snap.raw.codex_quota.prefill_guard;
                let lower_m = req.model.to_ascii_lowercase();
                let prefill_applies = req.model_family == ModelFamily::Openai
                    && prefill_cfg.mode != scheduler_proto::CodexPrefillGuardMode::Off
                    && !req.is_ephemeral_probe
                    && !req.is_admin_diagnostic
                    && req.requested_image_count == 0
                    && !req.input_audio
                    && !lower_m.contains("skydive")
                    && !lower_m.contains("transcribe")
                    && !lower_m.contains("image")
                    && admitted
                        .iter()
                        .any(|c| c.node_cfg.node_type == NodeType::CodexVm);
                if prefill_applies {
                    let mut prefill_rejected_any = false;
                    let mut kept = Vec::with_capacity(admitted.len());
                    for mut cand in admitted {
                        if cand.node_cfg.node_type != NodeType::CodexVm {
                            kept.push(cand);
                            continue;
                        }
                        let is_sticky_hit = continuing_node.as_ref() == Some(&cand.node_key);
                        let est_u = if req.codex_text_bytes > 0 {
                            self.codex_prefill.estimate_uncached_input(
                                Some(req.session_id.as_str()),
                                cand.node_key.as_str(),
                                req.codex_text_bytes,
                                req.codex_prefix_hash,
                                now,
                            )
                        } else {
                            req.estimated_uncached_tokens.unwrap_or(0)
                        };
                        let dec = self.codex_prefill.evaluate_admission_with_inflight(
                            cand.node_key.as_str(),
                            est_u,
                            is_sticky_hit,
                            cand.metrics.in_flight,
                            prefill_cfg,
                            now,
                        );
                        if !dec.admitted {
                            prefill_rejected_any = true;
                            explain.excluded.push(scheduler_proto::ExcludedEntry {
                                node: cand.node_key.clone(),
                                pool_id: cur_pool.id.clone(),
                                reason: ExcludeReason::QuotaExhausted,
                                detail: "codex_prefill_guard".to_owned(),
                                transient_ban: None,
                            });
                            continue;
                        }
                        let scale_weight = match prefill_cfg.mode {
                            scheduler_proto::CodexPrefillGuardMode::Enforce => true,
                            scheduler_proto::CodexPrefillGuardMode::Rct => {
                                crate::codex_prefill::codex_rct_arm_bits(cand.node_key.as_str()).0
                            }
                            _ => false,
                        };
                        if scale_weight {
                            let hw =
                                crate::codex_prefill::CodexPrefillPressureTracker::headroom_weight(
                                    dec.pressure_before,
                                    prefill_cfg,
                                );
                            if hw > 0.0 && hw < 1.0 {
                                cand.sub_weight =
                                    ((cand.sub_weight as f64) * hw).round().max(1.0) as u32;
                            }
                        }
                        kept.push(cand);
                    }
                    admitted = kept;
                    if admitted.is_empty() && prefill_rejected_any {
                        explain.decide_us = t_total.elapsed().as_micros() as u64;
                        return Err(ScheduleError::PrefillBudgetExceeded {
                            retry_after_sec: Some(1),
                            explain: Box::new(explain),
                        });
                    }
                }
            }
            // With no live binding (e.g. after a restart), an audio exclusion cannot
            // establish that a different slot owns the continuation.
            if req.input_audio
                && req.is_tool_continuation
                && continuing_node.is_none()
                && explain.excluded[pool_excluded_start..]
                    .iter()
                    .any(|entry| entry.detail == health::CODEX_AUDIO_UNSUPPORTED_SIGNATURE)
            {
                return Err(ScheduleError::PoolExhausted {
                    retry_after_sec: None,
                    explain: Box::new(explain),
                });
            }

            if !admitted.is_empty() {
                if self.reserved_headroom_blocks_request(req, &admitted, dry_run) {
                    explain.concurrency_only_exhausted = true;
                    explain.decide_us = t_total.elapsed().as_micros() as u64;
                    return Err(ScheduleError::PoolExhausted {
                        retry_after_sec: Some(2),
                        explain: Box::new(explain),
                    });
                }
                if !dry_run && self.execution.get().is_some() {
                    for c in &admitted {
                        if c.metrics.concurrency_saturated()
                            && !(own_continuing_node.as_ref() == Some(&c.node_key)
                                && c.node_cfg.capacity.sticky_overflow > 0)
                            && c.metrics.idle_copy().has_free_slot()
                        {
                            probe_budget.block_local(&c.node_key);
                        }
                    }
                }
                let strategy = cur_pool.intra_tier_strategy.canonical();
                let mut skip_machine_stage = session_gate_overflow_node.is_some();
                let mut preserve_machine_home =
                    is_downgraded || session_gate_overflow_node.is_some();
                let mut spill_exclude = SmallVec::<[NodeKey; 4]>::new();
                let mut machine_home_node_key: Option<NodeKey> = None;
                let mut borrow_session_pin = session_gate_overflow_node.is_some();
                if let Some(ref holder_nk) = session_gate_overflow_node {
                    spill_exclude.push(holder_nk.clone());
                    explain.note(AffinityWhy::SessionSpillBusy, holder_nk);
                }

                // Derived stateless sessions (`derived_*`) may skip FIFO `SessionGate` queuing
                // without sacrificing Stage 1 L1 prompt-cache stickiness under `CacheFirst`.
                let skip_gate_is_batch_like = req.skip_session_gate
                    && !matches!(
                        req.session_id_source.as_deref(),
                        Some(
                            "derived_first_turn"
                                | "derived_multi_turn"
                                | "derived_digest"
                                | "continuity_chain"
                        )
                    );
                // O(1) occupancy check ONLY for `CacheFirst` intra-tier idle preference!
                // Never hijacks `Balanced` weight ratios or `Fill` packing, and never inverts priority tiers.
                let occupancy = if !req.is_ephemeral_probe
                    && strategy == IntraTierStrategy::CacheFirst
                    && cur_pool.unbound_idle_first_window_seconds > 0
                    && (own_stick.is_none() || skip_gate_is_batch_like)
                {
                    idle_first::compute(
                        &admitted,
                        &self.nodes,
                        &s_key,
                        parent_key.as_ref(),
                        req.machine_id.as_deref(),
                        now,
                        cur_pool
                            .unbound_idle_first_window_seconds
                            .saturating_mul(1000),
                    )
                } else {
                    Occupancy::none()
                };

                // Ephemeral (auxiliary/summary fork, seatless probe): read-only follow of session's
                // (or parent's) pinned slot. Inherit the followed stick's `stood_in` flag (normally
                // `false`) so auxiliary requests on the same pinned slot keep `outbound_epoch = vm:...`
                // and share the main session's rebuilt `X-Claude-Code-Session-Id` instead of splitting
                // onto `standin:...`, while `preserve_machine_home = true` & `is_ephemeral_probe = true`
                // still guarantee zero sticky/machine-stick mutation.
                if req.is_ephemeral_probe && cur_pool.session_sticky_enabled {
                    if let Some(cand) = continuing_node
                        .as_ref()
                        .and_then(|p| admitted.iter().find(|c| c.node_key == *p))
                    {
                        let follow_stood_in = own_stick
                            .as_ref()
                            .filter(|s| s.pinned_node == cand.node_key)
                            .map(|s| s.stood_in)
                            .or_else(|| {
                                parent_stick
                                    .as_ref()
                                    .filter(|s| s.pinned_node == cand.node_key)
                                    .map(|s| s.stood_in)
                            })
                            .unwrap_or(false);
                        if let Some(slot) = self
                            .try_reserve_candidate(
                                probe_budget,
                                &mut explain,
                                snap,
                                cur_pool,
                                cand,
                                req,
                                &s_key,
                                follow_stood_in,
                                true,
                                false,
                                dry_run,
                                now,
                            )
                            .await?
                        {
                            explain
                                .set_affinity(AffinityWhy::EphemeralFollowSession, &cand.node_key);
                            return Ok(self.finalize_reserved_slot(
                                slot,
                                cand.node_cfg,
                                snap,
                                cur_pool,
                                req,
                                false,
                                gate_guard,
                                gate_wait_ms,
                                explain,
                                dry_run,
                                t_total,
                                event_kind,
                            ));
                        }
                    }
                }

                // Stage 1: L1 session_id 1:1 stickiness
                if cur_pool.session_sticky_enabled && !req.is_ephemeral_probe {
                    let stage1_stick = match own_stick.clone() {
                        Some(stick)
                            if skip_gate_is_batch_like
                                && strategy == IntraTierStrategy::CacheFirst
                                && occupancy.is_occupied(&stick.pinned_node) =>
                        {
                            explain.note(AffinityWhy::UnboundSkipOccupied, &stick.pinned_node);
                            None
                        }
                        other => other,
                    };
                    if let Some(stick) = stage1_stick {
                        if let Some(cand) =
                            admitted.iter().find(|c| c.node_key == stick.pinned_node)
                        {
                            let migrate_off_429_sink = cand.restrict_reasons.iter().any(|r| {
                                matches!(
                                    r,
                                    scheduler_proto::RestrictReason::RateLimited429
                                        | scheduler_proto::RestrictReason::UpstreamOverloaded
                                )
                            }) && admitted.iter().any(|p| {
                                p.node_key != cand.node_key
                                    && p.restricted_band == 0
                                    && p.metrics.has_free_slot()
                            });
                            let migrate_off_standby = cand.member_role == MemberRole::Standby
                                && !req.is_tool_continuation
                                && admitted.iter().any(|p| {
                                    p.member_role == MemberRole::Active
                                        && p.restricted_band == 0
                                        && p.metrics.has_free_slot()
                                });
                            // R7: quality escape (voluntary, checked before trying the L1 node,
                            // like sub2api) unless an existing migration or session-gate overflow
                            // already leaves/borrows it, the session is in escape cooldown, or the
                            // caller's remaining deadline cannot cover the switch enqueue buffer.
                            let quality_escape = if migrate_off_429_sink
                                || migrate_off_standby
                                || borrow_session_pin
                                || self.in_escape_cooldown(
                                    &s_key,
                                    legacy_key_opt.as_ref(),
                                    cur_pool,
                                    now,
                                )
                                || (!dry_run
                                    && !is_slot_switch
                                    && remaining_deadline_ms(req_deadline).is_some_and(|rem| {
                                        rem < cur_pool.slot_switch_enqueue_buffer_ms.max(1)
                                    })) {
                                None
                            } else {
                                quality_sticky_escape(
                                    cur_pool,
                                    req,
                                    cand,
                                    &admitted,
                                    &spill_exclude,
                                    self.quality.snapshot(&cand.node_key),
                                    &self.quality,
                                )
                            };
                            if migrate_off_429_sink || migrate_off_standby {
                                if !dry_run {
                                    self.release_l1_for_switch(
                                        &s_key,
                                        &cand.node_key,
                                        stick.generation,
                                        now,
                                    );
                                }
                                skip_machine_stage = true;
                                spill_exclude.push(cand.node_key.clone());
                                explain.note(AffinityWhy::SessionNodeUnavailable, &cand.node_key);
                            } else {
                                let mut stage1_now = now;
                                if let Some(esc) = quality_escape {
                                    let home_group = priority_group_key(cand);
                                    let home_node_key = cand.node_key.clone();
                                    let (proceed_escape, pending_switch) =
                                        if !dry_run && !is_slot_switch {
                                            probe_budget.release_carried().await.map_err(|_| {
                                                probe_budget.clear_blocked();
                                                ScheduleError::PoolExhausted {
                                                    retry_after_sec: Some(1),
                                                    explain: Box::new(explain.clone()),
                                                }
                                            })?;
                                            match self
                                                .enter_slot_switch(
                                                    cur_pool,
                                                    SlotSwitchCause::StickyEscape,
                                                    req_deadline,
                                                )
                                                .await
                                            {
                                                Some(sw) => (true, Some(sw)),
                                                None => (false, None),
                                            }
                                        } else {
                                            (true, None)
                                        };
                                    let escape_now = self.now_ms();
                                    stage1_now = escape_now;
                                    let live_admitted = if proceed_escape {
                                        admission::filter_members_detailed_with_recovery_window(
                                            snap,
                                            cur_pool,
                                            req,
                                            &self.nodes,
                                            Some(&self.daily_ledger),
                                            Some(&self.daily_image_ledger),
                                            escape_now,
                                            continuing_node.as_ref(),
                                            own_continuing_node.as_ref(),
                                            self.pool_last_probe_ts(&cur_pool.id),
                                            eff_recovery_wait_ms,
                                            false,
                                            Some(&self.account_caps),
                                        )
                                        .0
                                    } else {
                                        Vec::new()
                                    };
                                    let pinned_quality = self.quality.snapshot(&home_node_key);
                                    let escape_peers: Vec<&AdmittedCandidate<'_>> =
                                        if quality_stats::quality_escape_reason(
                                            pinned_quality.as_ref(),
                                            cur_pool,
                                        )
                                        .is_some()
                                        {
                                            live_admitted
                                                .iter()
                                                .filter(|p| {
                                                    p.node_key != home_node_key
                                                        && !spill_exclude.contains(&p.node_key)
                                                        && !p.is_probe_one
                                                        && !p.is_ban_probe
                                                        && priority_group_key(p) <= home_group
                                                        && quality_stats::is_better_escape_peer(
                                                            esc.reason,
                                                            pinned_quality.as_ref(),
                                                            self.quality
                                                                .snapshot(&p.node_key)
                                                                .as_ref(),
                                                            cur_pool,
                                                        )
                                                })
                                                .collect()
                                        } else {
                                            Vec::new()
                                        };
                                    if !escape_peers.is_empty() {
                                        let mut peer_explain = explain.clone();
                                        peer_explain.note(
                                            AffinityWhy::SessionNodeUnavailable,
                                            &home_node_key,
                                        );
                                        let ranked_peers = tier_rank::rank_candidates_with_context(
                                            cur_pool,
                                            &escape_peers,
                                            &self.swrr_states,
                                            machine_home_node_key.as_ref(),
                                            &occupancy,
                                            Some(&mut peer_explain),
                                        );
                                        for peer in ranked_peers {
                                            if !dry_run
                                                && remaining_deadline_ms(req_deadline) == Some(0)
                                            {
                                                return Err(ScheduleError::PoolExhausted {
                                                    retry_after_sec: None,
                                                    explain: Box::new(peer_explain),
                                                });
                                            }
                                            if !probe_budget.can_probe_preserving_fallback(
                                                &peer.node_key,
                                                &home_node_key,
                                            ) {
                                                break;
                                            }
                                            if let Some(slot) = self
                                                .try_reserve_candidate(
                                                    probe_budget,
                                                    &mut peer_explain,
                                                    snap,
                                                    cur_pool,
                                                    peer,
                                                    req,
                                                    &s_key,
                                                    preserve_machine_home,
                                                    preserve_machine_home,
                                                    false,
                                                    dry_run,
                                                    escape_now,
                                                )
                                                .await?
                                            {
                                                if !dry_run {
                                                    self.release_l1_for_switch(
                                                        &s_key,
                                                        &home_node_key,
                                                        stick.generation,
                                                        escape_now,
                                                    );
                                                    if !s_key.session_id.is_empty()
                                                        && cur_pool.sticky_escape_cooldown_ms > 0
                                                    {
                                                        self.session_escape_cooldowns.insert(
                                                            s_key.clone(),
                                                            escape_now.saturating_add(
                                                                cur_pool.sticky_escape_cooldown_ms,
                                                            ),
                                                        );
                                                    }
                                                    tracing::info!(
                                                        request_id = %req.request_id,
                                                        node_key = %esc.node,
                                                        reason = esc.reason.as_str(),
                                                        error_rate = esc.error_rate,
                                                        ttft_ms = ?esc.ttft_ms,
                                                        "sticky escape: released L1 session stick, switching slot"
                                                    );
                                                    tier_rank::commit_swrr_pick(
                                                        cur_pool,
                                                        peer,
                                                        &live_admitted,
                                                        &self.swrr_states,
                                                    );
                                                }
                                                if let Some(sw) = pending_switch {
                                                    peer_explain.slot_switch = Some(sw);
                                                }
                                                peer_explain.sticky_escape = Some(esc);
                                                peer_explain.set_affinity(
                                                    AffinityWhy::SessionSpillBusy,
                                                    &peer.node_key,
                                                );
                                                return Ok(self.finalize_reserved_slot(
                                                    slot,
                                                    peer.node_cfg,
                                                    snap,
                                                    cur_pool,
                                                    req,
                                                    borrow_session_pin,
                                                    gate_guard,
                                                    gate_wait_ms,
                                                    peer_explain,
                                                    dry_run,
                                                    t_total,
                                                    event_kind,
                                                ));
                                            }
                                        }
                                    }
                                    // Escape peers raced full or unavailable during buffer wait:
                                    // keep L1 stick intact and fall through to normal sticky path.
                                }
                                if !dry_run && remaining_deadline_ms(req_deadline) == Some(0) {
                                    return Err(ScheduleError::PoolExhausted {
                                        retry_after_sec: None,
                                        explain: Box::new(explain),
                                    });
                                }
                                if let Some(slot) = self
                                    .try_reserve_candidate(
                                        probe_budget,
                                        &mut explain,
                                        snap,
                                        cur_pool,
                                        cand,
                                        req,
                                        &s_key,
                                        stick.stood_in,
                                        true,
                                        true,
                                        dry_run,
                                        stage1_now,
                                    )
                                    .await?
                                {
                                    explain.set_affinity(AffinityWhy::SessionHit, &cand.node_key);
                                    if !dry_run {
                                        tier_rank::compensate_swrr_for_sticky(
                                            cur_pool,
                                            cand,
                                            &admitted,
                                            &self.swrr_states,
                                        );
                                    }
                                    return Ok(self.finalize_reserved_slot(
                                        slot,
                                        cand.node_cfg,
                                        snap,
                                        cur_pool,
                                        req,
                                        false,
                                        gate_guard,
                                        gate_wait_ms,
                                        explain,
                                        dry_run,
                                        t_total,
                                        event_kind,
                                    ));
                                }

                                // Scenario C: bound node busy by other sessions
                                let wait_ms = if req.no_queue {
                                    0
                                } else {
                                    cur_pool.session_busy_wait_ms
                                };
                                match cur_pool.session_overflow_policy {
                                    SessionOverflowPolicy::SpillImmediately => {
                                        skip_machine_stage = true;
                                        preserve_machine_home = true;
                                        borrow_session_pin = true;
                                        spill_exclude.push(cand.node_key.clone());
                                        explain.note(AffinityWhy::SessionSpillBusy, &cand.node_key);
                                    }
                                    SessionOverflowPolicy::WaitThenSpill => {
                                        // Reuse an already-assigned healthy stand-in node immediately
                                        // instead of blocking on the busy pinned home slot for `wait_ms`.
                                        if let Some(stand_cand) = stick
                                            .stand_in_node
                                            .as_ref()
                                            .filter(|sn| **sn != cand.node_key)
                                            .and_then(|sn| {
                                                admitted.iter().find(|c| c.node_key == *sn)
                                            })
                                        {
                                            if let Some(slot) = self
                                                .try_reserve_candidate(
                                                    probe_budget,
                                                    &mut explain,
                                                    snap,
                                                    cur_pool,
                                                    stand_cand,
                                                    req,
                                                    &s_key,
                                                    true,
                                                    true,
                                                    true,
                                                    dry_run,
                                                    now,
                                                )
                                                .await?
                                            {
                                                explain.note(
                                                    AffinityWhy::SessionSpillBusy,
                                                    &cand.node_key,
                                                );
                                                explain.set_affinity(
                                                    AffinityWhy::SessionStandInHit,
                                                    &stand_cand.node_key,
                                                );
                                                if !dry_run {
                                                    tier_rank::compensate_swrr_for_sticky(
                                                        cur_pool,
                                                        stand_cand,
                                                        &admitted,
                                                        &self.swrr_states,
                                                    );
                                                }
                                                return Ok(self.finalize_reserved_slot(
                                                    slot,
                                                    stand_cand.node_cfg,
                                                    snap,
                                                    cur_pool,
                                                    req,
                                                    true,
                                                    gate_guard,
                                                    gate_wait_ms,
                                                    explain,
                                                    dry_run,
                                                    t_total,
                                                    event_kind,
                                                ));
                                            }
                                        }
                                        if wait_ms > 0 && !dry_run && !probe_budget.spill_waited {
                                            if let Some(slot) = self
                                                .wait_single_node_queue(
                                                    cur_pool,
                                                    &cand.node_key,
                                                    req,
                                                    &s_key,
                                                    continuing_node.clone(),
                                                    own_continuing_node.clone(),
                                                    stick.stood_in,
                                                    true,
                                                    wait_ms,
                                                    req_deadline,
                                                )
                                                .await
                                            {
                                                explain.set_affinity(
                                                    AffinityWhy::SessionHitAfterWait,
                                                    &cand.node_key,
                                                );
                                                tier_rank::compensate_swrr_for_sticky(
                                                    cur_pool,
                                                    cand,
                                                    &admitted,
                                                    &self.swrr_states,
                                                );
                                                return Ok(self.finalize_reserved_slot(
                                                    slot,
                                                    cand.node_cfg,
                                                    snap,
                                                    cur_pool,
                                                    req,
                                                    false,
                                                    gate_guard,
                                                    gate_wait_ms,
                                                    explain,
                                                    false,
                                                    t_total,
                                                    event_kind,
                                                ));
                                            }
                                            probe_budget.spill_waited = true;
                                            // Even a pool with no previous peers may now have one.
                                            probe_budget.snapshot_changed =
                                                req.api_key_scope.image_model_ids.is_none()
                                                    && self.config.load().config_version()
                                                        != snap.config_version();
                                            if probe_budget.snapshot_changed
                                                || remaining_deadline_ms(req_deadline) == Some(0)
                                            {
                                                return Err(ScheduleError::PoolExhausted {
                                                    retry_after_sec: Some(1),
                                                    explain: Box::new(explain),
                                                });
                                            }
                                        }
                                        skip_machine_stage = true;
                                        preserve_machine_home = true;
                                        borrow_session_pin = true;
                                        spill_exclude.push(cand.node_key.clone());
                                        explain.note(AffinityWhy::SessionSpillBusy, &cand.node_key);
                                    }
                                    SessionOverflowPolicy::Strict => {
                                        if wait_ms > 0 && !dry_run {
                                            if let Some(slot) = self
                                                .wait_single_node_queue(
                                                    cur_pool,
                                                    &cand.node_key,
                                                    req,
                                                    &s_key,
                                                    continuing_node.clone(),
                                                    own_continuing_node.clone(),
                                                    stick.stood_in,
                                                    true,
                                                    wait_ms,
                                                    req_deadline,
                                                )
                                                .await
                                            {
                                                explain.set_affinity(
                                                    AffinityWhy::SessionHitAfterWait,
                                                    &cand.node_key,
                                                );
                                                tier_rank::compensate_swrr_for_sticky(
                                                    cur_pool,
                                                    cand,
                                                    &admitted,
                                                    &self.swrr_states,
                                                );
                                                return Ok(self.finalize_reserved_slot(
                                                    slot,
                                                    cand.node_cfg,
                                                    snap,
                                                    cur_pool,
                                                    req,
                                                    false,
                                                    gate_guard,
                                                    gate_wait_ms,
                                                    explain,
                                                    false,
                                                    t_total,
                                                    event_kind,
                                                ));
                                            }
                                        }
                                        explain.note(AffinityWhy::SessionSpillBusy, &cand.node_key);
                                        explain.decide_us = t_total.elapsed().as_micros() as u64;
                                        return Err(ScheduleError::SessionNodeBusy {
                                            retry_after_sec: 2,
                                            explain: Box::new(explain),
                                        });
                                    }
                                }

                                // Reuse remembered stand-in node across consecutive transient busy turns
                                // while preserving `pinned_node` so the session returns home once free.
                                if borrow_session_pin {
                                    if let Some(stand_cand) = stick
                                        .stand_in_node
                                        .as_ref()
                                        .filter(|sn| **sn != cand.node_key)
                                        .and_then(|sn| admitted.iter().find(|c| c.node_key == *sn))
                                    {
                                        if let Some(slot) = self
                                            .try_reserve_candidate(
                                                probe_budget,
                                                &mut explain,
                                                snap,
                                                cur_pool,
                                                stand_cand,
                                                req,
                                                &s_key,
                                                true,
                                                true,
                                                true,
                                                dry_run,
                                                now,
                                            )
                                            .await?
                                        {
                                            explain.set_affinity(
                                                AffinityWhy::SessionStandInHit,
                                                &stand_cand.node_key,
                                            );
                                            if !dry_run {
                                                tier_rank::compensate_swrr_for_sticky(
                                                    cur_pool,
                                                    stand_cand,
                                                    &admitted,
                                                    &self.swrr_states,
                                                );
                                            }
                                            return Ok(self.finalize_reserved_slot(
                                                slot,
                                                stand_cand.node_cfg,
                                                snap,
                                                cur_pool,
                                                req,
                                                true,
                                                gate_guard,
                                                gate_wait_ms,
                                                explain,
                                                dry_run,
                                                t_total,
                                                event_kind,
                                            ));
                                        }
                                    }
                                }
                            }
                        } else {
                            let pinned_hard_unavailable = affinity::is_pool_node_hard_unavailable(
                                snap,
                                cur_pool,
                                &stick.pinned_node,
                                &self.nodes,
                                now,
                            );
                            explain.note(AffinityWhy::SessionNodeUnavailable, &stick.pinned_node);

                            if pinned_hard_unavailable {
                                if !dry_run {
                                    self.unbind_session_stick_preserving_prior(
                                        &s_key,
                                        &stick.pinned_node,
                                    );
                                }
                            } else {
                                skip_machine_stage = true;
                                preserve_machine_home = true;
                                borrow_session_pin = borrow_session_pin
                                    || (req.keep_pin_on_model_gate
                                        && pinned_node_model_gated(
                                            req,
                                            &explain,
                                            &stick.pinned_node,
                                        ));

                                if let Some(cand) = stick
                                    .stand_in_node
                                    .as_ref()
                                    .or_else(|| {
                                        stick
                                            .model_gate_hint
                                            .as_ref()
                                            .filter(|_| req.keep_pin_on_model_gate)
                                    })
                                    .and_then(|sn| admitted.iter().find(|c| c.node_key == *sn))
                                {
                                    if let Some(slot) = self
                                        .try_reserve_candidate(
                                            probe_budget,
                                            &mut explain,
                                            snap,
                                            cur_pool,
                                            cand,
                                            req,
                                            &s_key,
                                            true,
                                            true,
                                            true,
                                            dry_run,
                                            now,
                                        )
                                        .await?
                                    {
                                        explain.set_affinity(
                                            AffinityWhy::SessionStandInHit,
                                            &cand.node_key,
                                        );
                                        if !dry_run {
                                            tier_rank::compensate_swrr_for_sticky(
                                                cur_pool,
                                                cand,
                                                &admitted,
                                                &self.swrr_states,
                                            );
                                        }
                                        return Ok(self.finalize_reserved_slot(
                                            slot,
                                            cand.node_cfg,
                                            snap,
                                            cur_pool,
                                            req,
                                            borrow_session_pin,
                                            gate_guard,
                                            gate_wait_ms,
                                            explain,
                                            dry_run,
                                            t_total,
                                            event_kind,
                                        ));
                                    }
                                }
                            }
                        }
                    } else if let Some(p_key) = &parent_key {
                        let parent_node_key =
                            affinity::get_live_session_stick(&self.session_sticks, p_key, now)
                                .map(|s| s.pinned_node)
                                .or_else(|| {
                                    self.leases.iter().find_map(|entry| {
                                        let lease = entry.value();
                                        (&lease.session_key == p_key && lease.expires_at_ms > now)
                                            .then(|| lease.node_key.clone())
                                    })
                                });
                        if let Some(p_node_key) = parent_node_key {
                            if let Some(cand) = admitted.iter().find(|c| c.node_key == p_node_key) {
                                if let Some(slot) = self
                                    .try_reserve_candidate(
                                        probe_budget,
                                        &mut explain,
                                        snap,
                                        cur_pool,
                                        cand,
                                        req,
                                        &s_key,
                                        false,
                                        true,
                                        true,
                                        dry_run,
                                        now,
                                    )
                                    .await?
                                {
                                    explain.set_affinity(
                                        AffinityWhy::SubagentFollowParent,
                                        &cand.node_key,
                                    );
                                    return Ok(self.finalize_reserved_slot(
                                        slot,
                                        cand.node_cfg,
                                        snap,
                                        cur_pool,
                                        req,
                                        false,
                                        gate_guard,
                                        gate_wait_ms,
                                        explain,
                                        dry_run,
                                        t_total,
                                        event_kind,
                                    ));
                                }
                            }
                        }
                    }
                }

                // Stage 2 (Intra-Tier L2 machine_id affinity — ONLY for `CacheFirst`!):
                // Never hijacks `Balanced` weight ratios, never overrides `Fill` weight packing,
                // and strictly respects priority tiers (cannot invert Tier 7 over Tier 9!).
                let mut machine_home_was_full = false;
                if !skip_machine_stage
                    && strategy == IntraTierStrategy::CacheFirst
                    && cur_pool.machine_sticky_enabled
                    && !req.is_ephemeral_probe
                {
                    if let Some(mid) = req.machine_id.as_deref().filter(|s| !s.is_empty()) {
                        let m_key = ScopedMachineKey::new(&cur_pool.id, req.model_family, mid);
                        if let Some(m_stick) =
                            affinity::get_live_machine_stick(&self.machine_sticks, &m_key, now)
                        {
                            explain.affinity.machine_home_node = Some(m_stick.home_node.clone());
                            machine_home_node_key = Some(m_stick.home_node.clone());
                            match admitted.iter().find(|c| c.node_key == m_stick.home_node) {
                                Some(home_cand) => {
                                    if home_cand.waitable_seats
                                        || !home_cand.metrics.has_free_slot()
                                    {
                                        machine_home_was_full = true;
                                        preserve_machine_home = true;
                                        spill_exclude.push(home_cand.node_key.clone());
                                        explain.note(
                                            AffinityWhy::MachineHomeCapacitySpill,
                                            &home_cand.node_key,
                                        );
                                    }
                                }
                                None => {
                                    let excluded_for_seats =
                                        explain.excluded[pool_excluded_start..].iter().any(|e| {
                                            e.node == m_stick.home_node
                                                && matches!(
                                                    e.reason,
                                                    ExcludeReason::CapacityFull
                                                        | ExcludeReason::RpmExceeded
                                                )
                                        });
                                    if excluded_for_seats {
                                        machine_home_was_full = true;
                                        preserve_machine_home = true;
                                        explain.note(
                                            AffinityWhy::MachineHomeCapacitySpill,
                                            &m_stick.home_node,
                                        );
                                    } else {
                                        explain.note(
                                            AffinityWhy::MachineHomeUnavailable,
                                            &m_stick.home_node,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                // Stage 3: Global restricted_band sink + strict role + strict priority tier DESC + intra-tier strategy
                let eligible: Vec<&AdmittedCandidate<'_>> = admitted
                    .iter()
                    .filter(|c| !spill_exclude.contains(&c.node_key))
                    .collect();
                let mut ranked = tier_rank::rank_candidates_with_context(
                    cur_pool,
                    &eligible,
                    &self.swrr_states,
                    machine_home_node_key.as_ref(),
                    &occupancy,
                    Some(&mut explain),
                );

                // An unscoped 008 hint can only break ties among eligible peers.
                // It cannot select a pool, create a wait, or bypass a reservation.
                let hint = if cur_pool.session_sticky_enabled
                    && own_stick.is_none()
                    && parent_key.is_none()
                    && machine_home_node_key.is_none()
                {
                    let key =
                        ScopedSessionKey::new(&cur_pool.id, req.model_family, &req.session_id);
                    self.route_hints
                        .get(&key)
                        .filter(|row| row.expires_at_ms > now)
                        .map(|row| row.node_key.clone())
                } else {
                    None
                };

                // Tier-preserving two-pass reservation:
                // Within each contiguous `(restricted_band, member_role, effective_weight_tier)` group
                // (highest priority tier first):
                // - Pass 1 (`allow_lru_evict = false`): strictly prefer genuinely free execution seats.
                // - Pass 2 (`allow_lru_evict = true`): when every peer in this tier has all seats held
                //   by idle sticky sessions, evict this tier's LRU idle held seat BEFORE spilling to
                //   a lower priority tier (preserving strict priority tiers).
                let mut tier_start = 0usize;
                while tier_start < ranked.len() {
                    let first = ranked[tier_start];
                    let group_key = (
                        first.restricted_band,
                        first.member_role,
                        first.effective_weight_tier,
                    );
                    let mut tier_end = tier_start + 1;
                    while tier_end < ranked.len() {
                        let c = ranked[tier_end];
                        if (c.restricted_band, c.member_role, c.effective_weight_tier) != group_key
                        {
                            break;
                        }
                        tier_end += 1;
                    }
                    if let Some(node) = &hint
                        && let Some(pos) = ranked[tier_start..tier_end]
                            .iter()
                            .position(|c| c.node_key == *node && !c.is_probe_one)
                    {
                        ranked[tier_start..=tier_start + pos].rotate_right(1);
                    }
                    let tier_first = tier_start;
                    tier_start = tier_end;

                    for allow_lru_evict in [false, true] {
                        // Only after all free peers have had their chance. An
                        // earlier deferred peer must not displace a live grant
                        // merely because it precedes its owner in this tier.
                        if allow_lru_evict
                            && let Some(node) = probe_budget.carried_node()
                            && let Some(pos) = ranked[tier_first..tier_end]
                                .iter()
                                .position(|c| !c.is_probe_one && c.node_key == *node)
                        {
                            ranked[tier_first..=tier_first + pos].rotate_right(1);
                        }
                        for index in tier_first..tier_end {
                            let _pending = if !dry_run
                                && !allow_lru_evict
                                && strategy == IntraTierStrategy::Balanced
                                && matches!(
                                    ranked[index].node_type,
                                    NodeType::CodexVm | NodeType::GeminiEnv
                                )
                                && hint.is_none()
                                && tier_end - tier_first > 1
                            {
                                tier_rank::mark_balanced_pick(
                                    cur_pool,
                                    &mut ranked[index..tier_end],
                                    &self.swrr_states,
                                )
                            } else {
                                None
                            };
                            let cand = ranked[index];
                            // Only the ranked pass knows whether there is a
                            // later compatible candidate to try in this pool.
                            probe_budget.has_alternative = index + 1 < ranked.len();
                            let is_machine_home_hit = machine_home_node_key
                                .as_ref()
                                .is_some_and(|hk| *hk == cand.node_key)
                                && cand.restricted_band == 0;
                            let stood_in = if is_machine_home_hit {
                                false
                            } else {
                                preserve_machine_home || machine_home_was_full
                            };
                            let preserve = if is_machine_home_hit {
                                is_downgraded
                            } else {
                                preserve_machine_home || machine_home_was_full
                            };

                            if let Some(slot) = self
                                .try_reserve_candidate(
                                    probe_budget,
                                    &mut explain,
                                    snap,
                                    cur_pool,
                                    cand,
                                    req,
                                    &s_key,
                                    stood_in,
                                    preserve,
                                    allow_lru_evict,
                                    dry_run,
                                    now,
                                )
                                .await?
                            {
                                let keep_pin = borrow_session_pin
                                    || (slot.stood_in && !req.session_affinity_first);
                                let why = if cand.is_probe_one {
                                    AffinityWhy::ProbeOne
                                } else if is_machine_home_hit {
                                    AffinityWhy::MachineHomeHit
                                } else if machine_home_was_full {
                                    AffinityWhy::MachineHomeCapacitySpill
                                } else if !spill_exclude.is_empty() {
                                    AffinityWhy::SessionSpillBusy
                                } else if strategy == IntraTierStrategy::CacheFirst
                                    && !occupancy.is_empty()
                                    && !occupancy.is_occupied(&cand.node_key)
                                    && ranked.iter().any(|peer| {
                                        peer.restricted_band == cand.restricted_band
                                            && peer.member_role == cand.member_role
                                            && peer.effective_weight_tier
                                                == cand.effective_weight_tier
                                            && occupancy.is_occupied(&peer.node_key)
                                    })
                                {
                                    AffinityWhy::UnboundIdleFirst
                                } else {
                                    AffinityWhy::TierRanked
                                };
                                explain.set_affinity(why, &cand.node_key);
                                if !dry_run
                                    && why == AffinityWhy::TierRanked
                                    && cand.node_type == NodeType::GeminiEnv
                                    && !cand.is_ban_probe
                                {
                                    explain.ttft_shadow = self.ttft_shadow(cand, &ranked);
                                }
                                if !dry_run {
                                    if is_machine_home_hit {
                                        tier_rank::compensate_swrr_for_sticky(
                                            cur_pool,
                                            cand,
                                            &admitted,
                                            &self.swrr_states,
                                        );
                                    } else {
                                        tier_rank::commit_swrr_pick(
                                            cur_pool,
                                            cand,
                                            &admitted,
                                            &self.swrr_states,
                                        );
                                    }
                                }
                                return Ok(self.finalize_reserved_slot(
                                    slot,
                                    cand.node_cfg,
                                    snap,
                                    cur_pool,
                                    req,
                                    keep_pin,
                                    gate_guard,
                                    gate_wait_ms,
                                    explain,
                                    dry_run,
                                    t_total,
                                    event_kind,
                                ));
                            } else if !allow_lru_evict && is_machine_home_hit {
                                // Home node raced full right at CAS -> spill immediately with zero wait!
                                machine_home_was_full = true;
                                preserve_machine_home = true;
                                explain.note(AffinityWhy::MachineHomeCapacitySpill, &cand.node_key);
                            }
                        }
                    }
                }

                probe_budget.has_alternative = false;
                // A running request can finish before any excluded peer's reset.
                // Remember this across fallback pools without changing queue eligibility.
                waiting_on_in_flight |= admitted.iter().any(|c| {
                    c.waitable_seats
                        && !c.is_probe_one
                        && !c.is_ban_probe
                        && c.metrics.concurrency_saturated()
                        && c.metrics.idle_copy().has_free_slot()
                });

                // Record dual-mode (`SeatWaitable` + `RecoveryWaitable`) queue eligibility for Pass 2
                // AFTER scanning all authorized fallback pools non-blockingly!
                if !dry_run && !req.no_queue && cur_pool.queue_wait_ms > 0 {
                    let has_seat_waitable = admitted
                        .iter()
                        .any(|c| c.waitable_seats || !c.metrics.has_free_slot());
                    let rec_wait_ms = pool_earliest_until
                        .filter(|&u| u > now && u <= now.saturating_add(cur_pool.recovery_wait_ms))
                        .map(|u| {
                            u.saturating_sub(now)
                                .saturating_add(250)
                                .min(cur_pool.recovery_wait_ms)
                        })
                        .unwrap_or(0);
                    // No admitted candidate could be reserved: wait the configured queue
                    // time whatever the reason was.
                    for m in &cur_pool.members {
                        if m.enabled {
                            self.schedule_node_wakeup_if_needed(&m.node_key, now);
                        }
                    }
                    waitable_pools.push(WaitablePoolPlan {
                        pool: cur_pool.clone(),
                        s_key,
                        continuing_node,
                        own_continuing_node,
                        own_stick_stood_in,
                        preserve_machine_home,
                        machine_home_key: machine_home_node_key,
                        borrow_session_pin,
                        wait_ms: cur_pool.queue_wait_ms.max(rec_wait_ms),
                        queue_kind: if has_seat_waitable {
                            QueueKind::Capacity
                        } else {
                            QueueKind::Recovery
                        },
                    });
                }
            } else if !dry_run && !req.no_queue && cur_pool.queue_wait_ms > 0 {
                // `admitted` is empty. Wait if a member can come back (cooldown, quota window,
                // daily limit) or clearing `transient_tried_nodes` yields a seat. Static
                // exclusions (model, key scope, disabled, request too large) carry no
                // recovery time and are rejected right away.
                let mut eff_earliest = pool_earliest_until;
                let mut seat_waitable_after_reset = false;
                if eff_earliest.is_none() && !req.transient_tried_nodes.is_empty() {
                    let mut probe_req = req.clone();
                    probe_req.transient_tried_nodes.clear();
                    let (re_adm, _, re_until) =
                        admission::filter_members_detailed_with_recovery_window(
                            snap,
                            cur_pool,
                            &probe_req,
                            &self.nodes,
                            Some(&self.daily_ledger),
                            Some(&self.daily_image_ledger),
                            now,
                            continuing_node.as_ref(),
                            own_continuing_node.as_ref(),
                            self.pool_last_probe_ts(&cur_pool.id),
                            cur_pool.recovery_wait_ms,
                            false,
                            Some(&self.account_caps),
                        );
                    if re_adm
                        .iter()
                        .any(|c| c.waitable_seats || !c.metrics.has_free_slot())
                    {
                        seat_waitable_after_reset = true;
                        eff_earliest = Some(now.saturating_add(cur_pool.queue_wait_ms));
                    } else {
                        eff_earliest = re_until;
                    }
                    if let Some(u) = eff_earliest.filter(|&t| t > now) {
                        earliest_restricted_until_ms = Some(match earliest_restricted_until_ms {
                            Some(prev) => prev.min(u),
                            None => u,
                        });
                    }
                }
                let rec_wait_ms = eff_earliest
                    .filter(|&u| u > now && u <= now.saturating_add(cur_pool.recovery_wait_ms))
                    .map(|u| {
                        u.saturating_sub(now)
                            .saturating_add(250)
                            .min(cur_pool.recovery_wait_ms)
                    })
                    .unwrap_or(0);
                if eff_earliest.is_some_and(|u| u > now) {
                    for m in &cur_pool.members {
                        if m.enabled {
                            self.schedule_node_wakeup_if_needed(&m.node_key, now);
                        }
                    }
                    waitable_pools.push(WaitablePoolPlan {
                        pool: cur_pool.clone(),
                        s_key,
                        continuing_node,
                        own_continuing_node,
                        own_stick_stood_in,
                        preserve_machine_home: is_downgraded
                            || session_gate_overflow_node.is_some(),
                        machine_home_key: None,
                        borrow_session_pin: session_gate_overflow_node.is_some(),
                        wait_ms: cur_pool.queue_wait_ms.max(rec_wait_ms),
                        queue_kind: if seat_waitable_after_reset {
                            QueueKind::Capacity
                        } else {
                            QueueKind::Recovery
                        },
                    });
                }
            }

            // Stage 4: Pool-level ordered fallback chain (max depth 3, cycle-safe, auth + prompt guard)
            if !bound_here && let Some(next) = passes.next() {
                explain.record_fallback(&next.id);
                cur_pool = next;
                continue;
            }
            let mut advanced_fallback = false;
            if let Some(next_id) = cur_pool.fallback_pool_id.as_ref().filter(|_| {
                routes.is_empty() && !bound_here && req.api_key_scope.image_model_ids.is_none()
            }) {
                if !is_downgraded && visited_pools.len() < 3 && !visited_pools.contains(next_id) {
                    if let Ok(next_pool) = snap.resolve_authorized_pool(next_id, &req.api_key_scope)
                    {
                        if snap.fallback_prompt_allowed(cur_pool, next_pool) {
                            explain.record_fallback(&next_pool.id);
                            cur_pool = next_pool;
                            advanced_fallback = true;
                        } else {
                            explain.excluded.push(scheduler_proto::ExcludedEntry {
                                pool_id: next_pool.id.clone(),
                                node: CompactString::from(format!("pool:{}", next_pool.id)),
                                reason: scheduler_proto::ExcludeReason::CrossPromptFallbackBlocked,
                                detail: "cross-prompt fallback disabled".to_owned(),
                                transient_ban: None,
                            });
                        }
                    }
                }
            }
            if advanced_fallback {
                continue;
            }

            if probe_budget.exhausted {
                tracing::info!(
                    request_id = %req.request_id,
                    probed = probe_budget.used(),
                    limit = SELECTION_PROBE_LIMIT,
                    "selection probe budget exhausted; remaining candidates count as none this round"
                );
            }

            // Pass 2: All pools in the chain scanned non-blockingly with 0 free slots ->
            // enter joint dual-mode (`SeatWaitable` + `RecoveryWaitable`) queue wait!
            let mut image_limited = self.daily_image_limit_exhausted(snap, &scanned_pools, req);
            // Return to the caller to join the credit check before the recovery queue
            // spends the request budget waiting for a distant plan reset.
            let checking_credits =
                probe_budget.credit_check.is_some() && should_wait_for_credit_check(req, &explain);
            if !waitable_pools.is_empty() && !image_limited && !checking_credits {
                let queue_started = Instant::now();
                let (queue_kind, won) = self
                    .wait_joint_pool_queues(
                        &waitable_pools,
                        req,
                        &explain,
                        is_slot_switch,
                        req_deadline,
                    )
                    .await?;
                explain.queue_kind = Some(queue_kind);
                explain.pool_queue_wait_ms = Some(queue_started.elapsed().as_millis() as u64);
                if let Some((won_idx, slot)) = won {
                    if req_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                        self.rollback_reserved_slot(&slot);
                    } else {
                        let won = &waitable_pools[won_idx];
                        let keep_pin = won.borrow_session_pin
                            || (slot.stood_in && !req.session_affinity_first);
                        explain.resolved_pool_id = won.pool.id.clone();
                        explain.set_affinity(AffinityWhy::PoolFullQueueWake, &slot.node_key);
                        let latest_snap = self.config.load();
                        let target_pool = latest_snap.get_pool(&won.pool.id).unwrap_or(&won.pool);
                        let target_pool = latest_snap.request_pool(target_pool, req);
                        let node_cfg = latest_snap
                            .get_node(&slot.node_key)
                            .or_else(|| snap.get_node(&slot.node_key));
                        if let Some(ncfg) = node_cfg {
                            return Ok(self.finalize_reserved_slot(
                                slot,
                                ncfg,
                                &latest_snap,
                                target_pool,
                                req,
                                keep_pin,
                                gate_guard,
                                gate_wait_ms,
                                explain,
                                false,
                                t_total,
                                event_kind,
                            ));
                        } else {
                            self.rollback_reserved_slot(&slot);
                        }
                    }
                }
                image_limited = self.daily_image_limit_exhausted(snap, &scanned_pools, req);
            }

            explain.concurrency_only_exhausted = req.no_queue
                && !probe_budget.exhausted
                && explain.excluded.is_empty()
                && !admitted.is_empty()
                && admitted.iter().all(|candidate| {
                    // Saturation split: pure concurrency saturation now reports
                    // `ConcurrencyFull` (was the collapsed `SeatsFull` before the split),
                    // so accept exactly that single reason.
                    !candidate.is_probe_one
                        && !candidate.is_ban_probe
                        && candidate.restrict_reasons.as_slice()
                            == [scheduler_proto::RestrictReason::ConcurrencyFull]
                        && candidate.metrics.concurrency_saturated()
                        && candidate.metrics.idle_copy().has_free_slot()
                });
            explain.decide_us = t_total.elapsed().as_micros() as u64;
            explain.daily_image_limit_exhausted = image_limited;
            let now = self.now_ms();
            let retry_after_sec = compute_dynamic_retry_after(
                if image_limited {
                    Some(crate::daily_gate::next_day_reset_ms(
                        now,
                        snap.daily_reset_timezone(),
                    ))
                } else {
                    earliest_restricted_until_ms.filter(|_| !waiting_on_in_flight)
                },
                now,
            );
            return Err(ScheduleError::PoolExhausted {
                retry_after_sec,
                explain: Box::new(explain),
            });
        }
    }

    fn reserved_headroom_blocks_request(
        &self,
        req: &AcquireRequest,
        admitted: &[AdmittedCandidate<'_>],
        dry_run: bool,
    ) -> bool {
        if dry_run
            || self.opts.reserved_headroom_pct == 0
            || self.opts.reserved_headroom_yield_keys.is_empty()
            || req.is_admin_diagnostic
            || req.is_ephemeral_probe
            || req.is_tool_continuation
        {
            return false;
        }
        if !self
            .opts
            .reserved_headroom_yield_keys
            .iter()
            .any(|k| *k == req.api_key_scope.api_key_id)
        {
            return false;
        }
        let mut total_cap: u64 = 0;
        let mut free_cap: u64 = 0;
        for c in admitted {
            if c.is_probe_one || c.is_ban_probe || c.restricted_band >= 2 {
                continue;
            }
            let cap = u64::from(c.metrics.max_concurrency);
            let used = u64::from(c.metrics.in_flight);
            total_cap = total_cap.saturating_add(cap);
            free_cap = free_cap.saturating_add(cap.saturating_sub(used));
        }
        if total_cap < 2 {
            return false;
        }
        let pct = u64::from(self.opts.reserved_headroom_pct.min(90));
        let reserved = (total_cap * pct).div_ceil(100);
        let reserved = reserved.min(total_cap - 1);
        if free_cap <= reserved {
            tracing::debug!(
                request_id = %req.request_id,
                api_key_id = %req.api_key_scope.api_key_id,
                total_cap,
                free_cap,
                reserved,
                pct,
                "yielding request rejected to preserve dynamic pool headroom"
            );
            return true;
        }
        false
    }
}

/// The session's pinned node was excluded only because it cannot serve this
/// model: either the caller reported it as model-gated, or Rust admission
/// dropped it for a model reason (and for nothing else).
/// `(restricted_band, member_role, weight_tier)` priority group key in ranking order
/// (smaller sorts first, see `tier_rank::rank_candidates_with_context`).
#[inline]
fn priority_group_key(c: &AdmittedCandidate<'_>) -> (u8, u8, std::cmp::Reverse<u16>) {
    (
        c.restricted_band,
        tier_rank::role_ordinal(c.member_role),
        std::cmp::Reverse(c.effective_weight_tier),
    )
}

/// R7 escape route: another admitted, non-probe candidate with a free slot right now, in the
/// L1 node's priority group or a better one (P4: quality must never move a session to a
/// lower tier), and strictly healthier than the pinned node per R7 hysteresis rules.
fn sticky_escape_route_exists(
    pool: &PoolConfig,
    cand: &AdmittedCandidate<'_>,
    pinned_quality: Option<&NodeQuality>,
    reason: StickyEscapeReason,
    admitted: &[AdmittedCandidate<'_>],
    spill_exclude: &[NodeKey],
    quality_stats: &QualityStats,
) -> bool {
    let home_group = priority_group_key(cand);
    admitted.iter().any(|p| {
        p.node_key != cand.node_key
            && !spill_exclude.contains(&p.node_key)
            && !p.is_probe_one
            && !p.is_ban_probe
            && p.metrics.has_free_slot()
            && priority_group_key(p) <= home_group
            && quality_stats::is_better_escape_peer(
                reason,
                pinned_quality,
                quality_stats.snapshot(&p.node_key).as_ref(),
                pool,
            )
    })
}

impl SchedulerEngine {
    /// What `ttft_shadow` would have picked instead of `selected`. Record only.
    fn ttft_shadow(
        &self,
        selected: &AdmittedCandidate<'_>,
        ranked: &[&AdmittedCandidate<'_>],
    ) -> Option<scheduler_proto::TtftShadowExplain> {
        let group = priority_group_key(selected);
        let peers: Vec<_> = ranked
            .iter()
            .filter(|c| {
                c.node_key == selected.node_key
                    || (priority_group_key(c) == group
                        && !c.is_probe_one
                        && !c.is_ban_probe
                        && c.metrics.sink_seq == 0
                        && c.metrics.has_free_seat())
            })
            .map(|c| (&c.node_key, self.quality.snapshot(&c.node_key)))
            .collect();
        crate::ttft_shadow::evaluate(&selected.node_key, &peers)
    }
}

fn sticky_escape_explain(
    node_key: &NodeKey,
    reason: StickyEscapeReason,
    quality: Option<&NodeQuality>,
) -> StickyEscapeExplain {
    StickyEscapeExplain {
        node: node_key.clone(),
        reason,
        error_rate: quality.map_or(0.0, |q| q.error_rate),
        ttft_ms: quality.and_then(NodeQuality::ttft_ms_rounded),
    }
}

/// R7 quality escape (TTFT / error-rate EWMA) for a live L1 hit on `cand`. Voluntary, like the
/// standby migration: never mid-tool-loop, never in `Strict` overflow pools, and only when a
/// free healthier slot exists in the same or a better priority group.
fn quality_sticky_escape(
    pool: &PoolConfig,
    req: &AcquireRequest,
    cand: &AdmittedCandidate<'_>,
    admitted: &[AdmittedCandidate<'_>],
    spill_exclude: &[NodeKey],
    quality: Option<NodeQuality>,
    quality_stats: &QualityStats,
) -> Option<StickyEscapeExplain> {
    if req.is_tool_continuation || pool.session_overflow_policy == SessionOverflowPolicy::Strict {
        return None;
    }
    let reason = quality_stats::quality_escape_reason(quality.as_ref(), pool)?;
    sticky_escape_route_exists(
        pool,
        cand,
        quality.as_ref(),
        reason,
        admitted,
        spill_exclude,
        quality_stats,
    )
    .then(|| sticky_escape_explain(&cand.node_key, reason, quality.as_ref()))
}

fn pinned_node_model_gated(
    req: &AcquireRequest,
    explain: &DecisionExplain,
    pinned: &NodeKey,
) -> bool {
    if req.model_gated_node_keys.iter().any(|k| k == pinned) {
        return true;
    }
    let mut any = false;
    for e in explain.excluded.iter().filter(|e| e.node == *pinned) {
        match e.reason {
            scheduler_proto::ExcludeReason::ModelCooldown
            | scheduler_proto::ExcludeReason::ModelUnsupported => any = true,
            _ => return false,
        }
    }
    any
}

#[cfg(test)]
mod headroom_tests {
    use super::*;
    use crate::EngineOptions;
    use scheduler_proto::{BackendNodeConfig, MemberRole, NodeType, Provider};

    fn make_cand<'a>(
        cfg: &'a BackendNodeConfig,
        max_concurrency: u32,
        in_flight: u32,
        restricted_band: u8,
    ) -> AdmittedCandidate<'a> {
        AdmittedCandidate {
            node_key: cfg.node_key.clone(),
            node_type: NodeType::GeminiEnv,
            node_id: cfg.node_id.clone(),
            provider: Provider::Google,
            effective_weight_tier: 1,
            sub_weight: 100,
            member_role: MemberRole::Active,
            member_order: 0,
            is_probe_one: false,
            is_ban_probe: false,
            node_cfg: cfg,
            node_rt: None,
            metrics: crate::node_state::NodeMetricsSnapshot {
                max_concurrency,
                in_flight,
                ..Default::default()
            },
            restricted_band,
            restricted: restricted_band > 0,
            restrict_reasons: SmallVec::new(),
            restriction_until_ms: None,
            waitable_seats: true,
            continuing: false,
            continuing_known_session: false,
            continuing_own_session: false,
        }
    }

    #[test]
    fn reserves_dynamic_headroom_for_non_yield_keys() {
        let engine = SchedulerEngine::new(EngineOptions {
            reserved_headroom_pct: 30,
            reserved_headroom_yield_keys: vec![CompactString::const_new("key_yield")],
            ..Default::default()
        });
        let cfg = BackendNodeConfig {
            node_key: CompactString::const_new("gemini_env:g1"),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::const_new("g1"),
            provider: Provider::Google,
            protocol: Some(CompactString::const_new("gemini")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: scheduler_proto::WeightTierMode::Manual,
            weight_tier: 8,
            auto_weight_tier: None,
            sub_weight: 100,
            supported_models: vec![],
            quota_override: None,
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
            codex_trust_theta: None,
            codex_plan_kappa: None,
            model_allowlist: vec![],
            active_hours_window: None,
            account_session_key: None,
            capacity: scheduler_proto::NodeCapacityConfig {
                sticky_overflow: 0,
                max_concurrency: 10,
                max_sessions: 10,
                max_primary_sessions: None,
                max_subagents_per_session: None,
                max_rpm: None,
            },
            enabled: true,
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
        };
        let mut req = AcquireRequest::default();
        req.api_key_scope.api_key_id = CompactString::const_new("key_yield");

        // 10 healthy slots -> reserve ceil(10 * 30%) = 3 slots.
        let free_4 = vec![make_cand(&cfg, 10, 6, 0)];
        assert!(!engine.reserved_headroom_blocks_request(&req, &free_4, false));

        let free_3 = vec![make_cand(&cfg, 10, 7, 0)];
        assert!(engine.reserved_headroom_blocks_request(&req, &free_3, false));

        // Band-2 cooling slot is excluded from dynamic healthy capacity.
        let with_cooling = vec![make_cand(&cfg, 10, 6, 0), make_cand(&cfg, 10, 10, 2)];
        assert!(!engine.reserved_headroom_blocks_request(&req, &with_cooling, false));

        // Tool continuations bypass the reservation so running turns finish.
        req.is_tool_continuation = true;
        assert!(!engine.reserved_headroom_blocks_request(&req, &free_3, false));
        req.is_tool_continuation = false;

        // A non-yielding key can use the reserved 30%.
        req.api_key_scope.api_key_id = CompactString::const_new("key_primary");
        assert!(!engine.reserved_headroom_blocks_request(&req, &free_3, false));
    }
}
