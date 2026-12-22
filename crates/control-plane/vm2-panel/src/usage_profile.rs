//! PANELGAPS (P3-07): first-run usage profiles, port of src/lib/admin/usage-profile.mjs.
//! `personal` opens slot quota to the panel maximum and turns the risk gates off; `relay` writes
//! the shipped quota and risk defaults back. Only the fields named here change.

use serde_json::{Map, Value, json};
use vm2_core::routing::capacity::STANDARD;

/// `USAGE_PROFILES`.
pub const USAGE_PROFILES: [&str; 2] = ["personal", "relay"];

/// quota-tiers.mjs `DEFAULT_TIER_POLICIES` (the four fields the profile copies), in key order.
const DEFAULT_TIERS: [(&str, &str, f64, f64, f64); 3] = [
    ("default", "anthropic_pro", 0.0, 0.85, 0.8),
    ("pro", "anthropic_pro", 0.0, 0.85, 0.8),
    ("max", "anthropic_max", 0.0, 0.95, 0.95),
];

/// `normalizeUsageProfile(value)`.
pub fn normalize_usage_profile(v: Option<&Value>) -> Option<&'static str> {
    match v.and_then(Value::as_str) {
        Some("personal") => Some("personal"),
        Some("relay") => Some("relay"),
        _ => None,
    }
}

fn n(x: f64) -> Value {
    vm2_core::jscompat_local::json::num(x)
}

/// `tierPatch(source)`.
fn tier_patch(personal: bool) -> Value {
    let mut out = Map::new();
    for (key, plan, rpm, l5, l7) in DEFAULT_TIERS {
        let row = if personal {
            json!({ "max_concurrency": 256, "max_rpm": 0, "limit_5h": 1, "limit_7d": 1 })
        } else {
            json!({ "max_concurrency": STANDARD[plan]["max_concurrency"], "max_rpm": n(rpm), "limit_5h": n(l5), "limit_7d": n(l7) })
        };
        out.insert(key.into(), row);
    }
    Value::Object(out)
}

/// `routingPatchForProfile(mode)`: the fragment passed to `persistRoutingPatch`.
pub fn routing_patch_for_profile(mode: &str) -> Option<Value> {
    let personal = match mode {
        "personal" => true,
        "relay" => false,
        _ => return None,
    };
    // `{ ...OPENAI_QUOTA_DEFAULTS, max_concurrency: 256 }` keeps the key order of the defaults.
    let codex = json!({
        "limit_5h": 1,
        "limit_7d": 1,
        "max_concurrency": if personal { json!(256) } else { STANDARD["openai_plus"]["max_concurrency"].clone() },
        "max_rpm": 0,
        "max_sessions": 0,
    });
    let concurrency = if personal {
        json!({ "default_max_per_account": 256, "fable_max_per_account": 256, "default_max_rpm": 0 })
    } else {
        json!({ "default_max_per_account": STANDARD["anthropic_pro"]["max_concurrency"], "fable_max_per_account": STANDARD["anthropic_max"]["max_concurrency"], "default_max_rpm": 0 })
    };
    Some(json!({
        "quota": { "block_on_5h": !personal, "block_on_7d": !personal },
        "concurrency": concurrency,
        "tiers": tier_patch(personal),
        "codex": { "quota": codex },
    }))
}

/// `riskPatchForProfile(mode)`.
pub fn risk_patch_for_profile(mode: &str) -> Option<Value> {
    let personal = match mode {
        "personal" => true,
        "relay" => false,
        _ => return None,
    };
    Some(json!({
        "distill": { "enabled": !personal },
        "jev": {
            "enabled": false,
            "hard_regex_enabled": !personal,
            "safety_threshold": if personal { n(0.0) } else { n(vm2_review::jev::config::POLICY_NOUL) },
        },
        "refusal": {
            "enabled": !personal,
            "similarity_enabled": !personal,
            "device_block_enabled": !personal,
        },
    }))
}

/// rev69 PANEL-2 (deliberate difference from usage-profile.mjs:91-122): both profiles write
/// `jev.enabled = false` and a fixed `safety_threshold`, and reset concurrency / tier / quota /
/// refusal guards. Node lets one click on the 首次使用 page do that to a running deployment; here
/// a profile is refused, nothing written, while a JEV intercept is switched on (a configured
/// deployment: its threshold and guards were chosen on the risk page). A fresh install (no JEV
/// row, or JEV off) applies the profile exactly like Node.
async fn configured_jev_blocks_profile(d: &crate::p5::P5Deps) -> Option<String> {
    let stored = match d
        .store
        .settings()
        .get(vm2_review::jev::config::JEV_SETTING)
        .await
    {
        Ok(v) => v,
        // Unknown state: do not overwrite what may be a live configuration.
        Err(e) => return Some(format!("无法读取 JEV 设置，用途模式未应用：{e}")),
    };
    let on = stored
        .as_ref()
        .and_then(|v| v.get("enabled"))
        .is_some_and(|v| v == &Value::Bool(true));
    on.then(|| {
        "JEV 拦截已开启：用途模式会关闭拦截、重置阈值、并发和风控开关，请到风控和路由页面单独调整。"
            .to_owned()
    })
}

/// `applyUsageProfile({ mode, persistRouting, settings, distillFile, setDistill })` over the P5
/// runtime (routing runtime, settings store, distill file). `Err` = the `invalid_profile`
/// message. Order as in Node: routing, distill, JEV, refusal guards.
pub async fn apply_usage_profile(d: &crate::p5::P5Deps, mode: &str) -> Result<(), String> {
    let Some(routing_patch) = routing_patch_for_profile(mode) else {
        return Err("mode 必须是 personal 或 relay".into());
    };
    let risk = risk_patch_for_profile(mode).unwrap_or_default();
    let Some(routing) = d.routing.as_ref() else {
        return Err("usage profiles are not available".into());
    };
    if let Some(reason) = configured_jev_blocks_profile(d).await {
        return Err(reason);
    }
    routing.persist_patch(&routing_patch).await?;
    crate::handlers::risk::save_distill_rules(d, &risk["distill"])
        .map_err(|()| "distill rules write failed".to_owned())?;
    crate::handlers::risk::apply_jev_settings(d, &risk["jev"])
        .await
        .map_err(|problems| problems.join("；"))?;
    crate::handlers::risk::apply_refusal_settings(d, &risk["refusal"])
        .await
        .map_err(|problems| problems.join("；"))?;
    Ok(())
}
