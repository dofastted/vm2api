//! oauth/usage-probe-monitor.mjs: the periodic official `/usage` reconcile of live Claude credential slots.
//!
//! Healthy windows stay on Messages headers; a slot hops `GET /api/oauth/usage` (through the probe the host wires,
//! `buildProbeOne`) when it was never sampled, an Extra reset elapsed, an in-use account's newest sample is older
//! than `stale_sec`, or a stale Pro classification needs a Fable recheck. One hop per slot at a time (timer and
//! events share it), at most `concurrency` hops, 64 queued, exponential backoff on failure (never a 0% sample),
//! up to 3 timed retries after an import.
//!
//! The timer belongs to the leader: vm2d starts it in a leader task and stops it on demotion.

use async_trait::async_trait;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock, Weak};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::js::{self, truthy};
use crate::monitor::vm_has_proxy_path;
use crate::usage_probe::{should_probe_fable, usage_probe_backoff_remaining_ms};

/// `DEFAULT_USAGE_PROBE` / `normalizeUsageProbeConfig` result.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageProbeConfig {
    pub enabled: bool,
    pub interval_sec: i64,
    pub stale_sec: i64,
    pub reset_delay_sec: i64,
    pub reset_jitter_sec: i64,
    pub run_on_start: bool,
    pub concurrency: i64,
    pub timeout_ms: i64,
}

impl Default for UsageProbeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_sec: 60,
            stale_sec: 300,
            reset_delay_sec: 0,
            reset_jitter_sec: 0,
            run_on_start: true,
            concurrency: 2,
            timeout_ms: 60_000,
        }
    }
}

impl UsageProbeConfig {
    pub fn to_value(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "interval_sec": self.interval_sec,
            "stale_sec": self.stale_sec,
            "reset_delay_sec": self.reset_delay_sec,
            "reset_jitter_sec": self.reset_jitter_sec,
            "run_on_start": self.run_on_start,
            "concurrency": self.concurrency,
            "timeout_ms": self.timeout_ms,
        })
    }
}

fn clamp_int(v: Option<&Value>, min: i64, max: i64, fallback: i64) -> i64 {
    let n = js::to_number(v);
    if !n.is_finite() || n <= 0.0 {
        return fallback;
    }
    (js::round(n) as i64).max(min).min(max)
}

fn as_bool(v: Option<&Value>, fallback: bool) -> bool {
    match v {
        None | Some(Value::Null) => fallback,
        Some(Value::Bool(b)) => *b,
        Some(other) => match js::to_string(Some(other)).trim().to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => fallback,
        },
    }
}

/// `normalizeUsageProbeConfig(raw)`.
pub fn normalize_usage_probe_config(raw: Option<&Value>) -> UsageProbeConfig {
    let d = UsageProbeConfig::default();
    let src = raw.filter(|v| v.is_object() || v.is_array());
    let g = |k: &str| js::get(src, k);
    UsageProbeConfig {
        enabled: as_bool(g("enabled"), d.enabled),
        interval_sec: clamp_int(g("interval_sec"), 30, 3600, d.interval_sec),
        stale_sec: clamp_int(g("stale_sec"), 60, 86_400, d.stale_sec),
        reset_delay_sec: clamp_int(g("reset_delay_sec"), 0, 3600, d.reset_delay_sec),
        reset_jitter_sec: clamp_int(g("reset_jitter_sec"), 0, 3600, d.reset_jitter_sec),
        run_on_start: as_bool(g("run_on_start"), d.run_on_start),
        concurrency: clamp_int(g("concurrency"), 1, 8, d.concurrency),
        timeout_ms: clamp_int(g("timeout_ms"), 10_000, 180_000, d.timeout_ms),
    }
}

fn has_refresh_presence(claude: Option<&Value>) -> bool {
    truthy(js::or(&[
        js::get(claude, "has_refresh"),
        js::get(claude, "refresh_token"),
        js::get(claude, "refreshToken"),
    ]))
}

fn restarted_organization_at(vm: &Value) -> Option<f64> {
    if vm["status"] == "running"
        && vm["auto_stop"]["state"] == "completed"
        && vm["auto_stop"]["reason"] == "organization_disabled"
        && (vm["unschedulable"].is_null()
            || vm["unschedulable"]["reason"] == "organization_disabled")
        && !truthy(vm.get("schedule_off"))
        && !truthy(vm.get("schedule_hold"))
        && vm["claude"]["account_uuid"].is_string()
        && vm["claude"]["org_uuid"].is_string()
        && !vm2_sched_helpers::slot::kind::is_codex_vm(
            &vm2_sched_helpers::slot::json_bridge::from_serde(vm),
        )
    {
        return parse_date(vm["auto_stop"].get("stopped_at"));
    }
    None
}

/// `isUsageProbeTarget(vm)` (`ipv6_enabled` is `proxyBlockedReason`'s IPv6 egress switch).
pub fn is_usage_probe_target(vm: &Value, ipv6_enabled: bool) -> bool {
    static GRANT: OnceLock<Regex> = OnceLock::new();
    if !truthy(vm.get("id")) {
        return false;
    }
    if !has_refresh_presence(vm.get("claude"))
        && !truthy(vm.get("has_refresh"))
        && !truthy(vm.get("has_token"))
    {
        return false;
    }
    let grant_err = js::str_or_empty(js::or(&[
        js::get(vm.get("claude"), "refresh_error"),
        vm.get("refresh_error"),
    ]));
    let grant = GRANT.get_or_init(|| {
        Regex::new(r"(?i)invalid_grant|refresh token not found|oauth_revoked|token_revoked|invalidated oauth token")
            .expect("static regex")
    });
    if grant.is_match(&grant_err) {
        return false;
    }
    // `refresh_token_reused` is Rust-only and Codex-only: the data plane's per-slot Codex refresh
    // records it on the runtime row as a dead grant (`is_grant_dead_oauth_error`). Node's regex
    // does not have it, so a Claude slot keeps Node's behaviour (#4635 review P2-4).
    if grant_err
        .to_ascii_lowercase()
        .contains("refresh_token_reused")
        && vm2_sched_helpers::slot::kind::is_codex_vm(
            &vm2_sched_helpers::slot::json_bridge::from_serde(vm),
        )
    {
        return false;
    }
    if js::get(vm.get("unschedulable"), "reason") == Some(&json!("organization_disabled"))
        && restarted_organization_at(vm).is_none()
    {
        return false;
    }
    let status = js::str_or_empty(vm.get("status")).to_lowercase();
    if ["stopped", "dead", "error", "disabled"].contains(&status.as_str()) {
        return false;
    }
    vm_has_proxy_path(vm, ipv6_enabled)
}

const QUOTA_WINDOWS: [&str; 2] = ["5h", "7d"];
/// Re-hop a stale window at most this often after a probe that did not refresh it.
pub const STALE_USAGE_PROBE_GAP_MS: f64 = 15.0 * 60_000.0;

fn has_window_data(w: Option<&Value>) -> bool {
    match w {
        Some(Value::Object(m)) => [
            "utilization",
            "reset",
            "resets_at",
            "status",
            "stale",
            "stale_reason",
        ]
        .iter()
        .any(|k| m.get(*k).is_some_and(|v| !v.is_null())),
        _ => false,
    }
}

fn has_numeric_utilization(w: Option<&Value>) -> bool {
    if !has_window_data(w) {
        return false;
    }
    let v = js::to_number(js::get(w, "utilization"));
    v.is_finite() && v >= 0.0
}

fn is_usable_quota_sample(w: Option<&Value>) -> bool {
    has_numeric_utilization(w)
        && js::get(w, "stale") != Some(&Value::Bool(true))
        && !truthy(js::get(w, "stale_reason"))
}

fn official_window<'a>(unified: Option<&'a Value>, label: &str) -> Option<&'a Value> {
    let off = js::get(js::get(unified, "official"), label);
    if has_window_data(off) {
        return off;
    }
    let src = |v: Option<&Value>| {
        let s = js::str_or_empty(v);
        s == "vm-oauth-usage" || s == "official-cc-usage"
    };
    let legacy =
        src(js::get(unified, "source")) || src(js::get(js::get(unified, "last_probe"), "source"));
    let w = js::get(unified, label);
    (legacy && has_window_data(w)).then_some(w).flatten()
}

fn has_any_quota_sample(unified: Option<&Value>) -> bool {
    QUOTA_WINDOWS.iter().any(|l| {
        has_window_data(js::get(js::get(unified, "headers"), l))
            || is_usable_quota_sample(official_window(unified, l))
    })
}

fn has_complete_quota_sample(unified: Option<&Value>) -> bool {
    QUOTA_WINDOWS.iter().all(|l| {
        is_usable_quota_sample(js::get(js::get(unified, "headers"), l))
            || is_usable_quota_sample(official_window(unified, l))
    })
}

/// pool/quota-window.mjs `parseResetMs` (NaN → `None`).
pub fn parse_reset_ms(reset: Option<&Value>) -> Option<f64> {
    static DIGITS: OnceLock<Regex> = OnceLock::new();
    match reset {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::Number(n)) => {
            let f = n.as_f64()?;
            f.is_finite()
                .then_some(if f < 10_000_000_000.0 { f * 1000.0 } else { f })
        }
        Some(other) => {
            let s = js::to_string(Some(other));
            let s = s.trim();
            if s.is_empty() {
                return None;
            }
            let digits = DIGITS.get_or_init(|| Regex::new(r"^\d+(\.\d+)?$").expect("static regex"));
            if digits.is_match(s) {
                let n = js::string_to_number(s);
                if !n.is_finite() || n <= 0.0 {
                    return None;
                }
                return Some(if n < 10_000_000_000.0 { n * 1000.0 } else { n });
            }
            js::date_parse(s).map(|ms| ms as f64)
        }
    }
}

/// pool/quota-observation.mjs `quotaObservationAt(unified, source, label)`.
pub fn quota_observation_at(unified: Option<&Value>, source: &str, label: &str) -> Value {
    let times = js::get(js::get(unified, "quota_observed_at"), source);
    if truthy(times) {
        if let Some(Value::Object(m)) = times {
            if let Some(v) = m.get(label) {
                return v.clone();
            }
        }
    }
    let clock = if source == "headers" {
        "sampled_at"
    } else {
        "updated_at"
    };
    let a = js::get(js::get(unified, source), clock);
    let b = js::get(unified, "updated_at");
    match (a, b) {
        (Some(v), _) if !v.is_null() => v.clone(),
        (_, Some(v)) if !v.is_null() => v.clone(),
        _ => Value::Null,
    }
}

/// `String(vm?.account_tier_source ?? vm?.claude?.account_tier_source ?? fallback)`.
fn tier_source_of(vm: Option<&Value>, fallback: &str) -> String {
    match js::get(vm, "account_tier_source") {
        Some(v) if !v.is_null() => js::to_string(Some(v)),
        _ => match js::get(js::get(vm, "claude"), "account_tier_source") {
            Some(v) if !v.is_null() => js::to_string(Some(v)),
            _ => fallback.to_owned(),
        },
    }
}

fn parse_date(v: Option<&Value>) -> Option<f64> {
    let s = js::str_or_empty(v);
    if s.is_empty() {
        return None;
    }
    js::date_parse(&s).map(|m| m as f64)
}

fn first_truthy<'a>(vals: &[Option<&'a Value>]) -> Option<&'a Value> {
    js::or(vals).filter(|v| truthy(Some(v)))
}

fn elapsed_extra_reset_ms(unified: Option<&Value>, now: f64) -> Option<f64> {
    let mut reset_ms: Option<f64> = None;
    let mut consider = |w: Option<&Value>| {
        let Some(w) = w.filter(|w| truthy(Some(w)) && (w.is_object() || w.is_array())) else {
            return;
        };
        let ms = parse_reset_ms(js::get(Some(w), "reset"));
        let elapsed = js::get(Some(w), "stale_reason") == Some(&json!("reset_elapsed"))
            || ms.is_some_and(|m| m <= now);
        if !elapsed {
            return;
        }
        let mark = ms.unwrap_or(0.0);
        reset_ms = Some(reset_ms.map_or(mark, |r| r.min(mark)));
    };
    let headers = js::get(unified, "headers");
    if truthy(headers) && headers.is_some_and(|h| h.is_object() || h.is_array()) {
        for k in ["5h", "7d", "7d_oi"] {
            consider(js::get(headers, k));
        }
    }
    consider(js::get(unified, "7d_oi"));
    reset_ms
}

/// `latestUsageSampleMs(account)`: newest real quota sample (a Messages header read or an official hop).
pub fn latest_usage_sample_ms(account: &Value) -> Option<f64> {
    let empty = json!({});
    let unified = first_truthy(&[account.get("unified")]).unwrap_or(&empty);
    let u = Some(unified);
    let mut times: Vec<Value> = vec![
        js::get(js::get(u, "headers"), "sampled_at")
            .cloned()
            .unwrap_or(Value::Null),
        js::get(account.get("last_probe"), "at")
            .cloned()
            .unwrap_or(Value::Null),
        js::get(js::get(u, "last_probe"), "at")
            .cloned()
            .unwrap_or(Value::Null),
        js::get(js::get(u, "last_probe"), "probed_at")
            .cloned()
            .unwrap_or(Value::Null),
    ];
    for l in QUOTA_WINDOWS {
        if has_window_data(js::get(js::get(u, "headers"), l)) {
            times.push(quota_observation_at(u, "headers", l));
        }
        if has_window_data(js::get(js::get(u, "official"), l)) {
            times.push(quota_observation_at(u, "official", l));
        }
    }
    let mut latest: Option<f64> = None;
    for t in &times {
        if let Some(at) = parse_date(Some(t)) {
            // `Math.max(null, at)`: null is 0.
            latest = Some(latest.unwrap_or(0.0).max(at));
        }
    }
    latest
}

/// `isUsageProbeDue(account, { now, staleMs, active, vm })` → `(due, reason)`.
pub fn is_usage_probe_due(
    account: &Value,
    now: f64,
    stale_ms: Option<f64>,
    active: bool,
    vm: Option<&Value>,
) -> (bool, &'static str) {
    let empty = json!({});
    let unified = first_truthy(&[account.get("unified")]).unwrap_or(&empty);
    let u = Some(unified);
    let g = |k: &str| unified.get(k);
    if usage_probe_backoff_remaining_ms(u, now) > 0.0 {
        return (false, "usage_backoff");
    }
    let vm_source = tier_source_of(vm, "").to_lowercase();
    let unified_source = js::str_or_empty(g("account_tier_source")).to_lowercase();
    let unconfirmed = vm_source == "default"
        && unified_source != "profile"
        && unified_source != "usage"
        && g("usage_has_fable").is_none_or(Value::is_null);
    let fable = first_truthy(&[g("fable")]).unwrap_or(&empty);
    let last_probe_at = |with_fable: bool| {
        let mut v = vec![
            js::get(account.get("last_probe"), "at"),
            js::get(g("last_probe"), "at"),
            js::get(g("last_probe"), "probed_at"),
        ];
        if with_fable {
            v.push(g("fable_probe_attempted_at"));
            v.push(js::get(g("fable"), "probed_at"));
        }
        parse_date(js::or(&v))
    };
    if let Some(stopped) = vm.and_then(restarted_organization_at)
        && last_probe_at(false)
            .is_none_or(|at| at < stopped || now - at >= STALE_USAGE_PROBE_GAP_MS)
    {
        return (true, "organization_recheck");
    }
    if unconfirmed && should_probe_fable(fable, unified, None, now) {
        match last_probe_at(true) {
            None => return (true, "unconfirmed_tier"),
            Some(at) if now - at >= STALE_USAGE_PROBE_GAP_MS => return (true, "unconfirmed_tier"),
            _ => {}
        }
    }
    if js::str_or_empty(g("account_tier")).to_lowercase() == "pro"
        && should_probe_fable(fable, unified, Some(&json!("pro")), now)
    {
        let at = parse_date(js::or(&[
            g("fable_probe_attempted_at"),
            js::get(g("fable"), "probed_at"),
        ]));
        match at {
            None => return (true, "pro_tier_recheck"),
            Some(at) if now - at >= 60.0 * 60_000.0 => return (true, "pro_tier_recheck"),
            _ => {}
        }
    }
    if let Some(stale) = stale_ms.filter(|s| active && s.is_finite() && *s > 0.0) {
        match latest_usage_sample_ms(account) {
            None => return (true, "sample_stale"),
            Some(s) if now - s >= stale => return (true, "sample_stale"),
            _ => {}
        }
    }
    let reset_ms = elapsed_extra_reset_ms(u, now);
    let probed_at = last_probe_at(false);
    let Some(reset_ms) = reset_ms else {
        if has_complete_quota_sample(u) {
            return (false, "list_passive_only");
        }
        if let Some(at) = last_probe_at(true) {
            if now - at < STALE_USAGE_PROBE_GAP_MS {
                return (false, "probed_recently");
            }
        }
        return (
            true,
            if has_any_quota_sample(u) {
                "quota_observation_incomplete"
            } else {
                "never_sampled_official"
            },
        );
    };
    if let Some(p) = probed_at {
        if p > reset_ms && now - p < STALE_USAGE_PROBE_GAP_MS {
            return (false, "probed_recently");
        }
    }
    (true, "extra_window_elapsed")
}

/// `resetProbeAt(account, vm, config, now)`: a stable deadline after an elapsed 5h reset (opt-in delay + jitter).
pub fn reset_probe_at(
    account: Option<&Value>,
    vm: &Value,
    cfg: &UsageProbeConfig,
    now: f64,
) -> Option<f64> {
    if cfg.reset_delay_sec == 0 && cfg.reset_jitter_sec == 0 {
        return None;
    }
    let empty = json!({});
    let unified = first_truthy(&[js::get(account, "unified")]).unwrap_or(&empty);
    let reset = parse_reset_ms(js::get(js::get(unified.get("headers"), "5h"), "reset"))?;
    if reset > now {
        return None;
    }
    let probe = first_truthy(&[js::get(account, "last_probe"), unified.get("last_probe")]);
    let probed = parse_date(js::or(&[js::get(probe, "at"), js::get(probe, "probed_at")]));
    if js::get(probe, "ok") == Some(&Value::Bool(true)) && probed.is_some_and(|p| p >= reset) {
        return None;
    }
    let id = js::to_string(js::or(&[
        js::get(account, "account_id"),
        js::get(vm.get("claude"), "account_uuid"),
        vm.get("account_uuid"),
        vm.get("id"),
    ]));
    let text = format!(
        "[{},{}]",
        serde_json::to_string(&id).unwrap_or_default(),
        js::number_to_string(reset)
    );
    let digest = Sha256::digest(text.as_bytes());
    let hash = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) as i64;
    let jitter = hash % (cfg.reset_jitter_sec + 1);
    Some(reset + ((cfg.reset_delay_sec + jitter) * 1000) as f64)
}

// ---------------------------------------------------------------------------------------------------------
// The monitor.

/// What the monitor needs from its host (vm2d).
#[async_trait]
pub trait UsageMonitorHost: Send + Sync {
    /// `listVms(project)` (all slot summaries; the monitor filters targets). Async: a Codex
    /// summary overlays the slot's `codex_slot_runtime` row (`mergeVmRuntime`).
    async fn list_vms(&self) -> Vec<Value>;
    /// `accountForUsageProbe(vm)`.
    fn account_for_vm(&self, vm: &Value) -> Option<Value>;
    /// `usageProbeActive(vm, account)`.
    fn is_active(&self, vm: &Value, account: Option<&Value>) -> bool;
    /// `accountQuota.persistEffectiveWindows(id)` + `poolScheduler.syncQuotaSchedule(vm, account)`.
    fn reconcile(&self, vm: &Value, account: Option<&Value>);
    /// `panel.buildProbeOne({ id: vm.id, ... })` → its result object.
    async fn probe_one(&self, vm: &Value) -> Value;
    /// IPv6 egress switch for `vmHasProxyPath`.
    fn ipv6_enabled(&self) -> bool;
    fn now_ms(&self) -> i64 {
        js::now_ms()
    }
    fn warn(&self, _msg: &str) {}
}

const MAX_QUEUED_PROBES: usize = 64;
const PROBE_BACKOFF_BASE_MS: i64 = 60_000;
const MAX_POST_IMPORT_RETRIES: u32 = 3;

#[derive(Clone, Copy)]
struct Backoff {
    failures: u32,
    until: i64,
}

struct Workers {
    running: i64,
    queue: VecDeque<oneshot::Sender<()>>,
}

/// A detached run's answer, shared by every caller that joined it.
type Flight = watch::Receiver<Option<Value>>;

async fn await_flight(mut rx: Flight) -> Value {
    let got = rx.wait_for(Option::is_some).await.map(|v| v.clone());
    match got {
        Ok(v) => v.unwrap_or(Value::Null),
        Err(_) => rx.borrow().clone().unwrap_or(Value::Null),
    }
}

struct Inner {
    host: Arc<dyn UsageMonitorHost>,
    config: Mutex<UsageProbeConfig>,
    probing: Mutex<HashMap<String, Flight>>,
    backoff: Mutex<HashMap<String, Backoff>>,
    retries: Mutex<HashMap<String, JoinHandle<()>>>,
    workers: Mutex<Workers>,
    last_run: Mutex<Option<Value>>,
    run_flight: Mutex<Option<Flight>>,
    timer: Mutex<Option<JoinHandle<()>>>,
    retry_base_ms: i64,
}

/// `createUsageProbeMonitor(opts)`.
#[derive(Clone)]
pub struct UsageProbeMonitor {
    inner: Arc<Inner>,
}

impl UsageProbeMonitor {
    pub fn new(
        host: Arc<dyn UsageMonitorHost>,
        config: Option<&Value>,
        retry_base_ms: Option<i64>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                host,
                config: Mutex::new(normalize_usage_probe_config(config)),
                probing: Mutex::new(HashMap::new()),
                backoff: Mutex::new(HashMap::new()),
                retries: Mutex::new(HashMap::new()),
                workers: Mutex::new(Workers {
                    running: 0,
                    queue: VecDeque::new(),
                }),
                last_run: Mutex::new(None),
                run_flight: Mutex::new(None),
                timer: Mutex::new(None),
                retry_base_ms: retry_base_ms
                    .filter(|b| *b > 0)
                    .unwrap_or(PROBE_BACKOFF_BASE_MS),
            }),
        }
    }

    pub fn config(&self) -> UsageProbeConfig {
        self.inner.config.lock().clone()
    }

    /// `getSnapshot()` (the last `runOnce` result).
    pub fn snapshot(&self) -> Option<Value> {
        self.inner.last_run.lock().clone()
    }

    async fn list_targets(&self) -> Vec<Value> {
        let ipv6 = self.inner.host.ipv6_enabled();
        self.inner
            .host
            .list_vms()
            .await
            .into_iter()
            .filter(|vm| is_usage_probe_target(vm, ipv6))
            .collect()
    }

    fn now(&self) -> i64 {
        self.inner.host.now_ms()
    }

    /// `takeWorker()`: `Some(None)` = run now, `Some(Some(rx))` = queued, `None` = queue full.
    fn take_worker(&self) -> Option<Option<oneshot::Receiver<()>>> {
        let concurrency = self.inner.config.lock().concurrency;
        let mut w = self.inner.workers.lock();
        if w.running < concurrency {
            w.running += 1;
            return Some(None);
        }
        if w.queue.len() >= MAX_QUEUED_PROBES {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        w.queue.push_back(tx);
        Some(Some(rx))
    }

    fn give_worker(&self) {
        let mut w = self.inner.workers.lock();
        while let Some(next) = w.queue.pop_front() {
            if next.send(()).is_ok() {
                return;
            }
        }
        w.running -= 1;
    }

    fn clear_retry_timer(&self, id: &str) {
        if let Some(h) = self.inner.retries.lock().remove(id) {
            h.abort();
        }
    }

    fn record_failure(&self, id: &str, reason: &str) {
        let (failures, delay, until) = {
            let mut b = self.inner.backoff.lock();
            let failures = b.get(id).map_or(0, |e| e.failures) + 1;
            let delay = ((self.inner.retry_base_ms as f64) * 2f64.powi(failures as i32 - 1))
                .min(STALE_USAGE_PROBE_GAP_MS) as i64;
            let until = self.now() + delay;
            b.insert(id.to_owned(), Backoff { failures, until });
            (failures, delay, until)
        };
        self.schedule_post_import_retry(id, reason, failures, delay, until);
    }

    fn schedule_post_import_retry(
        &self,
        vm_id: &str,
        reason: &str,
        failures: u32,
        delay_ms: i64,
        until: i64,
    ) {
        if reason != "post_import" && reason != "post_import_retry" {
            return;
        }
        self.clear_retry_timer(vm_id);
        if failures > MAX_POST_IMPORT_RETRIES {
            return;
        }
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        let id = vm_id.to_owned();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms.max(0) as u64)).await;
            let Some(inner) = weak.upgrade() else { return };
            let me = UsageProbeMonitor { inner };
            me.inner.retries.lock().remove(&id);
            let Some(current) = me
                .list_targets()
                .await
                .into_iter()
                .find(|v| js::str_or_empty(v.get("id")) == id)
            else {
                return;
            };
            let src = tier_source_of(Some(&current), "default").to_lowercase();
            if src == "profile" || src == "usage" {
                return;
            }
            let now = me.now();
            {
                let mut b = me.inner.backoff.lock();
                if b.get(&id).is_some_and(|e| e.until == until) && now + 50 >= until {
                    b.insert(
                        id.clone(),
                        Backoff {
                            failures,
                            until: now,
                        },
                    );
                }
            }
            let _ = me.probe_vm(&current, "post_import_retry").await;
        });
        self.inner.retries.lock().insert(vm_id.to_owned(), handle);
    }

    /// `probeVm(vm, reason)`: one hop per slot (joined), backoff, bounded workers, timeout.
    pub async fn probe_vm(&self, vm: &Value, reason: &str) -> Value {
        let id = js::str_or_empty(vm.get("id"));
        let rx = {
            let mut p = self.inner.probing.lock();
            if let Some(rx) = p.get(&id) {
                rx.clone()
            } else {
                if let Some(b) = self.inner.backoff.lock().get(&id) {
                    if b.until > self.now() {
                        return json!({ "vm_id": id, "ok": false, "reason": "probe_backoff", "source": null });
                    }
                }
                let Some(worker) = self.take_worker() else {
                    return json!({ "vm_id": id, "ok": false, "reason": "probe_queue_full", "source": null });
                };
                let (tx, rx) = watch::channel(None);
                p.insert(id.clone(), rx.clone());
                // The hop runs detached: a dropped caller never cancels it (Node cannot either).
                let me = self.clone();
                let vm = vm.clone();
                let reason = reason.to_owned();
                let id2 = id.clone();
                tokio::spawn(async move {
                    if let Some(rx) = worker {
                        let _ = rx.await;
                    }
                    let out = me.run_probe(&vm, &id2, &reason).await;
                    me.give_worker();
                    let mut p = me.inner.probing.lock();
                    if p.get(&id2).is_some_and(|x| x.same_channel(&tx.subscribe())) {
                        p.remove(&id2);
                    }
                    drop(p);
                    let _ = tx.send(Some(out));
                });
                rx
            }
        };
        await_flight(rx).await
    }

    async fn run_probe(&self, vm: &Value, id: &str, reason: &str) -> Value {
        let timeout_ms = self.inner.config.lock().timeout_ms.max(1) as u64;
        let host = Arc::clone(&self.inner.host);
        let vm2 = vm.clone();
        let hop = tokio::spawn(async move { host.probe_one(&vm2).await });
        match tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), hop).await {
            Ok(Ok(result)) => {
                let ok = result.is_object()
                    && result.get("ok") != Some(&Value::Bool(false))
                    && js::get(result.get("data"), "ok") != Some(&Value::Bool(false))
                    && js::get(result.get("body"), "ok") != Some(&Value::Bool(false))
                    // `!(Number(status) >= 400)`: NaN passes.
                    && js::to_number(result.get("status")).partial_cmp(&400.0)
                        .is_none_or(|o| o == std::cmp::Ordering::Less);
                if ok {
                    self.inner.backoff.lock().remove(id);
                    self.clear_retry_timer(id);
                } else {
                    self.record_failure(id, reason);
                }
                let source = js::or(&[result.get("source"), js::get(result.get("data"), "source")])
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(if ok {
                        json!("oauth-usage")
                    } else {
                        Value::Null
                    });
                json!({ "vm_id": id, "ok": ok, "reason": reason, "source": if ok { source } else { Value::Null } })
            }
            Ok(Err(_)) => {
                self.record_failure(id, reason);
                json!({ "vm_id": id, "ok": false, "reason": reason, "source": null, "error": "probe_failed" })
            }
            Err(_) => {
                self.record_failure(id, reason);
                json!({ "vm_id": id, "ok": false, "reason": reason, "source": null, "error": "probe_timeout" })
            }
        }
    }

    /// `probeNow(vmId, reason)`: event-driven hop (unknown 429, post-import), same single flight and bounds.
    pub async fn probe_now(&self, vm_id: &str, reason: &str) -> Value {
        let Some(vm) = self
            .list_targets()
            .await
            .into_iter()
            .find(|v| js::str_or_empty(v.get("id")) == vm_id)
        else {
            return json!({ "vm_id": vm_id, "ok": false, "reason": "not_target", "source": null });
        };
        self.probe_vm(&vm, reason).await
    }

    /// `runOnce()`: one pass over the targets (single flight).
    pub async fn run_once(&self) -> Value {
        let rx = {
            let mut f = self.inner.run_flight.lock();
            match f.as_ref() {
                Some(rx) => rx.clone(),
                None => {
                    let (tx, rx) = watch::channel(None);
                    *f = Some(rx.clone());
                    let me = self.clone();
                    tokio::spawn(async move {
                        let out = me.run_pass().await;
                        *me.inner.last_run.lock() = Some(out.clone());
                        let mut f = me.inner.run_flight.lock();
                        if f.as_ref().is_some_and(|x| x.same_channel(&tx.subscribe())) {
                            *f = None;
                        }
                        drop(f);
                        let _ = tx.send(Some(out));
                    });
                    rx
                }
            }
        };
        await_flight(rx).await
    }

    async fn run_pass(&self) -> Value {
        let started = self.now();
        let targets = self.list_targets().await;
        let ids: std::collections::HashSet<String> = targets
            .iter()
            .map(|v| js::str_or_empty(v.get("id")))
            .collect();
        self.inner
            .backoff
            .lock()
            .retain(|id, e| ids.contains(id) || e.until > started);
        let cfg = self.config();
        let stale_ms = (cfg.stale_sec * 1000) as f64;
        let mut items: Vec<Value> = Vec::new();
        let mut due: Vec<(Value, &'static str)> = Vec::new();
        for vm in &targets {
            let account = self.inner.host.account_for_vm(vm);
            self.inner.host.reconcile(vm, account.as_ref());
            let active = self.inner.host.is_active(vm, account.as_ref());
            let empty = json!({});
            let (is_due, reason) = is_usage_probe_due(
                account.as_ref().unwrap_or(&empty),
                self.now() as f64,
                Some(stale_ms),
                active,
                Some(vm),
            );
            let id = js::str_or_empty(vm.get("id"));
            if !is_due {
                items.push(
                    json!({ "vm_id": id, "ok": true, "reason": "reconcile_extra", "source": null }),
                );
                continue;
            }
            let now = self.now() as f64;
            if let Some(next) = reset_probe_at(account.as_ref(), vm, &cfg, now).filter(|n| *n > now)
            {
                items.push(json!({
                    "vm_id": id,
                    "ok": true,
                    "reason": "reset_probe_delay",
                    "source": null,
                    "next_probe_at": js::iso_from_ms(next as i64),
                }));
                continue;
            }
            due.push((vm.clone(), reason));
        }
        let n_due = due.len();
        // `Promise.all`: every due hop starts before any is awaited.
        let handles: Vec<_> = due
            .iter()
            .map(|(vm, reason)| {
                let me = self.clone();
                let vm = vm.clone();
                let reason = *reason;
                tokio::spawn(async move { me.probe_vm(&vm, reason).await })
            })
            .collect();
        for h in handles {
            items.push(h.await.unwrap_or(Value::Null));
        }
        let end = self.now();
        json!({
            "at": js::iso_from_ms(end),
            "duration_ms": end - started,
            "due": n_due,
            "items": items,
        })
    }

    /// `stop()`: timer and post-import retries.
    pub fn stop(&self) {
        if let Some(t) = self.inner.timer.lock().take() {
            t.abort();
        }
        for (_, h) in self.inner.retries.lock().drain() {
            h.abort();
        }
    }

    /// `start({ immediate })`.
    pub fn start(&self, immediate: bool) -> Value {
        self.stop();
        let cfg = self.config();
        if !cfg.enabled {
            return json!({ "started": false, "reason": "disabled" });
        }
        let weak = Arc::downgrade(&self.inner);
        let interval = std::time::Duration::from_secs(cfg.interval_sec.max(1) as u64);
        let run_now = immediate && cfg.run_on_start;
        let handle = tokio::spawn(async move {
            if run_now {
                if let Some(inner) = weak.upgrade() {
                    let me = UsageProbeMonitor { inner };
                    tokio::spawn(async move {
                        let _ = me.run_once().await;
                    });
                }
            }
            loop {
                tokio::time::sleep(interval).await;
                let Some(inner) = weak.upgrade() else { return };
                let me = UsageProbeMonitor { inner };
                tokio::spawn(async move {
                    let _ = me.run_once().await;
                });
            }
        });
        *self.inner.timer.lock() = Some(handle);
        json!({ "started": true, "interval_sec": cfg.interval_sec, "run_on_start": cfg.run_on_start })
    }

    /// `setConfig(next, { restart })`.
    pub fn set_config(&self, next: Option<&Value>, restart: bool) -> UsageProbeConfig {
        let cfg = normalize_usage_probe_config(next);
        *self.inner.config.lock() = cfg.clone();
        if restart {
            self.start(false);
        }
        cfg
    }

    /// Whether the timer is running (for tests and the leader task).
    pub fn running(&self) -> bool {
        self.inner
            .timer
            .lock()
            .as_ref()
            .is_some_and(|h| !h.is_finished())
    }
}
