use super::*;

pub fn cache_key(windows: &[Value]) -> String {
    if windows.is_empty() {
        return "rolling".into();
    }
    let mut exact: Vec<Value> = Vec::new();
    let mut exact_seen = std::collections::HashSet::new();
    let mut acc_rules: Vec<Value> = Vec::new();
    let mut acc_seen = std::collections::HashSet::new();
    let mut vm_rules: Vec<Value> = Vec::new();
    let mut vm_seen = std::collections::HashSet::new();
    for w in windows {
        let s = |k: &str| match w.get(k) {
            Some(v) if truthy(v) => v.clone(),
            _ => Value::Null,
        };
        let acc = win_str(w, "account_id");
        let vm = win_str(w, "vm_id");
        let (r5, r7, rf) = (s("reset_5h"), s("reset_7d"), s("reset_7d_oi"));
        if exact_seen.insert(format!("{acc}\0{vm}")) {
            exact.push(json!({
                "account_id": acc,
                "vm_id": vm,
                "reset_5h": r5,
                "reset_7d": r7,
                "reset_7d_oi": rf,
            }));
        }
        if !acc.is_empty() && acc_seen.insert(acc.clone()) {
            acc_rules.push(json!({
                "account_id": acc,
                "reset_5h": r5,
                "reset_7d": r7,
                "reset_7d_oi": rf,
            }));
        }
        if !vm.is_empty() && vm_seen.insert(vm.clone()) {
            vm_rules.push(json!({
                "vm_id": vm,
                "reset_5h": r5,
                "reset_7d": r7,
                "reset_7d_oi": rf,
            }));
        }
    }
    exact.sort_by_cached_key(|w| {
        format!(
            "{}\0{}",
            to_js_string(&w["account_id"]),
            to_js_string(&w["vm_id"])
        )
    });
    acc_rules.sort_by_cached_key(|w| to_js_string(&w["account_id"]));
    vm_rules.sort_by_cached_key(|w| to_js_string(&w["vm_id"]));
    serde_json::to_string(&json!({ "exact": exact, "acc": acc_rules, "vm": vm_rules }))
        .unwrap_or_default()
}

pub fn cache_key_at(windows: &[Value], now: i64) -> String {
    if windows.is_empty() {
        return "rolling".into();
    }
    let mut exact: Vec<Value> = Vec::new();
    let mut exact_seen = std::collections::HashSet::new();
    let mut acc_rules: Vec<Value> = Vec::new();
    let mut acc_seen = std::collections::HashSet::new();
    let mut vm_rules: Vec<Value> = Vec::new();
    let mut vm_seen = std::collections::HashSet::new();
    for w in windows {
        let w5 = extra_window_since(w.get("reset_5h"), WINDOW_5H_MS, now)
            .map(iso)
            .map(Value::String)
            .unwrap_or(Value::Null);
        let w7 = extra_window_since(w.get("reset_7d"), WINDOW_7D_MS, now)
            .map(iso)
            .map(Value::String)
            .unwrap_or(Value::Null);
        let wf = if w.get("reset_7d_oi").is_some_and(truthy) {
            Value::String(
                extra_window_since(w.get("reset_7d_oi"), WINDOW_7D_MS, now)
                    .map(iso)
                    .unwrap_or_else(|| "rolling".into()),
            )
        } else {
            Value::Null
        };
        let acc = win_str(w, "account_id");
        let vm = win_str(w, "vm_id");
        if exact_seen.insert(format!("{acc}\0{vm}")) {
            exact.push(json!({
                "account_id": acc,
                "vm_id": vm,
                "w5": w5,
                "w7": w7,
                "wf": wf,
            }));
        }
        if !acc.is_empty() && acc_seen.insert(acc.clone()) {
            acc_rules.push(json!({
                "account_id": acc,
                "w5": w5,
                "w7": w7,
                "wf": wf,
            }));
        }
        if !vm.is_empty() && vm_seen.insert(vm.clone()) {
            vm_rules.push(json!({
                "vm_id": vm,
                "w5": w5,
                "w7": w7,
                "wf": wf,
            }));
        }
    }
    exact.sort_by_cached_key(|w| {
        format!(
            "{}\0{}",
            to_js_string(&w["account_id"]),
            to_js_string(&w["vm_id"])
        )
    });
    acc_rules.sort_by_cached_key(|w| to_js_string(&w["account_id"]));
    vm_rules.sort_by_cached_key(|w| to_js_string(&w["vm_id"]));
    serde_json::to_string(&json!({ "exact": exact, "acc": acc_rules, "vm": vm_rules }))
        .unwrap_or_default()
}
