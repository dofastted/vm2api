//! P6 / P6b slot-route runtimes (`sched`, `fleet`, `ops`, `create`, `cred`) ported from
//! `vm2d/src/wire/p6r.rs` onto `kin-gateway`'s shared foundations:
//!
//! - Self-contained [`AccountQuotaBook`] backed by `vm2-sched-helpers::dataplane::{window,
//!   quota_oauth}` and `vm2_store::flushers::QuotaFlusher` (zero `vm2-dataplane` dependency);
//! - Real `HostCredentialsService` wired into `host_sync_credentials`, `host_wipe_credentials`,
//!   and `credentials_sync` (keeps cluster-node RFPUB and custom-erofs KVM projection working);
//! - PR #4294 Codex support preserved end-to-end: Codex-aware `node_key` (`codex_vm:<id>` vs
//!   `claude_vm:<id>`), `unrest_node_with_options(clear_ban)`, `GptPolicyCache` in `test_models`
//!   and `platform_catalog`, and delegation of all five `codex_*` OAuth credential methods to
//!   [`GatewaySlotCredRuntime`];
//! - `diagnose` delegates directly to [`crate::cp_wire::diagnose::diagnose_slot`].

use crate::cp_routes::codex_cred_runtime::{GatewaySlotCredRuntime, GptPolicyCache};
use crate::cp_wire::host::HostPlane;
use crate::cp_wire::plugins::DegradedUpdate;
use crate::cp_wire::slots::{ResyncCallback, SlotPlane};
use async_trait::async_trait;
use parking_lot::Mutex;
use scheduler_core::SchedulerEngine;
use scheduler_core::node_state::QuotaSample;
use scheduler_proto::{NodeKey, UnrestRequest};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use vm2_hostports::credentials::HostCredentialsService;
use vm2_oauth::lifecycle::{LifecycleSink as _, TrackerCall};
use vm2_panel::handlers::slots::create::SlotCreateRuntime;
use vm2_panel::handlers::slots::credw::port::{
    CodexCredError, Grant, HelperError, ProfileEnsured, ProxyRefusal, ServiceOutcome,
    SlotCredRuntime,
};
use vm2_panel::handlers::slots::fleet::SlotFleetRuntime;
use vm2_panel::handlers::slots::ops::{Answer, OpsError, SlotOpsRuntime};
use vm2_panel::handlers::slots::sched::SlotSchedRuntime;
use vm2_panel::p8::wiring::KernelInstaller as _;
use vm2_sched_helpers::dataplane::{quota_oauth, window};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::package_import::{Committed as CommittedPackage, PkgError};
use vm2_store::flushers::QuotaFlusher;
use vm2_store::repos::credential_lifecycles::LifecycleScope;

mod lifecycle;

// ----------------------------------------------------------------------------- small helpers

const DRAIN_POLL_MS: u64 = 250;

fn now_ms() -> i64 {
    vm2_jscompat::time::now_millis() as i64
}

/// SAFEFIX H1: ids of the pool rows listing the slot whose id is not the record's exit.
fn foreign_rows(vm: &Value, rows: &[JsObject]) -> Vec<String> {
    let rec = record_proxy_id(vm);
    rows.iter()
        .filter_map(|r| r.get("id").map(JsValue::to_js_string))
        .filter(|i| *i != rec)
        .collect()
}

/// SAFEFIX H1: refresh the record's exit fields from the row with the record's own `proxy.id`
/// (`rows` = the rows listing the slot); a record without an exit adopts nothing. Returns the
/// foreign rows (left alone).
fn adopt_own_row(existing: &mut Value, rows: &[JsObject]) -> Vec<String> {
    let rec = record_proxy_id(existing);
    if !rec.is_empty() {
        if let Some(row) = rows
            .iter()
            .find(|r| r.get("id").map(JsValue::to_js_string).as_deref() == Some(rec.as_str()))
        {
            existing["proxy"] = val(&vm2_slot::exit_control::with_auth(row));
        }
    }
    foreign_rows(existing, rows)
}

/// The record's bound exit id (`vm.proxy.id`, trimmed; `""` when the record has none).
fn record_proxy_id(vm: &Value) -> String {
    vm.get("proxy")
        .and_then(|p| p.get("id"))
        .map(|v| match v {
            Value::String(x) => x.trim().to_owned(),
            Value::Null => String::new(),
            other => other.to_string(),
        })
        .unwrap_or_default()
}

fn obj(v: &Value) -> JsObject {
    match from_serde(v) {
        JsValue::Object(o) => o,
        _ => JsObject::new(),
    }
}

fn val(o: &JsObject) -> Value {
    to_serde(&JsValue::Object(o.clone()))
}

fn s(v: &Value, k: &str) -> String {
    v.get(k)
        .map(|x| match x {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        })
        .unwrap_or_default()
}

/// Run an async store call from a synchronous trait method (`None` outside a multi-thread runtime).
fn block<T: Send>(f: impl std::future::Future<Output = T> + Send) -> Option<T> {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            Some(tokio::task::block_in_place(|| h.block_on(f)))
        }
        _ => None,
    }
}

/// `Number(v)` for the account fields (`null` / missing → `NaN`).
fn num(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(f64::NAN),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Null) => 0.0,
        _ => f64::NAN,
    }
}

fn json_num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        Value::from(n as i64)
    } else {
        Value::from(n)
    }
}

// ----------------------------------------------------------------------------- self-contained AccountQuotaBook

/// Inputs of one `ingestOAuthUsage` call that live outside the account row.
#[derive(Clone, Debug, Default)]
pub struct OauthIngestOpts {
    pub now: Option<Value>,
    pub started_at: Option<Value>,
    pub reset_generations: Option<Value>,
    pub active_calibration: bool,
    pub force_reconcile: bool,
    pub inflight: f64,
    pub samples: [Option<QuotaSample>; 2],
}

impl OauthIngestOpts {
    pub fn with_activity(mut self, engine: &SchedulerEngine, vm_id: &str, account: &str) -> Self {
        let node = format!("claude_vm:{vm_id}");
        self.inflight = f64::from(engine.node_inflight(&node));
        self.samples = engine.node_quota_samples(&node, account);
        self
    }
}

/// What `ingestOAuthUsage` did besides updating the account row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OauthIngestOutcome {
    pub rate_limited: bool,
    pub usage_ok: bool,
    pub calibration: Value,
}

struct AccountEntry {
    acc: Map<String, Value>,
    last_used_ms: Option<f64>,
}

/// Process-local hot cache of account quota rows with per-account locking and write-behind
/// persistence through `vm2_store::flushers::QuotaFlusher`.
///
/// Replaces `vm2_dataplane::quota::QuotaBook` using `vm2_sched_helpers::dataplane::{window,
/// quota_oauth}` so the control plane has zero dependency on `vm2-dataplane`.
pub struct AccountQuotaBook {
    entries: Mutex<HashMap<String, Arc<Mutex<AccountEntry>>>>,
    flusher: Option<QuotaFlusher>,
    store: Option<vm2_store::Store>,
}

impl AccountQuotaBook {
    pub fn new(flusher: Option<QuotaFlusher>) -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(HashMap::new()),
            flusher,
            store: None,
        })
    }

    /// Production constructor with PG store attached for best-effort async window summary sealing
    /// whenever a 5H or 7D quota cycle rolls over into `prev`.
    pub fn with_store(flusher: Option<QuotaFlusher>, store: vm2_store::Store) -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(HashMap::new()),
            flusher,
            store: Some(store),
        })
    }

    fn slot_lock(&self, id: &str) -> Option<Arc<Mutex<AccountEntry>>> {
        self.entries.lock().get(id).cloned()
    }

    /// Install `acc` as the hot row and return what is stored. Callers save full rows they read
    /// earlier (probe metadata, tier, rebind, limits): any quota window the hot row observed after
    /// that read (a passive header sample or an official probe landing in between) is carried
    /// over instead of being reverted (#4016).
    pub fn load(&self, acc: Map<String, Value>) -> Map<String, Value> {
        self.install(acc, Clone::clone)
    }

    // Queue a save under the same lock as the merge. Otherwise a newer probe can queue its
    // snapshot first and lose it when the older save resumes (#4872).
    fn install<T>(
        &self,
        mut acc: Map<String, Value>,
        installed: impl FnOnce(&Map<String, Value>) -> T,
    ) -> T {
        let Some(id) = acc
            .get("account_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            return installed(&acc);
        };
        let used = window::parse_timestamp_ms(acc.get("last_used"))
            .or_else(|| window::parse_timestamp_ms(acc.get("last_used_at")));
        let mut map = self.entries.lock();
        if let Some(entry) = map.get(&id) {
            let mut g = entry.lock();
            carry_newer_windows(&mut acc, &g.acc);
            carry_newer_probes(&mut acc, &g.acc);
            g.acc = acc;
            if let Some(u) = used {
                g.last_used_ms = Some(g.last_used_ms.map_or(u, |prev| prev.max(u)));
            }
            installed(&g.acc)
        } else {
            let result = installed(&acc);
            map.insert(
                id,
                Arc::new(Mutex::new(AccountEntry {
                    acc,
                    last_used_ms: used,
                })),
            );
            result
        }
    }

    pub fn account(&self, id: &str) -> Option<Map<String, Value>> {
        self.slot_lock(id).map(|e| e.lock().acc.clone())
    }

    /// Every loaded row (a snapshot copy).
    pub fn accounts(&self) -> Vec<Map<String, Value>> {
        let entries: Vec<_> = self.entries.lock().values().cloned().collect();
        entries.iter().map(|e| e.lock().acc.clone()).collect()
    }

    pub fn last_used_ms(&self, id: &str) -> Option<f64> {
        let entry = self.slot_lock(id)?;
        let g = entry.lock();
        g.last_used_ms
            .or_else(|| window::parse_timestamp_ms(g.acc.get("last_used")))
            .or_else(|| window::parse_timestamp_ms(g.acc.get("last_used_at")))
    }

    pub fn reset_generations(&self, id: &str) -> Value {
        let acc = self.account(id);
        quota_oauth::reset_generations(acc.as_ref())
    }

    pub fn record_quota_reset(
        &self,
        id: &str,
        cleared: &[String],
        at_v: Option<&Value>,
        operation_id: Option<&str>,
        now: f64,
        replayed: bool,
    ) -> Option<(bool, bool, Vec<&'static str>)> {
        let entry = self.slot_lock(id)?;
        let mut g = entry.lock();
        let (applied, rep, windows, saved) =
            quota_oauth::record_quota_reset(&mut g.acc, cleared, at_v, operation_id, now, replayed);
        if saved {
            if let Some(f) = &self.flusher {
                f.account(g.acc.clone());
            }
        }
        Some((applied, rep, windows))
    }

    pub fn ingest_oauth_usage(
        &self,
        id: &str,
        probe: &Value,
        opts: &OauthIngestOpts,
        wall: f64,
    ) -> Option<(Map<String, Value>, OauthIngestOutcome)> {
        let entry = self.slot_lock(id)?;
        let (saved, outcome, rolled) = {
            let mut g = entry.lock();
            let before_hist = g.acc.get("window_history").cloned();
            let outcome = apply_oauth_usage(&mut g.acc, probe, opts, wall);
            let saved = g.acc.clone();
            if let Some(f) = &self.flusher {
                f.account(saved.clone());
            }
            let rolled =
                !window::rolled_prev_windows(before_hist.as_ref(), saved.get("window_history"))
                    .is_empty();
            (saved, outcome, rolled)
        };
        if rolled && let Some(store) = &self.store {
            let seal_now = window::parse_timestamp_ms(
                opts.now
                    .as_ref()
                    .filter(|v| !v.is_null())
                    .or_else(|| probe.get("now")),
            )
            .unwrap_or(wall);
            vm2_panel::slot_usage::spawn_seal_claude_account(
                store.clone(),
                saved.clone(),
                seal_now.trunc() as i64,
            );
        }
        Some((saved, outcome))
    }

    /// `ingestHeaders(accountId, headers)` for the Rust Anthropic dataplane (#4016): merge one
    /// passive `anthropic-ratelimit-unified-*` snapshot into the hot row under its lock and queue
    /// it on `QuotaFlusher`. Returns the saved row when any window changed; `None` when the
    /// account is not loaded or every window was older than what is stored.
    pub fn ingest_passive_headers(
        &self,
        ev: &gateway_upstream::AnthropicQuotaPersistEvent,
        now: f64,
    ) -> Option<Map<String, Value>> {
        let entry = self.slot_lock(&ev.account_id)?;
        let (saved, rolled) = {
            let mut g = entry.lock();
            let before_hist = g.acc.get("window_history").cloned();
            if !apply_passive_headers(&mut g.acc, ev, now) {
                return None;
            }
            let saved = g.acc.clone();
            if let Some(f) = &self.flusher {
                f.account(saved.clone());
            }
            let rolled =
                !window::rolled_prev_windows(before_hist.as_ref(), saved.get("window_history"))
                    .is_empty();
            (saved, rolled)
        };
        if rolled && let Some(store) = &self.store {
            vm2_panel::slot_usage::spawn_seal_claude_account(
                store.clone(),
                saved.clone(),
                now.trunc() as i64,
            );
        }
        Some(saved)
    }

    /// `recordLastProbe(accountId, probe)` on a loaded account: a test probe never overwrites a
    /// newer good non-test probe; otherwise `last_probe` (and `unified.last_probe`) becomes
    /// `{ at, ok, source, error, transport, status }` and the row is queued on `QuotaFlusher`.
    pub fn record_last_probe(&self, id: &str, probe: &Value) -> Option<Map<String, Value>> {
        const TEST_SOURCES: [&str; 4] = [
            "test-chat",
            "kin-console-test",
            "health-probe",
            "kin-health-probe",
        ];
        let is_test = |p: Option<&Value>| {
            let s = p
                .and_then(|p| p.get("source"))
                .filter(|v| truthy_v(Some(v)))
                .map(|v| vm2_core::jscompat_local::value::to_js_string(Some(v)))
                .unwrap_or_default();
            TEST_SOURCES.contains(&s.trim().to_lowercase().as_str())
        };
        if id.is_empty() {
            return None;
        }
        let entry = self.slot_lock(id)?;
        let mut g = entry.lock();
        let acc = &mut g.acc;
        let prev = acc
            .get("last_probe")
            .filter(|v| truthy_v(Some(v)))
            .or_else(|| {
                acc.get("unified")
                    .and_then(|u| u.get("last_probe"))
                    .filter(|v| truthy_v(Some(v)))
            })
            .cloned();
        if is_test(Some(probe))
            && prev.as_ref().and_then(|p| p.get("ok")) == Some(&Value::Bool(true))
            && !is_test(prev.as_ref())
        {
            return Some(acc.clone());
        }
        let or_null = |k: &str| {
            probe
                .get(k)
                .filter(|v| truthy_v(Some(v)))
                .cloned()
                .unwrap_or(Value::Null)
        };
        let at = probe
            .get("at")
            .filter(|v| truthy_v(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::String(window::iso(vm2_jscompat::time::now_millis())));
        let lp = json!({
            "at": at,
            "ok": truthy_v(probe.get("ok")),
            "source": probe.get("source").filter(|v| truthy_v(Some(v))).cloned().unwrap_or(json!("test-chat")),
            "error": or_null("error"),
            "transport": truthy_v(probe.get("transport")),
            "status": or_null("status"),
        });
        acc.insert("last_probe".into(), lp.clone());
        match acc.get_mut("unified") {
            Some(Value::Object(u)) => {
                u.insert("last_probe".into(), lp);
            }
            _ => {
                let mut u = Map::new();
                u.insert("last_probe".into(), lp);
                acc.insert("unified".into(), Value::Object(u));
            }
        }
        let saved = acc.clone();
        if let Some(f) = &self.flusher {
            f.account(saved.clone());
        }
        Some(saved)
    }
}

fn truthy_v(v: Option<&Value>) -> bool {
    vm2_core::jscompat_local::value::truthy(v)
}

fn first_v<'a>(vals: &[Option<&'a Value>]) -> Option<&'a Value> {
    let mut last = None;
    for v in vals {
        if truthy_v(*v) {
            return *v;
        }
        last = *v;
    }
    last
}

fn write_official_win(acc: &mut Map<String, Value>, key: &str, mut next: Value, updated_at: &str) {
    next["sampled_at"] = json!(updated_at);
    window::record_quota_observation(acc, "official", key, Some(updated_at));
    let u = window::unified_mut(acc);
    if !truthy_v(u.get("official")) {
        u.insert("official".into(), json!({}));
    }
    if let Some(Value::Object(o)) = u.get_mut("official") {
        o.insert(key.into(), next.clone());
        o.insert("updated_at".into(), json!(updated_at));
    }
    u.insert(key.into(), next);
}

fn header_time(u: &Value, key: &str) -> Option<f64> {
    window::parse_timestamp_ms(u["headers"][key].get("sampled_at"))
        .or_else(|| window::parse_timestamp_ms(u["quota_observed_at"]["headers"].get(key)))
}

fn store_header(acc: &mut Map<String, Value>, key: &str, mut reading: Value, at: &str) {
    reading["sampled_at"] = json!(at);
    window::record_quota_observation(acc, "headers", key, Some(at));
    let headers = window::obj_mut(window::unified_mut(acc), "headers");
    headers.insert(key.into(), reading);
    if window::parse_timestamp_ms(headers.get("sampled_at"))
        < window::parse_timestamp_ms(Some(&json!(at)))
    {
        headers.insert("sampled_at".into(), json!(at));
    }
}

pub(super) fn merge_passive_windows(
    acc: &mut Map<String, Value>,
    samples: [Option<QuotaSample>; 2],
    now: f64,
) {
    for (key, sample) in ["5h", "7d"].into_iter().zip(samples) {
        let Some(sample) = sample else { continue };
        let at = sample.sampled_ms as f64;
        if sample.reset_ms.is_some_and(|ms| ms as f64 <= now)
            || at + window::history_window_ms(key) <= now
            || !quota_oauth::check_reset_window_write(acc, key, None, Some(at), None, false).allowed
        {
            continue;
        }
        window::preserve_quota_observation_times(acc);
        let u = &acc["unified"];
        if header_time(u, key).is_some_and(|t| t >= at) {
            continue;
        }
        let previous = &u["headers"][key];
        let reset = sample
            .reset_ms
            .map(|ms| json!(window::iso(ms as f64)))
            .or_else(|| {
                previous
                    .get("reset")
                    .filter(|r| window::parse_reset_ms(Some(r)) > now)
                    .cloned()
            });
        let reading = json!({
            "utilization": f64::from(sample.used_pct) / 100.0,
            "reset": reset, "status": if sample.used_pct >= 100.0 { "rejected" } else { "allowed" },
        });
        store_header(acc, key, reading, &window::iso(at));
    }
}

/// `statusFromUtil(u)` (account-quota.mjs:3674): the status of a window whose header carried a
/// utilization but no status.
fn status_from_util(raw: f64) -> &'static str {
    let ratio = if raw > 1.5 { raw / 100.0 } else { raw };
    if ratio >= 1.0 {
        "rate_limited"
    } else if ratio >= 0.85 {
        "warning"
    } else {
        "active"
    }
}

fn is_rejected_text(s: &str) -> bool {
    s.eq_ignore_ascii_case("rejected") || s.eq_ignore_ascii_case("rate_limited")
}

fn is_rejected_status(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(is_rejected_text)
}

/// When each source last observed `key`: `(headers, official)`. `7d_oi` has no slot of its own
/// under `headers`; the official probe and Node also keep that window at `unified["7d_oi"]`,
/// which the panel reads first, so its stamp counts as a header observation.
fn window_observed_ms(u: &Value, key: &str) -> (Option<f64>, Option<f64>) {
    let headers = [
        window::parse_timestamp_ms(u["headers"][key].get("sampled_at")),
        window::parse_timestamp_ms(u["quota_observed_at"]["headers"].get(key)),
        (key == "7d_oi")
            .then(|| window::parse_timestamp_ms(u[key].get("sampled_at")))
            .flatten(),
    ];
    let official = [
        window::parse_timestamp_ms(u["official"][key].get("sampled_at")),
        window::parse_timestamp_ms(u["quota_observed_at"]["official"].get(key)),
    ];
    let newest = |v: &[Option<f64>]| v.iter().flatten().copied().reduce(f64::max);
    (newest(&headers), newest(&official))
}

/// A passive sample stamped `at` may replace the stored `key` window: it is newer than the
/// stored official reading, and not older than the stored passive one. Equal passive stamps are
/// allowed because the scheduler's lossy `QuotaSample` of the same response (`merge_passive_windows`)
/// carries the same millisecond; the precise header snapshot must win over it.
fn passive_sample_is_newer(u: &Value, key: &str, at: f64) -> bool {
    let (headers, official) = window_observed_ms(u, key);
    headers.is_none_or(|t| at >= t) && official.is_none_or(|t| at > t)
}

/// A check can use passive data, and a /usage 429 only advances the attempt clock. Keep the
/// three clocks independent. Equal timestamps allow an operator to clear the cooldown.
fn carry_newer_probes(incoming: &mut Map<String, Value>, hot: &Map<String, Value>) {
    let Some(hot) = hot.get("unified").and_then(Value::as_object) else {
        return;
    };
    let u = window::unified_mut(incoming);
    let stamp = |row: &Map<String, Value>, key: &str| {
        window::parse_timestamp_ms(window::at(row.get(key), "at"))
    };
    if stamp(hot, "last_probe_check") > stamp(u, "last_probe_check") {
        u.insert("last_probe_check".into(), hot["last_probe_check"].clone());
    }
    let newer_attempt = window::parse_timestamp_ms(hot.get("usage_probe_attempted_at"))
        > window::parse_timestamp_ms(u.get("usage_probe_attempted_at"));
    if newer_attempt {
        u.insert(
            "usage_probe_attempted_at".into(),
            hot["usage_probe_attempted_at"].clone(),
        );
        if let Some(until) = hot.get("usage_rate_limited_until") {
            u.insert("usage_rate_limited_until".into(), until.clone());
        } else {
            u.shift_remove("usage_rate_limited_until");
        }
    }
    let at = stamp(hot, "last_probe");
    let previous = stamp(u, "last_probe");
    if (at > previous || (at == previous && newer_attempt))
        && let Some(probe) = hot.get("last_probe")
    {
        u.insert("last_probe".into(), probe.clone());
        incoming.insert("last_probe".into(), probe.clone());
    }
}

/// `load`'s merge: copy every quota window `hot` observed strictly after `incoming` did.
fn carry_newer_windows(incoming: &mut Map<String, Value>, hot: &Map<String, Value>) {
    let Some(Value::Object(hot_u)) = hot.get("unified") else {
        return;
    };
    let hot_v = Value::Object(hot_u.clone());
    let stamp = |v: &Value| window::parse_timestamp_ms(v.get("sampled_at"));
    let newer = |h: Option<f64>, i: Option<f64>| h.is_some_and(|h| i.is_none_or(|i| h > i));
    let mut carried_headers = false;
    for key in ["5h", "7d", "7d_oi"] {
        let in_v = incoming.get("unified").cloned().unwrap_or(Value::Null);
        let (hot_h, hot_o) = window_observed_ms(&hot_v, key);
        let (in_h, in_o) = window_observed_ms(&in_v, key);
        // An operator clear drops the sample stamp on purpose; it must win.
        let cleared = in_v["headers"][key]["stale_reason"] == "operator_clear";
        if !cleared && newer(hot_h, in_h) {
            let u = window::unified_mut(incoming);
            if let Some(w) = hot_u.get("headers").and_then(|h| h.get(key)) {
                window::obj_mut(u, "headers").insert(key.into(), w.clone());
            }
            if let Some(t) = hot_v["quota_observed_at"]["headers"].get(key) {
                let times = window::obj_mut(u, "quota_observed_at");
                window::obj_mut(times, "headers").insert(key.into(), t.clone());
            }
            carried_headers = true;
        }
        if newer(hot_o, in_o) {
            let u = window::unified_mut(incoming);
            if let Some(w) = hot_u.get("official").and_then(|o| o.get(key)) {
                window::obj_mut(u, "official").insert(key.into(), w.clone());
            }
            if let Some(t) = hot_v["quota_observed_at"]["official"].get(key) {
                let times = window::obj_mut(u, "quota_observed_at");
                window::obj_mut(times, "official").insert(key.into(), t.clone());
            }
            if key != "7d_oi" {
                if let Some(w) = hot_u.get(key) {
                    u.insert(key.into(), w.clone());
                }
            }
        }
        if key == "7d_oi"
            && let Some(w) = hot_u.get(key)
            && newer(stamp(w), stamp(&in_v[key]))
        {
            window::unified_mut(incoming).insert(key.into(), w.clone());
        }
    }
    if carried_headers {
        let headers = window::obj_mut(window::unified_mut(incoming), "headers");
        let hot_h = &hot_v["headers"];
        if newer(stamp(hot_h), stamp(&Value::Object(headers.clone()))) {
            headers.insert("sampled_at".into(), hot_h["sampled_at"].clone());
        }
        let exhausted = |v: Option<&Value>| window::parse_timestamp_ms(v);
        if newer(
            exhausted(hot_h.get("exhausted_at")),
            exhausted(headers.get("exhausted_at")),
        ) {
            headers.insert("exhausted_at".into(), hot_h["exhausted_at"].clone());
        }
        let rejected = ["5h", "7d"]
            .iter()
            .any(|k| is_rejected_status(headers.get(*k).and_then(|w| w.get("status"))));
        if !rejected && headers.get("exhausted_at").is_some_and(|v| !v.is_null()) {
            headers.insert("exhausted_at".into(), Value::Null);
        }
    }
}

/// The stored reset as ISO when it parses, else the header text verbatim.
fn reset_value(raw: Option<&str>) -> Option<Value> {
    let raw = raw?;
    let ms = window::parse_reset_ms(Some(&json!(raw)));
    Some(if ms.is_finite() {
        json!(window::iso(ms))
    } else {
        json!(raw)
    })
}

/// `ingestHeaders(accountId, headers)` (account-quota.mjs:1093) for one passive Rust dataplane
/// snapshot (#4016) → whether the row changed.
///
/// Each window (5h / 7d / 7d_oi) is written independently and only when the snapshot is newer
/// than every observation the row already holds for that window, from passive headers or the
/// official `/usage` probe. A late or out-of-order delivery is therefore a no-op instead of
/// overwriting a fresher reading; the probe keeps its own `newer_headers` guard
/// (`apply_oauth_usage`) for the opposite order. A response whose request started before a
/// confirmed reset boundary is denied by `checkResetWindowWrite`. Only the passive slots are
/// written (`unified.headers.*`, `unified["7d_oi"]`): `unified.official`, the request counters
/// and the scheduler gate stay untouched.
pub(crate) fn apply_passive_headers(
    acc: &mut Map<String, Value>,
    ev: &gateway_upstream::AnthropicQuotaPersistEvent,
    now: f64,
) -> bool {
    let at_ms = ev.sampled_at_ms as f64;
    let at = window::iso(at_ms);
    let started = Some(ev.request_started_at_ms as f64).filter(|s| *s > 0.0);
    window::preserve_quota_observation_times(acc);
    // Claim / overage carry no stamp of their own: they follow the newest passive sample only.
    let newest_sample = window::parse_timestamp_ms(acc["unified"]["headers"].get("sampled_at"));
    let latest = newest_sample.is_none_or(|t| at_ms >= t);
    let mut wrote = Vec::new();
    let mut any_allowed = false;
    for key in ["5h", "7d", "7d_oi"] {
        let check = quota_oauth::check_reset_window_write(acc, key, None, started, None, false);
        any_allowed |= check.allowed;
        let Some(inc) = ev.window(key) else { continue };
        if !check.allowed
            || !passive_sample_is_newer(&acc["unified"], key, at_ms)
            || (key == "7d_oi" && inc.utilization.is_none() && inc.status.is_none())
        {
            continue;
        }
        let reconcile = check.pending_reset
            && (inc.utilization.is_some() || inc.status.as_deref().is_some_and(is_rejected_text));
        let u = &acc["unified"];
        let stored = if key == "7d_oi" {
            &u[key]
        } else {
            &u["headers"][key]
        };
        let cur = if reconcile
            || window::parse_reset_ms(stored.get("reset")) <= now
            || window::is_lifted_no_reset_reject(Some(stored))
        {
            &Value::Null
        } else {
            stored
        };
        let utilization = inc
            .utilization
            .map(json_num)
            .or_else(|| window::nn(cur.get("utilization")).cloned())
            .unwrap_or(Value::Null);
        let reset = reset_value(inc.reset.as_deref())
            .or_else(|| window::nn(cur.get("reset")).cloned())
            .unwrap_or(Value::Null);
        let status = inc
            .status
            .clone()
            .map(Value::String)
            .or_else(|| inc.utilization.map(|v| json!(status_from_util(v))))
            .or_else(|| window::nn(cur.get("status")).cloned())
            .unwrap_or(Value::Null);
        let mut reading = json!({ "utilization": utilization, "reset": reset, "status": status });
        if let Some(t) = stored.get("rate_limit_type").filter(|v| truthy_v(Some(v))) {
            reading["rate_limit_type"] = t.clone();
        }
        if key == "7d_oi" {
            reading["sampled_at"] = json!(at);
            window::unified_mut(acc).insert(key.into(), reading.clone());
        }
        store_header(acc, key, reading, &at);
        if reconcile {
            let b = window::obj_mut(window::unified_mut(acc), "reset_boundaries")
                .entry(key)
                .or_insert_with(|| json!({}));
            b["reconciled"] = json!(true);
            b["reconciled_at"] = json!(at);
        }
        wrote.push(key);
    }
    let claim = ev.representative_claim.as_deref();
    let mut changed = !wrote.is_empty();
    if any_allowed && latest {
        let u = window::unified_mut(acc);
        for (field, value) in [
            ("representative_claim", claim),
            ("overage_status", ev.overage_status.as_deref()),
        ] {
            if let Some(v) = value
                && u.get(field) != Some(&json!(v))
            {
                u.insert(field.into(), json!(v));
                changed = true;
            }
        }
        if let Some(c) = claim.filter(|c| {
            let c = c.to_ascii_lowercase();
            c.contains("seven_day_overage_included") || c.contains("7d_oi")
        }) && wrote.contains(&"7d_oi")
            && let Some(Value::Object(oi)) = u.get_mut("7d_oi")
        {
            oi.insert("claim".into(), json!(c));
        }
    }
    if !changed {
        return false;
    }
    let u = window::unified_mut(acc);
    u.insert("updated_at".into(), json!(at));
    let headers = window::obj_mut(u, "headers");
    // `settleElapsedHeaderWindows`: a window this snapshot did not read again, whose reset has
    // passed, is stored stale now instead of sitting beside fresher numbers.
    for key in ["5h", "7d"] {
        if wrote.contains(&key) || headers.get(key).is_some_and(|w| w["stale"] == true) {
            continue;
        }
        if let Some(w) = window::wipe_elapsed_window(headers.get(key), now) {
            headers.insert(key.into(), w);
        }
    }
    // `exhausted_at` anchors the panel's no-reset reject hold: refresh it on every rejected
    // reading and clear it once neither 5h nor 7d is rejected any more.
    let rejected = ["5h", "7d"]
        .iter()
        .any(|k| is_rejected_status(headers.get(*k).and_then(|w| w.get("status"))));
    let fresh_reject = ["5h", "7d"].iter().any(|k| {
        wrote.contains(k) && is_rejected_status(headers.get(*k).and_then(|w| w.get("status")))
    });
    if fresh_reject {
        headers.insert("exhausted_at".into(), json!(at));
    } else if !rejected && headers.get("exhausted_at").is_some_and(|v| !v.is_null()) {
        headers.insert("exhausted_at".into(), Value::Null);
    }
    let readings = ["5h", "7d"].map(|key| (key, acc["unified"]["headers"].get(key).cloned()));
    let history = window::roll_window_history(acc.get("window_history"), &readings, now);
    acc.insert("window_history".into(), history);
    true
}

fn apply_oauth_usage(
    acc: &mut Map<String, Value>,
    probe: &Value,
    opts: &OauthIngestOpts,
    wall: f64,
) -> OauthIngestOutcome {
    window::preserve_quota_observation_times(acc);
    let p = |k: &str| probe.get(k);
    let now_ms = window::parse_timestamp_ms(
        opts.now
            .as_ref()
            .filter(|v| !v.is_null())
            .or_else(|| p("now")),
    )
    .unwrap_or(wall);
    merge_passive_windows(acc, opts.samples, now_ms);
    let started_src = opts
        .started_at
        .as_ref()
        .filter(|v| !v.is_null())
        .or_else(|| window::nn(p("started_at")).or_else(|| p("request_started_at")));
    let started_ms = window::parse_timestamp_ms(started_src);
    let probed_ms = window::parse_timestamp_ms(p("probed_at"));
    let gens = opts
        .reset_generations
        .as_ref()
        .filter(|v| !v.is_null())
        .or_else(|| window::nn(p("reset_generations")));
    let c5 = quota_oauth::check_reset_window_write(acc, "5h", gens, started_ms, probed_ms, true);
    let c7 = quota_oauth::check_reset_window_write(acc, "7d", gens, started_ms, probed_ms, true);
    let coi =
        quota_oauth::check_reset_window_write(acc, "7d_oi", gens, started_ms, probed_ms, true);

    let tier = p("account_tier").and_then(Value::as_str).unwrap_or("");
    if p("account_tier_source") == Some(&json!("profile")) && (tier == "pro" || tier == "max") {
        let u = window::unified_mut(acc);
        u.insert("account_tier".into(), json!(tier));
        u.insert("account_tier_source".into(), json!("profile"));
    }

    let now_iso = p("probed_at")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| window::iso(now_ms));

    // A cached result may arrive after another /usage call. A 429 keeps last_probe.at at
    // the last good reading, so order attempts by their own timestamp.
    let u = &acc["unified"];
    let stale_attempt = window::parse_timestamp_ms(u.get("usage_probe_attempted_at"))
        .or_else(|| window::parse_timestamp_ms(u["last_probe"].get("at")))
        .is_some_and(|latest| latest > probed_ms.unwrap_or(now_ms));
    let org_disabled = quota_oauth::is_organization_disabled_usage_result(probe);
    let mut out = OauthIngestOutcome::default();
    if quota_oauth::is_official_usage_rate_limited(probe) && !org_disabled {
        out.rate_limited = true;
        if stale_attempt {
            return out;
        }
        let retry = num(p("retry_after_ms"));
        let backoff = if retry.is_finite() && retry > 0.0 {
            retry.clamp(60_000.0, 30.0 * 60_000.0)
        } else {
            15.0 * 60_000.0
        };
        let u = window::unified_mut(acc);
        u.insert(
            "usage_rate_limited_until".into(),
            json!(window::iso(now_ms + backoff)),
        );
        u.insert("usage_probe_attempted_at".into(), json!(now_iso));
        let prev = first_v(&[
            acc.get("last_probe"),
            window::at(acc.get("unified"), "last_probe"),
        ])
        .filter(|v| truthy_v(Some(v)))
        .cloned()
        .unwrap_or(json!({}));
        let prev_ok = prev.get("ok") == Some(&Value::Bool(true));
        let mut lp = prev.as_object().cloned().unwrap_or_default();
        let at_v = first_v(&[prev.get("at"), prev.get("probed_at")])
            .filter(|v| truthy_v(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!(now_iso));
        lp.insert("at".into(), at_v);
        lp.insert("ok".into(), json!(prev_ok));
        lp.insert(
            "source".into(),
            first_v(&[prev.get("source"), p("source")])
                .filter(|v| truthy_v(Some(v)))
                .cloned()
                .unwrap_or_else(|| json!("official-cc-usage")),
        );
        lp.insert(
            "error".into(),
            if prev_ok {
                Value::Null
            } else {
                window::or_null(prev.get("error"))
            },
        );
        lp.insert("rate_limited".into(), json!(true));
        lp.insert("attempted_at".into(), json!(now_iso));
        acc.insert("last_probe".into(), Value::Object(lp.clone()));
        window::unified_mut(acc).insert("last_probe".into(), Value::Object(lp));
        return out;
    }

    let usage_status = num(p("usage_status"));
    let usage_ok =
        p("ok") == Some(&Value::Bool(true)) || (usage_status > 0.0 && usage_status < 400.0);
    let official = window::at(p("interpretations"), "official").filter(|v| truthy_v(Some(v)));
    let empty = json!({});
    let w5 = first_v(&[window::at(official, "five_hour"), p("five_hour")])
        .filter(|v| truthy_v(Some(v)))
        .unwrap_or(&empty)
        .clone();
    let w7 = first_v(&[window::at(official, "seven_day"), p("seven_day")])
        .filter(|v| truthy_v(Some(v)))
        .unwrap_or(&empty)
        .clone();

    if let Some(son) = p("seven_day_sonnet").filter(|v| truthy_v(Some(v))) {
        window::unified_mut(acc).insert(
            "seven_day_sonnet".into(),
            json!({
                "utilization": window::nn(son.get("utilization")).cloned().unwrap_or(Value::Null),
                "reset": window::or_null(son.get("resets_at")),
                "status": window::or_null(son.get("status")),
            }),
        );
    }
    if let Some(e) = p("extra_usage").filter(|v| truthy_v(Some(v))) {
        if truthy_v(e.get("status")) {
            window::unified_mut(acc).insert("overage_status".into(), e["status"].clone());
        }
        window::unified_mut(acc).insert("extra_usage".into(), e.clone());
    }

    let fable = p("fable").filter(|v| truthy_v(Some(v)));
    let fable_transport = quota_oauth::is_fable_transport_failure(probe);
    if let Some(fb) = fable {
        window::unified_mut(acc).insert("fable_probe_attempted_at".into(), json!(now_iso));
        if !fable_transport {
            let mut next_fb = fb.as_object().cloned().unwrap_or_default();
            if quota_oauth::is_fable_plan_denied(fb) {
                next_fb.insert("plan_denied".into(), json!(true));
            }
            if quota_oauth::is_fable_credits_required_message(fb.get("error")) {
                next_fb.insert(
                    "credits_denied_until".into(),
                    json!(window::iso(now_ms + quota_oauth::FABLE_CREDITS_DENY_MS)),
                );
            }
            window::unified_mut(acc).insert("fable".into(), Value::Object(next_fb));
        }
    }

    let oi = first_v(&[
        p("seven_day_oi"),
        p("seven_day_overage_included"),
        window::at(fable, "seven_day_oi"),
    ])
    .filter(|v| truthy_v(Some(v)))
    .cloned();
    let oi = oi.filter(|v| {
        !fable_transport && !fable.is_some_and(|fb| quota_oauth::is_invented_fable_window(fb, v))
    });

    let active = opts.active_calibration
        && p("ok") == Some(&Value::Bool(true))
        && usage_status == 200.0
        && p("limits_present") == Some(&Value::Bool(true));
    let mut reconciled_windows = Vec::new();
    let mut retained = Vec::new();
    let mut settle_ms = 0.0_f64;
    let latest_activity = [acc.get("last_used"), acc.get("last_used_at")]
        .into_iter()
        .filter_map(window::parse_timestamp_ms)
        .reduce(f64::max);
    let start = started_ms.or(probed_ms).unwrap_or(now_ms);
    for (key, chk, incoming) in [
        ("5h", c5, &w5),
        ("7d", c7, &w7),
        ("7d_oi", coi, oi.as_ref().unwrap_or(&empty)),
    ] {
        if !usage_ok || (!chk.allowed && !active) {
            continue;
        }
        let Some(mut off_obj) = quota_oauth::apply_official_window(incoming) else {
            continue;
        };
        if off_obj["stale"] == true || window::parse_reset_ms(off_obj.get("reset")) <= now_ms {
            continue;
        }
        let u = &acc["unified"];
        let header = &u["headers"][key];
        let sample = header_time(u, key);
        let current = header["utilization"]
            .as_f64()
            .map(|v| if v > 1.5 { v / 100.0 } else { v });
        let reset = window::parse_reset_ms(header.get("reset"));
        let live = !chk.pending_reset
            && current.is_some()
            && header["stale"] != true
            && (!reset.is_finite() || reset > now_ms);
        let Some(used) = off_obj["utilization"].as_f64() else {
            if chk.allowed && !live && !chk.pending_reset {
                write_official_win(acc, key, off_obj, &now_iso);
            }
            continue;
        };
        let last_official = window::parse_timestamp_ms(u["quota_observed_at"]["official"].get(key));
        let recent = sample.into_iter().chain(latest_activity).reduce(f64::max);
        let remaining = recent.map_or(0.0, |t| (300_000.0 - (start - t)).max(0.0));
        // As in Node's extraIsLiveOpen, a fresh official reading can reopen a limited window.
        let live_open =
            live && !window::is_limited(header.get("status"), header.get("utilization"));
        let large_drop = live_open && current.is_some_and(|v| v >= 0.4 && used <= 0.15);
        let reason = if !chk.allowed {
            Some("reset_boundary")
        } else if active && opts.inflight > 0.0 {
            Some("inflight")
        } else if last_official.is_some_and(|t| t > probed_ms.unwrap_or(now_ms))
            || recent.is_some_and(|t| t >= start || t > probed_ms.unwrap_or(now_ms))
        {
            Some("newer_headers")
        } else if live_open && used >= 1.0 && reset > window::parse_reset_ms(off_obj.get("reset")) {
            Some("official_leftover_limit")
        } else if large_drop && remaining > 0.0 && !opts.force_reconcile {
            Some("settle_window")
        } else {
            None
        };
        if let Some(reason) = reason {
            if reason == "settle_window" {
                write_official_win(acc, key, off_obj, &now_iso);
            }
            if active && current != Some(used) {
                let wait = if reason == "settle_window" {
                    remaining
                } else {
                    0.0
                };
                settle_ms = settle_ms.max(wait);
                retained.push(
                    json!({"window":key,"reason":reason,"official_utilization":used,
                    "retained_utilization":current,"official_updated_at":now_iso,
                    "header_sampled_at":sample.map(window::iso),"settle_remaining_ms":wait}),
                );
            }
            continue;
        }
        if live && off_obj["reset"].is_null() {
            off_obj["reset"] = header["reset"].clone();
        }
        let same_reset = header["reset"] == off_obj["reset"];
        write_official_win(acc, key, off_obj.clone(), &now_iso);
        // Background probes can advance a live counter. A decrease in the same
        // window needs explicit calibration or a new reset boundary.
        if !active && live_open && current.is_some_and(|v| v > used) && same_reset {
            continue;
        }
        store_header(acc, key, off_obj, &now_iso);
        if chk.pending_reset {
            let b = window::obj_mut(window::unified_mut(acc), "reset_boundaries")
                .entry(key)
                .or_insert_with(|| json!({}));
            b["reconciled"] = json!(true);
            b["reconciled_at"] = json!(now_iso);
        }
        reconciled_windows.push(key);
    }

    let readings = ["5h", "7d"].map(|key| (key, acc["unified"]["headers"].get(key).cloned()));
    let history = window::roll_window_history(acc.get("window_history"), &readings, now_ms);
    acc.insert("window_history".into(), history);

    // Record `last_probe` and `updated_at`.
    let source = p("source")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("official-cc-usage");
    let err = if usage_ok {
        Value::Null
    } else {
        first_v(&[p("usage_error"), p("error"), p("message")])
            .cloned()
            .unwrap_or(Value::Null)
    };
    let lp = json!({
        "at": now_iso,
        "ok": usage_ok,
        "source": source,
        "error": err,
        "rate_limited": false,
        "attempted_at": now_iso,
    });
    if !stale_attempt {
        acc.insert("last_probe".into(), lp.clone());
        let u = window::unified_mut(acc);
        u.shift_remove("usage_rate_limited_until");
        u.insert("last_probe".into(), lp);
        u.insert("source".into(), json!(source));
        u.insert("usage_probe_attempted_at".into(), json!(now_iso));
        u.insert("updated_at".into(), json!(now_iso));
    }

    out.usage_ok = usage_ok;
    out.calibration = if active {
        json!({
            "active": true,
            "reconciled": retained.is_empty(),
            "can_force_reconcile": !retained.is_empty() && retained.iter().all(|w| w["reason"] == "settle_window"),
            "retained_windows": retained,
            "settle_remaining_ms": settle_ms,
            "force_reconcile": opts.force_reconcile,
            "reconciled_windows": reconciled_windows,
            "inflight": opts.inflight,
            "at": now_iso,
        })
    } else {
        Value::Null
    };
    out
}

// ----------------------------------------------------------------------------- account rows

/// Account-row transforms of Node's `AccountQuota` / `clearVmCooldown`.
pub mod acct {
    use super::{json_num, num};
    use serde_json::{Map, Value, json};

    /// `setMaxRpm(id, n, { override })` / `setMaxRpmForVm` row write.
    pub fn set_max_rpm(acc: &mut Map<String, Value>, n: f64, override_: bool) {
        let v = if n.is_finite() { n } else { 0.0 }.clamp(0.0, 1e6);
        acc.insert("max_rpm".into(), json_num(v));
        acc.insert("rpm_override".into(), json!(i32::from(override_)));
    }

    /// `setMaxConcurrency(id, n, { override })`.
    pub fn set_max_concurrency(acc: &mut Map<String, Value>, n: f64, override_: bool) {
        let v = if n.is_finite() { n } else { 0.0 }.clamp(0.0, 256.0);
        acc.insert("max_concurrency".into(), json_num(v));
        acc.insert("concurrency_override".into(), json!(i32::from(override_)));
    }

    /// `ensure(account)`'s new row (`max_concurrency` / `max_rpm` = the configured defaults).
    pub fn new_row(
        id: &str,
        vm_id: Option<&str>,
        email: Option<&str>,
        default_max: f64,
        default_rpm: f64,
    ) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("account_id".into(), json!(id));
        m.insert("vm_id".into(), json!(vm_id));
        m.insert("email".into(), json!(email));
        m.insert("type".into(), json!("oauth"));
        m.insert("max_concurrency".into(), json_num(default_max));
        m.insert("concurrency_override".into(), json!(0));
        m.insert("max_rpm".into(), json_num(default_rpm));
        m.insert("rpm_override".into(), json!(0));
        for k in ["requests", "tokens_in", "tokens_out"] {
            m.insert(k.into(), json!(0));
        }
        m.insert(
            "unified".into(),
            json!({
                "5h": { "utilization": 0, "reset": null, "status": "active" },
                "7d": { "utilization": 0, "reset": null, "status": "active" },
                "representative_claim": null,
                "overage_status": null,
                "updated_at": null,
            }),
        );
        m.insert("last_blocked".into(), Value::Null);
        m.insert("last_error".into(), Value::Null);
        m
    }

    /// `rebindToVm`'s row change → whether it changed.
    pub fn rebind(acc: &mut Map<String, Value>, vm_id: &str, email: Option<&str>) -> bool {
        let same_vm = acc.get("vm_id").and_then(Value::as_str) == Some(vm_id);
        let same_mail = email.is_none_or(|e| acc.get("email").and_then(Value::as_str) == Some(e));
        if same_vm && same_mail {
            return false;
        }
        acc.insert("vm_id".into(), json!(vm_id));
        if let Some(e) = email {
            acc.insert("email".into(), json!(e));
        }
        true
    }

    /// `releaseStaleHeaderBlock(unified)` (panel-api.mjs:540).
    pub fn release_stale_header_block(unified: &mut Value) -> bool {
        let Some(headers) = unified.get_mut("headers").and_then(Value::as_object_mut) else {
            return false;
        };
        let mut changed = false;
        for key in ["5h", "7d"] {
            let Some(w) = headers.get(key).filter(|w| w.is_object()).cloned() else {
                continue;
            };
            let status = match w.get("status") {
                Some(Value::String(s)) => s.to_lowercase(),
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string().to_lowercase(),
            };
            let util = num(w.get("utilization"));
            let blocked = status == "rejected"
                || status == "rate_limited"
                || (util.is_finite() && util >= 1.0);
            if !blocked {
                continue;
            }
            headers.insert(
                key.into(),
                json!({
                    "utilization": 0,
                    "status": "allowed",
                    "reset": w.get("reset").cloned().unwrap_or(Value::Null),
                    "stale": true,
                    "stale_reason": "operator_clear",
                }),
            );
            changed = true;
        }
        changed
    }

    /// The account half of `clearVmCooldown` for one row: drop the `/usage` 429 flag and release
    /// stale header blocks → `(usage_flag_cleared, headers_refreshed)`; `None` = no `unified`.
    pub fn clear_usage_flags(acc: &mut Map<String, Value>) -> Option<(bool, bool)> {
        let unified = acc.get_mut("unified").filter(|u| u.is_object())?;
        let truthy = |v: Option<&Value>| match v {
            None | Some(Value::Null) | Some(Value::Bool(false)) => false,
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
            _ => true,
        };
        let mut flag = false;
        let limited = truthy(unified.get("usage_rate_limited_until"));
        let probe_limited = truthy(
            unified
                .get("last_probe")
                .and_then(|p| p.get("rate_limited")),
        );
        if limited || probe_limited {
            if let Some(u) = unified.as_object_mut() {
                u.shift_remove("usage_rate_limited_until");
                if probe_limited {
                    if let Some(Value::Object(lp)) = u.get_mut("last_probe") {
                        lp.insert("rate_limited".into(), Value::Bool(false));
                    }
                }
            }
            flag = true;
        }
        let headers = release_stale_header_block(unified);
        Some((flag, headers))
    }

    fn text_of(v: Option<&Value>) -> String {
        match v {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(Value::Bool(false)) => String::new(),
            Some(other) => other.to_string(),
        }
    }

    fn revoke_text(s: &str) -> bool {
        let l = s.to_lowercase();
        [
            "token has been revoked",
            "token_revoked",
            "invalidated oauth token",
            "oauth_revoked",
        ]
        .iter()
        .any(|p| l.contains(p))
    }

    /// `clearGrantRevokeLeftover(accountId)` (account-quota.mjs:2709).
    pub fn clear_grant_revoke_leftover(acc: &mut Map<String, Value>, now_iso: &str) -> bool {
        let truthy = |v: Option<&Value>| match v {
            None | Some(Value::Null) | Some(Value::Bool(false)) => false,
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
            _ => true,
        };
        let mut u = match acc.get("unified") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        let lp = u
            .get("last_probe")
            .filter(|v| truthy(Some(v)))
            .or_else(|| acc.get("last_probe").filter(|v| truthy(Some(v))))
            .cloned();
        let fb = u.get("fable").filter(|v| truthy(Some(v))).cloned();
        let mut changed = false;
        if let Some(lp) = lp {
            let msg = lp
                .get("error")
                .filter(|v| truthy(Some(v)))
                .or_else(|| lp.get("message"));
            if revoke_text(&text_of(msg)) {
                let mut next = lp.as_object().cloned().unwrap_or_default();
                next.insert("ok".into(), Value::Bool(true));
                next.insert("error".into(), Value::Null);
                acc.insert("last_probe".into(), Value::Object(next.clone()));
                u.insert("last_probe".into(), Value::Object(next));
                changed = true;
            }
        }
        if let Some(fb) = fb {
            let err = text_of(fb.get("error").filter(|v| truthy(Some(v))));
            let revoked = revoke_text(&err);
            if truthy(fb.get("banned")) || revoked {
                let mut next = fb.as_object().cloned().unwrap_or_default();
                next.insert("banned".into(), Value::Bool(false));
                next.insert(
                    "plan_denied".into(),
                    Value::Bool(!revoked && truthy(fb.get("plan_denied"))),
                );
                next.insert(
                    "error".into(),
                    if revoked {
                        Value::Null
                    } else {
                        fb.get("error")
                            .filter(|v| truthy(Some(v)))
                            .cloned()
                            .unwrap_or(Value::Null)
                    },
                );
                u.insert("fable".into(), Value::Object(next));
                changed = true;
            }
        }
        if !changed {
            return false;
        }
        acc.insert("unified".into(), Value::Object(u));
        vm2_sched_helpers::dataplane::window::preserve_quota_observation_times(acc);
        if let Some(Value::Object(u)) = acc.get_mut("unified") {
            u.insert("updated_at".into(), json!(now_iso));
        }
        true
    }

    /// `accountQuota.repo.get(id)` → `repo.save({ ...row, email: null, name: id })`.
    pub fn clear_email(acc: &mut Map<String, Value>, id: &str) {
        acc.insert("email".into(), Value::Null);
        acc.insert("name".into(), json!(id));
    }

    /// The account rows `AccountQuota` works on (`this.repo` + its configured defaults).
    pub trait AccountRows {
        fn get(&self, id: &str) -> Option<Map<String, Value>>;
        fn list(&self) -> Vec<Map<String, Value>>;
        fn save(&self, acc: Map<String, Value>);
        fn defaults(&self) -> (f64, f64);
        /// The record of slot `vm_id`.
        fn slot(&self, vm_id: &str) -> Option<Value>;
    }

    /// Seed a new row with the slot's own limits (`0` RPM = unlimited). The plan sync skips a slot
    /// whose policy already has the plan's RPM, so it would never correct another value here.
    /// Only a limit pinned on the row outranks an unpinned slot value: slots of two organizations
    /// used to share the row, so its unpinned RPM may be the other plan's.
    fn copy_slot_limits(row: &mut Map<String, Value>, policy: &Value) {
        let limit = |row: &Map<String, Value>, field: &str, flag: &str, row_flag: &str| {
            let pinned = policy[flag] == true;
            let n = num(policy.get(field).filter(|v| !v.is_null()));
            (n.is_finite() && (pinned || num(row.get(row_flag)) != 1.0)).then_some((n, pinned))
        };
        if let Some((n, pinned)) = limit(
            row,
            "maxConcurrency",
            "concurrencyOverride",
            "concurrency_override",
        ) {
            set_max_concurrency(row, n, pinned);
        }
        if let Some((n, pinned)) = limit(row, "maxRpm", "rpmOverride", "rpm_override") {
            set_max_rpm(row, n, pinned);
        }
    }

    /// `ensure({ account_id, vm_id, email })`. A new organization row starts from the compatible
    /// pre-upgrade row and the policy of the slot that runs this subscription.
    pub fn ensure(
        rows: &dyn AccountRows,
        id: &str,
        vm_id: Option<&str>,
        email: Option<&str>,
    ) -> Map<String, Value> {
        match rows.get(id) {
            Some(mut acc) => {
                if let Some(v) =
                    vm_id.filter(|v| acc.get("vm_id").and_then(Value::as_str) != Some(*v))
                {
                    acc.insert("vm_id".into(), json!(v));
                    rows.save(acc.clone());
                }
                acc
            }
            None => {
                let (max, rpm) = rows.defaults();
                let mut row = new_row(id, vm_id, email, max, rpm);
                if let Some((uuid, org)) = vm2_sched_helpers::claude::scoped_identity(id) {
                    row.insert("org_uuid".into(), json!(org));
                    let vm = vm_id.unwrap_or("");
                    if let Some(mut old) = rows
                        .get(uuid)
                        .filter(|old| vm2_sched_helpers::claude::legacy_matches(old, org, vm))
                    {
                        // Carry the other window through a partial first observation after upgrade.
                        for k in [
                            "unified",
                            "window_history",
                            "last_blocked",
                            "last_cli_rate_limit",
                            "max_concurrency",
                            "concurrency_override",
                            "max_rpm",
                            "rpm_override",
                        ] {
                            if let Some(value) = old.remove(k).filter(|v| !v.is_null()) {
                                row.insert(k.into(), value);
                            }
                        }
                    }
                    // A late write for the slot's previous organization must not take its limits.
                    if let Some(slot) = rows.slot(vm).filter(|slot| {
                        vm2_schedcfg::claude::resolve_account_session_key(slot) == id
                    }) {
                        copy_slot_limits(&mut row, &slot["policy"]);
                    }
                }
                rows.save(row.clone());
                row
            }
        }
    }

    /// The row a limit write edits. `vm_id` only attributes a new organization row: an existing
    /// row keeps its slot binding.
    fn row_to_edit(rows: &dyn AccountRows, id: &str, vm_id: Option<&str>) -> Map<String, Value> {
        rows.get(id).unwrap_or_else(|| {
            let scoped = vm2_sched_helpers::claude::scoped_identity(id).is_some();
            ensure(rows, id, vm_id.filter(|_| scoped), None)
        })
    }

    pub fn set_max_rpm_of(
        rows: &dyn AccountRows,
        id: &str,
        vm_id: Option<&str>,
        n: f64,
        override_: bool,
    ) {
        let mut a = row_to_edit(rows, id, vm_id);
        set_max_rpm(&mut a, n, override_);
        rows.save(a);
    }

    pub fn set_max_concurrency_of(
        rows: &dyn AccountRows,
        id: &str,
        vm_id: Option<&str>,
        n: f64,
        override_: bool,
    ) {
        let mut a = row_to_edit(rows, id, vm_id);
        set_max_concurrency(&mut a, n, override_);
        rows.save(a);
    }

    pub fn set_max_rpm_for_vm(rows: &dyn AccountRows, vm_id: &str, n: f64, override_: bool) {
        let mut hit = false;
        for mut a in rows.list() {
            if a.get("vm_id").and_then(Value::as_str) == Some(vm_id)
                || a.get("account_id").and_then(Value::as_str) == Some(vm_id)
            {
                set_max_rpm(&mut a, n, override_);
                rows.save(a);
                hit = true;
            }
        }
        if !hit {
            set_max_rpm_of(rows, vm_id, None, n, override_);
        }
    }

    pub fn rebind_to_vm(rows: &dyn AccountRows, uuid: &str, vm_id: &str, email: Option<&str>) {
        if uuid.is_empty() || vm_id.is_empty() {
            return;
        }
        let mut acc = ensure(rows, uuid, Some(vm_id), email);
        if rebind(&mut acc, vm_id, email) {
            rows.save(acc);
        }
    }
}

/// `accountQuota` over `AccountQuotaBook` (hot copy) + PG `accounts` + shared `QuotaFlusher`.
pub struct Accounts {
    pub quota: Arc<AccountQuotaBook>,
    pub flusher: QuotaFlusher,
    pub store: vm2_store::Store,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub slots: Arc<vm2_slot::vm_file::VmStore>,
}

impl acct::AccountRows for Accounts {
    fn get(&self, id: &str) -> Option<Map<String, Value>> {
        Accounts::get(self, id)
    }
    fn list(&self) -> Vec<Map<String, Value>> {
        Accounts::list(self)
    }
    fn save(&self, acc: Map<String, Value>) {
        Accounts::save(self, acc);
    }
    fn defaults(&self) -> (f64, f64) {
        (self.default_max(), self.default_rpm())
    }
    fn slot(&self, vm_id: &str) -> Option<Value> {
        self.slots.read(vm_id).ok().flatten().map(|o| val(&o))
    }
}

impl Accounts {
    fn record_map(r: &vm2_store::repos::accounts::AccountRecord) -> Option<Map<String, Value>> {
        match serde_json::to_value(r) {
            Ok(Value::Object(m)) => Some(m),
            _ => None,
        }
    }

    pub fn get(&self, id: &str) -> Option<Map<String, Value>> {
        if id.is_empty() {
            return None;
        }
        if let Some(a) = self.quota.account(id) {
            return Some(a);
        }
        let store = self.store.clone();
        let id = id.to_owned();
        block(async move { store.accounts().get(&id).await })
            .and_then(Result::ok)
            .flatten()
            .as_ref()
            .and_then(Self::record_map)
    }

    pub fn list(&self) -> Vec<Map<String, Value>> {
        let store = self.store.clone();
        let rows = block(async move { store.accounts().list().await })
            .and_then(Result::ok)
            .unwrap_or_default();
        rows.iter()
            .filter_map(|r| {
                self.quota
                    .account(&r.account_id)
                    .or_else(|| Self::record_map(r))
            })
            .collect()
    }

    pub fn save(&self, acc: Map<String, Value>) {
        self.quota
            .install(acc, |stored| self.flusher.account(stored.clone()));
    }

    fn default_max(&self) -> f64 {
        let r = (self.routing)();
        vm2_core::routing::capacity::table(&r)["anthropic_pro"]["max_concurrency"]
            .as_f64()
            .expect("validated concurrency")
    }

    fn default_rpm(&self) -> f64 {
        let r = (self.routing)();
        let n = r
            .get("concurrency")
            .and_then(|c| c.get("default_max_rpm"))
            .filter(|v| !v.is_null())
            .map(|v| num(Some(v)))
            .unwrap_or(0.0);
        if n.is_finite() && n >= 0.0 { n } else { 0.0 }
    }

    pub fn ensure(&self, id: &str, vm_id: Option<&str>, email: Option<&str>) -> Map<String, Value> {
        acct::ensure(self, id, vm_id, email)
    }

    pub fn set_max_rpm_for_vm(&self, vm_id: &str, n: f64, override_: bool) {
        acct::set_max_rpm_for_vm(self, vm_id, n, override_);
    }

    pub fn set_max_rpm(&self, id: &str, vm_id: Option<&str>, n: f64, override_: bool) {
        acct::set_max_rpm_of(self, id, vm_id, n, override_);
    }

    pub fn set_max_concurrency(&self, id: &str, vm_id: Option<&str>, n: f64, override_: bool) {
        acct::set_max_concurrency_of(self, id, vm_id, n, override_);
    }
}

// ----------------------------------------------------------------------------- slot registry

struct PgSlotRegistry {
    store: vm2_store::Store,
}

fn store_to_slot(
    r: vm2_store::repos::slot_identities::SlotIdentity,
) -> vm2_slot::slot_code::SlotIdentity {
    vm2_slot::slot_code::SlotIdentity {
        slot_id: r.slot_id,
        raw_id: r.raw_id,
        provider: r.provider,
        slot_seq: u64::try_from(r.slot_seq).unwrap_or(0),
        slot_code: r.slot_code,
        email: r.email,
        display_name: r.display_name,
        active: r.active,
        created_at: r.created_at,
        updated_at: r.updated_at,
    }
}

impl vm2_slot::slot_code::SlotIdentityRepo for PgSlotRegistry {
    fn get(&self, slot_id: &str) -> Option<vm2_slot::slot_code::SlotIdentity> {
        let st = self.store.clone();
        let id = slot_id.to_owned();
        block(async move { st.slot_identities().get(&id).await })
            .and_then(Result::ok)
            .flatten()
            .map(store_to_slot)
    }
    fn get_by_raw_id(&self, raw_id: &str) -> Option<vm2_slot::slot_code::SlotIdentity> {
        let st = self.store.clone();
        let id = raw_id.to_owned();
        block(async move { st.slot_identities().get_by_raw_id(&id).await })
            .and_then(Result::ok)
            .flatten()
            .map(store_to_slot)
    }
    fn get_by_code(
        &self,
        code: &str,
        active_only: bool,
    ) -> Option<vm2_slot::slot_code::SlotIdentity> {
        let st = self.store.clone();
        let c = code.to_owned();
        block(async move { st.slot_identities().get_by_code(&c, active_only).await })
            .and_then(Result::ok)
            .flatten()
            .map(store_to_slot)
    }
    fn upsert(
        &mut self,
        row: vm2_slot::slot_code::SlotIdentity,
    ) -> vm2_slot::slot_code::SlotIdentity {
        let mut m = Map::new();
        m.insert("slot_id".into(), json!(row.slot_id));
        m.insert("raw_id".into(), json!(row.raw_id));
        m.insert("provider".into(), json!(row.provider));
        m.insert("slot_seq".into(), json!(row.slot_seq));
        m.insert("slot_code".into(), json!(row.slot_code));
        m.insert("email".into(), json!(row.email));
        m.insert("display_name".into(), json!(row.display_name));
        m.insert("active".into(), json!(row.active));
        m.insert("created_at".into(), json!(row.created_at));
        m.insert("updated_at".into(), json!(row.updated_at));
        let st = self.store.clone();
        let saved = block(async move {
            let c = st.slot_identities().upsert(&m, true).await.ok()?;
            let v = c.value().clone();
            c.publish(st.cache().as_ref());
            v
        })
        .flatten();
        saved.map(store_to_slot).unwrap_or(row)
    }
    fn mark_inactive(&mut self, slot_id: &str, now_iso: &str) -> bool {
        let st = self.store.clone();
        let (id, at) = (slot_id.to_owned(), now_iso.to_owned());
        block(async move {
            let c = st
                .slot_identities()
                .mark_inactive(&id, Some(&at))
                .await
                .ok()?;
            let v = *c.value();
            c.publish(st.cache().as_ref());
            Some(v)
        })
        .flatten()
        .unwrap_or(false)
    }
    fn saved_counters(&self) -> [f64; 3] {
        let st = self.store.clone();
        let saved = block(async move {
            st.settings()
                .get(vm2_slot::slot_code::SLOT_CODE_SEQ_SETTING_KEY)
                .await
        })
        .and_then(Result::ok)
        .flatten()
        .unwrap_or(Value::Null);
        let g = |k: &str| {
            let n = num(saved.get(k));
            if n.is_finite() { n } else { 0.0 }
        };
        [g("anthropic"), g("openai"), g("gemini")]
    }
    fn max_seq_by_provider(&self) -> [f64; 3] {
        let st = self.store.clone();
        let m = block(async move { st.slot_identities().max_seq_by_provider().await })
            .and_then(Result::ok)
            .unwrap_or_default();
        let g = |k: &str| m.get(k).copied().unwrap_or(0) as f64;
        [g("anthropic"), g("openai"), g("gemini")]
    }
    fn write_counters(&mut self, counters: [u64; 3]) {
        let st = self.store.clone();
        let v = json!({ "anthropic": counters[0], "openai": counters[1], "gemini": counters[2] });
        let _ = block(async move {
            st.settings()
                .set(vm2_slot::slot_code::SLOT_CODE_SEQ_SETTING_KEY, &v)
                .await
        });
    }
}

static REGISTRY_LOCK: Mutex<()> = Mutex::new(());

/// What one retry of a pending registry release did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetryStep {
    /// The row is inactive now; the release is settled.
    Done,
    /// The slot was activated again (or a newer release took over): nothing to give back.
    Cancelled,
    /// PG still fails; try again later.
    Again,
}

/// Registry rows a rolled-back create could not give back (`mark_inactive` failed, e.g. PG
/// down): slot id → generation of the release. Every step runs under [`REGISTRY_LOCK`].
struct PendingSlotReleases {
    next: AtomicU64,
    pending: Mutex<BTreeMap<String, u64>>,
}

static PENDING_SLOT_RELEASES: PendingSlotReleases = PendingSlotReleases::new();

impl PendingSlotReleases {
    const fn new() -> Self {
        Self {
            next: AtomicU64::new(0),
            pending: Mutex::new(BTreeMap::new()),
        }
    }

    /// Give the row back with `mark`. On failure the release is queued under a new
    /// generation, returned for the retry task. The caller holds [`REGISTRY_LOCK`].
    fn release<E: std::fmt::Display>(
        &self,
        slot_id: &str,
        mark: impl FnOnce(&str) -> Result<(), E>,
    ) -> Option<u64> {
        match mark(slot_id) {
            Ok(()) => {
                self.pending.lock().remove(slot_id);
                None
            }
            Err(err) => {
                eprintln!("[p6r] release_slot mark_inactive failed for {slot_id}: {err}");
                let generation = self.next.fetch_add(1, Ordering::Relaxed) + 1;
                self.pending.lock().insert(slot_id.to_owned(), generation);
                Some(generation)
            }
        }
    }

    /// The slot is active again (`ensure_slot_code`, under [`REGISTRY_LOCK`]): no pending
    /// release may touch it.
    fn cancel(&self, slot_id: &str) {
        self.pending.lock().remove(slot_id);
    }

    #[cfg(test)]
    fn is_pending(&self, slot_id: &str) -> bool {
        self.pending.lock().contains_key(slot_id)
    }

    /// One retry of release `generation`, under [`REGISTRY_LOCK`] like every activation:
    /// cancelled when the slot was activated again (or released anew) since.
    fn retry_step<E: std::fmt::Display>(
        &self,
        slot_id: &str,
        generation: u64,
        mark: impl FnOnce(&str) -> Result<(), E>,
    ) -> RetryStep {
        if self.pending.lock().get(slot_id) != Some(&generation) {
            return RetryStep::Cancelled;
        }
        match mark(slot_id) {
            Ok(()) => {
                self.pending.lock().remove(slot_id);
                RetryStep::Done
            }
            Err(err) => {
                eprintln!("[p6r] release_slot mark_inactive retry failed for {slot_id}: {err}");
                RetryStep::Again
            }
        }
    }
}

/// Run `step` (on the blocking pool: it takes [`REGISTRY_LOCK`]) with exponential backoff
/// (1 s doubling to 60 s) until it is done or cancelled.
async fn retry_with_backoff(step: Arc<dyn Fn() -> RetryStep + Send + Sync>) {
    let mut delay = Duration::from_secs(1);
    loop {
        let s = step.clone();
        match tokio::task::spawn_blocking(move || s()).await {
            Ok(RetryStep::Again) => {}
            Ok(RetryStep::Done | RetryStep::Cancelled) => return,
            Err(err) => {
                eprintln!("[p6r] release_slot retry task failed: {err}");
                return;
            }
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(60));
    }
}

/// `mark_inactive` on the registry row, publishing the cache on success.
fn mark_slot_inactive(store: &vm2_store::Store, slot_id: &str) -> Result<(), String> {
    let (st, id) = (store.clone(), slot_id.to_owned());
    block(async move {
        let c = st.slot_identities().mark_inactive(&id, None).await?;
        c.publish(st.cache().as_ref());
        Ok::<(), vm2_store::StoreError>(())
    })
    .ok_or_else(|| "no multi-thread tokio runtime".to_string())?
    .map_err(|e| e.to_string())
}

pub(super) fn registry_release(
    store: vm2_store::Store,
) -> vm2_hostports::create_env::ReleaseSlotFn {
    Arc::new(move |id, provider| {
        let slot_id = vm2_slot::slot_code::canonical_slot_id(id, provider);
        release_slot_row(&store, &slot_id);
    })
}

/// A delete or rolled-back create gives its registry row back; a PG failure is retried in the
/// background until the row is inactive or the slot is activated again.
fn release_slot_row(store: &vm2_store::Store, slot_id: &str) {
    let _g = REGISTRY_LOCK.lock();
    let Some(generation) =
        PENDING_SLOT_RELEASES.release(slot_id, |id| mark_slot_inactive(store, id))
    else {
        return;
    };
    let Ok(h) = tokio::runtime::Handle::try_current() else {
        eprintln!("[p6r] release_slot retry for {slot_id} not scheduled: no tokio runtime");
        return;
    };
    let (store, slot_id) = (store.clone(), slot_id.to_owned());
    h.spawn(retry_with_backoff(Arc::new(move || {
        let _g = REGISTRY_LOCK.lock();
        PENDING_SLOT_RELEASES.retry_step(&slot_id, generation, |id| mark_slot_inactive(&store, id))
    })));
}

fn ensure_slot_code(
    store: &vm2_store::Store,
    vm_id: &str,
    provider: &str,
    email: Option<&str>,
    display_name: Option<&str>,
    created_at: Option<&str>,
) -> Option<vm2_slot::slot_code::SlotIdentity> {
    let _g = REGISTRY_LOCK.lock();
    // The id is (re)activated: a pending release of an earlier rolled-back create must never
    // mark this row inactive (round 5 P2).
    PENDING_SLOT_RELEASES.cancel(&vm2_slot::slot_code::canonical_slot_id(vm_id, provider));
    let mut repo = PgSlotRegistry {
        store: store.clone(),
    };
    let args = vm2_slot::slot_code::EnsureSlot {
        raw_id: Some(vm_id.to_owned()),
        provider: provider.to_owned(),
        email: email.map(str::to_owned),
        display_name: display_name.map(str::to_owned),
        created_at: created_at.map(str::to_owned),
        ..Default::default()
    };
    // Only HostCreateEnv supplies created_at. Refresh and backfill are partial updates.
    let ensure = if created_at.is_some() {
        vm2_slot::slot_code::ensure_created_slot
    } else {
        vm2_slot::slot_code::ensure_slot
    };
    ensure(&mut repo, &args, &vm2_jscompat::time::now_iso()).ok()
}

// ----------------------------------------------------------------------------- tenant gate

/// The panel's tenant gate sources (`denyIfUserMissesVm` / `denyIfUserMissesProxy`).
pub struct SlotOwnership {
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
    pub proxies: Arc<vm2_panel::handlers::proxies::ProxyService>,
}

#[async_trait]
impl vm2_panel::services::OwnershipResolver for SlotOwnership {
    async fn vm_owner(
        &self,
        vm_id: &str,
    ) -> Result<Option<Option<String>>, vm2_panel::store::StoreError> {
        if !vm2_slot::vm_file::is_valid_vm_id(vm_id) {
            return Ok(None);
        }
        Ok(self
            .vm_store
            .read(vm_id)
            .ok()
            .flatten()
            .map(|o| vm2_panel::handlers::proxy_view::vm_owner(&val(&o))))
    }

    async fn proxy_owner(
        &self,
        proxy_id: &str,
    ) -> Result<Option<Option<String>>, vm2_panel::store::StoreError> {
        let ctl = self.proxies.ctl.lock().await;
        Ok(ctl
            .pool
            .rows()
            .iter()
            .find(|r| r.get("id").map(JsValue::to_js_string).as_deref() == Some(proxy_id))
            .map(
                |r| match vm2_slot::proxy_pool::normalize_owner_id(r.get("owner_user_id")) {
                    JsValue::String(s) => Some(s.to_string()),
                    _ => None,
                },
            ))
    }
}

// ----------------------------------------------------------------------------- package parts

/// Exit rows for package export (`proxyPool.getProxyByIdWithAuth` / `labelOf`).
pub struct PoolProxies(pub Arc<vm2_panel::handlers::proxies::ProxyService>);

impl PoolProxies {
    fn row(&self, proxy_id: &str) -> Option<JsObject> {
        let svc = self.0.clone();
        let id = proxy_id.to_owned();
        block(async move {
            let ctl = svc.ctl.lock().await;
            ctl.pool
                .rows()
                .iter()
                .find(|r| r.get("id").map(JsValue::to_js_string).as_deref() == Some(id.as_str()))
                .cloned()
        })
        .flatten()
    }

    /// Read occupancy and the pool limit under the same lock for create and patch.
    pub(super) fn binding_row(&self, proxy_id: &str) -> Option<Value> {
        use vm2_panel::handlers::proxy_view::{SlotFacts, public_proxy};
        block(async {
            let ctl = self.0.ctl.lock().await;
            let row = ctl.pool.pool.row(proxy_id)?;
            Some(public_proxy(
                row,
                &ctl.pool.config,
                &SlotFacts {
                    vms: &[],
                    nodes: &[],
                },
                None,
            ))
        })?
    }

    fn row_for_vm(&self, vm_id: &str) -> Option<JsObject> {
        self.rows_for_vm(vm_id).into_iter().next()
    }

    fn rows_for_vm(&self, vm_id: &str) -> Vec<JsObject> {
        let svc = self.0.clone();
        let id = vm_id.to_owned();
        block(async move {
            let ctl = svc.ctl.lock().await;
            ctl.pool
                .rows()
                .iter()
                .filter(|r| {
                    r.get("bound_vm_id").map(JsValue::to_js_string).as_deref() == Some(id.as_str())
                        || r.get("bound_vm_ids").is_some_and(|ids| match ids {
                            JsValue::Array(a) => a.iter().any(|x| x.to_js_string() == id),
                            _ => false,
                        })
                })
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
    }

    fn ipv6_enabled(&self) -> bool {
        let svc = self.0.clone();
        block(async move {
            let ctl = svc.ctl.lock().await;
            ctl.pool.config.get("ipv6_enabled") == Some(&JsValue::Bool(true))
        })
        .unwrap_or(false)
    }

    /// Picks the best eligible platform exit proxy for pre-slot account import when the operator
    /// chose "auto-allocate": prefers healthy, enabled, unblocked non-local proxies with spare
    /// binding capacity (least-loaded first), and only falls back to an explicitly enabled local
    /// egress row when no non-local proxy has capacity. Never returns a disabled/dead/blocked row.
    fn auto_import_proxy_row(&self, ipv6: bool) -> Option<JsObject> {
        let svc = self.0.clone();
        block(async move {
            let ctl = svc.ctl.lock().await;
            let limit = vm2_slot::proxy_pool::bind_limit_of(&ctl.pool.config).max(1.0) as usize;
            let mut remote: Vec<(usize, String, JsObject)> = Vec::new();
            let mut local: Vec<(String, JsObject)> = Vec::new();
            for row in ctl.pool.rows() {
                let id = row
                    .get("id")
                    .and_then(JsValue::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned();
                if id.is_empty() {
                    continue;
                }
                // Platform-level auto-selection never borrows a tenant-owned proxy.
                let has_owner = row
                    .get("owner_user_id")
                    .and_then(JsValue::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                if has_owner {
                    continue;
                }
                let rv = JsValue::Object(row.clone());
                if vm2_slot::socks::proxy_blocked_reason(Some(&rv), ipv6).is_some() {
                    continue;
                }
                let is_local = vm2_slot::naming::is_local_egress_proxy(Some(&rv));
                if is_local {
                    if row.get("enabled") != Some(&JsValue::Bool(false)) {
                        local.push((id, row.clone()));
                    }
                    continue;
                }
                let enabled = row.get("enabled").is_some_and(JsValue::truthy);
                let dead = matches!(
                    row.get("status").map(JsValue::to_js_string).as_deref(),
                    Some("dead" | "fail")
                );
                if !enabled || dead {
                    continue;
                }
                let bound_count = match row.get("bound_vm_ids") {
                    Some(JsValue::Array(arr)) => arr.len(),
                    _ => usize::from(row.get("bound_vm_id").is_some_and(JsValue::truthy)),
                };
                if bound_count >= limit {
                    continue;
                }
                remote.push((bound_count, id, row.clone()));
            }
            remote.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            if let Some((_, _, best)) = remote.into_iter().next() {
                return Some(best);
            }
            local.sort_by(|a, b| a.0.cmp(&b.0));
            local.into_iter().next().map(|(_, row)| row)
        })
        .flatten()
    }
}

impl vm2_slot::package::PackageProxies for PoolProxies {
    fn with_auth(&self, proxy_id: &str) -> Option<JsObject> {
        self.row(proxy_id)
            .map(|r| vm2_slot::exit_control::with_auth(&r))
    }
    fn label_of(&self, proxy_id: &str) -> Option<String> {
        self.row(proxy_id).and_then(|r| {
            r.get("label")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
        })
    }
}

struct PackageRest {
    project_root: PathBuf,
    env: vm2_slot::env::SlotEnv,
    store: vm2_store::Store,
    tracker: Arc<vm2_oauth::lifecycle::LifecycleTracker>,
}

impl vm2_slot::package_import::PackageIdentity for PackageRest {
    fn computer_pack(
        &self,
        _id: &str,
        _kernel: &str,
        _timezone: &JsValue,
        _locale: &JsValue,
        _runtime: &str,
        _computer_os: Option<&str>,
        _source: Option<&JsObject>,
    ) -> Result<JsObject, vm2_slot::package_import::PkgError> {
        Err(vm2_slot::package_import::PkgError {
            status: 500,
            code: "computer_create_failed".into(),
            message: "identity source unavailable".into(),
        })
    }
    fn machine_spec(&self, _runtime: &str) -> JsObject {
        JsObject::new()
    }
    fn restore_machine_profile(
        &self,
        _imported: &JsObject,
        _account_uuid: Option<&str>,
        _email: Option<&str>,
        _timezone_hint: Option<&str>,
        _fallback_seed: &str,
    ) -> Option<JsObject> {
        None
    }
    fn project_profile(&self, _profile: &JsObject, fingerprint: &JsObject) -> JsObject {
        fingerprint.clone()
    }
    fn ensure_profile(&self, _vm: &mut JsObject, _a: Option<&str>, _e: Option<&str>) {}
    fn kernel_supports_profile(&self, vm: &JsObject) -> bool {
        kernel_supports_profile(
            &self.project_root,
            &JsValue::Object(vm.clone()),
            &self.env,
            None,
        )
    }
    fn sync_claude_profile(&self, vm: &JsObject, wipe_account_state: bool) {
        sync_claude_profile_json(
            &self.project_root,
            &JsValue::Object(vm.clone()),
            &self.env,
            wipe_account_state,
        );
    }
    fn seed_fresh_home(&self, vm: &JsObject) {
        tracing::warn!(
            vm = %vm.get("id").map(JsValue::to_js_string).unwrap_or_default(),
            "[p6r] seedFreshCliHome is not ported; package import continues without it"
        );
    }
    fn ensure_slot(&self, id: &str, display_name: Option<&str>) -> Option<(String, f64)> {
        ensure_slot_code(&self.store, id, "anthropic", None, display_name, None)
            .map(|r| (r.slot_code, r.slot_seq as f64))
    }
    fn ensure_slot_for_provider(
        &self,
        id: &str,
        provider: &str,
        display_name: Option<&str>,
    ) -> Option<(String, f64)> {
        ensure_slot_code(&self.store, id, provider, None, display_name, None)
            .map(|r| (r.slot_code, r.slot_seq as f64))
    }
    fn lifecycle(&self, event: JsObject) {
        package_lifecycle(&self.tracker, event);
    }
}

fn package_lifecycle(tracker: &Arc<vm2_oauth::lifecycle::LifecycleTracker>, e: JsObject) {
    if e.get("kind").map(JsValue::to_js_string).as_deref() == Some("credential_loaded") {
        let st = |k: &str| e.get(k).filter(|v| v.truthy()).map(JsValue::to_js_string);
        tracker.call(TrackerCall::CredentialLoaded(
            vm2_oauth::lifecycle::CredentialLoaded {
                slot_id: st("slotId").unwrap_or_default(),
                provider: st("provider").unwrap_or_else(|| "anthropic".into()),
                credential_key: st("credentialKey").unwrap_or_default(),
                auth_method: st("authMethod").unwrap_or_else(|| "oauth".into()),
                external_account_id: st("externalAccountId"),
                email: st("email"),
                owner_user_id: st("ownerUserId"),
                load_source: st("loadSource"),
                actor: st("actor"),
                slot_code: st("slotCode"),
                healthy: e.get("isHealthy") != Some(&JsValue::Bool(false)),
            },
        ));
        return;
    }
    vm2_slot::lifecycle::LifecycleSink::record_event(
        &crate::cp_wire::slots::TrackerSink(tracker.clone()),
        e,
    );
}

fn kernel_supports_profile(
    root: &std::path::Path,
    vm: &JsValue,
    env: &vm2_slot::env::SlotEnv,
    health: Option<&Value>,
) -> bool {
    let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
    let home = root.join("vms").join(&id).join("cli-home");
    let manifest = vm2_slot::kernel_config::active_crag_manifest_for_slot(
        &root.to_string_lossy(),
        vm,
        &home.to_string_lossy(),
        env,
        process_arch(),
    );
    let caps = health
        .and_then(|h| h.get("capabilities"))
        .map(from_serde)
        .or_else(|| {
            vm.get("workerStatus")
                .and_then(|w| w.get("capabilities"))
                .cloned()
        });
    let version = health
        .and_then(|h| h.get("crag_version").or_else(|| h.get("version")))
        .map(from_serde);
    vm2_slot::kernel_config::supports_slot_machine_profile_kernel(
        manifest.as_ref(),
        caps.as_ref(),
        version.as_ref(),
    )
}

fn sync_claude_profile_json(
    root: &std::path::Path,
    vm: &JsValue,
    env: &vm2_slot::env::SlotEnv,
    wipe: bool,
) {
    let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
    if id.is_empty() {
        return;
    }
    let home = root.join("vms").join(&id).join("cli-home");
    if wipe {
        for f in [
            home.join(".claude.json"),
            home.join(".claude").join(".claude.json"),
        ] {
            if std::fs::symlink_metadata(&f).is_ok_and(|m| m.is_file()) {
                let _ = std::fs::remove_file(&f);
            }
        }
    }
    let owner = vm2_slot::owner::runtime_file_owner(vm, env);
    let container_home = vm2_slot::kind::slot_home(vm, &vm2_slot::kind::ModeOpts::default(), env);
    if let Err(e) = vm2_slot::kernel_config::sync_slot_claude_profile_json(
        &home.to_string_lossy(),
        vm,
        "/run/kin/work",
        &container_home,
        owner,
        vm2_slot::runfiles::Privilege::current(),
        &vm2_slot::util::SystemClock,
    ) {
        tracing::warn!(vm = %id, error = %e, "[p6r] .claude.json sync failed");
    }
}

fn process_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        _ => "x64",
    }
}

// ----------------------------------------------------------------------------- the runtime

/// Read the proxy geo already recorded in `vm.proxy.geo`, the live proxy pool, or PG `proxies`.
/// Never initiates an active geo probe.
pub async fn lookup_recorded_proxy_geo(
    proxies: &vm2_panel::handlers::proxies::ProxyService,
    store: &vm2_store::Store,
    vm: &Value,
) -> Option<Value> {
    if let Some(px) = vm.get("proxy") {
        if let Some(geo) = vm2_hostports::telemetry::proxy_geo_from_row(px) {
            return Some(geo);
        }
    }
    let vm_id = s(vm, "id");
    let bound = record_proxy_id(vm);
    let node_local_id = vm2_hostports::host::node_id(vm).and_then(|nid| {
        vm2_slot::naming::is_local_egress_proxy(from_serde(vm).get("proxy"))
            .then(|| vm2_slot::naming::local_egress_id_for_node(&nid))
    });
    let target_id = node_local_id.as_deref().unwrap_or(bound.as_str());

    let from_pool = {
        let ctl = proxies.ctl.lock().await;
        let rows = ctl.pool.rows();
        let matched = if !target_id.is_empty() {
            rows.iter()
                .find(|r| r.get("id").map(JsValue::to_js_string).as_deref() == Some(target_id))
                .or_else(|| {
                    (!bound.is_empty() && Some(bound.as_str()) != node_local_id.as_deref()).then(
                        || {
                            rows.iter().find(|r| {
                                r.get("id").map(JsValue::to_js_string).as_deref()
                                    == Some(bound.as_str())
                            })
                        },
                    )?
                })
        } else if !vm_id.is_empty() {
            rows.iter().find(|r| {
                r.get("bound_vm_id").map(JsValue::to_js_string).as_deref() == Some(vm_id.as_str())
                    || r.get("bound_vm_ids").is_some_and(|ids| match ids {
                        JsValue::Array(a) => a.iter().any(|x| x.to_js_string() == vm_id),
                        _ => false,
                    })
            })
        } else {
            None
        };
        matched.and_then(|r| vm2_hostports::telemetry::proxy_geo_from_row(&val(r)))
    };
    if from_pool.is_some() {
        return from_pool;
    }

    let pg_rows = store.proxies().load_all().await.ok()?;
    let matched = if !target_id.is_empty() {
        pg_rows
            .iter()
            .find(|r| r.get("id").and_then(Value::as_str) == Some(target_id))
            .or_else(|| {
                (!bound.is_empty() && Some(bound.as_str()) != node_local_id.as_deref()).then(
                    || {
                        pg_rows
                            .iter()
                            .find(|r| r.get("id").and_then(Value::as_str) == Some(bound.as_str()))
                    },
                )?
            })
    } else if !vm_id.is_empty() {
        pg_rows
            .iter()
            .find(|r| vm2_store::repos::proxies::bound_vm_ids_of(r).contains(&vm_id))
    } else {
        None
    };
    matched.and_then(|r| vm2_hostports::telemetry::proxy_geo_from_row(&Value::Object(r.clone())))
}

/// Receives the node key and reason of a Claude credential observed dead or banned.
pub type ClaudeAuthDeadHook = Arc<dyn Fn(&scheduler_proto::NodeKey, &str) + Send + Sync>;

/// The five P6 / P6b runtimes wired into `SlotsService`.
pub struct P6Runtime {
    update_degraded: DegradedUpdate,
    pub slots: Arc<SlotPlane>,
    pub host: Arc<HostPlane>,
    pub engine: Arc<SchedulerEngine>,
    pub on_resync: ResyncCallback,
    pub store: vm2_store::Store,
    pub accounts: Accounts,
    pub credentials: Arc<HostCredentialsService>,
    pub codex_cred: Arc<GatewaySlotCredRuntime>,
    pub gpt_policy: Arc<GptPolicyCache>,
    p6: vm2_hostports::p6::P6Host,
    proxies_view: PoolProxies,
    package_exit: vm2_hostports::package_exit::ControllerPackageExit,
    package_identity: vm2_slot::identity::source::IdentityPackage,
    package_credentials: GatewayPackageCredentials,
    create_env: Arc<vm2_slot::identity::source::IdentityCreateEnv>,
    /// The Gemini host (`listGeminiEnvs` for `/suppliers`), set once the Gemini panel exists.
    pub gemini_host: OnceLock<Arc<dyn vm2_gemini_admin::host_api::HostApi>>,
    /// The Gemini panel (`POST /api/panel/vms/package` Gemini delegation), set once assembled.
    pub gemini_panel: OnceLock<Arc<vm2_gemini_admin::panel::GeminiPanel>>,
    crs_mock: bool,
    /// OAUTH2: the usage probe, its monitor, and reset cards.
    pub usage: OnceLock<Arc<crate::cp_wire::usage::Usage>>,
    /// The model policy store behind `/test-models` & `/platform-catalog`.
    pub models: OnceLock<Arc<vm2_catalog::PolicyStore>>,
    /// Shared `runVmTestChat` / `count_tokens_loopback` runner bound once `monitors::build` finishes.
    pub test_chat: OnceLock<crate::cp_wire::monitors::Shared>,
    /// Shared `LateMonitors` fallback for `MonitorRuntime` methods if invoked via `SlotOpsRuntime`.
    pub monitors: OnceLock<Arc<crate::cp_wire::monitors::LateMonitors>>,
    /// #4016: coalesced `event: quota` feed, notified on every quota window write.
    pub quota_feed: OnceLock<Arc<crate::cp_wire::quota_feed::QuotaFeed>>,
    /// Shared billing stats cache: invalidated on credential/account switches so slot → account
    /// folding never serves stale account bindings.
    pub billing: OnceLock<Arc<vm2_panel::billing_stats::BillingStats>>,
    /// Shared Claude `/24` subnet cascade hook invoked by both inference `auth_dead` failover and
    /// background OAuth `refresh_revoked` / `organization_disabled` transitions.
    pub claude_auth_dead_hook: OnceLock<ClaudeAuthDeadHook>,
}

/// Inputs of [`P6Runtime::new`].
pub struct P6Inputs {
    pub(crate) update_degraded: DegradedUpdate,
    pub slots: Arc<SlotPlane>,
    pub host: Arc<HostPlane>,
    pub engine: Arc<SchedulerEngine>,
    pub on_resync: ResyncCallback,
    pub store: vm2_store::Store,
    pub quota: Arc<AccountQuotaBook>,
    pub quota_flusher: QuotaFlusher,
    pub credentials: Arc<HostCredentialsService>,
    pub codex_cred: Arc<GatewaySlotCredRuntime>,
    pub gpt_policy: Arc<GptPolicyCache>,
    pub crs_mock: bool,
}

impl P6Runtime {
    /// Announce a quota window write of `account` (bound to `vm_id`) to the panel feed.
    pub fn notify_quota_window(&self, vm_id: &str, account: &str) {
        if let Some(feed) = self.quota_feed.get() {
            feed.update(vm_id, account);
        }
    }

    pub fn new(i: P6Inputs) -> Arc<Self> {
        let host = i.host.clone();
        let p6 = host.p6();
        let afo = host.afo.clone();
        let package_exit = vm2_hostports::package_exit::ControllerPackageExit::new(
            i.slots.proxies.clone(),
            Arc::new(move || afo.get_config()["allow_platform_proxy_fallback"] == json!(true)),
        );
        let rest = Arc::new(PackageRest {
            project_root: host.project_root.clone(),
            env: host.env.clone(),
            store: i.store.clone(),
            tracker: i.slots.tracker.clone(),
        });
        let package_identity = vm2_slot::identity::source::IdentityPackage {
            identity: i.slots.identity.clone(),
            rest,
        };
        let store_e = i.store.clone();
        let store_sync = i.store.clone();
        let store_release = i.store.clone();
        let proxies_c = i.slots.proxies.clone();
        let create_host = Arc::new(vm2_hostports::create_env::HostCreateEnv {
            kvm: host.kvm_probe.clone(),
            routing: host.routing.clone(),
            crag_supported: crate::cp_wire::host::crag_supported(&host.package),
            wrap: host.wrap.clone(),
            package: host.package.clone(),
            ensure_slot: Arc::new(
                move |id: &str, provider: &str, display: Option<&str>, created: &str| {
                    ensure_slot_code(&store_e, id, provider, None, display, Some(created))
                        .map(|r| (r.slot_code, r.slot_seq as f64))
                },
            ),
            sync_slot_name: Some(Arc::new(
                move |id: &str, provider: &str, display_name: &str| {
                    let st = store_sync.clone();
                    let slot_id = vm2_slot::slot_code::canonical_slot_id(id, provider);
                    let mut patch = Map::new();
                    patch.insert("display_name".into(), json!(display_name));
                    let _ = block(async move {
                        if let Ok(c) = st.slot_identities().update_metadata(&slot_id, &patch).await
                        {
                            c.publish(st.cache().as_ref());
                        }
                    });
                },
            )),
            // A rolled-back create gives its registry row back (inactive, code kept for a
            // retry under the same id). Synchronous like `ensure_slot`, before the id is free
            // again, so it can never land on the row a retry has just activated. A PG failure
            // is logged and retried; a later activation of the id cancels that retry.
            release_slot: Some(registry_release(store_release)),
            proxy_row: Arc::new({
                let proxies = PoolProxies(proxies_c.clone());
                move |proxy_id: &str| proxies.binding_row(proxy_id)
            }),
            random: Arc::new(vm2_slot::machine_spec::SystemRandom),
        });
        let create_env = Arc::new(vm2_slot::identity::source::IdentityCreateEnv {
            identity: i.slots.identity.clone(),
            host: create_host,
        });
        let accounts = Accounts {
            quota: i.quota,
            flusher: i.quota_flusher,
            store: i.store.clone(),
            routing: host.routing.clone(),
            slots: i.slots.vm_store.clone(),
        };
        let package_credentials = GatewayPackageCredentials {
            claude: vm2_panel::handlers::slots::fleet::CoordinatorPackageCredentials(
                i.slots.refresh.clone(),
            ),
            codex: i.codex_cred.clone(),
            store: i.store.clone(),
        };
        Arc::new(Self {
            proxies_view: PoolProxies(i.slots.proxies.clone()),
            update_degraded: i.update_degraded,
            package_credentials,
            slots: i.slots,
            host,
            engine: i.engine,
            on_resync: i.on_resync,
            store: i.store,
            accounts,
            credentials: i.credentials,
            codex_cred: i.codex_cred,
            gpt_policy: i.gpt_policy,
            p6,
            package_exit,
            package_identity,
            create_env,
            gemini_host: OnceLock::new(),
            gemini_panel: OnceLock::new(),
            crs_mock: i.crs_mock,
            usage: OnceLock::new(),
            models: OnceLock::new(),
            test_chat: OnceLock::new(),
            monitors: OnceLock::new(),
            quota_feed: OnceLock::new(),
            billing: OnceLock::new(),
            claude_auth_dead_hook: OnceLock::new(),
        })
    }

    pub fn crs_mock_flag(&self) -> bool {
        self.crs_mock
    }

    /// OAUTH2: the usage plane (built on first use over this runtime).
    pub fn usage_plane(self: &Arc<Self>) -> Arc<crate::cp_wire::usage::Usage> {
        self.usage
            .get_or_init(|| crate::cp_wire::usage::Usage::new(self.clone()))
            .clone()
    }

    /// Attach H-20 Official CC execution hooks (`RefreshCoordinator` OAuth ops + `on_stats`
    /// persistence into `AccountQuotaBook` / `vm.json`) onto `HostPlane::exec_deps`.
    pub fn attach_official_cc_hooks(self: &Arc<Self>) {
        let project_root = self.host.project_root.clone();
        let refresh_oauth = self.slots.refresh.clone();
        let refresh_force = self.slots.refresh.clone();
        let project_root_force = project_root.clone();
        let proxies = self.slots.proxies.clone();
        let proxies_force = proxies.clone();
        let rt_stats = Arc::clone(self);
        let _ = self.host.exec_deps.official_cc_hooks.set(
            vm2_hostports::official_cc::OfficialCcHooks {
                oauth_op: Some(Arc::new(
                    move |vm: Value, op: vm2_oauth::worker::WorkerOp, timeout_ms: u64| {
                        let root = project_root.clone();
                        let coord = refresh_oauth.clone();
                        let proxies = proxies.clone();
                        Box::pin(async move {
                            let Some(slot) = crate::cp_wire::refresh_record::oauth_slot_ref(
                                &root, &vm, &proxies,
                            ) else {
                                return vm2_oauth::worker::failure(
                                    "proxy_required",
                                    Some("slot has no exit"),
                                );
                            };
                            coord
                                .run_oauth_op(
                                    &slot,
                                    op,
                                    &vm2_oauth::worker::WorkerCall {
                                        timeout_ms: Some(timeout_ms),
                                        ..Default::default()
                                    },
                                    true,
                                )
                                .await
                        })
                    },
                )),
                force_refresh: Some(Arc::new(move |vm: Value, timeout_ms: u64| {
                    let root = project_root_force.clone();
                    let coord = refresh_force.clone();
                    let proxies = proxies_force.clone();
                    Box::pin(async move {
                        let Some(slot) =
                            crate::cp_wire::refresh_record::oauth_slot_ref(&root, &vm, &proxies)
                        else {
                            return Err("proxy_required: slot has no exit".to_owned());
                        };
                        let outcome = coord
                            .ensure(
                                &slot,
                                &vm2_oauth::refresh::EnsureOptions {
                                    force: true,
                                    timeout_ms: Some(timeout_ms),
                                    ..Default::default()
                                },
                            )
                            .await;
                        if outcome.ok()
                            || outcome.mapped.get("status").and_then(Value::as_u64) == Some(200)
                        {
                            Ok(())
                        } else {
                            let status = outcome
                                .mapped
                                .get("status")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let msg = outcome
                                .mapped
                                .pointer("/error/message")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    format!("worker credential refresh failed ({status})")
                                });
                            Err(msg)
                        }
                    })
                })),
                on_stats: Some(Arc::new(move |vm_id: String, stats: Value| {
                    let rt = Arc::clone(&rt_stats);
                    Box::pin(async move {
                        rt.handle_official_cc_stats(&vm_id, &stats).await;
                    })
                })),
            },
        );
    }

    /// `officialCcStatsHandler(vmId, accountUuid)` (`import-commit.mjs:163-254`).
    async fn handle_official_cc_stats(self: &Arc<Self>, vm_id: &str, stats: &Value) {
        use vm2_oauth::probe_one::ProbeHost as _;
        let usage = self.usage_plane();
        let probe_host = usage.host.as_ref();
        let started_at = now_ms();
        let vm_before = self.record(vm_id);
        let initial_uuid = vm_before
            .as_ref()
            .and_then(|v| v.pointer("/claude/account_uuid"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let initial_account_id = vm_before
            .as_ref()
            .map(vm2_schedcfg::claude::resolve_account_session_key)
            .unwrap_or_else(|| vm_id.to_owned());
        if let Some(vm) = &vm_before
            && !vm2_oauth::probe_one::same_probe_record(vm, vm, stats)
        {
            return;
        }
        let reset_generations = self.accounts.quota.reset_generations(&initial_account_id);

        let sub_profile = stats.get("subscription_profile").filter(|v| v.is_object());
        let saved_subscription = match sub_profile {
            Some(p) => {
                probe_host
                    .persist_subscription_profile(vm_id, p, false)
                    .await
            }
            None => None,
        };

        let has_identity = ["subscription_type", "email", "account_uuid", "org_uuid"]
            .iter()
            .any(|k| vm2_oauth::js::truthy(stats.get(*k)));
        if has_identity {
            let updated_vm = probe_host
                .persist_subscription(vm_id, stats, initial_uuid.as_deref(), None)
                .await;
            if saved_subscription.is_none() {
                let has_both = updated_vm.as_ref().is_some_and(|u| {
                    vm2_oauth::js::truthy(u.pointer("/claude/account_uuid"))
                        && vm2_oauth::js::truthy(u.pointer("/claude/org_uuid"))
                });
                if has_both {
                    if let Some(p) = sub_profile {
                        let _ = probe_host
                            .persist_subscription_profile(vm_id, p, false)
                            .await;
                    }
                }
            }
            let discovered_email = updated_vm
                .as_ref()
                .and_then(|u| u.pointer("/claude/email"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    stats
                        .get("email")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .map(str::to_owned);
            if let Some(email) = discovered_email {
                let target_acc_id = updated_vm
                    .as_ref()
                    .and_then(|u| u.pointer("/claude/account_uuid"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| initial_uuid.clone())
                    .or_else(|| {
                        stats
                            .get("account_uuid")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    });
                if let Some(current) = updated_vm.as_ref().or(vm_before.as_ref()) {
                    let key = vm2_schedcfg::claude::resolve_account_session_key(current);
                    probe_host.rebind_to_vm(&key, vm_id, Some(&email));
                }
                probe_host.sync_slot_metadata(vm_id, &email);
                if let Some(active) = probe_host.lifecycle_summary(vm_id) {
                    let prev_email = active.get("email").and_then(Value::as_str).unwrap_or("");
                    if prev_email != email {
                        probe_host.lifecycle_loaded(
                            vm_id,
                            active.get("credential_key").unwrap_or(&Value::Null),
                            active.get("auth_method").unwrap_or(&Value::Null),
                            target_acc_id.as_deref(),
                            &email,
                        );
                    }
                }
            }
        }

        let mut stats = stats.clone();
        if stats.get("account_tier_source") == Some(&json!("profile")) {
            vm2_oauth::probe_one::adopt_verified_plan(probe_host, vm_id, &mut stats);
        }
        let latest_vm = self.record(vm_id);
        let Some(current) = &latest_vm else { return };
        let account_id = vm2_schedcfg::claude::resolve_account_session_key(current);
        if let Some(before) = &vm_before
            && !vm2_oauth::probe_one::same_probe_record(current, before, &stats)
        {
            return;
        }

        let has_windows = ["five_hour", "seven_day", "seven_day_oi", "extra_usage"]
            .iter()
            .any(|k| vm2_oauth::js::truthy(stats.get(*k)));
        if has_windows {
            let mut ingest_doc = stats.as_object().cloned().unwrap_or_default();
            ingest_doc.insert("usage_status".into(), json!(200));
            ingest_doc.insert("ok".into(), Value::Bool(true));
            if self.accounts.quota.account(&account_id).is_none() {
                let email = latest_vm
                    .as_ref()
                    .and_then(|v| v.pointer("/claude/email"))
                    .and_then(Value::as_str);
                let row = self.accounts.ensure(&account_id, Some(vm_id), email);
                self.accounts.quota.load(row);
            }
            let opts = OauthIngestOpts {
                started_at: Some(json!(started_at)),
                reset_generations: (account_id == initial_account_id).then_some(reset_generations),
                ..Default::default()
            }
            .with_activity(&self.engine, vm_id, &account_id);
            let saved = self.accounts.quota.ingest_oauth_usage(
                &account_id,
                &Value::Object(ingest_doc),
                &opts,
                now_ms() as f64,
            );
            if let Some((acc, _)) = &saved {
                // The kernel's official-CC usage stats are persisted: surface a hard
                // rejected/100% official reading to the scheduler quota gate (wrap slots
                // never flow passive rate-limit headers back on this path). The account
                // row carries the authoritative `vm_id` binding for the node key.
                crate::cp_wire::usage::push_official_quota_admission(&self.engine, Some(acc));
                self.notify_quota_window(vm_id, &account_id);
            }
        }

        let tier = stats
            .get("account_tier")
            .and_then(Value::as_str)
            .unwrap_or("");
        let limits_present = stats.get("limits_present") == Some(&Value::Bool(true));
        let tier_src = stats
            .get("account_tier_source")
            .and_then(Value::as_str)
            .unwrap_or("");
        if matches!(tier, "pro" | "max") && (limits_present || tier_src == "profile") {
            let source = if tier_src == "profile" {
                "profile"
            } else {
                "usage"
            };
            if self.accounts.quota.account(&account_id).is_none() {
                let email = latest_vm
                    .as_ref()
                    .and_then(|v| v.pointer("/claude/email"))
                    .and_then(Value::as_str);
                let row = self.accounts.ensure(&account_id, Some(vm_id), email);
                self.accounts.quota.load(row);
            }
            let accepted = if source == "profile" {
                vm2_oauth::probe_one::apply_profile_tier(probe_host, vm_id, &account_id, tier).await
            } else {
                probe_host.set_account_tier(&account_id, tier, source);
                probe_host.persist_account_tier(vm_id, tier, source).await;
                true
            };
            if accepted && let Some(vm_now) = self.record(vm_id) {
                let _ = probe_host.sync_tier_concurrency(&vm_now, vm_id, tier);
            }
        } else {
            let confirmed = self.record(vm_id).is_some_and(|v| {
                let t = v
                    .pointer("/claude/account_tier")
                    .or_else(|| v.get("account_tier"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                matches!(t, "pro" | "max")
            });
            if !confirmed {
                usage.probe_now(vm_id, "official_cc_tier_unconfirmed");
            }
        }
        (self.on_resync)("official_cc_stats");
    }

    /// Codex-aware scheduler node key (`codex_vm:<id>` for Codex slots, `claude_vm:<id>` otherwise).
    pub fn slot_provider(&self, vm_id: &str) -> &'static str {
        let is_codex = self
            .slots
            .vm_store
            .read(vm_id)
            .ok()
            .flatten()
            .is_some_and(|vm| vm2_slot::kind::is_codex_vm(&JsValue::Object(vm)));
        if is_codex { "openai" } else { "anthropic" }
    }

    pub fn node_key(&self, vm_id: &str) -> String {
        if self.slot_provider(vm_id) == "openai" {
            format!("codex_vm:{vm_id}")
        } else {
            format!("claude_vm:{vm_id}")
        }
    }

    pub async fn apply_tier_limits(&self, vm_id: &str, conc: Option<f64>, rpm: Option<f64>) {
        let lc = self.slots.lifecycle.clone();
        let id = vm_id.to_owned();
        let _ = lc
            .exec
            .run(vm_id, {
                let lc = lc.clone();
                move || async move {
                    let _ = lc.deps.store.patch(&id, |r| {
                        let mut pol = r
                            .get("policy")
                            .and_then(JsValue::as_object)
                            .cloned()
                            .unwrap_or_default();
                        if let Some(n) = conc {
                            pol.set("maxConcurrency", n);
                            pol.set("concurrencyOverride", false);
                        }
                        if let Some(n) = rpm {
                            pol.set("maxRpm", n);
                            pol.set("rpmOverride", false);
                        }
                        r.set("policy", JsValue::Object(pol));
                        vm2_slot::vm_file::Patch::Mutated
                    });
                }
            })
            .await;
        if let Some(vm) = self.record(vm_id) {
            let account = vm2_schedcfg::claude::resolve_account_session_key(&vm);
            if let Some(n) = conc {
                self.accounts
                    .set_max_concurrency(&account, Some(vm_id), n, false);
            }
            if let Some(n) = rpm {
                self.accounts.set_max_rpm(&account, Some(vm_id), n, false);
            }
        }
        (self.on_resync)("tier_limits");
    }

    /// `usageProbeActive(vm, account)`: served within 5 h, or still holding a sticky.
    pub fn usage_active(&self, vm_id: &str, account_id: &str) -> bool {
        const ACTIVE_WINDOW_MS: f64 = 5.0 * 3_600_000.0;
        let now = now_ms() as f64;
        let recent = self
            .accounts
            .quota
            .last_used_ms(account_id)
            .is_some_and(|l| l > 0.0 && now - l < ACTIVE_WINDOW_MS);
        if recent {
            return true;
        }
        self.sticky_active(&self.node_key(vm_id))
    }

    /// `usageProbeActive` Codex branch: `hasLiveStickyForNode('codex_vm:<id>')`.
    pub fn codex_sticky_active(&self, vm_id: &str) -> bool {
        self.sticky_active(&format!("codex_vm:{vm_id}"))
    }

    fn sticky_active(&self, node_key: &str) -> bool {
        match serde_json::from_value::<scheduler_proto::StickyQuery>(
            json!({ "node_key": node_key, "limit": 1 }),
        ) {
            Ok(q) => self.engine.query_sticky(&q).total > 0,
            Err(_) => false,
        }
    }

    /// Attach the five runtimes onto `SlotsService`.
    pub fn attach(self: &Arc<Self>, svc: &mut vm2_panel::handlers::slots::SlotsService) {
        svc.sched_runtime = Some(self.clone());
        svc.fleet_runtime = Some(self.clone());
        svc.ops_runtime = Some(self.clone());
        svc.create_runtime = Some(self.clone());
        svc.cred_runtime = Some(self.clone());
        svc.oauth = Some(self.slots.refresh.clone());
    }

    async fn client_sync(&self, vm: &Value) -> Value {
        crate::cp_wire::console::reconcile_slot_client_credentials(
            &self.host,
            &self.slots.proxies,
            self.slots.refresh.clone(),
            Some(&self.slots.runtime),
            vm,
            false,
        )
        .await
    }

    fn routing_now(&self) -> Value {
        (self.host.routing)()
    }

    fn project_root(&self) -> &std::path::Path {
        &self.host.project_root
    }

    fn record(&self, id: &str) -> Option<Value> {
        self.slots.vm_store.read(id).ok().flatten().map(|o| val(&o))
    }

    fn engine_unrest_with(&self, vm_id: &str, clear_ban: bool) -> usize {
        let key = self.node_key(vm_id);
        self.engine
            .unrest(UnrestRequest {
                node_key: NodeKey::from(key.as_str()),
                model_scope: None,
                permanent_only: false,
                clear_ban,
                credential_replaced: false,
            })
            .cleared_cooldowns
    }

    fn engine_unrest(&self, vm_id: &str) -> usize {
        self.engine_unrest_with(vm_id, false)
    }

    /// Undoes an automatic stop of this slot. `account_key` is the `accounts.id` of the account just
    /// imported.
    async fn undo_auto_stop(&self, vm_id: &str, account_key: Option<&str>) {
        let key = self.node_key(vm_id);
        let node_type = key.split(':').next().unwrap_or_default();
        let done = self
            .store
            .remediation()
            .finish_manual_enable(node_type, vm_id, account_key)
            .await;
        match done {
            Ok(c) => {
                if c.publish(self.store.cache().as_ref()) {
                    // A held ban is never refreshed by later evidence, so it has to go too.
                    self.engine_unrest_with(vm_id, true);
                    (self.on_resync)("manual_enable");
                }
            }
            Err(e) => tracing::warn!(vm_id, error = %e, "manual enable was not recorded"),
        }
    }

    fn engine_delete_sticky(&self, vm_id: &str) {
        if let Ok(q) = serde_json::from_value::<scheduler_proto::StickyQuery>(
            json!({ "node_key": self.node_key(vm_id) }),
        ) {
            let _ = self.engine.delete_sticky(&q);
        }
    }

    fn users_pool(&self) -> crate::cp_wire::panel::ShopPgUsers {
        crate::cp_wire::panel::ShopPgUsers(
            self.store
                .db()
                .pool(vm2_store::pool::PoolRole::Write)
                .clone(),
        )
    }

    fn vm_create_quota(&self, id: &str) -> Option<f64> {
        let st = self.store.clone();
        let id = id.to_owned();
        block(async move { st.users().get_by_id(&id).await })
            .and_then(Result::ok)
            .flatten()
            .map(|u| u.vm_create_quota as f64)
    }

    fn is_custom_kvm(&self, vm: &Value) -> bool {
        let js = from_serde(vm);
        vm2_hostports::host::node_id(vm).is_none()
            && vm2_slot::kind::is_kvm_runtime(&js)
            && vm2_slot::kind::is_custom_kvm_mode(
                &js,
                &vm2_slot::kind::ModeOpts::default(),
                &self.host.env,
            )
    }

    fn slot_dir(&self, id: &str) -> PathBuf {
        self.project_root().join("vms").join(id)
    }

    fn ensure_slot_value(
        &self,
        vm_id: &str,
        email: Option<&str>,
        display: Option<&str>,
    ) -> Option<Value> {
        let provider = self.slot_provider(vm_id);
        ensure_slot_code(&self.store, vm_id, provider, email, display, None).map(|r| {
            json!({
                "slot_id": r.slot_id, "raw_id": r.raw_id, "provider": r.provider,
                "slot_seq": r.slot_seq, "slot_code": r.slot_code, "email": r.email,
                "display_name": r.display_name, "active": r.active,
                "created_at": r.created_at, "updated_at": r.updated_at,
            })
        })
    }

    fn official_cc(&self, vm_id: &str, manual: bool, incoming: JsObject) -> Value {
        let (exec, config) = self.host.installer.official_cc();
        let req = vm2_slot::official_cc::BootstrapReq {
            vm_id: vm_id.to_owned(),
            force: true,
            manual,
            config: vm2_slot::official_cc::normalize_config(Some(&from_serde(&config))),
            incoming,
        };
        match self.slots.lifecycle.schedule_official_cc(
            &req,
            exec.as_ref(),
            &self.host.official_cc_jobs,
        ) {
            vm2_slot::official_cc::Scheduled::Yes => {
                let lc = self.slots.lifecycle.clone();
                let jobs = self.host.official_cc_jobs.clone();
                tokio::spawn(async move {
                    lc.run_official_cc_bootstrap(&req, exec.as_ref(), &jobs)
                        .await;
                });
                json!({ "scheduled": true, "vmId": vm_id })
            }
            vm2_slot::official_cc::Scheduled::No { reason, error } => {
                let mut o = json!({ "scheduled": false, "reason": reason });
                if let Some(e) = error {
                    o["error"] = Value::String(e);
                }
                o
            }
        }
    }

    fn resolve_import_proxy(
        &self,
        vm: &Value,
        override_url: Option<&str>,
    ) -> Result<String, String> {
        let px = vm.get("proxy").filter(|p| p.is_object());
        let id = px
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                vm.get("proxy_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
        let vm_id = s(vm, "id");
        let hit = id.and_then(|i| self.proxies_view.row(i)).or_else(|| {
            (!vm_id.is_empty())
                .then(|| self.proxies_view.row_for_vm(&vm_id))
                .flatten()
        });
        let ipv6 = self.proxies_view.ipv6_enabled();
        let probe_src = match override_url {
            Some(u) => from_serde(&json!({ "url": u })),
            None => hit
                .as_ref()
                .map(|h| JsValue::Object(h.clone()))
                .or_else(|| px.map(from_serde))
                .unwrap_or(JsValue::Null),
        };
        if let Some(r) = vm2_slot::socks::proxy_blocked_reason(Some(&probe_src), ipv6) {
            return Err(r.to_owned());
        }
        if let Some(h) = &hit {
            let hv = JsValue::Object(h.clone());
            let unavailable = if vm2_slot::naming::is_local_egress_proxy(Some(&hv)) {
                h.get("enabled") == Some(&JsValue::Bool(false))
            } else {
                !h.get("enabled").is_some_and(JsValue::truthy)
                    || matches!(
                        h.get("status").map(JsValue::to_js_string).as_deref(),
                        Some("dead" | "fail")
                    )
            };
            if unavailable {
                return Err("proxy_unavailable".into());
            }
        }
        if let Some(u) = override_url {
            return vm2_slot::socks::bound_proxy_url(Some(&from_serde(&json!({ "url": u }))), ipv6)
                .map_err(|_| "proxy_unavailable".to_owned());
        }
        let allocated = (!vm_id.is_empty())
            .then(|| self.proxies_view.row_for_vm(&vm_id))
            .flatten();
        let local = |v: Option<&JsValue>| vm2_slot::naming::is_local_egress_proxy(v);
        if local(hit.as_ref().map(|h| JsValue::Object(h.clone())).as_ref())
            || local(
                allocated
                    .as_ref()
                    .map(|h| JsValue::Object(h.clone()))
                    .as_ref(),
            )
            || local(px.map(from_serde).as_ref())
        {
            return super::refresh_record::local_egress_url(vm).map_err(str::to_owned);
        }
        if let Some(a) = &allocated {
            let url = vm2_slot::exit_control::with_auth(a)
                .get("url")
                .map(JsValue::to_js_string)
                .unwrap_or_default();
            if !url.is_empty() {
                let lower = url.to_ascii_lowercase();
                return Ok(if lower.starts_with("socks5://") {
                    format!("socks5h://{}", &url["socks5://".len()..])
                } else {
                    url
                });
            }
        }
        if let Some(p) = px {
            if let Ok(u) = vm2_slot::socks::bound_proxy_url(Some(&from_serde(p)), ipv6) {
                if !u.is_empty() {
                    return Ok(u);
                }
            }
        }
        Err("proxy_required".into())
    }
}

// ----------------------------------------------------------------------------- sched

pub(crate) async fn recover_degraded_slot(
    store: &vm2_store::Store,
    vm_id: &str,
    update: &DegradedUpdate,
) -> Result<bool, http::StatusCode> {
    let plugins = store.plugins();
    let previous = match plugins
        .get_slot_state(vm2_monitors::openai_degraded::PLUGIN_ID, vm_id)
        .await
    {
        Ok(Some(record)) => record,
        Ok(None) => return Ok(false),
        Err(e) if matches!(e.sqlstate(), Some("42P01" | "42703")) => return Ok(false),
        Err(_) => return Err(http::StatusCode::INTERNAL_SERVER_ERROR),
    };
    let legacy_unknown_manual = previous.status == "unknown"
        && previous.detection_source.as_deref() == Some("manual_recover");
    if !previous.restricted
        && previous.consecutive_degraded == 0
        && previous.status != "degraded"
        && !legacy_unknown_manual
    {
        return Ok(false);
    }
    // The VM route already holds the slot lifecycle lock. Use the plugin's conditional
    // write so a newer observation wins without taking the monitor lock in reverse order.
    let mut record = previous.clone();
    vm2_monitors::openai_degraded::apply_manual_recovery(&mut record, store.now_iso());
    let committed = plugins
        .save_probe_state(&record, Some(&previous))
        .await
        .map_err(|e| match e.code() {
            Some("stale_plugin_probe") => http::StatusCode::CONFLICT,
            _ => http::StatusCode::INTERNAL_SERVER_ERROR,
        })?;
    update(&record);
    committed.publish(store.cache().as_ref());
    Ok(true)
}

#[async_trait]
impl SlotSchedRuntime for P6Runtime {
    fn owns_codex(&self, vm: &Value) -> bool {
        self.engine
            .config_snapshot()
            .codex_grant(&format!("codex_vm:{}", s(vm, "id")))
            == Some(vm2_schedcfg::codex::quota_grant(vm))
    }

    async fn lock_codex_schedule(&self, id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.codex_cred.lock_grant(id).await
    }

    fn unrest_codex(&self, vm: &Value, clear_ban: bool) -> bool {
        let result = self.engine.unrest_for_grant(
            UnrestRequest {
                node_key: format!("codex_vm:{}", s(vm, "id")).into(),
                model_scope: None,
                permanent_only: false,
                clear_ban,
                credential_replaced: false,
            },
            &vm2_schedcfg::codex::quota_grant(vm),
        );
        if result.ok {
            (self.on_resync)("slot_unrest");
        }
        result.ok
    }

    async fn unrest_node(&self, vm_id: &str) {
        self.engine_unrest(vm_id);
        (self.on_resync)("slot_unrest");
    }

    async fn unrest_node_with_options(&self, vm_id: &str, clear_ban: bool) {
        self.engine_unrest_with(vm_id, clear_ban);
        (self.on_resync)("slot_unrest");
    }

    async fn manual_enabled(&self, vm_id: &str) {
        self.undo_auto_stop(vm_id, None).await;
    }

    fn notify_capacity(&self, _key: &str) {
        (self.on_resync)("notify_capacity");
    }

    async fn wait_drained(&self, ids: &[String]) -> (bool, f64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        loop {
            let inflight: u32 = ids
                .iter()
                .map(|id| self.engine.node_inflight(&self.node_key(id)))
                .sum();
            if inflight == 0 {
                return (true, 0.0);
            }
            if tokio::time::Instant::now() >= deadline {
                return (false, f64::from(inflight));
            }
            tokio::time::sleep(Duration::from_millis(DRAIN_POLL_MS)).await;
        }
    }

    async fn clear_account_cooldowns(
        &self,
        vm: &Value,
        keys: &[String],
    ) -> Result<(u32, u32, u32), http::StatusCode> {
        let vm_id = s(vm, "id");
        let (mut rc, mut uf, mut hr) = (0u32, 0u32, 0u32);
        let codex = vm2_schedcfg::codex::is_codex_vm(vm);
        if codex {
            let grant = vm2_schedcfg::codex::quota_grant(vm);
            if self
                .engine
                .config_snapshot()
                .codex_grant(&format!("codex_vm:{vm_id}"))
                .as_ref()
                != Some(&grant)
            {
                return Err(http::StatusCode::CONFLICT);
            }
            let c = self
                .store
                .codex_slot_runtime()
                .clear_cooldown_for_grant(&vm_id, &grant)
                .await
                .map_err(|_| http::StatusCode::INTERNAL_SERVER_ERROR)?
                .ok_or(http::StatusCode::CONFLICT)?;
            rc += u32::from(*c.value());
            c.publish(self.store.cache().as_ref());
        }
        for key in keys {
            let cleared = self
                .store
                .account_runtime()
                .clear_account_cooldown(key, Some(&vm_id))
                .await;
            if let Ok(c) = cleared {
                if *c.value() {
                    rc += 1;
                }
                c.publish(self.store.cache().as_ref());
            }
            if let Some(mut acc) = self.accounts.get(key) {
                if let Some((flag, headers)) = acct::clear_usage_flags(&mut acc) {
                    uf += u32::from(flag);
                    hr += u32::from(headers);
                    if flag || headers {
                        self.accounts.save(acc);
                    }
                }
            }
        }
        if codex && recover_degraded_slot(&self.store, &vm_id, &self.update_degraded).await? {
            rc += 1;
        }
        self.engine_delete_sticky(&vm_id);
        if !codex {
            self.engine_unrest(&vm_id);
        }
        Ok((rc, uf, hr))
    }

    fn user_exists(&self, id: &str) -> bool {
        self.users_pool().exists_by_id(id)
    }

    fn allow_external_owner_ids(&self) -> bool {
        self.p6.allow_external_owner_ids()
    }

    fn supplier_tag(&self, vm_id: &str) -> Option<Value> {
        self.p6.supplier_tag(vm_id)
    }

    fn active_changed(&self, vm_id: Option<&str>) {
        if let Some(id) = vm_id {
            if let Some(vm) = self.record(id) {
                let acc = vm2_schedcfg::claude::resolve_account_session_key(&vm);
                let email = vm
                    .get("claude")
                    .and_then(|c| c.get("email"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.accounts.ensure(&acc, Some(id), email.as_deref());
            }
        }
        (self.on_resync)("active_vm");
    }

    fn lifecycle_event(&self, kind: &str, event: Value) {
        let sink = crate::cp_wire::slots::TrackerSink(self.slots.tracker.clone());
        let o = obj(&event);
        match kind {
            "credential_state_change" => {
                vm2_slot::lifecycle::LifecycleSink::credential_state_change(&sink, o)
            }
            "credential_ended" => vm2_slot::lifecycle::LifecycleSink::credential_ended(&sink, o),
            _ => vm2_slot::lifecycle::LifecycleSink::record_event(&sink, o),
        }
    }
}

/// The package commit's credential writer: Claude through the refresh coordinator (SAFEFIX
/// M3), Codex through the shared Codex kernel (ABI 2 single writer of
/// `codex-credentials.json`, Node `writeCodexPackageCredential`).
struct GatewayPackageCredentials {
    claude: vm2_panel::handlers::slots::fleet::CoordinatorPackageCredentials,
    codex: Arc<GatewaySlotCredRuntime>,
    store: vm2_store::Store,
}

impl vm2_slot::package_import::PackageCredentials for GatewayPackageCredentials {
    fn lock_codex(
        &self,
        id: &str,
    ) -> Result<Option<Box<dyn Send>>, vm2_slot::package_import::PkgError> {
        let handle = package_runtime()?;
        Ok(
            tokio::task::block_in_place(|| handle.block_on(self.codex.lock_grant(id)))
                .map(|guard| Box::new(guard) as Box<dyn Send>),
        )
    }

    fn with_codex_replacement(
        &self,
        id: &str,
        record: &JsObject,
        apply: &mut dyn FnMut(f64) -> Result<CommittedPackage, PkgError>,
    ) -> Result<CommittedPackage, PkgError> {
        use vm2_store::repos::codex_slot_runtime::CodexReplacement;
        let handle = package_runtime()?;
        let candidate = vm2_slot::package_import::next_codex_version(record);
        let failed = |_| vm2_slot::package_import::PkgError {
            status: 503,
            code: "codex_grant_failed".into(),
            message: "读取槽位授权代次失败".into(),
        };
        let mut conn = tokio::task::block_in_place(|| handle.block_on(self.store.db().write()))
            .map_err(failed)?;
        let pending = tokio::task::block_in_place(|| {
            handle.block_on(CodexReplacement::begin(&mut conn, id, candidate))
        })
        .map_err(failed)?;
        let saved = apply(pending.version())?;
        let vm = to_serde(&JsValue::Object(saved.vm.clone()));
        let result = tokio::task::block_in_place(|| {
            handle.block_on(pending.commit(&vm2_schedcfg::codex::quota_grant(&vm)))
        });
        if !handle_codex_runtime_delete_after_import(id, result, self.store.cache().as_ref()) {
            return Err(vm2_slot::package_import::PkgError {
                status: 503,
                code: "codex_grant_failed".into(),
                message: "提交槽位授权失败".into(),
            });
        }
        Ok(saved)
    }

    fn write(
        &self,
        vm_id: &str,
        home: &std::path::Path,
        credential: &Value,
        opts: &vm2_oauth::credfile::WriteOptions,
        refuse_if_newer: bool,
    ) -> Result<Option<PathBuf>, vm2_oauth::mode::CodedError> {
        self.claude
            .write(vm_id, home, credential, opts, refuse_if_newer)
    }

    fn write_codex(
        &self,
        vm_id: &str,
        vm: &JsObject,
        account: &JsObject,
    ) -> Result<bool, vm2_slot::package_import::PkgError> {
        let pkg_err =
            |status: u16, code: &str, message: String| vm2_slot::package_import::PkgError {
                status: if (400..600).contains(&status) {
                    status
                } else {
                    502
                },
                code: code.to_owned(),
                message,
            };
        let vm_val = to_serde(&JsValue::Object(vm.clone()));
        let mut account = match to_serde(&JsValue::Object(account.clone())) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        // `writeCodexPackageCredential` hands the kernel the enriched account.
        crate::cp_routes::vm_codex::enrich_codex_account_identity(&mut account);
        let routing = self.codex.routing.current();
        let fut = self
            .codex
            .codex_supervisor
            .import_package_credential(&vm_val, &routing, &account);
        // The commit is synchronous on the slot queue; the kernel call needs the gateway's
        // multi-thread runtime (it may start the shared daemon, which must outlive this call).
        let h = package_runtime()?;
        let out = tokio::task::block_in_place(|| h.block_on(fut));
        let written = out.map_err(|e| {
            tracing::error!(vm_id = %vm_id, error = %e, "codex package credential import through the shared kernel failed");
            pkg_err(e.status, &e.code, e.message)
        })?;
        Ok(written)
    }
}

fn package_runtime() -> Result<tokio::runtime::Handle, vm2_slot::package_import::PkgError> {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => Ok(h),
        _ => Err(vm2_slot::package_import::PkgError {
            status: 503,
            code: "codex_kernel_unavailable".into(),
            message: "codex package import needs the gateway runtime".into(),
        }),
    }
}

pub(crate) async fn commit_package_grant(
    store: &vm2_store::Store,
    id: &str,
    vm: &Value,
) -> vm2_store::Result<vm2_core::Committed<bool>> {
    store
        .codex_slot_runtime()
        .replace_grant(id, &vm2_schedcfg::codex::quota_grant(vm))
        .await
}

fn handle_codex_runtime_delete_after_import<E: std::fmt::Display>(
    vm_id: &str,
    result: Result<vm2_core::Committed<bool>, E>,
    cache: &dyn vm2_core::InvalidationSink,
) -> bool {
    match result {
        Ok(committed) => committed.publish(cache),
        Err(e) => {
            tracing::warn!(
                vm_id = %vm_id,
                error = %e,
                "[p6r] codex grant replacement failed after package credential import"
            );
            false
        }
    }
}

// ----------------------------------------------------------------------------- fleet

#[async_trait]
impl SlotFleetRuntime for P6Runtime {
    fn proxies(&self) -> &dyn vm2_slot::package::PackageProxies {
        &self.proxies_view
    }
    fn package_exit(&self) -> &dyn vm2_slot::package_import::PackageExit {
        &self.package_exit
    }
    fn package_identity(&self) -> &dyn vm2_slot::package_import::PackageIdentity {
        &self.package_identity
    }
    fn package_credentials(&self) -> &dyn vm2_slot::package_import::PackageCredentials {
        &self.package_credentials
    }
    fn fleet_ops(&self) -> &dyn vm2_slot::fleet::FleetOps {
        self.host.exec.fleet.as_ref()
    }
    fn routing(&self) -> Value {
        self.routing_now()
    }
    fn user_vm_create_quota(&self, id: &str) -> Option<f64> {
        self.vm_create_quota(id)
    }
    fn afo_config(&self) -> Value {
        self.p6.afo_config()
    }
    fn occupied_ids(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .accounts
            .list()
            .iter()
            .filter_map(|a| {
                a.get("account_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        out.extend(vm2_slot::lifecycle::VmPgMirror::pending_deletes(
            self.slots.mirror.as_ref(),
        ));
        out.sort();
        out.dedup();
        out
    }
    fn telemetry_default_enabled(&self) -> bool {
        self.routing_now()
            .get("telemetry")
            .and_then(|t| t.get("default_enabled"))
            == Some(&Value::Bool(true))
    }
    fn check_supplier(
        &self,
        options: &Value,
        owner: Option<&str>,
    ) -> Result<bool, (u16, String, String)> {
        self.p6.check_supplier(options, owner)
    }
    fn apply_supplier(&self, vm_id: &str, options: &Value, owner: Option<&str>) {
        let _ = self.p6.apply_supplier(vm_id, options, owner);
    }
    async fn fill_timezone(&self, vm_id: &str) {
        vm2_slot::lifecycle::SlotRuntime::fill_timezone(self.slots.runtime.as_ref(), vm_id).await;
    }
    async fn reload(&self, vm: &Value) -> (bool, Option<String>) {
        let r =
            vm2_slot::lifecycle::SlotRuntime::reload(self.slots.runtime.as_ref(), &obj(vm)).await;
        (r.ok, r.error.or(r.code))
    }
    async fn bring_up(&self, vm_id: &str, bind_subscription: bool) -> Value {
        let Some(vm) = self.record(vm_id) else {
            return json!({ "start_error": "vm not found", "official_cc_bootstrap": null, "probe": null });
        };
        let mut start_error: Option<String> = None;
        let bound = vm.get("proxy").is_some_and(|p| {
            p.get("id").is_some_and(|i| !i.is_null())
                || p.get("url")
                    .is_some_and(|u| u.as_str().is_some_and(|s| !s.is_empty()))
        });
        if !bound {
            start_error = Some("no_exit".into());
        } else {
            let boot = vm2_slot::lifecycle::SlotRuntime::start_ready(
                self.slots.runtime.as_ref(),
                &obj(&vm),
                vm2_slot::lifecycle::StartOpts {
                    recreate: false,
                    bind_subscription,
                    by: "import",
                    pinned_image_id: None,
                    allow_missing_credential: false,
                    use_installed_crag: false,
                },
            )
            .await;
            let lc = &self.slots.lifecycle;
            if !boot.ok {
                let err = boot
                    .error
                    .clone()
                    .or(boot.code.clone())
                    .unwrap_or_else(|| "runtime start failed".into());
                let code = boot.code.clone().unwrap_or_default();
                let crag = vm2_slot::engine::resolve_kernel_dataplane(
                    &from_serde(&vm),
                    &from_serde(&self.routing_now()),
                ) == Some("crag");
                let deferred = crag
                    && (code.starts_with("license_")
                        || matches!(
                            code.as_str(),
                            "slot_limit_reached"
                                | "crag_subscription_unavailable"
                                | "crag_subscription_authority_unavailable"
                        ));
                let id = vm_id.to_owned();
                let msg: String = err.chars().take(240).collect();
                let _ = lc
                    .exec
                    .run(vm_id, {
                        let lc = lc.clone();
                        move || async move {
                            let _ = lc.deps.store.patch(&id, |r| {
                                r.set("status", if deferred { "stopped" } else { "error" });
                                if !deferred {
                                    let mut d = JsObject::new();
                                    d.set("message", msg.as_str());
                                    let _ = vm2_slot::schedule_state::apply_unschedulable(
                                        r,
                                        "runtime_start_failed",
                                        Some(JsValue::Object(d)),
                                        now_ms(),
                                    );
                                }
                                vm2_slot::vm_file::Patch::Mutated
                            });
                        }
                    })
                    .await;
                start_error = Some(err);
            } else {
                let id = vm_id.to_owned();
                let _ = lc
                    .exec
                    .run(vm_id, {
                        let lc = lc.clone();
                        move || async move {
                            let _ = lc.deps.store.patch(&id, |r| {
                                r.set("status", "running");
                                vm2_slot::vm_file::Patch::Mutated
                            });
                        }
                    })
                    .await;
            }
        }
        let vm = self.record(vm_id).unwrap_or(vm);
        let js = obj(&vm);
        let has_cred = vm.get("claude").is_some_and(|c| {
            c.get("access_token")
                .is_some_and(|t| t.as_str().is_some_and(|s| !s.is_empty()))
                || c.get("has_access") == Some(&Value::Bool(true))
        }) || vm2_slot::lifecycle::CredentialPort::has_schedulable_credential(
            &crate::cp_wire::slots::FileCredentials {
                project_root: self.project_root().to_path_buf(),
            },
            &js,
        );
        let bootstrap = if let Some(e) = &start_error {
            json!({ "scheduled": false, "reason": if e == "no_exit" { "no_exit" } else { "start_failed" } })
        } else if vm2_slot::kind::is_codex_vm(&JsValue::Object(js.clone())) {
            json!({ "scheduled": false, "reason": "gpt_slot" })
        } else if !has_cred {
            json!({ "scheduled": false, "reason": "no_credential" })
        } else if !vm2_slot::official_cc::can_official_cc(&js) {
            json!({ "scheduled": false, "reason": "credential_mode_unsupported" })
        } else {
            self.official_cc(vm_id, true, JsObject::new())
        };
        json!({
            "start_error": start_error,
            "official_cc_bootstrap": bootstrap,
            "probe": match self.usage.get() {
                Some(u) => vm2_oauth::probe_one::bring_up_probe_field(&u.probe_one(vm_id, true, false).await),
                None => json!({ "ok": false, "error": "usage_probe_unwired" }),
            },
        })
    }
    async fn reconcile_fingerprint(&self, vm_id: &str) -> Value {
        reconcile_fingerprint_value(self, vm_id).await
    }
    async fn import_gemini_package(
        &self,
        meta: &vm2_panel::handlers::RequestMeta,
        auth: &vm2_panel::auth::AuthContext,
        raw_body: Vec<u8>,
    ) -> Option<axum::response::Response> {
        let panel = self.gemini_panel.get()?;
        Some(
            vm2_gemini_admin::axum_routes::dispatch_buffered(
                panel,
                meta,
                Some(auth),
                "POST",
                "/api/panel/gemini/package",
                raw_body,
            )
            .await,
        )
    }
}

async fn reconcile_fingerprint_value(rt: &P6Runtime, vm_id: &str) -> Value {
    let home = rt.slot_dir(vm_id).join("cli-home");
    let official = vm2_slot::official_cc::read_official_identity(&home);
    let has_identity = ["machine_id", "user_id", "account_uuid"]
        .iter()
        .any(|k| official.get(k).is_some_and(JsValue::truthy));
    if !has_identity {
        return json!({ "wrote": false, "reason": "no_official_identity" });
    }
    let lc = rt.slots.lifecycle.clone();
    let id = vm_id.to_owned();
    let out = lc
        .exec
        .run(vm_id, {
            let lc = lc.clone();
            move || async move {
                let mut wrote = false;
                let _ = lc.deps.store.patch(&id, |r| {
                    let prev = r
                        .get("fingerprint")
                        .and_then(JsValue::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let mp = r
                        .get("machine_profile")
                        .and_then(JsValue::as_object)
                        .cloned();
                    let next = vm2_slot::official_cc::reconcile_fingerprint(
                        &prev,
                        &official,
                        mp.as_ref(),
                        &vm2_jscompat::time::now_iso(),
                    );
                    r.set("fingerprint", next);
                    wrote = true;
                    vm2_slot::vm_file::Patch::Mutated
                });
                wrote
            }
        })
        .await
        .unwrap_or(false);
    json!({ "wrote": out })
}

// ----------------------------------------------------------------------------- create

#[async_trait]
impl SlotCreateRuntime for P6Runtime {
    async fn codex_id_in_use(&self, id: &str) -> Result<bool, String> {
        self.store
            .codex_slot_runtime()
            .has_slot_history(id)
            .await
            .map_err(|_| "读取槽位授权历史失败".into())
    }

    async fn factory(
        &self,
        body: &JsObject,
        caller: vm2_slot::lifecycle::create::Caller,
    ) -> Box<dyn vm2_slot::lifecycle::create::RecordFactory + '_> {
        let afo = self.p6.afo_config();
        let pick = |k: &str| {
            afo.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        Box::new(vm2_slot::lifecycle::create::BodyFactory {
            body: body.clone(),
            routing: from_serde(&self.routing_now()),
            caller,
            env: self.create_env.as_ref(),
            now_ms: now_ms(),
            defaults: vm2_slot::lifecycle::create::CreateDefaults {
                runtime: pick("default_runtime_type"),
                kernel: pick("default_kernel"),
            },
        })
    }
    async fn historic_ids(&self) -> Vec<String> {
        let mut ids: std::collections::BTreeSet<String> = self
            .accounts
            .list()
            .iter()
            .filter_map(|a| {
                a.get("account_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        match self.store.slot_identities().list(None, false).await {
            Ok(rows) => {
                for row in rows {
                    if !row.slot_id.is_empty() {
                        ids.insert(row.slot_id);
                    }
                    if !row.raw_id.is_empty() {
                        ids.insert(row.raw_id);
                    }
                }
            }
            Err(err) => {
                tracing::warn!("load historic slot_identities failed: {err}");
            }
        }
        match self
            .store
            .codex_slot_runtime()
            .list_historic_slot_ids()
            .await
        {
            Ok(rows) => {
                ids.extend(rows.into_iter().filter(|id| !id.is_empty()));
            }
            Err(err) => {
                tracing::warn!("load historic codex slot ids failed: {err}");
            }
        }
        ids.into_iter().collect()
    }
    fn user_vm_create_quota(&self, id: &str) -> Option<f64> {
        self.vm_create_quota(id)
    }
    fn afo_enabled(&self) -> bool {
        self.p6.afo_enabled()
    }
    fn check_supplier(
        &self,
        body: &Value,
        owner: Option<&str>,
    ) -> Result<(), (u16, String, String)> {
        self.p6.check_supplier(body, owner).map(|_| ())
    }
    fn apply_supplier(&self, vm_id: &str, body: &Value, owner: Option<&str>) -> Option<Value> {
        self.p6.apply_supplier(vm_id, body, owner)
    }
    fn exit_row(&self, _vm_id: &str, proxy_id: &str) -> Option<Value> {
        self.proxies_view.row(proxy_id).map(|r| val(&r))
    }
}

// ----------------------------------------------------------------------------- ops

fn claude_reset_answer(vm_id: &str, r: Value, source: &str) -> Answer {
    if r.get("ok") != Some(&Value::Bool(true)) {
        let status = r.get("status").and_then(Value::as_u64).unwrap_or(400) as u16;
        let ty = if status == 404 {
            "not_found_error"
        } else if status >= 500 {
            "upstream_error"
        } else if status == 409 {
            "api_error"
        } else {
            "invalid_request_error"
        };
        let code = r
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("claude_reset_failed");
        let message = r
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Claude 限额重置失败");
        return Answer {
            status,
            body: json!({ "ok": false, "error": { "type": ty, "code": code, "message": message } }),
        };
    }
    let mut data = Map::new();
    data.insert("vm_id".into(), json!(vm_id));
    data.insert("source".into(), json!(source));
    if let Value::Object(m) = r {
        for (k, v) in m {
            data.insert(k, v);
        }
    }
    Answer::ok(json!({ "ok": true, "data": Value::Object(data) }))
}

fn monitors_not_ready() -> OpsError {
    OpsError {
        status: 503,
        code: "monitors_unavailable".into(),
        message: "background monitors are not assembled yet".into(),
    }
}

#[async_trait]
impl SlotOpsRuntime for P6Runtime {
    fn routing(&self) -> Value {
        self.routing_now()
    }
    fn afo_view(&self) -> Value {
        self.p6.afo_view()
    }
    fn afo_config(&self) -> Value {
        self.p6.afo_config()
    }
    fn afo_update(&self, body: &Value) -> Result<Value, OpsError> {
        let out = self.p6.afo_update(body)?;
        (self.on_resync)("afo_mode_updated");
        Ok(out)
    }
    fn supplier_tags(&self, kind: &str) -> Vec<(String, Value)> {
        self.p6.supplier_tags(kind)
    }
    async fn gemini_envs(&self) -> Vec<Value> {
        let Some(h) = self.gemini_host.get() else {
            return Vec::new();
        };
        match h.call("list", json!({})).await {
            Ok(out) => out
                .get("environments")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }
    async fn api_endpoints(&self) -> Vec<Value> {
        match self.store.api_endpoints().list_hydrated().await {
            Ok(list) => list
                .into_iter()
                .map(|ep| json!({ "id": ep.id, "name": ep.name, "kind": ep.kind, "protocol": ep.protocol }))
                .collect(),
            Err(_) => Vec::new(),
        }
    }
    fn supplier_apply(
        &self,
        vm_id: &str,
        body: &Value,
        fallback_owner: Option<&str>,
        default_source: &str,
    ) -> Result<Option<Value>, OpsError> {
        self.p6
            .supplier_apply(vm_id, body, fallback_owner, default_source)
    }
    fn supplier_tag(&self, vm_id: &str) -> Option<Value> {
        self.p6.supplier_tag(vm_id)
    }
    fn user_exists(&self, id: &str) -> bool {
        self.users_pool().exists_by_id(id)
    }
    fn success_count_since(&self, vm_id: &str, since: Option<&str>) -> f64 {
        let Some(raw) = since.map(str::trim).filter(|s| !s.is_empty()) else {
            return 0.0;
        };
        let cutoff = vm2_panel::handlers::slots::js::date_parse(raw)
            .and_then(vm2_jscompat::time::iso_millis)
            .unwrap_or_else(|| raw.to_owned());
        let st = self.store.clone();
        let id = vm_id.to_owned();
        let sql = format!(
            "SELECT count(*) AS c FROM usage_logs WHERE vm_id = $1 AND created_at >= $2 AND {}",
            vm2_panel::handlers::usage_logs::success_pred()
        );
        block(async move {
            let c = st.db().heavy().await.ok()?;
            let row = c.query_one(&sql, &[&id, &cutoff]).await.ok()?;
            row.try_get::<_, i64>(0).ok()
        })
        .flatten()
        .map_or(0.0, |n| n as f64)
    }
    fn set_max_rpm_for_vm(&self, vm_id: &str, rpm: f64) {
        self.accounts.set_max_rpm_for_vm(vm_id, rpm, true);
        (self.on_resync)("account_limits");
    }
    fn scheduler_config_changed(&self, reason: &str) {
        (self.on_resync)(reason);
    }
    fn codex_degraded(&self, vm_id: &str) -> bool {
        self.engine.codex_degraded(&format!("codex_vm:{vm_id}"))
    }
    fn account_limits(&self, vm: &Value, concurrency: bool, rpm: bool) {
        let id = vm2_schedcfg::claude::resolve_account_session_key(vm);
        if id.is_empty() {
            return;
        }
        let vm_id = vm.get("id").and_then(Value::as_str);
        let p = vm.get("policy").cloned().unwrap_or(Value::Null);
        let truthy = |v: Option<&Value>| {
            matches!(v, Some(Value::Bool(true)))
                || v.and_then(Value::as_f64).is_some_and(|n| n != 0.0)
        };
        if concurrency {
            self.accounts.set_max_concurrency(
                &id,
                vm_id,
                num(p.get("maxConcurrency")),
                truthy(p.get("concurrencyOverride")),
            );
        }
        if rpm {
            self.accounts.set_max_rpm(
                &id,
                vm_id,
                num(p.get("maxRpm")),
                truthy(p.get("rpmOverride")),
            );
        }
        (self.on_resync)("account_limits");
    }
    fn test_schedule_get(&self, vm_id: &str) -> Value {
        use vm2_panel::handlers::slots::ops::MonitorRuntime as _;
        self.monitors
            .get()
            .map_or(Value::Null, |m| m.test_schedule_get(vm_id))
    }
    fn test_schedule_save(&self, vm_id: &str, body: &Value) -> Result<Value, OpsError> {
        use vm2_panel::handlers::slots::ops::MonitorRuntime as _;
        self.monitors
            .get()
            .ok_or_else(monitors_not_ready)?
            .test_schedule_save(vm_id, body)
    }
    fn test_schedule_remove(&self, vm_id: &str) {
        use vm2_panel::handlers::slots::ops::MonitorRuntime as _;
        if let Some(m) = self.monitors.get() {
            m.test_schedule_remove(vm_id);
        }
    }
    fn test_schedule_default(&self) -> Value {
        use vm2_panel::handlers::slots::ops::MonitorRuntime as _;
        self.monitors
            .get()
            .map_or(Value::Null, |m| m.test_schedule_default())
    }
    fn test_schedule_save_default(&self, schedule: &Value) -> Result<Value, OpsError> {
        use vm2_panel::handlers::slots::ops::MonitorRuntime as _;
        self.monitors
            .get()
            .ok_or_else(monitors_not_ready)?
            .test_schedule_save_default(schedule)
    }
    fn test_schedule_clear_default(&self) {
        use vm2_panel::handlers::slots::ops::MonitorRuntime as _;
        if let Some(m) = self.monitors.get() {
            m.test_schedule_clear_default();
        }
    }
    fn test_schedule_sync(&self, body: &Value) -> Result<Value, OpsError> {
        use vm2_panel::handlers::slots::ops::MonitorRuntime as _;
        self.monitors
            .get()
            .ok_or_else(monitors_not_ready)?
            .test_schedule_sync(body)
    }
    async fn lifecycle_slots(&self, owner: &str) -> Option<(Vec<String>, Vec<String>)> {
        lifecycle::owned_slots(&self.store, &self.slots.vm_store, owner, |id| {
            self.gemini_panel.get()?.env_owner_of(id)
        })
        .await
    }
    async fn lifecycles(
        &self,
        filters: &Value,
        scope: &LifecycleScope,
        with_summary: bool,
    ) -> Option<Value> {
        let f = crate::cp_wire::panelwb::with_name_search(&self.store, filters).await;
        let repo = self.store.credential_lifecycles();
        let (items, total) = repo.list(&f, scope).await.ok()?;
        let mut rows: Vec<Value> = items
            .iter()
            .filter_map(|l| serde_json::to_value(l).ok())
            .collect();
        vm2_panel::handlers::slots::lifecycle_view::sort_lifecycle_rows(
            &mut rows,
            f.get("sort").and_then(Value::as_str),
        );
        let items = crate::cp_wire::panelwb::lifecycle_rows(&self.store, rows, true).await;
        let mut out = json!({ "items": items, "total": total });
        if with_summary {
            if let Ok(sum) = repo.summarize(&f, scope).await {
                out["summary"] = sum;
            }
        }
        Some(out)
    }
    fn usage_history(&self) -> Option<Value> {
        let st = self.store.clone();
        block(async move { crate::cp_wire::panelwb::usage_history(&st).await }).flatten()
    }
    async fn lifecycle_events(&self, filters: &Value, scope: &LifecycleScope) -> Option<Value> {
        let f = crate::cp_wire::panelwb::with_name_search(&self.store, filters).await;
        let (items, total, by_type) = self
            .store
            .credential_lifecycles()
            .query_events(&f, scope)
            .await
            .ok()?;
        let rows: Vec<Value> = items
            .iter()
            .filter_map(|e| serde_json::to_value(e).ok())
            .collect();
        let items = crate::cp_wire::panelwb::lifecycle_rows(&self.store, rows, false).await;
        Some(json!({ "items": items, "total": total, "by_event_type": by_type }))
    }
    fn health(
        &self,
        vm_id: &str,
        now: i64,
        slots: u32,
        slot_min: u32,
        since: &str,
    ) -> Option<(Value, Value)> {
        let reader = vm2_store::usage_health::UsageHealth::new(self.store.clone());
        let id = vm_id.to_owned();
        let since = since.to_owned();
        block(async move {
            let buckets = reader
                .health_buckets(now, Some(&id), slots, slot_min)
                .await
                .ok()?;
            let top = reader.top_errors(&id, &since, 5.0).await.ok()?;
            let mine = buckets
                .iter()
                .find(|(k, _)| *k == id)
                .map_or(Value::Null, |(_, b)| {
                    vm2_store::usage_health::buckets_json(b)
                });
            Some((mine, top))
        })
        .flatten()
    }
    async fn diagnose(&self, vm: &Value, internal: bool) -> Value {
        crate::cp_wire::diagnose::diagnose_slot(&self.slots, &self.host, vm, internal).await
    }
    async fn exit_probe(&self, vm: &Value) -> Value {
        let px = vm.get("proxy");
        let Some(pid) = px
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return json!({ "ok": false, "code": "proxy_required", "error": "槽位未绑定出口" });
        };
        if let Some(probe) = self.slots.probe.get() {
            let v = probe.probe_by_id(pid).await;
            if v.get("ok") == Some(&Value::Bool(true)) || v.get("geo").is_some() {
                return json!({ "ok": true, "proxy_id": pid, "probe": v });
            }
        }
        json!({ "ok": false, "code": "geo_lookup_failed", "error": "exit geo probe unavailable" })
    }
    async fn credentials_sync(&self, vm: &Value) -> Result<(), Answer> {
        let id = s(vm, "id");
        let r = self.client_sync(vm).await;
        if r.get("ok") != Some(&Value::Bool(true)) {
            let status = r.get("status").and_then(Value::as_u64).unwrap_or(502) as u16;
            return Err(Answer { status, body: r });
        }
        if !id.is_empty() && (vm2_hostports::host::node_id(vm).is_some() || self.is_custom_kvm(vm))
        {
            let slot_dir = self.slot_dir(&id);
            if let Err(e) = self.credentials.sync_slot_credentials(&id, &slot_dir).await {
                return Err(Answer {
                    status: 502,
                    body: json!({
                        "ok": false,
                        "error": { "code": "credentials_sync_failed", "message": e }
                    }),
                });
            }
        }
        Ok(())
    }
    async fn collect_identity(&self, vm: &Value) -> Value {
        self.host.exec_deps.collect_identity(vm).await
    }
    async fn usage_query(&self, vm: Option<&Value>, force_reconcile: bool) -> Answer {
        let Some(u) = self.usage.get().cloned() else {
            return Answer {
                status: 503,
                body: json!({ "ok": false, "error": { "code": "usage_probe_unwired", "message": "usage plane not attached" } }),
            };
        };
        let r = u.active_query(vm, force_reconcile).await;
        Answer {
            status: r["status"].as_u64().unwrap_or(502) as u16,
            body: r["body"].clone(),
        }
    }
    async fn probe_one(&self, vm_id: &str) -> Answer {
        let Some(u) = self.usage.get().cloned() else {
            return Answer {
                status: 503,
                body: json!({ "ok": false, "error": { "code": "usage_probe_unwired", "message": "usage plane not attached" } }),
            };
        };
        let r = u.probe_one(vm_id, true, true).await;
        match r.get("status").and_then(Value::as_u64) {
            Some(st) => Answer {
                status: st as u16,
                body: r["body"].clone(),
            },
            None => Answer::ok(r),
        }
    }
    async fn probe_all(&self, hop: &Value, force: &Value) -> Value {
        let Some(u) = self.usage.get().cloned() else {
            return json!({ "ok": false, "error": "usage_probe_unwired", "items": [] });
        };
        u.probe_all(
            vm2_oauth::js::truthy(Some(hop)),
            vm2_oauth::js::truthy(Some(force)),
        )
        .await
    }
    async fn claude_reset_query(&self, vm_id: &str) -> Answer {
        let Some(u) = self.usage.get().cloned() else {
            return claude_reset_answer(
                vm_id,
                json!({ "ok": false, "error": "claude_reset_unwired", "message": "usage plane not attached", "status": 503 }),
                "claude-reset-credits",
            );
        };
        let ports = crate::cp_wire::usage::ResetPorts {
            rt: u.host.rt.clone(),
        };
        let r = vm2_oauth::reset_redeem::query_reset_credits(&ports, &ports, vm_id).await;
        claude_reset_answer(vm_id, r, "claude-reset-credits")
    }
    async fn claude_reset_redeem(&self, vm_id: &str, key: Option<&str>, card: &Value) -> Answer {
        let Some(usage) = self.usage.get().cloned() else {
            return claude_reset_answer(
                vm_id,
                json!({ "ok": false, "error": "claude_reset_unwired", "message": "usage plane not attached", "status": 503 }),
                "claude-reset-redeem",
            );
        };
        let me = usage.host.rt.clone();
        let ports = crate::cp_wire::usage::ResetPorts { rt: me.clone() };
        let quota = self.accounts.quota.clone();
        let accounts_rows = me.clone();
        let on = move |c: vm2_oauth::reset_redeem::ResetConfirmed| {
            if c.account_id.is_empty()
                || c.receipt_account_id.as_deref() != Some(c.account_id.as_str())
            {
                return;
            }
            if quota.account(&c.account_id).is_none() {
                let row = accounts_rows
                    .accounts
                    .ensure(&c.account_id, Some(vm_id), None);
                quota.load(row);
            }
            let applied = quota
                .record_quota_reset(
                    &c.account_id,
                    &c.cleared,
                    c.at.as_ref().map(|a| json!(a)).as_ref(),
                    Some(&c.operation_id),
                    now_ms() as f64,
                    c.replayed,
                )
                .is_some_and(|(applied, _, _)| applied);
            if applied {
                usage.cache.clear(Some(&c.account_id));
            }
        };
        let r = vm2_oauth::reset_redeem::redeem_reset_credit(&ports, &ports, vm_id, key, card, &on)
            .await;
        claude_reset_answer(vm_id, r, "claude-reset-redeem")
    }
    async fn test_models(&self, vm_id: &str, platform: &str, refresh: bool) -> Value {
        let slot_kind = if !vm_id.is_empty() {
            self.slots.vm_store.read(vm_id).ok().flatten().map(|vm| {
                if vm2_slot::kind::is_codex_vm(&JsValue::Object(vm)) {
                    "openai"
                } else {
                    "anthropic"
                }
            })
        } else {
            None
        };
        let kind_raw = slot_kind.unwrap_or(platform);
        let kind_norm = kind_raw.trim().to_ascii_lowercase();
        match kind_norm.as_str() {
            "openai" | "codex" | "gpt" | "chatgpt" => {
                let mut source = "policy";
                if refresh {
                    let routing = (self.host.routing)();
                    let (data_dir, http_client) = match self.test_chat.get() {
                        Some(shared) => (shared.data_dir.clone(), shared.http_client.clone()),
                        None => (self.host.project_root.join("data"), reqwest::Client::new()),
                    };
                    if crate::cp_routes::codex_catalog::refresh_codex_catalog_for_test_models(
                        &self.slots.vm_store,
                        &self.host.project_root,
                        &data_dir,
                        &routing,
                        &self.gpt_policy,
                        &http_client,
                        vm_id,
                    )
                    .await
                    {
                        source = "chatgpt";
                    }
                }
                vm2_panel::handlers::slots::lifecycle_view::test_models_view_with_gpt(
                    "openai",
                    &json!([]),
                    &json!([]),
                    &self.gpt_policy.models(),
                    source,
                )
            }
            "google" | "gemini" => match self.models.get() {
                Some(m) => json!({ "platform": "google", "models": m.gemini_models() }),
                None => json!({ "platform": "google", "models": [] }),
            },
            _ => match self.models.get() {
                Some(m) => vm2_panel::handlers::slots::lifecycle_view::test_models_view(
                    kind_raw,
                    &m.official_models(),
                    &m.claude_models(),
                ),
                None => vm2_panel::handlers::slots::lifecycle_view::test_models_view(
                    kind_raw,
                    &json!([]),
                    &json!([]),
                ),
            },
        }
    }
    fn health_monitor_config(&self) -> Option<Value> {
        use vm2_panel::handlers::slots::ops::MonitorRuntime as _;
        self.monitors.get().and_then(|m| m.health_monitor_config())
    }
    fn health_monitor_snapshot(&self) -> Option<Value> {
        use vm2_panel::handlers::slots::ops::MonitorRuntime as _;
        self.monitors
            .get()
            .and_then(|m| m.health_monitor_snapshot())
    }
    fn health_monitor_snapshots(&self) -> Option<Value> {
        use vm2_panel::handlers::slots::ops::MonitorRuntime as _;
        self.monitors
            .get()
            .and_then(|m| m.health_monitor_snapshots())
    }
    async fn health_monitor_run(&self, platform: &str, model: Option<&str>) -> Value {
        use vm2_panel::handlers::slots::ops::MonitorRuntime as _;
        match self.monitors.get() {
            Some(m) => m.health_monitor_run(platform, model).await,
            None => Value::Null,
        }
    }
    async fn platform_catalog(&self) -> Value {
        let (anthropic, google) = match self.models.get() {
            Some(m) => (m.claude_catalog_ids(), m.gemini_catalog_ids()),
            None => (Vec::new(), Vec::new()),
        };
        json!({
            "anthropic": anthropic,
            "openai": self.gpt_policy.catalog_ids(),
            "google": google,
        })
    }
    fn usage_monitor_config(&self) -> Option<Value> {
        self.usage.get().map(|u| u.monitor().config().to_value())
    }
    fn usage_monitor_snapshot(&self) -> Option<Value> {
        self.usage.get().and_then(|u| u.monitor().snapshot())
    }
    async fn usage_monitor_run(&self) -> Value {
        match self.usage.get() {
            Some(u) => u.monitor().run_once().await,
            None => json!({ "ok": false, "error": "usage_probe_unwired" }),
        }
    }
    fn inventory(&self) -> (Option<Value>, bool, Value) {
        (None, false, Value::Null)
    }
    fn inventory_start(&self) {}
    async fn reconcile_fingerprint(&self, vm_id: &str) -> Value {
        reconcile_fingerprint_value(self, vm_id).await
    }
    async fn create_options(&self) -> Value {
        self.p6.create_options().await
    }
    async fn test_chat(&self, vm_id: &str, args: &Value) -> Value {
        match self.test_chat.get() {
            Some(s) => s.panel_test_chat(vm_id, args).await,
            None => json!({
                "ok": false,
                "vm_id": vm_id,
                "error": { "code": "monitors_unavailable", "message": "slot test chat is not wired yet" },
                "log": [],
                "duration_ms": 0,
            }),
        }
    }
    async fn count_tokens(&self, vm_id: &str, body: &Value, timeout_ms: f64) -> Value {
        match self.test_chat.get() {
            Some(s) => s.count_tokens_loopback(vm_id, body, timeout_ms).await,
            None => json!({
                "ok": false,
                "status": 503,
                "body": { "error": { "code": "missing_api_key", "message": "gateway loopback unavailable" } },
                "via": "v1-loopback",
            }),
        }
    }
    async fn desktop_status(&self, vm: &Value) -> Result<Value, String> {
        self.p6.desktop_status(vm).await
    }
    async fn desktop_set(&self, vm_id: &str, enabled: bool) -> Value {
        self.p6.desktop_set(vm_id, enabled).await
    }
}

// ----------------------------------------------------------------------------- cred (P6b)

static AUTH_SESSIONS: std::sync::LazyLock<vm2_oauth::auth_url::AuthUrlSessions> =
    std::sync::LazyLock::new(vm2_oauth::auth_url::AuthUrlSessions::new);

fn stop_setup_token_session_files(project_root: &std::path::Path, vm_id: &str) {
    if !vm2_slot::vm_file::is_valid_vm_id(vm_id) {
        return;
    }
    let dir = vm2_oauth::setup_token::setup_token_session_dir(project_root, vm_id);
    for name in [
        "code.inbox",
        "token",
        "pty.pid",
        "child.pid",
        "pty.out",
        "status.json",
    ] {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

fn unwired_helper(what: &str) -> HelperError {
    HelperError::new(
        "oauth_exchange_unwired",
        &format!("{what} is not wired yet (vm2-oauth in-slot exchange)"),
    )
}

#[async_trait]
impl SlotCredRuntime for P6Runtime {
    fn routing(&self) -> Value {
        self.routing_now()
    }

    fn require_slot_proxy(&self, vm: &Value, body: &Value) -> Result<String, ProxyRefusal> {
        let over = body
            .get("proxy_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        match self.resolve_import_proxy(vm, over) {
            Ok(u) => Ok(u),
            Err(reason)
                if reason != "node_egress_unavailable"
                    && self.crs_mock
                    && body.get("require_proxy") == Some(&Value::Bool(false)) =>
            {
                Ok(String::new())
            }
            Err(reason) => Err(ProxyRefusal {
                status: 400,
                message: match reason.as_str() {
                    "ipv6_disabled" => "IPv6 已关闭，请在设置 → SOCKS5 开启 IPv6 代理出口",
                    "node_egress_unavailable" => "节点 SOCKS5 出口不可用，请检查节点连接",
                    "proxy_unavailable" => "虚拟机 SOCKS5 不可用，请先更换或探测代理再转换凭证",
                    _ => "虚拟机未绑定 SOCKS5，请先分配代理再转换凭证",
                }
                .into(),
                reason: Some(reason),
            }),
        }
    }

    fn proxy_label(&self, proxy_id: Option<&str>) -> Option<String> {
        proxy_id.and_then(|id| vm2_slot::package::PackageProxies::label_of(&self.proxies_view, id))
    }

    fn supplier_tag(&self, vm_id: &str) -> Option<Value> {
        self.p6.supplier_tag(vm_id)
    }

    fn egress_view(&self, vm: &Value) -> vm2_oauth::worker::EgressView {
        use vm2_oauth::worker::EgressView;
        let px = vm.get("proxy");
        let ipv6 = self.proxies_view.ipv6_enabled();
        let pj = px.map(from_serde);
        if let Some(r) = vm2_slot::socks::proxy_blocked_reason(pj.as_ref(), ipv6) {
            return EgressView::Blocked(r.to_owned());
        }
        if vm2_slot::naming::is_local_egress_proxy(pj.as_ref()) {
            return EgressView::Local(
                super::refresh_record::local_egress_url(vm).map_err(str::to_owned),
            );
        }
        match vm2_slot::socks::bound_proxy_url(pj.as_ref(), ipv6) {
            Ok(u) if !u.is_empty() => EgressView::Bound(u),
            _ => EgressView::Unbound,
        }
    }

    fn invalidate_live_credentials(&self) {
        crate::cp_wire::live_cred_cache::global().invalidate_all();
        if let Some(b) = self.billing.get() {
            b.invalidate_slot_bindings();
        }
    }

    async fn generate_auth_url(
        &self,
        vm_id: &str,
        proxy_url: &str,
        flavor: &Value,
    ) -> Result<Value, HelperError> {
        let f = flavor.as_str().filter(|s| !s.is_empty());
        match AUTH_SESSIONS.generate(vm_id, Some(proxy_url), f, now_ms()) {
            Ok(l) => Ok(json!({
                "auth_url": l.auth_url,
                "session_id": l.session_id,
                "expires_at": l.expires_at,
                "vm_id": l.vm_id,
                "flavor": l.flavor,
            })),
            Err(e) => Err(HelperError::new(&e.code, &e.message)),
        }
    }

    async fn exchange_auth_code(
        &self,
        vm: &Value,
        session_id: &str,
        code: &str,
    ) -> Result<Grant, HelperError> {
        let vm_id = s(vm, "id");
        let he = |e: vm2_oauth::mode::CodedError| HelperError::new(&e.code, &e.message);
        let (session, input) = AUTH_SESSIONS
            .begin_exchange(session_id, code, Some(&vm_id), Some(&vm_id), now_ms())
            .map_err(he)?;
        let proxy = self
            .resolve_import_proxy(vm, None)
            .map_err(|r| HelperError::new("proxy_required", &r))?;
        let payload = vm2_oauth::oauth_auth::exchange_code_payload(
            &input.code,
            &input.code_verifier,
            &input.state,
            Some(&input.redirect_uri),
            input.runtime_mode,
            vm2_oauth::contract::OAUTH_REQUEST_TIMEOUT_MS,
        );
        let runner = vm2_oauth::oauth_auth::OauthAuthRunner {
            controller_bin: vm2_oauth::oauth_auth::resolve_oauth_auth_bin(self.project_root()),
            guest: None,
            telemetry: Arc::new(vm2_oauth::worker::NoTelemetry),
        };
        let ctx = vm2_oauth::oauth_auth::AuthContext::Controller { proxy_url: proxy };
        let (token, _) = runner.run(&ctx, &payload).await.map_err(he)?;
        AUTH_SESSIONS.finish(session_id);
        let oauth = vm2_oauth::auth_url::link_credential_from_token(
            &token,
            session.flavor,
            &session.scope,
            now_ms(),
        );
        Ok(Grant {
            oauth,
            on_controller: true,
            attempt: None,
        })
    }

    async fn complete_setup_token(
        &self,
        vm_id: &str,
        _session_id: &str,
        code: &str,
    ) -> Result<Grant, HelperError> {
        let raw = code.trim();
        if raw.is_empty() {
            return Err(HelperError::new(
                "code_required",
                "请粘贴授权码，或直接粘贴一年期 sk-ant-oat01-…",
            ));
        }
        if !vm2_oauth::setup_token::looks_like_official_setup_token(raw) {
            return Err(unwired_helper("setup-token session completion"));
        }
        stop_setup_token_session_files(self.project_root(), vm_id);
        let oauth = vm2_oauth::setup_token::official_setup_token_to_oauth(raw, None, now_ms())
            .map_err(|e| HelperError::new(&e.code, &e.message))?;
        Ok(Grant {
            oauth,
            on_controller: true,
            attempt: None,
        })
    }

    async fn session_key_to_oauth(
        &self,
        vm: &Value,
        session_key: &str,
        inference: bool,
    ) -> Result<Grant, HelperError> {
        let he = |e: vm2_oauth::mode::CodedError| HelperError::new(&e.code, &e.message);
        let routing = self.routing_now();
        let captcha = routing
            .get("oauth")
            .and_then(|o| o.get("captcha_solver"))
            .filter(|c| c.is_object())
            .map(|c| {
                use vm2_panel::handlers::slots::js::trimmed;
                (trimmed(c.get("base_url")), trimmed(c.get("client_key")))
            });
        let payload = vm2_oauth::oauth_auth::session_key_payload(
            session_key,
            inference,
            captcha.as_ref().map(|(b, k)| (b.as_str(), k.as_str())),
            vm2_oauth::contract::OAUTH_REQUEST_TIMEOUT_MS,
        )
        .map_err(he)?;
        let classified =
            |e: vm2_oauth::mode::CodedError| he(vm2_oauth::oauth_auth::session_key_error(&e));
        let proxy = self
            .resolve_import_proxy(vm, None)
            .map_err(|r| classified(vm2_oauth::mode::CodedError::new("proxy_required", &r)))?;
        let runner = vm2_oauth::oauth_auth::OauthAuthRunner {
            controller_bin: vm2_oauth::oauth_auth::resolve_oauth_auth_bin(self.project_root()),
            guest: None,
            telemetry: Arc::new(vm2_oauth::worker::NoTelemetry),
        };
        let ctx = vm2_oauth::oauth_auth::AuthContext::Controller { proxy_url: proxy };
        let (cred, _) = runner.run(&ctx, &payload).await.map_err(classified)?;
        Ok(Grant {
            oauth: vm2_oauth::oauth_auth::session_key_result(&cred, inference),
            on_controller: true,
            attempt: None,
        })
    }

    async fn enrich_identity(&self, oauth: Value, _proxy_url: &str) -> Value {
        oauth
    }

    async fn finish_oauth_import(&self, _attempt: &str, _ok: bool) -> Option<Value> {
        None
    }

    fn ensure_machine_profile(
        &self,
        vm: &mut Value,
        account_uuid: Option<&str>,
        email: Option<&str>,
        org_uuid: Option<&str>,
        timezone_hint: Option<&str>,
        force_reseed: bool,
    ) -> ProfileEnsured {
        let mut o = obj(vm);
        let mut hints = JsObject::new();
        hints.set(
            "accountUuid",
            account_uuid.map(JsValue::from).unwrap_or(JsValue::Null),
        );
        hints.set("email", email.map(JsValue::from).unwrap_or(JsValue::Null));
        hints.set(
            "orgUuid",
            org_uuid.map(JsValue::from).unwrap_or(JsValue::Null),
        );
        if let Some(tz) = timezone_hint {
            hints.set("timezoneHint", tz);
        }
        let mut opts = JsObject::new();
        opts.set("forceReseed", force_reseed);
        let e = self.slots.identity.ensure_profile(
            &mut o,
            &JsValue::Object(hints),
            &JsValue::Object(opts),
        );
        *vm = val(&o);
        ProfileEnsured {
            profile: e.profile.map(|p| val(&p)),
            account_changed: e.account_changed,
        }
    }

    fn sync_claude_profile_json(&self, vm: &Value, wipe_account_state: bool) {
        sync_claude_profile_json(
            self.project_root(),
            &from_serde(vm),
            &self.host.env,
            wipe_account_state,
        );
    }

    fn kernel_supports_machine_profile(&self, vm: &Value, health: Option<&Value>) -> bool {
        kernel_supports_profile(self.project_root(), &from_serde(vm), &self.host.env, health)
    }

    fn write_guest_machine_id(&self, vm_id: &str, machine_id: &str) {
        let p =
            vm2_slot::naming::guest_machine_id_path(&self.project_root().to_string_lossy(), vm_id);
        if let Err(e) = vm2_slot::protocols::write_guest_machine_id(&p, machine_id) {
            tracing::warn!(vm = %vm_id, error = %e, "[p6r] guest machine id write failed");
        }
    }

    fn apply_official_fingerprint(&self, vm_id: &str) {
        let home = self.slot_dir(vm_id).join("cli-home");
        let official = vm2_slot::official_cc::read_official_identity(&home);
        if !["machine_id", "user_id", "account_uuid"]
            .iter()
            .any(|k| official.get(k).is_some_and(JsValue::truthy))
        {
            return;
        }
        let _ = self.slots.vm_store.patch(vm_id, |r| {
            let prev = r
                .get("fingerprint")
                .and_then(JsValue::as_object)
                .cloned()
                .unwrap_or_default();
            let mp = r
                .get("machine_profile")
                .and_then(JsValue::as_object)
                .cloned();
            let next = vm2_slot::official_cc::reconcile_fingerprint(
                &prev,
                &official,
                mp.as_ref(),
                &vm2_jscompat::time::now_iso(),
            );
            r.set("fingerprint", next);
            vm2_slot::vm_file::Patch::Mutated
        });
    }

    async fn sync_identity_timezone(&self, vm: &Value, telemetry: Option<bool>) {
        let id = s(vm, "id");
        if id.is_empty() {
            return;
        }
        let root_str = self.host.project_root.to_string_lossy().to_string();
        let fp_dir = vm2_slot::identity::computer::fingerprint_dir(&root_str, &id);
        let js = from_serde(vm);
        let preset = if std::path::Path::new(&fp_dir).exists() {
            Some(
                vm2_slot::identity::projection::sync_slot_identity_timezone_and_preset(
                    &root_str,
                    &js,
                    &vm2_slot::identity::projection::PresetOpts {
                        telemetry_enabled: telemetry,
                        ..Default::default()
                    },
                ),
            )
        } else {
            None
        };
        let r = vm2_slot::slot_agent::push_live_slot_timezone_sync_with(
            &self.host.project_root,
            &js,
            preset.as_ref(),
            &self.host.env,
            &Default::default(),
            false,
            None,
            None,
        )
        .await;
        tracing::debug!(
            result = %vm2_slot::jscompat_local::json::stringify(&r),
            "[p6r] live timezone push"
        );
    }

    fn host_native(&self, vm: &Value) -> bool {
        vm2_hostports::host::node_id(vm).is_some_and(|nid| {
            self.slots
                .cluster
                .node_host_facts(&nid)
                .is_some_and(|f| f.platform == "darwin")
        })
    }

    fn host_supports_official_cc(&self, vm: &Value) -> bool {
        self.host.installer.official_cc().0.supported(&obj(vm))
    }

    async fn lock_codex_clear(&self, id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.codex_cred.lock_grant(id).await
    }

    /// Real local + remote cluster-node + custom-KVM credential wipe via `HostCredentialsService`.
    async fn host_wipe_credentials(&self, vm: &Value) {
        if vm2_slot::kind::is_codex_vm(&from_serde(vm)) {
            let id = s(vm, "id");
            if !id.is_empty() {
                if let Err(e) = self
                    .host
                    .codex_supervisor
                    .stop_codex_kernel_and_wait(&id)
                    .await
                {
                    tracing::warn!(
                        vm = %id,
                        error = %e,
                        "[p6r] codex_supervisor.stop_codex_kernel_and_wait failed during credential wipe"
                    );
                }
                let mut cleared = vm.clone();
                let version = vm2_slot::package_import::next_codex_version(&obj(vm));
                cleared["codex"] = json!({"_token_version":version});
                match commit_package_grant(&self.store, &id, &cleared).await {
                    Ok(c) => {
                        let _ = c.publish(self.store.cache().as_ref());
                    }
                    Err(e) => {
                        tracing::warn!(
                            vm = %id,
                            error = %e,
                            "[p6r] codex grant replacement failed during credential wipe"
                        );
                    }
                }
            }
            return;
        }
        if let Err(e) = self.credentials.wipe_credentials(vm).await {
            tracing::warn!(
                vm = %s(vm, "id"),
                error = %e,
                "[p6r] HostCredentialsService::wipe_credentials failed; falling back to local wipe"
            );
            let dir = self.slot_dir(&s(vm, "id"));
            for rel in [
                ["cli-home", ".claude", "credentials.json"].as_slice(),
                &["cli-home", ".claude", ".credentials.json"],
                &["cli-home", ".claude", ".claude.json"],
                &["cli-home", ".claude.json"],
            ] {
                let p = rel.iter().fold(dir.clone(), |p, seg| p.join(seg));
                if let Ok(m) = std::fs::symlink_metadata(&p) {
                    let _ = if m.is_dir() {
                        std::fs::remove_dir_all(&p)
                    } else {
                        std::fs::remove_file(&p)
                    };
                }
            }
            vm2_oauth::credfile::wipe_slot_session_and_telemetry_state(&dir);
        }
    }

    /// Real local custom-KVM + cluster-node RFPUB credential projection via `HostCredentialsService`.
    async fn host_sync_credentials(&self, vm: &Value) -> Result<(), String> {
        let id = s(vm, "id");
        if id.is_empty() {
            return Err("invalid vm id".into());
        }
        let slot_dir = self.slot_dir(&id);
        self.credentials.sync_slot_credentials(&id, &slot_dir).await
    }

    async fn host_sync_claude_profile(&self, _vm: &Value) {}

    fn custom_kvm_slot(&self, vm: &Value) -> bool {
        self.is_custom_kvm(vm)
    }

    async fn sync_custom_kvm(&self, vm: &Value, _targets: &[&str]) {
        let id = s(vm, "id");
        if id.is_empty() {
            return;
        }
        let slot_dir = self.slot_dir(&id);
        if let Err(e) = self.credentials.sync_slot_credentials(&id, &slot_dir).await {
            tracing::warn!(vm = %id, error = %e, "[p6r] custom KVM file sync failed");
        }
    }

    fn exit_binding_conflict(&self, vm: &Value) -> bool {
        self.proxy_desynced(vm)
    }

    fn proxy_desynced(&self, vm: &Value) -> bool {
        !foreign_rows(vm, &self.proxies_view.rows_for_vm(&s(vm, "id"))).is_empty()
    }

    fn adopt_pool_proxy(&self, vm_id: &str, existing: &mut Value) {
        let others = adopt_own_row(existing, &self.proxies_view.rows_for_vm(vm_id));
        if !others.is_empty() {
            tracing::warn!(
                vm = %vm_id,
                record_proxy = %record_proxy_id(existing),
                pool_rows = ?others,
                "[p6r] credential import: the pool lists this slot under another exit; record left as is (exit_change_forbidden)"
            );
        }
    }

    async fn kernel_health(&self, vm: &Value, timeout_ms: Option<u64>) -> Option<Value> {
        let h = self
            .host
            .supervisor
            .health(vm, timeout_ms.unwrap_or(3000))
            .await;
        (!h.is_null()).then_some(h)
    }

    fn kernel_reachable(&self, health: Option<&Value>) -> bool {
        health.is_some_and(vm2_kernelops::health::reachable)
    }

    fn kernel_busy(&self, health: Option<&Value>) -> bool {
        let Some(h) = health else { return false };
        if !vm2_kernelops::health::process_up(h) {
            return false;
        }
        if h.get("healthy") == Some(&Value::Bool(false))
            || h.get("license_valid") == Some(&Value::Bool(false))
        {
            return false;
        }
        if h.get("recovering") == Some(&Value::Bool(true)) {
            return true;
        }
        if vm2_kernelops::health::cli_ready(h) {
            return false;
        }
        let variant = h
            .get("runtime_variant")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        if variant == "crag-v2" {
            let pos = |k: &str| num(h.get(k)) > 0.0;
            return pos("active")
                || pos("waiting")
                || pos("queued")
                || h.get("pids")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
        }
        let pid = num(h.get("cli_pid"));
        pid.is_finite() && pid > 0.0
    }

    async fn prepare_slot(&self, vm: &Value, reload: bool) -> Result<Value, String> {
        let id = s(vm, "id");
        let owner = vm
            .get("owner_user_id")
            .filter(|v| vm2_oauth::js::truthy(Some(v)))
            .map(|v| match v {
                Value::String(x) => x.clone(),
                other => other.to_string(),
            });
        let exit = self.slots.lifecycle.deps.exit.clone();
        if let Err(e) = exit.boot(
            &id,
            vm2_slot::exit_control::BootKind::Start,
            owner.as_deref(),
        ) {
            let step = vm2_slot::lifecycle::power::exit_error(e);
            return Err(format!("{}: {}", step.code, step.message));
        }
        let o = obj(vm);
        let rt = self.slots.runtime.as_ref();
        if reload {
            let r = vm2_slot::lifecycle::SlotRuntime::reload(rt, &o).await;
            if r.ok {
                Ok(r.runtime.map(|x| val(&x)).unwrap_or(Value::Null))
            } else {
                Err(r.error.or(r.code).unwrap_or_else(|| "reload failed".into()))
            }
        } else {
            // On its own task: a client that goes away mid-import does not cancel the boot
            // halfway (Node never aborts a request's work on disconnect; the kernel install
            // routes run detached the same way).
            let rt = self.slots.runtime.clone();
            let b = run_detached(async move {
                vm2_slot::lifecycle::SlotRuntime::start_ready(rt.as_ref(), &o, import_start_opts())
                    .await
            })
            .await
            .ok_or_else(|| "runtime start failed (task aborted)".to_owned())?;
            if b.ok {
                Ok(b.runtime.map(|x| val(&x)).unwrap_or(Value::Null))
            } else {
                Err(b
                    .error
                    .or(b.code)
                    .unwrap_or_else(|| "runtime start failed".into()))
            }
        }
    }

    fn write_kernel_config(&self, vm: &Value, _publish: bool, _capabilities: Option<&Value>) {
        let ops = vm2_hostports::execution::HostInstallOps {
            deps: self.host.exec_deps.clone(),
            bind: false,
        };
        if let Err(e) = vm2_kernelops::install::InstallOps::write_kernel_config(&ops, vm) {
            tracing::warn!(vm = %s(vm, "id"), error = %e, "[p6r] kernel.json projection failed");
        }
    }

    async fn kernel_slot_reset(&self, _vm: &Value, _health: Option<&Value>) {}
    fn trigger_kernel_slot_reset(&self, _vm: &Value) {}

    async fn restart_kernel(&self, vm: &Value) -> Value {
        self.host.supervisor.restart(vm, 15_000, false).await
    }

    fn wrap_hop_inflight(&self, vm: &Value) -> f64 {
        f64::from(self.engine.node_inflight(&self.node_key(&s(vm, "id"))))
    }

    fn reload_kernel_when_idle(&self, vm: &Value) {
        let sup = self.host.supervisor.clone();
        let vm_owned = vm.clone();
        tokio::spawn(async move {
            let res = sup.restart(&vm_owned, 15_000, false).await;
            if res.get("ok") != Some(&Value::Bool(true)) {
                tracing::warn!(
                    vm = %s(&vm_owned, "id"),
                    result = %res,
                    "[p6r] reload_kernel_when_idle restart failed"
                );
            }
        });
    }

    async fn client_credentials_sync(&self, vm: &Value) -> Value {
        self.client_sync(vm).await
    }

    /// `writeSlotSeedFiles(project, vm, null, { routing, existingSettings?, replaceEnv? })`
    /// (vm2-hostports `seed`, golden-checked against Node): see [`write_slot_seed`].
    fn write_seed_files(
        &self,
        vm: &Value,
        existing: Option<&Value>,
        replace_env: Option<bool>,
    ) -> Value {
        let d = &self.host.exec_deps;
        write_slot_seed(
            &d.project_root,
            &d.env,
            (d.now_ms)(),
            &(d.routing)(),
            vm,
            existing,
            replace_env,
        )
    }

    fn host_kind(&self, vm: &Value) -> String {
        if vm2_hostports::host::node_id(vm).is_some() {
            "node"
        } else {
            "local"
        }
        .into()
    }

    async fn host_seed_files(&self, vm: &Value) -> Result<Value, String> {
        let id = s(vm, "id");
        let slot_dir = self.slot_dir(&id).to_string_lossy().to_string();
        let vm_obj = obj(vm);
        let host = self
            .host
            .exec_deps
            .seed_hosts
            .host_for(&vm_obj)
            .map_err(|e| e.message)?;
        host.seed_files(&vm_obj, &slot_dir)
            .await
            .map(|o| val(&o))
            .map_err(|e| e.message)
    }

    async fn host_sync_seed(&self, vm: &Value) -> Result<Value, String> {
        let id = s(vm, "id");
        let slot_dir = self.slot_dir(&id).to_string_lossy().to_string();
        let vm_obj = obj(vm);
        let host = self
            .host
            .exec_deps
            .seed_hosts
            .host_for(&vm_obj)
            .map_err(|e| e.message)?;
        host.sync_seed(&vm_obj, &slot_dir)
            .await
            .map(|o| val(&o))
            .map_err(|e| e.message)
    }

    async fn telemetry_runtime(&self, vm: &Value) -> Option<Value> {
        let routing = self.routing_now();
        let native = self.host_native(vm);
        vm2_hostports::telemetry::read_crag_telemetry_runtime(
            vm,
            &routing,
            &self.host.supervisor,
            native,
        )
        .await
    }

    async fn telemetry_log(&self, vm: &Value) -> Result<Value, String> {
        let routing = self.routing_now();
        let native = self.host_native(vm);
        vm2_hostports::telemetry::read_telemetry_upload_log_with_status(
            self.project_root(),
            vm,
            &routing,
            &self.host.supervisor,
            &self.host.exec_deps.seed_hosts,
            native,
        )
        .await
    }

    async fn timezone_from_proxy(&self, vm_id: &str) -> Value {
        let id = vm_id.trim();
        if id.is_empty() {
            return json!({
                "ok": false,
                "applied": false,
                "timezone": null,
                "reason": "proxy_geo_unavailable",
            });
        }
        let Some(vm) = self.record(id) else {
            return json!({
                "ok": false,
                "applied": false,
                "timezone": null,
                "reason": "vm_not_found",
            });
        };
        let Some(geo) = lookup_recorded_proxy_geo(&self.proxies_view.0, &self.store, &vm).await
        else {
            return json!({
                "ok": false,
                "applied": false,
                "timezone": null,
                "reason": "proxy_geo_unavailable",
            });
        };
        if vm2_oauth::js::truthy(geo.get("error")) {
            return json!({
                "ok": false,
                "applied": false,
                "timezone": null,
                "reason": "proxy_geo_unavailable",
            });
        }
        let tz_raw = geo.get("timezone").and_then(Value::as_str).unwrap_or("");
        let timezone = vm2_core::routing::tz::valid_timezone_str(tz_raw);
        if timezone.is_empty() {
            return json!({
                "ok": false,
                "applied": false,
                "timezone": null,
                "reason": "proxy_geo_unavailable",
            });
        }
        let egress = match vm2_hostports::telemetry::write_vm_proxy_telemetry_egress(
            self.project_root(),
            &self.host.env,
            &vm,
            Some(&geo),
            now_ms(),
        ) {
            Ok(r) => json!({
                "wrote": r.wrote,
                "overwritten": r.overwritten,
                "reason": r.reason,
            }),
            Err(e) => {
                tracing::warn!(vm = %id, error = %e, "[p6r] writeVmProxyTelemetryEgress failed");
                json!({ "wrote": false, "overwritten": false, "reason": "telemetry_egress_write_failed" })
            }
        };
        let current_tz = vm.get("timezone").and_then(Value::as_str).unwrap_or("");
        let already = current_tz == timezone;
        json!({
            "ok": true,
            "applied": !already,
            "timezone": timezone,
            "reason": if already { json!("already_current") } else { Value::Null },
            "egress": egress,
        })
    }

    async fn apply_native_telemetry(&self, vm: &Value, replace_env: bool) -> ServiceOutcome {
        let routing = self.routing_now();
        vm2_hostports::telemetry::apply_native_telemetry(
            &self.host.exec_deps,
            vm,
            &routing,
            replace_env,
            6000,
            true,
        )
        .await
    }

    fn clear_auth_cooldowns(&self, vm_id: &str, account_id: &str) {
        let st = self.store.clone();
        let (id, vm) = (account_id.to_owned(), vm_id.to_owned());
        let _ = block(async move {
            for c in [
                st.account_runtime()
                    .clear_auth_cooldown(&id, Some(&vm))
                    .await,
                st.account_runtime()
                    .clear_grant_revoke_cooldown(&id, Some(&vm))
                    .await,
            ]
            .into_iter()
            .flatten()
            {
                c.publish(st.cache().as_ref());
            }
        });
        if let Some(mut acc) = self.accounts.get(account_id) {
            if acct::clear_grant_revoke_leftover(&mut acc, &vm2_jscompat::time::now_iso()) {
                self.accounts.save(acc);
            }
        }
        self.engine_unrest(vm_id);
    }

    fn rebind_account(&self, account_uuid: &str, vm_id: &str, email: Option<&str>) {
        acct::rebind_to_vm(&self.accounts, account_uuid, vm_id, email);
    }

    fn set_max_rpm(&self, account_uuid: &str, rpm: f64) {
        self.accounts.set_max_rpm(account_uuid, None, rpm, true);
    }

    fn ensure_slot(
        &self,
        vm_id: &str,
        email: Option<&str>,
        display_name: Option<&str>,
    ) -> Option<Value> {
        self.ensure_slot_value(vm_id, email, display_name)
    }

    fn sync_slot_metadata(&self, vm_id: &str, email: Option<&str>, clear_email: bool) {
        let st = self.store.clone();
        let slot_id = vm2_slot::slot_code::canonical_slot_id(vm_id, self.slot_provider(vm_id));
        let mut patch = Map::new();
        if clear_email {
            patch.insert("email".into(), Value::Null);
        } else if let Some(e) = email {
            patch.insert("email".into(), json!(e));
        } else {
            return;
        }
        let _ = block(async move {
            if let Ok(c) = st.slot_identities().update_metadata(&slot_id, &patch).await {
                c.publish(st.cache().as_ref());
            }
        });
    }

    fn lifecycle(&self, call: TrackerCall) {
        self.slots.tracker.call(call);
    }

    async fn delete_sticky(&self, vm_id: &str) {
        self.engine_delete_sticky(vm_id);
    }

    fn reset_session_state(&self, _vm_id: &str, _account_id: Option<&str>, _epoch: f64) {}

    async fn sync_config_now(&self, reason: &str) {
        (self.on_resync)(reason);
    }

    async fn unrest_node(&self, vm_id: &str) {
        self.engine_unrest(vm_id);
    }

    async fn credential_imported(&self, vm_id: &str, account_key: Option<&str>) {
        self.engine.unrest(UnrestRequest {
            node_key: NodeKey::from(self.node_key(vm_id)),
            model_scope: None,
            permanent_only: false,
            clear_ban: true,
            credential_replaced: true,
        });
        self.undo_auto_stop(vm_id, account_key).await;
    }

    fn account_repo_clear_email(&self, vm_id: &str) {
        if let Some(mut acc) = self.accounts.get(vm_id) {
            acct::clear_email(&mut acc, vm_id);
            self.accounts.save(acc);
        }
    }

    fn schedule_official_cc(
        &self,
        vm_id: &str,
        _mode: &str,
        account_uuid: Option<&str>,
        email: Option<&str>,
    ) -> Value {
        let mut incoming = JsObject::new();
        if let Some(a) = account_uuid {
            incoming.set("account_uuid", a);
        }
        if let Some(e) = email {
            incoming.set("email", e);
        }
        self.official_cc(vm_id, false, incoming)
    }

    fn probe_usage(&self, vm_id: &str) {
        if let Some(u) = self.usage.get() {
            u.probe_now(vm_id, "post_import");
        }
    }

    // ------------------------------------------------------------------ PR #4294 Codex OAuth flows

    async fn codex_generate_auth_url(
        &self,
        vm_id: &str,
        proxy_url: &str,
        body: &Value,
    ) -> Result<Value, CodexCredError> {
        self.codex_cred
            .codex_generate_auth_url(vm_id, proxy_url, body)
            .await
    }

    async fn codex_batch_preview(&self, body: &Value) -> Result<Value, CodexCredError> {
        self.codex_cred.codex_batch_preview(body).await
    }

    async fn codex_batch_capacity(&self, proxy_id: Option<&str>) -> Result<Value, CodexCredError> {
        let seats = {
            let ctl = self.proxies_view.0.ctl.lock().await;
            ctl.pool.pool.open_seats(proxy_id)
        };
        Ok(self.codex_cred.batch_capacity(seats))
    }

    async fn codex_exchange_auth_code(
        &self,
        vm: &Value,
        session_id: &str,
        code: &str,
        proxy_url: &str,
        body: &Value,
        actor: &str,
    ) -> Result<Value, CodexCredError> {
        let res = self
            .codex_cred
            .codex_exchange_auth_code(vm, session_id, code, proxy_url, body, actor)
            .await?;
        crate::cp_wire::owner_change::name_auto_opened(&self.store, vm).await;
        if let Some(b) = self.billing.get() {
            b.invalidate_slot_bindings();
        }
        Ok(res)
    }

    async fn codex_import_credential(
        &self,
        vm: &Value,
        body: &Value,
        proxy_url: &str,
        actor: &str,
    ) -> Result<Value, CodexCredError> {
        let res = self
            .codex_cred
            .codex_import_credential(vm, body, proxy_url, actor)
            .await?;
        crate::cp_wire::owner_change::name_auto_opened(&self.store, vm).await;
        if let Some(b) = self.billing.get() {
            b.invalidate_slot_bindings();
        }
        Ok(res)
    }

    async fn codex_edit_credential(
        &self,
        vm: &Value,
        body: &Value,
        actor: &str,
    ) -> Result<Value, CodexCredError> {
        let res = self
            .codex_cred
            .codex_edit_credential(vm, body, actor)
            .await?;
        crate::cp_wire::owner_change::name_auto_opened(&self.store, vm).await;
        if let Some(b) = self.billing.get() {
            b.invalidate_slot_bindings();
        }
        Ok(res)
    }

    async fn codex_refresh_credential(&self, vm: &Value) -> Result<Value, CodexCredError> {
        let res = self.codex_cred.codex_refresh_credential(vm).await?;
        if let Some(b) = self.billing.get() {
            b.invalidate_slot_bindings();
        }
        Ok(res)
    }

    fn resolve_import_proxy_by_id(
        &self,
        proxy_id: Option<&str>,
    ) -> Result<vm2_panel::handlers::slots::credw::port::ResolvedImportProxy, ProxyRefusal> {
        use vm2_panel::handlers::slots::credw::port::ResolvedImportProxy;
        let ipv6 = self.proxies_view.ipv6_enabled();
        let pid = proxy_id.map(str::trim).filter(|s| !s.is_empty());
        let (pid, row) = match pid {
            Some(id) => {
                let Some(row) = self.proxies_view.row(id) else {
                    return Err(ProxyRefusal {
                        status: 404,
                        message: format!("未找到代理 {id}"),
                        reason: Some("proxy_not_found".into()),
                    });
                };
                (id.to_owned(), row)
            }
            None => match self.proxies_view.auto_import_proxy_row(ipv6) {
                Some(row) => {
                    let id = row
                        .get("id")
                        .and_then(JsValue::as_str)
                        .map(str::trim)
                        .unwrap_or("")
                        .to_owned();
                    (id, row)
                }
                None if self.crs_mock => {
                    return Ok(ResolvedImportProxy {
                        proxy_id: None,
                        proxy_url: String::new(),
                        proxy_hint: Some("local".into()),
                    });
                }
                None => {
                    return Err(ProxyRefusal {
                        status: 409,
                        message: "当前没有可用的出口代理，请先添加并启用 SOCKS5 代理或手动选择出口"
                            .into(),
                        reason: Some("proxy_required".into()),
                    });
                }
            },
        };
        let rv = JsValue::Object(row.clone());
        if let Some(reason) = vm2_slot::socks::proxy_blocked_reason(Some(&rv), ipv6) {
            return Err(ProxyRefusal {
                status: 409,
                message: format!("所选代理不可用 ({reason})"),
                reason: Some(reason.to_owned()),
            });
        }
        let is_local = vm2_slot::naming::is_local_egress_proxy(Some(&rv));
        let unavailable = if is_local {
            row.get("enabled") == Some(&JsValue::Bool(false))
        } else {
            !row.get("enabled").is_some_and(JsValue::truthy)
                || matches!(
                    row.get("status").map(JsValue::to_js_string).as_deref(),
                    Some("dead" | "fail")
                )
        };
        if unavailable {
            return Err(ProxyRefusal {
                status: 409,
                message: "所选代理已禁用或不可用，请更换健康的代理".into(),
                reason: Some("proxy_unavailable".into()),
            });
        }
        let label = row
            .get("label")
            .and_then(JsValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let host = row
            .get("host")
            .and_then(JsValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let port = row
            .get("port")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
        let endpoint = match (host, port) {
            (Some(h), Some(p)) => Some(format!("{h}:{p}")),
            (Some(h), None) => Some(h.to_owned()),
            _ => None,
        };
        let hint = match (label, endpoint) {
            (Some(l), Some(e)) => Some(format!("{l} · {e}")),
            (Some(l), None) => Some(l.to_owned()),
            (None, Some(e)) => Some(e),
            (None, None) => Some(if is_local {
                "local".into()
            } else {
                pid.clone()
            }),
        };
        if is_local {
            return Ok(ResolvedImportProxy {
                proxy_id: (!pid.is_empty()).then_some(pid),
                proxy_url: String::new(),
                proxy_hint: hint,
            });
        }
        let with_auth = vm2_slot::exit_control::with_auth(&row);
        let url = with_auth
            .get("url")
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        let bound = vm2_slot::socks::bound_proxy_url(Some(&JsValue::Object(with_auth)), ipv6)
            .unwrap_or(url);
        if bound.trim().is_empty() {
            return Err(ProxyRefusal {
                status: 409,
                message: "所选代理缺少有效的出口地址".into(),
                reason: Some("proxy_unavailable".into()),
            });
        }
        Ok(ResolvedImportProxy {
            proxy_id: (!pid.is_empty()).then_some(pid),
            proxy_url: bound,
            proxy_hint: hint,
        })
    }

    async fn draft_exchange_claude(
        &self,
        draft_scope_id: &str,
        session_id: &str,
        code: &str,
        proxy_url: &str,
        _flavor: &str,
    ) -> Result<Grant, HelperError> {
        let raw = code.trim();
        if raw.is_empty() {
            return Err(HelperError::new(
                "code_required",
                "请粘贴授权码，或直接粘贴一年期 sk-ant-oat01-…",
            ));
        }
        if vm2_oauth::setup_token::looks_like_official_setup_token(raw) {
            let oauth = vm2_oauth::setup_token::official_setup_token_to_oauth(raw, None, now_ms())
                .map_err(|e| HelperError::new(&e.code, &e.message))?;
            return Ok(Grant {
                oauth,
                on_controller: true,
                attempt: None,
            });
        }
        let he = |e: vm2_oauth::mode::CodedError| HelperError::new(&e.code, &e.message);
        let (session, input) = AUTH_SESSIONS
            .begin_exchange(
                session_id,
                raw,
                Some(draft_scope_id),
                Some(draft_scope_id),
                now_ms(),
            )
            .map_err(he)?;
        let payload = vm2_oauth::oauth_auth::exchange_code_payload(
            &input.code,
            &input.code_verifier,
            &input.state,
            Some(&input.redirect_uri),
            input.runtime_mode,
            vm2_oauth::contract::OAUTH_REQUEST_TIMEOUT_MS,
        );
        let runner = vm2_oauth::oauth_auth::OauthAuthRunner {
            controller_bin: vm2_oauth::oauth_auth::resolve_oauth_auth_bin(self.project_root()),
            guest: None,
            telemetry: Arc::new(vm2_oauth::worker::NoTelemetry),
        };
        let ctx = vm2_oauth::oauth_auth::AuthContext::Controller {
            proxy_url: proxy_url.to_owned(),
        };
        let (token, _) = runner.run(&ctx, &payload).await.map_err(he)?;
        AUTH_SESSIONS.finish(session_id);
        let oauth = vm2_oauth::auth_url::link_credential_from_token(
            &token,
            session.flavor,
            &session.scope,
            now_ms(),
        );
        Ok(Grant {
            oauth,
            on_controller: true,
            attempt: None,
        })
    }

    async fn draft_exchange_codex(
        &self,
        draft_scope_id: &str,
        session_id: &str,
        code: &str,
        proxy_url: &str,
    ) -> Result<Value, CodexCredError> {
        self.codex_cred
            .draft_exchange_codex(draft_scope_id, session_id, code, proxy_url)
            .await
    }
}

/// `writeSlotSeedFiles(projectRoot, vm, null, { routing, existingSettings?, replaceEnv? })`
/// (slot-seed.mjs:137): the controller-side `vms/<id>/cli-home/.claude/{settings.json,
/// claude.setting, kin-seed.json}` (a KVM guest's `/home/kincli` is that directory over 9p, a
/// Docker slot bind-mounts it) and, for a slot with a device id, `.claude.json`'s profile. The
/// credential import calls it with the routing only (import-commit.mjs:550: no VM-native telemetry
/// flag, settings merged from the local file) right after the identity / timezone sync, so the
/// seed follows the committed record (`TZ` / `LANG` / `LC_ALL`, kin-seed `timezone` / `locale` /
/// machine-profile fields, `seeded_at`); the create's seed (`seedFreshCliHome`) was written from
/// the record before the import. A failure is a warning: Node's import ignores it, and the
/// panel's seed route reads `wrote` (H11CREATE).
fn write_slot_seed(
    project_root: &std::path::Path,
    env: &vm2_slot::env::SlotEnv,
    now_ms: i64,
    routing: &Value,
    vm: &Value,
    existing: Option<&Value>,
    replace_env: Option<bool>,
) -> Value {
    let root = project_root.to_string_lossy().to_string();
    let clock = vm2_slot::util::FixedClock(now_ms);
    let cx = vm2_hostports::seed::SeedCtx {
        project_root: &root,
        env,
        clock: &clock,
    };
    let vm_obj = match from_serde(vm) {
        JsValue::Object(o) => o,
        _ => JsObject::new(),
    };
    let opts = vm2_hostports::seed::WriteOpts {
        existing_settings: existing.map(from_serde),
        replace_env: replace_env.unwrap_or(false),
        crag_native_telemetry: false,
        routing: Some(from_serde(routing)),
        disable_nonessential_traffic: None,
    };
    match vm2_hostports::seed::write_slot_seed_files(&cx, &vm_obj, None, &opts) {
        Ok(o) => to_serde(&JsValue::Object(o)),
        Err(e) => {
            let code = e.code_or("seed_write_failed");
            tracing::warn!(vm = %s(vm, "id"), code = %code, "[p6r] writeSlotSeedFiles failed: {e}");
            json!({ "wrote": false, "error": code })
        }
    }
}

/// Run `fut` on its own task and wait for its result. Dropping the caller (an HTTP request whose
/// client disconnected) leaves the task running to the end instead of cancelling it at an
/// arbitrary await. `None` = the task panicked or was aborted.
async fn run_detached<T: Send + 'static>(
    fut: impl std::future::Future<Output = T> + Send + 'static,
) -> Option<T> {
    tokio::spawn(fut).await.ok()
}

/// `startSlotReady(existing, project, { routing, allowMissingCredential: true })` of the credential
/// import (import-commit.mjs:343-347): the kernel of a slot that has no credential yet (every
/// new slot: create skips it as `no_credential`) is started and judged ready without one, then
/// the import hands it the credential.
fn import_start_opts() -> vm2_slot::lifecycle::StartOpts {
    vm2_slot::lifecycle::StartOpts {
        recreate: false,
        bind_subscription: false,
        by: "credential",
        pinned_image_id: None,
        allow_missing_credential: true,
        use_installed_crag: false,
    }
}

#[cfg(test)]
mod usage_window_tests {
    use super::*;

    fn five_hour_drop(previous: f64, active: bool) -> (Value, Value, Value) {
        let book = AccountQuotaBook::new(None);
        book.load(
            json!({"account_id":"acct", "vm_id":"slot"})
                .as_object()
                .unwrap()
                .clone(),
        );
        let now = 1_800_000_000_000_i64;
        let ingest = |at: i64, used: f64| {
            let probe = json!({
                "ok":true, "limits_present":true, "usage_status":200,
                "probed_at":window::iso(at as f64),
                "five_hour":{"utilization":used, "resets_at":window::iso((now + 3600000) as f64)},
                "seven_day":{"utilization":0.24, "resets_at":window::iso((now + 86400000) as f64)}
            });
            let opts = OauthIngestOpts {
                started_at: Some(json!(at - 10)),
                active_calibration: active,
                ..Default::default()
            };
            book.ingest_oauth_usage("acct", &probe, &opts, at as f64)
                .unwrap()
        };
        let (before, _) = ingest(now, previous);
        assert_eq!(before["unified"]["headers"]["5h"]["utilization"], previous);
        let at = now + 200;
        let (row, result) = ingest(at, 0.12);
        let unified = &row["unified"];
        assert_eq!(unified["official"]["5h"]["utilization"], 0.12);
        let admission = quota_oauth::official_quota_admission(Some(unified), at as u64).unwrap();
        assert_eq!(admission.util_5h_pct, Some(12.0));
        let snapshot = crate::cp_wire::p10live::format_account(&row, None, 0.0, at as f64);
        let quota =
            vm2_panel::handlers::slots::quota::quota_from_account(Some(&snapshot), None, at as f64);
        (unified["headers"]["5h"].clone(), quota, result.calibration)
    }

    #[test]
    fn usage_query_reconciles_a_full_window_immediately() {
        let (header, quota, cal) = five_hour_drop(1.0, true);
        assert_eq!(cal["retained_windows"], json!([]));
        assert_eq!(cal["reconciled"], true);
        assert_eq!(cal["can_force_reconcile"], false);
        assert_eq!(header["utilization"], 0.12);
        assert_eq!(header["status"], "active");
        assert_eq!(quota["utilization_5h"], 0.12);
    }

    #[test]
    fn single_and_fleet_probes_reopen_a_full_window_immediately() {
        // build_probe_all delegates each slot to build_probe_one with active calibration off.
        let (header, quota, _) = five_hour_drop(1.0, false);
        assert_eq!(quota["utilization_5h"], 0.12);
        assert_eq!(header["utilization"], 0.12);
        assert_eq!(header["status"], "active");
    }

    #[test]
    fn usage_query_retains_a_recent_open_window_on_large_drop() {
        let (header, quota, cal) = five_hour_drop(0.55, true);
        assert_eq!(cal["retained_windows"][0]["reason"], "settle_window");
        assert_eq!(cal["reconciled"], false);
        assert_eq!(cal["can_force_reconcile"], true);
        assert_eq!(header["utilization"], 0.55);
        assert_eq!(quota["utilization_5h"], 0.55);
    }

    #[test]
    fn live_quota_reaches_vm_list_and_detail_per_window() {
        use vm2_panel::handlers::slots::{
            ListInputs,
            detail::{DetailFacts, build_vm_detail},
            list::build_vm_list,
        };
        let now = 1_800_000_000_000.0;
        let mut row = Map::new();
        row.insert("account_id".into(), json!("acct"));
        row.insert("vm_id".into(), json!("vm-01"));
        row.insert("unified".into(), json!({
            "official":{"5h":{"utilization":1,"status":"rejected","sampled_at":window::iso(now - 1000.0)}},
            "headers":{"7d":{"utilization":0.38,"sampled_at":window::iso(now - 10.0), "reset":window::iso(now + 86400000.0)}}
        }));
        let sample = QuotaSample {
            used_pct: 55.0,
            sampled_ms: now as u64,
            reset_ms: Some(now as u64 + 3600000),
        };
        merge_passive_windows(
            &mut row,
            [
                Some(sample),
                Some(QuotaSample {
                    sampled_ms: now as u64 - 100,
                    ..sample
                }),
            ],
            now,
        );
        let snapshot = crate::cp_wire::p10live::format_account(&row, None, 0.0, now);
        let inputs = ListInputs {
            account_snapshot: Some(json!({"accounts":[snapshot]})),
            ..Default::default()
        };
        let raw = json!({"id":"vm-01","name":"Claude", "status":"running", "claude":{"account_uuid":"acct","has_access":true}});
        let list = build_vm_list(
            std::slice::from_ref(&raw),
            &inputs,
            vm2_panel::acl::PanelRole::Admin,
            None,
            now,
        );
        let detail = build_vm_detail(
            "vm-01",
            Some(&raw),
            &[],
            &inputs,
            &DetailFacts::default(),
            "admin",
            None,
            true,
            now,
        )
        .unwrap();
        for vm in [
            &list["data"]["items"][0],
            &detail["data"]["vm"],
            &detail["data"]["account"],
        ] {
            assert_eq!(vm["utilization_5h"], 0.55);
            assert_eq!(vm["utilization_7d"], 0.38);
            assert_eq!(vm["reset_5h"], window::iso(now + 3600000.0));
            assert_eq!(vm["reset_7d"], window::iso(now + 86400000.0));
        }
    }

    #[test]
    fn panel_tracks_successive_official_windows_and_protects_newer_samples() {
        let book = AccountQuotaBook::new(None);
        book.load(
            json!({"account_id":"acct", "vm_id":"slot"})
                .as_object()
                .unwrap()
                .clone(),
        );
        let now = 1_800_000_000_000_i64;
        let query = |offset: i64, five: f64, seven: f64, active, force, inflight| {
            let at = now + offset;
            let probe = json!({
                "ok":true, "limits_present":true, "usage_status":200,
                "probed_at":window::iso(at as f64),
                "five_hour":{"utilization":five, "resets_at":window::iso((now + 3600000) as f64)},
                "seven_day":{"utilization":seven, "resets_at":window::iso((now + 86400000) as f64)}
            });
            let opts = OauthIngestOpts {
                started_at: Some(json!(at - 10)),
                active_calibration: active,
                force_reconcile: force,
                inflight,
                ..Default::default()
            };
            let (row, result) = book
                .ingest_oauth_usage("acct", &probe, &opts, at as f64)
                .unwrap();
            let snapshot = crate::cp_wire::p10live::format_account(&row, None, inflight, at as f64);
            let quota = vm2_panel::handlers::slots::quota::quota_from_account(
                Some(&snapshot),
                None,
                at as f64,
            );
            (quota, result.calibration)
        };
        query(0, 0.12, 0.32, false, false, 0.0);
        let (q, _) = query(100, 0.55, 0.38, false, false, 0.0);
        assert_eq!(q["utilization_5h"], 0.55);
        assert_eq!(q["utilization_7d"], 0.38);
        let (q, cal) = query(200, 0.0, 0.35, true, false, 0.0);
        assert_eq!(q["utilization_5h"], 0.55);
        assert_eq!(q["utilization_7d"], 0.35);
        assert_eq!(cal["reconciled"], false);
        assert_eq!(cal["can_force_reconcile"], true);
        assert_eq!(cal["retained_windows"][0]["reason"], "settle_window");
        let (q, cal) = query(300, 0.0, 0.36, true, true, 1.0);
        assert_eq!(cal["retained_windows"][0]["reason"], "inflight");
        assert_eq!(q["utilization_5h"], 0.55);
        let (q, cal) = query(400, 0.0, 0.36, true, true, 0.0);
        assert_eq!(cal["reconciled_windows"], json!(["5h", "7d"]));
        assert_eq!(q["utilization_5h"], 0);
        let (q, cal) = query(350, 0.68, 0.42, true, true, 0.0);
        assert_eq!(cal["retained_windows"][0]["reason"], "newer_headers");
        assert_eq!(q["utilization_5h"], 0);
        assert_eq!(q["utilization_7d"], 0.36);
        let mut row = book.account("acct").unwrap();
        let sample = QuotaSample {
            used_pct: 100.0,
            sampled_ms: (now + 500) as u64,
            reset_ms: Some((now + 600) as u64),
        };
        merge_passive_windows(&mut row, [Some(sample), None], (now + 600) as f64);
        assert_eq!(row["unified"]["headers"]["5h"]["utilization"], 0);
        row.get_mut("unified").unwrap()["reset_boundaries"] =
            json!({"5h":{"at_ms":now+510,"generation":1}});
        merge_passive_windows(&mut row, [Some(sample), None], (now + 550) as f64);
        assert_eq!(row["unified"]["headers"]["5h"]["utilization"], 0);
    }

    #[test]
    fn codex_runtime_delete_after_import_warns_on_db_error_and_publishes_on_ok() {
        use std::io::Write;
        use std::sync::Mutex;

        #[derive(Clone, Default)]
        struct BufWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for BufWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufWriter {
            type Writer = Self;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        #[derive(Default)]
        struct RecordingSink {
            invalidations: Mutex<Vec<vm2_core::Invalidation>>,
        }
        impl vm2_core::InvalidationSink for RecordingSink {
            fn publish(&self, inv: &vm2_core::Invalidation) {
                self.invalidations.lock().unwrap().push(inv.clone());
            }
        }

        let logs = BufWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(logs.clone())
            .finish();
        let sink = RecordingSink::default();

        tracing::subscriber::with_default(subscriber, || {
            assert!(!handle_codex_runtime_delete_after_import(
                "vm-pkg-err",
                Err("pg connection refused"),
                &sink,
            ));
            assert!(
                sink.invalidations.lock().unwrap().is_empty(),
                "DB delete error must not publish cache invalidation"
            );

            let ok_committed = vm2_core::Committed::new(
                true,
                vm2_core::Invalidation::prefixes(["codex_slot_runtime"]),
            );
            assert!(handle_codex_runtime_delete_after_import::<&str>(
                "vm-pkg-ok",
                Ok(ok_committed),
                &sink,
            ));
            assert_eq!(
                sink.invalidations.lock().unwrap().len(),
                1,
                "successful delete must publish cache invalidation"
            );
        });

        let captured = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(
            captured.contains("WARN"),
            "expected WARN log on DB delete error, got: {captured}"
        );
        assert!(
            captured.contains("vm-pkg-err"),
            "expected vm_id in WARN log, got: {captured}"
        );
        assert!(
            captured.contains("pg connection refused"),
            "expected error detail in WARN log, got: {captured}"
        );
        assert!(
            !captured.contains("vm-pkg-ok"),
            "successful delete must not emit warning, got: {captured}"
        );
    }
}

#[cfg(test)]
mod slot_release_tests {
    use super::{PendingSlotReleases, RetryStep, retry_with_backoff};
    use std::cell::Cell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn pg_down(_: &str) -> Result<(), String> {
        Err("pg connection refused".into())
    }

    /// Round 5 P2 ①: a failed `mark_inactive` queues the release; once PG is back the retry
    /// gives the row back and the queue is empty.
    #[test]
    fn a_failed_release_is_retried_until_pg_is_back() {
        let q = PendingSlotReleases::new();
        let generation = q.release("vm-01", pg_down).expect("queued");
        assert!(q.is_pending("vm-01"));
        assert_eq!(q.retry_step("vm-01", generation, pg_down), RetryStep::Again);
        assert!(q.is_pending("vm-01"));
        let marked = Cell::new(0);
        let step = q.retry_step("vm-01", generation, |id| {
            assert_eq!(id, "vm-01");
            marked.set(marked.get() + 1);
            Ok::<(), String>(())
        });
        assert_eq!((step, marked.get()), (RetryStep::Done, 1));
        assert!(!q.is_pending("vm-01"));
        // A release PG takes at once queues nothing.
        assert_eq!(q.release("vm-02", |_| Ok::<(), String>(())), None);
        assert!(!q.is_pending("vm-02"));
    }

    /// Round 5 P2 ②: the slot is activated again before the retry runs: the old release is
    /// cancelled and never marks the new live row inactive, not even after a newer release of
    /// the same id is queued.
    #[test]
    fn a_reactivated_slot_cancels_the_pending_release() {
        let q = PendingSlotReleases::new();
        let old = q.release("gemini:vm-01", pg_down).expect("queued");
        q.cancel("gemini:vm-01");
        assert!(!q.is_pending("gemini:vm-01"));
        let marked = Cell::new(false);
        let mark = |_: &str| {
            marked.set(true);
            Ok::<(), String>(())
        };
        assert_eq!(
            q.retry_step("gemini:vm-01", old, mark),
            RetryStep::Cancelled
        );
        assert!(!marked.get());
        // The new row is rolled back too and that release fails as well: only its own
        // generation may give it back.
        let new = q.release("gemini:vm-01", pg_down).expect("queued");
        assert_ne!(new, old);
        assert_eq!(
            q.retry_step("gemini:vm-01", old, mark),
            RetryStep::Cancelled
        );
        assert!(!marked.get());
        assert!(q.is_pending("gemini:vm-01"));
        assert_eq!(q.retry_step("gemini:vm-01", new, mark), RetryStep::Done);
        assert!(marked.get());
        assert!(!q.is_pending("gemini:vm-01"));
    }

    /// The retry task backs off and stops once the step is done or cancelled.
    #[tokio::test(start_paused = true)]
    async fn the_retry_task_runs_until_settled() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        retry_with_backoff(Arc::new(move || {
            if c.fetch_add(1, Ordering::SeqCst) < 2 {
                RetryStep::Again
            } else {
                RetryStep::Done
            }
        }))
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        retry_with_backoff(Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
            RetryStep::Cancelled
        }))
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
#[path = "p6r_passive_tests.rs"]
mod passive_header_tests;
