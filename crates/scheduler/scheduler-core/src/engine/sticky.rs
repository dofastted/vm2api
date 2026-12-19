use super::{
    LatestSessionStick, RESET_WATERMARK_MAX_ENTRIES, RESET_WATERMARK_TTL_MS, SchedulerEngine,
    UnbindScope,
};
use crate::admission;
use crate::affinity;
use crate::lease::ActiveLease;
use crate::snapshot::IndexedSnapshot;
use compact_str::CompactString;
use scheduler_proto::{
    ModelFamily, NodeKey, PoolId, ScopedMachineKey, ScopedSessionKey, StickyBindingDto,
    StickyDeleteKeyDto, StickyDeleteResponse, StickyListResponse, StickyQuery,
    StickyResetWatermarkDto, StickyScopeKind,
};
use std::collections::BTreeMap;

impl SchedulerEngine {
    pub(super) fn index_session_alias(
        &self,
        key: &ScopedSessionKey,
        stick: &affinity::SessionStick,
    ) {
        if let Some(raw) = &stick.raw_session_id {
            let alias = ScopedSessionKey {
                session_id: raw.clone(),
                ..key.clone()
            };
            self.session_aliases
                .insert(alias, (key.clone(), stick.expires_at_ms));
        }
    }

    // Call after releasing the node lock. A concurrent successful turn may already
    // have replaced the victim, so check both the serving VM and current seat.
    pub(super) fn revoke_idle_start(&self, node: &NodeKey, key: &ScopedSessionKey) {
        let Some(mut stick) = self.session_sticks.get_mut(key) else {
            return;
        };
        if stick.stand_in_node.as_ref().unwrap_or(&stick.pinned_node) != node
            || stick.idle_since_ms == Some(0)
            || self
                .nodes
                .get(node)
                .is_some_and(|rt| rt.inner.lock().held_seats.contains_key(key))
        {
            return;
        }
        stick.idle_since_ms = Some(0);
        stick.held_until_ms = None;
        self.delta_ring.record_sticky_upsert(stick.to_dto(key));
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_latest_session_stick(
        &self,
        model_family: ModelFamily,
        api_key_id: &CompactString,
        session_id: &CompactString,
        pool_id: &PoolId,
        node_key: &NodeKey,
        generation: u64,
        last_seen_ms: u64,
        expires_at_ms: u64,
    ) {
        if session_id.is_empty() {
            return;
        }
        let idx_key = (model_family, api_key_id.clone(), session_id.clone());
        let next = LatestSessionStick {
            pool_id: pool_id.clone(),
            node_key: node_key.clone(),
            generation,
            last_seen_ms,
            expires_at_ms,
        };
        if let Some(mut cur) = self.session_latest_stick.get_mut(&idx_key) {
            if last_seen_ms >= cur.last_seen_ms {
                *cur = next;
            }
            return;
        }
        self.session_latest_stick.insert(idx_key, next);
    }

    pub(super) fn record_node_recent_session(
        &self,
        node_key: &NodeKey,
        key: &ScopedSessionKey,
        machine_id: Option<&str>,
        last_seen_ms: u64,
        expires_at_ms: u64,
    ) {
        if key.session_id.is_empty() {
            return;
        }
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            st.record_recent_session(key, machine_id, last_seen_ms, expires_at_ms, &rt.fast);
        }
    }

    pub(super) fn record_node_held_seat(
        &self,
        node_key: &NodeKey,
        session_key: ScopedSessionKey,
        is_primary: bool,
        now_ms: u64,
        hold_ttl_ms: u64,
    ) {
        if hold_ttl_ms == 0 || session_key.session_id.is_empty() {
            return;
        }
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            st.upsert_held_seat(session_key, is_primary, now_ms, hold_ttl_ms);
            st.sync_fast(&rt.fast);
        }
    }

    pub(super) fn remove_node_held_seat(&self, node_key: &NodeKey, session_key: &ScopedSessionKey) {
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            if st.remove_held_seat(session_key) {
                st.sync_fast(&rt.fast);
            }
        }
    }

    pub(super) fn remove_node_recent_session(&self, node_key: &NodeKey, key: &ScopedSessionKey) {
        if key.session_id.is_empty() {
            return;
        }
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            st.remove_recent_session(key, &rt.fast);
            if st.remove_held_seat(key) {
                st.sync_fast(&rt.fast);
            }
        }
    }

    pub(super) fn record_node_codex_recent_session(
        &self,
        node_key: &NodeKey,
        key: &ScopedSessionKey,
        held_until_ms: u64,
        now_ms: u64,
    ) {
        if key.session_id.is_empty() || held_until_ms <= now_ms {
            return;
        }
        if let Some(rt) = self.nodes.get(node_key) {
            rt.inner
                .lock()
                .record_codex_recent_session(key, held_until_ms, now_ms);
        }
    }

    pub(super) fn remove_node_codex_recent_session(
        &self,
        node_key: &NodeKey,
        key: &ScopedSessionKey,
    ) {
        if key.session_id.is_empty() {
            return;
        }
        if let Some(rt) = self.nodes.get(node_key) {
            rt.inner.lock().codex_recent_sessions.remove(key);
        }
    }

    pub(super) fn is_node_hard_exclude_unavailable(
        &self,
        node_key: &NodeKey,
        snap: Option<&IndexedSnapshot>,
        now_ms: u64,
    ) -> bool {
        let Some(rt) = self.nodes.get(node_key) else {
            return false;
        };
        let node_cfg = snap.and_then(|s| s.get_node(node_key));
        let st = rt.inner.lock();
        admission::is_node_state_permanently_or_auth_unavailable(&st, node_cfg, now_ms)
    }

    /// Whether the account behind `node_key` is invalid (deleted is handled by config eviction),
    /// i.e. whether L2 device stickiness may be dropped together with L1.
    fn node_account_invalid(&self, node_key: &NodeKey) -> bool {
        self.nodes
            .get(node_key)
            .is_some_and(|rt| admission::is_node_state_account_invalid(&rt.inner.lock()))
    }

    /// Unbind sticks on a node that just became hard-unavailable: L1 always, L2 only when the
    /// account is invalid (§12-3).
    pub(super) fn unbind_sticks_for_unavailable_node(
        &self,
        pool_filter: Option<&PoolId>,
        node_key: &NodeKey,
    ) {
        let scope = if self.node_account_invalid(node_key) {
            UnbindScope::SessionAndDevice
        } else {
            UnbindScope::SessionOnly
        };
        self.unbind_sticks_matching_with_watermark(
            pool_filter,
            node_key,
            scope,
            true,
            self.now_ms(),
        );
    }

    fn unbind_sticks_matching(&self, pool_filter: Option<&PoolId>, node_key: &NodeKey) {
        self.unbind_sticks_matching_with_watermark(
            pool_filter,
            node_key,
            UnbindScope::SessionAndDevice,
            true,
            self.now_ms(),
        );
    }

    pub(super) fn unbind_sticks_matching_with_watermark(
        &self,
        pool_filter: Option<&PoolId>,
        node_key: &NodeKey,
        scope: UnbindScope,
        record_watermark: bool,
        now: u64,
    ) {
        let mut bumped: BTreeMap<CompactString, StickyResetWatermarkDto> = BTreeMap::new();
        // 1. Clear stand-in references to `node_key` without disturbing healthy home pins.
        let stand_in_keys: Vec<ScopedSessionKey> = self
            .session_sticks
            .iter()
            .filter(|e| {
                let (k, v) = (e.key(), e.value());
                pool_filter.is_none_or(|p| *p == k.pool_id)
                    && v.pinned_node != *node_key
                    && (v.stand_in_node.as_ref() == Some(node_key)
                        || v.model_gate_hint.as_ref() == Some(node_key))
            })
            .map(|e| e.key().clone())
            .collect();
        for k in stand_in_keys {
            let mut cleared_dto = None;
            if let Some(mut entry) = self.session_sticks.get_mut(&k) {
                if entry.model_gate_hint.as_ref() == Some(node_key) {
                    entry.model_gate_hint = None;
                }
                if entry.stand_in_node.as_ref() == Some(node_key) {
                    entry.stand_in_node = None;
                    entry.stood_in = false;
                    entry.idle_since_ms = Some(0);
                    entry.held_until_ms = None;
                    cleared_dto = Some(entry.to_dto(&k));
                }
            }
            if let Some(dto) = cleared_dto {
                self.remove_node_recent_session(node_key, &k);
                self.delta_ring.record_sticky_upsert(dto);
            }
        }

        // 2. Evict all session sticks pinned to `node_key` (preserving `session_latest_stick`
        //    so the next turn still carries `prior_node_key` / monotonic `sticky_generation`
        //    and records why the conversation left this node in `affinity.notes`).
        let session_keys: Vec<ScopedSessionKey> = self
            .session_sticks
            .iter()
            .filter(|e| {
                let (k, v) = (e.key(), e.value());
                pool_filter.is_none_or(|p| *p == k.pool_id) && v.pinned_node == *node_key
            })
            .map(|e| e.key().clone())
            .collect();
        for k in session_keys {
            if let Some((removed_k, removed_v)) = self
                .session_sticks
                .remove_if(&k, |_, v| v.pinned_node == *node_key)
            {
                self.remove_node_held_seat(&removed_v.pinned_node, &removed_k);
                self.remove_node_recent_session(&removed_v.pinned_node, &removed_k);
                if let Some(sn) = removed_v.stand_in_node.as_ref() {
                    self.remove_node_recent_session(sn, &removed_k);
                }
                self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                    api_key_id: removed_k.api_key_id.clone(),
                    scope_kind: StickyScopeKind::Session,
                    pool_id: removed_k.pool_id.clone(),
                    model_family: removed_k.model_family,
                    identity_id: removed_k.session_id.clone(),
                });
                if record_watermark && !removed_k.session_id.is_empty() {
                    let scope_key =
                        CompactString::from(format!("session:{}", removed_k.session_id));
                    self.bump_reset_watermark(
                        &scope_key,
                        removed_v.generation.max(1),
                        now,
                        &mut bumped,
                    );
                }
            }
        }
        if !bumped.is_empty() {
            self.prune_reset_watermarks(now);
        }

        // 3. Evict all L2 machine sticks homed on `node_key` — only when the node is removed or
        //    its account is invalid; every other unbind leaves L2 to its own `expires_at_ms`.
        if scope == UnbindScope::SessionOnly {
            return;
        }
        let machine_keys: Vec<ScopedMachineKey> = self
            .machine_sticks
            .iter()
            .filter(|e| {
                let (k, v) = (e.key(), e.value());
                pool_filter.is_none_or(|p| *p == k.pool_id) && v.home_node == *node_key
            })
            .map(|e| e.key().clone())
            .collect();
        for k in machine_keys {
            if self
                .machine_sticks
                .remove_if(&k, |_, v| v.home_node == *node_key)
                .is_some()
            {
                self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                    api_key_id: CompactString::default(),
                    scope_kind: StickyScopeKind::Machine,
                    pool_id: k.pool_id,
                    model_family: k.model_family,
                    identity_id: k.machine_id,
                });
            }
        }
    }

    pub(super) fn unbind_all_sticks_for_node(&self, node_key: &NodeKey) {
        self.unbind_sticks_matching(None, node_key);
    }

    pub(super) fn unbind_pool_sticks_for_node(&self, pool_id: &PoolId, node_key: &NodeKey) {
        self.unbind_sticks_matching(Some(pool_id), node_key);
    }

    /// Voluntarily move a session off its L1 node (429-sink / standby migration, R7 sticky
    /// escape): release ONLY the L1 session stick and its held seat, and bump the session reset
    /// watermark so the next slot runs the full slot-switch sanitize. L2 machine sticks stay
    /// until they expire (R3).
    pub(super) fn release_l1_for_switch(
        &self,
        s_key: &ScopedSessionKey,
        node_key: &NodeKey,
        stick_generation: u64,
        now: u64,
    ) {
        self.unbind_session_stick_preserving_prior(s_key, node_key);
        self.remove_node_held_seat(node_key, s_key);
        if !s_key.session_id.is_empty() {
            let mut bumped = BTreeMap::new();
            let scope_key = CompactString::from(format!("session:{}", s_key.session_id));
            self.bump_reset_watermark(&scope_key, stick_generation.max(1), now, &mut bumped);
            self.prune_reset_watermarks(now);
        }
    }

    pub(super) fn unbind_session_stick_preserving_prior(
        &self,
        session_key: &ScopedSessionKey,
        node_key: &NodeKey,
    ) {
        if let Some((_, removed_v)) = self
            .session_sticks
            .remove_if(session_key, |_, v| v.pinned_node == *node_key)
        {
            self.remove_node_recent_session(node_key, session_key);
            if let Some(sn) = removed_v.stand_in_node.as_ref() {
                self.remove_node_recent_session(sn, session_key);
            }
            self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                api_key_id: session_key.api_key_id.clone(),
                scope_kind: StickyScopeKind::Session,
                pool_id: session_key.pool_id.clone(),
                model_family: session_key.model_family,
                identity_id: session_key.session_id.clone(),
            });
        }
    }

    fn unbind_session_stick_for_node(
        &self,
        session_key: &ScopedSessionKey,
        node_key: &NodeKey,
    ) -> u64 {
        if let Some((_, removed_v)) = self
            .session_sticks
            .remove_if(session_key, |_, v| v.pinned_node == *node_key)
        {
            // Preserve `session_latest_stick` (matching `unbind_sticks_matching`) so the replacement
            // attempt & subsequent turns still see `prior_node_key` and monotonic `sticky_generation`.
            self.remove_node_held_seat(node_key, session_key);
            self.remove_node_recent_session(node_key, session_key);
            if let Some(sn) = removed_v.stand_in_node.as_ref() {
                self.remove_node_recent_session(sn, session_key);
            }
            self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                api_key_id: session_key.api_key_id.clone(),
                scope_kind: StickyScopeKind::Session,
                pool_id: session_key.pool_id.clone(),
                model_family: session_key.model_family,
                identity_id: session_key.session_id.clone(),
            });
            removed_v.generation
        } else {
            self.remove_node_held_seat(node_key, session_key);
            0
        }
    }

    /// Slot switch after a node fault: release the L1 session pin (+ held seat) and bump the
    /// session reset watermark. L2 device stickiness stays until its own `expires_at_ms` (§12-3);
    /// only node removal or an invalid account clears it.
    pub(super) fn unbind_lease_sticks_on_fault(&self, lease: &ActiveLease, now: u64) {
        let removed_gen = self.unbind_session_stick_for_node(&lease.session_key, &lease.node_key);
        if !lease.session_key.session_id.is_empty() {
            let mut bumped = BTreeMap::new();
            let scope_key =
                CompactString::from(format!("session:{}", lease.session_key.session_id));
            let min_gen = removed_gen.max(lease.prior_generation).max(1);
            self.bump_reset_watermark(&scope_key, min_gen, now, &mut bumped);
            self.prune_reset_watermarks(now);
        }
    }

    /// O(1) prior session stick lookup (zero `session_sticks` full-table scan!).
    pub(super) fn resolve_prior_session_stick(
        &self,
        s_key: &ScopedSessionKey,
        origin_pool_id: &PoolId,
        now: u64,
    ) -> Option<(NodeKey, u64)> {
        if let Some(s) = affinity::get_live_session_stick(&self.session_sticks, s_key, now) {
            return Some((s.pinned_node, s.generation));
        }
        if *origin_pool_id != s_key.pool_id {
            let origin_key = ScopedSessionKey::for_api_key(
                origin_pool_id,
                s_key.model_family,
                &s_key.api_key_id,
                &s_key.session_id,
            );
            if let Some(s) =
                affinity::get_live_session_stick(&self.session_sticks, &origin_key, now)
            {
                return Some((s.pinned_node, s.generation));
            }
        }
        if s_key.session_id.is_empty() {
            return None;
        }
        let idx_key = (
            s_key.model_family,
            s_key.api_key_id.clone(),
            s_key.session_id.clone(),
        );
        if let Some(found) = self.session_latest_stick.get(&idx_key).and_then(|entry| {
            let v = entry.value();
            (now <= v.expires_at_ms).then(|| (v.node_key.clone(), v.generation))
        }) {
            return Some(found);
        }
        if !s_key.api_key_id.is_empty() {
            let legacy_idx = (
                s_key.model_family,
                CompactString::const_new(""),
                s_key.session_id.clone(),
            );
            return self
                .session_latest_stick
                .get(&legacy_idx)
                .and_then(|entry| {
                    let v = entry.value();
                    (now <= v.expires_at_ms).then(|| (v.node_key.clone(), v.generation))
                });
        }
        None
    }

    /// O(1) parent session node lookup (zero `session_sticks` full-table scan!).
    pub(super) fn resolve_parent_node_key(
        &self,
        parent_session_key: Option<&ScopedSessionKey>,
        origin_pool_id: &PoolId,
        now: u64,
    ) -> Option<NodeKey> {
        let pk = parent_session_key?;
        if let Some(s) = affinity::get_live_session_stick(&self.session_sticks, pk, now) {
            return Some(s.pinned_node);
        }
        if *origin_pool_id != pk.pool_id {
            let origin_pk = ScopedSessionKey::for_api_key(
                origin_pool_id,
                pk.model_family,
                &pk.api_key_id,
                &pk.session_id,
            );
            if let Some(s) = affinity::get_live_session_stick(&self.session_sticks, &origin_pk, now)
            {
                return Some(s.pinned_node);
            }
        }
        if pk.session_id.is_empty() {
            return None;
        }
        let idx_key = (
            pk.model_family,
            pk.api_key_id.clone(),
            pk.session_id.clone(),
        );
        if let Some(found) = self.session_latest_stick.get(&idx_key).and_then(|entry| {
            let v = entry.value();
            (now <= v.expires_at_ms).then(|| v.node_key.clone())
        }) {
            return Some(found);
        }
        if !pk.api_key_id.is_empty() {
            let legacy_idx = (
                pk.model_family,
                CompactString::const_new(""),
                pk.session_id.clone(),
            );
            return self
                .session_latest_stick
                .get(&legacy_idx)
                .and_then(|entry| {
                    let v = entry.value();
                    (now <= v.expires_at_ms).then(|| v.node_key.clone())
                });
        }
        None
    }

    /// Fast empty-map short-circuit avoids 4x `format!()` allocations on hot path!
    pub(super) fn max_reset_watermark(
        &self,
        s_key: &ScopedSessionKey,
        resolved_pool_id: &PoolId,
        node_key: &NodeKey,
        machine_id: Option<&str>,
        now: u64,
    ) -> u64 {
        if self.reset_watermarks.is_empty() {
            return 0;
        }
        let mut wm_max = 0u64;
        let check_key = |scope_key: &str, cur_max: &mut u64| {
            if let Some(entry) = self.reset_watermarks.get(scope_key) {
                let v = entry.value();
                if now.saturating_sub(v.updated_at_ms) <= RESET_WATERMARK_TTL_MS {
                    *cur_max = (*cur_max).max(v.reset_generation);
                }
            }
        };
        if !s_key.session_id.is_empty() {
            let sk = format!("session:{}", s_key.session_id);
            check_key(&sk, &mut wm_max);
        }
        if let Some(mid) = machine_id.filter(|m| !m.is_empty()) {
            let mk = format!("machine:{mid}");
            check_key(&mk, &mut wm_max);
        }
        if !node_key.is_empty() {
            let nk = format!("node:{node_key}");
            check_key(&nk, &mut wm_max);
        }
        if !resolved_pool_id.is_empty() {
            let pk = format!("pool:{resolved_pool_id}");
            check_key(&pk, &mut wm_max);
        }
        check_key("all", &mut wm_max);
        wm_max
    }

    pub(super) fn bump_reset_watermark(
        &self,
        scope_key: &CompactString,
        min_removed_gen: u64,
        now: u64,
        bumped: &mut BTreeMap<CompactString, StickyResetWatermarkDto>,
    ) {
        if scope_key.is_empty() {
            return;
        }
        if let Some(prev_in_call) = bumped.get_mut(scope_key) {
            let target = prev_in_call.reset_generation.max(min_removed_gen);
            if target > prev_in_call.reset_generation {
                prev_in_call.reset_generation = target;
                prev_in_call.updated_at_ms = now;
                if let Some(mut cur) = self.reset_watermarks.get_mut(scope_key) {
                    cur.reset_generation = cur.reset_generation.max(target);
                    cur.updated_at_ms = cur.updated_at_ms.max(now);
                }
                self.delta_ring.record_reset_watermark(prev_in_call.clone());
            }
            return;
        }
        let next_gen = self
            .reset_watermarks
            .get(scope_key)
            .map(|v| v.reset_generation)
            .unwrap_or(0)
            .saturating_add(1)
            .max(min_removed_gen);
        let dto = StickyResetWatermarkDto {
            scope_key: scope_key.clone(),
            reset_generation: next_gen,
            updated_at_ms: now,
        };
        self.reset_watermarks.insert(scope_key.clone(), dto.clone());
        self.delta_ring.record_reset_watermark(dto.clone());
        bumped.insert(scope_key.clone(), dto);
    }

    pub(super) fn prune_reset_watermarks(&self, now: u64) {
        if self.reset_watermarks.is_empty() {
            return;
        }
        self.reset_watermarks
            .retain(|_, v| now.saturating_sub(v.updated_at_ms) <= RESET_WATERMARK_TTL_MS);
        let len = self.reset_watermarks.len();
        if len > RESET_WATERMARK_MAX_ENTRIES {
            let mut entries: Vec<(CompactString, u64)> = self
                .reset_watermarks
                .iter()
                .map(|e| (e.key().clone(), e.value().updated_at_ms))
                .collect();
            entries.sort_by_key(|(_, ts)| *ts);
            let remove_count = len.saturating_sub(RESET_WATERMARK_MAX_ENTRIES);
            for (k, _) in entries.into_iter().take(remove_count) {
                self.reset_watermarks.remove(&k);
            }
        }
    }

    /// `GET /internal/v1/sticky`
    pub fn query_sticky(&self, q: &StickyQuery) -> StickyListResponse {
        let now = self.now_ms();
        let mut out: Vec<StickyBindingDto> = Vec::new();
        let limit = q.limit.unwrap_or(500);

        let want_session = q.scope_kind.is_none() || q.scope_kind == Some(StickyScopeKind::Session);
        let want_machine = q.scope_kind.is_none() || q.scope_kind == Some(StickyScopeKind::Machine);

        if want_session {
            for entry in self.session_sticks.iter() {
                if out.len() >= limit {
                    break;
                }
                let (k, v) = (entry.key(), entry.value());
                if now > v.expires_at_ms {
                    continue;
                }
                if q.pool_id.as_ref().is_some_and(|p| *p != k.pool_id) {
                    continue;
                }
                if q.model_family.is_some_and(|mf| mf != k.model_family) {
                    continue;
                }
                if q.session_id.as_ref().is_some_and(|s| *s != k.session_id) {
                    continue;
                }
                if q.machine_id
                    .as_ref()
                    .is_some_and(|m| v.machine_id.as_ref() != Some(m))
                {
                    continue;
                }
                if q.node_key.as_ref().is_some_and(|n| *n != v.pinned_node) {
                    continue;
                }
                out.push(v.to_dto(k));
            }
        }

        if want_machine {
            for entry in self.machine_sticks.iter() {
                if out.len() >= limit {
                    break;
                }
                let (k, v) = (entry.key(), entry.value());
                if now > v.expires_at_ms {
                    continue;
                }
                if q.pool_id.as_ref().is_some_and(|p| *p != k.pool_id) {
                    continue;
                }
                if q.model_family.is_some_and(|mf| mf != k.model_family) {
                    continue;
                }
                if q.machine_id.as_ref().is_some_and(|m| *m != k.machine_id) {
                    continue;
                }
                if q.session_id.is_some() {
                    continue;
                }
                if q.node_key.as_ref().is_some_and(|n| *n != v.home_node) {
                    continue;
                }
                out.push(v.to_dto(k));
            }
        }

        let total = out.len();
        StickyListResponse {
            ok: true,
            bindings: out,
            total,
        }
    }

    /// `DELETE /internal/v1/sticky`
    pub fn delete_sticky(&self, q: &StickyQuery) -> StickyDeleteResponse {
        let now = self.now_ms();
        let mut deleted = 0usize;
        let record_reset = q.should_record_reset();
        let mut bumped: BTreeMap<CompactString, StickyResetWatermarkDto> = BTreeMap::new();
        let mut max_removed_gen: u64 = 0;

        let want_session = q.scope_kind.is_none() || q.scope_kind == Some(StickyScopeKind::Session);
        let want_machine = q.scope_kind.is_none() || q.scope_kind == Some(StickyScopeKind::Machine);

        if want_session {
            let keys: Vec<ScopedSessionKey> = self
                .session_sticks
                .iter()
                .filter(|e| {
                    let (k, v) = (e.key(), e.value());
                    q.pool_id.as_ref().is_none_or(|p| *p == k.pool_id)
                        && q.model_family.is_none_or(|mf| mf == k.model_family)
                        && q.session_id.as_ref().is_none_or(|s| *s == k.session_id)
                        && q.machine_id
                            .as_ref()
                            .is_none_or(|m| v.machine_id.as_ref() == Some(m))
                        && q.node_key.as_ref().is_none_or(|n| *n == v.pinned_node)
                })
                .map(|e| e.key().clone())
                .collect();

            for k in keys {
                if let Some((removed_k, removed_v)) = self.session_sticks.remove(&k) {
                    deleted += 1;
                    max_removed_gen = max_removed_gen.max(removed_v.generation);
                    let idx_key = (
                        removed_k.model_family,
                        removed_k.api_key_id.clone(),
                        removed_k.session_id.clone(),
                    );
                    self.session_latest_stick
                        .remove_if(&idx_key, |_, v| v.pool_id == removed_k.pool_id);
                    self.remove_node_recent_session(&removed_v.pinned_node, &removed_k);
                    if let Some(sn) = removed_v.stand_in_node.as_ref() {
                        self.remove_node_recent_session(sn, &removed_k);
                    }
                    self.session_escape_cooldowns.remove(&removed_k);
                    self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                        api_key_id: removed_k.api_key_id.clone(),
                        scope_kind: StickyScopeKind::Session,
                        pool_id: removed_k.pool_id,
                        model_family: removed_k.model_family,
                        identity_id: removed_k.session_id.clone(),
                    });
                    if record_reset && !removed_k.session_id.is_empty() {
                        let scope_key =
                            CompactString::from(format!("session:{}", removed_k.session_id));
                        self.bump_reset_watermark(
                            &scope_key,
                            removed_v.generation,
                            now,
                            &mut bumped,
                        );
                    }
                }
            }
            if q.pool_id.is_none() && q.model_family.is_none() && q.machine_id.is_none() {
                if let Some(nk) = q.node_key.as_ref().filter(|n| !n.is_empty()) {
                    if let Some(rt) = self.nodes.get(nk) {
                        let mut st = rt.inner.lock();
                        if let Some(sid) = q.session_id.as_deref().filter(|s| !s.is_empty()) {
                            st.remove_codex_recent_session(sid);
                        } else {
                            st.clear_codex_recent_sessions();
                        }
                    }
                } else if let Some(sid) = q.session_id.as_deref().filter(|s| !s.is_empty()) {
                    for rt in self.nodes.iter() {
                        rt.value().inner.lock().remove_codex_recent_session(sid);
                    }
                }
            }

            if record_reset {
                if let Some(sid) = q.session_id.as_deref().filter(|s| !s.is_empty()) {
                    let scope_key = CompactString::from(format!("session:{sid}"));
                    self.bump_reset_watermark(&scope_key, max_removed_gen, now, &mut bumped);
                } else if let Some(mid) = q.machine_id.as_deref().filter(|m| !m.is_empty()) {
                    let scope_key = CompactString::from(format!("machine:{mid}"));
                    self.bump_reset_watermark(&scope_key, max_removed_gen, now, &mut bumped);
                } else if let Some(nk) = q.node_key.as_ref().filter(|n| !n.is_empty()) {
                    let scope_key = CompactString::from(format!("node:{nk}"));
                    self.bump_reset_watermark(&scope_key, max_removed_gen, now, &mut bumped);
                } else if let Some(pid) = q.pool_id.as_ref().filter(|p| !p.is_empty()) {
                    let scope_key = CompactString::from(format!("pool:{pid}"));
                    self.bump_reset_watermark(&scope_key, max_removed_gen, now, &mut bumped);
                } else if q.model_family.is_none() {
                    self.bump_reset_watermark(
                        &CompactString::const_new("all"),
                        max_removed_gen,
                        now,
                        &mut bumped,
                    );
                }
                if !bumped.is_empty() {
                    self.prune_reset_watermarks(now);
                }
            }
        }

        if want_machine && q.session_id.is_none() {
            let keys: Vec<ScopedMachineKey> = self
                .machine_sticks
                .iter()
                .filter(|e| {
                    let (k, v) = (e.key(), e.value());
                    q.pool_id.as_ref().is_none_or(|p| *p == k.pool_id)
                        && q.model_family.is_none_or(|mf| mf == k.model_family)
                        && q.machine_id.as_ref().is_none_or(|m| *m == k.machine_id)
                        && q.node_key.as_ref().is_none_or(|n| *n == v.home_node)
                })
                .map(|e| e.key().clone())
                .collect();

            for k in keys {
                if self.machine_sticks.remove(&k).is_some() {
                    deleted += 1;
                    self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                        api_key_id: CompactString::default(),
                        scope_kind: StickyScopeKind::Machine,
                        pool_id: k.pool_id,
                        model_family: k.model_family,
                        identity_id: k.machine_id,
                    });
                }
            }
        }

        let reset_watermarks: Vec<StickyResetWatermarkDto> = bumped.into_values().collect();
        if deleted > 0 || !reset_watermarks.is_empty() {
            self.persistence_wake.notify_one();
        }
        StickyDeleteResponse {
            ok: true,
            deleted,
            reset_watermarks,
        }
    }
}
