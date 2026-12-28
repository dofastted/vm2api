//! Gemini `/usage` quota probe monitor (gemini/usage-probe-monitor.mjs) and its panel wiring
//! (`createGeminiPanelUsageProbeMonitor`, routes.mjs:2650-2740).
//!
//! Single flight per account (a probe already running for an id is shared), a concurrency
//! semaphore re-read from the routing policy, exponential backoff for automatic runs (30 s
//! doubling to 30 min; a manual probe clears it), a per-probe timeout
//! (`gemini_usage_probe_timeout`), and one batch run at a time (`runNow`).
//!
//! Scheduling: Node arms a `setTimeout(interval)` on leader activation and after every run,
//! and re-arms on routing changes. Here [`UsageProbeMonitor::tick`] is driven by a 1 s
//! leader-only vm2-jobs job and keeps the same timeline (see DIFFERENCES.md).

use crate::jsv::{iso, to_js_string, trim, truthy};
use async_trait::async_trait;
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::oneshot;

pub const BACKOFF_BASE_MS: i64 = 30_000;
pub const BACKOFF_MAX_MS: i64 = 30 * 60_000;
const HARD_DOWN: &[&str] = &["stopped", "dead", "error", "disabled"];

/// `normalizeGeminiRouting(raw).pool` usage-probe policy.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbePolicy {
    pub interval_secs: i64,
    pub concurrency: usize,
    pub timeout_ms: i64,
    pub account_ids: Vec<String>,
}

impl ProbePolicy {
    /// From the whole routing view (`raw?.gemini || raw`).
    pub fn from_routing(routing: &Value) -> Self {
        let raw = match routing.get("gemini") {
            Some(g) if truthy(g) => g,
            _ => routing,
        };
        let normalized = vm2_core::routing::normalize::normalize_gemini_routing(Some(raw));
        let pool = &normalized["pool"];
        let n = |k: &str, d: i64| pool.get(k).and_then(Value::as_f64).map_or(d, |x| x as i64);
        Self {
            interval_secs: n("usage_probe_interval_secs", 60),
            concurrency: n("usage_probe_concurrency", 2).max(1) as usize,
            timeout_ms: n("usage_probe_timeout_ms", 20_000),
            account_ids: pool
                .get("usage_probe_account_ids")
                .and_then(Value::as_array)
                .map(|l| {
                    l.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    pub fn to_json(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("interval_secs".into(), Value::from(self.interval_secs));
        m.insert("concurrency".into(), Value::from(self.concurrency));
        m.insert("timeout_ms".into(), Value::from(self.timeout_ms));
        m.insert(
            "account_ids".into(),
            Value::Array(
                self.account_ids
                    .iter()
                    .map(|s| Value::from(s.as_str()))
                    .collect(),
            ),
        );
        m
    }
}

/// `isGeminiUsageProbeTarget(env, { accountIds, ignoreWhitelist })`.
pub fn is_usage_probe_target(env: &Value, account_ids: &[String], ignore_whitelist: bool) -> bool {
    if !matches!(env, Value::Object(_) | Value::Array(_)) {
        return false;
    }
    let id = env
        .get("id")
        .and_then(Value::as_str)
        .map(trim)
        .unwrap_or("");
    if id.is_empty() {
        return false;
    }
    let s = |v: Option<&Value>, d: &str| match v {
        Some(x) if truthy(x) => to_js_string(x),
        _ => d.to_owned(),
    };
    if s(env.get("auth_method"), "oauth").to_lowercase() != "oauth" {
        return false;
    }
    if s(env.get("auth_state"), "").to_lowercase() != "authorized" {
        return false;
    }
    if env.get("disabled") == Some(&Value::Bool(true))
        || env.get("schedulable") == Some(&Value::Bool(false))
    {
        return false;
    }
    match env.get("unschedulable") {
        Some(u @ Value::Object(_)) if u.get("reason").is_some_and(truthy) => return false,
        Some(Value::Array(_)) => {}
        Some(Value::String(t)) if !trim(t).is_empty() => return false,
        _ => {}
    }
    let status = s(env.get("status"), "").to_lowercase();
    if !status.is_empty() && HARD_DOWN.contains(&status.as_str()) {
        return false;
    }
    if env.get("proxy_ready") == Some(&Value::Bool(false)) {
        return false;
    }
    match env.get("proxy_id").and_then(Value::as_str) {
        Some(p) if !trim(p).is_empty() => {}
        _ => return false,
    }
    let account = env.get("account");
    if vm2_catalog::gemini_policy::quota_admission::is_gemini_quota_unprobeable(account) {
        return false;
    }
    if !ignore_whitelist && !account_ids.is_empty() && !account_ids.iter().any(|a| a == id) {
        return false;
    }
    true
}

/// What a probe returns (`probeOne` resolves with this; `Err` = it threw).
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeError {
    pub code: String,
    pub stage: Option<String>,
}

/// The monitor's collaborators (`listEnvironments`, `getEnvironment`, `probeOne`).
#[async_trait]
pub trait ProbeBackend: Send + Sync {
    fn policy(&self) -> ProbePolicy;
    fn publish_usage(&self) {}
    async fn list_environments(&self) -> Result<Vec<Value>, ProbeError>;
    /// `getEnvironment(id)`; `Ok(None)` = falsy.
    async fn get_environment(&self, id: &str) -> Result<Option<Value>, ProbeError>;
    async fn probe_one(
        &self,
        env: &Value,
        timeout_ms: i64,
        manual: bool,
    ) -> Result<Value, ProbeError>;
}

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;
type SharedOutcome = Shared<BoxFuture<'static, Value>>;

#[derive(Clone, Debug)]
struct Backoff {
    failures: i64,
    until: i64,
    last_error: String,
}

#[derive(Default)]
struct Sem {
    active: usize,
    waiters: VecDeque<oneshot::Sender<()>>,
}

#[derive(Default)]
struct State {
    started: bool,
    next_run_at: Option<i64>,
    last_tick: Option<i64>,
    armed_interval: i64,
    next_seq: u64,
    active_run: Option<(u64, SharedOutcome)>,
    last_run: Option<Value>,
    in_flight: Vec<(String, u64, SharedOutcome)>,
    backoff: Vec<(String, Backoff)>,
}

struct SemGuard<'a>(&'a UsageProbeMonitor);

impl Drop for SemGuard<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

struct InflightProbeGuard {
    monitor: Arc<UsageProbeMonitor>,
    id: String,
    seq: u64,
}

impl Drop for InflightProbeGuard {
    fn drop(&mut self) {
        self.monitor
            .state
            .lock()
            .in_flight
            .retain(|(k, s, _)| !(*k == self.id && *s == self.seq));
    }
}

struct ActiveRunGuard {
    monitor: Arc<UsageProbeMonitor>,
    seq: u64,
}

impl Drop for ActiveRunGuard {
    fn drop(&mut self) {
        let mut st = self.monitor.state.lock();
        if st.active_run.as_ref().is_some_and(|(s, _)| *s == self.seq) {
            st.active_run = None;
        }
    }
}

pub struct UsageProbeMonitor {
    backend: Arc<dyn ProbeBackend>,
    now: Clock,
    state: Mutex<State>,
    sem: Mutex<Sem>,
}

fn err_code_of(v: Option<&Value>, fallback: &str) -> String {
    match v
        .and_then(|x| x.get("code"))
        .and_then(Value::as_str)
        .map(trim)
    {
        Some(c) if !c.is_empty() => c.to_owned(),
        _ => fallback.to_owned(),
    }
}

impl UsageProbeMonitor {
    pub fn new(backend: Arc<dyn ProbeBackend>, now: Clock) -> Arc<Self> {
        Arc::new(Self {
            backend,
            now,
            state: Mutex::new(State::default()),
            sem: Mutex::new(Sem::default()),
        })
    }

    fn now(&self) -> i64 {
        (self.now)()
    }

    async fn acquire(&self) {
        let rx = {
            let mut s = self.sem.lock();
            if s.active < self.backend.policy().concurrency {
                s.active += 1;
                return;
            }
            let (tx, rx) = oneshot::channel();
            s.waiters.push_back(tx);
            rx
        };
        let _ = rx.await;
    }

    fn release(&self) {
        let conc = self.backend.policy().concurrency;
        let mut s = self.sem.lock();
        s.active = s.active.saturating_sub(1);
        while s.active < conc {
            let Some(tx) = s.waiters.pop_front() else {
                break;
            };
            s.active += 1;
            if tx.send(()).is_err() {
                s.active -= 1;
            }
        }
    }

    fn record_failure(&self, id: &str, code: &str) -> Backoff {
        let mut st = self.state.lock();
        let failures = st
            .backoff
            .iter()
            .find(|(k, _)| k == id)
            .map_or(0, |(_, b)| b.failures)
            + 1;
        let delay =
            (BACKOFF_BASE_MS.saturating_mul(1i64 << (failures - 1).min(40))).min(BACKOFF_MAX_MS);
        let b = Backoff {
            failures,
            until: self.now() + delay,
            last_error: code.to_owned(),
        };
        match st.backoff.iter_mut().find(|(k, _)| k == id) {
            Some(slot) => slot.1 = b.clone(),
            None => st.backoff.push((id.to_owned(), b.clone())),
        }
        b
    }

    fn clear_backoff(&self, id: &str) {
        self.state.lock().backoff.retain(|(k, _)| k != id);
    }

    /// The body shared by `runSingleProbe` and `probeAccount` once the environment is known.
    async fn execute(
        self: &Arc<Self>,
        id: String,
        env: Value,
        manual: bool,
        reason: String,
        timeout_ms: i64,
        publish: bool,
    ) -> Value {
        self.acquire().await;
        let _sem_guard = SemGuard(self);
        let started = self.now();
        let backend = self.backend.clone();
        let probe = backend.probe_one(&env, timeout_ms, manual);
        let res = match tokio::time::timeout(
            std::time::Duration::from_millis(timeout_ms.max(0) as u64),
            probe,
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(ProbeError {
                code: "gemini_usage_probe_timeout".into(),
                stage: None,
            }),
        };
        let mut out = Map::new();
        out.insert("id".into(), Value::from(id.as_str()));
        let base = |out: &mut Map<String, Value>, ok: bool, dur: i64| {
            out.insert("ok".into(), Value::Bool(ok));
            out.insert("manual".into(), Value::Bool(manual));
            out.insert("reason".into(), Value::from(reason.as_str()));
            out.insert("duration_ms".into(), Value::from(dur));
        };
        match res {
            Ok(raw) if raw.get("ok") != Some(&Value::Bool(false)) => {
                self.clear_backoff(&id);
                base(&mut out, true, self.now() - started);
                out.insert("data".into(), raw);
            }
            Ok(raw) => {
                let err_src = match raw.get("error") {
                    Some(e) if truthy(e) => Some(e),
                    _ => Some(&raw),
                };
                let code = err_code_of(err_src, "gemini_usage_probe_failed");
                let b = self.record_failure(&id, &code);
                base(&mut out, false, self.now() - started);
                out.insert("error".into(), Value::from(code));
                out.insert("failures".into(), Value::from(b.failures));
                out.insert(
                    "backoff_until".into(),
                    Value::from(iso(b.until as f64).unwrap_or_default()),
                );
                if let Some(stage) = raw
                    .get("stage")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    out.insert("stage".into(), Value::from(stage));
                }
                out.insert("data".into(), raw);
            }
            Err(e) => {
                let code = if trim(&e.code).is_empty() {
                    "gemini_usage_probe_failed".to_owned()
                } else {
                    trim(&e.code).to_owned()
                };
                let b = self.record_failure(&id, &code);
                base(&mut out, false, self.now() - started);
                out.insert("error".into(), Value::from(code));
                out.insert("failures".into(), Value::from(b.failures));
                out.insert(
                    "backoff_until".into(),
                    Value::from(iso(b.until as f64).unwrap_or_default()),
                );
                if let Some(stage) = e.stage.filter(|s| !s.is_empty()) {
                    out.insert("stage".into(), Value::from(stage));
                }
            }
        }
        if publish && out.get("ok") == Some(&Value::Bool(true)) {
            backend.publish_usage();
        }
        Value::Object(out)
    }

    fn in_flight(&self, id: &str) -> Option<SharedOutcome> {
        self.state
            .lock()
            .in_flight
            .iter()
            .find(|(k, _, _)| k == id)
            .map(|(_, _, f)| f.clone())
    }

    fn start_probe(
        self: &Arc<Self>,
        env: Value,
        manual: bool,
        reason: &str,
        timeout_ms: Option<i64>,
        publish: bool,
    ) -> SharedOutcome {
        let id = env.get("id").filter(|v| truthy(v)).map(to_js_string);
        let reason = reason.to_owned();
        let Some(id) = id else {
            let mut m = Map::new();
            m.insert("id".into(), Value::Null);
            m.insert("ok".into(), Value::Bool(false));
            m.insert("reason".into(), Value::from(reason));
            m.insert("error".into(), Value::from("gemini_invalid_environment_id"));
            return futures_util::future::ready(Value::Object(m))
                .boxed()
                .shared();
        };
        if let Some(f) = self.in_flight(&id) {
            return f;
        }
        if manual {
            self.clear_backoff(&id);
        } else {
            let parked = self
                .state
                .lock()
                .backoff
                .iter()
                .find(|(k, _)| *k == id)
                .map(|(_, b)| b.clone());
            if let Some(b) = parked.filter(|b| b.until > self.now()) {
                let mut m = Map::new();
                m.insert("id".into(), Value::from(id));
                m.insert("ok".into(), Value::Bool(false));
                m.insert("skipped".into(), Value::Bool(true));
                m.insert("reason".into(), Value::from("backoff"));
                m.insert(
                    "backoff_until".into(),
                    Value::from(iso(b.until as f64).unwrap_or_default()),
                );
                m.insert("failures".into(), Value::from(b.failures));
                m.insert("error".into(), Value::from(b.last_error));
                return futures_util::future::ready(Value::Object(m))
                    .boxed()
                    .shared();
            }
        }
        let timeout = timeout_ms
            .filter(|t| *t > 0)
            .unwrap_or_else(|| self.backend.policy().timeout_ms);
        let me = self.clone();
        let id2 = id.clone();
        let fut =
            async move { me.execute(id2, env, manual, reason, timeout, publish).await }.boxed();
        self.track(&id, fut)
    }

    /// Registers `fut` as the in-flight probe of `id` and removes it once it settles.
    /// Runs on its own task so dropping the caller never leaves `in_flight` or the semaphore stuck.
    fn track(self: &Arc<Self>, id: &str, fut: BoxFuture<'static, Value>) -> SharedOutcome {
        let mut st = self.state.lock();
        if let Some((_, _, existing)) = st.in_flight.iter().find(|(k, _, _)| k == id) {
            return existing.clone();
        }
        st.next_seq = st.next_seq.wrapping_add(1).max(1);
        let seq = st.next_seq;
        let me = self.clone();
        let key = id.to_owned();
        let err_id = key.clone();
        // Registered in `st.in_flight` below before dropping `st`, so `InflightProbeGuard` always
        // observes and removes its own entry on normal exit or panic.
        let task = vm2_panel::swr::spawn_load(async move {
            let _guard = InflightProbeGuard {
                monitor: me,
                id: key,
                seq,
            };
            fut.await
        });
        let wrapped = async move {
            task.await.unwrap_or_else(|e| {
                serde_json::json!({
                    "id": err_id,
                    "ok": false,
                    "error": format!("gemini_usage_probe_panicked: {e}"),
                })
            })
        }
        .boxed()
        .shared();
        st.in_flight.push((id.to_owned(), seq, wrapped.clone()));
        wrapped
    }

    /// `probeAccount(envId, { force, reason, timeoutMs })` (no `env` option: looked up).
    pub fn probe_account(
        self: &Arc<Self>,
        env_id: &str,
        force: bool,
        reason: &str,
        timeout_ms: Option<i64>,
    ) -> SharedOutcome {
        let id = trim(env_id).to_owned();
        let manual = force;
        let reason = reason.to_owned();
        if id.is_empty() {
            let mut m = Map::new();
            m.insert("id".into(), Value::Null);
            m.insert("ok".into(), Value::Bool(false));
            m.insert("manual".into(), Value::Bool(true));
            m.insert("reason".into(), Value::from("manual"));
            m.insert("error".into(), Value::from("gemini_invalid_environment_id"));
            return futures_util::future::ready(Value::Object(m))
                .boxed()
                .shared();
        }
        if let Some(f) = self.in_flight(&id) {
            return f;
        }
        if manual {
            self.clear_backoff(&id);
        }
        let me = self.clone();
        let id2 = id.clone();
        let fut = async move {
            let fail = |code: String, stage: Option<String>| {
                let mut m = Map::new();
                m.insert("id".into(), Value::from(id2.as_str()));
                m.insert("ok".into(), Value::Bool(false));
                m.insert("manual".into(), Value::Bool(manual));
                m.insert("reason".into(), Value::from(reason.as_str()));
                if let Some(s) = stage.filter(|s| !s.is_empty()) {
                    m.insert("stage".into(), Value::from(s));
                }
                m.insert("error".into(), Value::from(code));
                Value::Object(m)
            };
            let env = match me.resolve_env(&id2).await {
                Err(e) => {
                    let code = if trim(&e.code).is_empty() {
                        "gemini_environment_not_found".to_owned()
                    } else {
                        trim(&e.code).to_owned()
                    };
                    return fail(code, e.stage);
                }
                Ok(None) => return fail("gemini_environment_not_found".into(), None),
                Ok(Some(env)) => env,
            };
            let timeout = timeout_ms
                .filter(|t| *t > 0)
                .unwrap_or_else(|| me.backend.policy().timeout_ms);
            me.execute(id2.clone(), env, manual, reason.clone(), timeout, true)
                .await
        }
        .boxed();
        self.track(&id, fut)
    }

    /// `resolveEnvById(id)`.
    async fn resolve_env(&self, id: &str) -> Result<Option<Value>, ProbeError> {
        if let Some(env) = self.backend.get_environment(id).await?.filter(truthy) {
            return Ok(Some(env));
        }
        let envs = self.backend.list_environments().await?;
        Ok(envs
            .into_iter()
            .find(|e| e.get("id").and_then(Value::as_str) == Some(id)))
    }

    /// `runNow({ reason, manual, accountIds, ignoreWhitelist, timeoutMs })`.
    pub fn run_now(
        self: &Arc<Self>,
        reason: &str,
        manual: bool,
        account_ids: Option<Vec<String>>,
    ) -> SharedOutcome {
        let mut st = self.state.lock();
        if let Some((_, r)) = st.active_run.as_ref() {
            return r.clone();
        }
        st.next_seq = st.next_seq.wrapping_add(1).max(1);
        let seq = st.next_seq;
        let me = self.clone();
        let reason = reason.to_owned();
        let err_reason = reason.clone();
        // Registered in `st.active_run` below before dropping `st`, so `ActiveRunGuard` always
        // clears it even when the caller disconnects or the task panics.
        let task = vm2_panel::swr::spawn_load(async move {
            let _guard = ActiveRunGuard {
                monitor: me.clone(),
                seq,
            };
            let started = me.now();
            let policy = me.backend.policy();
            let ids = account_ids.unwrap_or(policy.account_ids.clone());
            let envs = me.backend.list_environments().await.unwrap_or_default();
            {
                let all: Vec<&str> = envs
                    .iter()
                    .filter_map(|e| e.get("id").and_then(Value::as_str))
                    .collect();
                me.state
                    .lock()
                    .backoff
                    .retain(|(k, b)| all.contains(&k.as_str()) || b.until > started);
            }
            let targets: Vec<Value> = envs
                .into_iter()
                .filter(|e| is_usage_probe_target(e, &ids, false))
                .collect();
            let futs: Vec<SharedOutcome> = targets
                .iter()
                .map(|env| {
                    me.start_probe(env.clone(), manual, &reason, Some(policy.timeout_ms), false)
                })
                .collect();
            let items = futures_util::future::join_all(futs).await;
            let skipped = |v: &Value| v.get("skipped").is_some_and(truthy);
            let ok = |v: &Value| v.get("ok").is_some_and(truthy);
            // A scheduled pass reads all accounts. Publishing every successful sample
            // separately makes the topology owner re-fetch the full host list per account.
            if items.iter().any(ok) {
                me.backend.publish_usage();
            }
            let mut m = Map::new();
            m.insert(
                "at".into(),
                Value::from(iso(me.now() as f64).unwrap_or_default()),
            );
            m.insert("reason".into(), Value::from(reason.as_str()));
            m.insert("duration_ms".into(), Value::from(me.now() - started));
            m.insert("total_targets".into(), Value::from(targets.len()));
            m.insert(
                "probed".into(),
                Value::from(items.iter().filter(|i| !skipped(i)).count()),
            );
            m.insert(
                "succeeded".into(),
                Value::from(items.iter().filter(|i| ok(i)).count()),
            );
            m.insert(
                "failed".into(),
                Value::from(items.iter().filter(|i| !ok(i) && !skipped(i)).count()),
            );
            m.insert(
                "skipped".into(),
                Value::from(items.iter().filter(|i| skipped(i)).count()),
            );
            m.insert("items".into(), Value::Array(items));
            let summary = Value::Object(m);
            me.state.lock().last_run = Some(summary.clone());
            summary
        });
        let fut = async move {
            task.await.unwrap_or_else(|e| {
                serde_json::json!({
                    "ok": false,
                    "reason": err_reason,
                    "error": format!("gemini_usage_run_panicked: {e}"),
                })
            })
        }
        .boxed()
        .shared();
        st.active_run = Some((seq, fut.clone()));
        fut
    }

    /// Leader-only 1 s tick: (re)arms the timer on activation and on interval changes, runs the
    /// scheduled batch when due.
    pub async fn tick(self: &Arc<Self>) {
        let now = self.now();
        let policy = self.backend.policy();
        let due = {
            let mut st = self.state.lock();
            let resumed = st.last_tick.is_none_or(|t| now - t > 3_000);
            st.last_tick = Some(now);
            if resumed || !st.started {
                st.started = true;
                st.armed_interval = policy.interval_secs;
                st.next_run_at =
                    (policy.interval_secs > 0).then_some(now + policy.interval_secs * 1000);
                false
            } else if st.armed_interval != policy.interval_secs {
                st.armed_interval = policy.interval_secs;
                st.next_run_at =
                    (policy.interval_secs > 0).then_some(now + policy.interval_secs * 1000);
                false
            } else {
                st.next_run_at.is_some_and(|t| now >= t)
            }
        };
        if !due {
            return;
        }
        self.state.lock().next_run_at = None;
        let _ = self.run_now("scheduled", false, None).await;
        let now = self.now();
        let interval = self.backend.policy().interval_secs;
        let mut st = self.state.lock();
        st.last_tick = Some(now);
        st.armed_interval = interval;
        st.next_run_at = (interval > 0).then_some(now + interval * 1000);
    }

    /// `stop()` (leader stop).
    pub fn stop(&self) {
        let mut st = self.state.lock();
        st.started = false;
        st.next_run_at = None;
        st.last_tick = None;
    }

    /// `getStatus()`.
    pub fn status(&self) -> Map<String, Value> {
        let policy = self.backend.policy();
        let now = self.now();
        let st = self.state.lock();
        let active: Vec<Value> = st
            .backoff
            .iter()
            .filter(|(_, b)| b.until > now)
            .map(|(id, b)| {
                let mut m = Map::new();
                m.insert("id".into(), Value::from(id.as_str()));
                m.insert("failures".into(), Value::from(b.failures));
                m.insert(
                    "until".into(),
                    Value::from(iso(b.until as f64).unwrap_or_default()),
                );
                m.insert("last_error".into(), Value::from(b.last_error.as_str()));
                Value::Object(m)
            })
            .collect();
        let mut m = Map::new();
        m.insert("started".into(), Value::Bool(st.started));
        m.insert(
            "polling".into(),
            Value::Bool(st.started && policy.interval_secs > 0),
        );
        m.insert(
            "running".into(),
            Value::Bool(st.active_run.is_some() || !st.in_flight.is_empty()),
        );
        m.insert("active_workers".into(), Value::from(self.sem.lock().active));
        m.insert(
            "in_flight_ids".into(),
            Value::Array(
                st.in_flight
                    .iter()
                    .map(|(k, _, _)| Value::from(k.as_str()))
                    .collect(),
            ),
        );
        for (k, v) in policy.to_json() {
            m.insert(k, v);
        }
        m.insert(
            "next_run_at".into(),
            st.next_run_at
                .and_then(|t| iso(t as f64))
                .map_or(Value::Null, Value::from),
        );
        m.insert(
            "last_run".into(),
            st.last_run.clone().unwrap_or(Value::Null),
        );
        m.insert("backoff_count".into(), Value::from(active.len()));
        m.insert("backoff".into(), Value::Array(active));
        m
    }
}

#[tokio::test]
async fn usage_pass_publishes_once_and_single_probe_publishes_immediately() {
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Host(AtomicUsize);
    #[async_trait]
    impl ProbeBackend for Host {
        fn policy(&self) -> ProbePolicy {
            ProbePolicy::from_routing(&json!({}))
        }
        fn publish_usage(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        async fn list_environments(&self) -> Result<Vec<Value>, ProbeError> {
            Ok((0..123).map(|i| json!({"id":format!("gem-{i}"),"auth_state":"authorized","proxy_id":"px-1"})).collect())
        }
        async fn get_environment(&self, id: &str) -> Result<Option<Value>, ProbeError> {
            Ok(Some(json!({"id":id})))
        }
        async fn probe_one(&self, _: &Value, _: i64, _: bool) -> Result<Value, ProbeError> {
            Ok(json!({"ok":true}))
        }
    }
    let host = Arc::new(Host(AtomicUsize::new(0)));
    let monitor = UsageProbeMonitor::new(host.clone(), Arc::new(|| 0));
    let summary = monitor.run_now("scheduled", false, None).await;
    assert_eq!(summary["succeeded"], 123);
    assert_eq!(host.0.load(Ordering::Relaxed), 1);
    let single = monitor.probe_account("gem-0", true, "manual", None).await;
    assert_eq!(single["ok"], true);
    assert_eq!(host.0.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn dropped_caller_still_finishes_probe_and_clears_inflight_and_active_run() {
    use serde_json::json;

    struct BlockingHost {
        entered: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Arc<tokio::sync::Notify>,
    }
    #[async_trait]
    impl ProbeBackend for BlockingHost {
        fn policy(&self) -> ProbePolicy {
            ProbePolicy::from_routing(&json!({}))
        }
        fn publish_usage(&self) {}
        async fn list_environments(&self) -> Result<Vec<Value>, ProbeError> {
            Ok(vec![
                json!({"id":"gem-0","auth_state":"authorized","proxy_id":"px-1"}),
            ])
        }
        async fn get_environment(&self, id: &str) -> Result<Option<Value>, ProbeError> {
            Ok(Some(
                json!({"id":id,"auth_state":"authorized","proxy_id":"px-1"}),
            ))
        }
        async fn probe_one(&self, _: &Value, _: i64, _: bool) -> Result<Value, ProbeError> {
            if let Some(tx) = self.entered.lock().take() {
                let _ = tx.send(());
            }
            self.release.notified().await;
            Ok(json!({"ok":true}))
        }
    }

    // 1. Single probe whose caller drops mid-flight must still release its sem permit and clear in_flight.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let host = Arc::new(BlockingHost {
        entered: parking_lot::Mutex::new(Some(entered_tx)),
        release: release.clone(),
    });
    let monitor = UsageProbeMonitor::new(host.clone(), Arc::new(|| 0));
    let caller = {
        let m = monitor.clone();
        tokio::spawn(async move {
            let _ = m.probe_account("gem-0", true, "manual", None).await;
        })
    };
    entered_rx.await.expect("probe entered");
    caller.abort();
    let _ = caller.await;
    release.notify_waiters();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while !monitor.state.lock().in_flight.is_empty() || monitor.sem.lock().active != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "dropped probe caller leaked in_flight or semaphore slot"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // 2. Batch run_now whose caller drops mid-flight must still clear active_run.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    *host.entered.lock() = Some(entered_tx);
    let batch_caller = {
        let m = monitor.clone();
        tokio::spawn(async move {
            let _ = m.run_now("manual", true, None).await;
        })
    };
    entered_rx.await.expect("batch run entered probe");
    batch_caller.abort();
    let _ = batch_caller.await;
    release.notify_waiters();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while monitor.state.lock().active_run.is_some()
        || !monitor.state.lock().in_flight.is_empty()
        || monitor.sem.lock().active != 0
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "dropped run_now caller left active_run stuck forever"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}
