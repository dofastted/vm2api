//! `buildProbeOne` / `buildProbeAll` / `queryActiveUsage` against a fake host: the Codex branch
//! (panel-api.mjs:1739-1785), the GPT-slot guard of the active query
//! (active-usage-query.mjs:21) and the single-flight cleanup (`finally { flights.delete(key) }`).

use super::*;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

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
    /// Milliseconds past `NOW`.
    clock: AtomicI64,
    /// A record another writer saves just before the queued `mark` / `tier` write runs.
    queued_write: Mutex<Option<(&'static str, Value)>>,
    /// Account id and plan of every reading written to the quota row.
    ingested: Mutex<Vec<(String, Value)>>,
    /// Plans applied to the quota row and the RPM limit.
    applied_tiers: Mutex<Vec<String>>,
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

    fn land_queued_write(&self, op: &str) {
        let mut queued = self.queued_write.lock();
        if queued.as_ref().is_some_and(|(at, _)| *at == op)
            && let Some((_, vm)) = queued.take()
        {
            self.vms
                .lock()
                .insert(vm["id"].as_str().unwrap().to_owned(), vm);
        }
    }

    fn record_reading(&self, id: &str, result: &Value) {
        self.ingested
            .lock()
            .push((id.to_owned(), result["account_tier"].clone()));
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
    fn ingest_oauth_usage(&self, id: &str, result: &Value, _: Option<&FetchMeta>) {
        self.record_reading(id, result);
    }
    fn ingest_active(
        &self,
        id: &str,
        result: &Value,
        _: i64,
        _: &Value,
        _: bool,
        _: bool,
    ) -> Option<Value> {
        self.record_reading(id, result);
        None
    }
    fn set_account_tier(&self, _: &str, tier: &str, _: &str) {
        self.applied_tiers.lock().push(tier.to_owned());
    }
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
    async fn mark_org_disabled(
        &self,
        id: &str,
        original: &Value,
        result: &Value,
        detail: Value,
    ) -> bool {
        self.land_queued_write("mark");
        let mut vms = self.vms.lock();
        let vm = vms.get_mut(id).unwrap();
        if !failure_applies(vm, original, result) {
            return false;
        }
        crate::revocation::mark_unschedulable_record(
            vm,
            id,
            "organization_disabled",
            Some(detail),
            &crate::revocation::normalize_dead_slot_reap_config(None),
            "system",
            self.now_ms(),
        );
        true
    }
    async fn force_refresh(&self, _: &Value) -> Value {
        self.refresh_calls.fetch_add(1, Ordering::SeqCst);
        json!({"ok": true, "refreshed": true})
    }
    async fn mark_refresh_error(
        &self,
        id: &str,
        original: &Value,
        result: &Value,
        _: Value,
    ) -> bool {
        self.land_queued_write("mark");
        if !failure_applies(&self.vm(id).unwrap(), original, result) {
            return false;
        }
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
    async fn persist_account_tier(&self, id: &str, tier: &str, source: &str) {
        self.land_queued_write("tier");
        if let Some(vm) = self.vms.lock().get_mut(id) {
            crate::probe_host::account_tier_update(
                vm,
                tier,
                source,
                std::path::Path::new("/nonexistent"),
            );
        }
    }
    fn sync_slot_metadata(&self, _: &str, _: &str) {}
    fn lifecycle_summary(&self, _: &str) -> Option<Value> {
        None
    }
    fn lifecycle_loaded(&self, _: &str, _: &Value, _: &Value, _: Option<&str>, _: &str) {}
    fn sync_tier_concurrency(&self, _: &Value, _: &str, tier: &str) -> bool {
        self.applied_tiers.lock().push(tier.to_owned());
        false
    }
    fn worker_credential(&self, _: &str) -> Option<Value> {
        None
    }
    fn guard_usage_tier(&self, tier: &str, _: Option<&str>) -> String {
        tier.to_owned()
    }
    fn org_disabled(&self, result: &Value) -> bool {
        vm2_sched_helpers::dataplane::quota_oauth::is_organization_disabled_usage_result(result)
    }
    fn exec(&self, vm: &Value) -> ProbeExec {
        ProbeExec {
            vm_id: js::str_or_empty(vm.get("id")),
            home_dir: std::path::PathBuf::from("/nonexistent"),
            vm: vm.clone(),
        }
    }
    fn now_ms(&self) -> i64 {
        NOW + self.clock.load(Ordering::SeqCst)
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

type During =
    Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>;

/// [`FakePorts`] with a chosen answer and something happening while the usage read is in flight.
#[derive(Default)]
struct ScriptedPorts {
    /// `None` = the complete reading of [`FakePorts`].
    usage: Option<Value>,
    /// Profile body, `None` = the profile read fails.
    profile: Option<Value>,
    during: Mutex<Option<During>>,
}

impl ScriptedPorts {
    fn denied(status: u16, message: &str) -> Self {
        Self {
            usage: Some(json!({
                "ok": false, "status": status, "body": {"error": {"message": message}}
            })),
            ..Default::default()
        }
    }

    fn during(self, f: impl FnOnce() + Send + 'static) -> Self {
        self.during_async(move || {
            Box::pin(async move {
                f();
            })
        })
    }

    fn during_async(
        self,
        f: impl FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + 'static,
    ) -> Self {
        *self.during.lock() = Some(Box::new(f));
        self
    }
}

#[async_trait]
impl UsagePorts for ScriptedPorts {
    fn now_ms(&self) -> i64 {
        NOW
    }
    fn crag_usage_kernel(&self, _: &ProbeExec) -> bool {
        true
    }
    async fn kernel_usage_get(&self, exec: &ProbeExec, timeout_ms: u64) -> Value {
        let during = self.during.lock().take();
        if let Some(f) = during {
            f().await;
        }
        match &self.usage {
            Some(usage) => usage.clone(),
            None => FakePorts.kernel_usage_get(exec, timeout_ms).await,
        }
    }
    async fn slot_oauth(&self, _: &ProbeExec, op: &str, _: u64) -> Value {
        match &self.profile {
            Some(body) if op == "profile" => json!({"ok": true, "status": 200, "body": body}),
            _ => json!({"ok": false, "status": 0}),
        }
    }
    fn fable_hop_available(&self, _: &ProbeExec) -> bool {
        false
    }
    async fn fable_hop(&self, _: &ProbeExec, _: &Value, _: Option<&Value>, _: u64) -> Value {
        Value::Null
    }
}

fn max_profile() -> Value {
    json!({
        "account": {"uuid": "acct-cl", "has_claude_max": true},
        "organization": {"uuid": "org-cl", "rate_limit_tier": "default_claude_max_5x"}
    })
}

const ORG_DENIED: &str = "This organization has been disabled.";
const ENTRIES: [&str; 2] = ["probe", "active"];

/// The HTTP status of one read of `vm-cl` through `POST /probe` or `POST /usage/query`.
async fn read_usage(entry: &str, host: &Arc<FakeHost>, ports: ScriptedPorts) -> u64 {
    let result = if entry == "probe" {
        build_probe_one(&**host, &ports, &cache(), "vm-cl", true, true).await
    } else {
        let vm = host.vm("vm-cl");
        Arc::new(ActiveUsageQuery::default())
            .query(
                host.clone(),
                Arc::new(ports),
                cache(),
                "/p",
                vm.as_ref(),
                false,
            )
            .await
    };
    result["status"].as_u64().unwrap_or(200)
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
async fn same_account_probes_cache_and_settle_each_organization() {
    let first = restarted_claude();
    let mut second = first.clone();
    second["id"] = json!("vm-other");
    second["claude"]["org_uuid"] = json!("org-other");
    let host = FakeHost::with(&[first, second]);
    let cache = cache();
    for (id, org) in [("vm-cl", "org-cl"), ("vm-other", "org-other")] {
        let mut profile = max_profile();
        profile["organization"]["uuid"] = json!(org);
        let ports = ScriptedPorts {
            profile: Some(profile),
            ..Default::default()
        };
        let result = build_probe_one(&host, &ports, &cache, id, false, true).await;
        assert_eq!(result["data"]["ok"], true, "{result}");
        let key = account_session_key_for_vm(&host.vm(id).unwrap());
        assert!(cache.peek(&key).is_some());
        assert_eq!(host.ingested.lock().last().unwrap().0, key);
    }
    assert_eq!(cache.stats()["upstream_fetches"], 2);
    assert!(!failure_applies(
        &host.vm("vm-other").unwrap(),
        &host.vm("vm-cl").unwrap(),
        &Value::Null,
    ));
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
    let account = host.account(&account_session_key_for_vm(&vm)).unwrap();
    assert_eq!(account["unified"]["last_probe_check"]["ok"], true);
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
async fn a_later_organization_denial_blocks_an_older_success() {
    let mut vm = restarted_claude();
    vm["schedulable"] = json!(false);
    vm["unschedulable"] =
        json!({"reason":"organization_disabled","at":js::iso_from_ms(NOW-3_700_000)});
    for success in ENTRIES {
        for failure in ENTRIES {
            for (message, parked) in [
                (ORG_DENIED, true),
                ("You do not have access to this resource.", false),
            ] {
                let host = Arc::new(FakeHost::with(std::slice::from_ref(&vm)));
                let later = host.clone();
                let ports = ScriptedPorts {
                    profile: Some(max_profile()),
                    ..Default::default()
                }
                .during_async(move || {
                    Box::pin(async move {
                        later.clock.store(50, Ordering::SeqCst);
                        read_usage(failure, &later, ScriptedPorts::denied(403, message)).await;
                    })
                });
                assert_eq!(read_usage(success, &host, ports).await, 200);
                let saved = host.vm("vm-cl").unwrap();
                let case = format!("{success} after {failure}: {message}");
                assert_eq!(saved["schedulable"], !parked, "{case}");
                assert_eq!(saved["unschedulable"].is_object(), parked, "{case}");
                assert_eq!(saved["auto_stop"].is_object(), parked, "{case}");
            }
        }
    }
}

#[tokio::test]
async fn a_queued_failure_never_lands_on_a_rebound_slot_or_a_new_credential() {
    let mut vm = restarted_claude();
    vm["claude"]["has_refresh"] = json!(false);
    vm["claude"]["refreshed_at"] = json!(js::iso_from_ms(NOW - 1_000));
    vm.as_object_mut().unwrap().shift_remove("auto_stop");
    let mut renewed = vm.clone();
    renewed["claude"]["refreshed_at"] = json!(js::iso_from_ms(NOW + 10));
    let mut account = renewed.clone();
    account["claude"]["account_uuid"] = json!("acct-new");
    let mut organization = vm.clone();
    organization["claude"]["org_uuid"] = json!("org-new");
    let mut instance = vm.clone();
    instance["created_at"] = json!(js::iso_from_ms(NOW + 5));
    for next in [renewed, account, organization, instance] {
        for (entry, status, message) in [
            ("probe", 403, ORG_DENIED),
            ("active", 403, ORG_DENIED),
            ("probe", 401, "OAuth access token has been revoked."),
        ] {
            let host = Arc::new(FakeHost::with(std::slice::from_ref(&vm)));
            *host.queued_write.lock() = Some(("mark", next.clone()));
            let ports = ScriptedPorts::denied(status, message);
            assert_eq!(read_usage(entry, &host, ports).await, 409, "{entry} {next}");
            assert_eq!(host.vm("vm-cl").unwrap(), next, "{entry} {status}");
        }
    }
}

#[tokio::test]
async fn a_cached_failure_of_the_replaced_credential_is_read_again() {
    let mut vm = restarted_claude();
    vm["claude"]["has_refresh"] = json!(false);
    vm["claude"]["refreshed_at"] = json!(js::iso_from_ms(NOW - 50));
    for (status, message) in [
        (403, ORG_DENIED),
        (401, "OAuth access token has been revoked."),
    ] {
        let host = FakeHost::with(std::slice::from_ref(&vm));
        let cache = cache();
        cache
            .load(
                &account_session_key_for_vm(&vm),
                || async {
                    Fetched {
                        result: json!({
                            "ok": false, "usage_status": status, "usage_error": message
                        }),
                        meta: Some(FetchMeta {
                            started_at: Some(NOW - 100),
                            reset_generations: None,
                        }),
                    }
                },
                false,
                true,
            )
            .await;
        let result = build_probe_one(&host, &FakePorts, &cache, "vm-cl", false, true).await;
        assert_eq!(result["data"]["ok"], true, "{status} {result}");
        assert!(host.vm("vm-cl").unwrap()["unschedulable"].is_null());
    }
}

#[tokio::test]
async fn identity_completed_during_the_read_is_the_same_account() {
    for entry in ENTRIES {
        for (field, value) in [("account_uuid", "acct-cl"), ("org_uuid", "org-cl")] {
            let mut vm = restarted_claude();
            vm["claude"].as_object_mut().unwrap().shift_remove(field);
            for (filled, answer, expected) in [
                (value, ScriptedPorts::default(), 200),
                (value, ScriptedPorts::denied(403, ORG_DENIED), 403),
                ("someone-else", ScriptedPorts::default(), 409),
            ] {
                let host = Arc::new(FakeHost::with(std::slice::from_ref(&vm)));
                let writer = host.clone();
                let denied = answer.usage.is_some();
                let ports = ScriptedPorts {
                    profile: (!denied).then(max_profile),
                    ..answer
                }
                .during(move || {
                    writer.vms.lock().get_mut("vm-cl").unwrap()["claude"][field] = json!(filled);
                });
                let status = read_usage(entry, &host, ports).await;
                let case = format!("{entry} {field} {filled} {expected}");
                let saved = host.vm("vm-cl").unwrap();
                if denied {
                    assert_ne!(status, 409, "{case}");
                    assert_eq!(saved["schedulable"], false, "{case}");
                    continue;
                }
                assert_eq!(status, expected, "{case}");
                // An incomplete record at the start still can not prove the recovery.
                assert_eq!(saved["auto_stop"]["state"], "completed", "{case}");
                if status == 200 {
                    assert_eq!(saved["claude"]["account_tier"], "max", "{case}");
                    let key = account_session_key_for_vm(&saved);
                    assert_eq!(host.ingested.lock()[0].0, key, "{case}");
                }
            }
        }
        // A known value that changed is still another account.
        let vm = restarted_claude();
        let host = Arc::new(FakeHost::with(std::slice::from_ref(&vm)));
        let writer = host.clone();
        let ports = ScriptedPorts::default().during(move || {
            writer.vms.lock().get_mut("vm-cl").unwrap()["claude"]["org_uuid"] = json!("org-new");
        });
        assert_eq!(read_usage(entry, &host, ports).await, 409);
    }
}

#[tokio::test]
async fn an_old_or_partial_profile_cannot_override_the_verified_plan() {
    let pro_at = |observed: i64| {
        let mut vm = restarted_claude();
        vm["claude"]["account_tier"] = json!("pro");
        vm["claude"]["account_tier_source"] = json!("profile");
        vm["claude"]["subscription_type"] = json!("pro");
        vm["claude"]["subscription_profile"] = json!({
            "account_uuid":"acct-cl", "org_uuid":"org-cl", "subscription_type":"pro",
            "rate_limit_tier":"default_claude_ai", "observed_at": observed
        });
        vm
    };
    let mut partial = max_profile();
    partial
        .as_object_mut()
        .unwrap()
        .shift_remove("organization");
    for entry in ENTRIES {
        for (case, stored, profile) in [
            ("partial", pro_at(NOW - 100), partial.clone()),
            ("stale", pro_at(NOW + 5), max_profile()),
        ] {
            let host = Arc::new(FakeHost::with(std::slice::from_ref(&stored)));
            let ports = ScriptedPorts {
                profile: Some(profile),
                ..Default::default()
            };
            assert_eq!(read_usage(entry, &host, ports).await, 200);
            let saved = host.vm("vm-cl").unwrap();
            for key in ["account_tier", "subscription_type", "subscription_profile"] {
                assert_eq!(
                    saved["claude"][key], stored["claude"][key],
                    "{entry} {case} {key}"
                );
            }
            assert_eq!(host.ingested.lock()[0].1, "pro", "{entry} {case}");
            assert!(
                !host.applied_tiers.lock().contains(&"max".to_owned()),
                "{entry} {case}"
            );
        }
    }
    // A newer Pro profile saved between the two writes of an older Max probe.
    let host = Arc::new(FakeHost::with(&[restarted_claude()]));
    *host.queued_write.lock() = Some(("tier", pro_at(NOW + 5)));
    let ports = ScriptedPorts {
        profile: Some(max_profile()),
        ..Default::default()
    };
    assert_eq!(read_usage("probe", &host, ports).await, 200);
    assert_eq!(
        host.vm("vm-cl").unwrap()["claude"],
        pro_at(NOW + 5)["claude"]
    );
    assert!(host.applied_tiers.lock().is_empty());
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
