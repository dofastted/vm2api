use super::{SchedulerEngine, platform_for_node_type};
use crate::affinity::{MachineStick, SessionStick};
use crate::daily_gate::DailySessionLedger;
use crate::health::{self, FailureVerdict};
use crate::lease::{ActiveLease, CachedLeaseReply, IDEMPOTENCY_TTL_MS, SessionPublication};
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
/// that should remain visible in `codex_recent_sessions` during the configured idle window, rather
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
        // A return to a previously used pool is still an account switch. Its local
        // binding can predate the last turn and would reuse an old outbound epoch.
        let cross_pool_account = !req.api_key_scope.resource_routes.is_empty()
            && slot.node_type != NodeType::ApiEndpoint
            && !explain.is_downgraded;
        let prior_info = self
            .resolve_prior_session_stick(
                &slot.session_key,
                &req.origin_pool_id,
                now,
                cross_pool_account,
            )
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
                self.resolve_prior_session_stick(
                    &legacy_key,
                    &req.origin_pool_id,
                    now,
                    cross_pool_account,
                )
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
            lifecycle: std::sync::Arc::new(parking_lot::Mutex::new(slot.publication)),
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
            settings_family: crate::snapshot::IndexedSnapshot::settings_family(req),
            provider: slot.provider,
            node_key: slot.node_key.clone(),
            node_type: slot.node_type,
            node_id: slot.node_id.clone(),
            session_key: slot.session_key,
            unverified_parent: slot.parent_session_key.is_none()
                && req
                    .parent_session_id
                    .as_ref()
                    .is_some_and(|parent| !parent.is_empty() && *parent != req.session_id),
            raw_session_id: req.raw_session_id.clone(),
            session_id_source: req.session_id_source.clone(),
            ancestors: slot.ancestors,
            parent_session_key: slot.parent_session_key,
            machine_id: req.machine_id.clone(),
            daily_account_key: slot.daily_account_key,
            daily_image_account_key: slot.daily_image_account_key,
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
            // Daily admission and joint queue arbitration can still roll back a raw slot.
            // Only the winning reservation consumes a former independent idle seat.
            if lease.parent_session_key.is_some()
                && !lease.is_ephemeral_probe
                && let Some(mut stick) = self
                    .session_sticks
                    .get_mut(&lease.session_key)
                    .filter(|s| s.is_primary)
            {
                stick.idle = false;
                let serving = stick.stand_in_node.as_ref().unwrap_or(&stick.pinned_node);
                self.remove_node_held_seat(serving, &lease.session_key);
            }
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
                gemini_binding: snap
                    .raw
                    .gemini_turn_bindings
                    .get(&slot.node_key)
                    .cloned()
                    .map(Box::new),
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
        self.commit_with_hook_and_images(req, None, || {})
    }

    /// Commit a lease while explicitly specifying the actual generated image count
    /// (`Some(0)` releases the pending image reservation without charging the daily budget).
    pub fn commit_with_images(
        &self,
        lease_id: scheduler_proto::LeaseId,
        committed_images: Option<u32>,
    ) -> CommitResponse {
        self.commit_with_hook_and_images(CommitRequest { lease_id }, committed_images, || {})
    }

    #[cfg(test)]
    pub(super) fn commit_with_hook(
        &self,
        req: CommitRequest,
        before_publish: impl FnOnce(),
    ) -> CommitResponse {
        self.commit_with_hook_and_images(req, None, before_publish)
    }

    fn commit_with_hook_and_images(
        &self,
        req: CommitRequest,
        committed_images: Option<u32>,
        before_publish: impl FnOnce(),
    ) -> CommitResponse {
        let now = self.now_ms();
        let lifecycle = self
            .leases
            .get(&req.lease_id)
            .map(|lease| lease.lifecycle.clone());
        let mut publication = lifecycle.as_ref().map(|lock| lock.lock());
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

        before_publish();
        // Record first-byte commit on the node without resetting `consecutive_failures`,
        // `node_cooldown_step`, `sink_seq`, or `last_success_at_ms`; full healthy recovery is
        // deferred until `release(ReleaseOutcome::Ok)` so half-dead nodes that emit a first byte
        // and then drop mid-stream cannot stay stuck at step 0 forever. A half-open probe still
        // releases its transient ban here.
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

        if let Some(acc_key) = lease_snapshot.daily_image_account_key.as_ref() {
            let tz = snap
                .raw
                .anthropic_quota
                .as_ref()
                .map(|q| q.quota.daily_session_gate.reset_timezone.as_str())
                .unwrap_or("UTC");
            self.daily_image_ledger.commit(
                acc_key,
                &lease_snapshot.lease_id,
                committed_images,
                tz,
                now,
            );
        }

        if !matches!(
            publication.as_deref(),
            Some(SessionPublication::CodexBranch { .. })
        ) && !lease_snapshot.is_ephemeral_probe
            && let Some(pool) = snap.get_vendor_pool(
                &lease_snapshot.resolved_pool_id,
                lease_snapshot.settings_family,
            )
            && snap.is_enabled_member(&pool.id, &lease_snapshot.node_key)
        {
            let sess_ttl_ms = pool.session_ttl_seconds.saturating_mul(1000);
            let mach_ttl_ms = pool.machine_ttl_seconds.saturating_mul(1000);
            // Recheck under each binding shard. A competing topology eviction
            // either sees this write or has already published the removal.
            let still_member = || {
                self.config
                    .load()
                    .is_enabled_member(&pool.id, &lease_snapshot.node_key)
            };

            // L1 session_sticks write + O(1) secondary, held-seat, and recent-session index updates
            let _reset = self.sticky_reset.read();
            if let Some(slot) = pool
                .session_sticky_enabled
                .then(|| {
                    self.session_sticks
                        .entry(lease_snapshot.session_key.clone())
                })
                .filter(|_| still_member())
            {
                if let Some(state) = publication.as_deref_mut() {
                    *state = SessionPublication::Sticky;
                }
                let s_key = lease_snapshot.session_key.clone();
                // Serialize the binding, node indexes and delta with same-key removal.
                let mut prev_pinned: Option<NodeKey> = None;
                let mut entry = slot
                    .and_modify(|stick| {
                        // Expiry may precede the next periodic reap.
                        if now > stick.expires_at_ms && stick.pinned_node == lease_snapshot.node_key
                        {
                            stick.generation = stick.generation.saturating_add(1);
                        }
                        stick.advance_activity(now);
                    })
                    .or_insert_with(|| SessionStick {
                        publisher: Default::default(),
                        is_primary: lease_snapshot.parent_session_key.is_none(),
                        raw_session_id: None,
                        root_session_id: None,
                        pinned_node: lease_snapshot.node_key.clone(),
                        node_type: lease_snapshot.node_type,
                        node_id: lease_snapshot.node_id.clone(),
                        machine_id: lease_snapshot.machine_id.clone(),
                        stood_in: lease_snapshot.stood_in,
                        bound_at_ms: now,
                        last_seen_ms: now,
                        expires_at_ms: now.saturating_add(sess_ttl_ms),
                        hits: 0,
                        generation: lease_snapshot.target_generation,
                        stand_in_node: None,
                        model_gate_hint: None,
                        idle: false,
                    });
                entry.idle = false;
                entry.publisher = std::sync::Arc::downgrade(&lease_snapshot.lifecycle);
                entry.is_primary = lease_snapshot.parent_session_key.is_none();
                entry.raw_session_id = lease_snapshot.raw_session_id.clone();
                entry.root_session_id = lease_snapshot
                    .parent_session_key
                    .as_ref()
                    .map(|root| root.session_id.clone());
                let prev_stand_in = entry.stand_in_node.clone();
                if !lease_snapshot.keep_session_pin {
                    if entry.pinned_node != lease_snapshot.node_key {
                        // A concurrent repin can supersede the acquire-time target.
                        entry.generation = entry.generation.saturating_add(1);
                        prev_pinned = Some(entry.pinned_node.clone());
                        entry.pinned_node = lease_snapshot.node_key.clone();
                        entry.node_type = lease_snapshot.node_type;
                        entry.node_id = lease_snapshot.node_id.clone();
                        entry.model_gate_hint = None;
                    }
                    entry.generation = lease_snapshot
                        .target_generation
                        .max(entry.generation)
                        .max(1);
                    entry.machine_id = lease_snapshot.machine_id.clone();
                    entry.stood_in = lease_snapshot.stood_in;
                }
                // A reset on an empty node after acquire still fences this
                // in-flight lease, including a preserved home pin.
                let floor = self.max_reset_watermark(
                    &s_key,
                    &pool.id,
                    &entry.pinned_node,
                    entry.machine_id.as_deref(),
                    now,
                );
                entry.generation = entry.generation.max(floor.saturating_add(1));
                entry.stand_in_node = (entry.pinned_node != lease_snapshot.node_key)
                    .then(|| lease_snapshot.node_key.clone());
                if entry.stand_in_node.is_some() {
                    entry.model_gate_hint = entry.stand_in_node.clone();
                }
                entry.expires_at_ms = now.saturating_add(sess_ttl_ms);
                self.publish_session_link(&lease_snapshot, Some(&entry), entry.expires_at_ms);
                entry.hits = entry.hits.saturating_add(1);
                let pinned_node = &entry.pinned_node;
                if let Some(old_node) = prev_pinned.as_ref() {
                    self.remove_node_held_seat(old_node, &s_key);
                    self.remove_node_codex_recent_session(old_node, &s_key);
                }
                if let Some(old_sn) = prev_stand_in.as_ref() {
                    if *old_sn != lease_snapshot.node_key {
                        self.remove_node_held_seat(old_sn, &s_key);
                        self.remove_node_codex_recent_session(old_sn, &s_key);
                    }
                }
                if *pinned_node != lease_snapshot.node_key {
                    // When a Codex session is temporarily served by a stand-in node, show the
                    // occupied session only on the active serving node (no double-counting).
                    self.remove_node_held_seat(pinned_node, &s_key);
                    self.remove_node_codex_recent_session(pinned_node, &s_key);
                }
                // A running request already owns the online seat. Only successful release
                // may start an idle interval, from the end of the stream.
                self.remove_node_held_seat(&lease_snapshot.node_key, &s_key);
                self.record_latest_session_stick(
                    s_key.model_family,
                    &s_key.api_key_id,
                    &s_key.session_id,
                    &s_key.pool_id,
                    pinned_node,
                    entry.generation,
                    entry.last_seen_ms,
                    entry.expires_at_ms,
                );
                self.record_node_recent_session(
                    pinned_node,
                    &s_key,
                    lease_snapshot.machine_id.as_deref(),
                    now,
                    entry.expires_at_ms,
                );
                if let Some(sn) = entry.stand_in_node.as_ref() {
                    self.record_node_recent_session(
                        sn,
                        &s_key,
                        lease_snapshot.machine_id.as_deref(),
                        now,
                        entry.expires_at_ms,
                    );
                }
                self.delta_ring.record_sticky_upsert(entry.to_dto(&s_key));
            } else if !pool.session_sticky_enabled && still_member() {
                if let Some(state) = publication.as_deref_mut() {
                    *state = SessionPublication::LinkOnly;
                }
                self.publish_session_link(&lease_snapshot, None, now.saturating_add(sess_ttl_ms));
            }
            // L2 machine_sticks write ONLY when `!preserve_machine_home && !stood_in`!
            if pool.machine_sticky_enabled
                && !lease_snapshot.preserve_machine_home
                && !lease_snapshot.stood_in
            {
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
                    let slot = self.machine_sticks.entry(m_key.clone());
                    if !held_elsewhere && still_member() {
                        let mut entry = slot.or_insert_with(|| MachineStick {
                            home_node: lease_snapshot.node_key.clone(),
                            node_type: lease_snapshot.node_type,
                            node_id: lease_snapshot.node_id.clone(),
                            bound_at_ms: now,
                            last_seen_ms: now,
                            expires_at_ms: now.saturating_add(mach_ttl_ms),
                            hits: 0,
                            generation: 1,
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
                        self.delta_ring.record_sticky_upsert(entry.to_dto(&m_key));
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

        let released = self.release_lease_internal(
            &req.lease_id,
            req.outcome,
            failure.as_ref(),
            req.ttft_ms,
            None,
        );
        ReleaseResponse { ok: true, released }
    }

    fn take_lease(&self, lease_id: &str, expired_at: Option<u64>) -> Option<ActiveLease> {
        let lifecycle = self.leases.get(lease_id)?.lifecycle.clone();
        let _published = lifecycle.lock();
        // Heartbeat writes under the same shard lock. Recheck expiry atomically with removal.
        self.leases
            .remove_if(lease_id, |_, lease| {
                expired_at.is_none_or(|cutoff| lease.expires_at_ms <= cutoff)
            })
            .map(|(_, lease)| lease)
    }

    fn finish_successful_lease(
        &self,
        lease_id: &str,
        before_publish: impl FnOnce(),
    ) -> Option<ActiveLease> {
        let lifecycle = self.leases.get(lease_id)?.lifecycle.clone();
        let published = lifecycle.lock();
        // Parent verification reads leases before held seats. Keep the lease visible
        // through publication, without nesting a leases shard with the sticky shard.
        let lease = self.leases.get(lease_id)?.clone();
        if let SessionPublication::CodexBranch { holder, followup } = *published {
            if lease.committed
                && let Some(history) = followup
            {
                self.remember_codex_history(&lease.session_key, &lease, history, Some(holder));
            }
        } else if !lease.is_ephemeral_probe {
            self.publish_completed_turn(&lease, *published, self.now_ms(), before_publish);
        }
        self.leases.remove(lease_id).map(|(_, lease)| lease)
    }

    /// Release ONLY the node concurrency/session slot while extracting the immutable
    /// `(gate_key, gate_token)` back into a live `GateHoldGuard` for `/schedule/switch`.
    pub(super) fn release_node_slot_keeping_gate(
        &self,
        lease_id: &str,
    ) -> Result<(ActiveLease, Option<GateHoldGuard>), ScheduleError> {
        let Some(lease) = self.take_lease(lease_id, None) else {
            return Err(ScheduleError::LeaseNotFound(format!(
                "lease '{lease_id}' not found"
            )));
        };

        if !lease.committed {
            if let Some(acc_key) = lease.daily_account_key.as_deref() {
                self.daily_ledger.rollback(acc_key, &lease.lease_id);
            }
            if let Some(acc_key) = lease.daily_image_account_key.as_deref() {
                self.daily_image_ledger.rollback(acc_key, &lease.lease_id);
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
        if lease.committed && !lease.is_ephemeral_probe {
            self.clear_held_seat_if_last_turn(&lease.node_key, &lease.session_key, lease.node_type);
        }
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
        expired_at: Option<u64>,
    ) -> bool {
        self.release_with_publish_hook(lease_id, outcome, failure, ttft_ms, expired_at, || {})
    }

    pub(super) fn release_with_publish_hook(
        &self,
        lease_id: &str,
        outcome: ReleaseOutcome,
        failure: Option<&FailureReport>,
        ttft_ms: Option<u64>,
        expired_at: Option<u64>,
        before_publish: impl FnOnce(),
    ) -> bool {
        let lease = if outcome == ReleaseOutcome::Ok {
            self.finish_successful_lease(lease_id, before_publish)
        } else {
            self.take_lease(lease_id, expired_at)
        };
        let Some(lease) = lease else {
            return false;
        };
        self.finish_release(lease, outcome, failure, ttft_ms, expired_at)
    }

    pub fn is_codex_branch(&self, lease_id: &str) -> bool {
        let lifecycle = self
            .leases
            .get(lease_id)
            .map(|lease| lease.lifecycle.clone());
        lifecycle
            .is_some_and(|state| matches!(*state.lock(), SessionPublication::CodexBranch { .. }))
    }

    fn remember_codex_history(
        &self,
        key: &ScopedSessionKey,
        lease: &ActiveLease,
        history: [u8; 32],
        holder: Option<crate::GateToken>,
    ) {
        const LIMIT: usize = 4096;
        let now = self.now_ms();
        let mut turns = self.cancelled_turns.lock();
        // A late completion must never overwrite a newer cancellation.
        if turns.contains_key(key) && holder.is_some()
            || turns.len() >= LIMIT && !turns.contains_key(key)
        {
            return;
        }
        turns.insert(
            key.clone(),
            super::CancelledTurn {
                history,
                expires_at_ms: now.saturating_add(10_000),
                node: lease.node_key.clone(),
                grant: lease.codex_grant.clone(),
                holder,
            },
        );
    }

    /// Only a downstream cancellation during a live Codex turn can create a resume.
    /// A timeout, rejected draft or duplicate release must never arm the next request.
    pub fn cancel_codex_turn(&self, lease_id: &str, history: [u8; 32]) -> bool {
        let Some(lease) = self.take_lease(lease_id, None) else {
            return false;
        };
        if let Some((key, _)) = &lease.gate_hold
            && lease.node_type == NodeType::CodexVm
            && !lease.strict_session_overflow
            && !key.api_key_id.is_empty()
        {
            self.remember_codex_history(key, &lease, history, None);
        }
        self.finish_release(lease, ReleaseOutcome::Aborted, None, None, None)
    }

    fn finish_release(
        &self,
        lease: ActiveLease,
        outcome: ReleaseOutcome,
        failure: Option<&FailureReport>,
        ttft_ms: Option<u64>,
        expired_at: Option<u64>,
    ) -> bool {
        let lease_id = &lease.lease_id;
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
            if let Some(acc_key) = lease.daily_image_account_key.as_deref() {
                self.daily_image_ledger.rollback(acc_key, &lease.lease_id);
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
                if self.uses_gemini_model_test(&lease.node_key) {
                    // Reset consecutive non-edge 403 strike counter on GeminiHost without
                    // validating an untested account.
                    let _ = self.health_tracker.observe_inference_success(
                        lease.node_type,
                        &lease.node_key,
                        &snap.raw,
                        &self.delta_ring,
                        now,
                    );
                } else if mode != CredentialHealthMode::Off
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
            // A 401 from a lease that began before the slot's latest OAuth rotation reports the
            // token that rotation replaced (#4740). It is not a node fault: neither the sticky
            // pins nor the node's quality may react to it.
            let stale_rotation_401 = failure
                .is_some_and(|f| self.is_stale_rotation_credential_rejection(&lease, f, now));
            let node_fault = outcome == ReleaseOutcome::Error
                && !stale_rotation_401
                && failure.is_some_and(|f| {
                    // A slot that is only parked or in C-class soft backoff keeps its sticky pins.
                    !health::is_request_scoped_failure(lease.node_type, f)
                        && !health::is_c_class_soft_backoff_failure(lease.node_type, f)
                        && !health::is_kernel_local_cooldown(lease.node_type, f)
                });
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
                    let is_c_class_soft =
                        health::is_c_class_soft_backoff_failure(lease.node_type, f);
                    // R7: only failures attributed to the node count against its quality
                    // (request faults, C-class soft backoff, and cross-node poison requests do not).
                    if matches!(verdict, FailureVerdict::Recorded)
                        && !stale_rotation_401
                        && !health::is_request_scoped_failure(lease.node_type, f)
                        && !is_c_class_soft
                        && !health::is_kernel_local_cooldown(lease.node_type, f)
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

        // Step 2: Release the VM slot before handing off queued requests.
        if outcome != ReleaseOutcome::Ok
            && !lease.is_ephemeral_probe
            && lease.parent_session_key.is_none()
        {
            self.clear_held_seat_if_last_turn(&lease.node_key, &lease.session_key, lease.node_type);
        }
        if expired_at.is_some() {
            // Losing a heartbeat does not prove that upstream stopped executing.
            // Drop without explicit release to quarantine the remote owner.
            self.execution_permits.remove(&lease.lease_id);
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

    fn publish_completed_turn(
        &self,
        lease: &ActiveLease,
        published: SessionPublication,
        now: u64,
        before_publish: impl FnOnce(),
    ) {
        if let Some(root) = &lease.parent_session_key {
            let config = self.config.load();
            let Some(pool) = config
                .get_vendor_pool(&lease.resolved_pool_id, lease.settings_family)
                .filter(|pool| {
                    published != SessionPublication::None
                        && config.is_enabled_member(&pool.id, &lease.node_key)
                })
            else {
                return;
            };
            // A heartbeat can keep the stream alive past its commit-time TTL.
            // Renew the intermediate from completion without reserving a seat.
            let expires = now.saturating_add(pool.session_ttl_seconds.saturating_mul(1000));
            // A missing sticky record may have been explicitly deleted. Only
            // link-only commits can renew without the original binding.
            if published == SessionPublication::LinkOnly {
                let _reset = self.sticky_reset.read();
                if self
                    .session_links
                    .get(&lease.session_key)
                    .is_some_and(|link| {
                        link.publisher
                            .ptr_eq(&std::sync::Arc::downgrade(&lease.lifecycle))
                    })
                {
                    self.publish_session_link(lease, None, expires);
                }
            } else if let Some(mut stick) = self.session_sticks.get_mut(&lease.session_key)
                && stick
                    .publisher
                    .ptr_eq(&std::sync::Arc::downgrade(&lease.lifecycle))
                && stick.root_session_id.as_ref() == Some(&root.session_id)
                && stick.stand_in_node.as_ref().unwrap_or(&stick.pinned_node) == lease.node_key
            {
                stick.expires_at_ms = expires;
                stick.advance_activity(now);
                self.publish_session_link(lease, Some(&stick), expires);
                self.delta_ring
                    .record_sticky_upsert(stick.to_dto(&lease.session_key));
            }
            return;
        }
        if lease.unverified_parent {
            return;
        }
        if lease.node_type == NodeType::CodexVm
            && !is_codex_recent_session_trackable(lease.session_id_source.as_deref())
        {
            self.clear_held_seat_if_last_turn(&lease.node_key, &lease.session_key, lease.node_type);
            return;
        }
        let key = &lease.session_key;
        if key.session_id.is_empty() {
            return;
        }
        // Keep the shard through delta publication, in the same order as delete.
        let stick = self.session_sticks.get_mut(key).filter(|s| {
            s.is_primary
                && s.publisher
                    .ptr_eq(&std::sync::Arc::downgrade(&lease.lifecycle))
                && s.stand_in_node.as_ref().unwrap_or(&s.pinned_node) == lease.node_key
        });
        before_publish();
        let Some(rt) = self.nodes.get(&lease.node_key) else {
            return;
        };
        let mut st = rt.inner.lock();
        // Sync publishes its snapshot before trimming under this lock. Either it
        // observes our seat or we observe its new window, including zero.
        let snap = self.config.load();
        let pool = snap.get_vendor_pool(&lease.resolved_pool_id, lease.settings_family);
        let Some(pool) = pool
            .filter(|p| p.idle_window_ms() > 0 && snap.is_enabled_member(&p.id, &lease.node_key))
        else {
            if st.active_sessions.get(key).copied().unwrap_or(0) <= 1 {
                st.codex_recent_sessions.remove(key);
                if st.remove_held_seat(key) {
                    st.sync_fast(&rt.fast);
                }
            }
            return;
        };
        let window = pool.idle_window_ms();
        if !lease.committed || !pool.session_sticky_enabled {
            if lease.node_type == NodeType::CodexVm {
                st.record_codex_recent_session(key, now.saturating_add(window), now);
            }
            return;
        }
        let Some(mut stick) = stick else { return };
        // Only the Codex conversation window still counts idle sessions.
        let start = if lease.node_type == NodeType::CodexVm {
            st.upsert_held_seat(key.clone(), true, now, window);
            st.held_seats[key].last_seen_ms
        } else {
            now
        };
        stick.idle = true;
        stick.advance_activity(start);
        stick.expires_at_ms = start.saturating_add(pool.session_ttl_seconds.saturating_mul(1000));
        st.record_recent_session(
            key,
            lease.machine_id.as_deref(),
            start,
            stick.expires_at_ms,
            &rt.fast,
        );
        st.sync_fast(&rt.fast);
        drop(st);
        drop(rt);
        self.publish_session_link(lease, Some(&stick), stick.expires_at_ms);
        let dto = stick.to_dto(key);
        self.record_latest_session_stick(
            dto.model_family,
            &key.api_key_id,
            &dto.identity_id,
            &dto.pool_id,
            &dto.node_key,
            dto.generation,
            dto.last_seen_ms,
            dto.expires_at_ms,
        );
        self.delta_ring.record_sticky_upsert(dto);
    }

    fn clear_held_seat_if_last_turn(
        &self,
        node_key: &NodeKey,
        session_key: &ScopedSessionKey,
        node_type: NodeType,
    ) {
        // The sticky shard comes before the node lock, as in `publish_completed_turn`.
        let stick = self.session_sticks.get_mut(session_key);
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            if st.active_sessions.get(session_key).copied().unwrap_or(0) <= 1 {
                if let Some(mut stick) = stick {
                    stick.idle = false;
                }
                let removed = st.remove_held_seat(session_key);
                if node_type == NodeType::CodexVm {
                    st.codex_recent_sessions.remove(session_key);
                }
                if removed {
                    st.sync_fast(&rt.fast);
                }
            }
        }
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
        // The last turn (including a child) can make a previously online root
        // evictable for the first time since a capacity reduction.
        self.trim_idle_capacity(&lease.node_key, self.now_ms());
        // Publish availability only after rolling back live local accounting.
        if let Some((_, permit)) = self.execution_permits.remove(&lease.lease_id) {
            permit.release();
        }
    }
}
