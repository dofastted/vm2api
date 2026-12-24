//! Notification sequences seen on PH24 (2026-12-23/24): one state, one message.

use crate::monitor::{Monitor, OpsInputs, Ports, RAW_VMS};
use crate::noise::{AuditStore, MemoryAudit};
use crate::pool::summarize_pool_availability;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::sync::Arc;

/// 2026-12-24T09:33:00Z.
const NOW: f64 = 1_798_104_780_000.0;
const MIN: f64 = 60_000.0;

struct Fake {
    now: Mutex<f64>,
    vms: Mutex<Vec<Value>>,
    ops: Mutex<OpsInputs>,
    sent: Mutex<Vec<String>>,
    down: Mutex<bool>,
}

#[async_trait::async_trait]
impl Ports for Fake {
    fn now(&self) -> f64 {
        *self.now.lock()
    }
    async fn snapshot(&self) -> Option<Value> {
        let vms = self.vms.lock().clone();
        let mut s = summarize_pool_availability(&vms, self.now(), None, None);
        s[RAW_VMS] = Value::Array(vms);
        Some(s)
    }
    async fn ops(&self, _: &Value, _: f64, _: bool) -> Option<OpsInputs> {
        Some(self.ops.lock().clone())
    }
    async fn send(&self, _: &Value, m: &Value, _: Option<&[String]>) -> Value {
        if *self.down.lock() {
            return json!({ "ok": false, "error": "timeout" });
        }
        self.sent.lock().push(m["text"].as_str().unwrap().into());
        json!({ "ok": true })
    }
    fn custom_send(&self) -> bool {
        true
    }
}

struct Run {
    fake: Arc<Fake>,
    audit: Arc<MemoryAudit>,
    cfg: Value,
    monitor: Monitor,
}

impl Run {
    fn new(vms: Vec<Value>, cfg: Value) -> Self {
        let fake = Arc::new(Fake {
            now: Mutex::new(NOW),
            vms: Mutex::new(vms),
            ops: Default::default(),
            sent: Default::default(),
            down: Default::default(),
        });
        let audit = Arc::new(MemoryAudit::default());
        let monitor = Monitor::new(&cfg, fake.clone(), Some(audit.clone()), "");
        Self {
            fake,
            audit,
            cfg,
            monitor,
        }
    }
    /// A new process over the same database.
    fn restart(&mut self) {
        self.monitor = Monitor::new(&self.cfg, self.fake.clone(), Some(self.audit.clone()), "");
    }
    /// Checks every two minutes; the messages sent meanwhile.
    async fn minutes(&self, n: usize) -> Vec<String> {
        for _ in 0..n.div_ceil(2) {
            *self.fake.now.lock() += 2.0 * MIN;
            self.monitor.run_once(true, false, false).await;
        }
        std::mem::take(&mut *self.fake.sent.lock())
    }
    fn vms(&self, vms: Vec<Value>) {
        *self.fake.vms.lock() = vms;
    }
}

fn cfg(min_available: u32) -> Value {
    json!({
        "enabled": true, "min_available": min_available,
        "events": { "digest": true, "revoked": true, "invalid": true, "vm_down": true },
    })
}

fn ok(id: &str) -> Value {
    json!({
        "id": id, "platform": "openai", "email": format!("{id}@example.com"), "has_token": true,
        "availability": { "key": "ok", "text": "可用", "usable": true, "accept": true },
        "availability_state": "available", "restricted": false, "restrict_reasons": [],
        "unavailable_reasons": [], "schedule_state": "on", "health_mode": "enforce",
        "health_verdict": { "credential": { "kind": "valid" }, "findings": [] },
    })
}

fn limited(id: &str) -> Value {
    let mut v = ok(id);
    v["restricted"] = json!(true);
    v["restrict_reasons"] = json!(["quota_exhausted"]);
    v
}

/// vm-45: the refresh got 401 at 09:31:25Z.
fn revoked(id: &str, at: &str) -> Value {
    let mut v = ok(id);
    v["availability_state"] = json!("unavailable");
    v["unavailable_reasons"] = json!(["auth_dead"]);
    v["schedule_state"] = json!("unschedulable");
    v["unschedulable_reason"] = json!("oauth_revoked");
    v["unschedulable_at"] = json!(at);
    v
}

const AT: &str = "2026-12-24T09:31:25.617Z";

#[tokio::test]
async fn a_revoked_account_is_reported_once_across_flaps_and_restarts() {
    let mut r = Run::new(vec![ok("vm-1"), ok("vm-45")], cfg(1));
    assert_eq!(r.minutes(4).await, Vec::<String>::new());
    r.vms(vec![ok("vm-1"), revoked("vm-45", AT)]);
    let sent = r.minutes(10).await;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("vm-45@example.com"), "{}", sent[0]);
    // One round reads it as usable, then the same failure is back.
    r.vms(vec![ok("vm-1"), ok("vm-45")]);
    r.minutes(2).await;
    r.vms(vec![ok("vm-1"), revoked("vm-45", AT)]);
    assert_eq!(r.minutes(30).await, Vec::<String>::new());
    r.restart();
    assert_eq!(r.minutes(30).await, Vec::<String>::new());
    // Reauthorized, and revoked again hours later: a new state.
    r.vms(vec![ok("vm-1"), ok("vm-45")]);
    assert_eq!(r.minutes(120).await, Vec::<String>::new());
    r.vms(vec![
        ok("vm-1"),
        revoked("vm-45", "2026-12-24T13:00:00.000Z"),
    ]);
    assert_eq!(r.minutes(10).await.len(), 1);
}

#[tokio::test]
async fn an_account_that_died_while_the_process_was_down_is_still_reported() {
    let mut r = Run::new(vec![ok("vm-1"), ok("vm-45")], cfg(1));
    r.minutes(4).await;
    r.vms(vec![ok("vm-1"), revoked("vm-45", AT)]);
    r.restart();
    assert_eq!(r.minutes(10).await.len(), 1);
}

/// The rows v2.0.257 left behind: resolved right after the message.
#[tokio::test]
async fn upgrading_does_not_repeat_what_was_already_sent() {
    let r = Run::new(vec![ok("vm-1"), revoked("vm-45", AT)], cfg(1));
    r.audit
        .upsert_incident_state(&json!({
            "fingerprint": "cred_unavail:revoked:openai:vm-45", "event_type": "revoked", "severity": "p1",
            "platform": "openai", "state": "resolved", "first_seen_at": "2026-12-24T09:33:39.915Z",
            "last_seen_at": "2026-12-24T09:35:04.940Z", "last_sent_at": "2026-12-24T09:33:39.915Z",
            "last_sent_value": 1, "sent_count": 1, "resolved_at": "2026-12-24T09:35:04.940Z",
            "meta": { "title": "OpenAI 凭证吊销（30s 复核确认）", "supports_recovery": false },
        }))
        .await;
    assert_eq!(r.minutes(30).await, Vec::<String>::new());
}

#[tokio::test]
async fn two_revoked_accounts_are_not_summed_up_in_another_alert() {
    let r = Run::new(vec![ok("vm-1"), ok("vm-45"), ok("vm-61")], cfg(1));
    r.minutes(4).await;
    r.vms(vec![ok("vm-1"), revoked("vm-45", AT), ok("vm-61")]);
    let mut sent = r.minutes(20).await;
    r.vms(vec![
        ok("vm-1"),
        revoked("vm-45", AT),
        revoked("vm-61", "2026-12-24T10:05:36.263Z"),
    ]);
    sent.extend(r.minutes(20).await);
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert!(!sent[1].contains("vm-45@example.com"), "{}", sent[1]);
}

#[tokio::test]
async fn a_failed_delivery_is_sent_later() {
    let r = Run::new(vec![ok("vm-1"), ok("vm-45")], cfg(1));
    r.minutes(4).await;
    r.vms(vec![ok("vm-1"), revoked("vm-45", AT)]);
    *r.fake.down.lock() = true;
    r.minutes(6).await;
    *r.fake.down.lock() = false;
    assert_eq!(r.minutes(10).await.len(), 1);
}

#[tokio::test]
async fn an_emptied_pool_is_not_a_recovered_one() {
    let three = |f: fn(&str) -> Value| vec![f("vm-1"), limited("vm-2"), limited("vm-3")];
    let r = Run::new(three(ok), cfg(3));
    let sent = r.minutes(6).await;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    r.vms(three(limited));
    let sent = r.minutes(60).await;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("账号全部受限或不可用"), "{}", sent[0]);
}

#[tokio::test]
async fn a_pool_crossing_the_threshold_back_and_forth_is_one_incident() {
    let r = Run::new(vec![ok("vm-1"), limited("vm-2")], cfg(2));
    let mut sent = r.minutes(6).await;
    for _ in 0..4 {
        r.vms(vec![ok("vm-1"), ok("vm-2")]);
        sent.extend(r.minutes(6).await);
        r.vms(vec![ok("vm-1"), limited("vm-2")]);
        sent.extend(r.minutes(6).await);
    }
    assert_eq!(sent.len(), 1, "{sent:#?}");
    r.vms(vec![ok("vm-1"), ok("vm-2")]);
    let sent = r.minutes(40).await;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("已恢复"), "{}", sent[0]);
}

/// Google: one account, all of them working, `min_available` 5.
#[tokio::test]
async fn a_pool_with_every_account_working_is_not_low() {
    let r = Run::new(vec![ok("vm-1")], cfg(5));
    r.audit
        .upsert_incident_state(&json!({
            "fingerprint": "pool_low:openai", "event_type": "platform_pool_low", "severity": "p1",
            "platform": "openai", "state": "firing", "first_seen_at": "2026-12-24T09:00:00.000Z",
            "last_seen_at": "2026-12-24T09:32:00.000Z", "last_sent_at": "2026-12-24T09:02:00.000Z",
            "last_sent_value": 4, "sent_count": 1, "meta": { "title": "x", "supports_recovery": true },
        }))
        .await;
    assert_eq!(r.minutes(60).await, Vec::<String>::new());
}

fn key(id: &str, created: &str, expires: &str) -> Value {
    json!({ "id": id, "name": id, "status": "active", "created_at": created, "expires_at": expires })
}

#[tokio::test]
async fn an_expiring_key_is_reported_per_stage_not_per_day() {
    let r = Run::new(vec![ok("vm-1")], cfg(1));
    r.fake.ops.lock().api_keys = Some(vec![key(
        "team",
        "2026-11-25T07:09:15.673Z",
        "2026-12-31T07:00:00.000Z",
    )]);
    let day = 24 * 60;
    let sent = r.minutes(8 * day).await;
    assert_eq!(sent.len(), 3, "{sent:#?}");
    assert!(sent[1].contains("即将到期"), "{}", sent[1]);
    assert!(sent[2].contains("已到期"), "{}", sent[2]);
    r.fake.ops.lock().api_keys = Some(vec![]);
    assert_eq!(r.minutes(60).await, Vec::<String>::new());
}

/// `tmp-codex-video-test`: created with one day to live, deleted 22 minutes later.
#[tokio::test]
async fn a_short_lived_test_key_is_not_reported() {
    let r = Run::new(vec![ok("vm-1")], cfg(1));
    r.fake.ops.lock().api_keys = Some(vec![key(
        "tmp",
        "2026-12-24T09:33:00.000Z",
        "2026-12-25T09:33:00.000Z",
    )]);
    assert_eq!(r.minutes(22).await, Vec::<String>::new());
    r.fake.ops.lock().api_keys = Some(vec![]);
    assert_eq!(r.minutes(60).await, Vec::<String>::new());
}

fn errors(sla: u32, faults: u32, pool: u32, top: &str) -> Value {
    crate::snapshot::reduce_period_stats(
        "",
        "近 5m",
        &[json!({
            "provider": "openai", "requests": 200, "errors": sla, "sla_errors": sla,
            "fault_errors": faults, "pool_errors": pool, "top_error": top,
        })],
        None,
    )
}

#[tokio::test]
async fn only_our_own_failures_not_yet_reported_raise_the_error_rate() {
    let r = Run::new(vec![ok("vm-1"), ok("vm-2")], cfg(2));
    // 2026-12-21: the callers' own `invalid_value` 400s.
    r.fake.ops.lock().recent_5m = errors(69, 0, 0, "");
    assert_eq!(r.minutes(20).await, Vec::<String>::new());
    // 2026-12-24 12:40Z: the pool alert already says why requests fail.
    r.vms(vec![ok("vm-1"), limited("vm-2")]);
    r.fake.ops.lock().recent_5m = errors(69, 69, 69, "pool_exhausted");
    let sent = r.minutes(20).await;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("低于阈值"), "{}", sent[0]);
    // The pool crosses its threshold back and forth: still the same incident.
    for _ in 0..3 {
        r.vms(vec![ok("vm-1"), ok("vm-2")]);
        assert_eq!(r.minutes(10).await, Vec::<String>::new());
        r.vms(vec![ok("vm-1"), limited("vm-2")]);
        assert_eq!(r.minutes(10).await, Vec::<String>::new());
    }
    // 13:54Z: enough accounts for good, and requests still find none.
    r.vms(vec![ok("vm-1"), ok("vm-2")]);
    let sent = r.minutes(60).await;
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert!(sent[0].contains("已恢复"), "{}", sent[0]);
    assert!(sent[1].contains("没有可用账号"), "{}", sent[1]);
}

#[tokio::test]
async fn the_digest_does_not_repeat_an_alert() {
    let r = Run::new(vec![ok("vm-1"), ok("vm-45")], cfg(1));
    r.minutes(4).await;
    r.vms(vec![ok("vm-1"), revoked("vm-45", AT)]);
    let sent = r.minutes(10).await;
    assert!(!sent.iter().any(|m| m.contains("账号池汇报")), "{sent:#?}");
    assert_eq!(sent.len(), 1, "{sent:#?}");
}

#[tokio::test]
async fn a_new_account_in_the_same_slot_is_reported() {
    let r = Run::new(vec![ok("vm-1"), ok("vm-45")], cfg(1));
    r.minutes(4).await;
    r.vms(vec![ok("vm-1"), revoked("vm-45", AT)]);
    assert_eq!(r.minutes(10).await.len(), 1);
    let mut other = revoked("vm-45", "2026-12-24T09:50:00.000Z");
    other["email"] = json!("other@example.com");
    r.vms(vec![ok("vm-1"), other]);
    let sent = r.minutes(10).await;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("other@example.com"), "{}", sent[0]);
}

/// Low, empty, low, empty: "low" once and "empty" once.
#[tokio::test]
async fn a_pool_that_keeps_emptying_is_reported_once_per_level() {
    let r = Run::new(vec![ok("vm-1"), limited("vm-2")], cfg(2));
    let mut sent = r.minutes(6).await;
    for _ in 0..4 {
        r.vms(vec![limited("vm-1"), limited("vm-2")]);
        sent.extend(r.minutes(6).await);
        r.vms(vec![ok("vm-1"), limited("vm-2")]);
        sent.extend(r.minutes(6).await);
    }
    assert_eq!(sent.len(), 2, "{sent:#?}");
}

#[tokio::test]
async fn an_account_dead_for_days_is_not_news_after_a_first_start() {
    let r = Run::new(
        vec![ok("vm-1"), revoked("vm-45", "2026-12-20T09:00:00.000Z")],
        cfg(1),
    );
    assert_eq!(r.minutes(60).await, Vec::<String>::new());
}

/// vm-35, 2026-12-24 07:20Z: the record the refresh wrote, through the panel's own state functions.
/// Before v2.0.257 this read as "switched off" and nothing was sent.
#[tokio::test]
async fn an_account_whose_organization_was_disabled_is_reported_as_banned() {
    use vm2_panel::handlers::slots::availability::{
        SlotStateIn, project_two_state_status, resolve_slot_state,
    };
    let r = Run::new(vec![ok("vm-1"), ok("vm-35")], cfg(1));
    r.minutes(4).await;
    let availability = json!({ "key": "off", "text": "调度关", "usable": false });
    let record = json!({
        "status": "running", "schedulable": false, "schedule_manual": false,
        "schedule_disabled_reason": "organization_disabled",
        "unschedulable": {
            "reason": "organization_disabled", "at": "2026-12-24T09:36:00.000Z",
            "detail": "OAuth authentication is currently not allowed for this organization.",
        },
    });
    let state = resolve_slot_state(&SlotStateIn {
        vm: &record,
        availability: &availability,
        restriction_reason: None,
        kernel_faulted: false,
        restriction_until: None,
        circuit: None,
        seats: None,
        sessions: None,
        daily_sessions: None,
        now: NOW,
    });
    let mut banned = ok("vm-35");
    banned["availability"] = availability;
    for part in [&state, &project_two_state_status(&state, None)] {
        for (k, v) in part.as_object().unwrap() {
            banned[k] = v.clone();
        }
    }
    r.vms(vec![ok("vm-1"), banned]);
    let sent = r.minutes(30).await;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("账号封禁"), "{}", sent[0]);
}
