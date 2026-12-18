//! Slot inventory reconciler with risk-tiered drain & 2-scan confirmation
//! (`2.0.214-reconcile-drain/vm/slot-reconciler.mjs` + `slot-inventory-runner.mjs`).
//!
//! Safety posture (matches `claudeify` production):
//! - Reads `settings['slot_lifecycle'].reconcile.autofix` dynamically.
//! - ONLY automatically fixes classes where `autofix.<class> == true`.
//!   When `settings['slot_lifecycle']` is `{"reconcile":{"autofix":{"A2_full":false}}}`,
//!   automatic fixes are 100% disabled!
//! - Requires 2 scans separated by >= 10 minutes before confirming an anomaly item.
//! - Enforces `scanUnsafe` guard when > 20% of slots look missing/corrupt.
//! - Respects `SlotJudge::breaker_tripped()`.

use crate::slot_judge::SlotJudge;
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use vm2_store::repos::settings::SettingsRepo;

const CONFIRM_AGE_MS: i64 = 10 * 60 * 1000;
pub const DRAIN_MAX_ROUNDS: usize = 30;
const HOUR_MS: i64 = 60 * 60 * 1000;

/// Risk-tiered per-scan and per-hour limits (`slot-reconciler.mjs`).
pub fn class_limits(cls: &str) -> (usize, usize) {
    match cls {
        "A2" | "A2_full" | "C2" | "H1" => (100, 1000),
        "A1" | "B4" | "D1" | "D3" => (10, 60),
        _ => (10, 60),
    }
}

/// Runtime hooks implemented by `kin-gateway` (`cp_wire`) for inventory scan & single-item fixes.
#[async_trait]
pub trait SlotReconcileRuntime: Send + Sync {
    /// Scan files, PG rows, proxy pool bindings, and containers; return raw anomaly items and total slots.
    async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String>;
    /// Apply one confirmed anomaly fix (`A1`, `A2`, `A2_full`, `B4`, `C2`, `D1`, `D3`, `H1`).
    async fn fix_item(&self, item: &Value) -> Result<Value, String>;
}

#[derive(Clone, Debug)]
struct PendingSeen {
    first_seen_ms: i64,
    scans: u32,
}

#[derive(Default)]
struct ReconcilerInner {
    last_report: Option<Value>,
    last_error: Option<String>,
    pending: HashMap<String, PendingSeen>,
    hourly_fixes: HashMap<String, VecDeque<i64>>,
}

pub struct SlotReconciler {
    settings: SettingsRepo,
    judge: Arc<SlotJudge>,
    runtime: Arc<dyn SlotReconcileRuntime>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    running: AtomicBool,
    inner: Mutex<ReconcilerInner>,
}

impl SlotReconciler {
    pub fn new(
        settings: SettingsRepo,
        judge: Arc<SlotJudge>,
        runtime: Arc<dyn SlotReconcileRuntime>,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            settings,
            judge,
            runtime,
            clock,
            running: AtomicBool::new(false),
            inner: Mutex::new(ReconcilerInner::default()),
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub fn read_last(&self) -> (Option<Value>, bool, Option<String>) {
        let g = self.inner.lock();
        (
            g.last_report.clone(),
            self.is_running(),
            g.last_error.clone(),
        )
    }

    /// Read `settings['slot_lifecycle'].reconcile.autofix` map; defaults to all OFF.
    pub async fn autofix_flags(&self) -> HashMap<String, bool> {
        let mut out = HashMap::new();
        let cfg = self
            .settings
            .get("slot_lifecycle")
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));
        if let Some(map) = cfg.pointer("/reconcile/autofix").and_then(Value::as_object) {
            for (k, v) in map {
                if let Some(b) = v.as_bool() {
                    out.insert(k.clone(), b);
                }
            }
        }
        out
    }

    fn item_key(item: &Value) -> String {
        let check = item.get("check").and_then(Value::as_str).unwrap_or("");
        let id = item
            .get("id")
            .or_else(|| item.get("vm_id"))
            .or_else(|| item.get("proxy_id"))
            .or_else(|| item.get("container"))
            .and_then(Value::as_str)
            .unwrap_or("");
        format!("{check}:{id}")
    }

    fn hourly_remaining(&self, cls: &str, now_ms: i64) -> usize {
        let (_, per_hour) = class_limits(cls);
        let mut g = self.inner.lock();
        let q = g.hourly_fixes.entry(cls.to_owned()).or_default();
        let cutoff = now_ms - HOUR_MS;
        while q.front().is_some_and(|&t| t < cutoff) {
            q.pop_front();
        }
        per_hour.saturating_sub(q.len())
    }

    fn record_fix(&self, cls: &str, now_ms: i64) {
        let mut g = self.inner.lock();
        g.hourly_fixes
            .entry(cls.to_owned())
            .or_default()
            .push_back(now_ms);
    }

    /// Run a read-only inventory scan (updates 2-scan confirmations and `last_report`).
    pub async fn scan_once(&self) -> Result<Value, String> {
        let now = (self.clock)();
        let (total_slots, raw_items) = self.runtime.scan_inventory().await?;
        let scan_unsafe =
            total_slots > 0 && (raw_items.len() * 5) > total_slots && raw_items.len() > 20;

        let mut seen_keys = HashSet::new();
        let mut enriched = Vec::with_capacity(raw_items.len());
        {
            let mut g = self.inner.lock();
            for mut item in raw_items {
                let key = Self::item_key(&item);
                seen_keys.insert(key.clone());
                let entry = g.pending.entry(key).or_insert(PendingSeen {
                    first_seen_ms: now,
                    scans: 0,
                });
                entry.scans = entry.scans.saturating_add(1);
                let confirmed = !scan_unsafe
                    && entry.scans >= 2
                    && (now - entry.first_seen_ms) >= CONFIRM_AGE_MS;
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("confirmed".into(), json!(confirmed));
                    obj.insert("scans".into(), json!(entry.scans));
                    obj.insert(
                        "first_seen_at".into(),
                        json!(crate::jscompat_local::iso_from_ms(entry.first_seen_ms)),
                    );
                }
                enriched.push(item);
            }
            g.pending.retain(|k, _| seen_keys.contains(k));
        }

        let autofix = self.autofix_flags().await;
        let report = json!({
            "at": crate::jscompat_local::iso_from_ms(now),
            "total_slots": total_slots,
            "scan_unsafe": scan_unsafe,
            "items": enriched,
            "reconcile": {
                "at": crate::jscompat_local::iso_from_ms(now),
                "autofix": autofix,
                "breaker_tripped": self.judge.breaker_tripped(),
                "fixed": 0,
                "failed": 0,
                "rounds": 0,
            }
        });
        {
            let mut g = self.inner.lock();
            g.last_report = Some(report.clone());
            g.last_error = None;
        }
        Ok(report)
    }

    /// Run a scan + bounded autofix (background leader tick) or explicit drain (`explicit_classes`).
    pub async fn run_now(&self, explicit_classes: Option<Vec<String>>) -> Result<Value, String> {
        if self.running.swap(true, Ordering::AcqRel) {
            return Err("reconciler_already_running".into());
        }
        let res = self.run_inner(explicit_classes).await;
        self.running.store(false, Ordering::Release);
        if let Err(ref e) = res {
            self.inner.lock().last_error = Some(e.clone());
        }
        res
    }

    async fn run_inner(&self, explicit_classes: Option<Vec<String>>) -> Result<Value, String> {
        let is_explicit = explicit_classes.is_some();
        let allowed_classes: HashSet<String> = match explicit_classes {
            Some(list) => list.into_iter().collect(),
            None => self
                .autofix_flags()
                .await
                .into_iter()
                .filter(|(_, enabled)| *enabled)
                .map(|(k, _)| k)
                .collect(),
        };

        let max_rounds = if is_explicit { DRAIN_MAX_ROUNDS } else { 1 };
        let mut total_fixed = 0usize;
        let mut total_failed = 0usize;
        let mut rounds = 0usize;
        let mut by_class: Map<String, Value> = Map::new();
        let mut last_report = self.scan_once().await?;

        if allowed_classes.is_empty() || self.judge.breaker_tripped() {
            return Ok(last_report);
        }

        for round in 0..max_rounds {
            if self.judge.breaker_tripped() {
                break;
            }
            if round > 0 {
                last_report = self.scan_once().await?;
            }
            if last_report
                .get("scan_unsafe")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                break;
            }
            let items = last_report
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            let mut fixed_this_round = 0usize;
            let mut per_class_scan: HashMap<String, usize> = HashMap::new();
            let now = (self.clock)();

            for item in &items {
                let check = item
                    .get("check")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if !allowed_classes.contains(&check) {
                    continue;
                }
                let fixable = item
                    .get("fixable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let confirmed = item
                    .get("confirmed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !fixable || !confirmed {
                    continue;
                }
                let (per_scan, _) = class_limits(&check);
                let used_scan = per_class_scan.get(&check).copied().unwrap_or(0);
                if used_scan >= per_scan || self.hourly_remaining(&check, now) == 0 {
                    continue;
                }
                *per_class_scan.entry(check.clone()).or_insert(0) += 1;
                match self.runtime.fix_item(item).await {
                    Ok(_) => {
                        self.record_fix(&check, now);
                        fixed_this_round += 1;
                        total_fixed += 1;
                        let c = by_class.entry(check).or_insert_with(|| json!(0));
                        *c = json!(c.as_u64().unwrap_or(0) + 1);
                    }
                    Err(_) => {
                        total_failed += 1;
                    }
                }
            }
            rounds = round + 1;
            if fixed_this_round == 0 {
                break;
            }
        }

        if let Some(rec) = last_report
            .get_mut("reconcile")
            .and_then(Value::as_object_mut)
        {
            rec.insert("fixed".into(), json!(total_fixed));
            rec.insert("failed".into(), json!(total_failed));
            rec.insert("rounds".into(), json!(rounds));
            rec.insert("by_class".into(), Value::Object(by_class));
        }
        self.inner.lock().last_report = Some(last_report.clone());
        Ok(last_report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_limits_match_reconcile_drain_tiers() {
        assert_eq!(class_limits("A2_full"), (100, 1000));
        assert_eq!(class_limits("A2"), (100, 1000));
        assert_eq!(class_limits("C2"), (100, 1000));
        assert_eq!(class_limits("H1"), (100, 1000));
        assert_eq!(class_limits("A1"), (10, 60));
        assert_eq!(class_limits("B4"), (10, 60));
        assert_eq!(class_limits("D1"), (10, 60));
        assert_eq!(class_limits("D3"), (10, 60));
    }
}
