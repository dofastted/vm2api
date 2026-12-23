//! `normalizeTiers` (quota-tiers.mjs:90), the only routing-config normalizer the scheduler
//! topology builder reads. Lifted from vm2-panel `routing/config.rs` (tiers section) so vm2-schedcfg
//! does not depend on the panel crate; output key order is Node's.

use super::js::*;
use serde_json::{Value, json};

// ------------------------------------------------------------------------------ tiers

const TIER_KEYS: [&str; 3] = ["default", "pro", "max"];

fn tier_default(key: &str) -> (f64, f64, f64, f64) {
    // (max_concurrency, limit_5h, limit_7d, warn_ratio)
    match key {
        "max" => (
            vm2_core::routing::capacity::STANDARD["anthropic_max"]["max_concurrency"]
                .as_f64()
                .expect("standard concurrency"),
            0.95,
            0.95,
            0.85,
        ),
        _ => (
            vm2_core::routing::capacity::STANDARD["anthropic_pro"]["max_concurrency"]
                .as_f64()
                .expect("standard concurrency"),
            0.85,
            0.8,
            0.75,
        ),
    }
}

/// quota-tiers.mjs:48 `clampRatio`.
fn clamp_ratio(v: Js<'_>, fb: f64) -> f64 {
    let n = to_number(v);
    if !n.is_finite() {
        return fb;
    }
    1f64.min(0.3f64.max(n))
}

fn clamp_capped(v: Js<'_>, fb: f64, cap: f64) -> f64 {
    let n = to_number(v);
    if !n.is_finite() || n < 0.0 {
        return fb;
    }
    cap.min(round(n))
}

/// `a ?? b` over property reads.
fn coalesce<'a>(a: Js<'a>, b: Js<'a>) -> Js<'a> {
    if is_nullish(a) { b } else { a }
}

/// quota-tiers.mjs:90 `normalizeTiers(raw)`.
pub fn normalize_tiers(raw: Js<'_>) -> Value {
    let src = raw.filter(|v| is_objlike(Some(v)));
    let mut out = Obj::new();
    for key in TIER_KEYS {
        let t = prop(src, key).filter(|v| is_objlike(Some(v)));
        let (conc, l5, l7, warn) = tier_default(key);
        let limit5 = clamp_ratio(coalesce(prop(t, "limit_5h"), prop(t, "safety_ratio")), l5);
        let limit7 = clamp_ratio(
            coalesce(
                prop(t, "limit_7d"),
                coalesce(prop(t, "weekly_safety_ratio"), prop(t, "weekly_ratio")),
            ),
            l7,
        );
        let mut w = clamp_ratio(prop(t, "warn_ratio"), warn);
        if w > limit5 {
            w = limit5;
        }
        out.insert(
            key.into(),
            json!({
                "max_concurrency": num(clamp_capped(prop(t, "max_concurrency"), conc, 256.0)),
                "max_rpm": num(clamp_capped(prop(t, "max_rpm"), 0.0, 1e6)),
                "limit_5h": num(limit5),
                "limit_7d": num(limit7),
                "safety_ratio": num(limit5),
                "weekly_safety_ratio": num(limit7),
                "warn_ratio": num(w),
            }),
        );
    }
    Value::Object(out)
}
