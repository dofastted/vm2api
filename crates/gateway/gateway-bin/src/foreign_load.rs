//! Blue/green overlap: the draining controller's live load as seen by the new leader
//! (`pool/foreign-load.mjs`). The draining side rewrites `<data>/run/handover-load.json`
//! (`{"at":<ms>,"load":{accounts,families,vms,quota,keys,seats}}`) every second when the load changes
//! and every 5 s as a heartbeat; the leader folds the difference into its own counters and takes it out
//! again when the peer is gone. Same file, same timings, same fresh/stale/gone rules as Node.

use crate::events::{self, EventSink};
use parking_lot::Mutex;
use scheduler_core::SchedulerEngine;
use scheduler_proto::NodeType;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vm2_core::jscompat_local::json::{js_keys, parse, stringify};
use vm2_core::jscompat_local::time::now_millis;
use vm2_core::jscompat_local::value::to_number;

/// `foreignLoadPath(dataDir)`.
pub fn foreign_load_path(data_dir: &Path) -> PathBuf {
    data_dir.join("run").join("handover-load.json")
}

/// `count(n)`: positive finite → floor, else 0.
fn count(v: Option<&Value>) -> i64 {
    let n = to_number(v);
    if n.is_finite() && n > 0.0 {
        n.floor() as i64
    } else {
        0
    }
}

/// The empty load (`EMPTY`).
pub fn empty_load() -> Value {
    json!({ "accounts": {}, "families": {}, "vms": {}, "quota": {}, "keys": {}, "seats": [] })
}

/// Live counters of this controller, in Node's `exportLiveLoad` shape. Counts ≤ 0 are left out.
#[derive(Debug, Clone, Default)]
pub struct LiveLoad {
    pub accounts: Vec<(String, u64)>,
    pub families: Vec<(String, Vec<(String, u64)>)>,
    pub vms: Vec<(String, u64)>,
    pub quota: Vec<(String, u64)>,
    pub keys: Vec<(String, u64)>,
    pub gemini_rechecks: BTreeMap<String, String>,
}

impl LiveLoad {
    /// Export live in-flight load from the embedded `SchedulerEngine` snapshot.
    pub fn from_scheduler_engine(engine: &SchedulerEngine) -> Self {
        let snap = engine.live_snapshot();
        let mut out = Self::default();
        for node in &snap.nodes {
            if engine.uses_gemini_model_test(&node.node_key)
                && let Some(model) = engine.gemini_recheck_model(&node.node_key)
            {
                out.gemini_rechecks
                    .insert(node.node_key.to_string(), model.to_string());
            }
            let inflight = u64::from(node.in_flight);
            if inflight == 0 {
                continue;
            }
            match node.node_type {
                NodeType::ClaudeVm | NodeType::CodexVm => {
                    out.vms.push((node.node_id.to_string(), inflight));
                }
                NodeType::GeminiEnv | NodeType::ApiEndpoint => {
                    out.vms.push((node.node_key.to_string(), inflight));
                }
            }
        }
        out
    }

    pub fn to_value(&self) -> Value {
        let obj = |pairs: &[(String, u64)]| {
            let mut m = Map::new();
            for (k, v) in pairs {
                if *v > 0 {
                    m.insert(k.clone(), json!(v));
                }
            }
            Value::Object(m)
        };
        let mut fam = Map::new();
        for (acct, row) in &self.families {
            let r = obj(row);
            if r.as_object().is_some_and(|m| !m.is_empty()) {
                fam.insert(acct.clone(), r);
            }
        }
        let mut load = json!({
            "accounts": obj(&self.accounts),
            "families": fam,
            "vms": obj(&self.vms),
            "quota": obj(&self.quota),
            "keys": obj(&self.keys),
            "seats": [],
        });
        if !self.gemini_rechecks.is_empty() {
            load["gemini_rechecks"] = json!(self.gemini_rechecks);
        }
        load
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoadKind {
    Accounts,
    Vms,
    Quota,
    Keys,
}

/// The leader's in-memory counters the peer's load is folded into.
pub trait LoadSink: Send + Sync {
    fn adjust(&self, kind: LoadKind, key: &str, delta: i64);
    fn adjust_family(&self, account: &str, family: &str, delta: i64);
    fn notify_capacity(&self, _account: &str) {}
    fn signal_change(&self) {}
}

/// A sink that ignores everything (no counters wired yet).
pub struct NoLoadSink;
impl LoadSink for NoLoadSink {
    fn adjust(&self, _kind: LoadKind, _key: &str, _delta: i64) {}
    fn adjust_family(&self, _account: &str, _family: &str, _delta: i64) {}
}

/// `createForeignLoad(...)`.
pub struct ForeignLoad {
    applied: Mutex<Value>,
    sink: Arc<dyn LoadSink>,
    scheduler: std::sync::Weak<SchedulerEngine>,
}

fn section<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.get(k)
}

fn keys_union(prev: Option<&Value>, next: Option<&Value>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for side in [prev, next] {
        if let Some(Value::Object(m)) = side {
            for k in js_keys(m) {
                if seen.insert(k.clone()) {
                    out.push(k.clone());
                }
            }
        }
    }
    out
}

impl ForeignLoad {
    pub fn new(sink: Arc<dyn LoadSink>) -> Self {
        Self {
            applied: Mutex::new(empty_load()),
            sink,
            scheduler: std::sync::Weak::new(),
        }
    }

    pub(crate) fn with_scheduler(mut self, engine: Option<&Arc<SchedulerEngine>>) -> Self {
        self.scheduler = engine.map(Arc::downgrade).unwrap_or_default();
        self
    }

    fn diff_into(
        &self,
        prev: Option<&Value>,
        next: Option<&Value>,
        mut f: impl FnMut(&str, i64),
    ) -> Vec<String> {
        let mut touched = Vec::new();
        for key in keys_union(prev, next) {
            let delta =
                count(next.and_then(|n| n.get(&key))) - count(prev.and_then(|p| p.get(&key)));
            if delta == 0 {
                continue;
            }
            f(&key, delta);
            touched.push(key);
        }
        touched
    }

    /// `apply(snapshot)`; `None` (or a non-object) is the empty load.
    pub fn apply(&self, snapshot: Option<&Value>) {
        let mut next = empty_load();
        if let Some(Value::Object(src)) = snapshot {
            if let Value::Object(n) = &mut next {
                for (k, v) in src {
                    n.insert(k.clone(), v.clone());
                }
            }
        }
        let mut applied = self.applied.lock();
        // Heartbeats keep advertising the same pending test until the peer exits.
        // Only the first appearance or a change of model should schedule work.
        if let Some(requests) = next["gemini_rechecks"].as_object()
            && let Some(engine) = self.scheduler.upgrade()
        {
            for (key, value) in requests {
                if applied["gemini_rechecks"][key] != *value
                    && let Some(model) = value.as_str()
                {
                    engine.request_gemini_recheck(key, model);
                }
            }
        }
        let mut accounts: Vec<String> = Vec::new();
        let push = |set: &mut Vec<String>, k: String| {
            if !set.contains(&k) {
                set.push(k);
            }
        };
        for k in self.diff_into(
            section(&applied, "accounts"),
            section(&next, "accounts"),
            |k, d| self.sink.adjust(LoadKind::Accounts, k, d),
        ) {
            push(&mut accounts, k);
        }
        let vms = self.diff_into(section(&applied, "vms"), section(&next, "vms"), |k, d| {
            self.sink.adjust(LoadKind::Vms, k, d)
        });
        self.diff_into(
            section(&applied, "quota"),
            section(&next, "quota"),
            |k, d| self.sink.adjust(LoadKind::Quota, k, d),
        );
        self.diff_into(section(&applied, "keys"), section(&next, "keys"), |k, d| {
            self.sink.adjust(LoadKind::Keys, k, d)
        });
        for acct in keys_union(section(&applied, "families"), section(&next, "families")) {
            let prev = section(&applied, "families").and_then(|f| f.get(&acct));
            let nxt = section(&next, "families").and_then(|f| f.get(&acct));
            self.diff_into(prev, nxt, |fam, d| self.sink.adjust_family(&acct, fam, d));
            push(&mut accounts, acct);
        }
        *applied = next;
        drop(applied);
        for a in &accounts {
            self.sink.notify_capacity(a);
        }
        if !vms.is_empty() || !accounts.is_empty() {
            self.sink.signal_change();
        }
    }

    pub fn clear(&self) {
        self.apply(None);
    }

    pub fn snapshot(&self) -> Value {
        self.applied.lock().clone()
    }
}

/// Draining side: `startLoadWriter`. Stop with [`LoadWriter::stop`] (removes the file by default).
pub struct LoadWriter {
    file: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl LoadWriter {
    pub fn start(
        file: PathBuf,
        read: Arc<dyn Fn() -> Value + Send + Sync>,
        interval: Duration,
        heartbeat: Duration,
    ) -> Self {
        let initial_body = stringify(&read());
        let initial_now = now_millis();
        let initial_doc = format!(
            "{{\"at\":{},\"load\":{initial_body}}}",
            vm2_core::jscompat_local::number_to_string(initial_now)
        );
        let initial_ok = write_atomic(&file, initial_doc.as_bytes()).is_ok();
        let f = file.clone();
        let task = tokio::spawn(async move {
            let mut last = if initial_ok {
                initial_body
            } else {
                String::new()
            };
            let mut last_write = if initial_ok { initial_now } else { 0f64 };
            loop {
                tokio::time::sleep(interval).await;
                let body = stringify(&read());
                let now = now_millis();
                if !(body == last && now - last_write < heartbeat.as_millis() as f64) {
                    let doc = format!(
                        "{{\"at\":{},\"load\":{body}}}",
                        vm2_core::jscompat_local::number_to_string(now)
                    );
                    if write_atomic(&f, doc.as_bytes()).is_ok() {
                        last = body;
                        last_write = now;
                    }
                }
            }
        });
        Self { file, task }
    }

    pub fn stop(self, remove: bool) {
        self.task.abort();
        if remove {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

fn write_atomic(file: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = PathBuf::from(format!("{}.{}.tmp", file.display(), std::process::id()));
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, file)
}

/// Reader timings (`startLoadReader` defaults).
#[derive(Debug, Clone, Copy)]
pub struct ReaderTimings {
    pub interval: Duration,
    pub stale: Duration,
    pub gone: Duration,
}

impl Default for ReaderTimings {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(1),
            stale: Duration::from_secs(15),
            gone: Duration::from_secs(60),
        }
    }
}

/// Leader side: `startLoadReader`. `on_gone` fires once when the peer evidently exited.
pub struct LoadReader {
    task: tokio::task::JoinHandle<()>,
    foreign: Arc<ForeignLoad>,
}

impl LoadReader {
    pub fn start(
        file: PathBuf,
        foreign: Arc<ForeignLoad>,
        timings: ReaderTimings,
        on_gone: Option<Box<dyn FnOnce() + Send>>,
        sink: Arc<dyn EventSink>,
    ) -> Self {
        let fl = foreign.clone();
        let task = tokio::spawn(async move {
            let (mut seen, mut stale, mut last_fresh) = (false, false, 0f64);
            // A live peer rewrites the file at least every heartbeat. Judge "gone" by that, on the
            // monotonic clock: `at` may be unreadable, or in the future after a clock change.
            let (mut last_body, mut last_change) = (Vec::new(), Instant::now());
            let mut on_gone = on_gone;
            let stale_ms = timings.stale.as_millis() as f64;
            loop {
                let now = now_millis();
                let (doc, missing) = match std::fs::read(&file) {
                    Ok(bytes) => {
                        let doc = parse(&String::from_utf8_lossy(&bytes)).ok();
                        if bytes != last_body {
                            (last_body, last_change) = (bytes, Instant::now());
                        }
                        (doc, false)
                    }
                    Err(e) => (None, e.kind() == std::io::ErrorKind::NotFound),
                };
                let at = doc.as_ref().map(|d| to_number(d.get("at")));
                if let (Some(d), Some(at)) = (doc.as_ref(), at.filter(|a| now - a <= stale_ms)) {
                    let _ = at;
                    if stale {
                        let mut extra = Map::new();
                        extra.insert(
                            "stale_ms".into(),
                            vm2_core::jscompat_local::value::number(now - last_fresh),
                        );
                        sink.stdout(&events::handover_load("handover-load-fresh", extra));
                    }
                    stale = false;
                    seen = true;
                    last_fresh = now;
                    fl.apply(d.get("load"));
                } else if missing {
                    fl.apply(None);
                } else if seen && !stale {
                    stale = true;
                    let mut extra = Map::new();
                    extra.insert(
                        "age_ms".into(),
                        at.map_or(Value::Null, |a| {
                            vm2_core::jscompat_local::value::number(now - a)
                        }),
                    );
                    extra.insert("kept".into(), json!(true));
                    sink.stdout(&events::handover_load("handover-load-stale", extra));
                }
                if on_gone.is_some() {
                    let limit = if seen {
                        timings.stale + timings.gone
                    } else {
                        timings.gone
                    };
                    if (missing && !last_body.is_empty()) || last_change.elapsed() > limit {
                        if let Some(cb) = on_gone.take() {
                            cb();
                        }
                    }
                }
                tokio::time::sleep(timings.interval).await;
            }
        });
        Self { task, foreign }
    }

    pub fn stop(self) {
        self.task.abort();
        self.foreign.clear();
    }

    /// The peer's applied load (`foreign.snapshot()`), for the scheduler's external in-flight
    /// (`server.mjs:364` `setExternalLoadProvider(() => foreign.snapshot()?.vms || {})`).
    pub fn snapshot(&self) -> Value {
        self.foreign.snapshot()
    }
}
