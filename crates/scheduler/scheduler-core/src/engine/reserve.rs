use super::{InflightCasGuard, SchedulerEngine, SelectionProbeBudget};
use crate::account_cap::AccountConcurrency;
use crate::admission::{self, AdmittedCandidate};
use crate::daily_gate::{DailySessionLedger, SessionGateLimits};
use crate::daily_image_gate::DailyImageLedger;
use crate::node_state::NodeRuntimeState;
use crate::pool_queue::ReservedSlot;
use crate::snapshot::IndexedSnapshot;
use compact_str::CompactString;
use scheduler_proto::{
    AcquireRequest, BackendNodeConfig, DecisionExplain, ExcludeReason, ExcludedEntry, LeaseId,
    NodeType, PoolConfig, PoolId, PoolMemberConfig, ScopedSessionKey,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

enum SeatProbe<'a> {
    Proceed,
    Defer,
    Blocked,
    Probing(&'a NodeRuntimeState),
}

impl Drop for SeatProbe<'_> {
    fn drop(&mut self) {
        if let Self::Probing(rt) = self {
            rt.pending_new_roots.fetch_sub(1, Ordering::Release);
            if let Some(wake) = rt.pending_root_wake.get() {
                wake.notify_waiters();
            }
        }
    }
}

// The ranked pass first tries free seats, then allows eviction in the same tier.
// A Redis permit cannot make an idle sticky seat free in the first pass. Leave
// the candidate in the second pass, where the live check still owns eviction.
fn seat_probe<'a>(
    cand: &AdmittedCandidate<'_>,
    rt: &'a NodeRuntimeState,
    session_key: &ScopedSessionKey,
    now: u64,
    allow_lru_evict: bool,
    overflow: u32,
    budget: &mut SelectionProbeBudget,
) -> SeatProbe<'a> {
    let cap = &cand.node_cfg.capacity;
    let (max_sessions, max_primary) = seat_limits(cand.node_cfg, overflow);
    // Ranking may have happened before another task committed a session.
    // Never use the ranking snapshot as proof of a free local seat.
    if cap.max_sessions == 0 && cap.max_primary_sessions.is_none() {
        return SeatProbe::Proceed;
    }
    let st = rt.inner.lock();
    // Resuming an idle sticky session still consumes an online root. Only a
    // root that is already online can bypass the pending admission count.
    if st.has_online_root(session_key) {
        return SeatProbe::Proceed;
    }
    let online = st.online_root_count();
    let full =
        |n| (max_sessions > 0 && n >= max_sessions) || max_primary.is_some_and(|limit| n >= limit);
    // Even the eviction pass cannot evict an online root. Wait on the
    // existing capacity queue before spending a Redis grant on the last seat.
    let mut pending = rt.pending_new_roots.load(Ordering::Acquire);
    if full(online) {
        return SeatProbe::Blocked;
    }
    if full(online.saturating_add(pending)) {
        let wake = rt.pending_root_wake.get_or_init(Default::default);
        let changed = wake.clone().notified_owned();
        // A probe may drop without taking the node lock. Subscribe first,
        // then recheck so cancellation cannot strand the next request.
        pending = rt.pending_new_roots.load(Ordering::Acquire);
        if full(online.saturating_add(pending)) {
            budget.pending_roots.push(Box::pin(changed));
            return SeatProbe::Blocked;
        }
    }
    // An LRU replacement can still be in flight when the idle seat expires.
    // Make that probe visible to the free pass until the live check finishes.
    // The online-root check above is still valid under the same node lock.
    if !allow_lru_evict
        && max_sessions > 0
        && st.occupied_seat_count_at(now).saturating_add(pending) >= max_sessions
        && !st.has_held_seat_for(session_key, now)
    {
        return SeatProbe::Defer;
    }
    rt.pending_new_roots.fetch_add(1, Ordering::Relaxed);
    SeatProbe::Probing(rt)
}

/// Who is asking: a waiting request also has a place in the shared line.
pub(super) struct Claimant<'a> {
    pub request_id: &'a str,
    /// Zero without a line.
    pub ticket: u64,
    /// The line just reached this request at this node.
    pub offered: bool,
}

pub(super) enum Authorization {
    Local,
    Busy,
    /// Full by the local count, without asking the board.
    LocalBusy,
    Shared(Box<dyn crate::execution::ExecutionPermit>, u32),
}

/// Unbound capacity belongs only to this request's immediate replan. The
/// next round still has to authorize the caller and select a live candidate.
pub(super) struct ReplanPermit {
    node: scheduler_proto::NodeKey,
    generation: Option<u64>,
    capacity: u32,
    permit: Option<Box<dyn crate::execution::ExecutionPermit>>,
}

impl Drop for ReplanPermit {
    fn drop(&mut self) {
        // No upstream execution is possible before binding. Cancellation and
        // policy errors must explicitly return even an already granted permit.
        if let Some(permit) = self.permit.take() {
            permit.release();
        }
    }
}

impl SelectionProbeBudget {
    pub(super) fn carried_node(&self) -> Option<&scheduler_proto::NodeKey> {
        self.carried.as_ref().map(|held| &held.node)
    }

    pub(super) async fn release_carried(
        &mut self,
    ) -> Result<(), crate::execution::ExecutionUnavailable> {
        if let Some(mut held) = self.carried.take()
            && let Some(permit) = held.permit.take()
        {
            permit.release_unbound().await?;
        }
        Ok(())
    }
}

/// Session limits for one request. A returning session may exceed each of them,
/// including the Codex conversation window, by the same `overflow`. 0 stays unlimited.
fn seat_limits(node: &BackendNodeConfig, overflow: u32) -> (u32, Option<u32>) {
    let cap = &node.capacity;
    let max_sessions = if cap.max_sessions == 0 {
        0
    } else {
        cap.max_sessions.saturating_add(overflow)
    };
    let max_primary = cap
        .max_primary_sessions
        .map(|limit| limit.saturating_add(overflow));
    (max_sessions, max_primary)
}

fn available_capacity(node: &BackendNodeConfig, rt: &NodeRuntimeState) -> (u32, u32) {
    let (local, external, effective, _) = rt.fast.load_packed();
    let cap = node
        .capacity
        .max_concurrency
        .min(u32::from(effective))
        .saturating_sub(u32::from(external));
    (u32::from(local), cap)
}

impl SchedulerEngine {
    /// Install once during gateway startup, before accepting any requests.
    pub fn install_execution_board(
        &self,
        board: Arc<dyn crate::execution::ExecutionBoard>,
    ) -> Result<(), &'static str> {
        if !self.leases.is_empty() {
            return Err("scheduler already serving");
        }
        self.execution
            .set(board)
            .map_err(|_| "execution board already installed")
    }

    /// Requests this session may run above the limits of `node`: zero unless its
    /// own live sticky record names the node.
    /// Child agents follow the ordinary limits. Never call under a node lock.
    pub(super) fn returning_overflow(
        &self,
        pool: &PoolConfig,
        node: &BackendNodeConfig,
        rt: &NodeRuntimeState,
        req: &AcquireRequest,
        session_key: &ScopedSessionKey,
        now: u64,
    ) -> u32 {
        if node.capacity.sticky_overflow == 0
            || !pool.session_sticky_enabled
            || req.is_ephemeral_probe
            || req
                .parent_session_id
                .as_deref()
                .is_some_and(|parent| !parent.is_empty() && parent != req.session_id)
        {
            return 0;
        }
        let home = crate::affinity::get_live_session_stick_with_legacy(
            &self.session_sticks,
            &session_key.pool_id,
            session_key.model_family,
            &session_key.api_key_id,
            &session_key.session_id,
            req.legacy_session_id.as_ref(),
            now,
        )
        .map(|(stick, _)| stick.pinned_node);
        if home.as_ref() != Some(&node.node_key) {
            return 0;
        }
        rt.inner.lock().usable_overflow(node)
    }

    pub(super) async fn authorize_candidate(
        &self,
        node: &BackendNodeConfig,
        rt: &NodeRuntimeState,
        overflow: u32,
        dry_run: bool,
        claimant: Claimant<'_>,
        carried: Option<ReplanPermit>,
    ) -> Result<Authorization, crate::execution::ExecutionUnavailable> {
        let Claimant {
            request_id,
            ticket,
            offered,
        } = claimant;
        let Some(board) = self.execution.get().filter(|_| !dry_run) else {
            return Ok(Authorization::Local);
        };
        // The limit of this request, so a permit granted to a returning session
        // is given back once the session has lost that status.
        let limit = |cap: u32| {
            if cap == 0 {
                0
            } else {
                cap.saturating_add(overflow)
            }
        };
        if let Some(mut held) = carried {
            let (local, cap) = available_capacity(node, rt);
            if let Some(permit) = held.permit.take() {
                if held.node == node.node_key && held.capacity == limit(cap) && local < limit(cap) {
                    tracing::debug!(target: "gateway_execution::reuse", %request_id, node = %node.node_key);
                    return Ok(Authorization::Shared(permit, limit(cap)));
                }
                // A different destination or limit requires an acknowledged
                // release before any further claim, including on a busy board.
                permit.release_unbound().await?;
            }
        }
        let (local, cap) = available_capacity(node, rt);
        if local >= limit(cap) {
            return Ok(Authorization::LocalBusy);
        }
        Ok(
            match board
                .claim_waiting(&node.node_key, cap, overflow, request_id, ticket, offered)
                .await?
            {
                Some(permit) => Authorization::Shared(permit, limit(cap)),
                None => Authorization::Busy,
            },
        )
    }

    pub(super) async fn bind_execution(
        &self,
        auth: Authorization,
        slot: Option<ReservedSlot>,
    ) -> Result<Option<ReservedSlot>, crate::execution::ExecutionUnavailable> {
        if let Authorization::Shared(permit, _) = auth {
            // Recheck live health and session gates after I/O. Never wait for
            // another slot while holding this grant.
            if let Some(s) = &slot {
                self.execution_permits.insert(s.lease_id.clone(), permit);
            } else {
                // A batch queued for release can still own its Redis slot.
                // Do not probe the next candidate until Redis has acknowledged it.
                permit.release_unbound().await?;
            }
        }
        Ok(slot)
    }

    pub(super) fn pool_last_probe_ts(&self, pool_id: &PoolId) -> Option<u64> {
        self.pool_last_probe_at_ms
            .get(pool_id)
            .map(|slot| slot.load(Ordering::Acquire))
            .filter(|&ts| ts > 0)
    }

    /// Lock-free CAS claim for the pool-level probeOne throttle window (zero nested locks).
    /// When no failed probe has armed the pool window (`cur == 0`), returns a no-op guard so
    /// concurrent head-of-line unlock across distinct cooled nodes remains intact. Once armed,
    /// strictly one probe can claim the post-1000ms wake-up slot; any reservation failure rolls
    /// back via `Drop`.
    fn try_claim_pool_probe_slot(&self, pool_id: &PoolId, now: u64) -> Option<PoolProbeClaimGuard> {
        let Some(slot) = self
            .pool_last_probe_at_ms
            .get(pool_id)
            .map(|e| e.value().clone())
        else {
            return Some(PoolProbeClaimGuard::noop());
        };
        let claimed = now.max(1);
        let mut cur = slot.load(Ordering::Acquire);
        loop {
            if cur == 0 {
                return Some(PoolProbeClaimGuard::noop());
            }
            if now.saturating_sub(cur) < admission::PROBE_ONE_MIN_INTERVAL_MS {
                return None;
            }
            match slot.compare_exchange_weak(cur, claimed, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    return Some(PoolProbeClaimGuard {
                        slot: Some(slot),
                        prev: cur,
                        claimed,
                        armed: true,
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    pub(super) fn record_pool_probe_timestamp(&self, pool_id: &PoolId, ts: u64) {
        let slot = self
            .pool_last_probe_at_ms
            .entry(pool_id.clone())
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .clone();
        slot.fetch_max(ts.max(1), Ordering::AcqRel);
    }

    pub(super) fn clear_pool_probe_timestamp(&self, pool_id: &PoolId) {
        if let Some(slot) = self.pool_last_probe_at_ms.get(pool_id) {
            slot.store(0, Ordering::Release);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn try_reserve_candidate(
        &self,
        budget: &mut SelectionProbeBudget,
        explain: &mut DecisionExplain,
        snap: &IndexedSnapshot,
        pool: &PoolConfig,
        cand: &AdmittedCandidate<'_>,
        req: &AcquireRequest,
        session_key: &ScopedSessionKey,
        stood_in: bool,
        preserve_machine_home: bool,
        allow_lru_evict: bool,
        dry_run: bool,
        now: u64,
    ) -> Result<Option<ReservedSlot>, scheduler_proto::ScheduleError> {
        // Child sessions may share a verified root. Leave them to the full
        // lineage check, and never take a node lock across board I/O.
        if budget.is_blocked(&cand.node_key) {
            return Ok(None);
        }
        if let Some(held) = &budget.carried
            && held.node == cand.node_key
            && (held.generation.is_none()
                || held.generation != snap.node_generation(&cand.node_key))
        {
            // Never bind the retired generation or issue a duplicate claim.
            budget.snapshot_changed = true;
            return Err(scheduler_proto::ScheduleError::PoolExhausted {
                retry_after_sec: Some(1),
                explain: Box::new(explain.clone()),
            });
        }
        let fallback;
        let rt = match cand.node_rt.as_deref() {
            Some(rt) => rt,
            None => {
                fallback = self.get_or_ensure_node_state(&cand.node_key);
                &fallback
            }
        };
        let overflow = self.returning_overflow(pool, cand.node_cfg, rt, req, session_key, now);
        if overflow > 0 && !budget.returning.contains(&cand.node_key) {
            budget.returning.push(cand.node_key.clone());
        }
        let probe = if !dry_run
            && !req.is_ephemeral_probe
            && req.parent_session_id.is_none()
            && self.execution.get().is_some()
        {
            seat_probe(
                cand,
                rt,
                session_key,
                self.now_ms(),
                allow_lru_evict,
                overflow,
                budget,
            )
        } else {
            SeatProbe::Proceed
        };
        if matches!(probe, SeatProbe::Blocked) {
            budget.block(&cand.node_key);
            return Ok(None);
        }
        if matches!(probe, SeatProbe::Defer) {
            budget.deferred_seats += 1;
            return Ok(None);
        }
        // A turn is worth one command, whatever the hints and the probe limit say.
        let offered = !dry_run && budget.turns.contains(&cand.node_key);
        // Avoid contending on the shared hint map for every idle sticky seat
        // in the free pass. Recheck hints only when this candidate can proceed.
        if !dry_run
            && overflow == 0
            && !offered
            && budget.has_alternative
            && budget
                .carried
                .as_ref()
                .is_none_or(|held| held.node != cand.node_key)
            && let Some(board) = self.execution.get()
        {
            let (_, cap) = available_capacity(cand.node_cfg, rt);
            if board.prefer_alternative(&cand.node_key, cap) {
                tracing::debug!(target:"gateway_execution::redirect", node = %cand.node_key, request_id = %req.request_id);
                tracing::debug!(target:"gateway_execution::suppressed", node = %cand.node_key, request_id = %req.request_id);
                budget.block_full(&cand.node_key);
                return Ok(None);
            }
        }
        // Ranking and seat scans can already have crossed a sync. If so,
        // restart before spending a grant against a retired candidate.
        if !dry_run
            && self.execution.get().is_some()
            && self.config.load().config_version() != snap.config_version()
        {
            budget.snapshot_changed = true;
            return Err(scheduler_proto::ScheduleError::PoolExhausted {
                retry_after_sec: Some(1),
                explain: Box::new(explain.clone()),
            });
        }
        let admitted = offered || budget.admit(&cand.node_key);
        explain.probe_budget_used = budget.used() as u32;
        if !admitted {
            if !dry_run
                && !budget.unprobed.contains(&cand.node_key)
                && self.execution.get().is_some_and(|b| b.shares_queue())
            {
                budget.unprobed.push(cand.node_key.clone());
            }
            return Ok(None);
        }
        let auth = self
            .authorize_candidate(
                cand.node_cfg,
                rt,
                overflow,
                dry_run,
                Claimant {
                    request_id: &req.request_id,
                    ticket: budget.ticket,
                    offered,
                },
                budget.carried.take(),
            )
            .await
            .map_err(|_| {
                // Loss of authority must never wait on an unrelated busy node.
                budget.clear_blocked();
                scheduler_proto::ScheduleError::PoolExhausted {
                    retry_after_sec: Some(1),
                    explain: Box::new(explain.clone()),
                }
            })?;
        match auth {
            Authorization::Busy => {
                budget.block_full(&cand.node_key);
                return Ok(None);
            }
            Authorization::LocalBusy => {
                budget.block_local(&cand.node_key);
                return Ok(None);
            }
            Authorization::Local | Authorization::Shared(..) => {}
        }
        let member = pool
            .members
            .iter()
            .find(|m| m.node_key == cand.node_key)
            .cloned()
            .unwrap_or(PoolMemberConfig {
                node_key: cand.node_key.clone(),
                node_type: cand.node_type,
                node_id: cand.node_id.clone(),
                enabled: true,
                member_role: cand.member_role,
                weight_tier_override: Some(cand.effective_weight_tier),
                sub_weight_override: Some(cand.sub_weight),
                prompt_mask_override: None,
                member_order: cand.member_order,
            });
        let mut deferred_idle = false;
        let slot = self.try_reserve_slot(
            snap,
            pool,
            &member,
            cand.node_cfg,
            rt,
            req,
            session_key,
            stood_in,
            preserve_machine_home,
            cand.continuing,
            cand.continuing_known_session,
            cand.continuing_own_session,
            cand.is_probe_one,
            allow_lru_evict,
            &mut deferred_idle,
            dry_run,
            Some(&mut *explain),
            if self.execution.get().is_some() {
                self.now_ms()
            } else {
                now
            },
        );
        drop(probe);
        if !dry_run
            && slot.is_none()
            && self.config.load().config_version() != snap.config_version()
        {
            // After both local replans, leave this candidate unreserved. The
            // normal pool queue scans the current snapshot on entry and wake.
            if budget.queue_on_snapshot_change && matches!(auth, Authorization::Local) {
                return Ok(None);
            }
            if let Authorization::Shared(permit, capacity) = auth {
                budget.carried = Some(ReplanPermit {
                    node: cand.node_key.clone(),
                    generation: snap.node_generation(&cand.node_key),
                    capacity,
                    permit: Some(permit),
                });
            }
            budget.snapshot_changed = true;
            return Err(scheduler_proto::ScheduleError::PoolExhausted {
                retry_after_sec: Some(1),
                explain: Box::new(explain.clone()),
            });
        }
        // During the Redis round trip another turn can leave an idle sticky
        // seat. Keep this unbound permit through the same tier's free scan.
        // The eviction pass must still revalidate the node and all live gates.
        // Switching candidates requires an acknowledged release as usual.
        if deferred_idle && let Authorization::Shared(permit, capacity) = auth {
            tracing::debug!(target:"gateway_execution::carry_idle", request_id = %req.request_id, node = %cand.node_key);
            budget.carried = Some(ReplanPermit {
                node: cand.node_key.clone(),
                generation: snap.node_generation(&cand.node_key),
                capacity,
                permit: Some(permit),
            });
            return Ok(None);
        }
        let slot = self.bind_execution(auth, slot).await.map_err(|_| {
            budget.clear_blocked();
            scheduler_proto::ScheduleError::PoolExhausted {
                retry_after_sec: Some(1),
                explain: Box::new(explain.clone()),
            }
        })?;
        Ok(slot)
    }

    /// Atomic CAS fast-path + live cold gate verification + atomic daily session gate reservation.
    /// NEVER nests `NodeMutable` with `DailySessionLedger`, `PoolAdmissionQueue`, or `SessionGate`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_reserve_slot(
        &self,
        snap: &IndexedSnapshot,
        pool: &PoolConfig,
        member: &PoolMemberConfig,
        node: &BackendNodeConfig,
        rt: &NodeRuntimeState,
        req: &AcquireRequest,
        session_key: &ScopedSessionKey,
        stood_in: bool,
        preserve_machine_home: bool,
        continuing: bool,
        continuing_known_session: bool,
        continuing_own_session: bool,
        is_probe_one: bool,
        allow_lru_evict: bool,
        deferred_idle: &mut bool,
        dry_run: bool,
        explain: Option<&mut DecisionExplain>,
        now: u64,
    ) -> Option<ReservedSlot> {
        if snap
            .excluded_from_virtual_by_exclusive_pool(&pool.id, &node.node_key, req)
            .is_some()
        {
            return None;
        }
        if req.api_key_scope.image_model_ids.is_some()
            && (snap.config_version() != self.config_snapshot().config_version()
                || !admission::request_matches_static_node(pool, member, node, req))
        {
            return None;
        }
        let is_admin_pin =
            req.is_admin_diagnostic && req.pin_node_key.as_deref().is_some_and(|k| !k.is_empty());
        let cap = &node.capacity;
        let overflow = self.returning_overflow(pool, node, rt, req, session_key, now);
        let (max_sessions, max_primary_sessions) = seat_limits(node, overflow);

        // 1. Lock-free single-word CAS reservation on `AtomicNodeFast::packed_cap` (zero lock if full/busy!).
        let mut cas_guard = if !dry_run {
            if !rt
                .fast
                .try_inc_inflight_cas(cap.max_concurrency, overflow, is_admin_pin)
            {
                return None;
            }
            let mut guard = InflightCasGuard::new(rt);
            // 1b. Optional account-level cap: one atomic check-and-increment on the shared
            // account counter, taken BEFORE `NodeMutable` (never nested). A node that loses this
            // race is refused exactly like a node that raced full on its own CAS: the guard
            // drops the node reservation on the way out. Admin pins bypass it like they bypass
            // the per-node cap.
            if !is_admin_pin {
                let account_cap = snap.raw.codex_quota.account_max_concurrency;
                if let Some(key) = AccountConcurrency::shared_key(node).filter(|_| account_cap > 0)
                {
                    let account_cap = account_cap.saturating_add(overflow);
                    if !self.account_caps.try_acquire(&key, account_cap) {
                        if let Some(ex) = explain {
                            ex.excluded.push(ExcludedEntry {
                                pool_id: pool.id.clone(),
                                node: node.node_key.clone(),
                                reason: ExcludeReason::CapacityFull,
                                detail: format!(
                                    "account_concurrency={}/{}",
                                    self.account_caps.in_flight(&key),
                                    account_cap
                                ),
                                transient_ban: None,
                            });
                        }
                        return None;
                    }
                    guard = guard.with_account(&self.account_caps, key);
                }
            }
            Some(guard)
        } else {
            None
        };

        // A fallback pool has its own caller namespace. Recheck before charging a child.
        let (parent_key, ancestors) = self.verified_lineage(req, pool, now).unzip();
        // A repeated ID must not grow a cycle of retained C -> G -> C paths.
        let mut ancestors = ancestors.flatten();
        if let Some(prior) = ancestors
            .as_ref()
            .and_then(|path| path.find(&req.session_id))
        {
            ancestors = prior.parent.clone();
        }

        // Claim the pool-level probeOne throttle slot BEFORE taking `NodeMutable` (zero nested
        // locks). Automatically rolls back via `Drop` if node/daily reservation fails below.
        let mut pool_probe_claim = if is_probe_one && !dry_run {
            Some(self.try_claim_pool_probe_slot(&pool.id, now)?)
        } else {
            None
        };

        let effective_weight_tier =
            admission::resolve_live_effective_weight_tier(member, node, Some(rt), now);
        let sub_weight = member
            .sub_weight_override
            .unwrap_or(node.sub_weight)
            .clamp(1, 1000);

        let (lease_id, daily_check_info, root_online) = {
            let mut st = rt.inner.lock();
            // The kernel limit may have changed since `overflow` was read.
            let overflow = overflow.min(st.usable_overflow_at(node, now));
            // Read before this lease marks the root online itself.
            let root_online = DailySessionLedger::codex_child_root(req).is_some()
                && parent_key
                    .as_ref()
                    .is_some_and(|pk| st.has_seat_for(pk, now));

            // Selection, the CAS and queue handoff may all precede a sync.
            // Only charge the selected capacity while its version is current.
            if self.config.load().config_version() != snap.config_version() {
                return None;
            }

            // Also covers pinned diagnostics, queue handoff and marks learned since selection.
            if req.input_audio
                && node.node_type == NodeType::CodexVm
                && st.audio_unsupported(&req.model, now)
            {
                if let Some(ex) = explain {
                    ex.excluded.push(admission::audio_exclusion(pool, node));
                }
                return None;
            }

            let effective_plan_tier: Option<CompactString> = if st.plan_tier_live_authoritative {
                st.plan_tier_override.clone()
            } else {
                node.plan_tier.clone()
            };
            let effective_override = if st.quota_override_live_authoritative {
                st.quota_override_live.clone()
            } else {
                node.quota_override.clone()
            };

            // Before the seat, RPM and eviction side effects below: a queued image request is
            // retried on every wakeup and must not spend this account's text capacity.
            let daily_image_limit = DailyImageLedger::resolve_limit(
                &snap.raw.codex_quota,
                node,
                effective_override.as_ref(),
            );
            if !self.daily_image_ledger.is_available(
                &DailyImageLedger::account_key(node),
                daily_image_limit,
                req.requested_image_count,
                is_admin_pin || req.is_admin_diagnostic,
                snap.daily_reset_timezone(),
                now,
            ) {
                return None;
            }

            // Live gate re-check atomically inside `NodeMutable` lock (covers queued wakeups & races!)
            let group_keys = admission::applicable_gemini_group_keys(
                req.model_group.as_deref(),
                req.quota_group.as_deref(),
            );
            // A pinned model test spends the same weekly quota as a regular turn.
            if is_admin_pin
                && admission::codex_week_spent(node, st.effective_quota_7d_pct(now))
                && !admission::codex_has_spendable_credits(node, Some(&st), now)
            {
                return None;
            }
            if !is_admin_pin {
                if is_probe_one {
                    let strict_no_probe = node.node_type == NodeType::GeminiEnv
                        && ((st.node_cooldown_until_ms > now
                            && st.node_cooldown_reason.as_deref() == Some("quota_exhausted"))
                            || admission::active_model_cooldown(
                                &st,
                                &req.model,
                                req.model_group.as_deref(),
                                req.quota_group.as_deref(),
                                now,
                            )
                            .is_some_and(|a| a.has_quota_exhausted)
                            || group_keys.iter().any(|&g| {
                                st.model_group_cooldowns.get(g).is_some_and(|mc| {
                                    mc.until_ms > now && mc.reason.as_str() == "quota_exhausted"
                                })
                            }));
                    if strict_no_probe
                        || admission::codex_probe_blocked(
                            node,
                            Some(&st),
                            &st.snapshot_metrics_at(cap, now),
                            &snap.raw.codex_quota,
                            continuing_own_session,
                            now,
                        )
                        || (st.node_cooldown_until_ms > now
                            && st.node_cooldown_reason.as_deref() == Some("auth_error"))
                        || st.probe_in_flight
                        || (st.last_probe_at_ms > 0
                            && now.saturating_sub(st.last_probe_at_ms)
                                < admission::PROBE_ONE_MIN_INTERVAL_MS)
                        || st.permanent_unschedulable
                        || !st.effective_schedulable()
                        || !st.active_hours_ok
                        || !st.proxy_ready
                        || !st.effective_crag_license_ok()
                        || admission::openai_degraded_blocks(node, &st, Some(req))
                        || st.transient_ban_blocks_dispatch(now)
                        || (st.host_memory_pressure && !continuing)
                        || (st.new_sessions_blocked && !continuing_known_session)
                    {
                        return None;
                    }
                } else {
                    let (cls, _) = admission::classify_node_with_state(
                        snap,
                        pool,
                        member,
                        node,
                        Some(&st),
                        Some(req),
                        continuing,
                        continuing_known_session,
                        continuing_own_session,
                        None, // Daily ledger verified right after releasing `st` lock (no nesting!)
                        None, // Daily image ledger verified right after releasing `st` lock (no nesting!)
                        Some(&self.account_caps),
                        now,
                    );
                    if !cls.dispatchable_now {
                        return None;
                    }
                }
            } else if node.node_type != NodeType::GeminiEnv
                && !is_probe_one
                && (st.node_cooldown_until_ms > now
                    || st.transient_ban_blocks_dispatch(now)
                    || admission::active_model_cooldown(
                        &st,
                        &req.model,
                        req.model_group.as_deref(),
                        req.quota_group.as_deref(),
                        now,
                    )
                    .is_some())
            {
                return None;
            }

            // Concurrency & kernel-saturation limit (SSOT: `node.capacity` already resolves
            // inherited tier defaults vs. per-slot overrides, matching `admission` / `live_snapshot`).
            let eff_max_concurrency = st.effective_max_concurrency_at(cap, now);
            // `ready_slots == 0` means every kernel slot ran a request when the kernel was
            // sampled. The end of any request here discards that sample.
            let kernel_slots_full =
                !is_admin_pin && !continuing_own_session && now < st.kernel_full_until_ms();
            if (!is_admin_pin && st.kernel_busy)
                || kernel_slots_full
                || eff_max_concurrency == 0
                || st.effective_in_flight() >= eff_max_concurrency.saturating_add(overflow)
            {
                return None;
            }

            // Non-ephemeral session, held-seat, primary-session, subagent, and RPM checks
            if !req.is_ephemeral_probe {
                if !dry_run && st.prune_expired_held_seats(now) {
                    st.sync_fast(&rt.fast);
                }

                let mut need_evict = false;
                let existing_turn = st.active_sessions.contains_key(session_key);
                if existing_turn
                    && st.active_session_parents.get(session_key) != parent_key.as_ref()
                {
                    return None;
                }
                let root = parent_key.as_ref().unwrap_or(session_key);
                let already_active = st.has_online_root(root);
                let merging_idle = parent_key.is_some()
                    && st.can_be_idle(session_key)
                    && st
                        .held_seats
                        .get(session_key)
                        .is_some_and(|h| h.held_until_ms > now);
                if max_sessions > 0 {
                    if !already_active && st.online_root_count() >= max_sessions {
                        return None;
                    }
                    let has_own_seat = merging_idle || st.has_seat_for(root, now);
                    if !has_own_seat && st.occupied_seat_count_at(now) >= max_sessions {
                        if !st.has_evictable_idle_held_seat(now) {
                            return None;
                        }
                        if !allow_lru_evict {
                            *deferred_idle = true;
                            return None;
                        }
                        need_evict = true;
                    }
                }
                if !already_active
                    && max_primary_sessions.is_some_and(|max| st.online_root_count() >= max)
                {
                    return None;
                }
                if let (Some(max_sub), Some(pk)) =
                    (cap.max_subagents_per_session, parent_key.as_ref())
                {
                    let cur_subs = st.active_subagents.get(pk).copied().unwrap_or(0);
                    if !existing_turn && cur_subs >= max_sub {
                        return None;
                    }
                }

                if let Some(max_rpm) = cap.max_rpm {
                    st.prune_rpm(now);
                    if (st.rpm_ring.len() as u32) >= max_rpm {
                        return None;
                    }
                }

                // Perform LRU idle held-seat eviction only AFTER all admission checks (including RPM) passed.
                if !dry_run && need_evict {
                    while st.occupied_seat_count_at(now) >= max_sessions {
                        st.evict_oldest_idle_held_seat(now)?;
                    }
                }
            }

            let daily_limit = if node.node_type == NodeType::CodexVm {
                SessionGateLimits::daily_only(snap.raw.codex_quota.daily_session_limit)
            } else {
                SessionGateLimits {
                    daily: DailySessionLedger::resolve_limit(
                        snap.raw.anthropic_quota.as_ref(),
                        node,
                        effective_plan_tier.as_deref(),
                        effective_override.as_ref(),
                    ),
                    hourly: DailySessionLedger::resolve_hourly_limit(
                        snap.raw.anthropic_quota.as_ref(),
                        node,
                        effective_plan_tier.as_deref(),
                    ),
                }
            };
            let node_daily_used = st.daily_sessions_used;

            let lease_id = if dry_run {
                CompactString::const_new("dry_run")
            } else {
                let id = self.next_lease_id();
                st.in_flight = st.in_flight.saturating_add(1);
                st.live_leases.insert(id.clone());
                if is_probe_one {
                    st.probe_in_flight = true;
                    st.last_probe_at_ms = now.max(1);
                }
                // Q1 = B: claim the single half-open probe atomically with the reservation.
                st.note_reserved_for_transient_ban(&id, now);
                if !req.is_ephemeral_probe {
                    st.begin_root_turn(parent_key.as_ref().unwrap_or(session_key));
                    *st.active_sessions.entry(session_key.clone()).or_insert(0) += 1;
                    if let Some(mid) = req.machine_id.as_deref().filter(|s| !s.is_empty()) {
                        st.active_session_machines
                            .insert(session_key.clone(), CompactString::from(mid));
                    }
                    if let Some(pk) = parent_key.as_ref() {
                        if st
                            .active_session_parents
                            .insert(session_key.clone(), pk.clone())
                            .is_none()
                        {
                            // Hide the old independent seat with the child reservation. Keep
                            // its original expiry until daily admission and handoff succeed.
                            st.set_idle(session_key, false);
                            *st.active_subagents.entry(pk.clone()).or_insert(0) += 1;
                        }
                    } else {
                        *st.active_primary_sessions
                            .entry(session_key.clone())
                            .or_insert(0) += 1;
                    }
                    st.prune_rpm(now);
                    st.rpm_ring.push_back(now);
                }
                st.sync_fast(&rt.fast);
                id
            };
            (
                lease_id,
                (daily_limit, node_daily_used, daily_image_limit),
                root_online,
            )
        }; // `NodeMutable` lock released!

        // Disarm the raw CAS guard now that `st` and `rt.fast` are in lockstep;
        // if daily ledger fails below, we roll back BOTH `st` and `rt.fast` cleanly.
        // The account-level reservation moves onto the slot, so every later rollback path
        // releases it together with the node slot.
        let reserved_account_key = cas_guard
            .as_ref()
            .and_then(InflightCasGuard::account_key)
            .cloned();
        if let Some(mut g) = cas_guard.take() {
            g.disarm();
        }

        // 2. Atomic daily session creation gate check/reservation (outside `NodeMutable` lock!)
        let (daily_limit, node_daily_used, daily_image_limit) = daily_check_info;
        let mut reserved_daily_account: Option<CompactString> = None;
        if !daily_limit.is_off() {
            let tz = snap
                .raw
                .anthropic_quota
                .as_ref()
                .map(|p| p.quota.daily_session_gate.reset_timezone.as_str())
                .unwrap_or("UTC");
            let acc_key = DailySessionLedger::account_key(node);
            let is_summary_fork =
                req.is_ephemeral_probe && req.session_id_source.as_deref() == Some("summary_fork");
            let exempt = is_admin_pin
                || continuing_own_session
                || root_online
                || is_summary_fork
                || (node.node_type == NodeType::CodexVm && req.is_ephemeral_probe);
            // A Codex child thread is charged to its root only when the server knows that root:
            // a live lineage or the root's own daily entry on this account. Otherwise it is an
            // ordinary new session.
            let own_sid = DailySessionLedger::session_key(
                node.node_type,
                &req.api_key_scope.api_key_id,
                &req.session_id,
            );
            let root_sid = DailySessionLedger::request_session_key(node.node_type, req, |k| {
                self.daily_ledger
                    .is_session_continuing_for_account(&acc_key, k, now)
            });
            let under_root = root_sid != own_sid
                && (parent_key.is_some()
                    || self
                        .daily_ledger
                        .is_session_continuing_for_account(&acc_key, &root_sid, now));
            let daily_sid = if under_root { root_sid } else { own_sid };
            let ok = if dry_run || under_root || !DailySessionLedger::countable(node.node_type, req)
            {
                self.daily_ledger.is_available_gated(
                    &acc_key,
                    daily_limit,
                    node_daily_used,
                    Some(daily_sid.as_str()),
                    exempt,
                    tz,
                    now,
                )
            } else {
                let res = self.daily_ledger.try_reserve_gated(
                    &acc_key,
                    daily_limit,
                    node_daily_used,
                    &lease_id,
                    &daily_sid,
                    exempt,
                    tz,
                    now,
                );
                if res && !exempt {
                    reserved_daily_account = Some(acc_key);
                }
                res
            };
            if !ok {
                if !dry_run {
                    self.rollback_node_slot_raw(
                        rt,
                        &lease_id,
                        session_key,
                        parent_key.as_ref(),
                        req.is_ephemeral_probe,
                        is_probe_one,
                        reserved_account_key.as_ref(),
                    );
                    Self::undo_ban_probe_claim(rt, &lease_id);
                }
                return None;
            }
        }

        // 2b. Atomic daily image generation quota gate (Codex only, outside `NodeMutable` lock!)
        let mut reserved_daily_image_account: Option<CompactString> = None;
        if daily_image_limit > 0 && req.requested_image_count > 0 {
            let tz = snap
                .raw
                .anthropic_quota
                .as_ref()
                .map(|p| p.quota.daily_session_gate.reset_timezone.as_str())
                .unwrap_or("UTC");
            let acc_key = DailyImageLedger::account_key(node);
            let exempt = is_admin_pin || req.is_admin_diagnostic;
            let ok = if dry_run {
                self.daily_image_ledger.is_available(
                    &acc_key,
                    daily_image_limit,
                    req.requested_image_count,
                    exempt,
                    tz,
                    now,
                )
            } else {
                let res = self.daily_image_ledger.try_reserve(
                    &acc_key,
                    daily_image_limit,
                    &lease_id,
                    req.requested_image_count,
                    exempt,
                    tz,
                    now,
                );
                if res && !exempt {
                    reserved_daily_image_account = Some(acc_key);
                }
                res
            };
            if !ok {
                if !dry_run {
                    if let Some(daily_acc) = reserved_daily_account.as_deref() {
                        self.daily_ledger.rollback(daily_acc, &lease_id);
                    }
                    self.rollback_node_slot_raw(
                        rt,
                        &lease_id,
                        session_key,
                        parent_key.as_ref(),
                        req.is_ephemeral_probe,
                        is_probe_one,
                        reserved_account_key.as_ref(),
                    );
                    Self::undo_ban_probe_claim(rt, &lease_id);
                }
                return None;
            }
        }

        if let Some(mut claim) = pool_probe_claim.take() {
            claim.disarm();
        }

        Some(ReservedSlot {
            publication: Default::default(),
            lease_id,
            node_key: node.node_key.clone(),
            node_type: node.node_type,
            node_id: node.node_id.clone(),
            provider: node.provider,
            effective_weight_tier,
            sub_weight,
            member_role: member.member_role,
            is_ephemeral_probe: req.is_ephemeral_probe,
            is_probe_one,
            stood_in,
            preserve_machine_home,
            session_key: session_key.clone(),
            parent_session_key: parent_key,
            ancestors,
            daily_account_key: reserved_daily_account,
            daily_image_account_key: reserved_daily_image_account,
            account_key: reserved_account_key,
            reserved_at_ms: now,
        })
    }

    /// Releases the node slot of `lease_id`. `account_key` is the shared upstream account whose
    /// `AccountConcurrency` slot was reserved with it; it is released here, and only here,
    /// under the same `live_leases.remove` idempotency guard as the node counters, so no
    /// release path can double-decrement or miss it. The account counter is touched only after
    /// `NodeMutable` is dropped (lock order: account shard locks are never held under it).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn rollback_node_slot_raw(
        &self,
        rt: &NodeRuntimeState,
        lease_id: &LeaseId,
        session_key: &ScopedSessionKey,
        parent_session_key: Option<&ScopedSessionKey>,
        is_ephemeral_probe: bool,
        is_probe_one: bool,
        account_key: Option<&CompactString>,
    ) {
        let mut st = rt.inner.lock();
        if !st.live_leases.remove(lease_id) {
            return;
        }
        st.in_flight = st.in_flight.saturating_sub(1);
        if st.kernel_ready_slots == Some(0) {
            st.kernel_ready_slots = None;
        }
        rt.fast.dec_inflight();
        st.committed_leases.remove(lease_id);
        if is_probe_one {
            st.probe_in_flight = false;
        }
        if !is_ephemeral_probe {
            if let Some(cnt) = st.active_sessions.get_mut(session_key) {
                if *cnt <= 1 {
                    st.active_sessions.remove(session_key);
                    st.active_session_machines.remove(session_key);
                    if let Some(pk) = st.active_session_parents.remove(session_key) {
                        if st.can_be_idle(session_key) {
                            st.set_idle(session_key, true);
                        }
                        if let Some(count) = st.active_subagents.get_mut(&pk) {
                            *count -= 1;
                            if *count == 0 {
                                st.active_subagents.remove(&pk);
                            }
                        }
                    }
                } else {
                    *cnt -= 1;
                }
            }
            if parent_session_key.is_none()
                && let Some(cnt) = st.active_primary_sessions.get_mut(session_key)
            {
                if *cnt <= 1 {
                    st.active_primary_sessions.remove(session_key);
                } else {
                    *cnt -= 1;
                }
            }
            st.end_root_turn(parent_session_key.unwrap_or(session_key));
        }
        st.sync_fast(&rt.fast);
        drop(st);
        if let Some(key) = account_key {
            self.account_caps.release(key);
        }
    }

    /// A reservation that never became a dispatched lease must not consume the half-open probe
    /// turn (it would otherwise throttle the next probe by `BAN_PROBE_MIN_INTERVAL_MS`).
    pub(super) fn undo_ban_probe_claim(rt: &NodeRuntimeState, lease_id: &LeaseId) {
        let mut st = rt.inner.lock();
        if st.ban_probe_lease.as_ref() == Some(lease_id) {
            st.ban_probe_lease = None;
            st.ban_last_probe_at_ms = 0;
        }
    }

    pub(super) fn rollback_reserved_slot(&self, slot: &ReservedSlot) {
        if let Some(acc_key) = slot.daily_account_key.as_deref() {
            self.daily_ledger.rollback(acc_key, &slot.lease_id);
        }
        if let Some(acc_key) = slot.daily_image_account_key.as_deref() {
            self.daily_image_ledger.rollback(acc_key, &slot.lease_id);
        }
        if let Some(rt) = self.nodes.get(&slot.node_key) {
            self.rollback_node_slot_raw(
                &rt,
                &slot.lease_id,
                &slot.session_key,
                slot.parent_session_key.as_ref(),
                slot.is_ephemeral_probe,
                slot.is_probe_one,
                slot.account_key.as_ref(),
            );
            Self::undo_ban_probe_claim(&rt, &slot.lease_id);
        } else if let Some(key) = slot.account_key.as_ref() {
            // Defensive: the node slot could not be rolled back without its runtime state, but
            // the account reservation is engine-global and must never be left behind.
            self.account_caps.release(key);
        }
        if let Some((_, permit)) = self.execution_permits.remove(&slot.lease_id) {
            permit.release();
        }
        self.try_handoff_for_node(&slot.node_key);
    }
}

struct PoolProbeClaimGuard {
    slot: Option<Arc<AtomicU64>>,
    prev: u64,
    claimed: u64,
    armed: bool,
}

impl PoolProbeClaimGuard {
    fn noop() -> Self {
        Self {
            slot: None,
            prev: 0,
            claimed: 0,
            armed: false,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PoolProbeClaimGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Some(slot) = &self.slot {
                let _ = slot.compare_exchange(
                    self.claimed,
                    self.prev,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
        }
    }
}
