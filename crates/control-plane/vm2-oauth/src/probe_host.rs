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
    let c = claude_mut(vm);
    let cur_a = c
        .get("account_uuid")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let cur_o = c.get("org_uuid").and_then(Value::as_str).map(str::to_owned);
    let cur = |k: &str| {
        if k == "account_uuid" {
            cur_a.clone()
        } else {
            cur_o.clone()
        }
    };
    if let Some(a) = account_uuid.filter(|s| !s.is_empty()) {
        if cur("account_uuid").as_deref() != Some(a) {
            return (false, false);
        }
    }
    if let Some(o) = org_uuid.filter(|s| !s.is_empty()) {
        if cur("org_uuid").as_deref() != Some(o) {
            return (false, false);
        }
    }
    if let (Some(n), Some(cur_a)) = (
        &id.account_uuid,
        cur("account_uuid").filter(|s| !s.is_empty()),
    ) {
        if *n != cur_a {
            return (false, false);
        }
    }
    let mut changed = false;
    if let Some(t) = id.subscription_type {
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
pub fn subscription_profile_update(vm: &mut Value, profile: &Value) -> Option<Value> {
    let a = profile
        .get("account_uuid")
        .filter(|v| truthy(Some(v)))?
        .clone();
    let o = profile.get("org_uuid").filter(|v| truthy(Some(v)))?.clone();
    let observed = profile
        .get("observed_at")?
        .as_f64()
        .filter(|f| f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0)?;
    let sub = normalize_subscription_type(profile.get("subscription_type"))?;
    let c = vm.get("claude");
    if js::get(c, "account_uuid") != Some(&a) || js::get(c, "org_uuid") != Some(&o) {
        return None;
    }
    let prev = js::get(c, "subscription_profile");
    if js::get(prev, "account_uuid") == Some(&a)
        && js::get(prev, "org_uuid") == Some(&o)
        && js::get(prev, "observed_at")
            .and_then(Value::as_f64)
            .is_some_and(|p| p >= observed)
    {
        return None;
    }
    let saved = json!({
        "account_uuid": a,
        "org_uuid": o,
        "subscription_type": sub,
        "rate_limit_tier": profile.get("rate_limit_tier").cloned().unwrap_or(Value::Null),
        "seat_tier": profile.get("seat_tier").cloned().unwrap_or(Value::Null),
        "observed_at": js::num(observed),
    });
    claude_mut(vm).insert("subscription_profile".into(), saved.clone());
    stamp(vm);
    Some(saved)
}

/// `persistAccountTier(project, id, tier, { source })` on the record (with `ensureSlotSubscriptionType`
/// for profile / usage sources) → changed.
pub fn account_tier_update(vm: &mut Value, tier: &str, source: &str, home: &Path) -> bool {
    let key = tier.to_lowercase();
    if key != "pro" && key != "max" {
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

/// `syncTierConcurrencyIfInherited({ vm, tier, routingConfig, applyVmConcurrency, applyVmRpm })`: calls
/// `apply(Some(concurrency), Some(rpm))` for the drifted non-overridden values → changed. The tier
/// value is read through `normalizeTiers` (TIERCONC-1: rounded, capped at 256 / 1e6, a negative
/// or non-numeric value falls back to the tier default, `null` reads as 0).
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
    let (dc, dr) = match tier {
        "max" => (4.0, 0.0),
        _ => (2.0, 0.0),
    };
    let pol = vm.get("policy");
    let mut changed = false;
    let mut conc = None;
    let mut rpm = None;
    if !truthy(js::get(pol, "concurrencyOverride")) {
        let next = clamp_tier_number(js::get(t, "max_concurrency"), dc, 256.0);
        if js::to_number(js::get(pol, "maxConcurrency")) != next {
            conc = Some(next);
            changed = true;
        }
    }
    if !truthy(js::get(pol, "rpmOverride")) {
        let next = clamp_tier_number(js::get(t, "max_rpm"), dr, 1e6);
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
        apply(conc, rpm);
    }
    changed
}
