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

/// Tolerance for IEEE-754 decimal threshold addition (e.g. `0.1 + 0.05 == 0.15000000000000002`
/// must still allow exact `ratio == 0.15` to exit `Critical` into `Tight`).
const HYSTERESIS_EPS: f64 = 1e-12;

/// `nextPressureLevel(prev, ratio, cfg)`.
pub fn next_level(prev: Level, ratio: f64, cfg: &PressureConfig) -> Level {
    if !ratio.is_finite() {
        return Level::Ok;
    }
    if ratio + HYSTERESIS_EPS < cfg.critical_available_ratio {
        return Level::Critical;
    }
    if prev == Level::Critical
        && ratio + HYSTERESIS_EPS < cfg.critical_available_ratio + cfg.recover_margin
    {
        return Level::Critical;
    }
    if ratio + HYSTERESIS_EPS < cfg.tight_available_ratio {
        return Level::Tight;
    }
    if prev != Level::Ok && ratio + HYSTERESIS_EPS < cfg.tight_available_ratio + cfg.recover_margin
    {
        return Level::Tight;
    }
    Level::Ok
}

/// Diagnostic observation status distinguishing real recovery (`Fresh(Ok)`) from disabled,
/// never-sampled (`Unknown`), and expired (`Stale`) samples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SampleStatus {
    Disabled,
    Unknown,
    Stale { last_level: Level, age_ms: i64 },
    Fresh(Entry),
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
        if !total.is_finite() || !available.is_finite() || total <= 0.0 || available < 0.0 {
            return None;
        }
        let mut hosts = self.hosts.lock();
        let prev = hosts
            .get(key)
            .filter(|e| at >= e.at && at.saturating_sub(e.at) <= cfg.stale_ms)
            .map_or(Level::Ok, |e| e.level);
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
            self.hosts.lock().clear();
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

    /// Full observation status for diagnostics / panel views (distinguishes `Unknown` / `Stale`
    /// from an actual fresh `Level::Ok` sample).
    pub fn status_of(&self, key: &str) -> SampleStatus {
        let cfg = self.config();
        if !cfg.enabled {
            return SampleStatus::Disabled;
        }
        let now = (self.now)();
        match self.hosts.lock().get(key).copied() {
            None => SampleStatus::Unknown,
            Some(e) => {
                let age_ms = now.saturating_sub(e.at);
                if age_ms <= cfg.stale_ms {
                    SampleStatus::Fresh(e)
                } else {
                    SampleStatus::Stale {
                        last_level: e.level,
                        age_ms,
                    }
                }
            }
        }
    }

    /// `levelOf(key)`: disabled, unknown and stale count as ok.
    pub fn level_of(&self, key: &str) -> Level {
        match self.status_of(key) {
            SampleStatus::Fresh(e) => e.level,
            SampleStatus::Disabled | SampleStatus::Unknown | SampleStatus::Stale { .. } => {
                Level::Ok
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    #[derive(Default)]
    struct StubNodes {
        samples: Mutex<HashMap<String, (f64, f64, i64)>>,
    }

    impl NodeHooks for StubNodes {
        fn node_ids(&self) -> Vec<String> {
            self.samples.lock().keys().cloned().collect()
        }
        fn node_memory(&self, id: &str) -> Option<(f64, f64, i64)> {
            self.samples.lock().get(id).copied()
        }
    }

    fn enabled_routing(enabled: bool) -> Arc<JsValue> {
        let mut hm = JsObject::new();
        hm.set("enabled", JsValue::Bool(enabled));
        let mut root = JsObject::new();
        root.set("host_memory_pressure", JsValue::Object(hm));
        Arc::new(JsValue::Object(root))
    }

    #[test]
    fn hysteresis_sequence_and_ieee754_exact_boundaries() {
        let cfg = PressureConfig::normalize(None);
        assert_eq!(cfg.tight_available_ratio, 0.2);
        assert_eq!(cfg.critical_available_ratio, 0.1);
        assert_eq!(cfg.recover_margin, 0.05);

        // Required sequence: 28% -> 19% -> 9% -> 13.2% -> 15.5% -> 21% -> 25.5%
        let mut lvl = Level::Ok;
        let steps = [
            (0.28, Level::Ok),
            (0.19, Level::Tight),
            (0.09, Level::Critical),
            (0.132, Level::Critical),
            (0.155, Level::Tight),
            (0.21, Level::Tight),
            (0.255, Level::Ok),
        ];
        for (ratio, expected) in steps {
            lvl = next_level(lvl, ratio, &cfg);
            assert_eq!(lvl, expected, "ratio={ratio}");
        }

        // Direct 9% -> 28% recovery
        assert_eq!(next_level(Level::Critical, 0.28, &cfg), Level::Ok);

        // IEEE-754 addition boundary: 0.1_f64 + 0.05_f64 == 0.15000000000000002
        assert_eq!(next_level(Level::Critical, 0.15, &cfg), Level::Tight);
        assert_eq!(next_level(Level::Critical, 0.1499, &cfg), Level::Critical);
        assert_eq!(next_level(Level::Tight, 0.25, &cfg), Level::Ok);
        assert_eq!(next_level(Level::Tight, 0.2499, &cfg), Level::Tight);
        assert_eq!(next_level(Level::Ok, 0.20, &cfg), Level::Ok);
        assert_eq!(next_level(Level::Ok, 0.10, &cfg), Level::Tight);
    }

    #[test]
    fn stale_disable_hot_reload_and_remote_isolation() {
        let now = Arc::new(AtomicI64::new(100_000));
        let routing_state = Arc::new(Mutex::new(enabled_routing(true)));
        let local_sample = Arc::new(Mutex::new(Some((4_000.0, 320.0)))); // 8% -> Critical
        let nodes = Arc::new(StubNodes::default());
        nodes
            .samples
            .lock()
            .insert("node-eu".to_owned(), (8_000.0, 4_000.0, 100_000)); // 50% -> Ok

        let hm = HostMemoryPressure::new(
            {
                let r = Arc::clone(&routing_state);
                Arc::new(move || Arc::clone(&r.lock()))
            },
            {
                let l = Arc::clone(&local_sample);
                Arc::new(move || *l.lock())
            },
            nodes.clone(),
            {
                let n = Arc::clone(&now);
                Arc::new(move || n.load(Ordering::SeqCst))
            },
        );

        // Before first sample: Unknown (not confused with Fresh Ok)
        assert_eq!(hm.status_of(LOCAL), SampleStatus::Unknown);
        assert_eq!(hm.level_of(LOCAL), Level::Ok);

        hm.refresh();
        assert_eq!(hm.level_of(LOCAL), Level::Critical);
        // Local pressure must NOT taint healthy remote node
        assert_eq!(hm.level_of("node-eu"), Level::Ok);
        assert!(matches!(hm.status_of(LOCAL), SampleStatus::Fresh(e) if e.level == Level::Critical));

        // Invalid samples (Inf/NaN/zero) are ignored
        let cfg = hm.config();
        assert!(hm.sample(LOCAL, f64::INFINITY, 100.0, 101_000, &cfg).is_none());
        assert!(hm.sample(LOCAL, 4_000.0, f64::NAN, 101_000, &cfg).is_none());
        assert!(hm.sample(LOCAL, 0.0, 0.0, 101_000, &cfg).is_none());
        assert_eq!(hm.level_of(LOCAL), Level::Critical);

        // Stale expiry after > 120s: level_of returns Ok, status_of reports Stale
        now.store(250_000, Ordering::SeqCst);
        assert_eq!(hm.level_of(LOCAL), Level::Ok);
        assert!(matches!(
            hm.status_of(LOCAL),
            SampleStatus::Stale {
                last_level: Level::Critical,
                ..
            }
        ));

        // Post-stale sample at 13% must NOT inherit stale Critical hysteresis -> Tight!
        *local_sample.lock() = Some((4_000.0, 520.0)); // 13%
        hm.refresh();
        assert_eq!(hm.level_of(LOCAL), Level::Tight);

        // Hot-reload disable clears cached state so re-enable starts clean
        *routing_state.lock() = enabled_routing(false);
        hm.refresh();
        assert_eq!(hm.status_of(LOCAL), SampleStatus::Disabled);
        assert_eq!(hm.level_of(LOCAL), Level::Ok);

        *routing_state.lock() = enabled_routing(true);
        assert_eq!(hm.status_of(LOCAL), SampleStatus::Unknown);
    }
}
