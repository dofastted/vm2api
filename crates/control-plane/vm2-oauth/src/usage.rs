//! Official `/api/oauth/usage` interpretation (oauth/usage-interpret.mjs, all exports) and the worker fallback
//! fetch (`kin-worker oauth usage`, read-only; the coordinator refreshes first when the grant is due).
//! The CRAG-kernel-first probe orchestration and the Fable entitlement hop (crs-usage-probe.mjs) stay with the
//! data plane package.

use serde_json::{Value, json};

use crate::js::{self, truthy};
use crate::refresh::{RefreshCoordinator, SlotRef};
use crate::worker::{WorkerCall, WorkerOp};

pub fn raw_number(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(other) => {
            let n = js::to_number(Some(other));
            n.is_finite().then_some(n)
        }
    }
}

pub fn norm_usage_percent(v: Option<&Value>) -> Option<f64> {
    let n = raw_number(v)?;
    (n >= 0.0).then(|| (n / 100.0).min(4.0))
}

pub fn norm_legacy_mixed(v: Option<&Value>) -> Option<f64> {
    let n = raw_number(v)?;
    (n >= 0.0).then(|| if n > 1.5 { n / 100.0 } else { n })
}

pub fn status_from_used_frac(u: Option<f64>) -> Option<&'static str> {
    let u = u?;
    Some(if u >= 1.0 {
        "rejected"
    } else if u >= 0.85 {
        "allowed_warning"
    } else {
        "allowed"
    })
}

fn opt_num(v: Option<f64>) -> Value {
    v.map(js::num).unwrap_or(Value::Null)
}

/// `fableScopeText(item)`.
pub fn fable_scope_text(item: &Value) -> String {
    if !item.is_object() && !item.is_array() {
        return String::new();
    }
    let scope = item.get("scope");
    let model = js::get(scope, "model");
    let model_obj = model.filter(|m| m.is_object() || m.is_array());
    let model_str = match (model, item.get("model")) {
        (Some(Value::String(s)), _) => s.clone(),
        (_, Some(Value::String(s))) => s.clone(),
        _ => String::new(),
    };
    let item_model = item.get("model").filter(|m| m.is_object() || m.is_array());
    let last = item_model
        .map(|m| js::str_or_empty(js::or(&[m.get("id"), m.get("display_name")])))
        .unwrap_or_default();
    [
        js::get(model_obj, "display_name"),
        js::get(model_obj, "id"),
        js::get(model_obj, "name"),
        js::get(scope, "display_name"),
        js::get(scope, "id"),
        item.get("display_name"),
        item.get("name"),
        Some(&Value::String(model_str)),
        Some(&Value::String(last)),
    ]
    .into_iter()
    .filter(|v| truthy(*v))
    .map(|v| js::to_string(v))
    .collect::<Vec<_>>()
    .join(" ")
}

fn fable_catalog(data: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    for k in ["limits", "model_scoped"] {
        if let Some(Value::Array(a)) = data.get(k) {
            out.extend(a.iter().cloned());
        }
    }
    out
}

fn mentions_fable(s: &str) -> bool {
    s.to_lowercase().contains("fable")
}

pub fn usage_has_fable_model(data: &Value) -> bool {
    if !data.is_object() && !data.is_array() {
        return false;
    }
    if truthy(data.get("seven_day_overage_included"))
        || truthy(data.get("seven_day_oi"))
        || truthy(data.get("seven_day_fable"))
    {
        return true;
    }
    fable_catalog(data)
        .iter()
        .any(|i| (i.is_object() || i.is_array()) && mentions_fable(&fable_scope_text(i)))
}

pub fn usage_fable_presence(data: &Value) -> Option<bool> {
    if !data.is_object() && !data.is_array() {
        return None;
    }
    if usage_has_fable_model(data) {
        return Some(true);
    }
    let null_key = |k: &str| data.get(k) == Some(&Value::Null);
    if matches!(data.get("limits"), Some(Value::Array(_)))
        || matches!(data.get("model_scoped"), Some(Value::Array(_)))
        || null_key("seven_day_oi")
        || null_key("seven_day_fable")
        || null_key("seven_day_overage_included")
    {
        return Some(false);
    }
    None
}

fn view_window(raw_win: Option<&Value>, legacy: bool) -> Value {
    let Some(w) = raw_win.filter(|w| truthy(Some(w)) && (w.is_object() || w.is_array())) else {
        return Value::Null;
    };
    let util_src = match w.get("utilization") {
        Some(v) if !v.is_null() => Some(v),
        _ => w.get("percent"),
    };
    let raw = raw_number(util_src);
    let resets_at = js::or(&[
        w.get("resets_at"),
        w.get("resetsAt"),
        w.get("reset"),
        w.get("reset_at"),
    ])
    .filter(|v| truthy(Some(v)))
    .cloned();
    let raw_status = w.get("status").filter(|v| truthy(Some(v))).cloned();
    if raw.is_none() && resets_at.is_none() && raw_status.is_none() {
        return Value::Null;
    }
    let raw_v = raw.map(js::num).unwrap_or(Value::Null);
    let utilization = if legacy {
        norm_legacy_mixed(Some(&raw_v))
    } else {
        norm_usage_percent(Some(&raw_v))
    };
    let used = utilization.map(|u| js::round(u * 1000.0) / 10.0);
    let remain = used.map(|u| (js::round((100.0 - u) * 10.0) / 10.0).max(0.0));
    json!({
        "raw": raw_v,
        "utilization": opt_num(utilization),
        "utilization_pct": opt_num(used),
        "used_pct": opt_num(used),
        "remain_pct": opt_num(remain),
        "resets_at": resets_at.unwrap_or(Value::Null),
        "status": raw_status.unwrap_or_else(|| status_from_used_frac(utilization).map(|s| json!(s)).unwrap_or(Value::Null)),
    })
}

fn fable_from_limits(data: &Value, legacy: bool) -> Value {
    let direct = js::or(&[
        data.get("seven_day_overage_included"),
        data.get("seven_day_oi"),
        data.get("seven_day_fable"),
    ]);
    if truthy(direct) {
        return view_window(direct, legacy);
    }
    if let Some(Value::Array(items)) = data.get("limits") {
        for item in items {
            if !truthy(Some(item)) || !(item.is_object() || item.is_array()) {
                continue;
            }
            let kind =
                js::str_or_empty(js::or(&[item.get("kind"), item.get("type")])).to_lowercase();
            let scoped =
                kind == "weekly_scoped" || kind == "seven_day_overage_included" || kind == "7d_oi";
            if !scoped || !mentions_fable(&fable_scope_text(item)) {
                continue;
            }
            return view_window(Some(item), legacy);
        }
    }
    Value::Null
}

fn extra_view(data: &Value, legacy: bool) -> Value {
    let Some(extra) = js::or(&[data.get("extra_usage"), data.get("extraUsage")])
        .filter(|e| truthy(Some(e)) && (e.is_object() || e.is_array()))
    else {
        return Value::Null;
    };
    let utilization = if legacy {
        norm_legacy_mixed(extra.get("utilization"))
    } else {
        norm_usage_percent(extra.get("utilization"))
    };
    let nullish = |a: Option<&Value>, b: Option<&Value>| -> Value {
        match a {
            Some(v) if !v.is_null() => v.clone(),
            _ => b.filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
        }
    };
    json!({
        "is_enabled": truthy(Some(&nullish(extra.get("is_enabled"), extra.get("enabled")))),
        "monthly_limit": nullish(extra.get("monthly_limit"), extra.get("monthlyLimit")),
        "used_credits": nullish(extra.get("used_credits"), extra.get("usedCredits")),
        "utilization": opt_num(utilization),
        "used_pct": opt_num(utilization.map(|u| js::round(u * 1000.0) / 10.0)),
        "resets_at": js::or(&[extra.get("resets_at"), extra.get("resetsAt")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null),
        "status": js::or(&[extra.get("status"), extra.get("overage_status"), extra.get("overageStatus")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null),
    })
}

/// `interpretOfficialUsage`.
pub fn interpret_official_usage(data: &Value) -> Value {
    let five = view_window(data.get("five_hour"), false);
    let seven = view_window(data.get("seven_day"), false);
    let sonnet = view_window(data.get("seven_day_sonnet"), false);
    let extra = extra_view(data, false);
    json!({
        "ok": !five.is_null() || !seven.is_null() || !sonnet.is_null() || !extra.is_null(),
        "source": "official-cc-usage",
        "five_hour": five,
        "seven_day": seven,
        "seven_day_sonnet": sonnet,
        "seven_day_oauth_apps": view_window(data.get("seven_day_oauth_apps"), false),
        "seven_day_opus": view_window(data.get("seven_day_opus"), false),
        "extra_usage": extra,
    })
}

/// `interpretSub2apiUsage`.
pub fn interpret_sub2api_usage(data: &Value) -> Value {
    let five = view_window(data.get("five_hour"), false);
    let seven = view_window(data.get("seven_day"), false);
    let sonnet = view_window(data.get("seven_day_sonnet"), false);
    let fable = fable_from_limits(data, false);
    json!({
        "ok": !five.is_null() || !seven.is_null() || !sonnet.is_null() || !fable.is_null(),
        "source": "sub2api-oauth-usage",
        "five_hour": five,
        "seven_day": seven,
        "seven_day_sonnet": sonnet,
        "seven_day_fable": fable,
        "seven_day_oi": fable,
        "extra_usage": extra_view(data, false),
    })
}

/// `interpretKinLegacyUsage`.
pub fn interpret_kin_legacy_usage(data: &Value) -> Value {
    let five = view_window(data.get("five_hour"), true);
    let seven = view_window(data.get("seven_day"), true);
    let sonnet = view_window(data.get("seven_day_sonnet"), true);
    let oi = fable_from_limits(data, true);
    json!({
        "ok": !five.is_null() || !seven.is_null() || !sonnet.is_null() || !oi.is_null(),
        "source": "kin-legacy-mixed",
        "five_hour": five,
        "seven_day": seven,
        "seven_day_sonnet": sonnet,
        "seven_day_oi": oi,
        "extra_usage": extra_view(data, true),
    })
}

/// `compareUsageInterpretations`.
pub fn compare_usage_interpretations(data: &Value) -> Value {
    let official = interpret_official_usage(data);
    let sub2api = interpret_sub2api_usage(data);
    let legacy = interpret_kin_legacy_usage(data);
    let mut disagree = Vec::new();
    for key in ["five_hour", "seven_day", "seven_day_sonnet"] {
        let pct = |v: &Value| {
            js::get(v.get(key), "used_pct")
                .cloned()
                .unwrap_or(Value::Null)
        };
        let (a, b, c) = (pct(&official), pct(&sub2api), pct(&legacy));
        if a.is_null() && b.is_null() && c.is_null() {
            continue;
        }
        if a != c || a != b {
            let raw = [&official, &sub2api, &legacy]
                .iter()
                .map(|v| js::get(v.get(key), "raw").cloned().unwrap_or(Value::Null))
                .find(|r| !r.is_null())
                .unwrap_or(Value::Null);
            disagree.push(json!({
                "window": key,
                "raw": raw,
                "official_used_pct": a,
                "sub2api_used_pct": b,
                "kin_legacy_used_pct": c,
            }));
        }
    }
    let same = disagree
        .iter()
        .all(|r| r.get("official_used_pct") == r.get("sub2api_used_pct"));
    json!({
        "official": official,
        "sub2api": sub2api,
        "kin_legacy": legacy,
        "disagree": disagree,
        "same_official_sub2api": same,
    })
}

/// The worker fallback of the usage probe: `kin-worker oauth usage` (read-only, refresh-first when due).
pub async fn fetch_usage_via_worker(
    coordinator: &RefreshCoordinator,
    slot: &SlotRef,
    timeout_ms: u64,
) -> Value {
    coordinator
        .run_oauth_op(
            slot,
            WorkerOp::Usage,
            &WorkerCall {
                timeout_ms: Some(timeout_ms),
                ..Default::default()
            },
            true,
        )
        .await
}
