//! notify/noise-engine.mjs: the 7-stage anti-noise engine (debounce, dedup, cooldown + escalation,
//! quiet hours, batch coalescing, paired recovery, healthy skip) over an [`AuditStore`]
//! (`notify_incident_state` / `notify_deliveries`).

use crate::js::*;
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};

/// The audit repo the engine and the monitor use (Node `NotifyAuditRepo`; errors read as `null`
/// like the engine's `safe*` wrappers).
#[async_trait]
pub trait AuditStore: Send + Sync {
    /// `getIncidentState(fp)` → the mapped row (`mapIncidentRow`).
    async fn get_incident_state(&self, fp: &str) -> Option<Value>;
    /// `listIncidentStates()` (newest `last_seen_at` first).
    async fn list_incident_states(&self) -> Vec<Value>;
    /// `upsertIncidentState(row)` → the stored row.
    async fn upsert_incident_state(&self, row: &Value) -> Option<Value>;
    /// `recordDelivery(entry)` → the stored row.
    async fn record_delivery(&self, entry: &Value) -> Option<Value>;
    /// `pruneDeliveries({ retentionDays, now })`.
    async fn prune_deliveries(&self, retention_days: f64, now: f64);
    /// `getSummary({ range, now })` (the efficiency KPI).
    async fn get_summary(&self, range: &str, now: f64) -> Option<Value>;
}

fn sev_rank(s: Js<'_>) -> f64 {
    match s.and_then(Value::as_str) {
        Some("info") => 0.0,
        Some("p2") => 1.0,
        Some("p1") => 2.0,
        Some("p0") => 3.0,
        _ => 1.0,
    }
}

fn parse_clock_minutes(v: Js<'_>) -> Option<i64> {
    let s = to_js_string_or_empty(v);
    let s = s.trim();
    let (h, m) = s.split_once(':')?;
    if h.is_empty()
        || h.len() > 2
        || m.len() != 2
        || !h.bytes().all(|b| b.is_ascii_digit())
        || !m.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
    if !(0..=23).contains(&h) || !(0..=59).contains(&m) {
        return None;
    }
    Some(h * 60 + m)
}

/// `isWithinQuietHours(nowMs, quietHours, tz)`.
pub fn is_within_quiet_hours(now: f64, qh: Js<'_>, tz: &str) -> bool {
    if !truthy(prop(qh, "enabled")) {
        return false;
    }
    let (Some(start), Some(end)) = (
        parse_clock_minutes(prop(qh, "start")),
        parse_clock_minutes(prop(qh, "end")),
    ) else {
        return false;
    };
    if start == end {
        return false;
    }
    let (_, _, _, h, mi, _) = zoned(tz, now);
    let cur = (h % 24) * 60 + mi;
    if start < end {
        cur >= start && cur < end
    } else {
        cur >= start || cur < end
    }
}

/// One evaluated signal (`sig` in `evaluate`).
#[derive(Clone, Debug)]
pub struct Sig(pub Value);

pub struct Batch {
    pub events: Vec<Value>,
    /// The incident rows before this message, to put back when it reaches no channel.
    pub prior: Vec<Option<Value>>,
    pub merged_count: usize,
    pub severity: String,
}

pub struct Evaluation {
    pub send_batches: Vec<Batch>,
    pub recoveries: Vec<Value>,
    pub decisions: Vec<Value>,
}

/// `createNoiseEngine({ repo })`.
pub struct NoiseEngine<'a> {
    pub store: &'a dyn AuditStore,
}

fn obj_with(base: Option<&Value>, extra: Value) -> Value {
    let mut m = match base {
        Some(Value::Object(o)) => o.clone(),
        _ => Map::new(),
    };
    if let Value::Object(e) = extra {
        for (k, v) in e {
            m.insert(k, v);
        }
    }
    Value::Object(m)
}

/// An incident is over once its signal has been gone this long. A value that crosses its threshold
/// back and forth, or one bad reading, stays one incident: no "recovered", no second alert.
pub const RECOVERY_HOLD_MS: f64 = 30.0 * 60_000.0;

/// Written on incidents these rules have seen. An older row whose signal no longer exists was
/// closed by the upgrade, not by a recovery.
const RULES: u64 = 2;

fn meta_with(existing: Option<&Value>, title: &str, supports: bool) -> Value {
    obj_with(
        existing
            .and_then(|e| e.get("meta"))
            .filter(|m| truthy(Some(m))),
        json!({ "title": title, "supports_recovery": supports, "rules": RULES, "clear_since": null }),
    )
}

impl NoiseEngine<'_> {
    async fn record(&self, decisions: &mut Vec<Value>, entry: Value) {
        if let Some(r) = self.store.record_delivery(&entry).await {
            decisions.push(r);
        }
    }

    /// `getState(fp)`.
    pub async fn get_state(&self, fp: &str) -> Option<Value> {
        self.store.get_incident_state(fp).await
    }

    /// `evaluate(signals, { cfg, now, unavailableEventTypes })`: incidents of an unavailable event
    /// type (its observation failed this round) are neither resolved nor recovered.
    pub async fn evaluate(
        &self,
        signals: &[Value],
        cfg: &Value,
        now: f64,
        unavailable_event_types: &[&str],
        open: &[String],
    ) -> Evaluation {
        let now_iso = iso(now);
        let empty = json!({});
        let anti = cfg
            .get("anti_noise")
            .filter(|a| truthy(Some(a)))
            .unwrap_or(&empty);
        let default_debounce = num_or(anti.get("debounce_sec"), 120.0);
        let default_cooldown = num_or(cfg.get("cooldown_sec"), 300.0);
        let esc_mult = num_or(anti.get("escalation_multiplier"), 1.5).max(1.1);
        let aggregate = num_or(anti.get("aggregate_window_sec"), 30.0) > 0.0;
        let tz = if truthy(cfg.get("timezone")) {
            to_js_string(cfg.get("timezone"))
        } else {
            "Asia/Shanghai".into()
        };
        let quiet = is_within_quiet_hours(now, anti.get("quiet_hours"), &tz);
        let allow_p0 = prop(anti.get("quiet_hours"), "allow_p0") != Some(&Value::Bool(false));
        let mut decisions = Vec::new();
        let mut ready: Vec<(Value, Option<Value>)> = Vec::new();
        let mut seen: Vec<String> = open.to_vec();
        for raw in signals {
            if !truthy(raw.get("fingerprint")) {
                continue;
            }
            let rs = |k: &str, d: &str| {
                if truthy(raw.get(k)) {
                    to_js_string(raw.get(k))
                } else {
                    d.to_owned()
                }
            };
            let event_type = rs("event_type", "incident");
            let severity = rs("severity", "p1");
            let title = if truthy(raw.get("title")) {
                to_js_string(raw.get("title"))
            } else if truthy(raw.get("event_type")) {
                to_js_string(raw.get("event_type"))
            } else {
                "运行异常".into()
            };
            let value = nn(raw.get("value")).map(|v| to_number(Some(v)));
            let debounce = match nn(raw.get("debounce_sec")) {
                Some(v) => to_number(Some(v)).max(0.0),
                None if raw.get("severity").and_then(Value::as_str) == Some("p0") => 0.0,
                None => default_debounce.max(0.0),
            };
            let cooldown = match nn(raw.get("cooldown_sec")) {
                Some(v) => to_number(Some(v)).max(30.0),
                None => default_cooldown.max(30.0),
            };
            let esc_delta = nn(raw.get("escalation_delta")).map(|v| to_number(Some(v)));
            let repeat = raw.get("repeat_on_cooldown") == Some(&Value::Bool(true));
            let supports = raw.get("supports_recovery") != Some(&Value::Bool(false));
            let sig = json!({
                "fingerprint": to_js_string(raw.get("fingerprint")),
                "event_type": event_type,
                "severity": severity,
                "platform": rs("platform", "all"),
                "title": title,
                "value": value.map_or(Value::Null, num),
                "debounce_sec": num(debounce),
                "cooldown_sec": num(cooldown),
                "escalation_delta": esc_delta.map_or(Value::Null, num),
                "repeat_on_cooldown": repeat,
                "supports_recovery": supports,
                "details": if truthy(raw.get("details")) { raw["details"].clone() } else { json!([]) },
                "metrics": if truthy(raw.get("metrics")) { raw["metrics"].clone() } else { Value::Null },
                "reason": if truthy(raw.get("reason")) { raw["reason"].clone() } else { Value::Null },
                "issue_accounts": if raw.get("issue_accounts").is_some_and(Value::is_array) { raw["issue_accounts"].clone() } else { Value::Null },
            });
            let fp = sig["fingerprint"].as_str().unwrap_or_default().to_owned();
            if seen.contains(&fp) {
                continue;
            }
            seen.push(fp.clone());
            let account = raw.get("account").filter(|a| truthy(Some(a)));
            let existing = self
                .store
                .get_incident_state(&fp)
                .await
                // Another account in the same slot is another incident.
                .filter(|e| match (account, e.pointer("/meta/account")) {
                    (Some(a), Some(b)) => !truthy(Some(b)) || a == b,
                    _ => true,
                })
                .map(|e| {
                    let mut meta = meta_with(Some(&e), &title, supports);
                    if let Some(a) = account {
                        meta["account"] = a.clone();
                    }
                    obj_with(Some(&e), json!({ "meta": meta }))
                });
            let ex_state = existing
                .as_ref()
                .and_then(|e| e.get("state"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let is_active = matches!(ex_state.as_deref(), Some("pending_debounce" | "firing"));
            let base_entry = |decision: &str, reason: String| {
                json!({
                    "created_at": now_iso, "category": "incident", "event_type": sig["event_type"],
                    "severity": sig["severity"], "platform": sig["platform"], "fingerprint": fp,
                    "decision": decision, "channel": "all", "reason": reason, "title": sig["title"],
                })
            };
            if !is_active {
                if debounce > 0.0 {
                    self.store
                        .upsert_incident_state(&json!({
                            "fingerprint": fp, "event_type": sig["event_type"], "severity": sig["severity"],
                            "platform": sig["platform"], "state": "pending_debounce", "first_seen_at": now_iso,
                            "last_seen_at": now_iso, "last_sent_at": null, "last_sent_value": null, "sent_count": 0,
                            "resolved_at": null, "meta": { "title": sig["title"], "supports_recovery": supports },
                        }))
                        .await;
                    self.record(
                        &mut decisions,
                        base_entry(
                            "suppressed_debounce",
                            format!("等待防抖持续 {}s", number_to_string(debounce)),
                        ),
                    )
                    .await;
                    continue;
                }
            } else if ex_state.as_deref() == Some("pending_debounce") {
                let ex = existing.as_ref().expect("active");
                let first = date_parse(&to_js_string_or_empty(ex.get("first_seen_at")));
                let elapsed = if first.is_finite() { now - first } else { 0.0 };
                if elapsed < debounce * 1000.0 {
                    let up = obj_with(
                        Some(ex),
                        json!({ "severity": sig["severity"], "last_seen_at": now_iso, "meta": meta_with(Some(ex), sig["title"].as_str().unwrap_or(""), supports) }),
                    );
                    self.store.upsert_incident_state(&up).await;
                    self.record(
                        &mut decisions,
                        base_entry(
                            "suppressed_debounce",
                            format!(
                                "防抖观察中（已持续 {}s / {}s）",
                                number_to_string(round(elapsed / 1000.0)),
                                number_to_string(debounce)
                            ),
                        ),
                    )
                    .await;
                    continue;
                }
            } else if ex_state.as_deref() == Some("firing")
                && num0(existing.as_ref().and_then(|e| e.get("sent_count"))) > 0.0
            {
                let ex = existing.as_ref().expect("active");
                let sev_esc = sev_rank(sig.get("severity")) > sev_rank(ex.get("severity"));
                let prev_val = nn(ex.get("last_sent_value")).map(|v| to_number(Some(v)));
                let val_esc = match (value, prev_val) {
                    (Some(v), Some(p)) => {
                        (p > 0.0 && v >= p * esc_mult) || esc_delta.is_some_and(|d| v >= p + d)
                    }
                    _ => false,
                };
                let escalated = sev_esc || val_esc;
                // Getting worse is confirmed like a new incident; an incident that stayed milder
                // for the hold time can get worse again.
                let mark = |k: &str| ex.pointer(&format!("/meta/{k}")).and_then(Value::as_f64);
                let rise = escalated.then(|| mark("rise_since").unwrap_or(now));
                let milder = sev_rank(sig.get("severity")) < sev_rank(ex.get("severity"));
                let calm = milder.then(|| mark("calm_since").unwrap_or(now));
                let calmed = calm.is_some_and(|t| now - t >= RECOVERY_HOLD_MS);
                let mut ex = ex.clone();
                ex["meta"]["rise_since"] = rise.map_or(Value::Null, num);
                ex["meta"]["calm_since"] = calm.filter(|_| !calmed).map_or(Value::Null, num);
                if calmed {
                    ex["severity"] = sig["severity"].clone();
                }
                let ex = &ex;
                if rise.is_some_and(|t| now - t < debounce * 1000.0) {
                    self.store
                        .upsert_incident_state(&obj_with(
                            Some(ex),
                            json!({ "last_seen_at": now_iso }),
                        ))
                        .await;
                    self.record(
                        &mut decisions,
                        base_entry("suppressed_debounce", "恶化复核中".into()),
                    )
                    .await;
                    continue;
                }
                let last_sent = if truthy(ex.get("last_sent_at")) {
                    date_parse(&to_js_string(ex.get("last_sent_at")))
                } else {
                    0.0
                };
                // `!lastSentMs` is true for 0 and NaN.
                let cooldown_elapsed =
                    last_sent == 0.0 || last_sent.is_nan() || now - last_sent >= cooldown * 1000.0;
                if !escalated {
                    if !cooldown_elapsed {
                        let increased = matches!((value, prev_val), (Some(v), Some(p)) if v > p);
                        let (decision, reason) = if increased {
                            (
                                "suppressed_cooldown",
                                format!(
                                    "冷却期内未达 {}× 升级阈值（{} → {}）",
                                    number_to_string(esc_mult),
                                    number_to_string(prev_val.unwrap_or(0.0)),
                                    number_to_string(value.unwrap_or(0.0))
                                ),
                            )
                        } else {
                            (
                                "suppressed_dedup",
                                "同指纹事故持续中且未恶化，已去重".to_owned(),
                            )
                        };
                        self.store
                            .upsert_incident_state(&obj_with(
                                Some(ex),
                                json!({ "last_seen_at": now_iso }),
                            ))
                            .await;
                        self.record(&mut decisions, base_entry(decision, reason))
                            .await;
                        continue;
                    }
                    if !repeat {
                        self.store
                            .upsert_incident_state(&obj_with(
                                Some(ex),
                                json!({ "last_seen_at": now_iso }),
                            ))
                            .await;
                        self.record(
                            &mut decisions,
                            base_entry(
                                "suppressed_dedup",
                                "事故持续中且未恶化，跳过重复推送".into(),
                            ),
                        )
                        .await;
                        continue;
                    }
                }
            }
            if quiet && !(severity == "p0" && allow_p0) {
                let ex = existing.as_ref();
                let first = ex
                    .and_then(|e| e.get("first_seen_at"))
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| json!(now_iso));
                // What was sent keeps its severity, so that getting worse is still sent afterwards.
                let sent_severity = ex
                    .filter(|e| num0(e.get("sent_count")) > 0.0)
                    .map_or(&sig["severity"], |e| &e["severity"]);
                self.store
                    .upsert_incident_state(&json!({
                        "fingerprint": fp, "event_type": sig["event_type"], "severity": sent_severity,
                        "platform": sig["platform"], "state": "firing", "first_seen_at": first,
                        "last_seen_at": now_iso,
                        "last_sent_at": ex.and_then(|e| e.get("last_sent_at")).filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null),
                        "last_sent_value": ex.and_then(|e| nn(e.get("last_sent_value"))).cloned().unwrap_or(Value::Null),
                        "sent_count": ex.and_then(|e| e.get("sent_count")).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(0)),
                        "resolved_at": null,
                        "meta": meta_with(ex, sig["title"].as_str().unwrap_or(""), supports),
                    }))
                    .await;
                let q = anti.get("quiet_hours");
                self.record(
                    &mut decisions,
                    base_entry(
                        "suppressed_quiet_hours",
                        format!(
                            "静默时段 ({}–{}) 已抑制非 P0 告警",
                            to_js_string(prop(q, "start")),
                            to_js_string(prop(q, "end"))
                        ),
                    ),
                )
                .await;
                continue;
            }
            let mut sig = sig;
            sig["account"] = account.cloned().unwrap_or(Value::Null);
            ready.push((sig, existing));
        }
        let mut batches = Vec::new();
        if !ready.is_empty() {
            if aggregate && ready.len() > 1 {
                let events: Vec<Value> = ready.iter().map(|(s, _)| s.clone()).collect();
                let has = |s: &str| events.iter().any(|e| e["severity"].as_str() == Some(s));
                let highest = if has("p0") {
                    "p0"
                } else if has("p1") {
                    "p1"
                } else {
                    "p2"
                };
                let n = events.len();
                batches.push(Batch {
                    events: events.clone(),
                    prior: ready.iter().map(|(_, e)| e.clone()).collect(),
                    merged_count: n,
                    severity: highest.into(),
                });
                for (sig, _) in ready.iter().skip(1) {
                    self.record(
                        &mut decisions,
                        json!({
                            "created_at": now_iso, "category": "incident", "event_type": sig["event_type"],
                            "severity": sig["severity"], "platform": sig["platform"], "fingerprint": sig["fingerprint"],
                            "decision": "merged", "channel": "all", "merged_count": n,
                            "reason": format!("同窗聚合合并至主事故卡（共 {n} 项）"), "title": sig["title"],
                        }),
                    )
                    .await;
                }
            } else {
                for (sig, existing) in &ready {
                    batches.push(Batch {
                        events: vec![sig.clone()],
                        prior: vec![existing.clone()],
                        merged_count: 1,
                        severity: sig["severity"].as_str().unwrap_or("p1").into(),
                    });
                }
            }
            for (sig, existing) in &ready {
                let ex = existing.as_ref();
                let first = ex
                    .and_then(|e| e.get("first_seen_at"))
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| json!(now_iso));
                let sent = num0(ex.and_then(|e| e.get("sent_count")));
                let mut meta = meta_with(
                    ex,
                    sig["title"].as_str().unwrap_or(""),
                    sig["supports_recovery"] == json!(true),
                );
                if truthy(sig.get("account")) {
                    meta["account"] = sig["account"].clone();
                }
                meta["rise_since"] = Value::Null;
                meta["calm_since"] = Value::Null;
                self.store
                    .upsert_incident_state(&json!({
                        "fingerprint": sig["fingerprint"], "event_type": sig["event_type"], "severity": sig["severity"],
                        "platform": sig["platform"], "state": "firing", "first_seen_at": first,
                        "last_seen_at": now_iso, "last_sent_at": now_iso, "last_sent_value": sig["value"],
                        "sent_count": num(sent + 1.0), "resolved_at": null,
                        "meta": meta,
                    }))
                    .await;
            }
        }
        let mut recoveries = Vec::new();
        for st in self.store.list_incident_states().await {
            let fp = to_js_string_or_empty(st.get("fingerprint"));
            if fp.starts_with("report_watermark:") {
                continue;
            }
            let state = st.get("state").and_then(Value::as_str).unwrap_or("");
            if state != "pending_debounce" && state != "firing" {
                continue;
            }
            let et = st.get("event_type").and_then(Value::as_str).unwrap_or("");
            if seen.contains(&fp) || unavailable_event_types.contains(&et) {
                continue;
            }
            let current = st.pointer("/meta/rules").is_some();
            let mut cleared = now;
            if state == "firing" && current {
                match st.pointer("/meta/clear_since").and_then(Value::as_f64) {
                    Some(t) if now - t >= RECOVERY_HOLD_MS => cleared = t,
                    Some(_) => continue,
                    None => {
                        let meta = obj_with(st.get("meta"), json!({ "clear_since": num(now) }));
                        self.store
                            .upsert_incident_state(&obj_with(Some(&st), json!({ "meta": meta })))
                            .await;
                        continue;
                    }
                }
            }
            self.store
                .upsert_incident_state(&obj_with(
                    Some(&st),
                    json!({ "state": "resolved", "resolved_at": now_iso, "last_seen_at": now_iso }),
                ))
                .await;
            let title = st
                .pointer("/meta/title")
                .filter(|t| truthy(Some(t)))
                .cloned()
                .unwrap_or_else(|| st.get("event_type").cloned().unwrap_or(Value::Null));
            if state == "pending_debounce" || num0(st.get("sent_count")) <= 0.0 {
                if state == "pending_debounce" {
                    self.record(
                        &mut decisions,
                        json!({
                            "created_at": now_iso, "category": "incident", "event_type": st["event_type"],
                            "severity": st["severity"], "platform": st["platform"], "fingerprint": fp,
                            "decision": "suppressed_debounce", "channel": "all",
                            "reason": "瞬时抖动在防抖期内自愈，未发送告警与恢复通知", "title": title,
                        }),
                    )
                    .await;
                }
                continue;
            }
            if !current || st.pointer("/meta/supports_recovery") == Some(&Value::Bool(false)) {
                continue;
            }
            let first = date_parse(&to_js_string_or_empty(st.get("first_seen_at")));
            let dur = if first.is_finite() {
                (cleared - first).max(0.0)
            } else {
                0.0
            };
            recoveries.push(json!({
                "fingerprint": fp, "event_type": st["event_type"], "severity": "info", "platform": st["platform"],
                "title": title, "duration_ms": num(dur),
            }));
        }
        Evaluation {
            send_batches: batches,
            recoveries,
            decisions,
        }
    }

    /// The message reached no channel: the next check sends it again.
    pub async fn undo_sent(&self, batch: &Batch) {
        for (sig, prior) in batch.events.iter().zip(&batch.prior) {
            let Some(row) = self
                .get_state(sig["fingerprint"].as_str().unwrap_or(""))
                .await
            else {
                continue;
            };
            let old = |k: &str| prior.as_ref().and_then(|p| p.get(k)).cloned();
            self.store
                .upsert_incident_state(&obj_with(
                    Some(&row),
                    json!({
                        "severity": old("severity").unwrap_or_else(|| row["severity"].clone()),
                        "last_sent_at": old("last_sent_at"),
                        "last_sent_value": old("last_sent_value"),
                        "sent_count": old("sent_count").unwrap_or(json!(0)),
                    }),
                ))
                .await;
        }
    }

    /// Keep an incident open without a message: the account was already reported, or it was dead
    /// long before anyone watched it.
    pub async fn adopt(&self, sig: &Value, row: Option<&Value>, now: f64) {
        let held = row.is_some_and(|r| {
            r["state"] == "firing"
                && num0(r.get("sent_count")) > 0.0
                && r.pointer("/meta/rules").is_some()
                && r.pointer("/meta/clear_since").is_none_or(Value::is_null)
        });
        if held {
            return;
        }
        let now_iso = iso(now);
        let mut meta = meta_with(row, sig["title"].as_str().unwrap_or(""), false);
        meta["account"] = sig["account"].clone();
        let old = |k: &str| row.and_then(|r| r.get(k)).cloned();
        self.store
            .upsert_incident_state(&json!({
                "fingerprint": sig["fingerprint"], "event_type": sig["event_type"], "severity": sig["severity"],
                "platform": sig["platform"], "state": "firing",
                "first_seen_at": old("first_seen_at").unwrap_or_else(|| json!(now_iso)), "last_seen_at": now_iso,
                "last_sent_at": old("last_sent_at"), "last_sent_value": old("last_sent_value"),
                "sent_count": num(num0(row.and_then(|r| r.get("sent_count"))).max(1.0)),
                "resolved_at": null, "meta": meta,
            }))
            .await;
    }

    /// `recordDeliveryOutcome({...})`.
    pub async fn record_delivery_outcome(&self, o: &Value, now: f64) -> Option<Value> {
        let g = |k: &str, d: Value| o.get(k).filter(|v| !v.is_null()).cloned().unwrap_or(d);
        let ok = o.get("ok") != Some(&Value::Bool(false));
        self.store
            .record_delivery(&json!({
                "created_at": iso(now),
                "category": g("category", json!("incident")),
                "event_type": g("event_type", json!("incident")),
                "severity": g("severity", json!("p1")),
                "platform": g("platform", json!("all")),
                "fingerprint": g("fingerprint", json!("default")),
                "decision": if ok { "sent" } else { "failed" },
                "channel": g("channel", json!("all")),
                "merged_count": g("merged_count", json!(1)),
                "reason": g("reason", Value::Null),
                "title": g("title", Value::Null),
                "payload_preview": g("payload_preview", Value::Null),
                "latency_ms": g("latency_ms", Value::Null),
                "error_message": g("error_message", Value::Null),
            }))
            .await
    }

    /// `recordHealthySkip({...})`.
    pub async fn record_healthy_skip(&self, o: &Value, now: f64) -> Option<Value> {
        let g = |k: &str, d: Value| o.get(k).filter(|v| !v.is_null()).cloned().unwrap_or(d);
        self.store
            .record_delivery(&json!({
                "created_at": iso(now),
                "category": g("category", json!("digest")),
                "event_type": g("event_type", json!("digest")),
                "severity": "info",
                "platform": g("platform", json!("all")),
                "fingerprint": g("fingerprint", json!("healthy_skip")),
                "decision": "skipped_healthy",
                "channel": "all",
                "reason": g("reason", json!("全部指标正常，跳过冗余推送")),
                "title": g("title", Value::Null),
            }))
            .await
    }
}

/// An in-process [`AuditStore`] with `NotifyAuditRepo`'s row shapes (tests, no database).
#[derive(Default)]
pub struct MemoryAudit {
    pub states: Mutex<Vec<Value>>,
    pub deliveries: Mutex<Vec<Value>>,
    /// Monotonic insert order for `last_seen_at` ties (SQLite rowid order).
    seq: Mutex<u64>,
    pub ids: Mutex<u64>,
}

fn safe_str(v: Js<'_>, max: usize) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(x) => json!(vm2_core::jscompat_local::utf16_prefix(
            &to_js_string(Some(x)),
            max
        )),
    }
}

fn s_or(v: Js<'_>, d: &str, max: usize) -> String {
    let s = if truthy(v) {
        to_js_string(v)
    } else {
        d.to_owned()
    };
    vm2_core::jscompat_local::utf16_prefix(&s, max).to_owned()
}

fn finite_or_null(v: Js<'_>) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) if s.is_empty() => Value::Null,
        Some(x) => {
            let n = to_number(Some(x));
            if n.is_finite() { num(n) } else { Value::Null }
        }
    }
}

/// `mapDeliveryRow(row)` shape from a `recordDelivery` entry.
pub fn delivery_row(e: &Value, id: String, now_iso: &str) -> Value {
    let merged = {
        let n = num0(e.get("merged_count"));
        let n = if n == 0.0 || n.is_nan() { 1.0 } else { n };
        n.max(1.0)
    };
    let fp_src = if truthy(e.get("fingerprint")) {
        e.get("fingerprint")
    } else {
        e.get("event_type")
    };
    let fingerprint = s_or(fp_src, "default", 160);
    let latency = match nn(e.get("latency_ms")) {
        None => Value::Null,
        Some(x) => {
            let n = to_number(Some(x));
            num(round(if n.is_nan() { 0.0 } else { n }).max(0.0))
        }
    };
    let rid = if truthy(e.get("id")) {
        to_js_string(e.get("id"))
    } else {
        id
    };
    let created = if truthy(e.get("created_at")) {
        to_js_string(e.get("created_at"))
    } else {
        now_iso.to_owned()
    };
    json!({
        "id": rid,
        "created_at": created,
        "category": s_or(e.get("category"), "incident", 40),
        "event_type": s_or(e.get("event_type"), "unknown", 80),
        "severity": s_or(e.get("severity"), "info", 16),
        "platform": s_or(e.get("platform"), "all", 32),
        "fingerprint": fingerprint,
        "decision": s_or(e.get("decision"), "sent", 40),
        "channel": s_or(e.get("channel"), "all", 32),
        "merged_count": num(merged),
        "reason": safe_str(e.get("reason"), 400),
        "title": safe_str(e.get("title"), 240),
        "payload_preview": safe_str(e.get("payload_preview"), 2000),
        "latency_ms": latency,
        "error_message": safe_str(e.get("error_message"), 400),
    })
}

/// `mapIncidentRow(upsert(state))`.
fn incident_row(s: &Value, prev_first: Option<&Value>, now_iso: &str) -> Value {
    let t = |k: &str, d: &str| {
        if truthy(s.get(k)) {
            to_js_string(s.get(k))
        } else {
            d.to_owned()
        }
    };
    let explicit_first =
        truthy(s.get("first_seen_at")).then(|| to_js_string(s.get("first_seen_at")));
    let first = match (explicit_first, prev_first) {
        (Some(f), _) => json!(f),
        (None, Some(p)) => p.clone(),
        (None, None) => json!(now_iso),
    };
    let meta = match s.get("meta") {
        None | Some(Value::Null) => match s.get("meta_json") {
            Some(Value::String(m)) => serde_json::from_str(m).unwrap_or(Value::Null),
            _ => Value::Null,
        },
        Some(m) => m.clone(),
    };
    let sent = {
        let n = num0(s.get("sent_count"));
        round(if n.is_nan() { 0.0 } else { n }).max(0.0)
    };
    json!({
        "fingerprint": to_js_string(s.get("fingerprint")).trim(),
        "event_type": t("event_type", "unknown"),
        "severity": t("severity", "p1"),
        "platform": t("platform", "all"),
        "state": t("state", "pending_debounce"),
        "first_seen_at": first,
        "last_seen_at": t("last_seen_at", now_iso),
        "last_sent_at": if truthy(s.get("last_sent_at")) { json!(to_js_string(s.get("last_sent_at"))) } else { Value::Null },
        "last_sent_value": finite_or_null(s.get("last_sent_value")),
        "sent_count": num(sent),
        "resolved_at": if truthy(s.get("resolved_at")) { json!(to_js_string(s.get("resolved_at"))) } else { Value::Null },
        "meta": meta,
    })
}

#[async_trait]
impl AuditStore for MemoryAudit {
    async fn get_incident_state(&self, fp: &str) -> Option<Value> {
        let fp = fp.trim();
        self.states
            .lock()
            .iter()
            .find(|s| s["row"]["fingerprint"].as_str() == Some(fp))
            .map(|s| s["row"].clone())
    }
    async fn list_incident_states(&self) -> Vec<Value> {
        let mut all: Vec<Value> = self.states.lock().clone();
        // ORDER BY last_seen_at DESC, ties in rowid order.
        all.sort_by(|a, b| {
            let la = a["row"]["last_seen_at"].as_str().unwrap_or("");
            let lb = b["row"]["last_seen_at"].as_str().unwrap_or("");
            lb.cmp(la)
                .then_with(|| a["seq"].as_u64().cmp(&b["seq"].as_u64()))
        });
        all.into_iter().map(|s| s["row"].clone()).collect()
    }
    async fn upsert_incident_state(&self, row: &Value) -> Option<Value> {
        let fp = match nn(row.get("fingerprint")) {
            Some(f) => to_js_string(Some(f)).trim().to_owned(),
            None => String::new(),
        };
        if fp.is_empty() {
            return None;
        }
        let now_iso = iso(vm2_core::jscompat_local::time::now_millis());
        let mut states = self.states.lock();
        let pos = states
            .iter()
            .position(|s| s["row"]["fingerprint"].as_str() == Some(&fp));
        let prev_first = pos.map(|p| states[p]["row"]["first_seen_at"].clone());
        let r = incident_row(row, prev_first.as_ref(), &now_iso);
        match pos {
            Some(p) => states[p]["row"] = r.clone(),
            None => {
                let mut seq = self.seq.lock();
                *seq += 1;
                states.push(json!({ "seq": *seq, "row": r.clone() }));
            }
        }
        Some(r)
    }
    async fn record_delivery(&self, entry: &Value) -> Option<Value> {
        let mut ids = self.ids.lock();
        *ids += 1;
        let r = delivery_row(
            entry,
            format!("mem-{}", *ids),
            &iso(vm2_core::jscompat_local::time::now_millis()),
        );
        self.deliveries.lock().push(r.clone());
        Some(r)
    }
    async fn prune_deliveries(&self, retention_days: f64, now: f64) {
        let days = round(retention_days).clamp(1.0, 365.0);
        let cutoff = iso(now - days * 86_400_000.0);
        self.deliveries
            .lock()
            .retain(|d| d["created_at"].as_str().unwrap_or("") >= cutoff.as_str());
    }
    async fn get_summary(&self, range: &str, now: f64) -> Option<Value> {
        let hours = match range {
            "7d" => 24.0 * 7.0,
            "30d" => 24.0 * 30.0,
            _ => 24.0,
        };
        let start = iso(now - hours * 3_600_000.0);
        let rows: Vec<Value> = self
            .deliveries
            .lock()
            .iter()
            .filter(|d| d["created_at"].as_str().unwrap_or("") >= start.as_str())
            .cloned()
            .collect();
        let active = self
            .states
            .lock()
            .iter()
            .filter(|s| s["row"]["state"].as_str() == Some("firing"))
            .count();
        Some(vm2_store::repos::notify_audit::compute_efficiency_kpi(
            &rows,
            active as f64,
        ))
    }
}

/// The production store: PostgreSQL `notify_deliveries` / `notify_incident_state`.
pub struct PgAudit {
    pub repo: vm2_store::repos::notify_audit::NotifyAuditRepo,
}

#[async_trait]
impl AuditStore for PgAudit {
    async fn get_incident_state(&self, fp: &str) -> Option<Value> {
        let r = self.repo.get_incident_state(fp).await.ok()??;
        serde_json::to_value(r).ok()
    }
    async fn list_incident_states(&self) -> Vec<Value> {
        self.repo
            .list_incident_states(None)
            .await
            .map(|v| {
                v.into_iter()
                    .filter_map(|r| serde_json::to_value(r).ok())
                    .collect()
            })
            .unwrap_or_default()
    }
    async fn upsert_incident_state(&self, row: &Value) -> Option<Value> {
        let m = row.as_object()?;
        let r = self.repo.upsert_incident_state(m).await.ok()??;
        serde_json::to_value(r).ok()
    }
    async fn record_delivery(&self, entry: &Value) -> Option<Value> {
        let m = entry.as_object()?;
        let r = self.repo.record_delivery(m).await.ok()?;
        serde_json::to_value(r).ok()
    }
    async fn prune_deliveries(&self, retention_days: f64, now: f64) {
        let _ = self
            .repo
            .prune_deliveries(Some(retention_days), Some(now as i64))
            .await;
    }
    async fn get_summary(&self, range: &str, now: f64) -> Option<Value> {
        self.repo.get_summary(range, Some(now as i64)).await.ok()
    }
}
