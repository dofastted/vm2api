//! Host memory pressure (cluster/host-memory-pressure.mjs, leader-only, `interval_ms` 15 s; the timer runs
//! even when `enabled=false`, but a disabled refresh does nothing). Levels `ok` / `tight` / `critical` per
//! machine key (`local` or a node id) with hysteresis; node figures come from S10's health probe.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};

use crate::world::NodeHooks;

pub const LOCAL: &str = "local";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Ok,
    Tight,
    Critical,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Tight => "tight",
            Self::Critical => "critical",
        }
    }
}

/// `normalizeHostMemoryPressure(raw)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PressureConfig {
    pub enabled: bool,
    pub tight_available_ratio: f64,
    pub critical_available_ratio: f64,
    pub recover_margin: f64,
    pub interval_ms: u64,
    pub stale_ms: i64,
}

fn ratio_in(v: Option<&JsValue>, lo: f64, hi: f64, fallback: f64) -> f64 {
    let n = vm2_slot::engine::js_number(v);
    if n.is_finite() && n >= lo && n <= hi {
        n
    } else {
        fallback
    }
}

impl PressureConfig {
    pub fn normalize(raw: Option<&JsValue>) -> Self {
        let src = raw.filter(|v| matches!(v, JsValue::Object(_)));
        let g = |k: &str| src.and_then(|s| s.get(k));
        let critical = ratio_in(g("critical_available_ratio"), 0.01, 0.9, 0.1);
        let tight = critical.max(ratio_in(g("tight_available_ratio"), 0.01, 0.95, 0.2));
        Self {
            enabled: match g("enabled") {
                Some(JsValue::Bool(b)) => *b,
                _ => false,
            },
            tight_available_ratio: tight,
            critical_available_ratio: critical,
            recover_margin: ratio_in(g("recover_margin"), 0.0, 0.5, 0.05),
            interval_ms: vm2_slot::engine::js_round(ratio_in(
                g("interval_ms"),
                1_000.0,
                600_000.0,
                15_000.0,
            )) as u64,
            stale_ms: vm2_slot::engine::js_round(ratio_in(
                g("stale_ms"),
                5_000.0,
                3_600_000.0,
                120_000.0,
            )) as i64,
        }
    }
}

/// `nextPressureLevel(prev, ratio, cfg)`.
pub fn next_level(prev: Level, ratio: f64, cfg: &PressureConfig) -> Level {
    if !ratio.is_finite() {
        return Level::Ok;
    }
    if ratio < cfg.critical_available_ratio {
        return Level::Critical;
    }
    if prev == Level::Critical && ratio < cfg.critical_available_ratio + cfg.recover_margin {
        return Level::Critical;
    }
    if ratio < cfg.tight_available_ratio {
        return Level::Tight;
    }
    if prev != Level::Ok && ratio < cfg.tight_available_ratio + cfg.recover_margin {
        return Level::Tight;
    }
    Level::Ok
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Entry {
    pub total: f64,
    pub available: f64,
    pub ratio: f64,
    pub level: Level,
    pub at: i64,
}

pub struct HostMemoryPressure {
    pub routing: Arc<dyn Fn() -> Arc<JsValue> + Send + Sync>,
    pub local: Arc<dyn Fn() -> Option<(f64, f64)> + Send + Sync>,
    pub nodes: Arc<dyn NodeHooks>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    hosts: Mutex<HashMap<String, Entry>>,
}

impl HostMemoryPressure {
    pub fn new(
        routing: Arc<dyn Fn() -> Arc<JsValue> + Send + Sync>,
        local: Arc<dyn Fn() -> Option<(f64, f64)> + Send + Sync>,
        nodes: Arc<dyn NodeHooks>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            routing,
            local,
            nodes,
            now,
            hosts: Mutex::new(HashMap::new()),
        })
    }

    pub fn config(&self) -> PressureConfig {
        PressureConfig::normalize((self.routing)().get("host_memory_pressure"))
    }

    /// `sample(key, figures, { at })`.
    pub fn sample(
        &self,
        key: &str,
        total: f64,
        available: f64,
        at: i64,
        cfg: &PressureConfig,
    ) -> Option<Entry> {
        if total.is_nan() || available.is_nan() || total <= 0.0 || available < 0.0 {
            return None;
        }
        let mut hosts = self.hosts.lock();
        let prev = hosts.get(key).map_or(Level::Ok, |e| e.level);
        let ratio = available / total;
        let level = next_level(prev, ratio, cfg);
        let entry = Entry {
            total,
            available,
            ratio,
            level,
            at,
        };
        hosts.insert(key.to_string(), entry);
        if prev != level {
            tracing::warn!(
                "[host-memory] {key} {} -> {} available={:.1}%",
                prev.as_str(),
                level.as_str(),
                ratio * 100.0
            );
        }
        Some(entry)
    }

    /// `refresh()`.
    pub fn refresh(&self) {
        let cfg = self.config();
        if !cfg.enabled {
            return;
        }
        let now = (self.now)();
        if let Some((t, a)) = (self.local)() {
            self.sample(LOCAL, t, a, now, &cfg);
        }
        for id in self.nodes.node_ids() {
            if let Some((t, a, at)) = self.nodes.node_memory(&id) {
                self.sample(&id, t, a, if at > 0 { at } else { now }, &cfg);
            }
        }
    }

    /// `levelOf(key)`: disabled, unknown and stale count as ok.
    pub fn level_of(&self, key: &str) -> Level {
        let cfg = self.config();
        if !cfg.enabled {
            return Level::Ok;
        }
        match self.hosts.lock().get(key) {
            Some(e) if (self.now)() - e.at <= cfg.stale_ms => e.level,
            _ => Level::Ok,
        }
    }

    /// `hostMemoryPressureOf(key)`: `{ level, ratio }` of a sampled machine (`level` as
    /// [`Self::level_of`] reports it), `None` when it was never sampled.
    pub fn pressure_of(&self, key: &str) -> Option<(Level, f64)> {
        let ratio = self.hosts.lock().get(key)?.ratio;
        Some((self.level_of(key), ratio))
    }

    pub fn level_for_vm(&self, vm: &JsObject) -> Level {
        self.level_of(&crate::common::node_id(vm).unwrap_or_else(|| LOCAL.into()))
    }
}

/// `readLocalMemory()`: `/proc/meminfo` MemTotal / MemAvailable in bytes.
pub fn read_local_meminfo() -> Option<(f64, f64)> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb = |key: &str| -> Option<f64> {
        text.lines()
            .find(|l| l.starts_with(key) && l[key.len()..].starts_with(':'))
            .and_then(|l| l[key.len() + 1..].split_whitespace().next())
            .and_then(|n| n.parse::<f64>().ok())
    };
    let total = kb("MemTotal")? * 1024.0;
    let avail = kb("MemAvailable")? * 1024.0;
    (total > 0.0 && avail >= 0.0).then_some((total, avail))
}
