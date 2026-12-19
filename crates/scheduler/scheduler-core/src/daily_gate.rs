//! Native atomic daily new-session creation gate (Anthropic-first).
//!
//! Eliminates Node's 16x post-acquire `#guardDailySessionLease` abort-and-retry loop
//! by checking and reserving daily session slots atomically inside Rust `SchedulerEngine`.

use compact_str::CompactString;
use dashmap::DashMap;
use parking_lot::Mutex;
use scheduler_proto::{
    AnthropicQuotaPolicy, BackendNodeConfig, DailySessionCreationDto, LeaseId, NodeQuotaOverride,
    NodeType,
};
use std::collections::{HashMap, HashSet};

/// Cross-day retention window for committed session continuations (7 days, matching Node SSOT).
pub const DAILY_HISTORY_RETENTION_MS: u64 = 7 * 86_400_000;

#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionContinuationEntry {
    platform: CompactString,
    account_key: CompactString,
    vm_id: CompactString,
    created_at_ms: u64,
}

#[derive(Debug, Default)]
struct AccountDailyState {
    day_bucket: u64,
    telemetry_baseline: u32,
    committed_sessions: HashSet<CompactString>,
    pending_leases: HashMap<LeaseId, CompactString>,
    /// Multi-day committed session history (`session_id -> latest created_at_ms`), pruned to 7 days.
    committed_history: HashMap<CompactString, u64>,
}

impl AccountDailyState {
    fn ensure_day(&mut self, bucket: u64, now_ms: u64) {
        if self.day_bucket != bucket {
            self.day_bucket = bucket;
            self.telemetry_baseline = 0;
            self.committed_sessions.clear();
            let cutoff = now_ms.saturating_sub(DAILY_HISTORY_RETENTION_MS);
            self.committed_history
                .retain(|_, &mut created_at| created_at >= cutoff);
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

    fn is_session_continuing(&self, session_id: &str, now_ms: u64) -> bool {
        if self.committed_sessions.contains(session_id) {
            return true;
        }
        let cutoff = now_ms.saturating_sub(DAILY_HISTORY_RETENTION_MS);
        self.committed_history
            .get(session_id)
            .is_some_and(|&ts| ts >= cutoff)
    }
}

/// Thread-safe per-account atomic daily session ledger.
#[derive(Debug, Default)]
pub struct DailySessionLedger {
    accounts: DashMap<CompactString, Mutex<AccountDailyState>>,
    /// Reverse index (`session_id -> Vec<SessionContinuationEntry>`) for O(1) `continuing_node_keys` lookup.
    session_index: DashMap<CompactString, Vec<SessionContinuationEntry>>,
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

    /// Persist a scoped digest, never a caller key or raw Codex session ID.
    pub fn session_key(kind: NodeType, api_key_id: &str, sid: &CompactString) -> CompactString {
        if kind != NodeType::CodexVm || sid.is_empty() {
            return sid.clone();
        }
        use sha2::{Digest, Sha256};
        let scope = api_key_id.trim().as_bytes();
        let digest = Sha256::new()
            .chain_update((scope.len() as u64).to_be_bytes())
            .chain_update(scope)
            .chain_update(sid.as_bytes())
            .finalize();
        CompactString::from(format!("openai:{digest:x}"))
    }

    pub fn countable(kind: NodeType, req: &scheduler_proto::AcquireRequest) -> bool {
        // A resolved previous_response_id already points at the root. A random ID,
        // unresolved response reference or content-derived guess is not a new chat.
        kind != NodeType::CodexVm
            || (!req.is_ephemeral_probe
                && !req.session_id.is_empty()
                && !req.session_id.starts_with("resp_")
                && matches!(
                    req.session_id_source.as_deref(),
                    Some("explicit" | "explicit_cache" | "subagent")
                ))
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
        st.ensure_day(bucket, now_ms);
        st.telemetry_baseline = used;
    }

    pub fn effective_used(
        &self,
        account_key: &str,
        node_telemetry_used: u32,
        reset_tz: &str,
        now_ms: u64,
    ) -> u32 {
        let (used, pending) = self.usage_counts(account_key, node_telemetry_used, reset_tz, now_ms);
        used.saturating_add(pending)
    }

    /// Return `(committed_or_baseline_used, pending_distinct)` for panel observability.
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
        st.ensure_day(bucket, now_ms);
        let base = st
            .telemetry_baseline
            .max(st.committed_sessions.len() as u32)
            .max(node_telemetry_used);
        let mut pending_distinct: HashSet<&str> = HashSet::new();
        for sid in st.pending_leases.values() {
            if !st.committed_sessions.contains(sid) {
                pending_distinct.insert(sid.as_str());
            }
        }
        (base, pending_distinct.len() as u32)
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
            st.ensure_day(bucket, now_ms);
            if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
                if st.is_session_known(sid) || st.is_session_continuing(sid, now_ms) {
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
        st.ensure_day(bucket, now_ms);
        if st.is_session_continuing(session_id, now_ms) {
            return true;
        }
        // Each racing lease owns its reservation. Losing the first lease must not
        // release a seat still held by another attempt for the same session.
        if !st.is_session_known(session_id) && st.effective_used().max(node_telemetry_used) >= limit
        {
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
        let _ = self.commit_with_record(
            "anthropic",
            account_key,
            "",
            lease_id,
            session_id,
            reset_tz,
            now_ms,
        );
    }

    /// Commit a daily session lease and return a `DailySessionCreationDto` when this
    /// `(account_key, day_key, session_id)` was newly committed so callers can persist it.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_with_record(
        &self,
        platform: &str,
        account_key: &CompactString,
        vm_id: &str,
        lease_id: &LeaseId,
        session_id: &CompactString,
        reset_tz: &str,
        now_ms: u64,
    ) -> Option<DailySessionCreationDto> {
        if session_id.is_empty() {
            return None;
        }
        let bucket = day_bucket_id(now_ms, reset_tz);
        let is_new_today = {
            let entry = self
                .accounts
                .entry(account_key.clone())
                .or_insert_with(|| Mutex::new(AccountDailyState::default()));
            let mut st = entry.lock();
            st.ensure_day(bucket, now_ms);
            st.pending_leases.remove(lease_id);
            let inserted = st.committed_sessions.insert(session_id.clone());
            st.committed_history
                .entry(session_id.clone())
                .and_modify(|ts| *ts = (*ts).max(now_ms))
                .or_insert(now_ms);
            inserted
        };
        self.record_session_index_entry(
            session_id,
            SessionContinuationEntry {
                platform: CompactString::from(platform),
                account_key: account_key.clone(),
                vm_id: CompactString::from(vm_id),
                created_at_ms: now_ms,
            },
        );
        if !is_new_today {
            return None;
        }
        Some(DailySessionCreationDto {
            platform: CompactString::from(platform),
            account_key: account_key.clone(),
            day_key: CompactString::from(day_key_for_ms(now_ms, reset_tz)),
            session_id: session_id.clone(),
            vm_id: CompactString::from(vm_id),
            created_at_ms: now_ms,
        })
    }

    /// Hydrate persisted `vm_daily_session_creations` rows (last 7 days) without marking dirty.
    pub fn hydrate_creations(
        &self,
        creations: &[DailySessionCreationDto],
        reset_tz: &str,
        now_ms: u64,
    ) -> usize {
        let cutoff = now_ms.saturating_sub(DAILY_HISTORY_RETENTION_MS);
        let today_bucket = day_bucket_id(now_ms, reset_tz);
        let today_key = day_key_for_ms(now_ms, reset_tz);
        let mut loaded = 0usize;

        for dto in creations {
            let acc_key = dto.account_key.as_str().trim();
            let sid = dto.session_id.as_str().trim();
            if acc_key.is_empty() || sid.is_empty() || dto.created_at_ms < cutoff {
                continue;
            }
            let acc_cs = CompactString::from(acc_key);
            let sid_cs = CompactString::from(sid);
            {
                let entry = self
                    .accounts
                    .entry(acc_cs.clone())
                    .or_insert_with(|| Mutex::new(AccountDailyState::default()));
                let mut st = entry.lock();
                st.ensure_day(today_bucket, now_ms);
                if dto.day_key.as_str() == today_key {
                    st.committed_sessions.insert(sid_cs.clone());
                }
                st.committed_history
                    .entry(sid_cs.clone())
                    .and_modify(|ts| *ts = (*ts).max(dto.created_at_ms))
                    .or_insert(dto.created_at_ms);
            }
            self.record_session_index_entry(
                &sid_cs,
                SessionContinuationEntry {
                    platform: if dto.platform.is_empty() {
                        CompactString::const_new("anthropic")
                    } else {
                        dto.platform.clone()
                    },
                    account_key: acc_cs,
                    vm_id: dto.vm_id.clone(),
                    created_at_ms: dto.created_at_ms,
                },
            );
            loaded += 1;
        }
        loaded
    }

    /// Returns true if `session_id` was committed on `account_key` within the 7-day retention window.
    pub fn is_session_continuing_for_account(
        &self,
        account_key: &str,
        session_id: &str,
        now_ms: u64,
    ) -> bool {
        if account_key.is_empty() || session_id.is_empty() {
            return false;
        }
        if let Some(entry) = self.accounts.get(account_key) {
            let st = entry.lock();
            return st.is_session_continuing(session_id, now_ms);
        }
        false
    }

    /// Return `(platform, account_key, vm_id)` entries for `session_id` within the 7-day window.
    pub fn committed_entries_for_session(
        &self,
        session_id: &str,
        platform_filter: Option<&str>,
        now_ms: u64,
    ) -> Vec<(CompactString, CompactString, CompactString)> {
        let trimmed = session_id.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let cutoff = now_ms.saturating_sub(DAILY_HISTORY_RETENTION_MS);
        let Some(entry) = self.session_index.get(trimmed) else {
            return Vec::new();
        };
        entry
            .value()
            .iter()
            .filter(|rec| {
                rec.created_at_ms >= cutoff
                    && platform_filter.is_none_or(|p| rec.platform.eq_ignore_ascii_case(p))
            })
            .map(|rec| {
                (
                    rec.platform.clone(),
                    rec.account_key.clone(),
                    rec.vm_id.clone(),
                )
            })
            .collect()
    }

    fn record_session_index_entry(
        &self,
        session_id: &CompactString,
        entry_val: SessionContinuationEntry,
    ) {
        let mut bucket = self.session_index.entry(session_id.clone()).or_default();
        if let Some(existing) = bucket
            .iter_mut()
            .find(|e| e.platform == entry_val.platform && e.account_key == entry_val.account_key)
        {
            existing.created_at_ms = existing.created_at_ms.max(entry_val.created_at_ms);
            if existing.vm_id.is_empty() && !entry_val.vm_id.is_empty() {
                existing.vm_id = entry_val.vm_id;
            }
        } else {
            bucket.push(entry_val);
        }
    }

    pub fn rollback(&self, account_key: &str, lease_id: &LeaseId) {
        if let Some(entry) = self.accounts.get(account_key) {
            let mut st = entry.lock();
            st.pending_leases.remove(lease_id);
        }
    }

    /// Prune expired continuation history beyond the 7-day retention window so long-running
    /// processes do not retain unbounded `session_index` / `committed_history` entries.
    pub fn prune_expired(&self, now_ms: u64) -> usize {
        let cutoff = now_ms.saturating_sub(DAILY_HISTORY_RETENTION_MS);
        let mut removed = 0usize;
        self.session_index.retain(|_, entries| {
            let before = entries.len();
            entries.retain(|rec| rec.created_at_ms >= cutoff);
            removed += before.saturating_sub(entries.len());
            !entries.is_empty()
        });
        for entry in self.accounts.iter() {
            let mut st = entry.value().lock();
            st.committed_history.retain(|_, &mut ts| ts >= cutoff);
        }
        removed
    }
}

/// Civil date string (`YYYY-MM-DD`) in `reset_tz` using Howard Hinnant's civil-from-days algorithm.
pub fn day_key_for_ms(now_ms: u64, reset_tz: &str) -> String {
    let z = day_bucket_id(now_ms, reset_tz) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}")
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

#[cfg(test)]
mod daily_gate_prune_tests {
    use super::*;

    #[test]
    fn prune_expired_removes_stale_session_index_entries() {
        let ledger = DailySessionLedger::new();
        let acc = CompactString::from("acct-1");
        let old_sid = CompactString::from("sess-old");
        let fresh_sid = CompactString::from("sess-fresh");
        let old_ms = 1_700_000_000_000u64;
        let fresh_ms = old_ms + DAILY_HISTORY_RETENTION_MS + 60_000;

        let _ = ledger.commit_with_record(
            "anthropic",
            &acc,
            "vm-1",
            &LeaseId::from("l1"),
            &old_sid,
            "UTC",
            old_ms,
        );
        let _ = ledger.commit_with_record(
            "anthropic",
            &acc,
            "vm-1",
            &LeaseId::from("l2"),
            &fresh_sid,
            "UTC",
            fresh_ms,
        );

        let removed = ledger.prune_expired(fresh_ms);
        assert_eq!(removed, 1);
        assert!(
            ledger
                .committed_entries_for_session(&old_sid, None, fresh_ms)
                .is_empty()
        );
        assert_eq!(
            ledger
                .committed_entries_for_session(&fresh_sid, None, fresh_ms)
                .len(),
            1
        );
    }
}
