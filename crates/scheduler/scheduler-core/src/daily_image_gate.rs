//! Native atomic daily image generation quota gate for Codex accounts.
//!
//! Enforces per-account (or per-slot fallback) daily image caps configured via
//! `codex.quota.daily_image_limit` and per-slot `quota_override.daily_image_limit`.
//!
//! Only requests with `AcquireRequest::requested_image_count > 0` consult this ledger;
//! regular text/code traffic is completely unaffected even when an account's daily image
//! budget is exhausted.
//!
//! Lock order: `DailyImageLedger` account mutexes are NEVER nested under `NodeMutable`,
//! `DailySessionLedger`, `AccountConcurrency`, `PoolAdmissionQueue`, or `SessionGate`.

use crate::daily_gate::{DailySessionLedger, day_bucket_id};
use compact_str::CompactString;
use dashmap::DashMap;
use parking_lot::Mutex;
use scheduler_proto::{BackendNodeConfig, CodexQuotaPolicy, LeaseId, NodeQuotaOverride, NodeType};
use std::collections::HashMap;

#[derive(Debug, Default)]
struct AccountDailyImageState {
    day_bucket: u64,
    telemetry_baseline: u32,
    committed_images: u32,
    pending_leases: HashMap<LeaseId, u32>,
}

impl AccountDailyImageState {
    fn ensure_day(&mut self, bucket: u64) {
        if self.day_bucket != bucket {
            self.day_bucket = bucket;
            self.telemetry_baseline = 0;
            self.committed_images = 0;
            // Keep live in-flight pending leases across midnight rollover.
        }
    }

    fn pending_sum(&self) -> u32 {
        self.pending_leases
            .values()
            .copied()
            .fold(0u32, u32::saturating_add)
    }

    fn effective_used(&self) -> u32 {
        self.telemetry_baseline
            .max(self.committed_images)
            .saturating_add(self.pending_sum())
    }
}

/// Thread-safe per-account atomic daily image generation ledger.
#[derive(Debug, Default)]
pub struct DailyImageLedger {
    accounts: DashMap<CompactString, Mutex<AccountDailyImageState>>,
}

impl DailyImageLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolve effective daily image limit (`0` = disabled / unlimited) for a node.
    ///
    /// Per-slot `quota_override.daily_image_limit` supports 3-way semantics:
    /// - `None` (omitted / null): inherit `codex_quota.daily_image_limit`
    /// - `Some(0)`: explicitly unlimited on this slot
    /// - `Some(n)`: cap at `n` images per day
    pub fn resolve_limit(
        codex_quota: &CodexQuotaPolicy,
        node: &BackendNodeConfig,
        effective_override: Option<&NodeQuotaOverride>,
    ) -> u32 {
        if node.node_type != NodeType::CodexVm {
            return 0;
        }
        if let Some(ov) = effective_override
            && let Some(lim) = ov.daily_image_limit
        {
            return lim;
        }
        codex_quota.daily_image_limit
    }

    pub fn account_key(node: &BackendNodeConfig) -> CompactString {
        DailySessionLedger::account_key(node)
    }

    pub fn sync_telemetry(
        &self,
        account_key: &CompactString,
        used: u32,
        reset_tz: &str,
        now_ms: u64,
    ) {
        let bucket = day_bucket_id(now_ms, reset_tz);
        let entry = self
            .accounts
            .entry(account_key.clone())
            .or_insert_with(|| Mutex::new(AccountDailyImageState::default()));
        let mut st = entry.lock();
        st.ensure_day(bucket);
        st.telemetry_baseline = used;
    }

    pub fn effective_used(
        &self,
        account_key: &str,
        node_telemetry_used: u32,
        reset_tz: &str,
        now_ms: u64,
    ) -> u32 {
        let bucket = day_bucket_id(now_ms, reset_tz);
        let Some(entry) = self.accounts.get(account_key) else {
            return node_telemetry_used;
        };
        let mut st = entry.lock();
        st.ensure_day(bucket);
        st.effective_used().max(node_telemetry_used)
    }

    pub fn usage_counts(
        &self,
        account_key: &str,
        node_telemetry_used: u32,
        reset_tz: &str,
        now_ms: u64,
    ) -> (u32, u32) {
        let bucket = day_bucket_id(now_ms, reset_tz);
        let Some(entry) = self.accounts.get(account_key) else {
            return (node_telemetry_used, 0);
        };
        let mut st = entry.lock();
        st.ensure_day(bucket);
        let used = st.effective_used().max(node_telemetry_used);
        let pending = st.pending_sum();
        (used, pending)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn is_available(
        &self,
        account_key: &str,
        limit: u32,
        node_telemetry_used: u32,
        requested_images: u32,
        exempt: bool,
        reset_tz: &str,
        now_ms: u64,
    ) -> bool {
        if limit == 0 || exempt || requested_images == 0 {
            return true;
        }
        let used = self.effective_used(account_key, node_telemetry_used, reset_tz, now_ms);
        used.saturating_add(requested_images) <= limit
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_reserve(
        &self,
        account_key: &CompactString,
        limit: u32,
        node_telemetry_used: u32,
        lease_id: &LeaseId,
        requested_images: u32,
        exempt: bool,
        reset_tz: &str,
        now_ms: u64,
    ) -> bool {
        if limit == 0 || exempt || requested_images == 0 {
            return true;
        }
        let bucket = day_bucket_id(now_ms, reset_tz);
        let entry = self
            .accounts
            .entry(account_key.clone())
            .or_insert_with(|| Mutex::new(AccountDailyImageState::default()));
        let mut st = entry.lock();
        st.ensure_day(bucket);
        let current = st.effective_used().max(node_telemetry_used);
        if current.saturating_add(requested_images) > limit {
            return false;
        }
        st.pending_leases.insert(lease_id.clone(), requested_images);
        true
    }

    /// Commit a reserved image lease.
    ///
    /// When `actual_images` is `Some(0)`, the pending reservation is released without
    /// incrementing the committed counter (e.g. upstream rejected the prompt with HTTP 400
    /// and produced no image). When `actual_images` is `None`, the reserved count is charged.
    pub fn commit(
        &self,
        account_key: &str,
        lease_id: &LeaseId,
        actual_images: Option<u32>,
        reset_tz: &str,
        now_ms: u64,
    ) -> u32 {
        let Some(entry) = self.accounts.get(account_key) else {
            return 0;
        };
        let bucket = day_bucket_id(now_ms, reset_tz);
        let mut st = entry.lock();
        st.ensure_day(bucket);
        let Some(reserved) = st.pending_leases.remove(lease_id) else {
            return 0;
        };
        let charged = actual_images.unwrap_or(reserved);
        if charged > 0 {
            st.committed_images = st
                .committed_images
                .max(st.telemetry_baseline)
                .saturating_add(charged);
        }
        charged
    }

    pub fn rollback(&self, account_key: &str, lease_id: &LeaseId) {
        if let Some(entry) = self.accounts.get(account_key) {
            entry.lock().pending_leases.remove(lease_id);
        }
    }

    pub fn prune_expired(&self, now_ms: u64, reset_tz: &str) {
        let bucket = day_bucket_id(now_ms, reset_tz);
        self.accounts.retain(|_, v| {
            let st = v.lock();
            st.day_bucket == bucket || !st.pending_leases.is_empty()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_commit_rollback_and_restart_hydration() {
        let ledger = DailyImageLedger::new();
        let acc = CompactString::const_new("openai:acct1");
        let l1 = LeaseId::from("ls-1");
        let l2 = LeaseId::from("ls-2");
        let l3 = LeaseId::from("ls-3");
        let now = 1_770_000_000_000u64;

        // Hydrate baseline from DB after restart (3 already generated today).
        ledger.sync_telemetry(&acc, 3, "UTC", now);
        assert_eq!(ledger.effective_used(&acc, 0, "UTC", now), 3);

        // Limit 5: reserving 2 images fits (3 + 2 <= 5).
        assert!(ledger.try_reserve(&acc, 5, 0, &l1, 2, false, "UTC", now));
        assert_eq!(ledger.effective_used(&acc, 0, "UTC", now), 5);
        // Another image cannot fit while l1 is in flight.
        assert!(!ledger.try_reserve(&acc, 5, 0, &l2, 1, false, "UTC", now));

        // Commit l1 with actual=1 (e.g. only 1 image produced) -> effective_used becomes 4 (3 + 1)!
        assert_eq!(ledger.commit(&acc, &l1, Some(1), "UTC", now), 1);
        assert_eq!(ledger.effective_used(&acc, 0, "UTC", now), 4);

        // Stale telemetry (still 3) must NOT lower live committed count (4).
        ledger.sync_telemetry(&acc, 3, "UTC", now);
        assert_eq!(ledger.effective_used(&acc, 0, "UTC", now), 4);

        // Now 1 more image fits; rolling back restores capacity to 4.
        assert!(ledger.try_reserve(&acc, 5, 0, &l2, 1, false, "UTC", now));
        assert_eq!(ledger.effective_used(&acc, 0, "UTC", now), 5);
        ledger.rollback(&acc, &l2);
        assert_eq!(ledger.effective_used(&acc, 0, "UTC", now), 4);

        // Commit with Some(0) (e.g. upstream 400 with 0 images generated) charges 0.
        assert!(ledger.try_reserve(&acc, 5, 0, &l3, 1, false, "UTC", now));
        assert_eq!(ledger.commit(&acc, &l3, Some(0), "UTC", now), 0);
        assert_eq!(ledger.effective_used(&acc, 0, "UTC", now), 4);

        // Next UTC day resets budget to 0.
        let next_day = now + 86_400_000;
        assert_eq!(ledger.effective_used(&acc, 0, "UTC", next_day), 0);
    }
}
