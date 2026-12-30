//! #4016 acceptance tests: passive Anthropic quota windows from the Rust dataplane.
//!
//! ① live passive updates (5h / 7d / 7d_oi, zero values, ratios, resets, statuses) reach the
//!   account row, the panel quota view and the `event: quota` feed without a manual probe;
//! ② the persisted row survives the PG round trip and a restart re-seeds the scheduler;
//! ③ late / out-of-order snapshots and concurrent official probes never replace newer windows.

use super::*;
use crate::cp_wire::quota_feed::{
    QuotaFeed, QuotaFeedSink, QuotaFeedSource, quota_delta, seed_scheduler_from_accounts,
};
use compact_str::CompactString;
use gateway_upstream::{AnthropicQuotaPersistEvent, AnthropicQuotaWindowHeader};
use vm2_panel::handlers::slots::quota::quota_from_account;

const NOW: i64 = 1_800_000_000_000;
const HOUR: i64 = 3_600_000;

fn iso(ms: i64) -> String {
    window::iso(ms as f64)
}

fn win(
    util: Option<f64>,
    reset_ms: Option<i64>,
    status: Option<&str>,
) -> AnthropicQuotaWindowHeader {
    AnthropicQuotaWindowHeader {
        utilization: util,
        reset: reset_ms.map(|ms| (ms / 1000).to_string()),
        status: status.map(str::to_owned),
    }
}

fn event(at: i64) -> AnthropicQuotaPersistEvent {
    AnthropicQuotaPersistEvent {
        vm_id: CompactString::const_new("vm-a"),
        account_id: CompactString::const_new("acct"),
        sampled_at_ms: at as u64,
        request_started_at_ms: (at - 500) as u64,
        http_status: 200,
        five_hour: Some(win(Some(0.0), Some(NOW + 2 * HOUR), Some("allowed"))),
        seven_day: Some(win(
            Some(0.42),
            Some(NOW + 72 * HOUR),
            Some("allowed_warning"),
        )),
        seven_day_oi: Some(win(Some(0.13), Some(NOW + 96 * HOUR), Some("allowed"))),
        representative_claim: Some("five_hour".into()),
        overage_status: Some("rejected".into()),
    }
}

fn book_with_row() -> Arc<AccountQuotaBook> {
    let book = AccountQuotaBook::new(None);
    book.load(acct::new_row("acct", Some("vm-a"), None, 2.0, 0.0));
    book
}

fn quota_of(row: &Map<String, Value>, now: i64) -> Value {
    quota_from_account(Some(&Value::Object(row.clone())), None, now as f64)
}

// ------------------------------------------------------------------------------ ① live updates

#[test]
fn passive_snapshot_persists_5h_7d_and_7d_oi_with_zero_values_resets_and_status() {
    let book = book_with_row();
    let row = book
        .ingest_passive_headers(&event(NOW), NOW as f64)
        .expect("fresh snapshot is written");
    let u = &row["unified"];
    assert_eq!(u["headers"]["5h"]["utilization"], json!(0), "zero survives");
    assert_eq!(u["headers"]["5h"]["status"], "allowed");
    assert_eq!(u["headers"]["5h"]["reset"], json!(iso(NOW + 2 * HOUR)));
    assert_eq!(u["headers"]["5h"]["sampled_at"], json!(iso(NOW)));
    assert_eq!(
        u["headers"]["7d"]["utilization"],
        json!(0.42),
        "raw ratio, no f32 drift"
    );
    assert_eq!(u["headers"]["7d"]["status"], "allowed_warning");
    assert_eq!(u["headers"]["7d_oi"]["utilization"], json!(0.13));
    assert_eq!(
        u["7d_oi"]["utilization"],
        json!(0.13),
        "the slot the panel reads first"
    );
    assert_eq!(u["7d_oi"]["reset"], json!(iso(NOW + 96 * HOUR)));
    assert_eq!(u["headers"]["sampled_at"], json!(iso(NOW)));
    assert_eq!(u["quota_observed_at"]["headers"]["7d"], json!(iso(NOW)));
    assert_eq!(u["representative_claim"], "five_hour");
    assert_eq!(u["overage_status"], "rejected");
    assert!(
        u.get("official").is_none_or(|o| o.get("5h").is_none()),
        "official untouched"
    );
    assert_eq!(row["requests"], json!(0), "no request counter bump");

    let q = quota_of(&row, NOW + 1000);
    assert_eq!(q["utilization_5h"], json!(0));
    assert_eq!(q["utilization_7d"], json!(0.42));
    assert_eq!(q["utilization_7d_oi"], json!(0.13));
    assert_eq!(q["status_7d"], "allowed_warning");
    assert_eq!(q["reset_7d"], json!(iso(NOW + 72 * HOUR)));
    assert_eq!(q["reset_7d_oi"], json!(iso(NOW + 96 * HOUR)));

    // A continuing stream of requests keeps moving the windows.
    let mut next = event(NOW + 60_000);
    next.five_hour = Some(win(Some(0.07), Some(NOW + 2 * HOUR), Some("allowed")));
    next.seven_day = Some(win(
        Some(0.43),
        Some(NOW + 72 * HOUR),
        Some("allowed_warning"),
    ));
    let row = book
        .ingest_passive_headers(&next, (NOW + 60_000) as f64)
        .unwrap();
    let q = quota_of(&row, NOW + 61_000);
    assert_eq!(q["utilization_5h"], json!(0.07));
    assert_eq!(q["utilization_7d"], json!(0.43));
}

#[test]
fn rejected_window_records_exhausted_at_and_a_later_allowed_one_clears_it() {
    let book = book_with_row();
    let mut ev = event(NOW);
    ev.five_hour = Some(win(Some(1.0), Some(NOW + HOUR), Some("rejected")));
    let row = book.ingest_passive_headers(&ev, NOW as f64).unwrap();
    assert_eq!(row["unified"]["headers"]["exhausted_at"], json!(iso(NOW)));
    assert_eq!(quota_of(&row, NOW + 1)["status_5h"], "rejected");

    let mut ok = event(NOW + 1000);
    ok.five_hour = Some(win(Some(0.2), Some(NOW + HOUR), Some("allowed")));
    let row = book
        .ingest_passive_headers(&ok, (NOW + 1000) as f64)
        .unwrap();
    assert!(row["unified"]["headers"]["exhausted_at"].is_null());
}

#[test]
fn utilization_without_status_derives_it_and_status_only_keeps_the_previous_reading() {
    let book = book_with_row();
    let mut ev = event(NOW);
    ev.seven_day = Some(win(Some(0.9), Some(NOW + 72 * HOUR), None));
    book.ingest_passive_headers(&ev, NOW as f64).unwrap();
    let mut status_only = event(NOW + 1000);
    status_only.five_hour = None;
    status_only.seven_day = Some(win(None, None, Some("allowed_warning")));
    status_only.seven_day_oi = None;
    let row = book
        .ingest_passive_headers(&status_only, (NOW + 1000) as f64)
        .unwrap();
    let w7 = &row["unified"]["headers"]["7d"];
    assert_eq!(
        w7["utilization"],
        json!(0.9),
        "kept from the previous reading"
    );
    assert_eq!(w7["reset"], json!(iso(NOW + 72 * HOUR)));
    assert_eq!(w7["status"], "allowed_warning");
}

struct OneSlot(Arc<AccountQuotaBook>);
impl QuotaFeedSource for OneSlot {
    fn quota_for(&self, vm_id: &str, account_id: &str) -> Option<Value> {
        (vm_id == "vm-a")
            .then(|| self.0.account(account_id))
            .flatten()
            .map(|row| quota_of(&row, NOW + 1))
    }
}

#[derive(Default)]
struct Frames(Mutex<Vec<Map<String, Value>>>);
impl QuotaFeedSink for Frames {
    fn publish(&self, changes: &Map<String, Value>) {
        self.0.lock().push(changes.clone());
    }
}

#[tokio::test]
async fn feed_publishes_changed_windows_once_and_skips_unchanged_ones() {
    let book = book_with_row();
    let feed = QuotaFeed::with_interval(Arc::new(OneSlot(book.clone())), Duration::from_secs(3600));
    let frames = Arc::new(Frames::default());
    feed.attach(frames.clone());

    book.ingest_passive_headers(&event(NOW), NOW as f64)
        .unwrap();
    feed.update("vm-a", "acct");
    feed.update("vm-a", "acct");
    feed.update("vm-gone", "acct");
    let changed = feed.flush();
    assert_eq!(
        changed.len(),
        1,
        "coalesced per slot, unknown slots dropped"
    );
    assert_eq!(
        changed["vm-a"],
        json!({
            "utilization_5h": 0, "reset_5h": iso(NOW + 2 * HOUR),
            "utilization_7d": 0.42, "reset_7d": iso(NOW + 72 * HOUR),
            "utilization_7d_oi": 0.13, "reset_7d_oi": iso(NOW + 96 * HOUR),
        })
    );
    assert_eq!(frames.0.lock().len(), 1);

    feed.update("vm-a", "acct");
    assert!(feed.flush().is_empty(), "same projection is not re-sent");
    assert_eq!(frames.0.lock().len(), 1);
    assert_eq!(quota_delta(&json!({}))["utilization_7d_oi"], Value::Null);
}

// ------------------------------------------------------------------------------ ② restart

/// `accounts.extra` → `AccountRecord` → the hydrated hot row, as `ControlPlaneRuntime::start`
/// rebuilds it from PG.
fn pg_round_trip(row: &Map<String, Value>) -> Map<String, Value> {
    let extra: Value = serde_json::from_str(&vm2_store::repos::accounts::build_extra(row)).unwrap();
    let mut rec = serde_json::to_value(vm2_store::repos::accounts::AccountRecord {
        account_id: row["account_id"].as_str().unwrap().into(),
        vm_id: row["vm_id"].as_str().map(str::to_owned),
        email: None,
        org_uuid: extra["org_uuid"].as_str().map(str::to_owned),
        name: None,
        platform: "claude".into(),
        kind: "oauth".into(),
        status: "active".into(),
        priority: 50,
        rate_multiplier: 1.0,
        schedulable: true,
        max_concurrency: Some(2),
        concurrency_override: 0,
        max_rpm: 0,
        rpm_override: 0,
        requests: 0,
        tokens_in: 0,
        tokens_out: 0,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        unified: extra["unified"].clone(),
        last_blocked: Value::Null,
        last_cli_rate_limit: Value::Null,
        window_history: extra["window_history"].clone(),
        created_at: None,
        updated_at: None,
    })
    .unwrap();
    rec.as_object_mut().unwrap().clone()
}

#[test]
fn persisted_windows_reload_after_restart_without_regressing() {
    let book = book_with_row();
    book.ingest_passive_headers(&event(NOW), NOW as f64)
        .unwrap();
    let mut later = event(NOW + 60_000);
    later.five_hour = Some(win(Some(0.31), Some(NOW + 2 * HOUR), Some("allowed")));
    let saved = book
        .ingest_passive_headers(&later, (NOW + 60_000) as f64)
        .unwrap();

    // Fresh process: new book hydrated from PG, no scheduler samples.
    let fresh = AccountQuotaBook::new(None);
    fresh.load(pg_round_trip(&saved));
    let reloaded = fresh.account("acct").unwrap();
    let q = quota_of(&reloaded, NOW + 120_000);
    assert_eq!(q["utilization_5h"], json!(0.31));
    assert_eq!(q["utilization_7d"], json!(0.42));
    assert_eq!(q["utilization_7d_oi"], json!(0.13));
    assert_eq!(q["status_7d"], "allowed_warning");

    // A snapshot older than the persisted one (still in flight across the restart) is ignored.
    assert!(
        fresh
            .ingest_passive_headers(&event(NOW + 30_000), (NOW + 120_000) as f64)
            .is_none()
    );
    assert_eq!(
        quota_of(&fresh.account("acct").unwrap(), NOW + 120_000)["utilization_5h"],
        json!(0.31)
    );
}

fn engine_with_node(account: &str) -> SchedulerEngine {
    let engine = SchedulerEngine::new(scheduler_core::EngineOptions::default());
    engine.bootstrap(scheduler_proto::BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-4016"),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: scheduler_proto::ConfigSnapshot {
            config_version: 1,
            nodes: vec![scheduler_proto::BackendNodeConfig {
                node_key: CompactString::const_new("claude_vm:vm-a"),
                node_type: scheduler_proto::NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-a"),
                provider: scheduler_proto::Provider::Anthropic,
                protocol: None,
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: scheduler_proto::WeightTierMode::Manual,
                weight_tier: 8,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: vec![],
                capacity: scheduler_proto::NodeCapacityConfig {
                    max_concurrency: 2,
                    ..Default::default()
                },
                enabled: true,
                temp_unschedulable_until_ms: None,
                temp_unschedulable_reason: None,
                quota_override: None,
                model_allowlist: vec![],
                active_hours_window: None,
                account_session_key: Some(CompactString::from(account)),
                has_spendable_credits: None,
                codex_credits_expires_at_ms: None,
                codex_credits_balance: None,
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            ..Default::default()
        },
        ..Default::default()
    });
    engine
}

#[test]
fn claude_legacy_windows_only_fill_a_missing_compatible_organization() {
    use vm2_panel::handlers::slots::view::{AccountIndex, find_account};
    use vm2_schedcfg::claude::{find_account_for_vm, resolve_account_session_key};

    let mut vm = json!({"id":"vm-a", "account_uuid":"acct"});
    assert_eq!(resolve_account_session_key(&vm), "acct");
    vm["org_uuid"] = json!("team");
    let key = resolve_account_session_key(&vm);
    let engine = engine_with_node(&key);
    let now = engine.now_ms() as i64;
    let mut old = acct::new_row("acct", Some("vm-a"), None, 2.0, 0.0);
    old["unified"]["headers"] = json!({"5h":{"utilization":1,"reset":iso(now + HOUR)}});
    for (org, ok) in [(None, true), (Some("team"), true), (Some("pro"), false)] {
        old.insert("org_uuid".into(), json!(org));
        let rows = [Value::Object(pg_round_trip(&old))];
        let index = AccountIndex::new(&rows);
        assert_eq!(index.find(&rows, &vm).is_some(), ok);
        assert_eq!(find_account(&rows, &vm).is_some(), ok);
        assert_eq!(find_account_for_vm(&vm, &rows).is_some(), ok);
        let n = seed_scheduler_from_accounts(&engine, [pg_round_trip(&old)], now as f64);
        assert_eq!(n, usize::from(ok));
    }
}

/// Account rows in memory; the configured defaults are 2 concurrent requests and 30 RPM.
struct MemRows {
    rows: Mutex<HashMap<String, Map<String, Value>>>,
    slots: Vec<Value>,
}

impl MemRows {
    fn new(old: &Map<String, Value>, slots: Vec<Value>) -> Self {
        Self {
            rows: Mutex::new(HashMap::from([("acct".to_owned(), old.clone())])),
            slots,
        }
    }
}

impl acct::AccountRows for MemRows {
    fn get(&self, id: &str) -> Option<Map<String, Value>> {
        self.rows.lock().get(id).cloned()
    }
    fn list(&self) -> Vec<Map<String, Value>> {
        self.rows.lock().values().cloned().collect()
    }
    fn save(&self, acc: Map<String, Value>) {
        let id = acc["account_id"].as_str().unwrap().to_owned();
        self.rows.lock().insert(id, acc);
    }
    fn defaults(&self) -> (f64, f64) {
        (2.0, 30.0)
    }
    fn slot(&self, vm_id: &str) -> Option<Value> {
        self.slots.iter().find(|vm| vm["id"] == vm_id).cloned()
    }
}

/// The pre-upgrade row of a Max slot: plan RPM, pinned concurrency and a used 5h window.
fn legacy_max_row() -> Map<String, Value> {
    let mut old = acct::new_row("acct", Some("vm-a"), None, 2.0, 120.0);
    acct::set_max_concurrency(&mut old, 9.0, true);
    old["unified"]["headers"] = json!({"5h":{"utilization":0.5}});
    old
}

fn limits_of(row: &Map<String, Value>) -> [Value; 4] {
    [
        "max_rpm",
        "rpm_override",
        "max_concurrency",
        "concurrency_override",
    ]
    .map(|k| row[k].clone())
}

#[test]
fn claude_org_row_keeps_the_limits_of_its_pre_upgrade_row() {
    use acct::AccountRows as _;
    let key = "claude:acct:team";
    let slot = json!({"id":"vm-a","claude":{"account_uuid":"acct","org_uuid":"team"},
        "policy":{"maxRpm":120,"rpmOverride":false,"maxConcurrency":2,"concurrencyOverride":false}});
    for slots in [vec![], vec![slot]] {
        let rows = MemRows::new(&legacy_max_row(), slots);
        let row = acct::ensure(&rows, key, Some("vm-a"), None);
        assert_eq!(limits_of(&row), [120, 0, 9, 1].map(|n| json!(n)));
    }

    // The first write after the upgrade may be a single limit.
    let rows = MemRows::new(&legacy_max_row(), vec![]);
    acct::set_max_concurrency_of(&rows, key, Some("vm-a"), 4.0, true);
    let row = rows.get(key).unwrap();
    assert_eq!(limits_of(&row), [120, 0, 4, 1].map(|n| json!(n)));
    assert_eq!(row["unified"]["headers"]["5h"]["utilization"], 0.5);

    let rows = MemRows::new(&legacy_max_row(), vec![]);
    acct::set_max_rpm_of(&rows, key, Some("vm-a"), 80.0, true);
    let row = rows.get(key).unwrap();
    assert_eq!(limits_of(&row), [80, 1, 9, 1].map(|n| json!(n)));
    assert_eq!(row["unified"]["headers"]["5h"]["utilization"], 0.5);
}

#[test]
fn claude_org_row_never_takes_the_limits_of_another_organization() {
    let mut slot = json!({"id":"vm-b","claude":{"account_uuid":"acct","org_uuid":"pro"},
        "policy":{"maxRpm":60,"rpmOverride":false,"maxConcurrency":3,"concurrencyOverride":true}});
    let mut tagged = legacy_max_row();
    tagged.insert("org_uuid".into(), json!("team"));
    tagged.insert("vm_id".into(), json!("vm-b"));
    // Untagged but bound to the other slot, then tagged with the other organization.
    for old in [legacy_max_row(), tagged] {
        let rows = MemRows::new(&old, vec![slot.clone()]);
        let row = acct::ensure(&rows, "claude:acct:pro", Some("vm-b"), None);
        assert_eq!(limits_of(&row), [60, 0, 3, 1].map(|n| json!(n)));
        assert!(row["unified"].get("headers").is_none());
        // A late write for an organization the slot has left takes neither.
        let row = acct::ensure(&rows, "claude:acct:left", Some("vm-b"), None);
        assert_eq!(limits_of(&row), [30, 0, 2, 0].map(|n| json!(n)));
    }
    // Both slots wrote the shared row and this one was bound last: the RPM is the other plan's.
    let mut shared = legacy_max_row();
    shared.insert("vm_id".into(), json!("vm-b"));
    for rpm in [60, 0] {
        slot["policy"]["maxRpm"] = json!(rpm);
        let rows = MemRows::new(&shared, vec![slot.clone()]);
        let row = acct::ensure(&rows, "claude:acct:pro", Some("vm-b"), None);
        assert_eq!(limits_of(&row), [rpm, 0, 3, 1].map(|n| json!(n)));
    }
}

#[test]
fn claude_org_headers_panel_restart_and_session_limits_are_independent() {
    use scheduler_core::daily_gate::{DailySessionLedger, SessionGateLimits};
    use vm2_panel::handlers::slots::{ListInputs, view::enrich_vm};
    use vm2_schedcfg::claude::resolve_account_session_key;

    let slot = |id: &str, org: &str| {
        json!({"id":id,"platform":"anthropic","status":"running","has_token":true,
            "has_refresh":true,"schedulable":true,"account_uuid":"acct","org_uuid":org})
    };
    let team = slot("vm-a", "team");
    let pro = slot("vm-b", "pro");
    let a = resolve_account_session_key(&team);
    let b = resolve_account_session_key(&pro);
    let mut config = engine_with_node(&a).config_snapshot().raw.clone();
    let mut second = config.nodes[0].clone();
    second.node_key = "claude_vm:vm-b".into();
    second.node_id = "vm-b".into();
    second.account_session_key = Some(b.clone().into());
    config.nodes.push(second);
    let engine = SchedulerEngine::new(Default::default());
    engine.bootstrap(scheduler_proto::BootstrapRequest {
        controller_epoch: "ep-5309".into(),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: config,
        ..Default::default()
    });
    let now = engine.now_ms() as i64;
    let book = AccountQuotaBook::new(None);
    for (id, key, used, hours) in [("vm-a", &a, 1.0, 2), ("vm-b", &b, 0.2, 4)] {
        book.load(acct::new_row(key, Some(id), None, 2.0, 0.0));
        let mut ev = event(now);
        ev.vm_id = id.into();
        ev.account_id = key.as_str().into();
        ev.five_hour = Some(win(Some(used), Some(now + hours * HOUR), None));
        ev.seven_day = Some(win(Some(used), Some(now + hours * 24 * HOUR), None));
        ev.seven_day_oi = None;
        book.ingest_passive_headers(&ev, now as f64).unwrap();
    }
    let rows: Vec<_> = book.accounts().iter().map(pg_round_trip).collect();
    let inputs = ListInputs {
        account_snapshot: Some(json!({"accounts":rows})),
        ..Default::default()
    };
    let full = enrich_vm(&team, &inputs, "admin", now as f64);
    let free = enrich_vm(&pro, &inputs, "admin", now as f64);
    assert_eq!(full["availability"]["accept"], false);
    assert_eq!(free["availability"]["accept"], true);
    assert_eq!(free["utilization_5h"], 0.2);
    assert_eq!(free["utilization_7d"], 0.2);
    assert_ne!(full["quota_observations"], free["quota_observations"]);
    assert_ne!(full["reset_7d"], free["reset_7d"]);
    let accounts = inputs.account_snapshot.as_ref().unwrap()["accounts"]
        .as_array()
        .unwrap();
    let windows = vm2_panel::handlers::slots::billing::account_windows_for_billing(
        accounts,
        &[team, pro],
        now as f64,
    );
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0]["account_id"], "acct");
    assert_eq!(windows[0]["reset_7d"], full["reset_7d"]);
    assert_eq!(windows[1]["reset_7d"], free["reset_7d"]);
    let legacy = acct::new_row("acct", Some("vm-a"), None, 2.0, 0.0);
    let persisted = std::iter::once(legacy).chain(rows);
    assert_eq!(
        seed_scheduler_from_accounts(&engine, persisted, now as f64),
        2
    );
    for node in engine.live_snapshot().nodes {
        assert_eq!(node.restricted, node.node_key == "claude_vm:vm-a");
    }
    let ledger = DailySessionLedger::new();
    let snapshot = engine.config_snapshot();
    let keys: Vec<_> = snapshot
        .raw
        .nodes
        .iter()
        .map(DailySessionLedger::account_key)
        .collect();
    let now = now as u64;
    ledger.commit(&keys[0], &"lease".into(), &"sid".into(), "UTC", now);
    for (key, used) in [(&keys[0], 1), (&keys[1], 0)] {
        assert_eq!(ledger.usage_counts(key, 0, "UTC", now), (used, 0));
        assert_eq!(ledger.hourly_used(key, now), used);
        for (daily, hourly) in [(1, 0), (0, 1)] {
            let limits = SessionGateLimits { daily, hourly };
            let open = ledger.is_available_gated(key, limits, 0, Some("next"), false, "UTC", now);
            assert_eq!(open, used == 0);
        }
    }
}

#[test]
fn restart_seed_restores_the_scheduler_gate_without_entering_the_passive_sample_cache() {
    let engine = engine_with_node("acct");
    let now = engine.now_ms() as i64;
    let book = book_with_row();
    let mut ev = event(now);
    ev.five_hour = Some(win(Some(1.0), Some(now + HOUR), Some("rejected")));
    ev.seven_day = Some(win(Some(0.42), Some(now + 72 * HOUR), Some("allowed")));
    let saved = book.ingest_passive_headers(&ev, now as f64).unwrap();

    let other = {
        let mut r = acct::new_row("acct-old", Some("vm-a"), None, 2.0, 0.0);
        r["unified"]["headers"] = json!({"5h":{"utilization":0.01,"reset":iso(now + HOUR)}});
        r
    };
    let seeded =
        seed_scheduler_from_accounts(&engine, [pg_round_trip(&saved), other], (now + 1000) as f64);
    assert_eq!(seeded, 1, "only the account the node binds");
    let live = engine.live_snapshot();
    let node = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "claude_vm:vm-a")
        .unwrap();
    assert_eq!(node.quota_util_5h_pct, 100.0);
    assert!((node.quota_util_7d_pct - 42.0).abs() < 0.01);
    assert!(node.restricted, "exhausted persisted window stays gated");
    assert!(
        engine
            .node_quota_samples("claude_vm:vm-a", "acct")
            .iter()
            .all(Option::is_none),
        "the seed is not a passive observation"
    );
}

fn engine_with_node_clock_and_quota(
    account: &str,
    clock: Arc<scheduler_core::ManualClock>,
    fable_7d_gate: bool,
) -> SchedulerEngine {
    let engine = SchedulerEngine::with_clock(scheduler_core::EngineOptions::default(), clock);
    let mut policy = scheduler_proto::AnthropicQuotaPolicy::default();
    policy.quota.fable_7d_gate = fable_7d_gate;
    engine.bootstrap(scheduler_proto::BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-4590"),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: scheduler_proto::ConfigSnapshot {
            config_version: 1,
            nodes: vec![scheduler_proto::BackendNodeConfig {
                node_key: CompactString::const_new("claude_vm:vm-a"),
                node_type: scheduler_proto::NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-a"),
                provider: scheduler_proto::Provider::Anthropic,
                protocol: None,
                owner_id: None,
                plan_tier: Some(CompactString::const_new("max")),
                weight_tier_mode: scheduler_proto::WeightTierMode::Manual,
                weight_tier: 8,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: vec![],
                capacity: scheduler_proto::NodeCapacityConfig {
                    max_concurrency: 2,
                    ..Default::default()
                },
                enabled: true,
                temp_unschedulable_until_ms: None,
                temp_unschedulable_reason: None,
                quota_override: None,
                model_allowlist: vec![],
                active_hours_window: None,
                account_session_key: Some(CompactString::from(account)),
                has_spendable_credits: None,
                codex_credits_expires_at_ms: None,
                codex_credits_balance: None,
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![scheduler_proto::PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![scheduler_proto::PoolMemberConfig {
                    node_key: CompactString::const_new("claude_vm:vm-a"),
                    node_type: scheduler_proto::NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-a"),
                    enabled: true,
                    member_role: scheduler_proto::MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                queue_wait_ms: 0,
                recovery_wait_ms: 0,
                ..Default::default()
            }],
            anthropic_quota: Some(policy),
            ..Default::default()
        },
        ..Default::default()
    });
    engine.set_dataplane_owned_node_types(&[scheduler_proto::NodeType::ClaudeVm]);
    engine
}

fn acquire_req(req_id: &str, model: &str, is_fable_model: bool) -> scheduler_proto::AcquireRequest {
    serde_json::from_value(json!({
        "request_id": req_id,
        "origin_pool_id": "__virtual_claude__",
        "api_key_scope": { "api_key_id": "ak_1", "allowed_pool_ids": ["__virtual_claude__"] },
        "model": model,
        "is_fable_model": is_fable_model,
        "session_id": req_id,
        "skip_session_gate": true
    }))
    .unwrap()
}

/// PR #4623 P1: restarting within the 30-minute no-reset reject hold must seed a bounded fallback
/// expiry (not unbounded 100%) so the slot recovers and can acquire once the hold elapses; a
/// restart AFTER the hold has already expired must not seed an active 100% gate at all.
#[tokio::test]
async fn restart_seed_preserves_bounded_fallback_expiry_and_skips_already_expired_no_reset_reject()
{
    let t0 = NOW;
    let book = book_with_row();
    let mut ev = event(t0);
    ev.five_hour = Some(win(None, None, Some("rejected")));
    ev.seven_day = Some(win(Some(0.20), Some(t0 + 6 * 24 * HOUR), Some("allowed")));
    ev.seven_day_oi = None;
    let saved = book.ingest_passive_headers(&ev, t0 as f64).unwrap();

    // 1. Restart 10 minutes after the reset-less rejection (20 minutes remain in the 30m hold).
    let restart_ms = (t0 + 10 * 60_000) as u64;
    let clock = Arc::new(scheduler_core::ManualClock::new(restart_ms));
    let engine = engine_with_node_clock_and_quota("acct", clock.clone(), false);
    let seeded = seed_scheduler_from_accounts(&engine, [pg_round_trip(&saved)], restart_ms as f64);
    assert_eq!(seeded, 1);

    // During the remaining hold, 5h is 100% and acquire is blocked by anthropic_quota.
    assert!(
        engine
            .acquire(acquire_req("r-during", "claude-sonnet-4-6", false))
            .await
            .is_err(),
        "slot must remain gated while the 30m no-reset reject hold is still active"
    );

    // Advance clock 21 minutes past the 30m hold: slot must recover and acquire cleanly.
    clock.advance_ms(21 * 60_000);
    let lease = engine
        .acquire(acquire_req("r-after", "claude-sonnet-4-6", false))
        .await
        .expect("seeded reset-less 5h rejection must expire and allow acquire after bounded hold");
    assert_eq!(lease.selected_node.node_key.as_str(), "claude_vm:vm-a");
    engine.release(scheduler_proto::ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: scheduler_proto::ReleaseOutcome::Ok,
        ..Default::default()
    });

    // 2. Restart 31 minutes after the rejection (hold already expired): must NOT seed active 100%.
    let late_restart_ms = (t0 + 31 * 60_000) as u64;
    let late_clock = Arc::new(scheduler_core::ManualClock::new(late_restart_ms));
    let late_engine = engine_with_node_clock_and_quota("acct", late_clock, false);
    seed_scheduler_from_accounts(
        &late_engine,
        [pg_round_trip(&saved)],
        late_restart_ms as f64,
    );
    let late_lease = late_engine
        .acquire(acquire_req("r-late", "claude-sonnet-4-6", false))
        .await
        .expect("already-expired reset-less 5h rejection must not seed an active 100% gate");
    assert_eq!(late_lease.selected_node.node_key.as_str(), "claude_vm:vm-a");
}

/// PR #4623 P2: restart seed parity for reset-less rejected `7d_oi` Fable window under
/// `fable_7d_gate = true`.
#[tokio::test]
async fn restart_seed_preserves_bounded_fallback_expiry_for_resetless_fable_7d_oi() {
    let t0 = NOW;
    let book = book_with_row();
    let mut ev = event(t0);
    ev.five_hour = Some(win(Some(0.10), Some(t0 + 2 * HOUR), Some("allowed")));
    ev.seven_day = Some(win(Some(0.20), Some(t0 + 6 * 24 * HOUR), Some("allowed")));
    ev.seven_day_oi = Some(win(None, None, Some("rejected")));
    let saved = book.ingest_passive_headers(&ev, t0 as f64).unwrap();

    // 1. Restart 10 minutes after the reset-less 7d_oi rejection: Fable is gated during remaining
    //    20m hold, then acquires cleanly once the 30m hold elapses.
    let restart_ms = (t0 + 10 * 60_000) as u64;
    let clock = Arc::new(scheduler_core::ManualClock::new(restart_ms));
    let engine = engine_with_node_clock_and_quota("acct", clock.clone(), true);
    seed_scheduler_from_accounts(&engine, [pg_round_trip(&saved)], restart_ms as f64);

    assert!(
        engine
            .acquire(acquire_req("fable-during", "claude-fable-5", true))
            .await
            .is_err(),
        "fable_7d_gate must block Fable while reset-less 7d_oi hold is active"
    );
    // Non-Fable traffic remains dispatchable.
    let sonnet = engine
        .acquire(acquire_req("sonnet-during", "claude-sonnet-4-6", false))
        .await
        .expect("non-Fable model must stay dispatchable during 7d_oi hold");
    engine.release(scheduler_proto::ReleaseRequest {
        lease_id: sonnet.lease_id,
        outcome: scheduler_proto::ReleaseOutcome::Ok,
        ..Default::default()
    });

    clock.advance_ms(21 * 60_000);
    let fable_after = engine
        .acquire(acquire_req("fable-after", "claude-fable-5", true))
        .await
        .expect("reset-less 7d_oi hold must expire and allow Fable acquire after bounded hold");
    assert_eq!(
        fable_after.selected_node.node_key.as_str(),
        "claude_vm:vm-a"
    );
    engine.release(scheduler_proto::ReleaseRequest {
        lease_id: fable_after.lease_id,
        outcome: scheduler_proto::ReleaseOutcome::Ok,
        ..Default::default()
    });

    // 2. Restart 31 minutes after the rejection (hold already expired): Fable acquires immediately.
    let late_restart_ms = (t0 + 31 * 60_000) as u64;
    let late_clock = Arc::new(scheduler_core::ManualClock::new(late_restart_ms));
    let late_engine = engine_with_node_clock_and_quota("acct", late_clock, true);
    seed_scheduler_from_accounts(
        &late_engine,
        [pg_round_trip(&saved)],
        late_restart_ms as f64,
    );
    let late_fable = late_engine
        .acquire(acquire_req("fable-late", "claude-fable-5", true))
        .await
        .expect("already-expired reset-less 7d_oi rejection must not seed an active Fable gate");
    assert_eq!(late_fable.selected_node.node_key.as_str(), "claude_vm:vm-a");
}

// ------------------------------------------------------------------------------ ③ ordering

#[test]
fn out_of_order_passive_snapshots_never_replace_newer_windows() {
    let book = book_with_row();
    let mut newer = event(NOW + 2000);
    newer.seven_day = Some(win(Some(0.5), Some(NOW + 72 * HOUR), Some("allowed")));
    newer.seven_day_oi = Some(win(Some(0.2), Some(NOW + 96 * HOUR), Some("allowed")));
    book.ingest_passive_headers(&newer, (NOW + 2000) as f64)
        .unwrap();
    // The older response is delivered late.
    assert!(
        book.ingest_passive_headers(&event(NOW + 1000), (NOW + 2500) as f64)
            .is_none()
    );
    let q = quota_of(&book.account("acct").unwrap(), NOW + 3000);
    assert_eq!(q["utilization_7d"], json!(0.5));
    assert_eq!(q["utilization_7d_oi"], json!(0.2));
}

fn probe_doc(at: i64, five: f64, oi: f64) -> Value {
    json!({
        "ok": true, "limits_present": true, "usage_status": 200,
        "probed_at": iso(at),
        "five_hour": {"utilization": five, "resets_at": iso(NOW + 2 * HOUR)},
        "seven_day": {"utilization": 0.40, "resets_at": iso(NOW + 72 * HOUR)},
        "seven_day_oi": {"utilization": oi, "resets_at": iso(NOW + 96 * HOUR)},
    })
}

#[test]
fn passive_snapshot_older_than_an_official_probe_leaves_the_probe_in_place() {
    let book = book_with_row();
    let probe_at = NOW + 5000;
    let opts = OauthIngestOpts {
        started_at: Some(json!(probe_at - 100)),
        active_calibration: true,
        force_reconcile: true,
        ..Default::default()
    };
    book.ingest_oauth_usage(
        "acct",
        &probe_doc(probe_at, 0.66, 0.3),
        &opts,
        probe_at as f64,
    )
    .unwrap();
    // A response sampled before the probe arrives after it.
    let mut late = event(NOW + 1000);
    late.five_hour = Some(win(Some(0.10), Some(NOW + 2 * HOUR), Some("allowed")));
    late.seven_day = None;
    late.seven_day_oi = Some(win(Some(0.01), Some(NOW + 96 * HOUR), Some("allowed")));
    assert!(
        book.ingest_passive_headers(&late, (probe_at + 10) as f64)
            .is_none()
    );
    let row = book.account("acct").unwrap();
    let q = quota_of(&row, probe_at + 20);
    assert_eq!(q["utilization_5h"], json!(0.66), "official probe kept");
    assert_eq!(q["utilization_7d_oi"], json!(0.3));
    assert_eq!(row["unified"]["official"]["5h"]["utilization"], json!(0.66));
}

#[test]
fn official_probe_started_before_a_newer_passive_snapshot_keeps_the_passive_window() {
    let book = book_with_row();
    let mut ev = event(NOW + 5000);
    ev.five_hour = Some(win(Some(0.70), Some(NOW + 2 * HOUR), Some("allowed")));
    book.ingest_passive_headers(&ev, (NOW + 5000) as f64)
        .unwrap();
    // The probe left before that response and lands after it.
    let opts = OauthIngestOpts {
        started_at: Some(json!(NOW + 1000)),
        active_calibration: true,
        ..Default::default()
    };
    let (row, out) = book
        .ingest_oauth_usage(
            "acct",
            &probe_doc(NOW + 1500, 0.20, 0.13),
            &opts,
            (NOW + 6000) as f64,
        )
        .unwrap();
    let reasons: Vec<_> = out.calibration["retained_windows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| (w["window"].clone(), w["reason"].clone()))
        .collect();
    assert!(reasons.contains(&(json!("5h"), json!("newer_headers"))));
    assert_eq!(quota_of(&row, NOW + 6000)["utilization_5h"], json!(0.70));
}

#[test]
fn snapshot_of_a_request_started_before_a_reset_boundary_is_denied() {
    let book = book_with_row();
    book.ingest_passive_headers(&event(NOW), NOW as f64)
        .unwrap();
    book.record_quota_reset(
        "acct",
        &["5h".into()],
        Some(&json!(NOW + 10_000)),
        None,
        (NOW + 10_000) as f64,
        false,
    )
    .unwrap();
    let mut stale = event(NOW + 20_000);
    stale.request_started_at_ms = (NOW + 5000) as u64;
    stale.five_hour = Some(win(Some(0.99), Some(NOW + 2 * HOUR), Some("allowed")));
    stale.seven_day = None;
    stale.seven_day_oi = None;
    stale.representative_claim = None;
    stale.overage_status = None;
    assert!(
        book.ingest_passive_headers(&stale, (NOW + 20_000) as f64)
            .is_none(),
        "pre-reset response must not resurrect the old window"
    );
    let mut fresh = stale.clone();
    fresh.request_started_at_ms = (NOW + 15_000) as u64;
    fresh.sampled_at_ms = (NOW + 21_000) as u64;
    fresh.five_hour = Some(win(Some(0.02), Some(NOW + 6 * HOUR), Some("allowed")));
    let row = book
        .ingest_passive_headers(&fresh, (NOW + 21_000) as f64)
        .unwrap();
    assert_eq!(row["unified"]["headers"]["5h"]["utilization"], json!(0.02));
    assert_eq!(
        row["unified"]["reset_boundaries"]["5h"]["reconciled"],
        json!(true)
    );
}

#[test]
fn precise_snapshot_wins_over_the_lossy_engine_sample_of_the_same_response() {
    let book = book_with_row();
    let mut row = book.account("acct").unwrap();
    // The scheduler sample of the same response (same millisecond, f32 percent, synthesized
    // status) reached the row first through `merge_passive_windows`.
    let sample = QuotaSample {
        used_pct: 41.999_998,
        reset_ms: Some((NOW + 72 * HOUR) as u64),
        sampled_ms: NOW as u64,
    };
    merge_passive_windows(&mut row, [None, Some(sample)], NOW as f64);
    book.load(row);
    let row = book
        .ingest_passive_headers(&event(NOW), NOW as f64)
        .unwrap();
    assert_eq!(row["unified"]["headers"]["7d"]["utilization"], json!(0.42));
    assert_eq!(row["unified"]["headers"]["7d"]["status"], "allowed_warning");
}

#[test]
fn late_official_result_does_not_revert_a_newer_probe() {
    let book = book_with_row();
    let deliver = |at, five| {
        book.ingest_oauth_usage(
            "acct",
            &probe_doc(at, five, 0.3),
            &Default::default(),
            (NOW + 6000) as f64,
        )
        .unwrap()
        .0
    };
    let latest = deliver(NOW + 5000, 0.66);
    let saved = deliver(NOW, 0.10);
    assert_eq!(saved["unified"]["last_probe"], latest["last_probe"]);
    assert_eq!(
        saved["unified"]["official"]["5h"]["utilization"],
        json!(0.66)
    );
    let limited = |at| {
        book.ingest_oauth_usage(
            "acct",
            &json!({"usage_status": 429, "probed_at": iso(at)}),
            &Default::default(),
            (NOW + 6000) as f64,
        )
        .unwrap()
        .0
    };
    assert!(limited(NOW)["unified"]["usage_rate_limited_until"].is_null());
    let paused = limited(NOW + 6000);
    let cached = deliver(NOW + 5000, 0.66);
    assert_eq!(cached["last_probe"], paused["last_probe"]);
    assert_eq!(
        cached["unified"]["usage_rate_limited_until"],
        paused["unified"]["usage_rate_limited_until"]
    );
}

#[test]
fn stale_account_edit_keeps_probe_and_check_clocks_independent() {
    let book = book_with_row();
    let mut edit = book.account("acct").unwrap();
    let at = NOW + 5000;
    let (mut probed, _) = book
        .ingest_oauth_usage(
            "acct",
            &probe_doc(at, 0.66, 0.3),
            &Default::default(),
            at as f64,
        )
        .unwrap();
    probed["unified"]["last_probe_check"] = json!({"at":iso(at), "ok":true});
    book.load(probed.clone());
    let saved = book.load(edit.clone());
    assert_eq!(saved["last_probe"], probed["last_probe"]);
    assert_eq!(
        saved["unified"]["last_probe_check"],
        probed["unified"]["last_probe_check"]
    );

    // A later check can use passive headers without doing a new official probe.
    edit["unified"]["last_probe_check"] = json!({"at":iso(at + 500), "via":"passive-headers"});
    let saved = book.load(edit);
    assert_eq!(
        saved["unified"]["last_probe_check"]["via"],
        "passive-headers"
    );
    assert_eq!(saved["unified"]["last_probe"], probed["last_probe"]);
    assert_eq!(saved["unified"]["usage_probe_attempted_at"], iso(at));
    assert_eq!(
        quota_of(&saved, at + 1000)["last_probe"],
        probed["last_probe"]
    );

    // /usage 429 advances attempted_at but keeps the last good sample's at.
    let (limited, _) = book
        .ingest_oauth_usage(
            "acct",
            &json!({"usage_status":429,"probed_at":iso(at + 2000)}),
            &Default::default(),
            (at + 2000) as f64,
        )
        .unwrap();
    let mut kept = book.load(saved);
    assert_eq!(kept["unified"]["last_probe"], limited["last_probe"]);
    assert_eq!(
        kept["unified"]["usage_rate_limited_until"],
        limited["unified"]["usage_rate_limited_until"]
    );
    assert_eq!(acct::clear_usage_flags(&mut kept), Some((true, false)));
    let cleared = book.load(kept);
    assert_eq!(cleared["unified"]["last_probe"]["rate_limited"], false);
    assert!(cleared["unified"]["usage_rate_limited_until"].is_null());
}

#[test]
fn saving_a_row_read_before_a_passive_update_does_not_revert_it() {
    let book = book_with_row();
    book.ingest_passive_headers(&event(NOW), NOW as f64)
        .unwrap();
    // A probe / tier / rebind writer reads the row ...
    let mut stale = book.account("acct").unwrap();
    // ... a newer response lands meanwhile ...
    let mut newer = event(NOW + 5000);
    newer.five_hour = Some(win(Some(0.55), Some(NOW + 2 * HOUR), Some("allowed")));
    newer.seven_day_oi = Some(win(Some(0.25), Some(NOW + 96 * HOUR), Some("allowed")));
    book.ingest_passive_headers(&newer, (NOW + 5000) as f64)
        .unwrap();
    // ... and the writer saves its full copy.
    stale["unified"]["last_probe_check"] = json!({"at": iso(NOW + 6000)});
    let stored = book.load(stale);
    let q = quota_of(&stored, NOW + 7000);
    assert_eq!(q["utilization_5h"], json!(0.55));
    assert_eq!(q["utilization_7d_oi"], json!(0.25));
    assert_eq!(
        stored["unified"]["last_probe_check"]["at"],
        json!(iso(NOW + 6000))
    );
    assert_eq!(
        stored["unified"]["headers"]["sampled_at"],
        json!(iso(NOW + 5000))
    );

    // An operator clear of a rejected window still applies.
    let mut reject = event(NOW + 8000);
    reject.five_hour = Some(win(Some(1.0), Some(NOW + HOUR), Some("rejected")));
    book.ingest_passive_headers(&reject, (NOW + 8000) as f64)
        .unwrap();
    let mut cleared = book.account("acct").unwrap();
    assert!(acct::release_stale_header_block(
        cleared.get_mut("unified").unwrap()
    ));
    let stored = book.load(cleared);
    assert_eq!(
        stored["unified"]["headers"]["5h"]["stale_reason"],
        "operator_clear"
    );
}

/// Blue-green promotion re-hydrates the book from PG: rows the old leader flushed after this
/// standby booted replace the standby's stale copy; windows the standby itself observed later are
/// kept.
#[test]
fn promotion_rehydrate_takes_newer_pg_rows_and_keeps_newer_hot_windows() {
    // Standby booted with the row as it was at NOW.
    let standby = book_with_row();
    standby
        .ingest_passive_headers(&event(NOW), NOW as f64)
        .unwrap();

    // Meanwhile the old leader served more traffic and flushed it during demote.
    let leader = book_with_row();
    leader
        .ingest_passive_headers(&event(NOW), NOW as f64)
        .unwrap();
    let mut later = event(NOW + 60_000);
    later.five_hour = Some(win(Some(0.37), Some(NOW + 2 * HOUR), Some("allowed")));
    later.seven_day_oi = Some(win(Some(0.21), Some(NOW + 96 * HOUR), Some("allowed")));
    let flushed = leader
        .ingest_passive_headers(&later, (NOW + 60_000) as f64)
        .unwrap();

    let stored = standby.load(pg_round_trip(&flushed));
    let q = quota_of(&stored, NOW + 61_000);
    assert_eq!(q["utilization_5h"], json!(0.37), "newer PG row wins");
    assert_eq!(q["utilization_7d_oi"], json!(0.21));

    // A window the promoted node observed after the PG row stays.
    let mut own = event(NOW + 90_000);
    own.five_hour = Some(win(Some(0.40), Some(NOW + 2 * HOUR), Some("allowed")));
    own.seven_day = None;
    own.seven_day_oi = None;
    standby
        .ingest_passive_headers(&own, (NOW + 90_000) as f64)
        .unwrap();
    let stored = standby.load(pg_round_trip(&flushed));
    let q = quota_of(&stored, NOW + 91_000);
    assert_eq!(q["utilization_5h"], json!(0.40), "newer hot window kept");
    assert_eq!(q["utilization_7d_oi"], json!(0.21));
}
