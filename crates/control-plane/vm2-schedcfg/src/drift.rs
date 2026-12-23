//! When Node rebuilds the snapshot without being told to (`pushTelemetryNow`, scheduler-runtime.mjs
//! :4451-4478, checked on every telemetry tick while a snapshot exists and no sync is in flight):
//!
//! 1. the live daily-session-gate config differs from the one in the last snapshot
//!    (`daily_session_gate_changed`);
//! 2. else the Gemini membership changed (`#needsGeminiMembersConfigSync`, :2751):
//!    environments added / removed, or one re-enabled (`gemini_env_membership_changed`);
//! 3. else, at most every `autoTierCheckIntervalMs` (30 s; every tick when not diffing), the
//!    auto-tier signature (`#computeAutoTierSignature`, :4385) differs from the last build's
//!    (`auto_weight_tier_rollover`).
//!
//! Everything else that changes the topology (slot / pool / routing / key / endpoint writes,
//! warm-up graduation, Gemini env discovery) calls `syncConfigNow(reason)` directly; vm2d's
//! callers do the same through `SchedulerHandle::request_resync`.

use crate::TopologyInput;
use crate::claude::format_node_key;
use crate::gemini::{env_enabled, env_node_id};
use crate::js::{prop, to_js_string, truthy};
use serde_json::{Value, json};
use vm2_core::jscompat_local::string::js_trim;

/// `#collectGeminiMembersById` entry: `String(env?.id || env?.name || '').trim()` → enabled.
pub fn gemini_member(env: &Value) -> Option<(String, bool)> {
    let e = Some(env);
    let raw = crate::js::or(prop(e, "id"), prop(e, "name"));
    let id = if truthy(raw) {
        js_trim(&to_js_string(raw)).to_owned()
    } else {
        String::new()
    };
    (!id.is_empty()).then(|| (id, env_enabled(env)))
}

/// `Map#set` into an insertion-ordered list (a later env with the same id overwrites in place).
pub fn upsert(mut acc: Vec<(String, bool)>, (id, enabled): (String, bool)) -> Vec<(String, bool)> {
    if let Some(slot) = acc.iter_mut().find(|(k, _)| *k == id) {
        slot.1 = enabled;
    } else {
        acc.push((id, enabled));
    }
    acc
}

/// `#collectGeminiMembersById(envs)`.
pub fn collect_gemini_members(envs: &[Value]) -> Vec<(String, bool)> {
    envs.iter()
        .filter_map(gemini_member)
        .fold(Vec::new(), upsert)
}

/// `#needsGeminiMembersConfigSync(envs)` (v203 :2881) against the membership and the
/// `gemini_turn_bindings` of the last build (`None` = no build yet → `false`).
pub fn needs_gemini_members_sync(
    prev: Option<&[(String, bool)]>,
    last_snapshot: &Value,
    envs: &[Value],
) -> bool {
    let Some(prev) = prev else {
        return false;
    };
    let cur = collect_gemini_members(envs);
    if cur.len() != prev.len() {
        return true;
    }
    // A missing binding, or one whose `api_key` / `resources` changed, needs a config push.
    for env in envs {
        let id = env_node_id(env);
        if id.is_empty() {
            continue;
        }
        let key = format_node_key("gemini_env", &id);
        let Some(binding) = last_snapshot
            .get("gemini_turn_bindings")
            .and_then(|b| b.get(&key))
            .filter(|b| truthy(Some(b)))
        else {
            return true;
        };
        let current = crate::gemini::gemini_turn_binding(env);
        let join = |v: &Value| -> Option<String> {
            v.get("resources").and_then(Value::as_array).map(|a| {
                a.iter()
                    .map(|x| match x {
                        Value::String(s) => s.clone(),
                        Value::Null => String::new(),
                        other => other.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            })
        };
        if binding.get("api_key") != current.get("api_key")
            || binding.get("credential_generation") != current.get("credential_generation")
            || join(binding) != join(&current)
        {
            return true;
        }
    }
    for (id, enabled) in &cur {
        match prev.iter().find(|(k, _)| k == id) {
            None => return true,
            // true -> false is left to telemetry; false -> true needs a config push.
            Some((_, was)) if *enabled && !*was => return true,
            _ => {}
        }
    }
    false
}

/// `#computeAutoTierSignature(now, snapshot)` (:4557) over the same inputs as a build: the build
/// computes the very same per-node schedule levels (Claude, Codex, Gemini), so the signature is
/// taken from it instead of re-deriving the levels a second way.
pub fn compute_auto_tier_signature(input: &TopologyInput) -> String {
    crate::build_config_snapshot(input).auto_tier_signature
}

/// The daily-gate comparison: `JSON.stringify(normalizeDailySessionGate(live))` against the one in
/// the last snapshot (`anthropic_quota.quota.daily_session_gate`). `live = None` (no gate wired)
/// never triggers.
pub fn daily_gate_changed(last_snapshot: &Value, live: Option<&Value>) -> bool {
    let Some(live) = live.filter(|v| truthy(Some(v))) else {
        return false;
    };
    let empty = json!({});
    let prev = crate::js::path(
        Some(last_snapshot),
        &["anthropic_quota", "quota", "daily_session_gate"],
    )
    .filter(|v| truthy(Some(v)))
    .unwrap_or(&empty);
    let norm = vm2_core::routing::normalize::normalize_daily_session_gate;
    norm(Some(live)) != norm(Some(prev))
}

/// Why a rebuild is due now (first match wins, Node's order), given the last build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriftReason {
    PoolRoutingChanged,
    DailySessionGateChanged,
    GeminiEnvMembershipChanged,
    AutoWeightTierRollover,
}

impl DriftReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PoolRoutingChanged => "pool_routing_changed",
            Self::DailySessionGateChanged => "daily_session_gate_changed",
            Self::GeminiEnvMembershipChanged => "gemini_env_membership_changed",
            Self::AutoWeightTierRollover => "auto_weight_tier_rollover",
        }
    }
}

const VIRTUAL_POOL_ROUTING_KEYS: &[&str] = &[
    "intra_tier_strategy",
    "unbound_idle_first_window_seconds",
    "queue_wait_ms",
    "queue_max",
    "machine_sticky_enabled",
    "machine_ttl_seconds",
    "session_sticky_enabled",
    "session_ttl_seconds",
    "session_busy_wait_ms",
    "session_overflow_policy",
    "session_queue_timeout_ms",
];

fn find_pool_by_id<'a>(pools: &'a [Value], id: &str) -> Option<&'a Value> {
    pools
        .iter()
        .find(|p| p.get("id").and_then(Value::as_str) == Some(id))
}

fn enabled_gemini_members(pool: &Value) -> impl Iterator<Item = (&str, &Value)> {
    pool.get("members")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|m| {
            pool["enabled"] != false && m["node_type"] == "gemini_env" && m["enabled"] != false
        })
        .filter_map(|m| Some((m["node_id"].as_str()?, &m["member_role"])))
}

// A retry can be the only reader after a PG write. Compare the normalized policies
// even when the set of enabled members did not change.
const POOL_ADMISSION_KEYS: &[&str] = &[
    "enabled",
    "allowed_models",
    "image_model_rules_invalid",
    "required_runtime_capabilities",
    "provider_scope",
    "plan_tags",
    "pool_role",
    "exclusive_members",
    "fallback_pool_id",
    "allow_cross_prompt_fallback",
    "system_prompt_mode",
];

/// Detect strategy / pool-routing drift between `last` snapshot and `input.routing`
/// (covering `pool.reset_priority`, virtual pool strategies/sticky/idle-first settings, and
/// inherited DB pool strategies).
pub fn pool_routing_changed(last: &crate::BuildOutput, input: &TopologyInput) -> bool {
    let pool_routing = input
        .routing
        .pointer("/vendors/anthropic/scheduler")
        .or_else(|| prop(Some(&input.routing), "pool"));
    let reset_priority = prop(pool_routing, "reset_priority") != Some(&Value::Bool(false));
    let expected_reset_prefix = if reset_priority { "1|" } else { "0|" };
    if !last.auto_tier_signature.is_empty()
        && !last.auto_tier_signature.starts_with(expected_reset_prefix)
    {
        return true;
    }

    let Some(last_pools) = last.snapshot.get("pools").and_then(Value::as_array) else {
        return false;
    };
    let vcfg = crate::pools::VirtualCfg::from_routing(&input.routing);
    for vp in vcfg.virtual_pools(vec![], vec![], vec![], vec![]) {
        let Some(vid) = vp.get("id").and_then(Value::as_str) else {
            continue;
        };
        let shadowed_by_db = input
            .db_pools
            .iter()
            .any(|db| db.get("id").and_then(Value::as_str) == Some(vid));
        if shadowed_by_db {
            continue;
        }
        if let Some(prev) = find_pool_by_id(last_pools, vid) {
            if VIRTUAL_POOL_ROUTING_KEYS
                .iter()
                .chain(POOL_ADMISSION_KEYS)
                .any(|k| prev.get(*k) != vp.get(*k))
            {
                return true;
            }
        }
    }

    let mapped_pools: Vec<_> = input
        .db_pools
        .iter()
        .map(|db| crate::pools::map_db_pool(db, pool_routing, &vcfg))
        .collect();
    let trusted = crate::pools::trusted_downgrade_ids(
        &mapped_pools,
        &input.routing,
        input.risk_audit_policy.as_ref(),
    );
    if last.snapshot["trusted_downgrade_pool_ids"]
        .as_array()
        .is_some_and(|prev| {
            !prev
                .iter()
                .filter_map(Value::as_str)
                .eq(trusted.iter().map(String::as_str))
        })
    {
        return true;
    }
    for mapped in &mapped_pools {
        let Some(id) = mapped.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(prev) = find_pool_by_id(last_pools, id) {
            if !enabled_gemini_members(prev).eq(enabled_gemini_members(mapped))
                || POOL_ADMISSION_KEYS
                    .iter()
                    .any(|k| prev.get(*k) != mapped.get(*k))
                || prev.get("intra_tier_strategy") != mapped.get("intra_tier_strategy")
                || prev.get("unbound_idle_first_window_seconds")
                    != mapped.get("unbound_idle_first_window_seconds")
            {
                return true;
            }
        } else if enabled_gemini_members(mapped).next().is_some() {
            return true;
        }
    }
    // A deleted PG pool has no row in the loop above. Built-ins are synthesized
    // separately and remain present without a database row.
    last_pools.iter().any(|pool| {
        let Some(id) = pool["id"].as_str() else {
            return false;
        };
        !matches!(id, crate::pools::VIRTUAL_GEMINI | crate::pools::VIRTUAL_ALL)
            && enabled_gemini_members(pool).next().is_some()
            && find_pool_by_id(&input.db_pools, id).is_none()
    })
}

/// Check pool-routing drift and the three periodic drift checks against the last build.
/// `check_auto_tier` is the 30 s interval gate (`now - lastAutoTierCheckedAt >= autoTierCheckIntervalMs`).
pub fn detect(
    last: &crate::BuildOutput,
    input: &TopologyInput,
    check_auto_tier: bool,
) -> Option<DriftReason> {
    if pool_routing_changed(last, input) {
        return Some(DriftReason::PoolRoutingChanged);
    }
    if daily_gate_changed(&last.snapshot, input.daily_gate.as_ref()) {
        return Some(DriftReason::DailySessionGateChanged);
    }
    if needs_gemini_members_sync(
        Some(&last.gemini_members),
        &last.snapshot,
        &input.gemini_envs,
    ) {
        return Some(DriftReason::GeminiEnvMembershipChanged);
    }
    if check_auto_tier
        && !last.auto_tier_signature.is_empty()
        && compute_auto_tier_signature(input) != last.auto_tier_signature
    {
        return Some(DriftReason::AutoWeightTierRollover);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_config_snapshot;

    #[test]
    fn detect_catches_pool_strategy_override_inherit_idle_first_and_reset_priority_drift() {
        let base_db_pool = json!({
            "id": "pool_custom_inherit",
            "provider_scope": "google",
            "intra_tier_strategy": "inherit",
            "enabled": true,
            "members": [],
        });
        let base_input = TopologyInput {
            routing: json!({
                "pool": { "strategy": "balanced", "reset_priority": true, "unbound_idle_first_window_seconds": 300 },
                "codex": { "pool": { "strategy": null } },
                "gemini": { "pool": { "strategy": null } },
            }),
            db_pools: vec![base_db_pool.clone()],
            ..Default::default()
        };
        let last = build_config_snapshot(&base_input);
        assert_eq!(detect(&last, &base_input, false), None);

        // Changing global pool.strategy drifts both virtual pools and inherited DB pool.
        let mut global_fill = base_input.clone();
        global_fill.routing["pool"]["strategy"] = json!("fill");
        assert_eq!(
            detect(&last, &global_fill, false),
            Some(DriftReason::PoolRoutingChanged)
        );
        assert_eq!(
            DriftReason::PoolRoutingChanged.as_str(),
            "pool_routing_changed"
        );

        // Changing codex.pool.strategy or gemini.pool.strategy drifts immediately.
        let mut codex_cache = base_input.clone();
        codex_cache.routing["codex"]["pool"]["strategy"] = json!("cache_first");
        assert_eq!(
            detect(&last, &codex_cache, false),
            Some(DriftReason::PoolRoutingChanged)
        );

        let mut gemini_fill = base_input.clone();
        gemini_fill.routing["gemini"]["pool"]["strategy"] = json!("fill");
        assert_eq!(
            detect(&last, &gemini_fill, false),
            Some(DriftReason::PoolRoutingChanged)
        );

        // Changing unbound_idle_first_window_seconds drifts immediately.
        let mut idle_off = base_input.clone();
        idle_off.routing["pool"]["unbound_idle_first_window_seconds"] = json!(0);
        assert_eq!(
            detect(&last, &idle_off, false),
            Some(DriftReason::PoolRoutingChanged)
        );

        // Flipping reset_priority drifts immediately even when check_auto_tier=false.
        let mut reset_off = base_input;
        reset_off.routing["pool"]["reset_priority"] = json!(false);
        assert_eq!(
            detect(&last, &reset_off, false),
            Some(DriftReason::PoolRoutingChanged)
        );
    }
}
