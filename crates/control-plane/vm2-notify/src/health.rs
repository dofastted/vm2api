//! One slot's live health for notifications: the scheduler's credential verdict plus the two-state
//! fields `enrich_vm` puts on the slot view, read in the same order as the VM page
//! (`web/src/lib/health-verdict.ts` `verdictPrimaryView`, `vm-status.ts` `availabilityStateOf`).

use crate::js::*;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotState {
    /// Serving, or only busy right now.
    Valid,
    Limited,
    Banned,
    Revoked,
    /// The credential needs an operator (reauthorize, verify the account, ...).
    Invalid,
    /// Not serving, but the credential is not known to be bad.
    Fault,
    /// Switched off or paused by an operator, or an empty slot.
    Off,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SlotHealth {
    pub state: SlotState,
    pub label: Option<String>,
    /// When the current problem started; never a "last checked" time.
    pub since: Option<String>,
}

impl SlotHealth {
    pub fn usable(&self) -> bool {
        matches!(self.state, SlotState::Valid | SlotState::Limited)
    }
    /// Banned accounts share the `revoked` event switch and counters.
    pub fn revoked(&self) -> bool {
        matches!(self.state, SlotState::Banned | SlotState::Revoked)
    }
}

/// Seats, concurrency and rate caps free up by themselves: a busy account is a working one.
pub fn only_busy(reasons: Js<'_>) -> bool {
    let reasons = arr(reasons);
    !reasons.is_empty()
        && reasons.iter().all(|r| {
            matches!(
                r.as_str(),
                Some(
                    "seats_full"
                        | "concurrency_full"
                        | "sessions_full"
                        | "rpm_full"
                        | "kernel_busy"
                )
            )
        })
}

/// Ban codes a slot record can hold. The two-state mapping knows only some of them and calls the
/// rest a cooldown.
const BAN_REASONS: [&str; 8] = [
    "account_banned",
    "account_deactivated",
    "account_suspended",
    "account_tos_disabled",
    "gemini_account_suspended",
    "organization_disabled",
    "permanent_ban",
    "workspace_deactivated",
];

fn action_label(action: Option<&str>) -> &'static str {
    match action {
        Some("reauth") => "需重新授权",
        Some("verify_account") => "需验证账号",
        Some("change_location") => "地区不受支持",
        Some("change_client") => "客户端不受支持",
        Some("check_eligibility") => "无服务资格",
        Some("new_credential") => "需更换凭证",
        _ => "需人工处理",
    }
}

fn reason_label(reason: &str) -> &'static str {
    match reason {
        "permanent_ban" => "账号封禁",
        "ban_suspected" => "疑似封禁（复核中）",
        "auth_dead" => "凭证失效",
        "offline" => "已离线",
        "proxy_not_ready" => "代理不可用",
        "license_invalid" => "授权无效",
        "hard_fault_cooldown" => "故障冷却",
        _ => "不可用",
    }
}

/// `since` of the credential finding in a `health_verdict`.
pub fn credential_since(verdict: &Value) -> Option<String> {
    arr(verdict.get("findings"))
        .iter()
        .find(|f| f["axis"] == "credential")
        .and_then(|f| f["since"].as_f64())
        .filter(|ms| *ms > 0.0)
        .map(iso)
}

/// Label of a `reauth_required` Gemini verdict.
pub fn gemini_reauth_label(verdict: &Value) -> &'static str {
    match verdict["credential"]["action"].as_str() {
        None => "需重新授权",
        action => action_label(action),
    }
}

/// `None` when the row has no live fields; the caller then classifies the stored record.
pub fn slot_health(v: &Value) -> Option<SlotHealth> {
    let available = match v.get("availability_state").and_then(Value::as_str)? {
        "available" => true,
        "unavailable" => false,
        _ => return None,
    };
    let text = |k: &str| Some(str_trim(v.get(k))).filter(|s| !s.is_empty());
    let local_reason = text("unschedulable_reason").unwrap_or_default();
    let local_at = text("unschedulable_at");
    let of = |state, label: Option<String>, since| {
        Some(SlotHealth {
            state,
            label,
            since,
        })
    };

    // Only an enforced verdict decides scheduling, so only that one may name the cause.
    let verdict = v
        .get("health_verdict")
        .filter(|h| h.is_object() && v["health_mode"] == "enforce");
    if let Some(h) = verdict {
        let cred = &h["credential"];
        // The finding moves on when the same failure is seen again; the slot record does not.
        let since = match (credential_since(h), local_at.clone()) {
            (Some(a), Some(b)) => Some(if date_parse(&b) < date_parse(&a) {
                b
            } else {
                a
            }),
            (a, b) => a.or(b),
        };
        let dead = match cred["kind"].as_str() {
            Some("banned") => Some((SlotState::Banned, "账号封禁")),
            Some("revoked") => Some((SlotState::Revoked, "凭证已吊销")),
            Some("needs_user_action") => {
                Some((SlotState::Invalid, action_label(cred["action"].as_str())))
            }
            Some("suspected_ban") => Some((SlotState::Fault, "疑似封禁（复核中）")),
            Some("unknown")
                if arr(h.get("findings"))
                    .iter()
                    .any(|f| f["axis"] == "credential" && f["code"] == "auth_rejected") =>
            {
                Some((SlotState::Fault, "认证被拒"))
            }
            _ => None,
        };
        if let Some((state, label)) = dead {
            return of(state, Some(label.into()), since);
        }
        if h.get("operator_pause").is_some_and(Value::is_object) {
            return of(SlotState::Off, Some("临时暂停".into()), None);
        }
    }

    // The scheduler has already dropped expired cooldowns from the verdict.
    let capacity = verdict.and_then(|h| {
        arr(h.get("capacity"))
            .iter()
            .find_map(|c| match c["kind"].as_str() {
                Some("quota_exhausted") => Some("额度耗尽"),
                Some("rate_limited") => Some("429 限流"),
                Some("overloaded") => Some("上游过载"),
                _ => None,
            })
    });
    let path = verdict.and_then(|h| h["path"]["fault"].as_str());

    if available {
        if !truthy(v.get("has_token")) {
            return of(SlotState::Off, Some("无凭证".into()), None);
        }
        match path {
            Some("proxy_egress") => {
                return of(SlotState::Fault, Some("代理出口异常".into()), None);
            }
            Some("host_admission") => {
                return of(SlotState::Fault, Some("宿主机准入受限".into()), None);
            }
            _ => {}
        }
        let reasons = v.get("restrict_reasons");
        let limited = capacity.is_some()
            || path.is_some_and(|p| p != "kernel_busy")
            || ((truthy(v.get("restricted")) || !arr(reasons).is_empty()) && !only_busy(reasons));
        return if limited {
            of(
                SlotState::Limited,
                capacity
                    .map(str::to_owned)
                    .or_else(|| text("restriction_text")),
                None,
            )
        } else {
            of(SlotState::Valid, None, None)
        };
    }

    let reasons: Vec<&str> = arr(v.get("unavailable_reasons"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let has = |r: &str| reasons.contains(&r);
    if v["schedule_state"] == "off" {
        return of(SlotState::Off, Some("调度关".into()), None);
    }
    // The scheduler sorts its reasons into these two by keyword. When the enforced verdict does not
    // confirm a dead credential and the slot record has no reason either, it is only a fault.
    let confirmed = verdict.is_none() || !local_reason.is_empty();
    let banned = has("permanent_ban") || BAN_REASONS.contains(&local_reason.as_str());
    if banned && local_reason != "oauth_revoked" && confirmed {
        return of(SlotState::Banned, Some("账号封禁".into()), local_at);
    }
    if (has("auth_dead") || local_reason == "oauth_revoked") && confirmed {
        return match local_reason.as_str() {
            "no_credential" => of(SlotState::Off, Some("无凭证".into()), None),
            "oauth_revoked" => of(SlotState::Revoked, Some("凭证已吊销".into()), local_at),
            _ => of(
                SlotState::Invalid,
                text("unschedulable_text").or_else(|| Some("凭证失效".into())),
                local_at,
            ),
        };
    }
    if !truthy(v.get("has_token")) {
        return of(SlotState::Off, Some("无凭证".into()), None);
    }
    let label = text("unschedulable_text")
        .or_else(|| text("unavailable_text"))
        .unwrap_or_else(|| reason_label(reasons.first().copied().unwrap_or("")).into());
    of(SlotState::Fault, Some(label), local_at)
}

#[cfg(test)]
mod tests {
    use crate::pool::{classify_account, summarize_pool_availability};
    use crate::snapshot::{classify_platform_accounts, classify_vm_for_platform};
    use serde_json::{Value, json};

    /// 2026-12-23 09:00 Asia/Shanghai, when the wrong daily report went out.
    const NOW: f64 = 1_797_987_600_000.0;
    /// 2026-12-20T21:29:40Z.
    const BANNED_AT: i64 = 1_797_802_180_000;
    const TZ: &str = "Asia/Shanghai";

    fn slot(patch: Value) -> Value {
        let mut v = json!({
            "id": "vm-1", "platform": "openai", "email": "a@example.com", "has_token": true,
            "availability": { "key": "ok", "text": "可用", "usable": true, "accept": true },
            "availability_state": "available", "restricted": false, "restrict_reasons": [],
            "unavailable_reasons": [], "schedule_state": "on", "health_mode": "enforce",
            "health_verdict": { "credential": { "kind": "valid" }, "findings": [] },
            // Written by every refresh and probe.
            "refreshed_at": "2026-12-23T00:58:00.000Z", "updated_at": "2026-12-23T00:58:00.000Z",
        });
        for (k, x) in patch.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    }
    fn dead(kind: Value, code: &str) -> Value {
        slot(json!({
            "availability": { "key": "bad", "text": "revoke", "usable": false, "reason": "oauth_revoked" },
            "availability_state": "unavailable", "unavailable_reasons": ["auth_dead"],
            "schedule_state": "unschedulable",
            "health_verdict": { "credential": kind, "findings": [
                { "axis": "credential", "code": code, "since": BANNED_AT }
            ] },
        }))
    }
    fn platform(vms: &[Value], today: Option<&Value>) -> Value {
        classify_platform_accounts(vms, &[], today, NOW, TZ)["openai"].clone()
    }

    #[test]
    fn an_old_ban_is_named_as_a_ban_and_is_not_new_today() {
        let vm = dead(json!({ "kind": "banned" }), "account_banned");
        let a = classify_account(&vm, NOW);
        assert_eq!(a["status"], "账号封禁");
        assert_eq!((&a["revoked"], &a["banned"]), (&json!(true), &json!(true)));
        assert_eq!(a["issue_at"], "2026-12-20T21:29:40.000Z");
        assert_eq!(a["today_revoked"], false);
        assert_eq!(a["today_unavailable"], false);
        let c = classify_vm_for_platform(&vm, NOW - 9.0 * 3_600_000.0);
        assert_eq!(c.label.as_deref(), Some("账号封禁"));
        assert_eq!(c.issue_at.as_deref(), Some("2026-12-20T21:29:40.000Z"));
        assert!(!c.fallback_today_revoked);
    }

    #[test]
    fn a_missing_start_time_is_not_replaced_by_the_last_refresh() {
        let mut vm = dead(json!({ "kind": "revoked" }), "credential_revoked");
        vm["health_verdict"]["findings"] = json!([]);
        let a = classify_account(&vm, NOW);
        assert_eq!(a["revoked"], true);
        assert_eq!(a["issue_at"], Value::Null);
        assert_eq!(a["today_revoked"], false);
    }

    #[test]
    fn suspected_bans_and_transient_faults_are_not_credential_failures() {
        let suspected = dead(json!({ "kind": "suspected_ban" }), "ban_suspected");
        let cooling = slot(json!({
            "availability_state": "unavailable", "unavailable_reasons": ["hard_fault_cooldown"],
            "unavailable_transient": true,
        }));
        for vm in [suspected, cooling] {
            let a = classify_account(&vm, NOW);
            assert_eq!(a["usable"], false);
            assert_eq!(
                (&a["revoked"], &a["invalid"]),
                (&json!(false), &json!(false))
            );
            let p = platform(&[vm], None);
            assert_eq!((&p["invalid"], &p["fault"]), (&json!(0), &json!(1)));
            assert_eq!(p["unavailable"], json!(1));
        }
    }

    #[test]
    fn switched_off_and_empty_slots_are_not_failures() {
        let off = slot(json!({
            "availability": { "key": "off", "text": "调度关", "usable": false },
            "availability_state": "unavailable", "unavailable_reasons": ["disabled"],
            "schedule_state": "off",
        }));
        let empty = slot(json!({
            "has_token": false, "availability_state": "unavailable",
            "unavailable_reasons": ["auth_dead"], "unschedulable_reason": "no_credential",
            "schedule_state": "unschedulable",
        }));
        let a = classify_account(&off, NOW);
        assert_eq!((&a["off"], &a["invalid"]), (&json!(true), &json!(false)));
        assert_eq!(a["today_unavailable"], false);
        let p = platform(&[off, empty], None);
        assert_eq!((&p["invalid"], &p["inactive"]), (&json!(0), &json!(2)));
        assert_eq!(p["enabled"], json!(0));
    }

    #[test]
    fn busy_accounts_are_valid_and_every_slot_is_counted_once() {
        let busy =
            slot(json!({ "restricted": true, "restrict_reasons": ["seats_full", "kernel_busy"] }));
        let limited = slot(json!({
            "restricted": true, "restrict_reasons": ["seats_full", "quota_gate_reached"],
            "restriction_text": "额度触线",
        }));
        let p = platform(&[busy.clone(), limited.clone()], None);
        assert_eq!((&p["valid"], &p["limited"]), (&json!(1), &json!(1)));
        assert_eq!(p["recoverable"], json!(1));
        assert_eq!((&p["available"], &p["restricted"]), (&json!(2), &json!(1)));
        let s = summarize_pool_availability(&[busy, limited], NOW, None, None);
        assert_eq!((&s["available"], &s["limited"]), (&json!(2), &json!(1)));
    }

    struct Fake {
        now: parking_lot::Mutex<f64>,
        vms: parking_lot::Mutex<Vec<Value>>,
        sent: parking_lot::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl crate::monitor::Ports for Fake {
        fn now(&self) -> f64 {
            *self.now.lock()
        }
        async fn snapshot(&self) -> Option<Value> {
            let vms = self.vms.lock().clone();
            let mut s = summarize_pool_availability(&vms, self.now(), None, None);
            s[crate::monitor::RAW_VMS] = Value::Array(vms);
            Some(s)
        }
        async fn ops(&self, _: &Value, _: f64, _: bool) -> Option<crate::monitor::OpsInputs> {
            Some(crate::monitor::OpsInputs {
                today_revoked: Some(json!({ "openai": 0 })),
                ..Default::default()
            })
        }
        async fn send(&self, _: &Value, m: &Value, _: Option<&[String]>) -> Value {
            self.sent.lock().push(m["text"].as_str().unwrap().into());
            json!({ "ok": true })
        }
        fn custom_send(&self) -> bool {
            true
        }
    }

    fn monitor(vms: Vec<Value>) -> (std::sync::Arc<Fake>, crate::monitor::Monitor) {
        let fake = std::sync::Arc::new(Fake {
            now: parking_lot::Mutex::new(NOW),
            vms: parking_lot::Mutex::new(vms),
            sent: Default::default(),
        });
        let cfg = json!({
            "enabled": true, "min_available": 1,
            "events": { "digest": false, "revoked": true, "invalid": true, "pool_empty": false },
        });
        let audit = std::sync::Arc::new(crate::noise::MemoryAudit::default());
        let m = crate::monitor::Monitor::new(&cfg, fake.clone(), Some(audit), "");
        (fake, m)
    }

    /// Before the scheduler has hydrated, the view carries the slot record only, and maps
    /// `account_banned` to a generic fault. Reading it as one would alert the ban again afterwards.
    #[test]
    fn a_recorded_ban_stays_a_ban_without_live_data() {
        let mut v = dead(json!({ "kind": "banned" }), "account_banned");
        v["health_verdict"] = Value::Null;
        v["health_mode"] = Value::Null;
        v["unavailable_reasons"] = json!(["hard_fault_cooldown"]);
        v["unschedulable_reason"] = json!("account_banned");
        let h = super::slot_health(&v).unwrap();
        assert_eq!(h.state, super::SlotState::Banned);
    }

    #[tokio::test]
    async fn the_daily_report_does_not_repeat_an_old_ban() {
        let (fake, m) = monitor(vec![
            slot(json!({})),
            dead(json!({ "kind": "banned" }), "account_banned"),
        ]);
        m.send_report("daily", true).await;
        let sent = fake.sent.lock();
        assert!(sent[0].contains("OpenAI: 1 / 0 / 1 / 0 / 0"), "{}", sent[0]);
        assert!(!sent[0].contains("今日新增异常"), "{}", sent[0]);
    }

    #[tokio::test]
    async fn only_a_confirmed_ban_is_alerted_and_it_is_called_a_ban() {
        let (fake, m) = monitor(vec![slot(json!({}))]);
        let step = async |vm: Option<Value>| {
            if let Some(vm) = vm {
                *fake.vms.lock() = vec![vm];
            }
            *fake.now.lock() += 40_000.0;
            m.run_once(true, false, false).await;
        };
        step(None).await;
        step(Some(dead(
            json!({ "kind": "suspected_ban" }),
            "ban_suspected",
        )))
        .await;
        step(None).await;
        assert!(fake.sent.lock().is_empty(), "{:?}", fake.sent.lock());
        step(Some(dead(json!({ "kind": "banned" }), "account_banned"))).await;
        step(None).await;
        let sent = fake.sent.lock();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("OpenAI 账号封禁"), "{}", sent[0]);
        assert!(!sent[0].contains("吊销"), "{}", sent[0]);
    }

    #[test]
    fn a_keyword_match_does_not_override_a_valid_verdict() {
        for reason in ["auth_dead", "permanent_ban"] {
            let vm = slot(json!({
                "availability_state": "unavailable", "unavailable_reasons": [reason],
            }));
            let a = classify_account(&vm, NOW);
            assert_eq!(
                (&a["usable"], &a["revoked"], &a["invalid"]),
                (&json!(false), &json!(false), &json!(false))
            );
        }
    }

    #[test]
    fn a_verdict_that_is_not_enforced_does_not_decide() {
        let mut vm = slot(json!({ "health_mode": "shadow" }));
        vm["health_verdict"]["credential"] = json!({ "kind": "banned" });
        assert_eq!(classify_account(&vm, NOW)["usable"], true);
    }

    #[test]
    fn a_ban_missing_from_the_lifecycle_table_still_counts_today() {
        let mut vm = dead(json!({ "kind": "revoked" }), "credential_revoked");
        vm["health_verdict"]["findings"][0]["since"] = json!(NOW - 3_600_000.0);
        let p = platform(&[vm], Some(&json!({ "openai": 0 })));
        assert_eq!(p["today_revoked"], json!(1));
    }

    #[test]
    fn rows_without_live_fields_keep_the_stored_classification() {
        let vm = json!({
            "id": "vm-1", "platform": "openai", "has_token": true,
            "availability": { "key": "bad", "usable": false, "reason": "oauth_revoked" },
        });
        assert_eq!(super::slot_health(&vm), None);
        assert_eq!(classify_account(&vm, NOW)["revoked"], true);
    }
}
