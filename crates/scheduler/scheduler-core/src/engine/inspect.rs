use super::SchedulerEngine;
use crate::admission;
use crate::node_state::TransientBanHold;
use compact_str::CompactString;

impl SchedulerEngine {
    /// A failed promotion read needs one full seed on the next healthy tick,
    /// even if the slot configuration and the telemetry diff are unchanged.
    pub fn set_codex_seed_pending(&self, key: &str, pending: bool) -> bool {
        self.nodes
            .get(key)
            .is_some_and(|rt| std::mem::replace(&mut rt.inner.lock().codex_seed_pending, pending))
    }

    /// Whether `node_key` is present in the current config snapshot. Telemetry for an
    /// unknown node is dropped by the scheduler anyway; the check lets callers bail out
    /// before pushing a fact onto a node the account no longer backs.
    pub fn node_configured(&self, node_key: &str) -> bool {
        self.config.load().get_node(node_key).is_some()
    }

    /// Actual 5h / 7d observations for the current credential, in window order.
    pub fn node_quota_samples(
        &self,
        node_key: &str,
        account: &str,
    ) -> [Option<crate::node_state::QuotaSample>; 2] {
        let Some(rt) = self.nodes.get(node_key) else {
            return [None; 2];
        };
        let st = rt.inner.lock();
        if st.quota_sample_account.as_deref() != Some(account) {
            return [None; 2];
        }
        st.quota_samples
    }

    pub fn codex_panel_samples(
        &self,
        key: &str,
        grant: &scheduler_proto::CodexGrant,
    ) -> [crate::node_state::CodexPanelSample; 2] {
        use crate::node_state::CodexPanelSample;
        let Some(rt) = self.nodes.get(key) else {
            return Default::default();
        };
        let st = rt.inner.lock();
        let Some(owner) = st.codex_grant.as_ref().and_then(|g| g.resolve(key, grant)) else {
            return Default::default();
        };
        if st.quota_sample_account.as_ref() != Some(&owner.account_key) {
            return Default::default();
        }
        let resets = [st.quota_reset_5h_at_ms, st.quota_reset_7d_at_ms];
        let used = [st.quota_util_5h_pct, st.quota_util_7d_pct];
        let pending = |index| {
            matches!(
                st.quota_reading_origin[index],
                scheduler_proto::codex_quota::QuotaOrigin::Local(_)
            )
        };
        std::array::from_fn(|i| CodexPanelSample {
            // A promotion can replace a passive reading without adding a new traffic sample.
            used: st.quota_reading_sampled_ms[i]
                .filter(|_| i != 0 || !st.codex_5h_absent)
                .map(|at| (used[i], at)),
            reset: resets[i].zip(st.quota_reading_sampled_ms[i + 3]),
            used_pending: pending(i),
            reset_pending: pending(i + 3),
        })
    }

    /// The node's passive Codex frame counter and per-field reading origins. Read right after a
    /// frame was applied (under the caller's per-slot ordering lock), they name the fields that
    /// frame installed: those whose origin is `Local` above the counter read before it.
    pub fn codex_quota_origins(
        &self,
        node_key: &str,
    ) -> (u64, [scheduler_proto::codex_quota::QuotaOrigin; 5]) {
        self.nodes.get(node_key).map_or(Default::default(), |rt| {
            let st = rt.inner.lock();
            (st.quota_passive_gen, st.quota_reading_origin)
        })
    }

    /// The write-behind committed, at row revision `rev`, the `applied` fields of an event whose
    /// fields came from the node's passive frames `gens` (`0` = not from a frame of this node).
    /// A field the node still holds from exactly that frame is now the committed row value: a
    /// seed of the same or a newer revision may replace it on a tie (#4680 review P1-2). A later
    /// frame keeps its own protection.
    pub fn ack_codex_passive(
        &self,
        node_key: &str,
        grant: &scheduler_proto::CodexGrant,
        gens: [u64; 5],
        applied: [bool; 5],
        rev: Option<u64>,
    ) {
        use scheduler_proto::codex_quota::QuotaOrigin;
        let Some(rt) = self.nodes.get(node_key) else {
            return;
        };
        let mut st = rt.inner.lock();
        if !st
            .codex_grant
            .as_ref()
            .is_some_and(|current| current.resolve(node_key, grant).is_some())
        {
            return;
        }
        for (i, origin) in st.quota_reading_origin.iter_mut().enumerate() {
            if applied[i] && gens[i] > 0 && *origin == QuotaOrigin::Local(gens[i]) {
                *origin = rev.map_or(QuotaOrigin::Copy, QuotaOrigin::Row);
            }
        }
    }

    /// Helper for tests & observability to inspect current in-flight count on a node.
    pub fn node_inflight(&self, node_key: &str) -> u32 {
        self.nodes
            .get(node_key)
            .map(|rt| rt.inner.lock().in_flight)
            .unwrap_or(0)
    }

    /// Lock-free / cold-aware lookup of a node's live `quota_reset_7d_at_ms` (when `> 0`).
    pub fn node_live_quota_reset_7d_at_ms(&self, node_key: &str) -> Option<u64> {
        self.nodes
            .get(node_key)
            .and_then(|rt| rt.live_quota_reset_7d_at_ms())
    }

    pub fn codex_degraded(&self, node_key: &str) -> bool {
        self.nodes
            .get(node_key)
            .is_some_and(|rt| rt.inner.lock().codex_degraded())
    }

    /// Read-only `(used, pending)` daily new-session counts for panel observability.
    pub fn daily_session_counts(
        &self,
        account_key: &str,
        node_key: &str,
        reset_tz: &str,
        now_ms: u64,
    ) -> (u32, u32) {
        let node_used = self
            .nodes
            .get(node_key)
            .map(|rt| rt.inner.lock().daily_sessions_used)
            .unwrap_or(0);
        self.daily_ledger
            .usage_counts(account_key, node_used, reset_tz, now_ms)
    }

    /// Read-only `(used, pending)` daily image generation counts for observability and tests.
    pub fn daily_image_counts(&self, account_key: &str, reset_tz: &str, now_ms: u64) -> (u32, u32) {
        self.daily_image_ledger
            .usage_counts(account_key, reset_tz, now_ms)
    }

    /// `(rolling-hour new sessions incl. pending, ms when the oldest one ages out)`.
    pub fn hourly_session_counts(&self, account_key: &str, now_ms: u64) -> (u32, u64) {
        (
            self.daily_ledger.hourly_used(account_key, now_ms),
            self.daily_ledger
                .next_hourly_release_ms(account_key, now_ms),
        )
    }

    /// Helper for tests & observability to inspect current active sessions on a node.
    pub fn node_active_sessions(&self, node_key: &str) -> usize {
        self.nodes
            .get(node_key)
            .map(|rt| rt.inner.lock().active_sessions.len())
            .unwrap_or(0)
    }

    /// Helper for tests & observability to inspect how many active sessions on a node carry a machine id.
    pub fn node_active_session_machines(&self, node_key: &str) -> usize {
        self.nodes
            .get(node_key)
            .map(|rt| rt.inner.lock().active_session_machines.len())
            .unwrap_or(0)
    }

    /// Effective cooldown for the released attempt, including shared quota buckets.
    pub fn attempt_cooldown_until(
        &self,
        node_key: &str,
        model: &str,
        model_group: Option<&str>,
        quota_group: Option<&str>,
    ) -> Option<u64> {
        let now = self.now_ms();
        let rt = self.nodes.get(node_key)?;
        let st = rt.inner.lock();
        let model_until = admission::active_model_cooldown(
            &st,
            &CompactString::from(model),
            model_group,
            quota_group,
            now,
        )
        .map_or(0, |cd| cd.until_ms);
        let group_keys = admission::applicable_gemini_group_keys(model_group, quota_group);
        let group_until = group_keys
            .iter()
            .filter_map(|&gk| st.model_group_cooldowns.get(gk))
            .map(|mc| mc.until_ms)
            .max()
            .unwrap_or(0);
        let gemini_health_until = st
            .gemini_health
            .as_ref()
            .map(|health| {
                health
                    .groups
                    .iter()
                    .filter(|f| match &f.scope {
                        credential_health::Scope::QuotaGroup(group) => {
                            group_keys.contains(&group.as_str())
                        }
                        credential_health::Scope::Model(m) => model == m,
                        credential_health::Scope::Account => false,
                    })
                    .filter_map(|f| match f.recovery {
                        credential_health::Recovery::Probe { next_probe_at_ms } => {
                            Some(next_probe_at_ms)
                        }
                        _ => None,
                    })
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        let until = st
            .node_cooldown_until_ms
            .max(model_until)
            .max(group_until)
            .max(gemini_health_until);
        (until > now).then_some(until)
    }

    /// Helper for tests to inspect whether a node is currently in cooldown or sunk.
    pub fn node_health_snapshot(&self, node_key: &str) -> (u64, u64, bool, u32) {
        self.nodes
            .get(node_key)
            .map(|rt| {
                let st = rt.inner.lock();
                (
                    st.node_cooldown_until_ms,
                    st.sink_seq,
                    st.permanent_unschedulable,
                    st.consecutive_failures,
                )
            })
            .unwrap_or((0, 0, false, 0))
    }

    /// Helper for tests: consecutive anti-avalanche soft sinks of a node (429/529 downgraded to
    /// sink-only because the node was the last dispatchable one in its pool).
    pub fn anti_avalanche_soft_sinks(&self, node_key: &str) -> u32 {
        self.nodes
            .get(node_key)
            .map(|rt| rt.inner.lock().anti_avalanche_soft_sinks)
            .unwrap_or(0)
    }

    /// Helper for tests: `until_ms` of a node/model cooldown entry (`0` = no entry).
    pub fn model_cooldown_until_ms(&self, node_key: &str, model: &str) -> u64 {
        self.nodes
            .get(node_key)
            .and_then(|rt| {
                let st = rt.inner.lock();
                st.model_cooldowns.get(model).map(|mc| mc.until_ms)
            })
            .unwrap_or(0)
    }

    /// Helper for tests: `(transient_ban_until_ms, cause, hold)` of a node (R1/R2).
    pub fn transient_ban_snapshot(
        &self,
        node_key: &str,
    ) -> (
        u64,
        Option<scheduler_proto::TransientBanCause>,
        Option<TransientBanHold>,
    ) {
        self.nodes
            .get(node_key)
            .map(|rt| {
                let st = rt.inner.lock();
                (
                    st.transient_ban_until_ms,
                    st.transient_ban_cause,
                    st.transient_ban_hold.clone(),
                )
            })
            .unwrap_or((0, None, None))
    }

    /// Helper for tests to check poison tracker entry count.
    pub fn poison_tracker_len(&self) -> usize {
        self.poison_tracker.len()
    }
}
