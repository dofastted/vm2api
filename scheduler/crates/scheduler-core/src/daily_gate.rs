//! Native atomic daily new-session creation gate (Anthropic-first).
//!
//! Eliminates Node's 16x post-acquire `#guardDailySessionLease` abort-and-retry loop
//! by checking and reserving daily session slots atomically inside Rust `SchedulerEngine`.

use compact_str::CompactString;
use dashmap::DashMap;
use parking_lot::Mutex;
use scheduler_proto::{
    AnthropicQuotaPolicy, BackendNodeConfig, LeaseId, NodeQuotaOverride, NodeType,
};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Default)]
struct AccountDailyState {
    day_bucket: u64,
    telemetry_baseline: u32,
    committed_sessions: HashSet<CompactString>,
    pending_leases: HashMap<LeaseId, CompactString>,
}

impl AccountDailyState {
    fn ensure_day(&mut self, bucket: u64) {
        if self.day_bucket != bucket {
            self.day_bucket = bucket;
            self.telemetry_baseline = 0;
            self.committed_sessions.clear();
            // Keep live in-flight pending leases across midnight rollover.
        }
    }

    fn effective_used(&self) -> u32 {
        let base = self
            .telemetry_baseline
            .max(self.committed_sessions.len() as u32);
        let mut pending_distinct: HashSet<&str> = HashSet::new();
        for sid in self.pending_leases.values() {
            if !self.committed_sessions.contains(sid) {
                pending_distinct.insert(sid.as_str());
            }
        }
        base.saturating_add(pending_distinct.len() as u32)
    }

    fn is_session_known(&self, session_id: &str) -> bool {
        self.committed_sessions.contains(session_id)
            || self
                .pending_leases
                .values()
                .any(|sid| sid.as_str() == session_id)
    }
}

/// Thread-safe per-account atomic daily session ledger.
#[derive(Debug, Default)]
pub struct DailySessionLedger {
    accounts: DashMap<CompactString, Mutex<AccountDailyState>>,
}

impl DailySessionLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolve effective daily session limit (`0` = disabled / unlimited) for a node.
    pub fn resolve_limit(
        policy: Option<&AnthropicQuotaPolicy>,
        node: &BackendNodeConfig,
        effective_plan_tier: Option<&str>,
        effective_override: Option<&NodeQuotaOverride>,
    ) -> u32 {
        if node.node_type != NodeType::ClaudeVm {
            return 0;
        }
        let Some(pol) = policy else {
            return 0;
        };
        let gate = &pol.quota.daily_session_gate;
        if !gate.enabled {
            return 0;
        }
        if let Some(ov) = effective_override {
            if let Some(lim) = ov.daily_session_limit {
                return lim;
            }
        }
        let tier_key = AnthropicQuotaPolicy::resolve_daily_session_tier(effective_plan_tier);
        gate.tier_limits.get(tier_key).copied().unwrap_or(0)
    }

    pub fn account_key(node: &BackendNodeConfig) -> CompactString {
        node.account_session_key
            .as_ref()
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| node.node_key.clone())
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
            .or_insert_with(|| Mutex::new(AccountDailyState::default()));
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

    #[allow(clippy::too_many_arguments)]
    pub fn is_available(
        &self,
        account_key: &str,
        limit: u32,
        node_telemetry_used: u32,
        session_id: Option<&str>,
        exempt: bool,
        reset_tz: &str,
        now_ms: u64,
    ) -> bool {
        if limit == 0 || exempt {
            return true;
        }
        let bucket = day_bucket_id(now_ms, reset_tz);
        if let Some(entry) = self.accounts.get(account_key) {
            let mut st = entry.lock();
            st.ensure_day(bucket);
            if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
                if st.is_session_known(sid) {
                    return true;
                }
            }
            return st.effective_used().max(node_telemetry_used) < limit;
        }
        node_telemetry_used < limit
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_reserve(
        &self,
        account_key: &CompactString,
        limit: u32,
        node_telemetry_used: u32,
        lease_id: &LeaseId,
        session_id: &CompactString,
        exempt: bool,
        reset_tz: &str,
        now_ms: u64,
    ) -> bool {
        if limit == 0 || exempt || session_id.is_empty() {
            return true;
        }
        let bucket = day_bucket_id(now_ms, reset_tz);
        let entry = self
            .accounts
            .entry(account_key.clone())
            .or_insert_with(|| Mutex::new(AccountDailyState::default()));
        let mut st = entry.lock();
        st.ensure_day(bucket);
        if st.is_session_known(session_id) {
            return true;
        }
        if st.effective_used().max(node_telemetry_used) >= limit {
            return false;
        }
        st.pending_leases
            .insert(lease_id.clone(), session_id.clone());
        true
    }

    pub fn commit(
        &self,
        account_key: &CompactString,
        lease_id: &LeaseId,
        session_id: &CompactString,
        reset_tz: &str,
        now_ms: u64,
    ) {
        if session_id.is_empty() {
            return;
        }
        let bucket = day_bucket_id(now_ms, reset_tz);
        let entry = self
            .accounts
            .entry(account_key.clone())
            .or_insert_with(|| Mutex::new(AccountDailyState::default()));
        let mut st = entry.lock();
        st.ensure_day(bucket);
        st.pending_leases.remove(lease_id);
        st.committed_sessions.insert(session_id.clone());
    }

    pub fn rollback(&self, account_key: &str, lease_id: &LeaseId) {
        if let Some(entry) = self.accounts.get(account_key) {
            let mut st = entry.lock();
            st.pending_leases.remove(lease_id);
        }
    }
}

/// Resolve fixed UTC offset in minutes for common IANA/UTC timezone strings.
pub fn timezone_offset_minutes(tz: &str) -> i32 {
    let trimmed = tz.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("UTC")
        || trimmed.eq_ignore_ascii_case("Etc/UTC")
        || trimmed.eq_ignore_ascii_case("GMT")
        || trimmed.eq_ignore_ascii_case("Etc/GMT")
    {
        return 0;
    }
    match trimmed {
        "Asia/Shanghai" | "Asia/Hong_Kong" | "Asia/Singapore" | "Asia/Taipei"
        | "Asia/Chongqing" => 480,
        "Asia/Tokyo" | "Asia/Seoul" => 540,
        "Asia/Kolkata" | "Asia/Calcutta" => 330,
        "Asia/Dubai" => 240,
        "Europe/London" => 0,
        "Europe/Berlin" | "Europe/Paris" | "Europe/Amsterdam" | "Europe/Madrid" | "Europe/Rome" => {
            60
        }
        "Europe/Moscow" => 180,
        "America/New_York" | "America/Toronto" => -300,
        "America/Chicago" => -360,
        "America/Denver" => -420,
        "America/Los_Angeles" | "America/Vancouver" => -480,
        "Australia/Sydney" => 600,
        _ => {
            // Parse "+HH:MM", "-HH:MM", "UTC+8", "Etc/GMT-8" (POSIX sign inversion)
            if let Some(rest) = trimmed.strip_prefix("Etc/GMT") {
                if let Ok(h) = rest.parse::<i32>() {
                    return -h * 60;
                }
            }
            let s = trimmed
                .strip_prefix("UTC")
                .or_else(|| trimmed.strip_prefix("GMT"))
                .unwrap_or(trimmed);
            if let Some(sign) = s.bytes().next().filter(|&b| b == b'+' || b == b'-') {
                let mult = if sign == b'+' { 1 } else { -1 };
                let body = &s[1..];
                if let Some((hh, mm)) = body.split_once(':') {
                    if let (Ok(h), Ok(m)) = (hh.parse::<i32>(), mm.parse::<i32>()) {
                        return mult * (h * 60 + m);
                    }
                } else if let Ok(h) = body.parse::<i32>() {
                    return mult * h * 60;
                }
            }
            0
        }
    }
}

pub fn day_bucket_id(now_ms: u64, reset_tz: &str) -> u64 {
    let offset_ms = (timezone_offset_minutes(reset_tz) as i64) * 60_000;
    let shifted = (now_ms as i64).saturating_add(offset_ms);
    shifted.div_euclid(86_400_000) as u64
}

pub fn next_day_reset_ms(now_ms: u64, reset_tz: &str) -> u64 {
    let offset_ms = (timezone_offset_minutes(reset_tz) as i64) * 60_000;
    let bucket = day_bucket_id(now_ms, reset_tz) as i64;
    ((bucket + 1) * 86_400_000 - offset_ms).max(now_ms as i64 + 1_000) as u64
}
