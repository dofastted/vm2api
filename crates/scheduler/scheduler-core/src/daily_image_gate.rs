//! Lock order: account mutexes are leaves (read under `NodeMutable`; take no other lock while held).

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

#[derive(Debug, Default)]
pub struct DailyImageLedger {
    accounts: DashMap<CompactString, Mutex<AccountDailyImageState>>,
}

impl DailyImageLedger {
    pub fn new() -> Self {
        Self::default()
    }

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

    pub fn effective_used(&self, account_key: &str, reset_tz: &str, now_ms: u64) -> u32 {
        let bucket = day_bucket_id(now_ms, reset_tz);
        let Some(entry) = self.accounts.get(account_key) else {
            return 0;
        };
        let mut st = entry.lock();
        st.ensure_day(bucket);
        st.effective_used()
    }

    pub fn usage_counts(&self, account_key: &str, reset_tz: &str, now_ms: u64) -> (u32, u32) {
        let bucket = day_bucket_id(now_ms, reset_tz);
        let Some(entry) = self.accounts.get(account_key) else {
            return (0, 0);
        };
        let mut st = entry.lock();
        st.ensure_day(bucket);
        let used = st.effective_used();
        let pending = st.pending_sum();
        (used, pending)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn is_available(
        &self,
        account_key: &str,
        limit: u32,
        requested_images: u32,
        exempt: bool,
        reset_tz: &str,
        now_ms: u64,
    ) -> bool {
        if limit == 0 || exempt || requested_images == 0 {
            return true;
        }
        let used = self.effective_used(account_key, reset_tz, now_ms);
        used.saturating_add(requested_images) <= limit
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_reserve(
        &self,
        account_key: &CompactString,
        limit: u32,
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
        let current = st.effective_used();
        if current.saturating_add(requested_images) > limit {
            return false;
        }
        st.pending_leases.insert(lease_id.clone(), requested_images);
        true
    }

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

        ledger.sync_telemetry(&acc, 3, "UTC", now);
        assert_eq!(ledger.effective_used(&acc, "UTC", now), 3);

        assert!(ledger.try_reserve(&acc, 5, &l1, 2, false, "UTC", now));
        assert_eq!(ledger.effective_used(&acc, "UTC", now), 5);
        assert!(!ledger.try_reserve(&acc, 5, &l2, 1, false, "UTC", now));

        assert_eq!(ledger.commit(&acc, &l1, Some(1), "UTC", now), 1);
        assert_eq!(ledger.effective_used(&acc, "UTC", now), 4);

        ledger.sync_telemetry(&acc, 3, "UTC", now);
        assert_eq!(ledger.effective_used(&acc, "UTC", now), 4);

        assert!(ledger.try_reserve(&acc, 5, &l2, 1, false, "UTC", now));
        assert_eq!(ledger.effective_used(&acc, "UTC", now), 5);
        ledger.rollback(&acc, &l2);
        assert_eq!(ledger.effective_used(&acc, "UTC", now), 4);

        assert!(ledger.try_reserve(&acc, 5, &l3, 1, false, "UTC", now));
        assert_eq!(ledger.commit(&acc, &l3, Some(0), "UTC", now), 0);
        assert_eq!(ledger.effective_used(&acc, "UTC", now), 4);

        let next_day = now + 86_400_000;
        assert_eq!(ledger.effective_used(&acc, "UTC", next_day), 0);
    }
}
