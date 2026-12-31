use compact_str::CompactString;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

pub const NODE_REFUSAL_WINDOW_MS: u64 = 10 * 60 * 1_000;
pub const NODE_REFUSAL_TRIGGER_COUNT: usize = 2;
pub const NODE_REFUSAL_BASE_COOLDOWN_MS: u64 = 20 * 60 * 1_000;
pub const NODE_REFUSAL_ESCALATED_COOLDOWN_MS: u64 = 30 * 60 * 1_000;
pub const NODE_REFUSAL_ESCALATE_WINDOW_MS: u64 = 60 * 60 * 1_000;
const NODE_REFUSAL_MAX_NODES: usize = 4_096;

pub const AUTH_DEAD_REALTIME_MAX_IDLE_SEC: u64 = 600;
pub const AUTH_DEAD_DELAYED_MIN_IDLE_SEC: u64 = 3_600;

pub const COLD_NODE_IDLE_THRESHOLD_MS: u64 = 2 * 60 * 60 * 1_000;
pub const COLD_NODE_CANARY_DURATION_MS: u64 = 3 * 60 * 1_000;

pub const SUBNET_CASCADE_WINDOW_MS: u64 = 24 * 60 * 60 * 1_000;
pub const SUBNET_CASCADE_MIN_BANS_24H: usize = 2;
pub const SUBNET_CASCADE_PAUSE_COOLDOWN_MS: u64 = 30 * 60 * 1_000;
const SUBNET_CASCADE_MAX_SUBNETS: usize = 2_048;

#[derive(Default)]
pub struct SubnetCascadeTracker {
    subnets: HashMap<CompactString, HashMap<CompactString, u64>>,
}

impl SubnetCascadeTracker {
    pub fn record_ban(&mut self, subnet: &str, node_key: &str, now_ms: u64) -> usize {
        let sub = subnet.trim();
        let node = node_key.trim();
        if sub.is_empty() || node.is_empty() {
            return 0;
        }
        let cutoff = now_ms.saturating_sub(SUBNET_CASCADE_WINDOW_MS);
        if !self.subnets.contains_key(sub) && self.subnets.len() >= SUBNET_CASCADE_MAX_SUBNETS {
            self.subnets.retain(|_, entries| {
                entries.retain(|_, ts| *ts > cutoff);
                !entries.is_empty()
            });
            if self.subnets.len() >= SUBNET_CASCADE_MAX_SUBNETS {
                if let Some(oldest) = self
                    .subnets
                    .iter()
                    .min_by_key(|(_, entries)| entries.values().copied().max().unwrap_or(0))
                    .map(|(k, _)| k.clone())
                {
                    self.subnets.remove(&oldest);
                }
            }
        }
        let entries = self.subnets.entry(CompactString::from(sub)).or_default();
        entries.retain(|_, ts| *ts > cutoff);
        entries.insert(CompactString::from(node), now_ms);
        entries.len()
    }

    pub fn distinct_bans_24h(&self, subnet: &str, now_ms: u64) -> usize {
        let cutoff = now_ms.saturating_sub(SUBNET_CASCADE_WINDOW_MS);
        self.subnets
            .get(subnet.trim())
            .map(|entries| entries.values().filter(|&&ts| ts > cutoff).count())
            .unwrap_or(0)
    }
}

pub const DEFAULT_SAFE_CONCURRENCY_PER_ACCOUNT: usize = 3;
pub const DEFAULT_MIN_ACTIVE_NODES_THRESHOLD: usize = 4;

#[derive(Default)]
struct NodeRefusalEntry {
    hits_ms: VecDeque<u64>,
    last_cooldown_at_ms: u64,
}

#[derive(Default)]
pub struct NodeRefusalCooldownTracker {
    nodes: HashMap<CompactString, NodeRefusalEntry>,
}

impl NodeRefusalCooldownTracker {
    pub fn record_refusal(&mut self, node_key: &str, now_ms: u64) -> Option<(u64, u64, usize)> {
        let key = node_key.trim();
        if key.is_empty() {
            return None;
        }
        let cutoff = now_ms.saturating_sub(NODE_REFUSAL_WINDOW_MS);
        let esc_cutoff = now_ms.saturating_sub(NODE_REFUSAL_ESCALATE_WINDOW_MS);
        if !self.nodes.contains_key(key) && self.nodes.len() >= NODE_REFUSAL_MAX_NODES {
            self.nodes.retain(|_, entry| {
                while entry.hits_ms.front().is_some_and(|&ts| ts <= cutoff) {
                    entry.hits_ms.pop_front();
                }
                !entry.hits_ms.is_empty() || entry.last_cooldown_at_ms > esc_cutoff
            });
            if self.nodes.len() >= NODE_REFUSAL_MAX_NODES {
                if let Some(oldest) = self
                    .nodes
                    .iter()
                    .min_by_key(|(_, e)| {
                        e.hits_ms
                            .back()
                            .copied()
                            .unwrap_or(0)
                            .max(e.last_cooldown_at_ms)
                    })
                    .map(|(k, _)| k.clone())
                {
                    self.nodes.remove(&oldest);
                }
            }
        }
        let entry = self.nodes.entry(CompactString::from(key)).or_default();
        while entry.hits_ms.front().is_some_and(|&ts| ts <= cutoff) {
            entry.hits_ms.pop_front();
        }
        entry.hits_ms.push_back(now_ms);
        let count = entry.hits_ms.len();
        if count >= NODE_REFUSAL_TRIGGER_COUNT {
            let cooldown_ms = if entry.last_cooldown_at_ms > esc_cutoff {
                NODE_REFUSAL_ESCALATED_COOLDOWN_MS
            } else {
                NODE_REFUSAL_BASE_COOLDOWN_MS
            };
            entry.last_cooldown_at_ms = now_ms;
            entry.hits_ms.clear();
            return Some((now_ms.saturating_add(cooldown_ms), cooldown_ms, count));
        }
        None
    }

    pub fn clear(&mut self) {
        self.nodes.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthDeadDiscoveryKind {
    Realtime,
    Ambiguous,
    DelayedDiscovery,
    Unknown,
}

impl AuthDeadDiscoveryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Realtime => "realtime",
            Self::Ambiguous => "ambiguous",
            Self::DelayedDiscovery => "delayed_discovery",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthDeadTiming {
    pub idle_since_last_200_sec: Option<u64>,
    pub discovery_kind: AuthDeadDiscoveryKind,
}

pub fn classify_auth_dead_idle(last_success_at_ms: u64, now_ms: u64) -> AuthDeadTiming {
    if last_success_at_ms == 0 {
        return AuthDeadTiming {
            idle_since_last_200_sec: None,
            discovery_kind: AuthDeadDiscoveryKind::Unknown,
        };
    }
    let idle_sec = now_ms.saturating_sub(last_success_at_ms) / 1_000;
    let kind = if idle_sec < AUTH_DEAD_REALTIME_MAX_IDLE_SEC {
        AuthDeadDiscoveryKind::Realtime
    } else if idle_sec >= AUTH_DEAD_DELAYED_MIN_IDLE_SEC {
        AuthDeadDiscoveryKind::DelayedDiscovery
    } else {
        AuthDeadDiscoveryKind::Ambiguous
    };
    AuthDeadTiming {
        idle_since_last_200_sec: Some(idle_sec),
        discovery_kind: kind,
    }
}

pub fn compute_dynamic_key_concurrency_cap(
    base_max: i64,
    total_members: usize,
    active_nodes: usize,
    total_inflight: usize,
    safe_per_account: usize,
    min_active_threshold: usize,
) -> Option<i64> {
    if total_members == 0 || safe_per_account == 0 {
        return None;
    }
    let safe_budget = active_nodes.saturating_mul(safe_per_account);
    let low_active = active_nodes < min_active_threshold;
    let overloaded = safe_budget > 0 && total_inflight >= safe_budget;
    if !low_active && !overloaded {
        return None;
    }
    let dynamic_cap = safe_budget.max(1) as i64;
    if base_max > 0 {
        Some(base_max.min(dynamic_cap))
    } else {
        Some(dynamic_cap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_tracker_triggers_20m_then_escalates_to_30m() {
        let mut t = NodeRefusalCooldownTracker::default();
        let t0 = 1_000_000;
        assert!(t.record_refusal("claude_vm:a", t0).is_none());
        let (until1, dur1, hits1) = t
            .record_refusal("claude_vm:a", t0 + 60_000)
            .expect("2nd refusal in 10m must trigger cooldown");
        assert_eq!(dur1, NODE_REFUSAL_BASE_COOLDOWN_MS);
        assert_eq!(until1, t0 + 60_000 + NODE_REFUSAL_BASE_COOLDOWN_MS);
        assert_eq!(hits1, 2);

        let t1 = t0 + 25 * 60_000;
        assert!(t.record_refusal("claude_vm:a", t1).is_none());
        let (_until2, dur2, _) = t
            .record_refusal("claude_vm:a", t1 + 10_000)
            .expect("repeat trigger must escalate");
        assert_eq!(dur2, NODE_REFUSAL_ESCALATED_COOLDOWN_MS);

        let t2 = t1 + 2 * 3_600_000;
        assert!(t.record_refusal("claude_vm:b", t2).is_none());
        assert!(
            t.record_refusal("claude_vm:b", t2 + NODE_REFUSAL_WINDOW_MS + 1)
                .is_none()
        );
    }

    #[test]
    fn classifies_auth_dead_discovery_timing_thresholds() {
        let now = 10_000_000;
        let rt = classify_auth_dead_idle(now - 28_000, now);
        assert_eq!(rt.idle_since_last_200_sec, Some(28));
        assert_eq!(rt.discovery_kind, AuthDeadDiscoveryKind::Realtime);

        let amb = classify_auth_dead_idle(now - 1_200_000, now);
        assert_eq!(amb.idle_since_last_200_sec, Some(1_200));
        assert_eq!(amb.discovery_kind, AuthDeadDiscoveryKind::Ambiguous);

        let delayed = classify_auth_dead_idle(now - 7_200_000, now);
        assert_eq!(delayed.idle_since_last_200_sec, Some(7_200));
        assert_eq!(
            delayed.discovery_kind,
            AuthDeadDiscoveryKind::DelayedDiscovery
        );

        let unk = classify_auth_dead_idle(0, now);
        assert_eq!(unk.idle_since_last_200_sec, None);
        assert_eq!(unk.discovery_kind, AuthDeadDiscoveryKind::Unknown);
    }

    #[test]
    fn dynamic_watermark_shrinks_high_concurrency_keys_under_pressure() {
        assert_eq!(
            compute_dynamic_key_concurrency_cap(128, 10, 10, 5, 3, 4),
            None
        );
        assert_eq!(
            compute_dynamic_key_concurrency_cap(128, 0, 0, 0, 3, 4),
            None
        );
        assert_eq!(
            compute_dynamic_key_concurrency_cap(128, 10, 2, 1, 3, 4),
            Some(6)
        );
        assert_eq!(
            compute_dynamic_key_concurrency_cap(0, 10, 3, 0, 3, 4),
            Some(9)
        );
        assert_eq!(
            compute_dynamic_key_concurrency_cap(4, 10, 3, 0, 3, 4),
            Some(4)
        );
        assert_eq!(
            compute_dynamic_key_concurrency_cap(128, 8, 6, 18, 3, 4),
            Some(18)
        );
    }

    #[test]
    fn subnet_cascade_tracker_counts_distinct_bans_in_24h_window() {
        let mut tracker = SubnetCascadeTracker::default();
        let t0 = 100_000_000_u64;
        assert_eq!(tracker.record_ban("192.0.2.0/24", "claude_vm:vm1", t0), 1);
        assert_eq!(
            tracker.record_ban("192.0.2.0/24", "claude_vm:vm1", t0 + 1_000),
            1
        );
        assert_eq!(
            tracker.record_ban("192.0.2.0/24", "claude_vm:vm2", t0 + 60_000),
            2
        );
        assert_eq!(
            tracker.record_ban(
                "192.0.2.0/24",
                "claude_vm:vm3",
                t0 + SUBNET_CASCADE_WINDOW_MS + 120_000
            ),
            1
        );
    }
}
