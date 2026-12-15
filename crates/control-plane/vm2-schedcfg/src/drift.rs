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
        if binding.get("api_key") != current.get("api_key") || join(binding) != join(&current) {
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
    DailySessionGateChanged,
    GeminiEnvMembershipChanged,
    AutoWeightTierRollover,
}

impl DriftReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DailySessionGateChanged => "daily_session_gate_changed",
            Self::GeminiEnvMembershipChanged => "gemini_env_membership_changed",
            Self::AutoWeightTierRollover => "auto_weight_tier_rollover",
        }
    }
}

/// The three checks of `pushTelemetryNow` against the last build. `check_auto_tier` is the
/// 30 s interval gate (`now - lastAutoTierCheckedAt >= autoTierCheckIntervalMs`).
pub fn detect(
    last: &crate::BuildOutput,
    input: &TopologyInput,
    check_auto_tier: bool,
) -> Option<DriftReason> {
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
