//! notify.mjs:561-1146: account classification (`classifyAccount`), the pool summary
//! (`summarizePoolAvailability`), event detection (`detectPoolNotifyEvents`) and the legacy
//! message format (`formatNotifyMessage`, `buildNotifyConsoleLink`).

use crate::js::*;
use crate::snapshot::{
    CREDENTIAL_REFRESH_FAIL, REVOKE_WORD, format_compact_account_label, js_s,
    normalize_provider_key, normalize_vm_kind, resolve_account_issue_at,
    resolve_account_plan_label, summarize_pool_overview_text,
};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

/// notify.mjs:153 `EVENT_TITLES`.
pub fn event_title(t: &str) -> Option<&'static str> {
    Some(match t {
        "pool_empty" => "账号池无可用账号",
        "pool_low" => "账号池可用偏低",
        "pool_recovered" => "账号池已恢复",
        "account_down" => "账号变为不可用",
        "account_up" => "账号恢复可用",
        "account_quota_5h" => "账号触达 5h 额度上限",
        "account_quota_7d" => "账号触达 7d 额度上限",
        "account_quota_5h_recovered" => "账号 5h 额度已恢复",
        "account_quota_7d_recovered" => "账号 7d 额度已恢复",
        "pool_quota_5h" => "分组池触达 5h 额度上限",
        "pool_quota_7d" => "分组池触达 7d 额度上限",
        "pool_quota_5h_recovered" => "分组池 5h 额度已恢复",
        "pool_quota_7d_recovered" => "分组池 7d 额度已恢复",
        "vm_down" => "VM / 节点下线",
        "digest" => "账号池汇报",
        "revoked" => "发现新吊销",
        "invalid" => "发现失效凭证",
        "test" => "账号池汇报",
        _ => return None,
    })
}

fn shanghai_day_start_ms(now: f64) -> f64 {
    date_parse(&format!("{}T00:00:00+08:00", ymd("Asia/Shanghai", now)))
}

fn is_shanghai_today(v: Option<&str>, now: f64) -> bool {
    let t = date_parse(v.unwrap_or(""));
    t.is_finite() && t >= shanghai_day_start_ms(now)
}

fn vm_online(v: &Value) -> bool {
    let s = to_js_string_or_empty(v.get("status")).to_lowercase();
    if matches!(s.as_str(), "stopped" | "dead" | "disabled") {
        return false;
    }
    if !truthy(v.get("has_token")) {
        return false;
    }
    truthy(v.get("active")) || s == "running" || s == "ok" || s.is_empty()
}

fn normalize_until_iso(v: Js<'_>) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Number(n)) => {
            let x = n.as_f64().unwrap_or(f64::NAN);
            if x.is_finite() && x > 0.0 {
                return json!(iso(x));
            }
            let p = date_parse(&number_to_string(x));
            if p.is_finite() && p > 0.0 {
                json!(iso(p))
            } else {
                Value::Null
            }
        }
        Some(other) => {
            let p = date_parse(&to_js_string(Some(other)));
            if p.is_finite() && p > 0.0 {
                json!(iso(p))
            } else {
                Value::Null
            }
        }
    }
}

fn normalize_util_pct(v: Js<'_>) -> Value {
    let Some(x) = nn(v) else { return Value::Null };
    let n = to_number(Some(x));
    if !n.is_finite() {
        return Value::Null;
    }
    num(round(if n <= 1.5 { n * 100.0 } else { n }))
}

static RE_5H: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)5h").unwrap());
static RE_7D: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)7d").unwrap());
static RE_SAFETY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)safety").unwrap());

/// `classifyAccount(v, now)`.
pub fn classify_account(v: &Value, now: f64) -> Value {
    let empty = json!({});
    let av = v
        .get("availability")
        .filter(|x| truthy(Some(x)))
        .unwrap_or(&empty);
    let cred = v
        .get("cred_status")
        .filter(|x| truthy(Some(x)))
        .unwrap_or(&empty);
    let has_token = truthy(v.get("has_token"));
    let key = if has_token {
        if truthy(av.get("key")) {
            to_js_string(av.get("key"))
        } else if truthy(cred.get("key")) {
            to_js_string(cred.get("key"))
        } else {
            "ok".into()
        }
    } else {
        "none".into()
    };
    let gated = matches!(key.as_str(), "quota" | "cool" | "warn" | "caution");
    let dead = key == "none" || key == "bad";
    let off = key == "off";
    let health = crate::health::slot_health(v);
    let usable = match nn(av.get("usable")) {
        Some(u) => truthy(Some(u)),
        None => has_token && !dead && !off,
    };
    let usable = health.as_ref().map_or(usable, |h| h.usable());
    let accept = match nn(av.get("accept")) {
        Some(u) => truthy(Some(u)),
        None => usable,
    } && (health.is_none() || usable);
    let reason = if truthy(av.get("reason")) {
        to_js_string(av.get("reason"))
    } else {
        to_js_string_or_empty(cred.get("reason"))
    };
    let status = if truthy(av.get("text")) {
        to_js_string(av.get("text"))
    } else if truthy(cred.get("text")) {
        to_js_string(cred.get("text"))
    } else if has_token {
        "可用".into()
    } else {
        "无凭证".into()
    };
    let status = health
        .as_ref()
        .and_then(|h| h.label.clone())
        .unwrap_or(status);
    let r = json!(reason);
    let st = json!(status);
    let blob = [
        Some(&r),
        Some(&st),
        v.get("schedule_disabled_reason"),
        prop(v.get("worker_credential"), "last_error"),
    ]
    .iter()
    .filter(|p| truthy(**p))
    .map(|p| to_js_string(*p))
    .collect::<Vec<_>>()
    .join(" ");
    let revoked = has_token
        && !usable
        && (CREDENTIAL_REFRESH_FAIL.is_match(&blob) || REVOKE_WORD.is_match(&blob));
    let invalid = has_token && !usable && !revoked && !off;
    let mut limited = gated;
    let mut warned = key == "caution" || key == "cool";
    let (revoked, invalid, off, banned) = match &health {
        None => (revoked, invalid, off, false),
        Some(h) => {
            use crate::health::SlotState::*;
            limited = h.state == Limited;
            warned = h.state == Valid && key == "caution";
            (
                h.revoked(),
                h.state == Invalid,
                h.state == Off,
                h.state == Banned,
            )
        }
    };
    let probed_at: Option<Value> = [
        av.get("probed_at"),
        prop(v.get("last_probe"), "at"),
        v.get("refreshed_at"),
    ]
    .into_iter()
    .find(|x| truthy(*x))
    .flatten()
    .cloned();
    let raw_window = to_js_string_or_empty(av.get("window")).to_lowercase();
    let quota_window: Option<&str> = if key == "quota" && !accept {
        if raw_window == "5h" || raw_window == "7d" {
            Some(if raw_window == "5h" { "5h" } else { "7d" })
        } else if RE_5H.is_match(&reason) {
            Some("5h")
        } else if RE_7D.is_match(&reason) {
            Some("7d")
        } else {
            None
        }
    } else {
        None
    };
    let quota_mode = quota_window.map(|_| {
        if RE_SAFETY.is_match(&reason) {
            "safety"
        } else {
            "hard"
        }
    });
    let quota_until = if quota_window.is_some() {
        normalize_until_iso(av.get("until"))
    } else {
        Value::Null
    };
    let (kplat, family) = normalize_vm_kind(v);
    let plat_raw = if truthy(v.get("platform")) {
        v.get("platform").cloned()
    } else {
        Some(json!(kplat))
    };
    let platform = normalize_provider_key(plat_raw.as_ref());
    let mut with_p = v.as_object().cloned().unwrap_or_default();
    with_p.insert("platform".into(), json!(platform));
    let plan = resolve_account_plan_label(&Value::Object(with_p));
    let (issue_at, when) = match &health {
        // A live row without a known start stays undated: probes and refreshes keep moving, so
        // using them would report the same dead account as new every day.
        Some(h) => (
            h.since.clone().filter(|_| revoked || invalid),
            h.since.clone(),
        ),
        None => {
            let issue_at = if revoked || invalid {
                resolve_account_issue_at(v)
            } else {
                None
            };
            let when = issue_at
                .clone()
                .or_else(|| probed_at.as_ref().map(|p| to_js_string(Some(p))));
            (issue_at, when)
        }
    };
    let today = is_shanghai_today(when.as_deref(), now);
    let util = |k: &str| {
        let a = nn(v.get(k)).or_else(|| prop(v.get("quota"), k));
        normalize_util_pct(a)
    };
    let mut m = Map::new();
    let mut put = |k: &str, val: Value| {
        m.insert(k.into(), val);
    };
    put("id", v.get("id").cloned().unwrap_or(Value::Null));
    put(
        "email",
        if truthy(v.get("email")) {
            v.get("email").cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        },
    );
    put("platform", json!(platform));
    put("family", json!(family));
    put("codex_kernel", json!(truthy(v.get("codex_kernel"))));
    put("plan", json!(plan));
    put(
        "revoked_at",
        if revoked {
            json!(issue_at)
        } else {
            Value::Null
        },
    );
    put(
        "invalid_at",
        if invalid {
            json!(issue_at)
        } else {
            Value::Null
        },
    );
    put("issue_at", json!(issue_at));
    put("has_token", json!(has_token));
    put("usable", json!(usable));
    put("accept", json!(accept));
    put("online", json!(vm_online(v)));
    put("revoked", json!(revoked));
    put("invalid", json!(invalid));
    put("banned", json!(banned));
    put("off", json!(off));
    put("limited", json!(limited));
    put("warned", json!(warned));
    put("quota_window", json!(quota_window));
    put("quota_mode", json!(quota_mode));
    put("quota_until", quota_until);
    put("utilization_5h_pct", util("utilization_5h"));
    put("utilization_7d_pct", util("utilization_7d"));
    put("today_revoked", json!(revoked && today));
    put("today_invalid", json!(invalid && today));
    put(
        "today_unavailable",
        json!(has_token && !usable && !(health.is_some() && off) && today),
    );
    put("status", json!(status));
    put("key", json!(key));
    put(
        "reason",
        if reason.is_empty() {
            Value::Null
        } else {
            json!(reason)
        },
    );
    Value::Object(m)
}

fn count(accts: &[Value], k: &str) -> usize {
    accts.iter().filter(|a| truthy(a.get(k))).count()
}

/// `summarizePoolAvailability(vms, now, { billing, today })`.
pub fn summarize_pool_availability(
    vms: &[Value],
    now: f64,
    billing: Option<&Value>,
    today: Option<&Value>,
) -> Value {
    let accounts: Vec<Value> = vms.iter().map(|v| classify_account(v, now)).collect();
    let with_token = count(&accounts, "has_token");
    let available = count(&accounts, "usable");
    let unavailable = accounts
        .iter()
        .filter(|a| truthy(a.get("has_token")) && !truthy(a.get("usable")) && !truthy(a.get("off")))
        .count();
    let off = accounts
        .iter()
        .filter(|a| truthy(a.get("has_token")) && truthy(a.get("off")))
        .count();
    let empty = json!({});
    let today = today.filter(|t| t.is_object()).unwrap_or(&empty);
    let billing = billing.filter(|t| t.is_object()).unwrap_or(&empty);
    let bt = billing.get("today");
    let cost = num_or(
        nn(today.get("total_cost")).or_else(|| prop(bt, "total_cost")),
        0.0,
    );
    let req = num_or(
        nn(today.get("requests")).or_else(|| prop(bt, "requests")),
        0.0,
    );
    let tok = match nn(today.get("tokens")) {
        Some(t) => to_number(Some(t)),
        None => {
            let a = num0(today.get("input_tokens")) + num0(today.get("output_tokens"));
            if a != 0.0 && !a.is_nan() {
                a
            } else {
                num0(prop(bt, "input_tokens")) + num0(prop(bt, "output_tokens"))
            }
        }
    };
    let n = |c: usize| json!(c);
    json!({
        "at": iso(now),
        "total": n(accounts.len()),
        "with_token": n(with_token),
        "available": n(available),
        "unavailable": n(unavailable),
        "off": n(off),
        "online": n(count(&accounts, "online")),
        "revoked": n(count(&accounts, "revoked")),
        "invalid": n(count(&accounts, "invalid")),
        "today_revoked": n(count(&accounts, "today_revoked")),
        "today_invalid": n(count(&accounts, "today_invalid")),
        "today_unavailable": n(count(&accounts, "today_unavailable")),
        "limited": n(count(&accounts, "limited")),
        "warned": n(count(&accounts, "warned")),
        "no_token": n(accounts.iter().filter(|a| !truthy(a.get("has_token"))).count()),
        "today": {
            "requests": num(req),
            "tokens": num(tok),
            "cost": num(cost),
            "errors": num(num0(today.get("errors"))),
            "status_429": num(num0(today.get("status_429"))),
            "status_529": num(num0(today.get("status_529"))),
            "sla": match nn(today.get("sla")) { Some(s) => num(to_number(Some(s))), None => Value::Null },
        },
        "accounts": accounts,
    })
}

/// Ordered id → account map (`accountMap`, later rows win but keep the first slot).
fn account_map(snap: Option<&Value>) -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = Vec::new();
    for row in arr(snap.and_then(|s| s.get("accounts"))) {
        let k = id_key(row.get("id"));
        if let Some(p) = out.iter().position(|(x, _)| *x == k) {
            out[p].1 = row.clone();
        } else {
            out.push((k, row.clone()));
        }
    }
    out
}

/// A Map key for a JS value (strings and numbers kept distinct like `Map`).
pub fn id_key(v: Js<'_>) -> String {
    match v {
        None => "u:".into(),
        Some(Value::String(s)) => format!("s:{s}"),
        Some(other) => format!("v:{other}"),
    }
}

fn get_acc<'a>(m: &'a [(String, Value)], id: Js<'_>) -> Option<&'a Value> {
    let k = id_key(id);
    m.iter().find(|(x, _)| *x == k).map(|(_, v)| v)
}

fn norm_enum(v: Js<'_>, allowed: &[&str], fallback: &str) -> String {
    let s = match v {
        None | Some(Value::Null) => String::new(),
        Some(x) => to_js_string(Some(x)),
    }
    .trim()
    .to_lowercase();
    if allowed.contains(&s.as_str()) {
        s
    } else {
        fallback.into()
    }
}

fn clamp_int(v: Js<'_>, min: f64, max: f64, fallback: f64) -> f64 {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(_)) => fallback,
        Some(Value::String(s)) if s.trim().is_empty() => fallback,
        Some(x) => {
            let n = to_number(Some(x));
            if !n.is_finite() {
                return fallback;
            }
            round(n).max(min).min(max)
        }
    }
}

fn evt(t: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("type".into(), json!(t));
    m.insert("title".into(), json!(event_title(t)));
    m
}

/// `detectPoolNotifyEvents(prev, next, cfg)`.
pub fn detect_pool_notify_events(
    prev: Option<&Value>,
    next: Option<&Value>,
    cfg: &Value,
) -> Vec<Value> {
    let Some(next) = next else { return Vec::new() };
    let mut events: Vec<Value> = Vec::new();
    let min = {
        let m = cfg.get("min_available");
        if truthy(m) { to_number(m) } else { 1.0 }
    };
    let defaults = json!({});
    let ev = cfg
        .get("events")
        .filter(|e| truthy(Some(e)))
        .unwrap_or(&defaults);
    let on = |k: &str| truthy(ev.get(k));
    let prev_avail = prev
        .and_then(|p| nn(p.get("available")))
        .map(|v| to_number(Some(v)));
    let next_avail = to_number(next.get("available"));
    let with_token = to_number(next.get("with_token"));
    let push = |events: &mut Vec<Value>, m: Map<String, Value>| events.push(Value::Object(m));
    if on("pool_empty") && with_token > 0.0 && next_avail == 0.0 && prev_avail != Some(0.0) {
        let mut m = evt("pool_empty");
        m.insert(
            "available".into(),
            next.get("available").cloned().unwrap_or(Value::Null),
        );
        m.insert(
            "with_token".into(),
            next.get("with_token").cloned().unwrap_or(Value::Null),
        );
        push(&mut events, m);
    }
    if on("pool_low")
        && next_avail > 0.0
        && next_avail < min
        && (prev_avail.is_none() || prev_avail.is_some_and(|p| p >= min || p == 0.0))
    {
        let mut m = evt("pool_low");
        m.insert(
            "available".into(),
            next.get("available").cloned().unwrap_or(Value::Null),
        );
        m.insert("min_available".into(), num(min));
        m.insert(
            "with_token".into(),
            next.get("with_token").cloned().unwrap_or(Value::Null),
        );
        push(&mut events, m);
    }
    if on("pool_recovered") && prev.is_some() {
        // `undefined < min` is false; `undefined === 0` is false.
        let was_bad = prev_avail.is_some_and(|p| p == 0.0 || p < min);
        let now_ok = next_avail > 0.0 && next_avail >= min;
        if was_bad && now_ok {
            let mut m = evt("pool_recovered");
            m.insert(
                "available".into(),
                next.get("available").cloned().unwrap_or(Value::Null),
            );
            m.insert(
                "with_token".into(),
                next.get("with_token").cloned().unwrap_or(Value::Null),
            );
            push(&mut events, m);
        }
    }
    if on("vm_down") {
        let prev_vms = arr(prev.and_then(|p| p.get("vms")));
        for vm in arr(next.get("vms")) {
            if vm.get("online") != Some(&Value::Bool(false)) {
                continue;
            }
            let k = id_key(vm.get("id"));
            let old = prev_vms.iter().rev().find(|o| id_key(o.get("id")) == k);
            let reason = vm.get("reason").and_then(Value::as_str);
            if old.is_some_and(|o| o.get("online") == Some(&Value::Bool(true)))
                || (old.is_none() && matches!(reason, Some("node_offline" | "kernel_faulted")))
            {
                let mut m = evt("vm_down");
                if let Some(o) = vm.as_object() {
                    for (k, v) in o {
                        m.insert(k.clone(), v.clone());
                    }
                }
                push(&mut events, m);
            }
        }
    }
    let before = account_map(prev);
    let after = account_map(Some(next));
    let t = |r: &Value, k: &str| truthy(r.get(k));
    if on("account_down") {
        for (_, row) in &after {
            if !t(row, "has_token") || t(row, "usable") || t(row, "off") {
                continue;
            }
            let old = get_acc(&before, row.get("id"));
            if old.is_none_or(|o| t(o, "usable")) {
                let mut m = evt("account_down");
                m.insert("id".into(), row.get("id").cloned().unwrap_or(Value::Null));
                m.insert(
                    "email".into(),
                    row.get("email").cloned().unwrap_or(Value::Null),
                );
                m.insert(
                    "status".into(),
                    row.get("status").cloned().unwrap_or(Value::Null),
                );
                push(&mut events, m);
            }
        }
    }
    if on("account_up") {
        for (_, row) in &after {
            if !t(row, "usable") {
                continue;
            }
            let old = get_acc(&before, row.get("id"));
            if old.is_some_and(|o| t(o, "has_token") && !t(o, "usable")) {
                let mut m = evt("account_up");
                m.insert("id".into(), row.get("id").cloned().unwrap_or(Value::Null));
                m.insert(
                    "email".into(),
                    row.get("email").cloned().unwrap_or(Value::Null),
                );
                m.insert(
                    "status".into(),
                    row.get("status").cloned().unwrap_or(Value::Null),
                );
                push(&mut events, m);
            }
        }
    }
    for kind in ["revoked", "invalid"] {
        if prev.is_some() && on(kind) {
            let added: Vec<&Value> = after
                .iter()
                .map(|(_, r)| r)
                .filter(|r| {
                    t(r, kind) && !get_acc(&before, r.get("id")).is_some_and(|o| t(o, kind))
                })
                .collect();
            if !added.is_empty() {
                let mut m = evt(kind);
                m.insert("count".into(), json!(added.len()));
                m.insert(
                    "ids".into(),
                    Value::Array(
                        added
                            .iter()
                            .map(|r| r.get("id").cloned().unwrap_or(Value::Null))
                            .collect(),
                    ),
                );
                push(&mut events, m);
            }
        }
    }
    let quota_scope = norm_enum(cfg.get("quota_scope"), &["all", "hard_only"], "all");
    let pool_mode = norm_enum(
        cfg.get("pool_quota_mode"),
        &["exhausted", "ratio", "min_available"],
        "exhausted",
    );
    let ratio_pct = clamp_int(cfg.get("pool_quota_ratio_pct"), 1.0, 100.0, 80.0);
    let min_avail = clamp_int(cfg.get("pool_quota_min_available"), 1.0, 1000.0, 1.0);
    let hit = |row: Option<&Value>, win: &str| -> bool {
        let Some(row) = row else { return false };
        if !t(row, "has_token") || !t(row, "usable") {
            return false;
        }
        if row.get("quota_window").and_then(Value::as_str) != Some(win) {
            return false;
        }
        let mode = row.get("quota_mode").and_then(Value::as_str);
        if quota_scope == "hard_only" {
            return mode == Some("hard");
        }
        mode == Some("hard") || mode == Some("safety")
    };
    for win in ["5h", "7d"] {
        let limit_ev = if win == "5h" {
            "account_quota_5h"
        } else {
            "account_quota_7d"
        };
        let rec_ev = if win == "5h" {
            "account_quota_5h_recovered"
        } else {
            "account_quota_7d_recovered"
        };
        if prev.is_some() && on(limit_ev) {
            for (_, row) in &after {
                if !hit(Some(row), win) {
                    continue;
                }
                if !hit(get_acc(&before, row.get("id")), win) {
                    let mut m = evt(limit_ev);
                    for k in ["id", "email", "status"] {
                        m.insert(k.into(), row.get(k).cloned().unwrap_or(Value::Null));
                    }
                    m.insert("window".into(), json!(win));
                    m.insert(
                        "quota_mode".into(),
                        row.get("quota_mode").cloned().unwrap_or(Value::Null),
                    );
                    m.insert(
                        "until".into(),
                        row.get("quota_until").cloned().unwrap_or(Value::Null),
                    );
                    m.insert(
                        "utilization_pct".into(),
                        row.get(if win == "5h" {
                            "utilization_5h_pct"
                        } else {
                            "utilization_7d_pct"
                        })
                        .cloned()
                        .unwrap_or(Value::Null),
                    );
                    push(&mut events, m);
                }
            }
        }
        if prev.is_some() && on(rec_ev) {
            for (_, row) in &after {
                if !t(row, "has_token") || !t(row, "usable") || hit(Some(row), win) {
                    continue;
                }
                if hit(get_acc(&before, row.get("id")), win) {
                    let mut m = evt(rec_ev);
                    for k in ["id", "email", "status"] {
                        m.insert(k.into(), row.get(k).cloned().unwrap_or(Value::Null));
                    }
                    m.insert("window".into(), json!(win));
                    push(&mut events, m);
                }
            }
        }
    }
    struct PoolEval {
        total: usize,
        limited: usize,
        accepting: usize,
        ratio_pct: f64,
        earliest: Value,
        triggered: bool,
    }
    let eval_pool = |pool: &Value, accs: &[(String, Value)], win: &str| -> PoolEval {
        let members: Vec<&Value> = arr(pool.get("member_ids"))
            .iter()
            .filter_map(|id| get_acc(accs, Some(id)))
            .filter(|r| t(r, "has_token") && t(r, "usable"))
            .collect();
        if members.is_empty() {
            return PoolEval {
                total: 0,
                limited: 0,
                accepting: 0,
                ratio_pct: 0.0,
                earliest: Value::Null,
                triggered: false,
            };
        }
        let limited: Vec<&&Value> = members.iter().filter(|r| hit(Some(r), win)).collect();
        let accepting = members
            .iter()
            .filter(|r| r.get("accept") != Some(&Value::Bool(false)))
            .count();
        let ratio = round(limited.len() as f64 / members.len() as f64 * 100.0);
        let mut triggered = false;
        if !limited.is_empty() {
            triggered = match pool_mode.as_str() {
                "exhausted" => accepting == 0,
                "ratio" => ratio >= ratio_pct,
                "min_available" => (accepting as f64) < min_avail,
                _ => false,
            };
        }
        let mut earliest: Option<f64> = None;
        for r in &limited {
            let ms = date_parse(&to_js_string_or_empty(r.get("quota_until")));
            if ms.is_finite() && earliest.is_none_or(|e| ms < e) {
                earliest = Some(ms);
            }
        }
        PoolEval {
            total: members.len(),
            limited: limited.len(),
            accepting,
            ratio_pct: ratio,
            earliest: earliest.map_or(Value::Null, |e| json!(iso(e))),
            triggered,
        }
    };
    let pools = arr(next.get("pools"));
    if !pools.is_empty() {
        let prev_pools = arr(prev.and_then(|p| p.get("pools")));
        for pool in pools {
            let pk = id_key(pool.get("id"));
            let old_pool = prev_pools.iter().rev().find(|p| id_key(p.get("id")) == pk);
            let pool_name = [pool.get("name"), pool.get("slug"), pool.get("id")]
                .into_iter()
                .find(|x| truthy(*x))
                .flatten()
                .cloned()
                .unwrap_or_else(|| pool.get("id").cloned().unwrap_or(Value::Null));
            for win in ["5h", "7d"] {
                let limit_ev = if win == "5h" {
                    "pool_quota_5h"
                } else {
                    "pool_quota_7d"
                };
                let rec_ev = if win == "5h" {
                    "pool_quota_5h_recovered"
                } else {
                    "pool_quota_7d_recovered"
                };
                let ne = eval_pool(pool, &after, win);
                let pe = prev.map(|_| eval_pool(old_pool.unwrap_or(pool), &before, win));
                let prev_trig = pe.as_ref().is_some_and(|p| p.triggered);
                if on(limit_ev) && ne.triggered && !prev_trig {
                    let mut m = evt(limit_ev);
                    m.insert(
                        "pool_id".into(),
                        pool.get("id").cloned().unwrap_or(Value::Null),
                    );
                    m.insert("pool_name".into(), pool_name.clone());
                    m.insert("window".into(), json!(win));
                    m.insert("mode".into(), json!(pool_mode));
                    m.insert("quota_scope".into(), json!(quota_scope));
                    m.insert("total".into(), json!(ne.total));
                    m.insert("limited".into(), json!(ne.limited));
                    m.insert("accepting".into(), json!(ne.accepting));
                    m.insert("ratio_pct".into(), num(ne.ratio_pct));
                    m.insert(
                        "threshold_pct".into(),
                        if pool_mode == "ratio" {
                            num(ratio_pct)
                        } else {
                            Value::Null
                        },
                    );
                    m.insert(
                        "min_available".into(),
                        if pool_mode == "min_available" {
                            num(min_avail)
                        } else {
                            Value::Null
                        },
                    );
                    m.insert("until".into(), ne.earliest.clone());
                    push(&mut events, m);
                }
                if on(rec_ev) && prev_trig && ne.total > 0 && !ne.triggered {
                    let mut m = evt(rec_ev);
                    m.insert(
                        "pool_id".into(),
                        pool.get("id").cloned().unwrap_or(Value::Null),
                    );
                    m.insert("pool_name".into(), pool_name.clone());
                    m.insert("window".into(), json!(win));
                    m.insert("total".into(), json!(ne.total));
                    m.insert("limited".into(), json!(ne.limited));
                    m.insert("accepting".into(), json!(ne.accepting));
                    push(&mut events, m);
                }
            }
        }
    }
    events
}

/// `buildNotifyConsoleLink(rawUrl)`.
pub fn build_notify_console_link(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    let no_hash = t.split('#').next().unwrap_or("").trim_end_matches('/');
    if no_hash.is_empty() {
        return String::new();
    }
    let low = no_hash.to_lowercase();
    if low.ends_with("/cc") || low.ends_with("/console") {
        return format!("{no_hash}#/cluster");
    }
    format!("{no_hash}/cc#/cluster")
}

fn shanghai_clock(v: Js<'_>, now: f64) -> String {
    // `new Date(iso || Date.now())`: a number is epoch ms, a string is parsed (invalid → Invalid Date).
    let ms = match v {
        Some(Value::Number(n)) if truthy(v) => n.as_f64().unwrap_or(f64::NAN),
        _ if truthy(v) => date_parse(&to_js_string(v)),
        _ => now,
    };
    zh_cn_clock(ms)
}

fn account_line(a: &Value) -> String {
    let label = format_compact_account_label(a);
    if truthy(a.get("status")) {
        format!("{label} · {}", to_js_string(a.get("status")))
    } else {
        label
    }
}

fn today_issue_accounts(snap: Option<&Value>) -> Vec<Value> {
    let mut rows: Vec<Value> = arr(snap.and_then(|s| s.get("accounts")))
        .iter()
        .filter(|a| {
            truthy(a.get("today_unavailable"))
                || truthy(a.get("today_invalid"))
                || truthy(a.get("today_revoked"))
        })
        .cloned()
        .collect();
    let rank = |a: &Value| {
        if truthy(a.get("today_revoked")) {
            0
        } else if truthy(a.get("today_invalid")) {
            1
        } else {
            2
        }
    };
    rows.sort_by(|a, b| {
        rank(a).cmp(&rank(b)).then_with(|| {
            let ia = to_js_string_or_empty(a.get("id"));
            let ib = to_js_string_or_empty(b.get("id"));
            // localeCompare on ids: plain ASCII ids compare like ICU root collation for our inputs.
            locale_compare(&ia, &ib)
        })
    });
    rows
}

/// `String.prototype.localeCompare` approximation for slot ids (ICU root: case-insensitive first,
/// then lowercase before uppercase).
pub fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    let la = a.to_lowercase();
    let lb = b.to_lowercase();
    la.cmp(&lb).then_with(|| b.cmp(a))
}

pub fn fmt_usd(v: Js<'_>) -> String {
    format!("${}", to_fixed(num0(v), 2))
}

pub fn fmt_tok(v: Js<'_>) -> String {
    let x = num0(v);
    if x >= 1_000_000.0 {
        return format!("{}m", to_fixed(x / 1_000_000.0, 1));
    }
    if x >= 1000.0 {
        return format!("{}k", to_fixed(x / 1000.0, 1));
    }
    number_to_string(round(x))
}

fn nn_s(v: Js<'_>, d: &str) -> String {
    match nn(v) {
        Some(x) => to_js_string(Some(x)),
        None => d.into(),
    }
}

fn or_s(v: Js<'_>, d: &str) -> String {
    if truthy(v) { to_js_string(v) } else { d.into() }
}

/// `formatNotifyMessage(event, snap, cfg, baseUrl)`; `now` stands in for `Date.now()`.
pub fn format_notify_message(
    event: &Value,
    snap: Option<&Value>,
    cfg: &Value,
    base_url: &str,
    now: f64,
) -> Value {
    let etype = event.get("type").and_then(Value::as_str).unwrap_or("");
    let title = if truthy(event.get("title")) {
        to_js_string(event.get("title"))
    } else {
        event_title(etype).unwrap_or("账号池汇报").to_owned()
    };
    let mut lines = vec![format!("【KIN】{title}")];
    let snap = snap.filter(|s| truthy(Some(s)));
    if let Some(s) = snap {
        lines.push(String::new());
        lines.push(format!(
            "凭证 {} · 可用 {} · 在线 {} · 不可用 {}{}",
            nn_s(s.get("with_token"), "0"),
            nn_s(s.get("available"), "0"),
            nn_s(s.get("online"), "0"),
            nn_s(s.get("unavailable"), "0"),
            if truthy(s.get("off")) {
                format!(" · 已关闭 {}", to_js_string(s.get("off")))
            } else {
                String::new()
            }
        ));
        let mut summary = vec![format!(
            "封禁/吊销 {}（今日 {}） · 失效 {}（今日 {}）",
            nn_s(s.get("revoked"), "0"),
            nn_s(s.get("today_revoked"), "0"),
            nn_s(s.get("invalid"), "0"),
            nn_s(s.get("today_invalid"), "0")
        )];
        // `snap.limited || 0 || snap.warned || 0 || snap.no_token || 0`
        if truthy(s.get("limited")) || truthy(s.get("warned")) || truthy(s.get("no_token")) {
            summary.push(format!(
                "限制 {} · 警告 {} · 无凭证 {} · 槽 {}",
                or_s(s.get("limited"), "0"),
                or_s(s.get("warned"), "0"),
                or_s(s.get("no_token"), "0"),
                nn_s(s.get("total"), "0")
            ));
        } else {
            summary.push(format!("槽 {}", nn_s(s.get("total"), "0")));
        }
        let empty = json!({});
        let today = s.get("today").filter(|t| truthy(Some(t))).unwrap_or(&empty);
        summary.push(format!(
            "今日 {} · {} req · {} tok",
            fmt_usd(today.get("cost")),
            or_s(today.get("requests"), "0"),
            fmt_tok(today.get("tokens"))
        ));
        let sla = match nn(today.get("sla")) {
            None => String::new(),
            Some(x) => format!(" · SLA {}%", to_fixed(to_number(Some(x)) * 100.0, 1)),
        };
        summary.push(format!(
            "错误 {} · 429 {} · 529 {}{sla}",
            or_s(today.get("errors"), "0"),
            or_s(today.get("status_429"), "0"),
            or_s(today.get("status_529"), "0")
        ));
        lines.extend(summary);
    }
    let mut details: Vec<String> = Vec::new();
    if etype == "pool_low" && truthy(event.get("min_available")) {
        details.push(format!("阈值 {}", to_js_string(event.get("min_available"))));
    }
    if truthy(event.get("id")) {
        if etype == "vm_down" {
            let email = if truthy(event.get("email")) {
                format!(" {}", to_js_string(event.get("email")))
            } else {
                String::new()
            };
            details.push(
                format!(
                    "{}{email} {}",
                    to_js_string(event.get("id")),
                    or_s(event.get("status"), "")
                )
                .trim()
                .to_owned(),
            );
        } else {
            let label = format_compact_account_label(event);
            let parts: Vec<String> = [label, or_s(event.get("status"), "")]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect();
            details.push(parts.join(" · "));
        }
    }
    if etype == "account_quota_5h" || etype == "account_quota_7d" {
        let mode = if event.get("quota_mode").and_then(Value::as_str) == Some("safety") {
            "安全线限制"
        } else {
            "硬上限 / 上游拒绝"
        };
        let pct = match nn(event.get("utilization_pct")) {
            Some(p) => format!(" · 使用率 {}%", to_js_string(Some(p))),
            None => String::new(),
        };
        details.push(format!("窗口 {} · {mode}{pct}", js_s(event.get("window"))));
        if truthy(event.get("until")) {
            details.push(format!(
                "预计重置 {}",
                shanghai_clock(event.get("until"), now)
            ));
        }
    }
    if etype == "account_quota_5h_recovered" || etype == "account_quota_7d_recovered" {
        details.push(format!("窗口 {} 额度限制已解除", js_s(event.get("window"))));
    }
    let pool_label = || {
        if truthy(event.get("pool_name")) {
            to_js_string(event.get("pool_name"))
        } else {
            js_s(event.get("pool_id"))
        }
    };
    if etype == "pool_quota_5h" || etype == "pool_quota_7d" {
        let rule = match event.get("mode").and_then(Value::as_str) {
            Some("ratio") => format!("受限比例 ≥ {}%", js_s(event.get("threshold_pct"))),
            Some("min_available") => format!("可接单成员 < {}", js_s(event.get("min_available"))),
            _ => "池内无可接单成员".into(),
        };
        details.push(format!(
            "分组池 {} · 窗口 {} · {rule}",
            pool_label(),
            js_s(event.get("window"))
        ));
        details.push(format!(
            "受限 {} / {}（{}%） · 可接单 {}",
            nn_s(event.get("limited"), "0"),
            nn_s(event.get("total"), "0"),
            nn_s(event.get("ratio_pct"), "0"),
            nn_s(event.get("accepting"), "0")
        ));
        if truthy(event.get("until")) {
            details.push(format!(
                "预计最早重置 {}",
                shanghai_clock(event.get("until"), now)
            ));
        }
    }
    if etype == "pool_quota_5h_recovered" || etype == "pool_quota_7d_recovered" {
        details.push(format!(
            "分组池 {} · 窗口 {} 已恢复",
            pool_label(),
            js_s(event.get("window"))
        ));
        details.push(format!(
            "当前可接单 {} / {} · 受限 {}",
            nn_s(event.get("accepting"), "0"),
            nn_s(event.get("total"), "0"),
            nn_s(event.get("limited"), "0")
        ));
    }
    if etype == "vm_down" {
        details.push(format!("节点 {}", or_s(event.get("node_id"), "本机")));
        let detail = if truthy(event.get("detail")) {
            format!(": {}", to_js_string(event.get("detail")))
        } else {
            String::new()
        };
        details.push(format!("原因 {}{detail}", js_s(event.get("reason"))));
        details.push("该 VM 当前不可连通，已退出调度。".into());
    }
    let accounts = arr(event.get("accounts"));
    if !accounts.is_empty() {
        let c = if truthy(event.get("count")) {
            to_js_string(event.get("count"))
        } else {
            accounts.len().to_string()
        };
        details.push(format!("涉及 {c} 个"));
        for a in accounts.iter().take(5) {
            details.push(format!("· {}", account_line(a)));
        }
        if accounts.len() > 5 {
            details.push(format!("· 另有 {} 个", accounts.len() - 5));
        }
    } else if !arr(event.get("ids")).is_empty() {
        let c = if truthy(event.get("count")) {
            to_js_string(event.get("count"))
        } else {
            arr(event.get("ids")).len().to_string()
        };
        details.push(format!("新增 {c} 个"));
    }
    lines.extend(details.iter().cloned());
    let overview = etype.is_empty() || etype == "digest" || etype == "test";
    let pool_rows: Vec<Value> = if !overview {
        Vec::new()
    } else if !arr(snap.and_then(|s| s.get("pools_summary"))).is_empty() {
        arr(snap.and_then(|s| s.get("pools_summary"))).to_vec()
    } else {
        let pools = arr(snap.and_then(|s| s.get("pools")));
        let accs = arr(snap.and_then(|s| s.get("accounts")));
        pools
            .iter()
            .filter_map(|pool| {
                // `all_members` is non-enumerable in Node: present only on in-process pool rows.
                let ids: Vec<&Value> = match pool.get("all_members") {
                    Some(Value::Array(a)) => a.iter().filter_map(|m| m.get("id")).collect(),
                    _ => arr(pool.get("member_ids")).iter().collect(),
                };
                let matched: Vec<Value> = ids
                    .iter()
                    .filter_map(|id| {
                        let k = id_key(Some(id));
                        accs.iter()
                            .rev()
                            .find(|a| id_key(a.get("id")) == k)
                            .cloned()
                    })
                    .collect();
                if matched.is_empty() {
                    return None;
                }
                let name = [pool.get("name"), pool.get("slug"), pool.get("id")]
                    .into_iter()
                    .find(|x| truthy(*x))
                    .flatten()
                    .cloned()
                    .unwrap_or_else(|| pool.get("id").cloned().unwrap_or(Value::Null));
                Some(json!({ "name": name, "count": matched.len(), "accounts": matched }))
            })
            .collect()
    };
    if !pool_rows.is_empty() {
        lines.push(String::new());
        lines.push("调度池概览".into());
        for pool in pool_rows.iter().take(8) {
            let o = summarize_pool_overview_text(pool);
            if !o.is_empty() {
                lines.push(format!("· {}: {o}", js_s(pool.get("name"))));
            }
        }
    }
    let show_today = !truthy(event.get("id"))
        && accounts.is_empty()
        && (overview
            || matches!(
                etype,
                "pool_empty" | "pool_low" | "pool_recovered" | "revoked" | "invalid"
            ));
    let today_issues = if show_today {
        today_issue_accounts(snap)
    } else {
        Vec::new()
    };
    let preview: Vec<&Value> = today_issues.iter().take(3).collect();
    let mut issues: Vec<String> = preview
        .iter()
        .map(|r| format!("· {}", account_line(r)))
        .collect();
    if !issues.is_empty() {
        lines.push(String::new());
        lines.push("今日新增异常".into());
        let more = today_issues.len() - preview.len();
        if more > 0 {
            issues.push(format!("· 另有 {more} 个，详见通知看板"));
        }
        lines.extend(issues.iter().cloned());
    }
    let at = snap.and_then(|s| s.get("at")).filter(|a| truthy(Some(a)));
    let time = match at {
        Some(a) => shanghai_clock(Some(a), now),
        None => String::new(),
    };
    if at.is_some() {
        lines.push(String::new());
        lines.push(time.clone());
    }
    let link_src = if truthy(cfg.get("console_url")) {
        to_js_string(cfg.get("console_url"))
    } else {
        base_url.to_owned()
    };
    let link = build_notify_console_link(&link_src);
    if !link.is_empty() {
        lines.push(link.clone());
    }
    let mut out = Map::new();
    out.insert("title".into(), json!(title));
    out.insert("text".into(), json!(lines.join("\n")));
    out.insert("subject".into(), json!(format!("KIN · {title}")));
    if !etype.is_empty() || event.get("type").is_some() {
        out.insert(
            "eventType".into(),
            event.get("type").cloned().unwrap_or(Value::Null),
        );
    }
    out.insert("details".into(), json!(details));
    out.insert("issues".into(), json!(issues));
    let g = |k: &str| snap.and_then(|s| nn(s.get(k))).cloned().unwrap_or(json!(0));
    let raw = |k: &str| snap.and_then(|s| s.get(k)).cloned();
    out.insert(
        "metrics".into(),
        if snap.is_some() {
            json!([
                ["可用", g("available")],
                ["在线", g("online")],
                ["不可用", g("unavailable")]
            ])
        } else {
            json!([])
        },
    );
    match snap {
        Some(_) => {
            let mut p = Map::new();
            p.insert("with_token".into(), g("with_token"));
            p.insert("total".into(), g("total"));
            for k in [
                "limited",
                "warned",
                "no_token",
                "revoked",
                "today_revoked",
                "invalid",
                "today_invalid",
            ] {
                if let Some(v) = raw(k) {
                    p.insert(k.into(), v);
                }
            }
            out.insert("pool".into(), Value::Object(p));
        }
        None => {
            out.insert("pool".into(), Value::Null);
        }
    }
    if let Some(t) = raw("today") {
        out.insert("today".into(), t);
    }
    out.insert("time".into(), json!(time));
    out.insert("consoleLink".into(), json!(link));
    Value::Object(out)
}
