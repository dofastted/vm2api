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
    vms: HashMap<String, Value>,
    codex_quota: Mutex<Option<Value>>,
    codex_calls: AtomicUsize,
    refresh_calls: AtomicUsize,
    last_probes: Mutex<Vec<(String, Value)>>,
    panic_on_ensure: std::sync::atomic::AtomicBool,
}

impl FakeHost {
    fn with(vms: &[Value]) -> Self {
        Self {
            vms: vms
                .iter()
                .map(|v| (v["id"].as_str().unwrap().to_owned(), v.clone()))
                .collect(),
            ..Default::default()
        }
    }
}

#[async_trait]
impl ProbeHost for FakeHost {
    fn vm(&self, id: &str) -> Option<Value> {
        self.vms.get(id).cloned()
    }
    fn account(&self, _id: &str) -> Option<Value> {
        Some(json!({ "unified": {} }))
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
    fn save_account(&self, _: &Value) {}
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
    async fn persist_subscription_profile(&self, _: &str, _: &Value) -> Option<Value> {
        None
    }
    async fn persist_subscription(
        &self,
        _: &str,
        _: &Value,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Option<Value> {
        None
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
    async fn slot_oauth(&self, _: &ProbeExec, _: &str, _: u64) -> Value {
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
