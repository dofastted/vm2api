//! notify.mjs:1819-2570 `createNotifyMonitor`: one check (`runOnce`: snapshot, legacy pool events,
//! 30 s credential confirmation, digest / cooldown, vm_down retries, operational signals through
//! the noise engine, delivery audit), reports (`sendReport`, the report crons' watermarks),
//! `preview` and the status view; snapshot.mjs:1378 `collectOperationalSnapshot` assembly.

use crate::js::*;
use crate::noise::{AuditStore, NoiseEngine};
use crate::pool::{detect_pool_notify_events, event_title, format_notify_message};
use crate::snapshot::*;
use crate::templates::*;
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};

/// The raw inputs of `collectOperationalSnapshot` (what its SQL / scheduler / host reads return).
#[derive(Clone, Debug, Default)]
pub struct OpsInputs {
    /// `queryTodayRevokedByPlatformAsync` (`None` = table missing / failed).
    pub today_revoked: Option<Value>,
    pub daily: Value,
    pub recent_5m: Value,
    /// The anthropic-400 window when it is not 5 minutes.
    pub recent_a400: Option<Value>,
    pub weekly: Option<Value>,
    pub monthly: Option<Value>,
    pub rpm: Value,
    pub gemini_envs: Vec<GeminiEnv>,
    pub host: Option<Value>,
    pub local_disk: Option<Value>,
    pub local_disks: Option<Value>,
    pub cluster: Option<Vec<Value>>,
    pub api_keys: Option<Vec<Value>>,
    pub crag_licenses: Option<Vec<Value>>,
    pub efficiency_24h: Option<Value>,
    /// #3846 `queryAccountOverloadBursts`: `None` = not queried (key absent), `Some(Null)` = the
    /// read failed (a missing observation must not resolve a firing incident), else the rows.
    pub account_overload_bursts: Option<Value>,
}

/// Internal snapshot keys Node keeps non-enumerable (`raw_vms`, pools' `all_members`).
pub const RAW_VMS: &str = "__raw_vms";

/// Strip the non-enumerable fields (what `JSON.stringify` of the Node snapshot shows).
pub fn public_snapshot(s: &Value) -> Value {
    let mut s = s.clone();
    if let Some(m) = s.as_object_mut() {
        m.remove(RAW_VMS);
        if let Some(Value::Array(pools)) = m.get_mut("pools") {
            for p in pools {
                if let Some(o) = p.as_object_mut() {
                    o.remove("all_members");
                }
            }
        }
    }
    s
}

fn class_state(c: &VmClass) -> &'static str {
    if c.is_off {
        "off"
    } else if c.is_valid {
        "valid"
    } else if c.is_limited {
        "limited"
    } else if c.is_fault {
        "fault"
    } else {
        "invalid"
    }
}

/// `collectOperationalSnapshot({ baseSnapshot, ... })` once its reads are done.
pub fn build_operational_snapshot(
    base: Option<&Value>,
    inp: &OpsInputs,
    cfg: &Value,
    now: f64,
    include_long: bool,
) -> Value {
    let tz = if truthy(prop(Some(cfg), "timezone")) {
        to_js_string(cfg.get("timezone"))
    } else {
        "Asia/Shanghai".into()
    };
    let day_start_iso = day_start_iso_in_tz(now, &tz);
    let vm_list: Vec<Value> = match base.and_then(|b| b.get(RAW_VMS)) {
        Some(Value::Array(a)) => a.clone(),
        _ => arr(base.and_then(|b| b.get("accounts"))).to_vec(),
    };
    let platforms = classify_platform_accounts(
        &vm_list,
        &inp.gemini_envs,
        inp.today_revoked.as_ref(),
        now,
        &tz,
    );
    let day_start_ms = date_parse(&day_start_iso);
    let mut classified: Vec<(String, Value)> = Vec::new();
    let mut issue: Vec<Value> = Vec::new();
    let push_meta = |id: Js<'_>,
                     item: Value,
                     classified: &mut Vec<(String, Value)>,
                     issue: &mut Vec<Value>| {
        if truthy(id) {
            let k = to_js_string(id);
            if let Some(p) = classified.iter().position(|(x, _)| *x == k) {
                classified[p].1 = item.clone();
            } else {
                classified.push((k, item.clone()));
            }
        }
        if truthy(item.get("revoked")) || truthy(item.get("invalid")) {
            let rev = truthy(item.get("revoked"));
            let mut row = json!({
                "platform": item["platform"], "plan": item["plan"],
                "email": if truthy(item.get("email")) { item["email"].clone() } else { Value::Null },
            });
            // classifyGeminiEnv has no `isRevoked`: Gemini rows carry `revoked: undefined` (omitted).
            if let Some(r) = item.get("revoked") {
                row["revoked"] = r.clone();
            }
            row["invalid"] = item["invalid"].clone();
            row["status"] = if truthy(item.get("label")) {
                item["label"].clone()
            } else {
                json!(if rev { "已吊销" } else { "已失效" })
            };
            row["issue_at"] = item["issue_at"].clone();
            issue.push(row);
        }
    };
    for vm in &vm_list {
        let c = classify_vm_for_platform(vm, day_start_ms);
        let email = [
            vm.get("email"),
            vm.pointer("/claude/email"),
            vm.pointer("/codex/email"),
        ]
        .into_iter()
        .find(|x| truthy(*x))
        .flatten()
        .map(|x| to_js_string(Some(x)).trim().to_owned())
        .filter(|s| !s.is_empty());
        let state = class_state(&c);
        push_meta(
            vm.get("id"),
            json!({ "platform": c.platform, "plan": c.plan, "email": email, "state": state,
                    "revoked": c.is_revoked, "invalid": c.is_invalid && !c.is_revoked, "issue_at": c.issue_at,
                    "label": c.label }),
            &mut classified,
            &mut issue,
        );
    }
    for e in &inp.gemini_envs {
        let c = classify_gemini_env(&e.env, &e.live_node);
        let mut with_p = e.env.as_object().cloned().unwrap_or_default();
        with_p.insert("platform".into(), json!("google"));
        let plan = resolve_account_plan_label(&Value::Object(with_p));
        let email = [e.env.get("email"), e.env.pointer("/account/email")]
            .into_iter()
            .find(|x| truthy(*x))
            .flatten()
            .map(|x| to_js_string(Some(x)).trim().to_owned())
            .filter(|s| !s.is_empty());
        let state = class_state(&c);
        push_meta(
            e.env.get("id"),
            json!({ "platform": "google", "plan": plan, "email": email, "state": state,
                    "invalid": c.is_invalid, "issue_at": c.issue_at, "label": c.label }),
            &mut classified,
            &mut issue,
        );
    }
    issue.sort_by(|a, b| {
        let ra = if truthy(a.get("revoked")) { 0 } else { 1 };
        let rb = if truthy(b.get("revoked")) { 0 } else { 1 };
        ra.cmp(&rb).then_with(|| {
            let ta = date_parse(&to_js_string_or_empty(a.get("issue_at")));
            let tb = date_parse(&to_js_string_or_empty(b.get("issue_at")));
            let ta = if ta.is_nan() { 0.0 } else { ta };
            let tb = if tb.is_nan() { 0.0 } else { tb };
            tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    let raw_pools = arr(base.and_then(|b| b.get("pools")));
    let pools_summary: Vec<Value> = raw_pools
        .iter()
        .map(|pool| {
            let members: Vec<Value> = match pool.get("all_members") {
                Some(Value::Array(a)) => a.clone(),
                _ => arr(pool.get("member_ids")).iter().map(|id| json!({ "id": id, "node_type": null })).collect(),
            };
            let resolved: Vec<Value> = members
                .iter()
                .filter_map(|m| {
                    let hit = nn(m.get("id")).and_then(|id| {
                        let k = to_js_string(Some(id));
                        classified.iter().find(|(x, _)| *x == k).map(|(_, v)| v)
                    });
                    if let Some(h) = hit {
                        return Some(json!({ "platform": h["platform"], "plan": h["plan"],
                            "email": if truthy(h.get("email")) { h["email"].clone() } else { Value::Null }, "state": h["state"] }));
                    }
                    if !truthy(m.get("node_type")) {
                        return None;
                    }
                    Some(json!({ "platform": normalize_provider_key(m.get("node_type")), "plan": null, "state": "unknown" }))
                })
                .collect();
            let name = [pool.get("name"), pool.get("slug"), pool.get("id")]
                .into_iter()
                .find(|x| truthy(*x))
                .flatten()
                .map(|x| to_js_string(Some(x)))
                .unwrap_or_else(|| "默认池".into());
            let avail = resolved.iter().filter(|a| a["state"] == "valid").count();
            let limited = resolved.iter().filter(|a| a["state"] == "limited").count();
            json!({ "name": name, "count": resolved.len(), "available": avail, "limited": limited, "accounts": resolved })
        })
        .filter(|p| p["count"].as_u64().unwrap_or(0) > 0)
        .collect();
    let mut periods = Map::new();
    periods.insert("daily".into(), inp.daily.clone());
    if include_long {
        periods.insert("weekly".into(), inp.weekly.clone().unwrap_or(Value::Null));
        periods.insert("monthly".into(), inp.monthly.clone().unwrap_or(Value::Null));
    }
    let servers = collect_server_snapshot(
        inp.host.as_ref(),
        inp.local_disk.as_ref(),
        inp.local_disks.as_ref(),
        inp.cluster.as_deref(),
    );
    let events = cfg.get("events").cloned().unwrap_or(json!({}));
    let expiry = collect_expiry_snapshot(
        &vm_list,
        &inp.gemini_envs,
        if events.get("api_key_expiring") == Some(&Value::Bool(false)) {
            None
        } else {
            inp.api_keys.as_deref()
        },
        if events.get("crag_license_expiring") == Some(&Value::Bool(false)) {
            None
        } else {
            inp.crag_licenses.as_deref()
        },
        day_start_ms,
        &tz,
        &events,
    );
    let a400 = inp.recent_a400.as_ref().unwrap_or(&inp.recent_5m);
    let mut out = base.and_then(Value::as_object).cloned().unwrap_or_default();
    out.insert("at".into(), json!(iso(now)));
    out.insert("platforms".into(), platforms);
    out.insert("issue_accounts".into(), Value::Array(issue));
    out.insert("pools_summary".into(), Value::Array(pools_summary));
    out.insert("periods".into(), Value::Object(periods));
    out.insert("rpm".into(), inp.rpm.clone());
    out.insert("recent_5m".into(), inp.recent_5m.clone());
    if let Some(b) = &inp.account_overload_bursts {
        out.insert("account_overload_bursts".into(), b.clone());
    }
    out.insert(
        "anthropic_400_recent".into(),
        a400.get("anthropic_400").cloned().unwrap_or(Value::Null),
    );
    out.insert("servers".into(), servers);
    out.insert("expiry".into(), expiry);
    out.insert(
        "efficiency_24h".into(),
        inp.efficiency_24h.clone().unwrap_or(Value::Null),
    );
    if !vm_list.is_empty() {
        out.insert(RAW_VMS.into(), Value::Array(vm_list));
    } else {
        out.remove(RAW_VMS);
    }
    Value::Object(out)
}

/// What a check reads and where it sends (Node `opts.*`).
#[async_trait]
pub trait Ports: Send + Sync {
    /// `Date.now()` / `opts.now()`.
    fn now(&self) -> f64;
    /// `opts.snapshot()`: `summarizePoolAvailability` of the enriched slots, with the slots under
    /// [`RAW_VMS`]. `None` = no snapshot function.
    async fn snapshot(&self) -> Option<Value>;
    /// `opts.vmSnapshot()` (`snapshotVmConnectivity`); `None` = not configured.
    async fn vm_snapshot(&self) -> Option<Vec<Value>> {
        None
    }
    /// `opts.poolSnapshot()` (`createSchedulerPoolSnapshot`, pools with `all_members`).
    async fn pool_snapshot(&self) -> Option<Vec<Value>> {
        None
    }
    /// The reads of `opts.operationalSnapshot` (`None` = not configured).
    async fn ops(&self, _cfg: &Value, _now: f64, _include_long: bool) -> Option<OpsInputs> {
        None
    }
    /// `opts.send` (tests) or `dispatchNotify(config, message, { channels })`.
    async fn send(&self, cfg: &Value, message: &Value, channels: Option<&[String]>) -> Value;
    /// `typeof opts.send === 'function'`.
    fn custom_send(&self) -> bool {
        false
    }
    /// `opts.confirmCredential(account)` (not wired in production).
    async fn confirm_credential(&self, _account: &Value) -> Option<Value> {
        None
    }
}

#[derive(Clone)]
struct PendingCred {
    id: Value,
    kind: String,
    first_seen_at: f64,
    last_checked_at: f64,
    checks: u32,
    issue_at: String,
    account: Value,
}

#[derive(Default)]
struct State {
    snapshot: Option<Value>,
    last_events: Vec<Value>,
    last_error: Value,
    last_run_at: f64,
    last_prune_at: f64,
    startup_hydrated: bool,
    last_sent: Vec<(String, f64)>,
    pending_vm_down: Vec<(String, Value, Option<Vec<String>>)>,
    pending_cred: Vec<(String, PendingCred)>,
    confirmed_bad: Vec<(String, f64)>,
    watermarks: Vec<(String, String)>,
}

fn map_get<'a, T>(m: &'a [(String, T)], k: &str) -> Option<&'a T> {
    m.iter().find(|(x, _)| x == k).map(|(_, v)| v)
}
fn map_set<T>(m: &mut Vec<(String, T)>, k: &str, v: T) {
    match m.iter().position(|(x, _)| x == k) {
        Some(p) => m[p].1 = v,
        None => m.push((k.to_owned(), v)),
    }
}
fn map_del<T>(m: &mut Vec<(String, T)>, k: &str) {
    m.retain(|(x, _)| x != k);
}

/// The notify monitor.
pub struct Monitor {
    config: Mutex<Value>,
    state: Mutex<State>,
    run_lock: tokio::sync::Mutex<()>,
    last_result: Mutex<Value>,
    pub audit: Option<std::sync::Arc<dyn AuditStore>>,
    pub ports: std::sync::Arc<dyn Ports>,
    pub base_url: String,
    /// `opts.confirmWaitMs` (30 s).
    pub confirm_wait_ms: f64,
}

fn cooldown_key(ev: &Value) -> String {
    let t = to_js_string_or_empty(ev.get("type"));
    match t.as_str() {
        "account_quota_5h"
        | "account_quota_7d"
        | "account_quota_5h_recovered"
        | "account_quota_7d_recovered" => {
            format!("{t}:{}", to_js_string_or_empty(ev.get("id")))
        }
        "pool_quota_5h"
        | "pool_quota_7d"
        | "pool_quota_5h_recovered"
        | "pool_quota_7d_recovered" => {
            format!("{t}:{}", to_js_string_or_empty(ev.get("pool_id")))
        }
        _ => t,
    }
}

fn acc_map(snap: Option<&Value>) -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = Vec::new();
    for r in arr(snap.and_then(|s| s.get("accounts"))) {
        map_set(&mut out, &crate::pool::id_key(r.get("id")), r.clone());
    }
    out
}

/// An account that died this recently is reported even when no check saw it alive.
const CRED_CATCH_UP_MS: f64 = 86_400_000.0;

fn is_reported(row: Option<&Value>) -> bool {
    row.is_some_and(|r| r["state"] == "firing" && num0(r.get("sent_count")) > 0.0)
}

/// The incident of one dead account.
fn cred_signal(kind: &str, a: &Value) -> Value {
    let p = normalize_provider_key(a.get("platform"));
    let label = match kind {
        "revoked" if truthy(a.get("banned")) => "账号封禁",
        "revoked" => "凭证吊销",
        "invalid" => "凭证失效",
        _ => "账号不可用",
    };
    let status = match kind {
        _ if truthy(a.get("status")) => a["status"].clone(),
        "revoked" => json!("已吊销"),
        "invalid" => json!("已失效"),
        _ => json!("不可用"),
    };
    let email = a.get("email").filter(|e| truthy(Some(e)));
    json!({
        "fingerprint": format!("cred_unavail:{kind}:{p}:{}", to_js_string_or_empty(a.get("id"))),
        "account": email, "event_type": kind, "severity": "p1", "platform": p,
        "title": format!("{} {label}", platform_display_label(p)),
        "debounce_sec": 0, "supports_recovery": false,
        "issue_accounts": [{
            "platform": if truthy(a.get("platform")) { a["platform"].clone() } else { json!(p) },
            "plan": a.get("plan"), "email": email, "status": status,
            "revoked": kind == "revoked", "invalid": kind == "invalid", "issue_at": a.get("issue_at"),
        }],
        "details": ["至少间隔 30 秒的两次检查均确认不可用"],
    })
}

fn with_issue(row: &Value, issue: &str) -> Value {
    let mut m = row.as_object().cloned().unwrap_or_default();
    if !truthy(m.get("issue_at")) {
        m.insert("issue_at".into(), json!(issue));
    }
    Value::Object(m)
}

impl Monitor {
    pub fn new(
        cfg: &Value,
        ports: std::sync::Arc<dyn Ports>,
        audit: Option<std::sync::Arc<dyn AuditStore>>,
        base_url: &str,
    ) -> Self {
        Self {
            config: Mutex::new(vm2_panel::routing::config::normalize_notify(Some(cfg))),
            state: Mutex::new(State {
                last_error: Value::Null,
                ..Default::default()
            }),
            run_lock: tokio::sync::Mutex::new(()),
            last_result: Mutex::new(Value::Null),
            audit,
            ports,
            base_url: base_url.to_owned(),
            confirm_wait_ms: 30_000.0,
        }
    }

    pub fn config(&self) -> Value {
        self.config.lock().clone()
    }

    /// `setConfig(next)` (the caller restarts the timers).
    pub fn set_config(&self, next: &Value) -> Value {
        let n = vm2_panel::routing::config::normalize_notify(Some(next));
        *self.config.lock() = n.clone();
        n
    }

    /// `opts.confirmPollMs` default.
    pub fn confirm_poll_ms(&self) -> f64 {
        if self.confirm_wait_ms > 0.0 {
            (self.confirm_wait_ms / 3.0).floor().clamp(1000.0, 10_000.0)
        } else {
            0.0
        }
    }

    /// `scheduleConfirmRecheck`'s delay when credential confirmations are pending.
    pub fn confirm_recheck_delay_ms(&self) -> Option<f64> {
        let st = self.state.lock();
        if st.pending_cred.is_empty() {
            return None;
        }
        let now = self.ports.now();
        let poll = self.confirm_poll_ms();
        let mut min = if poll != 0.0 {
            poll
        } else {
            self.confirm_wait_ms
        };
        for (_, e) in &st.pending_cred {
            let remain = (e.first_seen_at + self.confirm_wait_ms - now + 25.0).max(25.0);
            if remain < min {
                min = remain;
            }
        }
        Some(min.max(15.0))
    }

    fn noise(&self) -> Option<NoiseEngine<'_>> {
        self.audit.as_deref().map(|store| NoiseEngine { store })
    }

    fn allowed(&self, st: &State, key: &str, now: f64, cfg: &Value) -> bool {
        let prev = map_get(&st.last_sent, key).copied().unwrap_or(0.0);
        let wait = if key == "digest" {
            num0(cfg.get("digest_sec"))
        } else {
            num0(cfg.get("cooldown_sec"))
        };
        now - prev >= wait * 1000.0
    }

    /// `dispatchWithAudit(message, meta, deliveryOptions)`.
    async fn dispatch_with_audit(
        &self,
        cfg: &Value,
        message: &Value,
        meta: &Value,
        channels: Option<&[String]>,
    ) -> (bool, Value, Vec<Value>, Value) {
        let t0 = self.ports.now();
        let result = self.ports.send(cfg, message, channels).await;
        let results = result.get("results").and_then(Value::as_array).cloned();
        let failed: Vec<Value> = results
            .as_ref()
            .map(|r| {
                r.iter()
                    .filter(|x| x.get("ok") == Some(&Value::Bool(false)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let ok = result.get("ok") != Some(&Value::Bool(false)) && failed.is_empty();
        let err = if ok {
            Value::Null
        } else {
            let joined = failed
                .iter()
                .map(|r| {
                    if truthy(r.get("error")) {
                        to_js_string(r.get("error"))
                    } else {
                        "notify_delivery_failed".into()
                    }
                })
                .collect::<Vec<_>>()
                .join("; ");
            let s = if !joined.is_empty() {
                joined
            } else if truthy(result.get("error")) {
                to_js_string(result.get("error"))
            } else {
                "notify_delivery_failed".into()
            };
            json!(vm2_core::jscompat_local::utf16_prefix(&s, 180))
        };
        if let Some(n) = self.noise() {
            let mg = |k: &str| meta.get(k).filter(|v| truthy(Some(v))).cloned();
            let msgg = |k: &str| message.get(k).filter(|v| truthy(Some(v))).cloned();
            let channel = match results.as_ref() {
                Some(r) if r.len() == 1 => r[0]
                    .get("channel")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!("all")),
                _ => json!("all"),
            };
            let preview = msgg("html").or_else(|| msgg("text")).unwrap_or(Value::Null);
            let outcome = json!({
                "category": mg("category").or_else(|| msgg("category")).unwrap_or(json!("incident")),
                "event_type": mg("event_type").or_else(|| msgg("eventType")).unwrap_or(json!("incident")),
                "severity": mg("severity").or_else(|| msgg("severity")).unwrap_or(json!("p1")),
                "platform": mg("platform").unwrap_or(json!("all")),
                "fingerprint": mg("fingerprint").or_else(|| msgg("eventType")).unwrap_or(json!("default")),
                "channel": channel,
                "merged_count": mg("merged_count").unwrap_or(json!(1)),
                "ok": ok,
                "reason": mg("reason").unwrap_or(Value::Null),
                "title": msgg("title").or_else(|| mg("title")).unwrap_or(Value::Null),
                "payload_preview": preview,
                "latency_ms": num((self.ports.now() - t0).max(0.0)),
                "error_message": err,
            });
            n.record_delivery_outcome(&outcome, self.ports.now()).await;
        }
        (ok, result, failed, err)
    }

    /// Dead accounts of this check: the ones to report now, and the incidents that stay open
    /// without a message. What was reported is read from the stored incidents, so a flap, a
    /// restart or an upgrade does not repeat it.
    async fn reconcile_creds(
        &self,
        prev: Option<&Value>,
        next: Option<&Value>,
        started: f64,
        cfg: &Value,
    ) -> (Vec<Value>, Vec<(Value, Option<Value>)>) {
        let mut open = Vec::new();
        let Some(next) = next else {
            return (Vec::new(), open);
        };
        if self.confirm_wait_ms <= 0.0 {
            return (Vec::new(), open);
        }
        let on = |k: &str| truthy(cfg.pointer(&format!("/events/{k}")));
        let before = acc_map(prev);
        let after = acc_map(Some(next));
        let t = |r: &Value, k: &str| truthy(r.get(k));
        let mut ready: Vec<(String, Value)> = Vec::new();
        for (_, row) in &after {
            // Another account in the same slot is another incident.
            let id = format!(
                "{}:{}",
                to_js_string(row.get("id")),
                to_js_string_or_empty(row.get("email"))
            );
            // One dead account is one problem: only its most specific state is reported.
            let kind = if t(row, "usable") || !t(row, "has_token") {
                None
            } else if on("revoked") && t(row, "revoked") {
                Some("revoked")
            } else if on("invalid") && t(row, "invalid") {
                Some("invalid")
            } else if on("account_down") && !t(row, "off") {
                Some("account_down")
            } else {
                None
            };
            {
                let mut st = self.state.lock();
                for k in ["revoked", "invalid", "account_down"] {
                    if Some(k) != kind {
                        map_del(&mut st.pending_cred, &format!("{k}:{id}"));
                    }
                    if t(row, "usable") {
                        map_del(&mut st.confirmed_bad, &format!("{k}:{id}"));
                    }
                }
            }
            let Some(kind) = kind else { continue };
            let k = format!("{kind}:{id}");
            let sig = cred_signal(kind, row);
            if kind != "revoked" {
                // Reported as banned or revoked before: a milder label is the same problem.
                let worse = cred_signal("revoked", row);
                let stored = self.cred_row(&worse).await;
                if is_reported(stored.as_ref()) {
                    open.push((worse, stored));
                    continue;
                }
            }
            let stored = self.cred_row(&sig).await;
            let issue = date_parse(&to_js_string_or_empty(row.get("issue_at")));
            let last_sent = date_parse(&to_js_string_or_empty(
                stored.as_ref().and_then(|r| r.get("last_sent_at")),
            ));
            let same_failure = last_sent.is_finite()
                && if issue.is_finite() {
                    issue <= last_sent
                } else {
                    // Rows of older versions were closed right after the message.
                    stored
                        .as_ref()
                        .is_some_and(|r| r.pointer("/meta/rules").is_none())
                };
            if is_reported(stored.as_ref()) || same_failure {
                map_set(&mut self.state.lock().confirmed_bad, &k, started);
                open.push((sig, stored));
                continue;
            }
            if stored.as_ref().is_some_and(|r| r["state"] == "firing") {
                // Confirmed, but quiet hours or a failed delivery kept the message back.
                ready.push((kind.into(), row.clone()));
                continue;
            }
            let mut st = self.state.lock();
            if map_get(&st.confirmed_bad, &k).is_some() {
                continue;
            }
            if let Some(p) = st.pending_cred.iter().position(|(x, _)| *x == k) {
                let e = &mut st.pending_cred[p].1;
                if started > e.last_checked_at || e.checks < 2 {
                    e.checks += 1;
                    e.last_checked_at = started;
                }
                e.account = with_issue(row, &e.issue_at);
                continue;
            }
            let seen_alive = prev.is_some()
                && !before
                    .iter()
                    .find(|(x, _)| *x == crate::pool::id_key(row.get("id")))
                    .is_some_and(|(_, o)| {
                        o.get("email") == row.get("email")
                            && match kind {
                                "account_down" => !t(o, "usable"),
                                _ => t(o, kind),
                            }
                    });
            // It may also have died while this process was not running.
            if !seen_alive && !(issue.is_finite() && started - issue < CRED_CATCH_UP_MS) {
                drop(st);
                open.push((sig, stored));
                continue;
            }
            let issue_at = if issue.is_finite() {
                to_js_string(row.get("issue_at"))
            } else {
                iso(started)
            };
            st.pending_cred.push((
                k,
                PendingCred {
                    id: row.get("id").cloned().unwrap_or(Value::Null),
                    kind: kind.into(),
                    first_seen_at: started,
                    last_checked_at: started,
                    checks: 1,
                    issue_at: issue_at.clone(),
                    account: with_issue(row, &issue_at),
                },
            ));
        }
        let entries: Vec<(String, PendingCred)> = self.state.lock().pending_cred.clone();
        for (k, mut e) in entries {
            let cur = after
                .iter()
                .find(|(x, _)| *x == crate::pool::id_key(Some(&e.id)))
                .map(|(_, v)| v);
            if cur.is_none_or(|c| {
                t(c, "usable") || !t(c, "has_token") || c.get("email") != e.account.get("email")
            }) {
                map_del(&mut self.state.lock().pending_cred, &k);
                continue;
            }
            if started - e.first_seen_at < self.confirm_wait_ms {
                continue;
            }
            if let Some(r) = self.ports.confirm_credential(&e.account).await {
                e.checks += 1;
                let rec = r == Value::Bool(false)
                    || r.get("recovered") == Some(&Value::Bool(true))
                    || r.get("usable") == Some(&Value::Bool(true))
                    || r.get("confirmed") == Some(&Value::Bool(false));
                let mut st = self.state.lock();
                if rec {
                    map_del(&mut st.pending_cred, &k);
                    continue;
                }
                map_set(&mut st.pending_cred, &k, e.clone());
            }
            if e.checks < 2 {
                continue;
            }
            let mut st = self.state.lock();
            map_del(&mut st.pending_cred, &k);
            map_set(&mut st.confirmed_bad, &k, started);
            ready.push((e.kind, e.account));
        }
        let mut out = Vec::new();
        for kind in ["revoked", "invalid"] {
            let accounts: Vec<&Value> = ready
                .iter()
                .filter(|(k, _)| k == kind)
                .map(|(_, a)| a)
                .collect();
            if !accounts.is_empty() {
                out.push(json!({
                    "type": kind, "title": event_title(kind), "count": accounts.len(),
                    "ids": accounts.iter().map(|a| a.get("id").cloned().unwrap_or(Value::Null)).collect::<Vec<_>>(),
                    "accounts": accounts,
                }));
            }
        }
        for (_, a) in ready.iter().filter(|(k, _)| k == "account_down") {
            out.push(json!({
                "type": "account_down", "title": event_title("account_down"), "id": a.get("id"),
                "email": if truthy(a.get("email")) { a["email"].clone() } else { Value::Null },
                "platform": a.get("platform"), "plan": a.get("plan"), "status": a.get("status"), "issue_at": a.get("issue_at"),
            }));
        }
        (out, open)
    }

    /// The stored incident of this account (not of an earlier account in the same slot).
    async fn cred_row(&self, sig: &Value) -> Option<Value> {
        let row = self
            .noise()?
            .get_state(sig["fingerprint"].as_str().unwrap_or(""))
            .await?;
        match (truthy(sig.get("account")), row.pointer("/meta/account")) {
            (true, Some(a)) if truthy(Some(a)) && *a != sig["account"] => None,
            _ => Some(row),
        }
    }

    /// `runOnce({ send, force, digest })` → `{ snapshot, events, dispatched, prev }` (snapshot public).
    pub async fn run_once(&self, send: bool, force: bool, digest: bool) -> Value {
        let guard = match self.run_lock.try_lock() {
            Ok(g) => g,
            Err(_) => {
                let _g = self.run_lock.lock().await;
                return self.last_result.lock().clone();
            }
        };
        let r = self.run_inner(send, force, digest).await;
        *self.last_result.lock() = r.clone();
        drop(guard);
        r
    }

    async fn run_inner(&self, send: bool, force: bool, digest: bool) -> Value {
        let cfg = self.config();
        let started = self.ports.now();
        let hydrate;
        {
            let mut st = self.state.lock();
            st.last_run_at = started;
            hydrate = !st.startup_hydrated && self.audit.is_some();
            if hydrate {
                st.startup_hydrated = true;
            }
        }
        if hydrate {
            if let Some(a) = &self.audit {
                if let Some(d) = a.get_incident_state("legacy:digest").await {
                    let ms = if truthy(d.get("last_sent_at")) {
                        date_parse(&to_js_string(d.get("last_sent_at")))
                    } else {
                        0.0
                    };
                    if ms.is_finite() && ms > 0.0 {
                        map_set(&mut self.state.lock().last_sent, "digest", ms);
                    }
                }
            }
        }
        let prune =
            self.audit.is_some() && started - self.state.lock().last_prune_at >= 86_400_000.0;
        if prune {
            self.state.lock().last_prune_at = started;
            if let Some(a) = &self.audit {
                a.prune_deliveries(30.0, started).await;
            }
        }
        let mut delivery_error: Option<Value> = None;
        let mut delivered = false;
        let pool_snap = self.ports.snapshot().await;
        let prev = self.state.lock().snapshot.clone();
        let mut next = pool_snap.filter(|s| truthy(Some(s)));
        if let Some(n) = next.as_mut() {
            if let Some(vms) = self.ports.vm_snapshot().await {
                let prev_vms = arr(prev.as_ref().and_then(|p| p.get("vms")));
                let merged: Vec<Value> = vms
                    .into_iter()
                    .map(|vm| {
                        let k = crate::pool::id_key(vm.get("id"));
                        let old = prev_vms
                            .iter()
                            .rev()
                            .find(|o| crate::pool::id_key(o.get("id")) == k);
                        if vm.get("monitored") != Some(&Value::Bool(false))
                            && is_nullish(vm.get("online"))
                        {
                            if let Some(o) = old {
                                let mut m = vm.as_object().cloned().unwrap_or_default();
                                for key in ["online", "reason", "detail"] {
                                    m.insert(
                                        key.into(),
                                        o.get(key).cloned().unwrap_or(Value::Null),
                                    );
                                }
                                return Value::Object(m);
                            }
                        }
                        vm
                    })
                    .collect();
                n["vms"] = Value::Array(merged);
            }
            if let Some(pools) = self.ports.pool_snapshot().await {
                n["pools"] = Value::Array(pools);
            }
        }
        if let Some(n) = next.clone() {
            if let Some(inp) = self.ports.ops(&cfg, started, false).await {
                next = Some(build_operational_snapshot(
                    Some(&n),
                    &inp,
                    &cfg,
                    started,
                    false,
                ));
            }
        }
        self.state.lock().snapshot = next.clone();
        let raw_events = detect_pool_notify_events(prev.as_ref(), next.as_ref(), &cfg);
        let (confirmed, open_creds) = self
            .reconcile_creds(prev.as_ref(), next.as_ref(), started, &cfg)
            .await;
        let is_cred = |e: &Value| {
            matches!(
                e.get("type").and_then(Value::as_str),
                Some("revoked" | "invalid" | "account_down")
            )
        };
        let mut events: Vec<Value> = if self.confirm_wait_ms > 0.0 {
            raw_events
                .into_iter()
                .filter(|e| !is_cred(e))
                .chain(confirmed)
                .collect()
        } else {
            raw_events
        };
        let op_active = next.as_ref().is_some_and(|n| {
            truthy(n.get("platforms"))
                || truthy(n.get("servers"))
                || truthy(n.get("anthropic_400_recent"))
        });
        let digest_on = truthy(cfg.pointer("/events/digest"));
        {
            let (want, allowed_now) = {
                let st = self.state.lock();
                let a = self.allowed(&st, "digest", started, &cfg);
                (digest_on && (prev.is_none() || a), a)
            };
            if digest {
                events.push(json!({ "type": "digest", "title": event_title("digest") }));
            } else if want && allowed_now {
                // Every event has its own message; a digest triggered by one only repeats it.
                if truthy(cfg.pointer("/anti_noise/skip_healthy_digest")) {
                    if let Some(n) = self.noise() {
                        n.record_healthy_skip(
                            &json!({ "category": "digest", "event_type": "digest", "fingerprint": "digest:healthy",
                                     "reason": "异常已单独通知，不再发巡检汇总", "title": event_title("digest") }),
                            started,
                        )
                        .await;
                    }
                } else {
                    events.push(json!({ "type": "digest", "title": event_title("digest") }));
                }
            }
        }
        {
            let mut st = self.state.lock();
            let vm_on = truthy(cfg.pointer("/events/vm_down"));
            let cur = arr(next.as_ref().and_then(|n| n.get("vms"))).to_vec();
            st.pending_vm_down.retain(|(id, _, _)| {
                let c = cur
                    .iter()
                    .rev()
                    .find(|v| crate::pool::id_key(v.get("id")) == *id);
                vm_on && c.is_some_and(|c| c.get("online") == Some(&Value::Bool(false)))
            });
            for e in &events {
                if e.get("type").and_then(Value::as_str) == Some("vm_down") {
                    let k = crate::pool::id_key(e.get("id"));
                    // `pendingVmDown.set(id, { event, channels: null })` (Map keeps the first insertion slot).
                    match st.pending_vm_down.iter_mut().find(|(x, _, _)| *x == k) {
                        Some(p) => {
                            p.1 = e.clone();
                            p.2 = None;
                        }
                        None => st.pending_vm_down.push((k, e.clone(), None)),
                    }
                }
            }
        }
        // `map_set` above stores (key, event) pairs; channels live in the third slot.
        let deliveries: Vec<Value> = {
            let st = self.state.lock();
            let mut d: Vec<Value> = events
                .iter()
                .filter(|e| {
                    let t = e.get("type").and_then(Value::as_str).unwrap_or("");
                    if t == "vm_down" {
                        return false;
                    }
                    if t == "pool_recovered"
                        && map_get(&st.last_sent, "pool_empty").is_none()
                        && map_get(&st.last_sent, "pool_low").is_none()
                    {
                        return false;
                    }
                    if op_active && matches!(t, "pool_empty" | "pool_low" | "pool_recovered") {
                        return false;
                    }
                    if op_active && matches!(t, "revoked" | "invalid" | "account_down") {
                        return false;
                    }
                    true
                })
                .cloned()
                .collect();
            d.extend(st.pending_vm_down.iter().map(|(_, e, _)| e.clone()));
            d
        };
        self.state.lock().last_events = events.clone();
        let mut dispatched: Vec<Value> = Vec::new();
        let ready_any =
            self.ports.custom_send() || truthy(vm2_panel::notify::channels_ready(&cfg).get("any"));
        let can_send = send && truthy(cfg.get("enabled")) && ready_any;
        if can_send {
            for event in &deliveries {
                let t = event
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if t != "vm_down" && !force && !digest {
                    let st = self.state.lock();
                    if !self.allowed(&st, &cooldown_key(event), started, &cfg) {
                        continue;
                    }
                }
                let message =
                    format_notify_message(event, next.as_ref(), &cfg, &self.base_url, started);
                let vm_key = crate::pool::id_key(event.get("id"));
                let channels = {
                    let st = self.state.lock();
                    st.pending_vm_down
                        .iter()
                        .find(|(x, _, _)| *x == vm_key)
                        .and_then(|(_, _, c)| c.clone())
                };
                let fp = if truthy(event.get("id")) {
                    format!("{t}:{}", to_js_string(event.get("id")))
                } else if truthy(event.get("pool_id")) {
                    format!("{t}:{}", to_js_string(event.get("pool_id")))
                } else {
                    t.clone()
                };
                let meta = json!({
                    "category": if t == "digest" { "digest" } else if t.contains("recovered") { "recovery" } else { "incident" },
                    "event_type": t,
                    "severity": if t == "pool_empty" || t == "vm_down" { "p0" } else if t == "digest" { "info" } else { "p1" },
                    "platform": if truthy(event.get("platform")) { event["platform"].clone() } else { json!("all") },
                    "fingerprint": fp,
                    "title": message["title"],
                });
                let (ok, result, failed, err) = self
                    .dispatch_with_audit(&cfg, &message, &meta, channels.as_deref())
                    .await;
                map_set(
                    &mut self.state.lock().last_sent,
                    &cooldown_key(event),
                    started,
                );
                if t == "digest" && ok {
                    if let Some(a) = &self.audit {
                        let now_iso = iso(started);
                        a.upsert_incident_state(&json!({
                            "fingerprint": "legacy:digest", "event_type": "digest", "severity": "info", "platform": "all",
                            "state": "meta", "first_seen_at": now_iso, "last_seen_at": now_iso, "last_sent_at": now_iso,
                            "sent_count": 1, "resolved_at": null, "meta": { "supports_recovery": false },
                        }))
                        .await;
                    }
                }
                if !ok {
                    delivery_error = Some(if truthy(Some(&err)) {
                        err.clone()
                    } else {
                        json!("notify_delivery_failed")
                    });
                    if t == "vm_down" && !failed.is_empty() {
                        let chans: Vec<String> = failed
                            .iter()
                            .map(|r| to_js_string(r.get("channel")))
                            .collect();
                        let mut st = self.state.lock();
                        if let Some(p) =
                            st.pending_vm_down.iter_mut().find(|(x, _, _)| *x == vm_key)
                        {
                            p.2 = Some(chans);
                        }
                    }
                } else {
                    if t == "vm_down" {
                        self.state
                            .lock()
                            .pending_vm_down
                            .retain(|(x, _, _)| *x != vm_key);
                    }
                    delivered = true;
                }
                let mut row = json!({ "type": t, "ok": ok, "result": result });
                if !ok {
                    row["error"] = err;
                }
                dispatched.push(row);
            }
            if op_active {
                let next_v = next.clone().unwrap_or(json!({}));
                let mut op = Vec::new();
                let mut pool_open = Vec::new();
                if let Some(n) = self.noise() {
                    for p in crate::snapshot::PLATFORMS {
                        if is_reported(n.get_state(&format!("pool_low:{p}")).await.as_ref()) {
                            pool_open.push(p);
                        }
                    }
                }
                for s in detect_operational_signals(&next_v, &cfg, started, &pool_open) {
                    if s.get("stale_expired") != Some(&Value::Bool(true)) {
                        op.push(s);
                        continue;
                    }
                    let st = match self.noise() {
                        Some(n) => n.get_state(&to_js_string(s.get("fingerprint"))).await,
                        None => None,
                    };
                    let state = st
                        .as_ref()
                        .and_then(|x| x.get("state"))
                        .and_then(Value::as_str);
                    if matches!(state, Some("firing" | "pending_debounce")) {
                        op.push(s);
                    }
                }
                for ev in &events {
                    let et = ev.get("type").and_then(Value::as_str).unwrap_or("");
                    if !matches!(et, "revoked" | "invalid" | "account_down") {
                        continue;
                    }
                    let accounts: Vec<Value> = match ev.get("accounts") {
                        Some(Value::Array(a)) => a.clone(),
                        _ => vec![json!({
                            "id": ev.get("id"), "email": if truthy(ev.get("email")) { ev["email"].clone() } else { Value::Null },
                            "platform": ev.get("platform"), "plan": ev.get("plan"),
                            "status": if truthy(ev.get("status")) { ev["status"].clone() } else { json!("不可用") },
                            "revoked": et == "revoked", "invalid": et == "invalid", "issue_at": ev.get("issue_at"),
                        })],
                    };
                    op.extend(accounts.iter().map(|a| cred_signal(et, a)));
                }
                if let Some(n) = self.noise() {
                    let unavailable: &[&str] = if cfg
                        .pointer("/events/account_upstream_error_burst")
                        == Some(&Value::Bool(true))
                        && is_nullish(next_v.get("account_overload_bursts"))
                    {
                        &["account_upstream_error_burst"]
                    } else {
                        &[]
                    };
                    let mut open = Vec::new();
                    for (sig, row) in &open_creds {
                        n.adopt(sig, row.as_ref(), started).await;
                        open.push(to_js_string(sig.get("fingerprint")));
                    }
                    let ev = n.evaluate(&op, &cfg, started, unavailable, &open).await;
                    for b in &ev.send_batches {
                        let msg = render_incident_message(&b.events, &cfg, &self.base_url);
                        let primary = &b.events[0];
                        let meta = json!({
                            "category": "incident", "event_type": primary["event_type"], "severity": b.severity,
                            "platform": if b.events.len() == 1 { primary["platform"].clone() } else { json!("all") },
                            "fingerprint": primary["fingerprint"], "merged_count": b.merged_count, "title": msg["title"],
                            "reason": if b.merged_count > 1 { json!(format!("同窗聚合 {} 项事故", b.merged_count)) }
                                      else if truthy(primary.get("reason")) { primary["reason"].clone() } else { Value::Null },
                        });
                        let (ok, result, _, err) =
                            self.dispatch_with_audit(&cfg, &msg, &meta, None).await;
                        // One channel that got it is enough: a retry would repeat it there.
                        if !ok
                            && !arr(result.get("results"))
                                .iter()
                                .any(|r| r.get("ok") == Some(&Value::Bool(true)))
                        {
                            n.undo_sent(b).await;
                        }
                        if !ok {
                            delivery_error = Some(if truthy(Some(&err)) {
                                err
                            } else {
                                json!("notify_delivery_failed")
                            });
                        } else {
                            delivered = true;
                        }
                        dispatched.push(json!({ "type": primary["event_type"], "ok": ok, "merged": b.merged_count, "result": result }));
                    }
                    for r in &ev.recoveries {
                        let msg = render_recovery_message(r, &cfg, &self.base_url);
                        let et = format!("{}_recovered", to_js_string(r.get("event_type")));
                        let meta = json!({
                            "category": "recovery", "event_type": et, "severity": "info",
                            "platform": if truthy(r.get("platform")) { r["platform"].clone() } else { json!("all") },
                            "fingerprint": r["fingerprint"], "title": msg["title"], "reason": "配对恢复通知",
                        });
                        let (ok, result, _, err) =
                            self.dispatch_with_audit(&cfg, &msg, &meta, None).await;
                        if !ok {
                            delivery_error = Some(if truthy(Some(&err)) {
                                err
                            } else {
                                json!("notify_delivery_failed")
                            });
                        } else {
                            delivered = true;
                        }
                        dispatched.push(json!({ "type": et, "ok": ok, "result": result }));
                    }
                }
            }
        }
        {
            let mut st = self.state.lock();
            if let Some(e) = delivery_error {
                st.last_error = e;
            } else if delivered {
                st.last_error = Value::Null;
            }
        }
        json!({
            "snapshot": next.as_ref().map(public_snapshot),
            "events": events,
            "dispatched": dispatched,
            "prev": prev.as_ref().map(public_snapshot),
        })
    }

    /// `buildOperationalSnapshot({ includeLongPeriods })`.
    async fn operational_snapshot(&self, include_long: bool) -> Value {
        let cfg = self.config();
        let stored = self.state.lock().snapshot.clone();
        let base = match stored {
            Some(s) => Some(s),
            None => self.ports.snapshot().await,
        };
        let now = self.ports.now();
        match self.ports.ops(&cfg, now, include_long).await {
            Some(inp) => build_operational_snapshot(base.as_ref(), &inp, &cfg, now, include_long),
            None => base.unwrap_or(json!({})),
        }
    }

    /// `sendReport(type, { force })`.
    pub async fn send_report(&self, kind: &str, force: bool) -> Value {
        let t = if ["daily", "weekly", "monthly"].contains(&kind) {
            kind
        } else {
            "daily"
        };
        let now = self.ports.now();
        let op = self.operational_snapshot(t != "daily").await;
        let cfg = self.config();
        let eff = match &self.audit {
            Some(a) => a.get_summary("24h", now).await,
            None => None,
        };
        if !force && truthy(cfg.pointer(&format!("/reports/{t}/skip_if_unchanged"))) {
            let period = op
                .pointer(&format!("/periods/{t}"))
                .filter(|p| truthy(Some(p)))
                .or_else(|| op.pointer("/periods/daily"))
                .cloned()
                .unwrap_or(json!({}));
            let active = eff
                .as_ref()
                .map(|e| num0(e.get("active_incidents")))
                .unwrap_or(0.0);
            if active == 0.0
                && num0(period.get("errors_total")) == 0.0
                && num0(period.get("cost_total")) == 0.0
            {
                if let Some(n) = self.noise() {
                    n.record_healthy_skip(
                        &json!({ "category": t, "event_type": format!("report_{t}"), "fingerprint": format!("report:{t}"),
                                 "reason": "周期内无异常且零消耗，按 skip_if_unchanged 跳过", "title": format!("[{t}] 无变化跳过") }),
                        now,
                    )
                    .await;
                }
                return json!({ "ok": true, "skipped": true, "reason": "unchanged" });
            }
        }
        let msg = render_report_message(t, &op, &cfg, &self.base_url, now, eff.as_ref());
        let ready_any =
            self.ports.custom_send() || truthy(vm2_panel::notify::channels_ready(&cfg).get("any"));
        if !((force || truthy(cfg.get("enabled"))) && ready_any) {
            return json!({ "ok": false, "error": "no_channel" });
        }
        let meta = json!({
            "category": t, "event_type": format!("report_{t}"), "severity": "info", "platform": "all",
            "fingerprint": format!("report:{t}"), "title": msg["title"],
            "reason": if force { "手动立即发送报表" } else { "定时报表触发" },
        });
        let (ok, result, _, err) = self.dispatch_with_audit(&cfg, &msg, &meta, None).await;
        {
            let mut st = self.state.lock();
            if !ok && truthy(Some(&err)) {
                st.last_error = err.clone();
            } else if ok {
                st.last_error = Value::Null;
            }
        }
        json!({ "ok": ok, "type": t, "title": msg["title"], "error": err, "result": result })
    }

    /// The report scheduler's `runReport(type, { force })` (period watermarks).
    pub async fn run_report(&self, kind: &str, force: bool) -> Value {
        let now = self.ports.now();
        let tz = {
            let c = self.config();
            if truthy(c.get("timezone")) {
                to_js_string(c.get("timezone"))
            } else {
                "Asia/Shanghai".into()
            }
        };
        let key = period_key_for(kind, now, &tz);
        let fp = format!("report_watermark:{kind}");
        let mark = match &self.audit {
            Some(a) => a.get_incident_state(&fp).await.and_then(|s| {
                s.pointer("/meta/period_key")
                    .filter(|v| truthy(Some(v)))
                    .map(|v| to_js_string(Some(v)))
            }),
            None => None,
        }
        .or_else(|| map_get(&self.state.lock().watermarks, kind).cloned());
        if !force && mark.as_deref() == Some(key.as_str()) {
            return json!({ "ok": true, "skipped": true, "reason": "already_sent_for_period", "period_key": key });
        }
        let r = self.send_report(kind, force).await;
        if truthy(r.get("ok")) || truthy(r.get("skipped")) {
            map_set(&mut self.state.lock().watermarks, kind, key.clone());
            if let Some(a) = &self.audit {
                let now_iso = iso(now);
                a.upsert_incident_state(&json!({
                    "fingerprint": fp, "event_type": format!("report_{kind}"), "severity": "info", "platform": "all",
                    "state": "resolved", "first_seen_at": now_iso, "last_seen_at": now_iso, "last_sent_at": now_iso,
                    "sent_count": 1, "resolved_at": now_iso, "meta": { "period_key": key },
                }))
                .await;
            }
        }
        r
    }

    /// `preview(type)`.
    pub async fn preview(&self, kind: &str) -> Value {
        let op = self
            .operational_snapshot(kind == "weekly" || kind == "monthly")
            .await;
        let now = self.ports.now();
        let eff = match &self.audit {
            Some(a) => a.get_summary("24h", now).await,
            None => None,
        };
        render_notify_preview(kind, &op, &self.config(), &self.base_url, now, eff.as_ref())
    }

    /// `sendNotifyTest(trial, channel, { baseUrl, snapshot })`'s message (the panel passes the
    /// monitor's last snapshot, or a fresh pool snapshot).
    pub fn test_message(
        cfg: &Value,
        channel: &str,
        snapshot: Option<&Value>,
        base_url: &str,
        now: f64,
    ) -> Value {
        let title = match channel {
            "feishu" => "飞书通知测试",
            "dingtalk" => "钉钉通知测试",
            _ => "账号池汇报",
        };
        let fallback =
            json!({ "at": iso(now), "available": 0, "with_token": 0, "total": 0, "accounts": [] });
        let snap = snapshot.filter(|s| truthy(Some(s))).unwrap_or(&fallback);
        format_notify_message(
            &json!({ "type": "test", "title": title }),
            Some(snap),
            cfg,
            base_url,
            now,
        )
    }

    /// Status fields of `buildStatus` that live in the monitor.
    pub fn state_view(&self, next_reports: Value) -> Value {
        let st = self.state.lock();
        json!({
            "snapshot": st.snapshot.as_ref().map(public_snapshot),
            "last_events": st.last_events,
            "last_error": st.last_error,
            "last_run_at": if st.last_run_at != 0.0 { json!(iso(st.last_run_at)) } else { Value::Null },
            "next_reports": next_reports,
        })
    }

    /// The last stored snapshot (with internal fields) for the panel test send.
    pub fn snapshot(&self) -> Option<Value> {
        self.state.lock().snapshot.clone()
    }
}

/// report-scheduler.mjs `start(cfg)` + `nextRuns()`: the next fire time (ms) of every enabled
/// report cron (croner, `timezone: cfg.timezone`); invalid patterns are skipped like Node.
pub fn next_report_runs(cfg: &Value, from_ms: f64) -> Vec<(&'static str, Option<f64>)> {
    let tz = if truthy(cfg.get("timezone")) {
        to_js_string(cfg.get("timezone"))
    } else {
        "Asia/Shanghai".into()
    };
    let z = vm2_monitors::cron::zone(&vm2_panel::tz::report_timezone(&tz));
    ["daily", "weekly", "monthly"]
        .into_iter()
        .map(|t| {
            if !truthy(cfg.get("enabled")) {
                return (t, None);
            }
            let spec = cfg.pointer(&format!("/reports/{t}"));
            if !truthy(prop(spec, "enabled")) || !truthy(prop(spec, "cron")) {
                return (t, None);
            }
            let next = vm2_monitors::cron::CronSpec::parse(&to_js_string(prop(spec, "cron")))
                .ok()
                .and_then(|c| vm2_monitors::cron::next_run(&c, z.as_ref(), from_ms as i64))
                .map(|n| n as f64);
            (t, next)
        })
        .collect()
}

/// `nextRuns()` as the status object.
pub fn next_runs_view(runs: &[(&'static str, Option<f64>)]) -> Value {
    let mut m = Map::new();
    for (t, n) in runs {
        m.insert((*t).into(), n.map_or(Value::Null, |x| json!(iso(x))));
    }
    Value::Object(m)
}
