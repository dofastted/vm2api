use super::{SchedulerEngine, platform_for_node_type};
use crate::affinity::{MachineStick, SessionStick};
use crate::daily_gate::DailySessionLedger;
use crate::health::{self, FailureVerdict};
use crate::lease::{ActiveLease, CachedLeaseReply, IDEMPOTENCY_TTL_MS};
use crate::pool_queue::ReservedSlot;
use crate::session_gate::GateHoldGuard;
use crate::snapshot::IndexedSnapshot;
use compact_str::CompactString;
use scheduler_proto::{
    AcquireRequest, AcquireResponse, BackendNodeConfig, CommitRequest, CommitResponse,
    CredentialHealthMode, DecisionExplain, FailureReport, HeartbeatRequest, HeartbeatResponse,
    NodeKey, NodeType, PoolConfig, ReleaseOutcome, ReleaseRequest, ReleaseResponse, ScheduleError,
    SchedulerEventKind, ScopedMachineKey, ScopedSessionKey, SelectedNodeInfo,
    SessionOverflowPolicy,
};
use std::time::Instant;

/// Whether an OpenAI (`codex_vm`) lease's `session_id_source` represents a real/sticky session
/// that should remain visible in `codex_recent_sessions` for 5 minutes after completion, rather
/// than a synthetic one-shot request UUID (`generated_random`, `derived_ephemeral`, etc.).
fn is_codex_recent_session_trackable(source: Option<&str>) -> bool {
    let Some(src) = source else {
        return true;
    };
    !matches!(
        src,
        "generated_random" | "generated_uuidv4" | "derived_ephemeral" | "summary_fork"
    ) && !src.starts_with("generated_")
}

impl SchedulerEngine {
    /// Compute sticky generations upfront and insert `ActiveLease` into `self.leases` in a SINGLE write.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn finalize_reserved_slot(
        &self,
        slot: ReservedSlot,
        node_cfg: &BackendNodeConfig,
        snap: &IndexedSnapshot,
        pool: &PoolConfig,
        req: &AcquireRequest,
        keep_session_pin: bool,
        gate_guard: &mut Option<GateHoldGuard>,
        gate_wait_ms: u64,
        mut explain: DecisionExplain,
        dry_run: bool,
        t_total: Instant,
        event_kind: SchedulerEventKind,
    ) -> AcquireResponse {
        let now = self.now_ms();
        let prior_info = self
            .resolve_prior_session_stick(&slot.session_key, &req.origin_pool_id, now)
            .or_else(|| {
                let lid = req
                    .legacy_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != req.session_id.as_str())?;
                let legacy_key = ScopedSessionKey::for_api_key(
                    &slot.session_key.pool_id,
                    slot.session_key.model_family,
                    &req.api_key_scope.api_key_id,
                    lid,
                );
                if legacy_key == slot.session_key {
                    return None;
                }
                self.resolve_prior_session_stick(&legacy_key, &req.origin_pool_id, now)
            });
        let prior_node_key = prior_info.as_ref().map(|(nk, _)| nk.clone());
        let prior_generation = prior_info.as_ref().map(|(_, g)| *g).unwrap_or(0);
        let parent_node_key = self.resolve_parent_node_key(
            slot.parent_session_key.as_ref(),
            &req.origin_pool_id,
            now,
        );
        let wm_max = self.max_reset_watermark(
            &slot.session_key,
            &pool.id,
            &slot.node_key,
            req.machine_id.as_deref(),
            now,
        );
        let reset_generation = if prior_info.as_ref().is_some_and(|(_, pg)| *pg > wm_max) {
            0
        } else {
            wm_max
        };
        let sticky_generation =
            if prior_node_key.as_ref() == Some(&slot.node_key) && reset_generation == 0 {
                prior_generation.max(1)
            } else if prior_node_key.is_none() && reset_generation == 0 {
                1
            } else {
                prior_generation.max(reset_generation).saturating_add(1)
            };

        let gate_hold = if dry_run {
            None
        } else {
            gate_guard.take().map(GateHoldGuard::disarm_into_parts)
        };

        // Continuing a response on its issuing slot must not move the text pin,
        // including when the remembered stand-in wins a queued reservation.
        let keep_session_pin = keep_session_pin
            || (slot.node_type == NodeType::CodexVm
                && req.is_tool_continuation
                && prior_node_key
                    .as_ref()
                    .is_some_and(|prior| prior != slot.node_key));
        let lease = ActiveLease {
            codex_grant: snap.codex_grant(&slot.node_key).unwrap_or_default(),
            image_scope: req
                .api_key_scope
                .image_model_ids
                .as_ref()
                .map(|_| Box::new(req.api_key_scope.clone())),
            lease_id: slot.lease_id.clone(),
            request_id: req.request_id.clone(),
            attempt_no: req.attempt_no,
            controller_epoch: if req.controller_epoch.is_empty() {
                self.events.current_epoch()
            } else {
                req.controller_epoch.clone()
            },
            origin_pool_id: req.origin_pool_id.clone(),
            resolved_pool_id: pool.id.clone(),
            model: req.model.clone(),
            input_audio: req.input_audio,
            model_group: req
                .model_group
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(CompactString::from),
            quota_group: req.quota_group.clone(),
            model_family: req.model_family,
            provider: slot.provider,
            node_key: slot.node_key.clone(),
            node_type: slot.node_type,
            node_id: slot.node_id.clone(),
            session_key: slot.session_key,
            session_id_source: req.session_id_source.clone(),
            parent_session_key: slot.parent_session_key,
            machine_id: req.machine_id.clone(),
            daily_account_key: slot.daily_account_key,
            account_key: slot.account_key,
            is_ephemeral_probe: req.is_ephemeral_probe,
            is_probe_one: slot.is_probe_one,
            stood_in: slot.stood_in,
            preserve_machine_home: slot.preserve_machine_home,
            keep_session_pin,
            prior_node_key: prior_node_key.clone(),
            prior_generation,
            parent_node_key: parent_node_key.clone(),
            reset_generation,
            target_generation: sticky_generation,
            committed: false,
            strict_session_overflow: pool.session_overflow_policy == SessionOverflowPolicy::Strict,
            gate_hold,
            created_at_ms: slot.reserved_at_ms,
            expires_at_ms: now.saturating_add(self.opts.lease_ttl_ms),
        };

        let lease_id = lease.lease_id.clone();
        let stood_in = lease.stood_in;
        let preserve_machine_home = lease.preserve_machine_home;
        let attempt_no = lease.attempt_no;
        let request_id = lease.request_id.clone();

        if !dry_run {
            self.leases.insert(lease_id.clone(), lease);
        }

        let prompt_policy = snap.resolve_prompt_policy(pool, node_cfg);
        explain.resolved_pool_id = pool.id.clone();
        explain.prompt_policy = prompt_policy.clone();
        explain.affinity.selected_node = Some(slot.node_key.clone());
        explain.affinity.stood_in = stood_in;
        explain.affinity.preserve_machine_home = preserve_machine_home;
        explain.quality = self.quality.snapshot(&slot.node_key).map(|q| q.explain());
        explain.decide_us = t_total.elapsed().as_micros() as u64;

        let resp = AcquireResponse {
            lease_id: lease_id.clone(),
            lease_ttl_ms: self.opts.lease_ttl_ms,
            selected_node: SelectedNodeInfo {
                codex_grant: snap.codex_grant(&slot.node_key).unwrap_or_default(),
                node_key: slot.node_key.clone(),
                node_type: slot.node_type,
                node_id: slot.node_id,
                provider: slot.provider,
                effective_weight_tier: slot.effective_weight_tier,
                sub_weight: slot.sub_weight,
            },
            resolved_pool_id: pool.id.clone(),
            prompt_policy,
            stood_in,
            preserve_machine_home,
            session_gate_wait_ms: gate_wait_ms,
            prior_node_key,
            prior_generation,
            keep_session_pin,
            parent_node_key,
            reset_generation,
            sticky_generation,
            explain,
        };

        if !dry_run {
            self.idempotency.insert(
                (request_id.clone(), attempt_no),
                CachedLeaseReply {
                    response: resp.clone(),
                    expires_at_ms: now.saturating_add(IDEMPOTENCY_TTL_MS),
                },
            );
            self.events.emit(
                event_kind,
                Some(pool.id.clone()),
                Some(slot.node_key),
                Some(request_id),
                Some(format!(
                    "lease_id={lease_id},attempt={attempt_no},stood_in={stood_in}"
                )),
            );
        }

        resp
    }

    /// `/internal/v1/schedule/heartbeat`: Batch lease TTL renewal.
    pub fn heartbeat(&self, req: HeartbeatRequest) -> HeartbeatResponse {
        let now = self.now_ms();
        let new_exp = now.saturating_add(self.opts.lease_ttl_ms);
        let mut renewed = 0usize;
        let mut missing = Vec::new();

        for lid in req.lease_ids {
            if let Some(mut lease) = self.leases.get_mut(&lid) {
                if req.controller_epoch.is_empty() || lease.controller_epoch == req.controller_epoch
                {
                    lease.expires_at_ms = new_exp;
                    renewed += 1;
                } else {
                    missing.push(lid);
                }
            } else {
                missing.push(lid);
            }
        }

        HeartbeatResponse {
            ok: true,
            renewed,
            missing,
        }
    }

    /// `/internal/v1/schedule/commit`: Idempotent first-byte / success commit writing sticky
    /// bindings, committing daily session reservation, updating O(1) recent-session cache,
    /// and clearing Sink/failures.
    pub fn commit(&self, req: CommitRequest) -> CommitResponse {
        let now = self.now_ms();
        let (lease_snapshot, already_committed) = match self.leases.get_mut(&req.lease_id) {
            Some(mut entry) => {
                let already = entry.committed;
                entry.committed = true;
                (entry.clone(), already)
            }
            None => {
                return CommitResponse {
                    ok: true,
                    committed: false,
                    already_committed: false,
                    lease_found: false,
                };
            }
        };

        if already_committed {
            return CommitResponse {
                ok: true,
                committed: true,
                already_committed: true,
                lease_found: true,
            };
        }

        // Clear node Sink, consecutive failures, and expired/probed cooldown state on confirmed success.
        let mut cleared_cooldown = false;
        if let Some(rt) = self.nodes.get(&lease_snapshot.node_key) {
            cleared_cooldown = health::record_healthy_recovery(
                &lease_snapshot.codex_grant,
                &lease_snapshot.node_key,
                &lease_snapshot.model,
                lease_snapshot.quota_group.as_deref(),
                lease_snapshot.is_probe_one,
                Some(&lease_snapshot.lease_id),
                Some(&lease_snapshot.lease_id),
                &rt,
                &self.delta_ring,
                now,
            );
        }
        if cleared_cooldown {
            self.try_handoff_for_node(&lease_snapshot.node_key);
        }
        if lease_snapshot.is_probe_one {
            self.clear_pool_probe_timestamp(&lease_snapshot.resolved_pool_id);
        }
        health::mark_provider_healthy(&self.provider_last_healthy, lease_snapshot.provider, now);

        let snap = self.config.load();
        if let Some(acc_key) = lease_snapshot.daily_account_key.as_ref() {
            let tz = snap
                .raw
                .anthropic_quota
                .as_ref()
                .map(|q| q.quota.daily_session_gate.reset_timezone.as_str())
                .unwrap_or("UTC");
            let platform = platform_for_node_type(lease_snapshot.node_type);
            if let Some(dto) = self.daily_ledger.commit_with_record(
                platform,
                acc_key,
                lease_snapshot.node_id.as_str(),
                &lease_snapshot.lease_id,
                &DailySessionLedger::session_key(
                    lease_snapshot.node_type,
                    &lease_snapshot.session_key.api_key_id,
                    &lease_snapshot.session_key.session_id,
                ),
                tz,
                now,
            ) {
                if !lease_snapshot.is_ephemeral_probe {
                    self.delta_ring.record_daily_session_creation(dto);
                }
            }
        }

        if !lease_snapshot.is_ephemeral_probe {
            let (sess_enabled, sess_ttl_ms, mach_enabled, mach_ttl_ms, hold_ttl_ms) = snap
                .get_pool(&lease_snapshot.resolved_pool_id)
                .map(|p| {
                    let s_ttl = p.session_ttl_seconds.saturating_mul(1000);
                    let h_ttl = p
                        .unbound_idle_first_window_seconds
                        .saturating_mul(1000)
                        .min(s_ttl);
                    (
                        p.session_sticky_enabled,
                        s_ttl,
                        p.machine_sticky_enabled,
                        p.machine_ttl_seconds.saturating_mul(1000),
                        h_ttl,
                    )
                })
                .unwrap_or((true, 86_400_000, true, 604_800_000, 0));

            // L1 session_sticks write + O(1) secondary, held-seat, and recent-session index updates
            if sess_enabled {
                let s_key = lease_snapshot.session_key.clone();
                let (
                    dto,
                    pinned_node,
                    prev_pinned_node,
                    prev_stand_in_node,
                    stand_in_node,
                    generation,
                    expires_at_ms,
                ) = {
                    let mut prev_pinned: Option<NodeKey> = None;
                    let mut entry =
                        self.session_sticks
                            .entry(s_key.clone())
                            .or_insert_with(|| SessionStick {
                                pinned_node: lease_snapshot.node_key.clone(),
                                node_type: lease_snapshot.node_type,
                                node_id: lease_snapshot.node_id.clone(),
                                machine_id: lease_snapshot.machine_id.clone(),
                                stood_in: lease_snapshot.stood_in,
                                bound_at_ms: now,
                                last_seen_ms: now,
                                expires_at_ms: now.saturating_add(sess_ttl_ms),
                                hits: 0,
                                generation: lease_snapshot.target_generation.max(1),
                                stand_in_node: None,
                            });
                    let prev_stand_in = entry.stand_in_node.clone();
                    if !lease_snapshot.keep_session_pin {
                        if entry.pinned_node != lease_snapshot.node_key {
                            prev_pinned = Some(entry.pinned_node.clone());
                            entry.pinned_node = lease_snapshot.node_key.clone();
                            entry.node_type = lease_snapshot.node_type;
                            entry.node_id = lease_snapshot.node_id.clone();
                            entry.stand_in_node = None;
                        }
                        entry.generation = lease_snapshot
                            .target_generation
                            .max(entry.generation)
                            .max(1);
                        entry.machine_id = lease_snapshot.machine_id.clone();
                        entry.stood_in = lease_snapshot.stood_in;
                    } else if entry.pinned_node != lease_snapshot.node_key {
                        entry.stand_in_node = Some(lease_snapshot.node_key.clone());
                    }
                    entry.last_seen_ms = now;
                    entry.expires_at_ms = now.saturating_add(sess_ttl_ms);
                    entry.hits = entry.hits.saturating_add(1);
                    (
                        entry.to_dto(&s_key),
                        entry.pinned_node.clone(),
                        prev_pinned,
                        prev_stand_in,
                        entry.stand_in_node.clone(),
                        entry.generation,
                        entry.expires_at_ms,
                    )
                };
                if let Some(old_node) = prev_pinned_node.as_ref() {
                    self.remove_node_held_seat(old_node, &s_key);
                    self.remove_node_codex_recent_session(old_node, &s_key.session_id);
                }
                if let Some(old_sn) = prev_stand_in_node.as_ref() {
                    if *old_sn != lease_snapshot.node_key {
                        self.remove_node_codex_recent_session(old_sn, &s_key.session_id);
                    }
                }
                if pinned_node != lease_snapshot.node_key {
                    // When a Codex session is temporarily served by a stand-in node, show the
                    // occupied session only on the active serving node (no double-counting).
                    self.remove_node_codex_recent_session(&pinned_node, &s_key.session_id);
                }
                let allow_held_seat = hold_ttl_ms > 0
                    && (lease_snapshot.node_type != NodeType::CodexVm
                        || is_codex_recent_session_trackable(
                            lease_snapshot.session_id_source.as_deref(),
                        ));
                if allow_held_seat {
                    self.record_node_held_seat(
                        &lease_snapshot.node_key,
                        s_key.clone(),
                        lease_snapshot.parent_session_key.is_none(),
                        now,
                        hold_ttl_ms,
                    );
                } else {
                    self.remove_node_held_seat(&lease_snapshot.node_key, &s_key);
                }
                self.record_latest_session_stick(
                    s_key.model_family,
                    &s_key.api_key_id,
                    &s_key.session_id,
                    &s_key.pool_id,
                    &pinned_node,
                    generation,
                    now,
                    expires_at_ms,
                );
                self.record_node_recent_session(
                    &pinned_node,
                    &s_key.session_id,
                    lease_snapshot.machine_id.as_deref(),
                    now,
                    expires_at_ms,
                );
                if let Some(sn) = stand_in_node.as_ref() {
                    self.record_node_recent_session(
                        sn,
                        &s_key.session_id,
                        lease_snapshot.machine_id.as_deref(),
                        now,
                        expires_at_ms,
                    );
                }
                self.delta_ring.record_sticky_upsert(dto);
            }
            if lease_snapshot.node_type == NodeType::CodexVm
                && is_codex_recent_session_trackable(lease_snapshot.session_id_source.as_deref())
            {
                let codex_ttl_ms = if sess_enabled && sess_ttl_ms > 0 {
                    crate::node_state::CODEX_RECENT_SESSION_WINDOW_MS.min(sess_ttl_ms)
                } else {
                    crate::node_state::CODEX_RECENT_SESSION_WINDOW_MS
                };
                self.record_node_codex_recent_session(
                    &lease_snapshot.node_key,
                    &lease_snapshot.session_key.session_id,
                    now.saturating_add(codex_ttl_ms),
                    now,
                );
            }

            // L2 machine_sticks write ONLY when `!preserve_machine_home && !stood_in`!
            if mach_enabled && !lease_snapshot.preserve_machine_home && !lease_snapshot.stood_in {
                if let Some(mid) = lease_snapshot
                    .machine_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                {
                    let m_key = ScopedMachineKey::new(
                        &lease_snapshot.resolved_pool_id,
                        lease_snapshot.model_family,
                        mid,
                    );
                    // §12-3: a live L2 device binding is never moved to another node by a commit
                    // (slot switch, ban, cooldown, spill all land here); it only ends at its own
                    // `expires_at_ms` or when node removal / an invalid account clears it.
                    let held_elsewhere = self.machine_sticks.get(&m_key).is_some_and(|e| {
                        e.home_node != lease_snapshot.node_key && now <= e.expires_at_ms
                    });
                    let dto = if held_elsewhere {
                        None
                    } else {
                        let mut entry =
                            self.machine_sticks.entry(m_key.clone()).or_insert_with(|| {
                                MachineStick {
                                    home_node: lease_snapshot.node_key.clone(),
                                    node_type: lease_snapshot.node_type,
                                    node_id: lease_snapshot.node_id.clone(),
                                    bound_at_ms: now,
                                    last_seen_ms: now,
                                    expires_at_ms: now.saturating_add(mach_ttl_ms),
                                    hits: 0,
                                    generation: 1,
                                }
                            });
                        if entry.home_node != lease_snapshot.node_key {
                            entry.home_node = lease_snapshot.node_key.clone();
                            entry.node_type = lease_snapshot.node_type;
                            entry.node_id = lease_snapshot.node_id.clone();
                            entry.generation = entry.generation.saturating_add(1);
                        }
                        entry.last_seen_ms = now;
                        entry.expires_at_ms = now.saturating_add(mach_ttl_ms);
                        entry.hits = entry.hits.saturating_add(1);
                        Some(entry.to_dto(&m_key))
                    };
                    if let Some(dto) = dto {
                        self.delta_ring.record_sticky_upsert(dto);
                    }
                }
            }
        }

        self.events.emit(
            SchedulerEventKind::LeaseCommitted,
            Some(lease_snapshot.resolved_pool_id),
            Some(lease_snapshot.node_key),
            Some(lease_snapshot.request_id),
            Some(format!("lease_id={}", lease_snapshot.lease_id)),
        );

        CommitResponse {
            ok: true,
            committed: true,
            already_committed: false,
            lease_found: true,
        }
    }

    /// `/internal/v1/schedule/release`: Idempotent final release of VM slot + SessionGate.
    pub fn release(&self, req: ReleaseRequest) -> ReleaseResponse {
        let failure = if !matches!(req.outcome, ReleaseOutcome::Ok | ReleaseOutcome::Aborted)
            && (req.http_status.is_some()
                || req.error_class.is_some()
                || req.error_signature.is_some()
                || req.error_message.is_some()
                || req.quota_headers.is_some())
        {
            Some(FailureReport {
                http_status: req.http_status.unwrap_or(0),
                error_class: req.error_class.unwrap_or_default(),
                error_signature: req.error_signature,
                error_message: req.error_message,
                retry_after_sec: req.retry_after_sec,
                quota_headers: req.quota_headers,
                cooldown_scope: req.cooldown_scope,
                exit_id: req.exit_id,
                wording_only_ban: req.wording_only_ban,
                upstream_reason: req.upstream_reason,
                action_url: req.action_url,
                html_or_edge_403: req.html_or_edge_403,
                quota_exhausted_confirmed: req.quota_exhausted_confirmed,
            })
        } else {
            if let Some(qh) = req.quota_headers {
                if let Some(lease) = self.leases.get(&req.lease_id) {
                    let node_type = lease.node_type;
                    let node_key = lease.node_key.clone();
                    // Codex headers and frames were applied under the request grant at ingress.
                    if node_type != NodeType::CodexVm
                        && !qh.skip_live_telemetry
                        && let Some(rt) = self.nodes.get(&node_key)
                    {
                        health::apply_quota_headers(&rt, &qh);
                    }
                    if node_type != NodeType::CodexVm
                        && !qh.rejected_fable_7d
                        && qh.quota_util_fable_7d_pct.is_some_and(|u| u < 95.0)
                    {
                        let snap = self.config.load();
                        if snap.raw.credential_health.mode_for_node_type(node_type)
                            != CredentialHealthMode::Off
                        {
                            let _ = self.health_tracker.observe_quota_recovery(
                                node_type,
                                &node_key,
                                credential_health::Scope::Model("claude-fable-5".to_owned()),
                                &snap.raw,
                                &self.delta_ring,
                                self.now_ms(),
                            );
                        }
                    }
                }
            }
            None
        };

        let released =
            self.release_lease_internal(&req.lease_id, req.outcome, failure.as_ref(), req.ttft_ms);
        ReleaseResponse { ok: true, released }
    }

    /// Release ONLY the node concurrency/session slot while extracting the immutable
    /// `(gate_key, gate_token)` back into a live `GateHoldGuard` for `/schedule/switch`.
    pub(super) fn release_node_slot_keeping_gate(
        &self,
        lease_id: &str,
    ) -> Result<(ActiveLease, Option<GateHoldGuard>), ScheduleError> {
        let Some((_, lease)) = self.leases.remove(lease_id) else {
            return Err(ScheduleError::LeaseNotFound(format!(
                "lease '{lease_id}' not found"
            )));
        };

        if !lease.committed {
            if let Some(acc_key) = lease.daily_account_key.as_deref() {
                self.daily_ledger.rollback(acc_key, &lease.lease_id);
            }
        }

        // Record failed probe timestamp before clearing `probe_in_flight` so concurrent
        // or immediate follow-up switches honor the 1000ms minimum probeOne interval.
        let failed_probe_ts = if lease.is_probe_one && !lease.committed {
            let ts = self.now_ms();
            self.record_pool_probe_timestamp(&lease.resolved_pool_id, ts);
            Some(ts)
        } else {
            None
        };

        // Release node slot (NodeMutable lock only, never nested with SessionGate!)
        self.decrement_node_slot(&lease, failed_probe_ts);

        let gate_guard = lease
            .gate_hold
            .clone()
            .map(|(gk, tok)| self.session_gates.rearm_guard(gk, tok));

        Ok((lease, gate_guard))
    }

    /// Unified single exit point for normal release, abort, timeout reap, and epoch orphan reap.
    ///
    /// Strict lock sequence (never nested!):
    /// 1. Roll back uncommitted daily session reservation (if any).
    /// 2. Apply health/failure attribution (so newly triggered cooldown/sink is visible before handoff!).
    /// 3. Decrement node slot -> trigger O(1) direct handoff to `PoolAdmissionQueue`.
    /// 4. Release immutable SessionGate + FIFO handoff.
    pub(super) fn release_lease_internal(
        &self,
        lease_id: &str,
        outcome: ReleaseOutcome,
        failure: Option<&FailureReport>,
        ttft_ms: Option<u64>,
    ) -> bool {
        let Some((_, lease)) = self.leases.remove(lease_id) else {
            return false;
        };

        let now = self.now_ms();
        let failed_probe_ts =
            if lease.is_probe_one && !lease.committed && outcome != ReleaseOutcome::Ok {
                self.record_pool_probe_timestamp(&lease.resolved_pool_id, now);
                Some(now)
            } else {
                None
            };

        // Roll back uncommitted daily session reservation on abort/error/timeout.
        if !lease.committed {
            if let Some(acc_key) = lease.daily_account_key.as_deref() {
                self.daily_ledger.rollback(acc_key, &lease.lease_id);
            }
        }

        // Step 1: Health / sticky attribution BEFORE triggering handoff so any newly applied
        // cooldown/429-sink is immediately respected by woken waiters!
        if outcome == ReleaseOutcome::Ok {
            self.record_quality(&lease.node_key, true, ttft_ms);
            if let Some(rt) = self.nodes.get(&lease.node_key) {
                let _ = health::record_healthy_recovery(
                    &lease.codex_grant,
                    &lease.node_key,
                    &lease.model,
                    lease.quota_group.as_deref(),
                    lease.is_probe_one,
                    None,
                    Some(&lease.lease_id),
                    &rt,
                    &self.delta_ring,
                    now,
                );
            }
            if lease.is_probe_one {
                self.clear_pool_probe_timestamp(&lease.resolved_pool_id);
            }
            health::mark_provider_healthy(&self.provider_last_healthy, lease.provider, now);
            if lease.committed {
                let snap = self.config.load();
                let mode = snap
                    .raw
                    .credential_health
                    .mode_for_node_type(lease.node_type);
                let _guard = self.health_tracker.lock_codex(&lease.node_key);
                if mode != CredentialHealthMode::Off
                    && self
                        .health_tracker
                        .accepts(&lease.node_key, &lease.codex_grant)
                {
                    // Never hold the node mutex while updating the health tracker.
                    let lock_generation = if mode == CredentialHealthMode::Enforce
                        && lease.node_type == NodeType::GeminiEnv
                    {
                        self.nodes
                            .get(&lease.node_key)
                            .map(|rt| rt.inner.lock().credential_lock_generation)
                    } else {
                        None
                    };
                    let out = self.health_tracker.observe_inference_success(
                        lease.node_type,
                        &lease.node_key,
                        &snap.raw,
                        &self.delta_ring,
                        now,
                    );
                    if mode == CredentialHealthMode::Enforce
                        && out.verdict.is_some_and(|v| !v.quarantined)
                    {
                        if let Some(rt) = self.nodes.get(&lease.node_key) {
                            let mut st = rt.inner.lock();
                            if let Some(generation) = lock_generation
                                && out.accepted > 0
                            {
                                st.recover_gemini_inference_lock(generation);
                                st.sync_fast(&rt.fast);
                            }
                            if st.node_cooldown_reason.as_deref() == Some("ban_suspected") {
                                st.node_cooldown_until_ms = 0;
                                st.node_cooldown_reason = None;
                                st.sync_fast(&rt.fast);
                            }
                        }
                    }
                }
            }
        } else {
            let node_fault = outcome == ReleaseOutcome::Error
                && failure.is_some_and(|f| !health::is_request_scoped_failure(lease.node_type, f));
            if node_fault
                && !lease.committed
                && !lease.strict_session_overflow
                && !lease.is_ephemeral_probe
            {
                self.unbind_lease_sticks_on_fault(&lease, now);
            }
            let is_post_commit_timeout = lease.committed
                && (outcome == ReleaseOutcome::Timeout
                    || failure.is_some_and(|f| {
                        health::infer_error_class(f) == scheduler_proto::ErrorClass::Timeout
                    }));
            if outcome != ReleaseOutcome::Aborted && !is_post_commit_timeout {
                if let Some(f) = failure {
                    let failure_snap = self.config.load();
                    let verdict =
                        self.apply_failure_with_health(&lease, f, failure_snap.as_ref(), now);
                    // R7: only failures attributed to the node count against its quality
                    // (request faults and cross-node poison requests do not).
                    if matches!(verdict, FailureVerdict::Recorded)
                        && !health::is_request_scoped_failure(lease.node_type, f)
                    {
                        self.record_quality(&lease.node_key, false, ttft_ms);
                    }
                    self.schedule_node_wakeup_if_needed(&lease.node_key, now);
                    // Only a permanent/auth/credential-unavailable node drops its L1 session pins.
                    // A transient ban (30s on 5xx) is a slot switch for *this* request — the node
                    // comes back by itself, and unbinding every sticky session on the slot throws
                    // away their prompt caches and scatters traffic across accounts. Health
                    // re-admits the node after the ban window; sessions pinned to it keep their
                    // affinity (they simply queue on the pool gate while it is banned).
                    if self.is_node_hard_exclude_unavailable(
                        &lease.node_key,
                        Some(failure_snap.as_ref()),
                        now,
                    ) {
                        self.unbind_sticks_for_unavailable_node(None, &lease.node_key);
                    }
                }
            }
        }

        // Step 2: Refresh sticky held seat from turn completion (so idle window counts from turn end)
        // and release VM concurrency slot + O(1) direct handoff to PoolAdmissionQueue.
        if outcome == ReleaseOutcome::Ok && !lease.is_ephemeral_probe {
            let snap = self.config.load();
            if lease.committed {
                if let Some(pool_cfg) = snap.get_pool(&lease.resolved_pool_id) {
                    let hold_ttl_ms = pool_cfg
                        .unbound_idle_first_window_seconds
                        .saturating_mul(1000)
                        .min(pool_cfg.session_ttl_seconds.saturating_mul(1000));
                    let allow_held_seat = pool_cfg.session_sticky_enabled
                        && hold_ttl_ms > 0
                        && (lease.node_type != NodeType::CodexVm
                            || is_codex_recent_session_trackable(
                                lease.session_id_source.as_deref(),
                            ));
                    if allow_held_seat {
                        self.record_node_held_seat(
                            &lease.node_key,
                            lease.session_key.clone(),
                            lease.parent_session_key.is_none(),
                            now,
                            hold_ttl_ms,
                        );
                    } else {
                        self.remove_node_held_seat(&lease.node_key, &lease.session_key);
                    }
                }
            }
            if lease.node_type == NodeType::CodexVm
                && is_codex_recent_session_trackable(lease.session_id_source.as_deref())
            {
                let codex_ttl_ms = snap
                    .get_pool(&lease.resolved_pool_id)
                    .filter(|p| p.session_sticky_enabled && p.session_ttl_seconds > 0)
                    .map(|p| {
                        crate::node_state::CODEX_RECENT_SESSION_WINDOW_MS
                            .min(p.session_ttl_seconds.saturating_mul(1000))
                    })
                    .unwrap_or(crate::node_state::CODEX_RECENT_SESSION_WINDOW_MS);
                self.record_node_codex_recent_session(
                    &lease.node_key,
                    &lease.session_key.session_id,
                    now.saturating_add(codex_ttl_ms),
                    now,
                );
            }
        }
        self.decrement_node_slot(&lease, failed_probe_ts);
        self.try_handoff_for_node(&lease.node_key);

        // Step 3: Release immutable SessionGate + FIFO handoff (session_gates shard lock ONLY)
        if let Some((gate_key, gate_token)) = &lease.gate_hold {
            self.session_gates.release(gate_key, *gate_token);
        }

        let ev_kind = if outcome == ReleaseOutcome::Timeout {
            SchedulerEventKind::LeaseExpired
        } else {
            SchedulerEventKind::LeaseReleased
        };
        self.events.emit(
            ev_kind,
            Some(lease.resolved_pool_id),
            Some(lease.node_key),
            Some(lease.request_id),
            Some(format!("lease_id={lease_id},outcome={outcome:?}")),
        );

        true
    }

    fn decrement_node_slot(&self, lease: &ActiveLease, failed_probe_at_ms: Option<u64>) {
        if let Some(rt) = self.nodes.get(&lease.node_key) {
            if lease.is_probe_one {
                if let Some(ts) = failed_probe_at_ms {
                    let mut st = rt.inner.lock();
                    st.last_probe_at_ms = st.last_probe_at_ms.max(ts.max(1));
                }
            }
            self.rollback_node_slot_raw(
                &rt,
                &lease.lease_id,
                &lease.session_key,
                lease.parent_session_key.as_ref(),
                lease.is_ephemeral_probe,
                lease.is_probe_one,
                lease.account_key.as_ref(),
            );
        } else if let Some(key) = lease.account_key.as_ref() {
            // Defensive: node runtime state gone, so the node slot cannot be rolled back, but
            // the account reservation is engine-global and is released exactly once per lease.
            self.account_caps.release(key);
        }
    }
}
