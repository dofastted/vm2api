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
//! So while an *idle* admitted node exists — no in-flight work and no other
//! conversation's binding seen within `unbound_idle_first_window_seconds` — an
//! unbound request may not take an *occupied* one. Affinities (machine home,
//! batch stick) only order idle nodes; they cannot claim an occupied node.
//! When no idle node exists, legacy ranking applies unchanged.

use crate::admission::AdmittedCandidate;
use crate::affinity::SessionStick;
use crate::node_state::NodeRuntimeState;
use dashmap::DashMap;
use scheduler_proto::{NodeKey, ScopedSessionKey};
use std::collections::HashSet;
use std::sync::Arc;

/// Nodes among `admitted` that another conversation is using right now.
#[derive(Debug, Default)]
pub struct Occupancy {
    occupied: HashSet<NodeKey>,
    idle_available: bool,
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
    /// held by another conversation and some other admitted node is idle.
    pub fn idle_available(&self) -> bool {
        self.idle_available
    }
}

fn same_conversation(
    key: &ScopedSessionKey,
    own: &ScopedSessionKey,
    parent: Option<&ScopedSessionKey>,
) -> bool {
    key.session_id == own.session_id || parent.is_some_and(|p| key.session_id == p.session_id)
}

/// Builds the occupancy view for one unbound acquire.
///
/// A node is occupied when it has in-flight work that is not this request's own
/// conversation (or its parent), or when another conversation's binding points
/// at it and was used within `window_ms`. Bindings are matched across pools and
/// model families: the account behind a node is shared by all of them.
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
    let candidate_keys: HashSet<&NodeKey> = admitted.iter().map(|c| &c.node_key).collect();
    let mut occupied: HashSet<NodeKey> = HashSet::new();

    for cand in admitted {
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
        if st.external_in_flight > 0 || st.in_flight > own_in_flight {
            occupied.insert(cand.node_key.clone());
        }
    }

    for entry in session_sticks.iter() {
        let stick = entry.value();
        if !candidate_keys.contains(&stick.pinned_node) || occupied.contains(&stick.pinned_node) {
            continue;
        }
        if same_conversation(entry.key(), own, parent) {
            continue;
        }
        if now_ms > stick.expires_at_ms || now_ms.saturating_sub(stick.last_seen_ms) > window_ms {
            continue;
        }
        occupied.insert(stick.pinned_node.clone());
    }

    // In force only when it actually separates nodes: some admitted node is held
    // and some is idle. All-idle or all-held pools keep legacy ranking and labels.
    let idle_available =
        !occupied.is_empty() && admitted.iter().any(|c| !occupied.contains(&c.node_key));
    Occupancy {
        occupied,
        idle_available,
    }
}
