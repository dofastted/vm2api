//! `buildProbeOne` / `buildProbeAll` / `queryActiveUsage` against a fake host: the Codex branch
//! (panel-api.mjs:1739-1785), the GPT-slot guard of the active query
//! (active-usage-query.mjs:21) and the single-flight cleanup (`finally { flights.delete(key) }`).

use super::*;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

const NOW: i64 = 1_800_000_000_000;

#[derive(Default)]
struct FakeHost {
    vms: Mutex<HashMap<String, Value>>,
    account: Mutex<Option<Value>>,
    codex_quota: Mutex<Option<Value>>,
    codex_calls: AtomicUsize,
    refresh_calls: AtomicUsize,
    last_probes: Mutex<Vec<(String, Value)>>,
    panic_on_ensure: std::sync::atomic::AtomicBool,
}

impl FakeHost {
    fn with(vms: &[Value]) -> Self {
        Self {
            vms: Mutex::new(
                vms.iter()
                    .map(|v| (v["id"].as_str().unwrap().to_owned(), v.clone()))
                    .collect(),
            ),
            ..Default::default()
        }
    }
}

#[async_trait]
impl ProbeHost for FakeHost {
    fn vm(&self, id: &str) -> Option<Value> {
        self.vms.lock().get(id).cloned()
    }
    fn account(&self, _id: &str) -> Option<Value> {
        self.account
            .lock()
            .clone()
            .or_else(|| Some(json!({ "unified": {} })))
    }
    fn ensure_account(&self, _: &str, _: &str, _: Option<&str>, _: Option<&Value>, _: &Value) {
        if self.panic_on_ensure.load(Ordering::SeqCst) {
            panic!("ensure_account failed");
        }
    }
    fn rebind_to_vm(&self, _: &str, _: &str, _: Option<&str>) {}
    fn reset_generations(&self, _: &str) -> Value {
        json!({})
    }
    fn ingest_oauth_usage(&self, _: &str, _: &Value, _: Option<&FetchMeta>) {}
    fn ingest_active(
        &self,
        _: &str,
        _: &Value,
        _: i64,
        _: &Value,
        _: bool,
        _: bool,
    ) -> Option<Value> {
        None
    }
    fn set_account_tier(&self, _: &str, _: &str, _: &str) {}
    fn save_account(&self, row: &Value) {
        *self.account.lock() = Some(row.clone());
    }
    fn quota_config(&self) -> Value {
        json!({})
    }
    fn quota_from_account(&self, _: Option<&Value>) -> Value {
        json!({})
    }
    fn infer_tier(&self, _: &Value, _: &Value) -> String {
        "max".into()
    }
    fn availability(&self, _: &Value, _: &Value, _: &Value, _: &str) -> Value {
        json!({ "state": "available" })
    }
    fn cred_status(&self, _: &Value) -> Value {
        json!("ok")
    }
    async fn mark_org_disabled(&self, _: &str, _: Value) {}
    async fn force_refresh(&self, _: &Value) -> Value {
        self.refresh_calls.fetch_add(1, Ordering::SeqCst);
        json!({"ok": true, "refreshed": true})
    }
    async fn mark_refresh_error(&self, _: &str, _: Value) {
        panic!("unexpected credential park")
    }
    async fn persist_subscription_profile(
        &self,
        id: &str,
        profile: &Value,
        verified_usage: bool,
    ) -> Option<Value> {
        crate::probe_host::subscription_profile_update(
            self.vms.lock().get_mut(id)?,
            profile,
            verified_usage,
        )
    }
    async fn persist_subscription(
        &self,
        id: &str,
        profile: &Value,
        account_uuid: Option<&str>,
        org_uuid: Option<&str>,
    ) -> Option<Value> {
        let mut vms = self.vms.lock();
        let vm = vms.get_mut(id)?;
        let (matched, _) =
            crate::probe_host::subscription_update(vm, profile, account_uuid, org_uuid);
        matched.then(|| vm.clone())
    }
    async fn persist_account_tier(&self, _: &str, _: &str, _: &str) {}
    fn sync_slot_metadata(&self, _: &str, _: &str) {}
    fn lifecycle_summary(&self, _: &str) -> Option<Value> {
        None
    }
    fn lifecycle_loaded(&self, _: &str, _: &Value, _: &Value, _: Option<&str>, _: &str) {}
    fn sync_tier_concurrency(&self, _: &Value, _: &str, _: &str) -> bool {
        false
    }
    fn worker_credential(&self, _: &str) -> Option<Value> {
        None
    }
    fn guard_usage_tier(&self, tier: &str, _: Option<&str>) -> String {
        tier.to_owned()
    }
    fn org_disabled(&self, _: &Value) -> bool {
        false
    }
    fn exec(&self, vm: &Value) -> ProbeExec {
        ProbeExec {
            vm_id: js::str_or_empty(vm.get("id")),
            home_dir: std::path::PathBuf::from("/nonexistent"),
            vm: vm.clone(),
        }
    }
    fn now_ms(&self) -> i64 {
        NOW
    }
    fn is_codex_vm(&self, vm: &Value) -> bool {
        vm.get("platform") == Some(&json!("openai"))
    }
    async fn query_openai_quota(&self, _id: &str) -> Value {
        self.codex_calls.fetch_add(1, Ordering::SeqCst);
        self.codex_quota.lock().clone().unwrap_or(Value::Null)
    }
    fn record_last_probe(&self, id: &str, probe: &Value) {
        self.last_probes.lock().push((id.to_owned(), probe.clone()));
    }
}

/// Official usage over the slot kernel: a complete 5h + 7d reading with future resets.
struct FakePorts;

#[async_trait]
impl UsagePorts for FakePorts {
    fn now_ms(&self) -> i64 {
        NOW
    }
    fn crag_usage_kernel(&self, _: &ProbeExec) -> bool {
        true
    }
    async fn kernel_usage_get(&self, _: &ProbeExec, _: u64) -> Value {
        json!({
            "ok": true,
            "status": 200,
            "body": {
                "five_hour": { "utilization": 23, "resets_at": "2027-01-15T10:00:00Z" },
                "seven_day": { "utilization": 41, "resets_at": "2027-01-18T00:00:00Z" },
                "seven_day_sonnet": { "utilization": 5, "resets_at": "2027-01-18T00:00:00Z" },
            },
            "headers": {},
            "via": "go-worker",
        })
    }
    async fn slot_oauth(&self, exec: &ProbeExec, op: &str, _: u64) -> Value {
        if op == "profile" && exec.vm["claude"]["org_uuid"].is_string() {
            return json!({"ok":true,"status":200,"body":{
                "account":{"uuid":"acct-cl","has_claude_max":true},
                "organization":{"uuid":"org-cl","rate_limit_tier":"default_claude_max_5x"}
            }});
        }
        json!({ "ok": false, "status": 0, "body": { "error": { "code": "unavailable" } } })
    }
    fn fable_hop_available(&self, _: &ProbeExec) -> bool {
        false
    }
    async fn fable_hop(&self, _: &ProbeExec, _: &Value, _: Option<&Value>, _: u64) -> Value {
        Value::Null
    }
}

fn cache() -> Arc<UsageCache> {
    Arc::new(UsageCache::new(
        Arc::new(|| NOW),
        Arc::new(|| 0.0),
        false,
        None,
    ))
}

fn codex_vm() -> Value {
    json!({ "id": "vm-cx", "platform": "openai", "codex": { "chatgpt_account_id": "acct-cx" } })
}

fn claude_vm() -> Value {
    json!({
        "id": "vm-cl",
        "credential_mode": "oauth",
        "claude": { "has_access": true, "has_refresh": true, "account_uuid": "acct-cl" },
    })
}

fn restarted_claude() -> Value {
    let mut vm = claude_vm();
    vm["status"] = json!("running");
    vm["schedulable"] = json!(true);
    vm["claude"]["org_uuid"] = json!("org-cl");
    vm["claude"]["subscription_type"] = json!("free");
    vm["claude"]["rate_limit_tier"] = json!("default_claude_ai");
    vm["auto_stop"] = json!({
        "state":"completed", "reason":"organization_disabled",
        "detected_at": js::iso_from_ms(NOW-3_700_000), "due_at": js::iso_from_ms(NOW-100_000),
        "stopped_at": js::iso_from_ms(NOW-90_000)
    });
    vm
}

#[tokio::test]
async fn active_usage_reconciles_the_verified_plan_and_completed_stop() {
    let vm = restarted_claude();
    let host = Arc::new(FakeHost::with(std::slice::from_ref(&vm)));
    let result = Arc::new(ActiveUsageQuery::default())
        .query(
            host.clone(),
            Arc::new(FakePorts),
            cache(),
            "/p",
            Some(&vm),
            false,
        )
        .await;
    assert_eq!(result["status"], 200);
    let saved = host.vm("vm-cl").unwrap();
    assert_eq!(
        saved["claude"]["subscription_profile"]["subscription_type"],
        "max"
    );
    assert_eq!(saved["claude"]["subscription_type"], "max");
    assert_eq!(saved["claude"]["rate_limit_tier"], "default_claude_max_5x");
    assert_eq!(saved["claude"]["account_tier"], "max");
    assert!(saved.get("auto_stop").is_none());
    assert_eq!(
        host.account("acct-cl").unwrap()["unified"]["last_probe_check"]["ok"],
        true
    );
}

#[tokio::test]
async fn a_different_organization_cannot_restore_or_reclassify_the_slot() {
    let mut vm = restarted_claude();
    vm["claude"]["org_uuid"] = json!("other-org");
    let host = Arc::new(FakeHost::with(std::slice::from_ref(&vm)));
    let result = build_probe_one(&*host, &FakePorts, &cache(), "vm-cl", true, true).await;
    assert_eq!(result["status"], 409);
    let active = Arc::new(ActiveUsageQuery::default())
        .query(
            host.clone(),
            Arc::new(FakePorts),
            cache(),
            "/p",
            Some(&vm),
            false,
        )
        .await;
    assert_eq!(active["status"], 409);
    assert_eq!(host.vm("vm-cl").unwrap(), vm);
}

#[tokio::test]
async fn recovery_requires_a_fresh_complete_reading_for_the_same_organization() {
    let vm = restarted_claude();
    let result = probe_account(
        &FakePorts,
        &FakeHost::default().exec(&vm),
        false,
        None,
        None,
    )
    .await;
    for (field, value) in [
        ("/usage_status", json!(403)),
        ("/ok", json!(false)),
        ("/limits_present", json!(false)),
        ("/rate_limited", json!(true)),
        ("/usage_scope_missing", json!(true)),
        ("/source", json!(PASSIVE_HEADER_SOURCE)),
        (
            "/subscription_profile/account_uuid",
            json!("another-account"),
        ),
        ("/subscription_profile/org_uuid", json!("another-org")),
        ("/subscription_profile/observed_at", json!(NOW - 1)),
        ("/subscription_profile/observed_at", json!(NOW + 1)),
    ] {
        let mut reading = result.clone();
        *reading.pointer_mut(field).unwrap() = value;
        let host = FakeHost::with(std::slice::from_ref(&vm));
        persist_probe_profile(&host, &vm, "vm-cl", &reading, NOW).await;
        let saved = host.vm("vm-cl").unwrap();
        assert_eq!(saved["auto_stop"], vm["auto_stop"], "{field}");
        if field.ends_with("uuid") {
            assert_eq!(saved, vm, "{field}");
        }
    }
}

#[test]
fn subscription_reconciliation_preserves_newer_failures_and_unrelated_state() {
    use crate::probe_host::{subscription_profile_update, subscription_update};
    let profile = json!({
        "account_uuid":"acct-cl", "org_uuid":"org-cl", "observed_at": NOW,
        "subscription_type":"max", "rate_limit_tier":"default_claude_max_5x"
    });
    for (field, value) in [
        ("status", json!("stopped")),
        ("revoked_at", json!(js::iso_from_ms(NOW - 500))),
        (
            "unschedulable",
            json!({"reason":"organization_disabled", "at":js::iso_from_ms(NOW)}),
        ),
        (
            "unschedulable",
            json!({"reason":"oauth_revoked", "at":js::iso_from_ms(NOW-1)}),
        ),
        (
            "auto_stop",
            json!({"reason":"oauth_revoked","state":"completed","stopped_at":js::iso_from_ms(NOW-1)}),
        ),
        (
            "auto_stop",
            json!({"reason":"organization_disabled","state":"completed","stopped_at":js::iso_from_ms(NOW+1)}),
        ),
    ] {
        let mut vm = restarted_claude();
        vm[field] = value;
        let original = vm.clone();
        subscription_profile_update(&mut vm, &profile, true).unwrap();
        for key in ["status", "revoked_at", "unschedulable", "auto_stop"] {
            assert_eq!(vm[key], original[key], "{field}: {key}");
        }
    }
    let mut vm = restarted_claude();
    subscription_profile_update(&mut vm, &profile, false).unwrap();
    assert_eq!(vm["auto_stop"]["state"], "completed");
    let mut stale = profile.clone();
    stale["observed_at"] = json!(NOW - 1);
    stale["subscription_type"] = json!("free");
    stale["rate_limit_tier"] = json!("default_claude_ai");
    assert!(subscription_profile_update(&mut vm, &stale, true).is_none());
    subscription_update(&mut vm, &stale, None, None);
    assert_eq!(vm["claude"]["subscription_type"], "max");
    assert_eq!(vm["auto_stop"]["state"], "completed");
    vm["claude"]["refreshed_at"] = json!(js::iso_from_ms(NOW + 100));
    let mut late = profile;
    late["observed_at"] = json!(NOW + 50);
    assert!(subscription_profile_update(&mut vm, &late, true).is_none());
    assert_eq!(vm["auto_stop"]["state"], "completed");
}

#[test]
fn monitor_rechecks_restarted_organization_without_bypassing_backoff() {
    use crate::usage_monitor::{is_usage_probe_due, is_usage_probe_target};
    let mut vm = restarted_claude();
    vm["proxy"] = json!({"id":"px-local"});
    vm["unschedulable"] =
        json!({"reason":"organization_disabled", "at":js::iso_from_ms(NOW-99_000)});
    let mut account = json!({"last_probe":{"at":js::iso_from_ms(NOW-100_000)},"unified":{}});
    let due = |account: &Value| is_usage_probe_due(account, NOW as f64, None, false, Some(&vm));
    assert!(is_usage_probe_target(&vm, false));
    assert_eq!(due(&account), (true, "organization_recheck"));
    account["unified"]["usage_rate_limited_until"] = json!(js::iso_from_ms(NOW + 30_000));
    assert_eq!(due(&account), (false, "usage_backoff"));
    vm["status"] = json!("stopped");
    assert!(!is_usage_probe_target(&vm, false));
    vm["status"] = json!("running");
    vm["auto_stop"]["state"] = json!("pending");
    assert!(!is_usage_probe_target(&vm, false));
}

#[tokio::test]
async fn renewed_organization_clears_only_its_own_park_on_live_probe() {
    let mut vm = restarted_claude();
    vm["schedulable"] = json!(false);
    vm["unschedulable"] =
        json!({"reason":"organization_disabled","at":js::iso_from_ms(NOW-3_700_000)});
    for (manual, hold) in [(true, false), (false, false), (false, true)] {
        vm["schedule_off"] = json!(manual);
        if hold {
            vm["schedule_hold"] = json!({"reason":"maintenance"});
        }
        let host = FakeHost::with(std::slice::from_ref(&vm));
        let result = build_probe_one(&host, &FakePorts, &cache(), "vm-cl", true, true).await;
        assert_eq!(result["data"]["ok"], true);
        let saved = host.vm("vm-cl").unwrap();
        assert!(saved.get("auto_stop").is_none());
        assert!(saved.get("unschedulable").is_none());
        assert_eq!(saved["status"], "running");
        assert_eq!(saved["schedulable"], !manual && !hold);
        assert_eq!(saved["schedule_off"], manual);
        assert_eq!(saved["schedule_hold"], vm["schedule_hold"]);
    }
}

#[tokio::test]
async fn successful_refresh_heals_a_legacy_usage_park_even_without_a_version_bump() {
    let mut vm = claude_vm();
    vm["status"] = json!("paused");
    vm["schedulable"] = json!(false);
    vm["unschedulable"] = json!({"reason": "oauth_revoked"});
    vm["auto_stop"] = json!({"state": "pending", "reason": "oauth_revoked"});
    vm["claude"]["refresh_error"] = json!("oauth_revoked");
    vm["claude"]["expires_at"] = json!(NOW + 7_200_000);
    assert!(crate::monitor::needs_scheduled_refresh(
        &vm, NOW as f64, 0.0
    ));
    let host = FakeHost::with(std::slice::from_ref(&vm));
    let cache = cache();
    let rejected = json!({
        "ok": false, "usage_status": 401, "usage_error": "OAuth access token has been revoked."
    });
    cache
        .load(
            "acct-cl",
            || async {
                Fetched {
                    result: rejected,
                    meta: None,
                }
            },
            false,
            true,
        )
        .await;
    let result = build_probe_one(&host, &FakePorts, &cache, "vm-cl", false, true).await;
    assert_eq!(host.refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(result["data"]["ok"], true, "{result}");
    crate::import::persist_oauth_to_vm(
        &mut vm,
        &json!({"access_token":"live", "refresh_token":"same"}),
        &crate::import::PersistOptions {
            accept_live_grant: true,
            ..Default::default()
        },
        NOW,
    );
    assert_eq!(vm["schedulable"], true);
    assert_eq!(vm["status"], "running");
    assert!(vm["claude"]["refresh_error"].is_null());
    assert!(vm["auto_stop"].is_null());
}

fn codex_quota_ok() -> Value {
    json!({
        "ok": true,
        "usage": { "quota": {} },
        "quota": {
            "utilization_5h": 0.37, "utilization_7d": 0.12,
            "reset_5h": "2027-01-15T10:00:00.000Z", "reset_7d": "2027-01-18T00:00:00.000Z",
            "status_5h": "ok", "status_7d": "ok",
        },
        "windows": [
            { "id": "5h", "label": "5h", "used_percent": 37 },
            { "id": "7d", "label": "7d", "used_percent": 12 },
        ],
        "credits": { "has_credits": true, "unlimited": false, "balance": "12.5" },
        "reset_credits": { "available_count": 1, "credits": [] },
        "plan_type": "plus",
        "email": null,
        "fetched_at": "2027-01-15T05:00:00.000Z",
    })
}

#[tokio::test]
async fn codex_slot_probe_one_queries_gpt_quota_and_answers_openai_wham_usage() {
    let host = FakeHost::with(&[codex_vm()]);
    *host.codex_quota.lock() = Some(codex_quota_ok());
    let out = build_probe_one(&host, &FakePorts, &cache(), "vm-cx", true, true).await;

    assert_eq!(out["ok"], json!(true), "{out}");
    let d = &out["data"];
    assert_eq!(d["source"], json!("openai-wham-usage"));
    assert_eq!(d["vm_id"], json!("vm-cx"));
    assert_eq!(d["ok"], json!(true));
    assert_eq!(d["five_hour"]["utilization"], json!(0.37));
    assert_eq!(
        d["five_hour"]["resets_at"],
        json!("2027-01-15T10:00:00.000Z")
    );
    assert_eq!(d["seven_day"]["utilization"], json!(0.12));
    assert_eq!(d["windows"][0]["used_percent"], json!(37));
    assert_eq!(d["credits"]["balance"], json!("12.5"));
    assert_eq!(d["probed_at"], json!("2027-01-15T05:00:00.000Z"));
    assert_eq!(host.codex_calls.load(Ordering::SeqCst), 1);
    let probes = host.last_probes.lock();
    assert_eq!(probes.len(), 1);
    assert_eq!(probes[0].0, "vm-cx");
    assert_eq!(probes[0].1["ok"], json!(true));
    assert_eq!(probes[0].1["source"], json!("vm-oauth-usage"));
    assert_eq!(probes[0].1["at"], json!("2027-01-15T05:00:00.000Z"));
}

#[tokio::test]
async fn codex_slot_probe_failure_answers_gpt_quota_fail_and_records_the_error() {
    let host = FakeHost::with(&[codex_vm()]);
    *host.codex_quota.lock() = Some(json!({
        "ok": false, "status": 401, "error": "upstream_auth", "message": "GPT 凭证已失效，请重新导入",
    }));
    let out = build_probe_one(&host, &FakePorts, &cache(), "vm-cx", true, true).await;

    assert_eq!(out["status"], json!(401), "{out}");
    assert_eq!(out["body"]["ok"], json!(false));
    assert_eq!(out["body"]["error"]["code"], json!("upstream_auth"));
    assert_eq!(out["body"]["error"]["type"], json!("invalid_request_error"));
    assert_eq!(
        out["body"]["error"]["message"],
        json!("GPT 凭证已失效，请重新导入")
    );
    let probes = host.last_probes.lock();
    assert_eq!(probes[0].1["ok"], json!(false));
    assert_eq!(probes[0].1["error"], json!("GPT 凭证已失效，请重新导入"));
    assert_eq!(probes[0].1["status"], json!(401));
}

#[tokio::test]
async fn probe_all_reports_codex_slots_from_the_gpt_quota_branch() {
    let host = FakeHost::with(&[claude_vm(), codex_vm()]);
    *host.codex_quota.lock() = Some(codex_quota_ok());
    let ids = vec!["vm-cl".to_owned(), "vm-cx".to_owned()];
    let out = build_probe_all(&host, &FakePorts, &cache(), &ids, true, true).await;

    let items = out["data"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let cx = items.iter().find(|i| i["vm_id"] == json!("vm-cx")).unwrap();
    assert_eq!(cx["ok"], json!(true), "{cx}");
    assert_eq!(cx["source"], json!("openai-wham-usage"));
    let cl = items.iter().find(|i| i["vm_id"] == json!("vm-cl")).unwrap();
    assert_eq!(cl["ok"], json!(true), "{cl}");
    assert_eq!(cl["source"], json!("official-cc-usage"));
}

#[tokio::test]
async fn active_usage_query_on_a_codex_slot_answers_unsupported_platform() {
    let host = Arc::new(FakeHost::with(&[codex_vm()]));
    let q = Arc::new(ActiveUsageQuery::default());
    let vm = codex_vm();
    let out = q
        .query(
            host.clone(),
            Arc::new(FakePorts),
            cache(),
            "/p",
            Some(&vm),
            false,
        )
        .await;
    assert_eq!(out["status"], json!(400), "{out}");
    assert_eq!(out["body"]["error"]["code"], json!("unsupported_platform"));
    assert_eq!(
        out["body"]["error"]["message"],
        json!("请使用 GPT 额度查询")
    );
    assert_eq!(host.codex_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn active_usage_query_returns_the_official_reading_with_calibration_fields() {
    let host = Arc::new(FakeHost::with(&[claude_vm()]));
    let q = Arc::new(ActiveUsageQuery::default());
    let vm = claude_vm();
    let out = q
        .query(host, Arc::new(FakePorts), cache(), "/p", Some(&vm), true)
        .await;
    assert_eq!(out["status"], json!(200), "{out}");
    let d = &out["body"]["data"];
    assert_eq!(d["source"], json!("official-cc-usage"));
    assert_eq!(d["five_hour"]["utilization"], json!(0.23));
    for k in [
        "reconciled",
        "force_reconcile",
        "reconciled_windows",
        "retained_windows",
        "can_force_reconcile",
        "settle_remaining_ms",
    ] {
        assert!(d.get(k).is_some(), "missing {k}: {d}");
    }
    assert_eq!(d["force_reconcile"], json!(true));
}

#[tokio::test]
async fn a_run_that_unwinds_answers_502_and_releases_the_flight() {
    let host = Arc::new(FakeHost::with(&[claude_vm()]));
    host.panic_on_ensure.store(true, Ordering::SeqCst);
    let q = Arc::new(ActiveUsageQuery::default());
    let vm = claude_vm();
    let first = q
        .query(
            host.clone(),
            Arc::new(FakePorts),
            cache(),
            "/p",
            Some(&vm),
            false,
        )
        .await;
    assert_eq!(first["status"], json!(502), "{first}");
    assert_eq!(first["body"]["ok"], json!(false));
    assert_eq!(first["body"]["error"]["code"], json!("usage_query_failed"));
    assert!(q.flights.lock().is_empty(), "flight key leaked");

    host.panic_on_ensure.store(false, Ordering::SeqCst);
    let second = q
        .query(host, Arc::new(FakePorts), cache(), "/p", Some(&vm), false)
        .await;
    assert_eq!(second["status"], json!(200), "{second}");
}
