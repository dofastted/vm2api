//! Pool + model_family isolated L1 session stickiness and L2 machine stickiness.

use crate::node_state::NodeRuntimeState;
use crate::snapshot::IndexedSnapshot;
use compact_str::CompactString;
use dashmap::DashMap;
use scheduler_proto::{
    AcquireRequest, NodeKey, NodeType, PoolConfig, PoolId, ScopedMachineKey, ScopedSessionKey,
    StickyBindingDto, StickyScopeKind,
};
use smallvec::SmallVec;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct SessionStick {
    pub is_primary: bool,
    pub raw_session_id: Option<CompactString>,
    pub root_session_id: Option<CompactString>,
    pub idle_since_ms: Option<u64>,
    pub held_until_ms: Option<u64>,
    pub pinned_node: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    pub machine_id: Option<CompactString>,
    pub stood_in: bool,
    pub bound_at_ms: u64,
    pub last_seen_ms: u64,
    pub expires_at_ms: u64,
    pub hits: u64,
    pub generation: u64,
    /// Current serving VM when it differs from the home pin.
    pub stand_in_node: Option<NodeKey>,
    /// Routing preference on a later model gate. Never owns a seat.
    pub model_gate_hint: Option<NodeKey>,
}

impl SessionStick {
    // Commit and release can share a clock tick. Only advance the ordering
    // stamp, leaving idle start, expiry and the configured window on wall time.
    pub(crate) fn advance_activity(&mut self, now: u64) {
        self.last_seen_ms = now.max(self.last_seen_ms.saturating_add(1));
    }

    pub fn to_dto(&self, key: &ScopedSessionKey) -> StickyBindingDto {
        // The first machine spill pins the session on the serving VM. Make
        // that VM explicit for readers that cannot infer it from stood_in.
        let stand_in_node = self.stand_in_node.clone().or_else(|| {
            (self.stood_in && !key.api_key_id.is_empty()).then(|| self.pinned_node.clone())
        });
        StickyBindingDto {
            stand_in_node,
            is_primary: self.is_primary,
            raw_session_id: self.raw_session_id.clone(),
            root_session_id: self.root_session_id.clone(),
            idle_since_ms: self.idle_since_ms,
            held_until_ms: self.held_until_ms,
            api_key_id: key.api_key_id.clone(),
            scope_kind: StickyScopeKind::Session,
            pool_id: key.pool_id.clone(),
            model_family: key.model_family,
            identity_id: key.session_id.clone(),
            node_key: self.pinned_node.clone(),
            node_type: self.node_type,
            node_id: self.node_id.clone(),
            machine_id: self.machine_id.clone(),
            stood_in: self.stood_in || self.stand_in_node.is_some(),
            bound_at_ms: self.bound_at_ms,
            last_seen_ms: self.last_seen_ms,
            expires_at_ms: self.expires_at_ms,
            hits: self.hits,
            generation: self.generation,
        }
    }

    pub fn from_dto(dto: &StickyBindingDto) -> Self {
        // Only a different VM borrows a session pin. Preserve the pin's
        // outbound identity when accepting either encoding of a first spill.
        let borrowed = dto
            .stand_in_node
            .as_ref()
            .filter(|node| **node != dto.node_key);
        Self {
            is_primary: dto.is_primary,
            raw_session_id: dto.raw_session_id.clone(),
            root_session_id: dto.root_session_id.clone(),
            idle_since_ms: dto.idle_since_ms,
            held_until_ms: dto.held_until_ms,
            pinned_node: dto.node_key.clone(),
            node_type: dto.node_type,
            node_id: dto.node_id.clone(),
            machine_id: dto.machine_id.clone(),
            stood_in: dto.stood_in && borrowed.is_none(),
            bound_at_ms: dto.bound_at_ms,
            last_seen_ms: dto.last_seen_ms,
            expires_at_ms: dto.expires_at_ms,
            hits: dto.hits,
            generation: dto.generation.max(1),
            stand_in_node: borrowed.cloned(),
            model_gate_hint: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MachineStick {
    pub home_node: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    pub bound_at_ms: u64,
    pub last_seen_ms: u64,
    pub expires_at_ms: u64,
    pub hits: u64,
    pub generation: u64,
}

impl MachineStick {
    pub fn to_dto(&self, key: &ScopedMachineKey) -> StickyBindingDto {
        StickyBindingDto {
            stand_in_node: None,
            is_primary: false,
            raw_session_id: None,
            root_session_id: None,
            idle_since_ms: None,
            held_until_ms: None,
            api_key_id: CompactString::default(),
            scope_kind: StickyScopeKind::Machine,
            pool_id: key.pool_id.clone(),
            model_family: key.model_family,
            identity_id: key.machine_id.clone(),
            node_key: self.home_node.clone(),
            node_type: self.node_type,
            node_id: self.node_id.clone(),
            machine_id: Some(key.machine_id.clone()),
            stood_in: false,
            bound_at_ms: self.bound_at_ms,
            last_seen_ms: self.last_seen_ms,
            expires_at_ms: self.expires_at_ms,
            hits: self.hits,
            generation: self.generation,
        }
    }

    pub fn from_dto(dto: &StickyBindingDto) -> Self {
        Self {
            home_node: dto.node_key.clone(),
            node_type: dto.node_type,
            node_id: dto.node_id.clone(),
            bound_at_ms: dto.bound_at_ms,
            last_seen_ms: dto.last_seen_ms,
            expires_at_ms: dto.expires_at_ms,
            hits: dto.hits,
            generation: dto.generation.max(1),
        }
    }
}

pub fn get_live_session_stick(
    sticks: &DashMap<ScopedSessionKey, SessionStick>,
    key: &ScopedSessionKey,
    now_ms: u64,
) -> Option<SessionStick> {
    if let Some(entry) = sticks.get(key) {
        if now_ms <= entry.expires_at_ms {
            return Some(entry.clone());
        }
    }
    // Backward-compatible fallback for pre-upgrade hydrated bindings persisted without `api_key_id`.
    // Never matches another tenant's non-empty `api_key_id`.
    if !key.api_key_id.is_empty() {
        let legacy_unscoped =
            ScopedSessionKey::new(&key.pool_id, key.model_family, &key.session_id);
        if let Some(entry) = sticks.get(&legacy_unscoped) {
            if now_ms <= entry.expires_at_ms {
                return Some(entry.clone());
            }
        }
    }
    None
}

/// Primary v2 session stick lookup with optional read-only fallback to `legacy_session_id` (v1).
/// Returns `(stick, hit_legacy)` so rolling upgrades preserve warm account pins without dual-writing.
pub fn get_live_session_stick_with_legacy(
    sticks: &DashMap<ScopedSessionKey, SessionStick>,
    pool_id: &PoolId,
    model_family: scheduler_proto::ModelFamily,
    api_key_id: &str,
    session_id: &CompactString,
    legacy_session_id: Option<&CompactString>,
    now_ms: u64,
) -> Option<(SessionStick, bool)> {
    let primary_key = ScopedSessionKey::for_api_key(pool_id, model_family, api_key_id, session_id);
    if let Some(stick) = get_live_session_stick(sticks, &primary_key, now_ms) {
        return Some((stick, false));
    }
    let legacy = legacy_session_id
        .map(|s| s.as_str().trim())
        .filter(|s| !s.is_empty() && *s != session_id.as_str())?;
    let legacy_key = ScopedSessionKey::for_api_key(pool_id, model_family, api_key_id, legacy);
    if legacy_key == primary_key {
        return None;
    }
    get_live_session_stick(sticks, &legacy_key, now_ms).map(|stick| (stick, true))
}

pub fn get_live_machine_stick(
    sticks: &DashMap<ScopedMachineKey, MachineStick>,
    key: &ScopedMachineKey,
    now_ms: u64,
) -> Option<MachineStick> {
    if let Some(entry) = sticks.get(key) {
        if now_ms <= entry.expires_at_ms {
            return Some(entry.clone());
        }
    }
    None
}

/// Returns `true` when `node_key` cannot serve traffic in `pool` due to hard
/// unavailability (missing/disabled member or node, `schedulable=false`, `proxy_ready=false`,
/// `crag_license_ok=false`, `permanent_unschedulable`, `auth_error` cooldown, hard non-quota
/// temp park, or missing required runtime capabilities).
pub(crate) fn is_pool_node_hard_unavailable(
    snap: &IndexedSnapshot,
    pool: &PoolConfig,
    node_key: &NodeKey,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    now_ms: u64,
) -> bool {
    let Some(member) = pool.members.iter().find(|m| m.node_key == *node_key) else {
        return true;
    };
    if !member.enabled {
        return true;
    }
    let Some(node) = snap.get_node(node_key) else {
        return true;
    };
    if !node.enabled {
        return true;
    }
    if let Some(rt) = nodes.get(node_key) {
        let st = rt.inner.lock();
        if crate::admission::is_node_state_hard_unavailable(&st, Some(node), now_ms) {
            return true;
        }
        if !pool.required_runtime_capabilities.is_empty()
            && pool.required_runtime_capabilities.iter().any(|cap| {
                !st.runtime_capabilities
                    .get(cap.as_str())
                    .copied()
                    .unwrap_or(false)
            })
        {
            return true;
        }
    } else if !pool.required_runtime_capabilities.is_empty() {
        return true;
    }
    false
}

/// If a session previously landed on an authorized fallback pool (depth <= 3), locate that
/// fallback pool so follow-up turns preserve conversation continuity — unless the pinned node
/// in that pool has become hard-unavailable/unschedulable.
pub fn locate_existing_session_pool<'a>(
    snap: &'a IndexedSnapshot,
    start_pool: &'a PoolConfig,
    req: &AcquireRequest,
    session_sticks: &DashMap<ScopedSessionKey, SessionStick>,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    now_ms: u64,
) -> &'a PoolConfig {
    if start_pool.session_sticky_enabled {
        if let Some((stick, _)) = get_live_session_stick_with_legacy(
            session_sticks,
            &start_pool.id,
            req.model_family,
            &req.api_key_scope.api_key_id,
            &req.session_id,
            req.legacy_session_id.as_ref(),
            now_ms,
        ) {
            if !is_pool_node_hard_unavailable(snap, start_pool, &stick.pinned_node, nodes, now_ms) {
                return start_pool;
            }
        }
    }

    let mut visited = SmallVec::<[PoolId; 4]>::new();
    visited.push(start_pool.id.clone());
    let mut cur = start_pool;

    while visited.len() < 3 {
        let Some(next_id) = cur.fallback_pool_id.as_ref() else {
            break;
        };
        if visited.contains(next_id) {
            break;
        }
        let Ok(next_pool) = snap.resolve_authorized_pool(next_id, &req.api_key_scope) else {
            break;
        };
        if !snap.fallback_prompt_allowed(cur, next_pool) {
            break;
        }
        visited.push(next_pool.id.clone());
        if next_pool.session_sticky_enabled {
            if let Some((stick, _)) = get_live_session_stick_with_legacy(
                session_sticks,
                &next_pool.id,
                req.model_family,
                &req.api_key_scope.api_key_id,
                &req.session_id,
                req.legacy_session_id.as_ref(),
                now_ms,
            ) {
                if !is_pool_node_hard_unavailable(
                    snap,
                    next_pool,
                    &stick.pinned_node,
                    nodes,
                    now_ms,
                ) {
                    return next_pool;
                }
            }
        }
        cur = next_pool;
    }

    start_pool
}
