//! Optional account-level concurrency cap for Codex slots sharing one upstream account.
//!
//! Several Codex slots can run on the same upstream ChatGPT account (same org / workspace).
//! `vm2-schedcfg` gives those nodes one shared `account_session_key` (`openai:<sha256(account)>`)
//! and falls back to a per-slot `codex_vm:<id>` key when the slot does not know its account.
//! Per-node capacity alone lets N slots on one account send up to N x the per-slot concurrency
//! upstream, which is how a shared account gets pushed into upstream rate limits.
//!
//! [`AccountConcurrency`] is the live counter behind `codex.quota.account_max_concurrency`:
//! the sum of in-flight leases across every node with the same shared key never exceeds the cap.
//! A cap of `0` (the default) disables the whole mechanism.
//!
//! Lock order: an account counter shard lock is NEVER held while taking `NodeMutable`,
//! `DailySessionLedger`, `PoolAdmissionQueue` or `SessionGate`. Reservation takes the account
//! counter before `NodeMutable` (and releases it before taking it), classification reads it while
//! `NodeMutable` is held, and rollback releases it only after dropping `NodeMutable`.

use compact_str::CompactString;
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use scheduler_proto::{BackendNodeConfig, NodeType};
use std::sync::atomic::{AtomicU32, Ordering};

/// Prefix of the shared `account_session_key` written by `vm2-schedcfg` for Codex slots that
/// know their upstream ChatGPT account. Per-slot fallback keys never aggregate.
pub const SHARED_ACCOUNT_KEY_PREFIX: &str = "openai:";

/// Live per-account in-flight counters. Keyed by `BackendNodeConfig::account_session_key`.
#[derive(Debug, Default)]
pub struct AccountConcurrency {
    in_flight: DashMap<CompactString, AtomicU32>,
}

impl AccountConcurrency {
    /// The shared account key this node aggregates on, or `None` when the node must never be
    /// aggregated (non-Codex node, or the per-slot `codex_vm:<id>` fallback key).
    pub fn shared_key(node: &BackendNodeConfig) -> Option<CompactString> {
        if node.node_type != NodeType::CodexVm {
            return None;
        }
        node.account_session_key
            .as_ref()
            .filter(|k| k.starts_with(SHARED_ACCOUNT_KEY_PREFIX))
            .cloned()
    }

    /// Current number of in-flight leases across every node of `key` (`0` when never reserved).
    pub fn in_flight(&self, key: &str) -> u32 {
        self.in_flight
            .get(key)
            .map(|v| v.load(Ordering::Acquire))
            .unwrap_or(0)
    }

    /// Atomically reserve one account-level slot when `key` is below `cap`.
    ///
    /// Check and increment happen under one shard write lock, so two nodes of the same account
    /// can never both pass at the boundary. `cap == 0` means "off" and never reserves.
    pub fn try_acquire(&self, key: &CompactString, cap: u32) -> bool {
        if cap == 0 {
            return false;
        }
        let entry = self
            .in_flight
            .entry(key.clone())
            .or_insert_with(|| AtomicU32::new(0));
        let cur = entry.load(Ordering::Acquire);
        if cur >= cap {
            return false;
        }
        entry.store(cur + 1, Ordering::Release);
        true
    }

    /// Release one account-level slot. Saturates at zero and drops the counter at zero so the
    /// map stays bounded; the removal happens under the same shard write lock as the decrement.
    pub fn release(&self, key: &CompactString) {
        if let Entry::Occupied(entry) = self.in_flight.entry(key.clone()) {
            let counter = entry.get();
            let prev = counter.load(Ordering::Acquire);
            if prev == 0 {
                entry.remove();
                return;
            }
            counter.store(prev - 1, Ordering::Release);
            if prev - 1 == 0 {
                entry.remove();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codex_node(key: Option<&str>) -> BackendNodeConfig {
        BackendNodeConfig {
            node_key: CompactString::const_new("codex_vm:vm1"),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new("vm1"),
            provider: scheduler_proto::Provider::Openai,
            protocol: Some(CompactString::const_new("openai")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: scheduler_proto::WeightTierMode::Manual,
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: scheduler_proto::NodeCapacityConfig::default(),
            enabled: true,
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            quota_override: None,
            model_allowlist: vec![],
            active_hours_window: None,
            account_session_key: key.map(CompactString::from),
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
            codex_trust_theta: None,
            codex_plan_kappa: None,
        }
    }

    #[test]
    fn shared_key_only_matches_codex_nodes_with_the_openai_prefix() {
        assert_eq!(
            AccountConcurrency::shared_key(&codex_node(Some("openai:abc"))),
            Some(CompactString::const_new("openai:abc"))
        );
        assert_eq!(
            AccountConcurrency::shared_key(&codex_node(Some("codex_vm:vm1"))),
            None
        );
        assert_eq!(AccountConcurrency::shared_key(&codex_node(None)), None);
        let mut claude = codex_node(Some("openai:abc"));
        claude.node_type = NodeType::ClaudeVm;
        assert_eq!(AccountConcurrency::shared_key(&claude), None);
    }

    #[test]
    fn cap_zero_never_reserves_and_release_is_saturating() {
        let reg = AccountConcurrency::default();
        let key = CompactString::const_new("openai:abc");
        assert!(!reg.try_acquire(&key, 0));
        assert_eq!(reg.in_flight("openai:abc"), 0);
        reg.release(&key);
        assert_eq!(reg.in_flight("openai:abc"), 0);
    }

    #[test]
    fn acquire_respects_cap_and_release_returns_to_zero() {
        let reg = AccountConcurrency::default();
        let key = CompactString::const_new("openai:abc");
        assert!(reg.try_acquire(&key, 2));
        assert!(reg.try_acquire(&key, 2));
        assert!(!reg.try_acquire(&key, 2));
        assert_eq!(reg.in_flight("openai:abc"), 2);
        reg.release(&key);
        assert!(reg.try_acquire(&key, 2));
        reg.release(&key);
        reg.release(&key);
        assert_eq!(reg.in_flight("openai:abc"), 0);
        assert!(reg.in_flight.is_empty());
    }
}
