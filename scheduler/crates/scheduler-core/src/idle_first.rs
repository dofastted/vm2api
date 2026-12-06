//! Idle-first placement for unbound requests.
//!
//! An *unbound* request is one with no live session binding of its own: a new
//! session's first turn, a session-less request, or a batch member (whose
//! member-key stick is shared, not a conversation). Such a request has no
//! prompt cache to lose, while the conversation it lands next to does: on a
//! 1–2 session-slot account, taking that slot between two turns of an active
//! conversation forces the conversation's next turn onto another account and a
//! full cache rewrite.
//!
//! While an *idle* admitted node exists (within the highest available member role:
//! `Active` before `Standby`) — no in-flight work, not kernel-busy, and no other
//! conversation's binding seen within `unbound_idle_first_window_seconds` — an
//! unbound request skips *occupied* nodes first. Affinities (machine home, batch
//! stick) order idle nodes without claiming an occupied node. When no idle node
//! exists, legacy ranking applies unchanged.

use crate::admission::AdmittedCandidate;
use crate::affinity::SessionStick;
use crate::node_state::NodeRuntimeState;
use dashmap::DashMap;
use scheduler_proto::{MemberRole, NodeKey, NodeType, ScopedSessionKey};
use std::collections::HashSet;
use std::sync::Arc;

/// Nodes among `admitted` that another conversation is using right now.
#[derive(Debug, Default)]
pub struct Occupancy {
    occupied: HashSet<NodeKey>,
    idle_available: bool,
    has_active_role: bool,
    min_idle_tier: u16,
}

impl Occupancy {
    /// Disabled / not applicable: nothing counts as occupied, no idle preference.
    pub fn none() -> Self {
        Self::default()
    }

    pub fn is_occupied(&self, node: &NodeKey) -> bool {
        self.idle_available && self.occupied.contains(node)
    }

    /// True when the rule is in force for this request: some admitted node is
    /// held by another conversation and some eligible non-standby (or same-role)
    /// admitted node is idle.
    pub fn idle_available(&self) -> bool {
        self.idle_available
    }

    /// True when `cand` belongs to the preferred idle partition ahead of occupied
    /// or standby-fallback candidates.
    pub fn prefers_idle_candidate(&self, cand: &AdmittedCandidate<'_>) -> bool {
        self.idle_available
            && (!self.has_active_role || cand.member_role == MemberRole::Active)
            && cand.effective_weight_tier >= self.min_idle_tier
            && !self.occupied.contains(&cand.node_key)
    }
}

fn is_vm_slot_node(nt: NodeType) -> bool {
    matches!(
        nt,
        NodeType::ClaudeVm | NodeType::CodexVm | NodeType::GeminiEnv
    )
}

fn same_conversation(
    key: &ScopedSessionKey,
    own: &ScopedSessionKey,
    parent: Option<&ScopedSessionKey>,
) -> bool {
    (!own.session_id.is_empty() && key.session_id == own.session_id)
        || parent.is_some_and(|p| !p.session_id.is_empty() && key.session_id == p.session_id)
}

/// Builds the occupancy view for one unbound acquire.
///
/// A node is occupied when it is kernel-busy, has in-flight work that is not
/// this request's own conversation (or its parent), or when another conversation's
/// binding points at it and was used within `window_ms`. Bindings are matched
/// across pools and model families because the underlying account/slot is shared.
pub fn compute(
    admitted: &[AdmittedCandidate<'_>],
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    session_sticks: &DashMap<ScopedSessionKey, SessionStick>,
    own: &ScopedSessionKey,
    parent: Option<&ScopedSessionKey>,
    now_ms: u64,
    window_ms: u64,
) -> Occupancy {
    if admitted.is_empty() || window_ms == 0 {
        return Occupancy::none();
    }
    let candidate_keys: HashSet<&NodeKey> = admitted
        .iter()
        .filter(|c| is_vm_slot_node(c.node_type))
        .map(|c| &c.node_key)
        .collect();
    if candidate_keys.is_empty() {
        return Occupancy::none();
    }
    let mut occupied: HashSet<NodeKey> = HashSet::new();

    for cand in admitted {
        if !is_vm_slot_node(cand.node_type) {
            continue;
        }
        let Some(rt) = nodes.get(&cand.node_key) else {
            continue;
        };
        let st = rt.inner.lock();
        let own_in_flight: u32 = st
            .active_sessions
            .iter()
            .filter(|(k, _)| same_conversation(k, own, parent))
            .map(|(_, n)| *n)
            .sum();
        if st.kernel_busy || st.external_in_flight > 0 || st.in_flight > own_in_flight {
            occupied.insert(cand.node_key.clone());
        }
    }

    for entry in session_sticks.iter() {
        let stick = entry.value();
        let pin_relevant =
            candidate_keys.contains(&stick.pinned_node) && !occupied.contains(&stick.pinned_node);
        let stand_in_relevant = stick
            .stand_in_node
            .as_ref()
            .is_some_and(|sn| candidate_keys.contains(sn) && !occupied.contains(sn));
        if !pin_relevant && !stand_in_relevant {
            continue;
        }
        if same_conversation(entry.key(), own, parent) {
            continue;
        }
        if now_ms > stick.expires_at_ms || now_ms.saturating_sub(stick.last_seen_ms) > window_ms {
            continue;
        }
        if pin_relevant {
            occupied.insert(stick.pinned_node.clone());
        }
        if stand_in_relevant {
            if let Some(sn) = stick.stand_in_node.as_ref() {
                occupied.insert(sn.clone());
            }
        }
    }

    let has_active_role = admitted
        .iter()
        .any(|c| c.member_role == MemberRole::Active && c.metrics.has_free_slot());
    // High-concurrency `GeminiEnv` pools keep strict `weight_tier` (`schedule_level`)
    // priority across tiers, applying idle-first only among peers in the highest tier.
    let min_idle_tier = if admitted.iter().all(|c| c.node_type == NodeType::GeminiEnv) {
        admitted
            .iter()
            .filter(|c| {
                (!has_active_role || c.member_role == MemberRole::Active)
                    && c.metrics.has_free_slot()
            })
            .map(|c| c.effective_weight_tier)
            .max()
            .unwrap_or(0)
    } else {
        0
    };
    let idle_available = !occupied.is_empty()
        && admitted.iter().any(|c| {
            (!has_active_role || c.member_role == MemberRole::Active)
                && c.effective_weight_tier >= min_idle_tier
                && c.metrics.has_free_slot()
                && !occupied.contains(&c.node_key)
        });
    Occupancy {
        occupied,
        idle_available,
        has_active_role,
        min_idle_tier,
    }
}
