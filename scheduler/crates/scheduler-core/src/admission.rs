//! Stage 0: Fail-Closed hard admission filter and all-cooled `probeOne` selection.

use crate::node_state::{NodeMetricsSnapshot, NodeRuntimeState};
use crate::snapshot::IndexedSnapshot;
use compact_str::CompactString;
use dashmap::DashMap;
use scheduler_proto::{
    AcquireRequest, BackendNodeConfig, CodexQuotaPolicy, ExcludeReason, ExcludedEntry, MemberRole,
    NodeKey, NodeType, PoolConfig, Provider,
};
use std::cmp::Reverse;
use std::sync::Arc;

/// Minimum interval between consecutive `probeOne` attempts when all pool nodes are cooling.
pub const PROBE_ONE_MIN_INTERVAL_MS: u64 = 1_000;

#[derive(Clone, Debug)]
pub struct AdmittedCandidate<'a> {
    pub node_key: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    pub provider: Provider,
    pub effective_weight_tier: u16,
    pub sub_weight: u32,
    pub member_role: MemberRole,
    pub member_order: i32,
    pub is_probe_one: bool,
    pub node_cfg: &'a BackendNodeConfig,
    pub metrics: NodeMetricsSnapshot,
    /// Stage 0 verdict: this conversation (or its parent) is pinned to the node,
    /// so `host_memory_pressure` does not close it.
    pub continuing: bool,
    /// `continuing`, or the node is in `req.continuing_node_keys`, so
    /// `new_sessions_blocked` does not close it.
    pub continuing_known_session: bool,
}

struct CooledCandidate<'a> {
    candidate: AdmittedCandidate<'a>,
    cooldown_until_ms: u64,
    probe_in_flight: bool,
    last_probe_at_ms: u64,
    excluded_idx: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct ActiveModelCooldown {
    pub scope: CompactString,
    pub until_ms: u64,
    pub has_quota_exhausted: bool,
}

pub(crate) fn format_quota_group_scope(quota_group: &str) -> Option<CompactString> {
    let trimmed = quota_group.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("group:") {
        Some(CompactString::from(trimmed))
    } else {
        Some(CompactString::from(format!("group:{trimmed}")))
    }
}

/// Ordered list of `model_cooldowns` keys that govern a request:
/// 1. Exact `model`
/// 2. `"group:<quota_group>"` when `quota_group` is supplied
/// 3. `"group:gemini"` additionally when `quota_group == "gemini-argon-wtu"` (shared Gemini bucket)
pub(crate) fn applicable_cooldown_scopes(
    model: &CompactString,
    quota_group: Option<&str>,
) -> smallvec::SmallVec<[CompactString; 3]> {
    let mut scopes = smallvec::SmallVec::<[CompactString; 3]>::new();
    if !model.is_empty() {
        scopes.push(model.clone());
    }
    if let Some(group_scope) = quota_group.and_then(format_quota_group_scope) {
        if !scopes.contains(&group_scope) {
            scopes.push(group_scope.clone());
        }
        if group_scope.as_str() == "group:gemini-argon-wtu" {
            let shared = CompactString::const_new("group:gemini");
            if !scopes.contains(&shared) {
                scopes.push(shared);
            }
        }
    }
    scopes
}

pub(crate) fn active_model_cooldown(
    st: &crate::node_state::NodeMutable,
    model: &CompactString,
    quota_group: Option<&str>,
    now_ms: u64,
) -> Option<ActiveModelCooldown> {
    let mut best: Option<ActiveModelCooldown> = None;
    for scope in applicable_cooldown_scopes(model, quota_group) {
        if let Some(mc) = st.model_cooldowns.get(&scope) {
            if mc.until_ms > now_ms {
                let is_quota = mc.reason.as_str() == "quota_exhausted";
                match &mut best {
                    Some(cur) => {
                        cur.has_quota_exhausted |= is_quota;
                        if mc.until_ms > cur.until_ms {
                            cur.until_ms = mc.until_ms;
                            cur.scope = scope;
                        }
                    }
                    None => {
                        best = Some(ActiveModelCooldown {
                            scope,
                            until_ms: mc.until_ms,
                            has_quota_exhausted: is_quota,
                        });
                    }
                }
            }
        }
    }
    best
}

/// Filter pool members against all hard safety, authorization, tenant, model, health,
/// quota, active-hours, and cooldown gates, capturing `NodeMetricsSnapshot` in the same
/// lock acquisition (zero redundant locks, zero `BackendNodeConfig` clones).
pub fn filter_members<'a>(
    snap: &'a IndexedSnapshot,
    pool: &PoolConfig,
    req: &AcquireRequest,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    now_ms: u64,
) -> (Vec<AdmittedCandidate<'a>>, Vec<ExcludedEntry>) {
    filter_members_for(snap, pool, req, nodes, now_ms, None, None)
}

/// `filter_members` for a request whose conversation is already pinned to
/// `continuing_node`: that node is exempt from the new-session-only gates
/// (host memory pressure, quota guard band), as 238 kept sticky VMs there.
pub fn filter_members_for<'a>(
    snap: &'a IndexedSnapshot,
    pool: &PoolConfig,
    req: &AcquireRequest,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    now_ms: u64,
    continuing_node: Option<&NodeKey>,
    pool_last_probe_at_ms: Option<u64>,
) -> (Vec<AdmittedCandidate<'a>>, Vec<ExcludedEntry>) {
    let mut admitted = Vec::with_capacity(pool.members.len());
    let mut excluded = Vec::new();
    let mut cooled: Vec<CooledCandidate<'a>> = Vec::new();

    for member in &pool.members {
        if !member.enabled {
            excluded.push(ExcludedEntry {
                pool_id: pool.id.clone(),
                node: member.node_key.clone(),
                reason: ExcludeReason::MemberDisabled,
                detail: String::new(),
            });
            continue;
        }

        let Some(node) = snap.get_node(&member.node_key) else {
            excluded.push(ExcludedEntry {
                pool_id: pool.id.clone(),
                node: member.node_key.clone(),
                reason: ExcludeReason::NodeMissing,
                detail: "node missing from config snapshot".to_owned(),
            });
            continue;
        };

        if !node.enabled {
            excluded.push(ExcludedEntry {
                pool_id: pool.id.clone(),
                node: node.node_key.clone(),
                reason: ExcludeReason::NodeDisabled,
                detail: String::new(),
            });
            continue;
        }

        if req.exclude_nodes.contains(&node.node_key) {
            excluded.push(ExcludedEntry {
                pool_id: pool.id.clone(),
                node: node.node_key.clone(),
                reason: ExcludeReason::ExplicitExclude,
                detail: "excluded by attempt history".to_owned(),
            });
            continue;
        }

        // Legacy per-node allowlist intersection
        if !req.api_key_scope.allowed_node_keys.is_empty()
            && !req.api_key_scope.allowed_node_keys.contains(&node.node_key)
        {
            excluded.push(ExcludedEntry {
                pool_id: pool.id.clone(),
                node: node.node_key.clone(),
                reason: ExcludeReason::KeyScopeFiltered,
                detail: "not in api_key allowed_node_keys".to_owned(),
            });
            continue;
        }

        // Tenant isolation
        if let Some(req_owner) = req.api_key_scope.owner_id.as_deref() {
            let mismatch = match node.owner_id.as_deref() {
                Some(node_owner) => node_owner != req_owner,
                None => req.api_key_scope.strict_tenant_only,
            };
            if mismatch {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::TenantMismatch,
                    detail: format!("tenant owner_id mismatch (key={req_owner})"),
                });
                continue;
            }
        }

        // Model allowlist on API key
        if !req.api_key_scope.allowed_models.is_empty()
            && !model_matches(&req.api_key_scope.allowed_models, &req.model)
        {
            excluded.push(ExcludedEntry {
                pool_id: pool.id.clone(),
                node: node.node_key.clone(),
                reason: ExcludeReason::ModelUnsupported,
                detail: format!("model '{}' not in api_key allowed_models", req.model),
            });
            continue;
        }

        // Model support on node
        if !node.supported_models.is_empty() && !model_matches(&node.supported_models, &req.model) {
            excluded.push(ExcludedEntry {
                pool_id: pool.id.clone(),
                node: node.node_key.clone(),
                reason: ExcludeReason::ModelUnsupported,
                detail: format!("node does not support model '{}'", req.model),
            });
            continue;
        }

        let effective_weight_tier = member
            .weight_tier_override
            .unwrap_or_else(|| node.effective_base_weight_tier())
            .clamp(1, 10);
        let sub_weight = member
            .sub_weight_override
            .unwrap_or(node.sub_weight)
            .clamp(1, 1000);

        let continuing = continuing_node == Some(&node.node_key);
        let continuing_known_session =
            continuing || req.continuing_node_keys.contains(&node.node_key);

        let build_cand = |is_probe_one: bool, metrics: NodeMetricsSnapshot| AdmittedCandidate {
            node_key: node.node_key.clone(),
            node_type: node.node_type,
            node_id: node.node_id.clone(),
            provider: node.provider,
            effective_weight_tier,
            sub_weight,
            member_role: member.member_role,
            member_order: member.member_order,
            is_probe_one,
            node_cfg: node,
            metrics,
            continuing,
            continuing_known_session,
        };

        // Check runtime telemetry + cooldown state and snapshot metrics in ONE short non-nested lock
        let metrics = if let Some(rt) = nodes.get(&node.node_key) {
            let st = rt.inner.lock();
            if st.permanent_unschedulable {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::PermanentUnschedulable,
                    detail: st
                        .permanent_reason
                        .as_deref()
                        .unwrap_or("permanently unschedulable")
                        .to_owned(),
                });
                continue;
            }
            if !st.schedulable {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::NotSchedulable,
                    detail: st
                        .unschedulable_reason
                        .as_deref()
                        .unwrap_or("unschedulable")
                        .to_owned(),
                });
                continue;
            }
            if !st.active_hours_ok {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::InactiveHours,
                    detail: "outside active_hours".to_owned(),
                });
                continue;
            }
            let park_until = if st.temp_park_live_authoritative {
                st.temp_unschedulable_until_ms
            } else {
                st.temp_unschedulable_until_ms
                    .or(node.temp_unschedulable_until_ms)
            };
            let park_reason = if st.temp_park_live_authoritative {
                st.temp_unschedulable_reason.as_deref()
            } else {
                st.temp_unschedulable_reason
                    .as_deref()
                    .or(node.temp_unschedulable_reason.as_deref())
            };
            if let Some(detail) = temp_park_detail_live(park_until, park_reason, now_ms) {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::NotSchedulable,
                    detail,
                });
                continue;
            }
            if quota_soft_exhausted(node, &st, &snap.raw.codex_quota) {
                let (lim5, lim7) = effective_quota_thresholds_pct(node, &snap.raw.codex_quota);
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::QuotaExhausted,
                    detail: format!(
                        "quota_5h={:.1}%>={:.1}%,quota_7d={:.1}%>={:.1}%",
                        st.quota_util_5h_pct, lim5, st.quota_util_7d_pct, lim7
                    ),
                });
                continue;
            }
            if st.host_memory_pressure && !continuing {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::MemoryPressure,
                    detail: "host_memory_pressure=true".to_owned(),
                });
                continue;
            }
            if st.new_sessions_blocked && !continuing_known_session {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::NewSessionBlocked,
                    detail: "new_sessions_blocked=true".to_owned(),
                });
                continue;
            }
            if !st.proxy_ready {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::ProxyNotReady,
                    detail: "proxy_ready=false".to_owned(),
                });
                continue;
            }
            if !st.crag_license_ok {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::LicenseInvalid,
                    detail: "crag_license_ok=false".to_owned(),
                });
                continue;
            }
            if !pool.required_runtime_capabilities.is_empty() {
                let missing: Vec<&str> = pool
                    .required_runtime_capabilities
                    .iter()
                    .map(|cap| cap.as_str())
                    .filter(|cap| !st.runtime_capabilities.get(*cap).copied().unwrap_or(false))
                    .collect();
                if !missing.is_empty() {
                    excluded.push(ExcludedEntry {
                        pool_id: pool.id.clone(),
                        node: node.node_key.clone(),
                        reason: ExcludeReason::CapabilityMismatch,
                        detail: format!("missing required capabilities: {}", missing.join(",")),
                    });
                    continue;
                }
            }

            let snap_m = st.snapshot_metrics(&node.capacity);

            if st.node_cooldown_until_ms > now_ms {
                let left = st.node_cooldown_until_ms.saturating_sub(now_ms);
                let idx = excluded.len();
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::NodeCooldown,
                    detail: format!("cooldown_left_ms={left}"),
                });
                let strict_no_probe = node.node_type == NodeType::GeminiEnv
                    && st.node_cooldown_reason.as_deref() == Some("quota_exhausted");
                if !strict_no_probe {
                    cooled.push(CooledCandidate {
                        candidate: build_cand(true, snap_m),
                        cooldown_until_ms: st.node_cooldown_until_ms,
                        probe_in_flight: st.probe_in_flight,
                        last_probe_at_ms: st.last_probe_at_ms,
                        excluded_idx: idx,
                    });
                }
                continue;
            }

            if let Some(active) =
                active_model_cooldown(&st, &req.model, req.quota_group.as_deref(), now_ms)
            {
                let left = active.until_ms.saturating_sub(now_ms);
                let idx = excluded.len();
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::ModelCooldown,
                    detail: format!("scope={};cooldown_left_ms={left}", active.scope),
                });
                let strict_no_probe =
                    node.node_type == NodeType::GeminiEnv && active.has_quota_exhausted;
                if !strict_no_probe {
                    cooled.push(CooledCandidate {
                        candidate: build_cand(true, snap_m),
                        cooldown_until_ms: active.until_ms,
                        probe_in_flight: st.probe_in_flight,
                        last_probe_at_ms: st.last_probe_at_ms,
                        excluded_idx: idx,
                    });
                }
                continue;
            }

            snap_m
        } else {
            if let Some(detail) = temp_park_detail_snapshot(node, now_ms) {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::NotSchedulable,
                    detail,
                });
                continue;
            }
            if !pool.required_runtime_capabilities.is_empty() {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::CapabilityMismatch,
                    detail: format!(
                        "missing required capabilities: {}",
                        pool.required_runtime_capabilities.join(",")
                    ),
                });
                continue;
            }
            NodeMetricsSnapshot {
                in_flight: 0,
                max_concurrency: node.capacity.max_concurrency,
                active_sessions: 0,
                max_sessions: node.capacity.max_sessions,
                quota_util_5h_pct: 0.0,
                quota_util_7d_pct: 0.0,
                sink_seq: 0,
                kernel_busy: false,
            }
        };

        admitted.push(build_cand(false, metrics));
    }

    // All-cooled `probeOne`: release at most ONE cooled node (the soonest-expiring candidate
    // that does not already have a probe in flight and honors the 1000ms minimum probe interval)
    // when no healthy candidate remains, preserving head-of-line unlock across distinct cooled
    // nodes before any failed probe arms the pool-level throttle window.
    if admitted.is_empty() && !cooled.is_empty() {
        cooled.sort_by_key(|c| {
            (
                c.cooldown_until_ms,
                Reverse(c.candidate.effective_weight_tier),
                c.candidate.member_order,
            )
        });
        let pool_throttle_left_ms = pool_last_probe_at_ms
            .filter(|&ts| ts > 0)
            .map(|ts| PROBE_ONE_MIN_INTERVAL_MS.saturating_sub(now_ms.saturating_sub(ts)))
            .unwrap_or(0);
        if pool_throttle_left_ms > 0 {
            let target = cooled
                .iter()
                .find(|c| !c.probe_in_flight && c.candidate.metrics.has_free_slot())
                .or_else(|| cooled.iter().find(|c| !c.probe_in_flight))
                .unwrap_or(&cooled[0]);
            if let Some(entry) = excluded.get_mut(target.excluded_idx) {
                entry.detail.push_str(&format!(
                    "; probe_one_throttled(wait_ms={pool_throttle_left_ms})"
                ));
            }
        } else {
            let node_ready = |c: &&CooledCandidate<'_>| {
                !c.probe_in_flight
                    && (c.last_probe_at_ms == 0
                        || now_ms.saturating_sub(c.last_probe_at_ms) >= PROBE_ONE_MIN_INTERVAL_MS)
            };
            let chosen = cooled
                .iter()
                .find(|c| node_ready(c) && c.candidate.metrics.has_free_slot())
                .or_else(|| cooled.iter().find(node_ready));
            if let Some(chosen) = chosen {
                if let Some(entry) = excluded.get_mut(chosen.excluded_idx) {
                    entry.detail.push_str("; selected_for_probe_one");
                }
                admitted.push(chosen.candidate.clone());
            } else if let Some(throttled) = cooled.iter().find(|c| !c.probe_in_flight) {
                let wait_ms = PROBE_ONE_MIN_INTERVAL_MS
                    .saturating_sub(now_ms.saturating_sub(throttled.last_probe_at_ms));
                if let Some(entry) = excluded.get_mut(throttled.excluded_idx) {
                    entry
                        .detail
                        .push_str(&format!("; probe_one_throttled(wait_ms={wait_ms})"));
                }
            } else if let Some(entry) = excluded.get_mut(cooled[0].excluded_idx) {
                entry.detail.push_str("; probe_one_in_flight");
            }
        }
    }

    (admitted, excluded)
}

fn model_matches(allowed: &[CompactString], model: &str) -> bool {
    allowed
        .iter()
        .any(|m| m.as_str() == "*" || m.eq_ignore_ascii_case(model))
}

fn is_codex_node(node: &BackendNodeConfig) -> bool {
    node.node_type == NodeType::CodexVm || node.provider == Provider::Openai
}

fn effective_quota_thresholds_pct(
    node: &BackendNodeConfig,
    policy: &CodexQuotaPolicy,
) -> (f32, f32) {
    if is_codex_node(node) {
        (policy.limit_5h_percent(), policy.limit_7d_percent())
    } else {
        (
            CodexQuotaPolicy::LEGACY_FALLBACK_PCT,
            CodexQuotaPolicy::LEGACY_FALLBACK_PCT,
        )
    }
}

fn quota_soft_exhausted(
    node: &BackendNodeConfig,
    st: &crate::node_state::NodeMutable,
    policy: &CodexQuotaPolicy,
) -> bool {
    // Claude window validity and global/VM/tier quota policy are resolved by
    // control-plane telemetry. A second fixed 95% gate would override disabled
    // or higher configured limits; schedulable carries the resolved decision.
    // Gemini quota is per model group (a depleted Gemini window must not take
    // third-party `ag-claude-*` traffic off the same account), so the node-wide
    // `quota_util_5h_pct` is display/ranking only; the control plane applies the
    // model-aware group gate before dispatch.
    if matches!(node.node_type, NodeType::ClaudeVm | NodeType::GeminiEnv) {
        return false;
    }
    let (lim5, lim7) = effective_quota_thresholds_pct(node, policy);
    st.quota_util_5h_pct >= lim5 || st.quota_util_7d_pct >= lim7
}

fn temp_park_detail_live(until: Option<u64>, reason: Option<&str>, now_ms: u64) -> Option<String> {
    let until = until.filter(|u| *u > 0)?;
    if until <= now_ms {
        return None;
    }
    let reason = reason
        .filter(|r| !r.is_empty())
        .unwrap_or("temp_unschedulable");
    Some(format!("temp_park_until_ms={until};reason={reason}"))
}

/// Bootstrap / no-runtime fail-closed: static snapshot baseline only.
fn temp_park_detail_snapshot(node: &BackendNodeConfig, now_ms: u64) -> Option<String> {
    temp_park_detail_live(
        node.temp_unschedulable_until_ms,
        node.temp_unschedulable_reason.as_deref(),
        now_ms,
    )
}

pub(crate) enum LiveMemberState<'a> {
    Eligible(AdmittedCandidate<'a>),
    Excluded {
        node_key: NodeKey,
        node_id: CompactString,
        tier: u16,
        metrics: NodeMetricsSnapshot,
        reason: &'static str,
    },
}

/// Read-only, single-lock evaluation of a pool member's live admission status
/// for `/internal/v1/live` without requiring a concrete request.
pub(crate) fn evaluate_pool_member_live<'a>(
    snap: &'a IndexedSnapshot,
    pool: &PoolConfig,
    member: &scheduler_proto::PoolMemberConfig,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    now_ms: u64,
) -> LiveMemberState<'a> {
    let base_tier = member.weight_tier_override.unwrap_or(5).clamp(1, 10);
    let Some(node) = snap.get_node(&member.node_key) else {
        return LiveMemberState::Excluded {
            node_key: member.node_key.clone(),
            node_id: member.node_id.clone(),
            tier: base_tier,
            metrics: NodeMetricsSnapshot::default(),
            reason: if !member.enabled {
                "disabled"
            } else {
                "node_missing"
            },
        };
    };

    let effective_weight_tier = member
        .weight_tier_override
        .unwrap_or_else(|| node.effective_base_weight_tier())
        .clamp(1, 10);
    let sub_weight = member
        .sub_weight_override
        .unwrap_or(node.sub_weight)
        .clamp(1, 1000);

    let (metrics, exclude_reason) = if let Some(rt) = nodes.get(&node.node_key) {
        let st = rt.inner.lock();
        let m = st.snapshot_metrics(&node.capacity);
        let park_until = if st.temp_park_live_authoritative {
            st.temp_unschedulable_until_ms
        } else {
            st.temp_unschedulable_until_ms
                .or(node.temp_unschedulable_until_ms)
        };
        let park_reason = if st.temp_park_live_authoritative {
            st.temp_unschedulable_reason.as_deref()
        } else {
            st.temp_unschedulable_reason
                .as_deref()
                .or(node.temp_unschedulable_reason.as_deref())
        };
        let reason = if !member.enabled || !node.enabled {
            Some("disabled")
        } else if st.permanent_unschedulable {
            Some("permanent_ban")
        } else if !st.schedulable
            || temp_park_detail_live(park_until, park_reason, now_ms).is_some()
        {
            Some("unschedulable")
        } else if !st.active_hours_ok {
            Some("inactive_hours")
        } else if quota_soft_exhausted(node, &st, &snap.raw.codex_quota)
            || (!matches!(node.node_type, NodeType::ClaudeVm | NodeType::GeminiEnv)
                && st.max_quota_pct() >= 95.0)
            || st.new_sessions_blocked
        {
            Some("quota_exhausted")
        } else if st.host_memory_pressure {
            Some("memory_pressure")
        } else if !st.proxy_ready {
            Some("proxy_not_ready")
        } else if !st.crag_license_ok {
            Some("license_invalid")
        } else if !pool.required_runtime_capabilities.is_empty()
            && pool.required_runtime_capabilities.iter().any(|cap| {
                !st.runtime_capabilities
                    .get(cap.as_str())
                    .copied()
                    .unwrap_or(false)
            })
        {
            Some("missing_capability")
        } else if st.node_cooldown_until_ms > now_ms {
            Some("cooldown")
        } else {
            None
        };
        (m, reason)
    } else {
        let m = NodeMetricsSnapshot {
            in_flight: 0,
            max_concurrency: node.capacity.max_concurrency,
            active_sessions: 0,
            max_sessions: node.capacity.max_sessions,
            quota_util_5h_pct: 0.0,
            quota_util_7d_pct: 0.0,
            sink_seq: 0,
            kernel_busy: false,
        };
        let reason = if !member.enabled || !node.enabled {
            Some("disabled")
        } else if temp_park_detail_snapshot(node, now_ms).is_some() {
            Some("unschedulable")
        } else if !pool.required_runtime_capabilities.is_empty() {
            Some("missing_capability")
        } else {
            None
        };
        (m, reason)
    };

    if let Some(reason) = exclude_reason {
        LiveMemberState::Excluded {
            node_key: node.node_key.clone(),
            node_id: node.node_id.clone(),
            tier: effective_weight_tier,
            metrics,
            reason,
        }
    } else {
        LiveMemberState::Eligible(AdmittedCandidate {
            node_key: node.node_key.clone(),
            node_type: node.node_type,
            node_id: node.node_id.clone(),
            provider: node.provider,
            effective_weight_tier,
            sub_weight,
            member_role: member.member_role,
            member_order: member.member_order,
            is_probe_one: false,
            node_cfg: node,
            metrics,
            continuing: false,
            continuing_known_session: false,
        })
    }
}
