use super::{SchedulerEngine, WaitablePoolPlan, remaining_deadline_ms};
use crate::admission::{self, AdmittedCandidate};
use crate::daily_gate::DailySessionLedger;
use crate::idle_first::Occupancy;
use crate::node_state::NodeRuntimeState;
use crate::pool_queue::{
    AdmissionTicket, AdmissionTicketGuard, DepthCounter, ReservedSlot, TicketPriority,
};
use crate::snapshot::IndexedSnapshot;
use crate::tier_rank;
use scheduler_proto::{
    AcquireRequest, DecisionExplain, IntraTierStrategy, ModelFamily, NodeKey, NodeType,
    PoolAvailabilityState, PoolConfig, PoolId, PoolMemberConfig, QueueKind, ScheduleError,
    ScopedSessionKey,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;

impl SchedulerEngine {
    /// Per-pool atomic wait for a single pinned node (`WaitThenSpill` / `Strict`).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn wait_single_node_queue(
        &self,
        pool: &PoolConfig,
        node_key: &NodeKey,
        req: &AcquireRequest,
        session_key: &ScopedSessionKey,
        continuing_node: Option<NodeKey>,
        own_continuing_node: Option<NodeKey>,
        own_stick_stood_in: bool,
        preserve_machine_home: bool,
        wait_ms: u64,
        req_deadline: Option<tokio::time::Instant>,
    ) -> Option<ReservedSlot> {
        let bounded_wait_ms = match remaining_deadline_ms(req_deadline) {
            Some(0) => return None,
            Some(rem) => wait_ms.min(rem),
            None => wait_ms,
        };
        let queue = self.pool_queues.get_or_create(&pool.id);
        let ticket_id = self.pool_queues.alloc_ticket_id();
        let (tx, rx) = oneshot::channel();
        queue.waiters_count.fetch_add(1, Ordering::AcqRel);
        let now_enq = self.now_ms();
        let queued_root = self.verified_parent(req, pool, now_enq);
        {
            let mut inner = queue.inner.lock();
            inner.push_back(AdmissionTicket {
                ticket_id,
                priority: TicketPriority::Continuing,
                enqueued_at_ms: now_enq,
                claimed: None,
                req: Arc::new(req.clone()),
                queued_root,
                session_key: session_key.clone(),
                continuing_node,
                own_continuing_node,
                own_stick_stood_in,
                only_node: Some(node_key.clone()),
                machine_home_key: None,
                preserve_machine_home,
                tx,
            });
        }
        let mut guard =
            AdmissionTicketGuard::new(queue, ticket_id, DepthCounter::None, rx, |slot| {
                self.rollback_reserved_slot(&slot);
            });

        // Close enqueue race: try handoff right after publishing ticket.
        self.try_handoff_for_node(node_key);

        match tokio::time::timeout(Duration::from_millis(bounded_wait_ms), &mut guard.rx).await {
            Ok(Ok(slot)) => {
                guard.mark_completed();
                Some(slot)
            }
            Ok(Err(_)) | Err(_) => None,
        }
    }

    /// Joint dual-mode (`SeatWaitable` + `RecoveryWaitable`) queue wait across all waitable pools
    /// in the fallback chain, with:
    /// - Automatic clearing of `transient_tried_nodes` (preserving hard `exclude_nodes`).
    /// - Shared `AtomicBool` claim guard so at most ONE pool can claim the request.
    /// - `<10ms` event-driven `CooldownWakeupHeap` wakeup when any node's 429/529/quota cooldown expires.
    ///
    /// Slot-switch tickets (R5) first take the pool's switch lane (capped by `sticky_max_waiting`);
    /// when that lane is full they fall back to the regular `queue_max` lane, so a switch is never
    /// rejected earlier than before. Either way a switch ticket waits the regular `plan.wait_ms`:
    /// it is looking for any servable node, not waiting for its old one, so the sticky wait
    /// (`session_busy_wait_ms`) does not apply and it never hangs longer than a regular queue
    /// ticket would (decision 4).
    pub(super) async fn wait_joint_pool_queues(
        &self,
        plans: &[WaitablePoolPlan],
        req: &AcquireRequest,
        explain: &DecisionExplain,
        is_slot_switch: bool,
        req_deadline: Option<tokio::time::Instant>,
    ) -> Result<(QueueKind, Option<(usize, ReservedSlot)>), ScheduleError> {
        if remaining_deadline_ms(req_deadline) == Some(0) {
            return Ok((plans[0].queue_kind, None));
        }
        let mut queued_req = req.clone();
        queued_req.transient_tried_nodes.clear();
        let queued_req = Arc::new(queued_req);
        let claimed = Arc::new(AtomicBool::new(false));
        // Cancellation is local to each queue. Live attribution follows the joint claim.
        let ticket_id = self.pool_queues.alloc_ticket_id();
        let now_enq = self.now_ms();

        let mut guards = Vec::with_capacity(plans.len());
        let mut max_wait_ms = 0u64;

        for (plan_idx, plan) in plans.iter().enumerate() {
            let queue = self.pool_queues.get_or_create(&plan.pool.id);
            let counted_in = if is_slot_switch
                && queue.try_acquire_switch_depth_slot(plan.pool.sticky_max_waiting)
            {
                DepthCounter::SwitchLane
            } else if queue.try_acquire_depth_slot(plan.pool.queue_max) {
                DepthCounter::Queue
            } else {
                continue;
            };
            max_wait_ms = max_wait_ms.max(plan.wait_ms);
            let priority =
                if plan.continuing_node.is_some() || !queued_req.continuing_node_keys.is_empty() {
                    TicketPriority::Continuing
                } else {
                    TicketPriority::Normal
                };
            let (tx, rx) = oneshot::channel();
            let queued_root = self.verified_parent(req, &plan.pool, now_enq);
            queue.waiters_count.fetch_add(1, Ordering::AcqRel);
            {
                let mut inner = queue.inner.lock();
                inner.push_back(AdmissionTicket {
                    ticket_id,
                    priority,
                    enqueued_at_ms: now_enq,
                    claimed: Some(Arc::clone(&claimed)),
                    req: Arc::clone(&queued_req),
                    queued_root,
                    session_key: plan.s_key.clone(),
                    continuing_node: plan.continuing_node.clone(),
                    own_continuing_node: plan.own_continuing_node.clone(),
                    own_stick_stood_in: plan.own_stick_stood_in,
                    only_node: admission::bound_continuation_home(
                        req,
                        plan.continuing_node.as_ref(),
                    )
                    .cloned(),
                    machine_home_key: plan.machine_home_key.clone(),
                    preserve_machine_home: plan.preserve_machine_home,
                    tx,
                });
            }
            let guard = AdmissionTicketGuard::new(queue, ticket_id, counted_in, rx, |slot| {
                self.rollback_reserved_slot(&slot);
            });
            let kind = if counted_in == DepthCounter::SwitchLane {
                QueueKind::Switch
            } else {
                plan.queue_kind
            };
            guards.push((plan_idx, kind, guard));
        }

        if guards.is_empty() {
            return Err(ScheduleError::PoolQueueFull {
                explain: Box::new(explain.clone()),
            });
        }
        // Reported on timeout: the first (origin-most) queue entered.
        let first_kind = guards[0].1;

        // Close enqueue race & process any already-due cooldowns immediately!
        self.process_due_cooldown_wakeups();
        for (plan_idx, _, _) in &guards {
            self.try_handoff_pool(&plans[*plan_idx].pool.id);
        }

        let started = tokio::time::Instant::now();
        let pool_deadline = started + Duration::from_millis(max_wait_ms);
        let overall_deadline = req_deadline.map_or(pool_deadline, |d| pool_deadline.min(d));
        let mut closed = vec![false; guards.len()];

        loop {
            if req_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                return Ok((first_kind, None));
            }
            for (i, (_, _, g)) in guards.iter_mut().enumerate() {
                if closed[i] {
                    continue;
                }
                match g.rx.try_recv() {
                    Ok(slot) => {
                        if req_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                            self.rollback_reserved_slot(&slot);
                            guards[i].2.mark_completed();
                            return Ok((first_kind, None));
                        }
                        let (plan_idx, kind) = (guards[i].0, guards[i].1);
                        guards[i].2.mark_completed();
                        return Ok((kind, Some((plan_idx, slot))));
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        closed[i] = true;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                }
            }
            if closed.iter().all(|&c| c) {
                return Ok((first_kind, None));
            }

            let now_tokio = tokio::time::Instant::now();
            if req_deadline.is_some_and(|d| now_tokio >= d) {
                return Ok((first_kind, None));
            }
            if now_tokio >= pool_deadline && now_tokio >= overall_deadline {
                self.process_due_cooldown_wakeups();
                if req_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                    return Ok((first_kind, None));
                }
                for (i, (_, _, g)) in guards.iter_mut().enumerate() {
                    if closed[i] {
                        continue;
                    }
                    if let Ok(slot) = g.rx.try_recv() {
                        if req_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                            self.rollback_reserved_slot(&slot);
                            guards[i].2.mark_completed();
                            return Ok((first_kind, None));
                        }
                        let (plan_idx, kind) = (guards[i].0, guards[i].1);
                        guards[i].2.mark_completed();
                        return Ok((kind, Some((plan_idx, slot))));
                    }
                }
                return Ok((first_kind, None));
            }

            let now_wall = self.now_ms();
            let wakeup_sleep_dur = match self.cooldown_wakeups.next_due_ms() {
                Some(due_ms) if due_ms <= now_wall => {
                    self.process_due_cooldown_wakeups();
                    Duration::from_millis(5)
                }
                Some(due_ms) => Duration::from_millis(
                    due_ms.saturating_sub(now_wall).saturating_add(5).min(5_000),
                ),
                None => Duration::from_millis(250),
            };
            let next_tick = (now_tokio + wakeup_sleep_dur).min(overall_deadline);

            let recv_fut = std::future::poll_fn(|cx| {
                for (i, (_, _, g)) in guards.iter_mut().enumerate() {
                    if closed[i] {
                        continue;
                    }
                    if let std::task::Poll::Ready(res) = std::pin::Pin::new(&mut g.rx).poll(cx) {
                        return std::task::Poll::Ready((i, res));
                    }
                }
                std::task::Poll::Pending
            });

            tokio::select! {
                biased;
                (won_i, res) = recv_fut => {
                    match res {
                        Ok(slot) => {
                            if req_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                                self.rollback_reserved_slot(&slot);
                                guards[won_i].2.mark_completed();
                                return Ok((first_kind, None));
                            }
                            let (plan_idx, kind) = (guards[won_i].0, guards[won_i].1);
                            guards[won_i].2.mark_completed();
                            return Ok((kind, Some((plan_idx, slot))));
                        }
                        Err(_) => {
                            closed[won_i] = true;
                        }
                    }
                }
                _ = self.cooldown_wakeups.notify.notified() => {
                    self.process_due_cooldown_wakeups();
                }
                _ = tokio::time::sleep_until(next_tick) => {
                    self.process_due_cooldown_wakeups();
                }
            }
        }
    }

    /// Wake compatible waiters when a node becomes freer.
    /// Checks `has_waiters()` (~1ns) and touches ONLY pools containing `node_key` via reverse `node_pools`.
    pub(super) fn try_handoff_for_node(&self, node_key: &NodeKey) {
        let snap = self.config.load();
        let pool_ids = snap.pools_for_node(node_key);
        if pool_ids.is_empty() {
            return;
        }
        let Some(node) = snap.get_node(node_key) else {
            return;
        };
        let Some(rt) = snap
            .get_node_rt(node_key)
            .cloned()
            .or_else(|| self.nodes.get(node_key).map(|r| Arc::clone(&r)))
        else {
            return;
        };

        // ~1ns fast exit when node has no free concurrency right now
        let overflow = node.capacity.sticky_overflow;
        if !rt.fast.has_room_fast(overflow) {
            return;
        }
        for pool_id in pool_ids {
            let Some(queue) = self.pool_queues.get(pool_id) else {
                continue;
            };
            if !queue.has_waiters() {
                continue;
            }
            let Some(pool) = snap.get_pool(pool_id) else {
                continue;
            };
            let Some(member) = pool.members.iter().find(|m| m.node_key == *node_key) else {
                continue;
            };
            if !member.enabled {
                continue;
            }
            // One telemetry batch can reopen several accounts before its first wake.
            // A targeted drain would spend all of those tickets on the first account.
            let family = match node.node_type {
                NodeType::CodexVm => Some(ModelFamily::Openai),
                NodeType::GeminiEnv => Some(ModelFamily::Gemini),
                _ => None,
            };
            if family
                .and_then(|f| snap.get_vendor_pool(pool_id, f))
                .is_some_and(|p| balanced_account(p, member))
                && pool.members.iter().any(|other| {
                    other.enabled
                        && other.node_type == member.node_type
                        && other.node_key != *node_key
                        && snap
                            .get_node_rt(&other.node_key)
                            .is_some_and(|peer| peer.fast.has_free_concurrency_fast())
                })
            {
                self.try_handoff_pool(pool_id);
            } else {
                self.handoff_node_to_pool_queue(&snap, pool, member, &rt, &queue, false);
            }
            if !rt.fast.has_room_fast(overflow) {
                break;
            }
        }
    }

    /// Scan all dispatchable nodes in `pool_id` ranked strictly by Tier 10->1 + SWRR
    /// for immediate handoff to its `PoolAdmissionQueue`.
    pub(super) fn try_handoff_pool(&self, pool_id: &PoolId) {
        let Some(queue) = self.pool_queues.get(pool_id) else {
            return;
        };
        if !queue.has_waiters() {
            return;
        }
        let snap = self.config.load();
        let Some(pool) = snap.get_pool(pool_id) else {
            return;
        };
        // Bound the work to the tickets present at this wake. A successful balanced
        // grant changes the least-loaded peer, so rank again before the next grant.
        let mut policies = smallvec::SmallVec::<[(&PoolConfig, usize); 3]>::new();
        {
            let inner = queue.inner.lock();
            if !matches!(pool.id.as_str(), "__virtual_all__" | "__virtual_api__") {
                policies.push((pool, inner.total_len()));
            } else {
                for ticket in inner.continuing.iter().chain(&inner.normal) {
                    let policy = queue_policy(&snap, pool, &ticket.req);
                    if let Some((_, depth)) = policies
                        .iter_mut()
                        .find(|(p, _)| p.intra_tier_strategy == policy.intra_tier_strategy)
                    {
                        *depth += 1;
                    } else {
                        policies.push((policy, 1));
                    }
                }
            }
        }
        for (policy, depth) in policies {
            for _ in 0..depth {
                if !self.handoff_pool_round(&snap, policy, &queue) {
                    break;
                }
            }
        }
    }

    fn handoff_pool_round(
        &self,
        snap: &IndexedSnapshot,
        pool: &PoolConfig,
        queue: &crate::pool_queue::PoolAdmissionQueue,
    ) -> bool {
        let now = self.now_ms();
        let mut candidates: Vec<(usize, AdmittedCandidate<'_>, Arc<NodeRuntimeState>)> =
            Vec::with_capacity(pool.members.len());
        for (member_idx, member) in pool.members.iter().enumerate() {
            if !member.enabled {
                continue;
            }
            let Some(node) = snap.get_node(&member.node_key) else {
                continue;
            };
            if !node.enabled {
                continue;
            }
            let Some(rt) = snap
                .get_node_rt(&member.node_key)
                .cloned()
                .or_else(|| self.nodes.get(&member.node_key).map(|r| Arc::clone(&r)))
            else {
                continue;
            };
            if !rt.fast.has_room_fast(node.capacity.sticky_overflow)
                || rt.fast.is_fast_blocked_at(now)
            {
                continue;
            }
            let (cls, metrics) = admission::classify_node(
                snap,
                pool,
                member,
                node,
                Some(&rt),
                None,
                false,
                false,
                false,
                Some(&self.daily_ledger),
                Some(&self.daily_image_ledger),
                Some(&self.account_caps),
                now,
            );
            if cls.availability_state == PoolAvailabilityState::Unavailable {
                continue;
            }
            let eff_tier =
                admission::resolve_live_effective_weight_tier(member, node, Some(&rt), now);
            let sub_weight = member
                .sub_weight_override
                .unwrap_or(node.sub_weight)
                .clamp(1, 1000);
            candidates.push((
                member_idx,
                AdmittedCandidate {
                    node_key: node.node_key.clone(),
                    node_type: node.node_type,
                    node_id: node.node_id.clone(),
                    provider: node.provider,
                    effective_weight_tier: eff_tier,
                    sub_weight,
                    member_role: member.member_role,
                    member_order: member.member_order,
                    is_probe_one: false,
                    is_ban_probe: cls.ban_probe,
                    node_cfg: node,
                    node_rt: Some(Arc::clone(&rt)),
                    metrics,
                    restricted_band: cls.restricted_band,
                    restricted: cls.restricted,
                    restrict_reasons: cls.restrict_reasons,
                    restriction_until_ms: cls.restriction_until_ms,
                    waitable_seats: cls.waitable_seats,
                    continuing: false,
                    continuing_known_session: false,
                    continuing_own_session: false,
                },
                rt,
            ));
        }

        if candidates.is_empty() {
            return false;
        }
        let admitted_only: Vec<AdmittedCandidate<'_>> =
            candidates.iter().map(|(_, c, _)| c.clone()).collect();
        let cand_refs: Vec<&AdmittedCandidate<'_>> = admitted_only.iter().collect();
        let empty_occ = Occupancy::none();
        let ranked = tier_rank::rank_candidates_with_context(
            pool,
            &cand_refs,
            &self.swrr_states,
            None,
            &empty_occ,
            None,
        );

        for ranked_cand in ranked {
            if !queue.has_waiters() {
                break;
            }
            if let Some((member_idx, _, rt)) = candidates
                .iter()
                .find(|(_, c, _)| c.node_key == ranked_cand.node_key)
            {
                let member = &pool.members[*member_idx];
                let handed = self.handoff_node_to_pool_queue(snap, pool, member, rt, queue, true);
                for _ in 0..handed {
                    tier_rank::commit_swrr_pick(
                        pool,
                        ranked_cand,
                        &admitted_only,
                        &self.swrr_states,
                    );
                }
                if handed > 0 && balanced_account(pool, member) {
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn try_handoff_all_waiting_pools(&self) {
        let waiting = self.pool_queues.waiting_pool_ids();
        for pid in waiting {
            self.try_handoff_pool(&pid);
        }
    }

    /// Pop compatible FIFO tickets (`Continuing > Normal`), atomically reserve a slot on `node`
    /// with FULL live gate re-check, and deliver via `oneshot::Sender<ReservedSlot>`.
    /// Never nests `queue.inner` lock and `NodeMutable` lock!
    fn handoff_node_to_pool_queue(
        &self,
        snap: &IndexedSnapshot,
        pool: &PoolConfig,
        member: &PoolMemberConfig,
        rt: &NodeRuntimeState,
        queue: &crate::pool_queue::PoolAdmissionQueue,
        ranked: bool,
    ) -> usize {
        let Some(node) = snap.get_node(&member.node_key) else {
            return 0;
        };
        let Some(base) = snap.get_pool(&pool.id) else {
            return 0;
        };
        let now = self.now_ms();
        if rt.fast.is_fast_blocked_at(now) {
            return 0;
        }
        let mut skipped: Vec<AdmissionTicket> = Vec::new();
        let mut handed_off = 0usize;

        let overflow = node.capacity.sticky_overflow;
        while rt.fast.has_room_fast(overflow) {
            // Above the limit, only sessions returning to this node may leave the queue.
            let free = rt.fast.has_free_concurrency_fast();
            let ticket_opt = {
                let mut inner = queue.inner.lock();
                inner.pop_next_matching(now, |t| {
                    (free || t.own_continuing_node.as_ref() == Some(&node.node_key))
                        && (!ranked
                            || pool.intra_tier_strategy
                                == queue_policy(snap, base, &t.req).intra_tier_strategy)
                        && t.accepts(snap, pool, member, node)
                })
            };

            let Some(ticket) = ticket_opt else {
                break;
            };

            let continuing = ticket.continuing_node.as_ref() == Some(&node.node_key);
            // Queued tickets can outlive their sticky binding. A cross-day
            // continuation must not spend a second daily seat on handoff.
            let scoped_daily =
                node.node_type == NodeType::CodexVm && snap.raw.codex_quota.daily_session_limit > 0;
            let acc_key = DailySessionLedger::account_key(node);
            let known = |k: &str| {
                self.daily_ledger
                    .is_session_continuing_for_account(&acc_key, k, now)
            };
            let ledger_continuing = scoped_daily
                && known(&DailySessionLedger::request_session_key(
                    node.node_type,
                    &ticket.req,
                    known,
                ));
            let continuing_known_session = continuing
                || ledger_continuing
                || ticket.req.continuing_node_keys.contains(&node.node_key);
            let continuing_own_session = ledger_continuing
                || ticket.own_continuing_node.as_ref() == Some(&node.node_key)
                || ticket.req.continuing_node_keys.contains(&node.node_key);
            let is_own_home = ticket
                .own_continuing_node
                .as_ref()
                .is_some_and(|hk| *hk == node.node_key);
            let is_machine_home = ticket
                .machine_home_key
                .as_ref()
                .is_some_and(|hk| *hk == node.node_key);
            let stood_in = if is_own_home {
                ticket.own_stick_stood_in
            } else if is_machine_home {
                false
            } else {
                ticket.preserve_machine_home
            };
            let preserve = if is_machine_home {
                false
            } else {
                ticket.preserve_machine_home
            };

            if let Some(slot) = self.try_reserve_slot(
                snap,
                snap.request_pool(base, &ticket.req),
                member,
                node,
                rt,
                &ticket.req,
                &ticket.session_key,
                stood_in,
                preserve,
                continuing,
                continuing_known_session,
                continuing_own_session,
                false,
                true,
                &mut false,
                false,
                None,
                now,
            ) {
                if !ticket.try_claim() {
                    // Sibling pool in joint multi-pool wait already won this ticket!
                    if let Some(acc_key) = slot.daily_account_key.as_deref() {
                        self.daily_ledger.rollback(acc_key, &slot.lease_id);
                    }
                    if let Some(acc_key) = slot.daily_image_account_key.as_deref() {
                        self.daily_image_ledger.rollback(acc_key, &slot.lease_id);
                    }
                    self.rollback_node_slot_raw(
                        rt,
                        &slot.lease_id,
                        &slot.session_key,
                        slot.parent_session_key.as_ref(),
                        slot.is_ephemeral_probe,
                        slot.is_probe_one,
                        slot.account_key.as_ref(),
                    );
                    Self::undo_ban_probe_claim(rt, &slot.lease_id);
                    continue;
                }
                match ticket.tx.send(slot) {
                    Ok(()) => {
                        handed_off += 1;
                        if ranked && balanced_account(pool, member) {
                            break;
                        }
                    }
                    Err(unclaimed_slot) => {
                        // Waiter closed/timed out in the race window -> roll back and continue!
                        if let Some(acc_key) = unclaimed_slot.daily_account_key.as_deref() {
                            self.daily_ledger
                                .rollback(acc_key, &unclaimed_slot.lease_id);
                        }
                        if let Some(acc_key) = unclaimed_slot.daily_image_account_key.as_deref() {
                            self.daily_image_ledger
                                .rollback(acc_key, &unclaimed_slot.lease_id);
                        }
                        self.rollback_node_slot_raw(
                            rt,
                            &unclaimed_slot.lease_id,
                            &unclaimed_slot.session_key,
                            unclaimed_slot.parent_session_key.as_ref(),
                            unclaimed_slot.is_ephemeral_probe,
                            unclaimed_slot.is_probe_one,
                            unclaimed_slot.account_key.as_ref(),
                        );
                        Self::undo_ban_probe_claim(rt, &unclaimed_slot.lease_id);
                    }
                }
            } else {
                // Reservation failed for this ticket (either live gate like `new_sessions_blocked`
                // rejected this ticket, OR the node raced full). Preserve FIFO order!
                skipped.push(ticket);
                if !rt.fast.has_room_fast(overflow) {
                    break;
                }
            }
        }

        // Restore any skipped tickets at the FRONT of their priority deques in exact original FIFO order.
        if !skipped.is_empty() {
            let mut inner = queue.inner.lock();
            for ticket in skipped.into_iter().rev() {
                if !ticket.tx.is_closed() && !ticket.is_claimed() {
                    inner.push_front(ticket);
                }
            }
        }
        handed_off
    }
}

fn balanced_account(pool: &PoolConfig, member: &PoolMemberConfig) -> bool {
    pool.members.len() > 1
        && matches!(member.node_type, NodeType::CodexVm | NodeType::GeminiEnv)
        && pool.intra_tier_strategy.canonical() == IntraTierStrategy::Balanced
}

// Mixed virtual pools can have a different default strategy than the native
// account pool. Keep other vendors on their existing queue ordering.
fn queue_policy<'a>(
    snap: &'a IndexedSnapshot,
    pool: &'a PoolConfig,
    req: &AcquireRequest,
) -> &'a PoolConfig {
    match req.model_family {
        ModelFamily::Openai | ModelFamily::Gemini => snap.request_pool(pool, req),
        _ => pool,
    }
}
