//! Slot-record transforms `buildProbeOne` applies through the slot's record writer
//! (vm/vm-registry.mjs `persistVmSubscription` :384, `persistVmSubscriptionProfile` :427, `persistAccountTier`
//! :450) and the tier-concurrency decision of pool/quota-tiers.mjs `syncTierConcurrencyIfInherited` (:155).
//! Each transform returns whether the record changed (Node's `patchVmRecord` callback returning `false`).

use serde_json::{Value, json};
use std::path::Path;

use crate::js::{self, truthy};
use crate::mode::{flatten_oauth_identity, normalize_subscription_type};

const VM_DISK_GB_MAX_TIER: i64 = 2;

fn claude_mut(vm: &mut Value) -> &mut serde_json::Map<String, Value> {
    if !vm.get("claude").is_some_and(Value::is_object) {
        vm["claude"] = json!({});
    }
    vm["claude"].as_object_mut().expect("claude object")
}

/// The plan of the saved official profile, when that profile is of the bound account and organization.
pub fn verified_plan(vm: &Value) -> Option<&'static str> {
    let claude = &vm["claude"];
    let saved = &claude["subscription_profile"];
    ["account_uuid", "org_uuid"]
        .iter()
        .all(|key| truthy(claude.get(*key)) && saved.get(*key) == claude.get(*key))
        .then(|| normalize_subscription_type(saved.get("subscription_type")))
        .flatten()
}

/// `persistVmSubscription(project, id, profile, { accountUuid, orgUuid })` on the record →
/// `(matched, changed)`.
pub fn subscription_update(
    vm: &mut Value,
    profile: &Value,
    account_uuid: Option<&str>,
    org_uuid: Option<&str>,
) -> (bool, bool) {
    let r = subscription_update_inner(vm, profile, account_uuid, org_uuid);
    if r.1 {
        stamp(vm);
    }
    r
}

thread_local! {
    /// Test clock for the `updated_at` stamp (golden replays); `None` = wall clock.
    pub static STAMP_CLOCK: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// `patchVmRecord` stamps `updated_at = new Date().toISOString()` on every write.
fn stamp(vm: &mut Value) {
    let ms = STAMP_CLOCK.with(|c| c.get()).unwrap_or_else(js::now_ms);
    vm["updated_at"] = json!(js::iso_from_ms(ms));
}

fn subscription_update_inner(
    vm: &mut Value,
    profile: &Value,
    account_uuid: Option<&str>,
    org_uuid: Option<&str>,
) -> (bool, bool) {
    let id = flatten_oauth_identity(profile);
    if id.subscription_type.is_none()
        && id.email.is_none()
        && id.account_uuid.is_none()
        && id.org_uuid.is_none()
    {
        return (true, false);
    }
    let verified = verified_plan(vm).is_some();
    let c = claude_mut(vm);
    for (key, expected, incoming) in [
        ("account_uuid", account_uuid, id.account_uuid.as_deref()),
        ("org_uuid", org_uuid, id.org_uuid.as_deref()),
    ] {
        let current = c
            .get(key)
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        if expected.is_some_and(|id| !id.is_empty() && Some(id) != current)
            || current.zip(incoming).is_some_and(|(old, new)| old != new)
        {
            return (false, false);
        }
    }
    let mut changed = false;
    if !verified && let Some(t) = id.subscription_type {
        c.insert("subscription_type".into(), json!(t));
        c.insert(
            "rate_limit_tier".into(),
            id.rate_limit_tier
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        changed = true;
    }
    if let Some(e) = &id.email {
        if c.get("email").and_then(Value::as_str) != Some(e.as_str()) {
            c.insert("email".into(), json!(e));
            changed = true;
        }
    }
    if let Some(a) = &id.account_uuid {
        if !truthy(c.get("account_uuid")) {
            c.insert("account_uuid".into(), json!(a));
            changed = true;
        }
    }
    if let Some(o) = &id.org_uuid {
        if !truthy(c.get("org_uuid")) {
            c.insert("org_uuid".into(), json!(o));
            changed = true;
        }
    }
    (true, changed)
}

/// `persistVmSubscriptionProfile(project, id, profile)` on the record → the saved profile.
pub fn subscription_profile_update(
    vm: &mut Value,
    profile: &Value,
    verified_usage: bool,
) -> Option<Value> {
    let identity = |key: &str| {
        profile
            .get(key)?
            .as_str()
            .filter(|id| !id.trim().is_empty())
    };
    let account = identity("account_uuid")?;
    let organization = identity("org_uuid")?;
    let observed = profile
        .get("observed_at")?
        .as_f64()
        .filter(|f| f.fract() == 0.0 && *f > 0.0 && *f <= 9_007_199_254_740_991.0)?;
    let sub = normalize_subscription_type(profile.get("subscription_type"))?;
    let bound =
        |record: &Value| record["account_uuid"] == account && record["org_uuid"] == organization;
    if !bound(&vm["claude"]) {
        return None;
    }
    let prev = &vm["claude"]["subscription_profile"];
    if vm["claude"]["refreshed_at"]
        .as_str()
        .and_then(js::date_parse)
        .is_some_and(|at| at > observed as i64)
        || bound(prev)
            && prev["observed_at"]
                .as_f64()
                .is_some_and(|at| at >= observed)
    {
        return None;
    }
    let mut saved = json!({
        "account_uuid": account,
        "org_uuid": organization,
        "subscription_type": sub,
        "rate_limit_tier": profile.get("rate_limit_tier").cloned().unwrap_or(Value::Null),
        "seat_tier": profile.get("seat_tier").cloned().unwrap_or(Value::Null),
        "observed_at": js::num(observed),
    });
    if let Some(role) = profile
        .get("organization_role")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        saved["organization_role"] = json!(role);
    }
    let claude = claude_mut(vm);
    claude.insert(
        "subscription_type".into(),
        saved["subscription_type"].clone(),
    );
    claude.insert("rate_limit_tier".into(), saved["rate_limit_tier"].clone());
    if matches!(sub, "max" | "pro") {
        claude.insert("account_tier".into(), json!(sub));
        claude.insert("account_tier_source".into(), json!("profile"));
    }
    claude.insert("subscription_profile".into(), saved.clone());
    if verified_usage {
        recover_organization(vm, observed as i64);
    }
    stamp(vm);
    Some(saved)
}

fn recover_organization(vm: &mut Value, observed: i64) {
    if (vm["unschedulable"].is_null() && vm["auto_stop"].is_null())
        || vm["status"] != "running"
        || !crate::monitor::has_credential_presence(vm.get("claude"))
        || ["refresh_error", "revoked_at"]
            .iter()
            .any(|key| truthy(vm.get(*key)) || truthy(vm["claude"].get(*key)))
    {
        return;
    }
    let older = |at: &Value| {
        at.as_str()
            .and_then(js::date_parse)
            .is_some_and(|ms| ms < observed)
    };
    let park = &vm["unschedulable"];
    if !park.is_null() && (park["reason"] != "organization_disabled" || !older(&park["at"])) {
        return;
    }
    if park["detail"]["account_id"].as_str().is_some_and(|id| {
        vm["claude"]["account_uuid"] != id
            && vm2_sched_helpers::claude::account_session_key_for_vm(vm) != id
    }) {
        return;
    }
    let stop = &vm["auto_stop"];
    if !stop.is_null() {
        let at = match stop["state"].as_str() {
            Some("completed") => &stop["stopped_at"],
            Some("pending") => &stop["detected_at"],
            _ => return,
        };
        if stop["reason"] != "organization_disabled" || !older(at) {
            return;
        }
    }
    if !park.is_null() {
        crate::revocation::apply_clear_unschedulable(vm, "recover_ok", observed);
    }
    if let Some(record) = vm.as_object_mut() {
        record.shift_remove("auto_stop");
    }
}

/// `persistAccountTier(project, id, tier, { source })` on the record (with `ensureSlotSubscriptionType`
/// for profile / usage sources) → changed.
pub fn account_tier_update(vm: &mut Value, tier: &str, source: &str, home: &Path) -> bool {
    let key = tier.to_lowercase();
    if key != "pro" && key != "max" {
        return false;
    }
    // A profile read before the saved one, or one without its organization, does not outrank it.
    if source == "profile" && verified_plan(vm).is_some_and(|plan| plan != key) {
        return false;
    }
    let c = vm.get("claude").cloned().unwrap_or(json!({}));
    if c.get("account_tier_source") == Some(&json!("profile"))
        && source != "profile"
        && source != "usage"
    {
        return false;
    }
    if source == "profile" || source == "usage" {
        let _ =
            crate::credfile::ensure_slot_subscription_type(home, Some(&json!(key)), Some(source));
    }
    let has_machine = vm.get("machine").is_some_and(Value::is_object);
    let disk = vm
        .get("machine")
        .and_then(|m| m.get("disk_gb"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let kvm = vm.get("runtime").and_then(|r| r.get("type")) == Some(&json!("kvm"));
    let bump = key == "max" && (has_machine || kvm) && disk < VM_DISK_GB_MAX_TIER;
    let same_src = c
        .get("account_tier_source")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        == Some(source);
    if c.get("account_tier").and_then(Value::as_str) == Some(key.as_str()) && same_src && !bump {
        return false;
    }
    let cm = claude_mut(vm);
    cm.insert("account_tier".into(), json!(key));
    cm.insert("account_tier_source".into(), json!(source));
    if bump {
        let mut m = vm
            .get("machine")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        m.insert("disk_gb".into(), json!(VM_DISK_GB_MAX_TIER));
        vm["machine"] = Value::Object(m);
    }
    stamp(vm);
    true
}

/// quota-tiers.mjs:54 `clampConcurrency(n, fallback)` / :61 `clampRpm(n, fallback)` as `normalizeTiers`
/// applies them to one tier field: `Number(v)` (null → 0, absent → NaN), non-finite or negative →
/// the tier default, else `Math.min(cap, Math.round(v))`.
fn clamp_tier_number(v: Option<&Value>, fallback: f64, cap: f64) -> f64 {
    let n = js::to_number(v);
    if !n.is_finite() || n < 0.0 {
        return fallback;
    }
    // `Math.round` of a non-negative double = round half up = `f64::round` here.
    cap.min(n.round())
}

/// Capacity follows the current plan at resolution time. Only RPM still needs a cached value.
pub fn sync_tier_concurrency(
    routing: &Value,
    vm: &Value,
    tier: &str,
    apply: &mut dyn FnMut(Option<f64>, Option<f64>),
) -> bool {
    if tier != "pro" && tier != "max" && tier != "default" {
        return false;
    }
    let tiers = routing.get("tiers");
    let t = tiers.and_then(|t| t.get(tier));
    let pol = vm.get("policy");
    let mut changed = false;
    let mut rpm = None;
    if !truthy(js::get(pol, "rpmOverride")) {
        let next = clamp_tier_number(js::get(t, "max_rpm"), 0.0, 1e6);
        let cur = js::to_number(Some(
            js::get(pol, "maxRpm")
                .filter(|v| !v.is_null())
                .unwrap_or(&json!(0)),
        ));
        if cur != next {
            rpm = Some(next);
            changed = true;
        }
    }
    if changed {
        apply(None, rpm);
    }
    changed
}
