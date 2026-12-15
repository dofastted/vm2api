//! O(1) per-node foreign-session occupancy check for intra-tier `cache_first` idle preference.
//!
//! Eliminates the previous O(|session_sticks|) full-table scan (which scanned 6k-12k+ bindings
//! on every unbound request) by checking each candidate's `AtomicNodeFast::last_recent_session_ms`
//! and bounded top-4 `NodeMutable::recent_sessions` ring in O(1).
//!
//! Strictly intra-tier: `Occupancy` NEVER promotes a lower priority tier ahead of a higher tier
//! (tier partitioning in `tier_rank.rs` always dominates).

use crate::admission::AdmittedCandidate;
use crate::node_state::NodeRuntimeState;
use dashmap::DashMap;
use scheduler_proto::{NodeKey, NodeType, ScopedSessionKey};
use smallvec::SmallVec;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Lightweight O(1) occupancy bitmap/list for a single unbound acquire.
#[derive(Debug, Default)]
pub struct Occupancy {
    occupied: SmallVec<[NodeKey; 8]>,
}

impl Occupancy {
    pub fn none() -> Self {
        Self::default()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.occupied.is_empty()
    }

    #[inline]
    pub fn is_occupied(&self, node: &NodeKey) -> bool {
        self.occupied.iter().any(|k| k == node)
    }
}

fn is_cache_slot_node(nt: NodeType) -> bool {
    matches!(
        nt,
        NodeType::ClaudeVm | NodeType::CodexVm | NodeType::GeminiEnv
    )
}

fn same_conversation_id(
    sid: &str,
    own: &ScopedSessionKey,
    parent: Option<&ScopedSessionKey>,
) -> bool {
    (!own.session_id.is_empty() && sid == own.session_id.as_str())
        || parent.is_some_and(|p| !p.session_id.is_empty() && sid == p.session_id.as_str())
}

/// Compute per-candidate foreign occupancy in O(N_candidates) with ZERO `session_sticks` scan.
pub fn compute(
    admitted: &[AdmittedCandidate<'_>],
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    own: &ScopedSessionKey,
    parent: Option<&ScopedSessionKey>,
    own_machine_id: Option<&str>,
    now_ms: u64,
    window_ms: u64,
) -> Occupancy {
    if admitted.is_empty() || window_ms == 0 {
        return Occupancy::none();
    }
    let own_mid = own_machine_id.filter(|s| !s.is_empty());

    let mut occupied = SmallVec::<[NodeKey; 8]>::new();

    for cand in admitted {
        if !is_cache_slot_node(cand.node_type) {
            continue;
        }
        let rt_owned;
        let rt: &NodeRuntimeState = match cand.node_rt.as_deref() {
            Some(r) => r,
            None => match nodes.get(&cand.node_key) {
                Some(entry) => {
                    rt_owned = Arc::clone(&entry);
                    &rt_owned
                }
                None => continue,
            },
        };

        // Fast lock-free check first:
        let (in_f, ext, _, flags) = rt.fast.load_packed();
        let last_recent = rt.fast.last_recent_session_ms.load(Ordering::Acquire);
        let kernel_busy = (flags & crate::node_state::FLAG_KERNEL_BUSY) != 0;

        if kernel_busy || ext > 0 {
            occupied.push(cand.node_key.clone());
            continue;
        }

        let recent_possibly_warm =
            last_recent > 0 && now_ms.saturating_sub(last_recent) <= window_ms;
        if in_f == 0 && !recent_possibly_warm {
            // Fast path: 0 in-flight AND no recent sticky session within window -> guaranteed idle!
            continue;
        }

        // Only inspect bounded cold maps/top-4 recent slots when active or recently warm.
        let st = rt.inner.lock();
        if st.in_flight > 0 {
            let own_in_flight: u32 = st
                .active_sessions
                .iter()
                .filter(|(k, _)| {
                    same_conversation_id(k.session_id.as_str(), own, parent)
                        || own_mid.is_some_and(|m| {
                            st.active_session_machines
                                .get(*k)
                                .is_some_and(|sm| sm.as_str() == m)
                        })
                })
                .map(|(_, n)| *n)
                .sum();
            if st.in_flight > own_in_flight {
                occupied.push(cand.node_key.clone());
                continue;
            }
        }

        let has_foreign_recent = st.recent_sessions.iter().any(|slot| {
            !same_conversation_id(slot.session_id.as_str(), own, parent)
                && own_mid.is_none_or(|m| slot.machine_id.as_deref() != Some(m))
                && now_ms <= slot.expires_at_ms
                && now_ms.saturating_sub(slot.last_seen_ms) <= window_ms
        });
        if has_foreign_recent {
            occupied.push(cand.node_key.clone());
        }
    }

    Occupancy { occupied }
}
