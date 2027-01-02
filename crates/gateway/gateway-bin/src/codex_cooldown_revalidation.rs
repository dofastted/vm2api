use crate::cp_routes::CpRoutesState;
use crate::cp_routes::vm_codex::query_quota_for_grant;
use compact_str::CompactString;
use gateway_upstream::quota_headers::CodexCreditsHeaders;
use parking_lot::Mutex;
use scheduler_core::SchedulerEngine;
use scheduler_proto::codex_quota::{QuotaField, Stamped, WINDOW_7D_MINUTES};
use scheduler_proto::{
    CodexGrant, NodeKey, NodeTelemetryUpdate, NodeType, TelemetryBatchRequest, TelemetrySource,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{info, warn};
use vm2_schedcfg::codex::codex_sample_time_ms as to_ms;
use vm2_schedcfg::codex_quota_record::{CLEARED_5H, FieldValue};

mod sample;

use sample::codex_credits_from_sample;
#[cfg(test)]
pub(crate) use sample::seed_scheduler_from_codex_slots;
pub use sample::{
    QuotaCooldownDecision, QuotaSample, evaluate_quota_cooldown_sample_at, extract_quota_sample,
};
pub(crate) use sample::{
    RuntimeRows, push_grant_quota_reading, seed_scheduler_from_codex_slots_read,
};

const CODEX_NODE_TYPE: &str = "codex_vm";
const QUOTA_REASON: &str = "quota_exhausted";
const PERMANENT_PENALTY_UNTIL_MS: i64 = 8_000_000_000_000_000;
const PROBE_TIMEOUT_SECS: u64 = 60;
const MAX_INTERVAL_SECS: u64 = 3600;
const MAX_AGE_SECS: u64 = 86_400;
const MAX_PER_TICK_CAP: usize = 50;

#[derive(Clone, Debug)]
pub struct QuotaCooldownRevalidationConfig {
    pub enabled: bool,
    pub interval_secs: u64,
    pub min_penalty_age_secs: u64,
    pub min_remaining_secs: u64,
    pub recheck_backoff_secs: u64,
    pub max_per_tick: usize,
    pub concurrency: usize,
}

impl Default for QuotaCooldownRevalidationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 600,
            min_penalty_age_secs: 1800,
            min_remaining_secs: 900,
            recheck_backoff_secs: 1800,
            max_per_tick: 3,
            concurrency: 1,
        }
    }
}

fn as_bool(v: Option<&Value>, fallback: bool) -> bool {
    match v {
        None | Some(Value::Null) => fallback,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => fallback,
        },
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        _ => fallback,
    }
}

fn clamp_u64(v: Option<&Value>, min: u64, max: u64, fallback: u64) -> u64 {
    let raw = match v {
        None | Some(Value::Null) => return fallback,
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<f64>().ok()
            }
        }
        _ => None,
    };
    match raw {
        Some(n) if n.is_finite() => (n.round().max(0.0) as u64).clamp(min, max),
        _ => fallback,
    }
}

fn num_val(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<f64>().ok().filter(|x| x.is_finite())
            }
        }
        _ => None,
    }
}

pub fn normalize_quota_cooldown_revalidation_config(
    raw: Option<&Value>,
) -> QuotaCooldownRevalidationConfig {
    let d = QuotaCooldownRevalidationConfig::default();
    let Some(obj) = raw.and_then(Value::as_object) else {
        return d;
    };
    QuotaCooldownRevalidationConfig {
        enabled: as_bool(obj.get("enabled"), d.enabled),
        interval_secs: clamp_u64(
            obj.get("interval_secs"),
            60,
            MAX_INTERVAL_SECS,
            d.interval_secs,
        ),
        min_penalty_age_secs: clamp_u64(
            obj.get("min_penalty_age_secs"),
            0,
            MAX_AGE_SECS,
            d.min_penalty_age_secs,
        ),
        min_remaining_secs: clamp_u64(
            obj.get("min_remaining_secs"),
            0,
            MAX_AGE_SECS,
            d.min_remaining_secs,
        ),
        recheck_backoff_secs: clamp_u64(
            obj.get("recheck_backoff_secs"),
            0,
            MAX_AGE_SECS,
            d.recheck_backoff_secs,
        ),
        max_per_tick: clamp_u64(
            obj.get("max_per_tick"),
            1,
            MAX_PER_TICK_CAP as u64,
            d.max_per_tick as u64,
        ) as usize,
        concurrency: 1,
    }
}

#[derive(Clone, Debug)]
struct ActivePenaltyView {
    vm_id: String,
    node_type: String,
    until_ms: i64,
    reason: String,
    permanent: bool,
    updated_at_ms: Option<i64>,
}

#[derive(Clone, Debug)]
struct TrackedPenalty {
    grant: scheduler_proto::CodexGrant,
    first_seen_ms: i64,
    until_ms: i64,
    last_attempt_ms: i64,
    next_eligible_ms: i64,
}

#[derive(Clone, Debug)]
struct Candidate {
    grant: scheduler_proto::CodexGrant,
    vm_id: String,
    node_key: String,
    first_seen_ms: i64,
}

struct CreditCheck {
    grant: CodexGrant,
    result: watch::Receiver<bool>,
    retry_at: Option<Instant>,
}

pub struct CodexCooldownRevalidator {
    config: Mutex<QuotaCooldownRevalidationConfig>,
    tracked: Mutex<HashMap<String, TrackedPenalty>>,
    credits: Mutex<HashMap<String, CreditCheck>>,
    credit_limit: Arc<tokio::sync::Semaphore>,
    last_run: Mutex<Option<Value>>,
    last_scheduled_at_ms: AtomicI64,
    inflight: tokio::sync::Mutex<()>,
}

impl CodexCooldownRevalidator {
    pub fn new(initial_routing: Option<&Value>) -> Self {
        let cfg = normalize_quota_cooldown_revalidation_config(
            initial_routing.and_then(|r| r.get("quota_cooldown_revalidation")),
        );
        Self {
            config: Mutex::new(cfg),
            tracked: Mutex::new(HashMap::new()),
            credits: Mutex::default(),
            credit_limit: Arc::new(tokio::sync::Semaphore::new(3)),
            last_run: Mutex::new(None),
            last_scheduled_at_ms: AtomicI64::new(0),
            inflight: tokio::sync::Mutex::new(()),
        }
    }

    pub fn config(&self) -> QuotaCooldownRevalidationConfig {
        self.config.lock().clone()
    }

    pub fn set_config(&self, raw: &Value) -> QuotaCooldownRevalidationConfig {
        let next = normalize_quota_cooldown_revalidation_config(Some(raw));
        *self.config.lock() = next.clone();
        next
    }

    pub fn snapshot(&self) -> Option<Value> {
        self.last_run.lock().clone()
    }

    pub(crate) fn attach(cp: &Arc<CpRoutesState>) {
        let weak = Arc::downgrade(cp);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let limit = Arc::new(tokio::sync::Semaphore::new(3));
        let refresh: Box<scheduler_core::engine::CodexReimportRefresh> = Box::new(
            move |id, grant| {
                if pending.lock().insert(id.clone(), grant).is_some() {
                    return;
                }
                let pending = pending.clone();
                let weak = weak.clone();
                let limit = limit.clone();
                tokio::spawn(async move {
                    let Ok(_permit) = limit.acquire().await else {
                        return;
                    };
                    loop {
                        let Some(grant) = pending.lock().get(&id).cloned() else {
                            return;
                        };
                        let Some(cp) = weak.upgrade() else { return };
                        if cp.handover.role() == crate::handover::GatewayRole::Leader {
                            let result = tokio::time::timeout(
                                Duration::from_secs(PROBE_TIMEOUT_SECS),
                                query_quota_for_grant(&cp, &id, &grant),
                            )
                            .await;
                            if !result.is_ok_and(|v| v["ok"] == true) {
                                warn!(vm_id = %id, "Codex weekly quota probe after reimport failed");
                            }
                        }
                        let mut slots = pending.lock();
                        if slots.get(&id) == Some(&grant) {
                            slots.remove(&id);
                            break;
                        }
                    }
                });
            },
        );
        cp.engine.codex_reimport_refresh.get_or_init(|| refresh);
        let weak = Arc::downgrade(cp);
        let hook: Box<scheduler_core::engine::CodexCreditRecheck> = Box::new(move |id, grant| {
            let cp = weak.upgrade()?;
            if cp.handover.role() != crate::handover::GatewayRole::Leader
                || !cp.engine.is_dataplane_owned(NodeType::CodexVm)
            {
                return None;
            }
            let key = format!("codex_vm:{id}");
            if !cp.engine.codex_credit_check_pending(&key, &grant) {
                return None;
            }
            let monitor = Arc::clone(&cp.cooldown_revalidator);
            let vm_id = id.to_owned();
            monitor.check_credits(id, grant.clone(), async move {
                query_quota_for_grant(&cp, &vm_id, &grant).await
            })
        });
        cp.engine.codex_credit_recheck.get_or_init(|| hook);
    }

    fn check_credits(
        self: &Arc<Self>,
        id: &str,
        grant: CodexGrant,
        query: impl Future<Output = Value> + Send + 'static,
    ) -> Option<watch::Receiver<bool>> {
        let cfg = self.config();
        if !cfg.enabled {
            return None;
        }
        let mut checks = self.credits.lock();
        if let Some(check) = checks.get(id) {
            match check.retry_at {
                None if check.result.has_changed().is_ok() => {
                    return (check.grant == grant).then(|| check.result.clone());
                }
                Some(at) if check.grant == grant && at > Instant::now() => return None,
                _ => {}
            }
        }
        let permit = self.credit_limit.clone().try_acquire_owned().ok()?;
        let (tx, rx) = watch::channel(false);
        checks.insert(
            id.to_owned(),
            CreditCheck {
                grant,
                result: rx.clone(),
                retry_at: None,
            },
        );
        let id = id.to_owned();
        let monitor = Arc::clone(self);
        tokio::spawn(async move {
            let _permit = permit;
            let recovered = tokio::time::timeout(Duration::from_secs(PROBE_TIMEOUT_SECS), query)
                .await
                .ok()
                .and_then(|v| extract_quota_sample(&v).ok())
                .as_ref()
                .and_then(codex_credits_from_sample)
                .is_some_and(|c| c.expires_at_ms().is_some());
            let mut checks = monitor.credits.lock();
            if let Some(check) = checks.get_mut(&id) {
                let delay = if recovered {
                    60
                } else {
                    cfg.recheck_backoff_secs.max(60)
                };
                check.retry_at = Some(Instant::now() + Duration::from_secs(delay));
            }
            let _ = tx.send(recovered);
        });
        Some(rx)
    }

    pub async fn maybe_run_scheduled(&self, cp: &CpRoutesState) -> Option<Value> {
        let cfg = self.config();
        if !cfg.enabled {
            return None;
        }
        let now_ms = CpRoutesState::now_ms();
        let prev = self.last_scheduled_at_ms.load(Ordering::Relaxed);
        let interval_ms = (cfg.interval_secs as i64).saturating_mul(1000);
        if prev > 0 && now_ms.saturating_sub(prev) < interval_ms {
            return None;
        }
        self.last_scheduled_at_ms.store(now_ms, Ordering::Relaxed);
        Some(self.run_once(cp).await)
    }

    async fn list_active_codex_penalties(
        cp: &CpRoutesState,
        now_ms: i64,
        stale: Option<&mut Vec<(CompactString, CodexGrant)>>,
    ) -> HashMap<String, ActivePenaltyView> {
        let db_rows = cp
            .vm2_store
            .scheduler_pools()
            .list_active_node_penalties(Some(now_ms))
            .await
            .unwrap_or_default();
        let mut db_by_vm: HashMap<String, (i64, String, Option<i64>)> = HashMap::new();
        for row in db_rows {
            if row.node_type == CODEX_NODE_TYPE
                && row.model_scope == "*"
                && row.codex_grant.is_some()
                && row.codex_grant
                    == cp
                        .engine
                        .config_snapshot()
                        .codex_grant(&format!("codex_vm:{}", row.node_id))
            {
                let updated_ms = vm2_core::jscompat_local::time::date_parse(&row.updated_at)
                    .filter(|x| x.is_finite())
                    .map(|x| x as i64);
                db_by_vm.insert(row.node_id, (row.cooldown_until_ms, row.reason, updated_ms));
            }
        }

        let live = cp.engine.live_snapshot_with_credit_checks(stale);
        let mut live_codex_ids = HashSet::new();
        let mut out: HashMap<String, ActivePenaltyView> = HashMap::new();
        for node in &live.nodes {
            if node.node_type != NodeType::CodexVm {
                continue;
            }
            let vm_id = node.node_id.as_str().trim().to_owned();
            if vm_id.is_empty() {
                continue;
            }
            live_codex_ids.insert(vm_id.clone());
            let until_ms = node.node_cooldown_until_ms as i64;
            if until_ms <= now_ms && !node.permanent_unschedulable {
                continue;
            }
            let reason = node
                .node_cooldown_reason
                .as_deref()
                .unwrap_or("cooldown")
                .to_owned();
            let updated_at_ms = db_by_vm
                .get(&vm_id)
                .filter(|(db_until, _, _)| *db_until == until_ms)
                .and_then(|(_, _, ts)| *ts);
            let permanent = node.permanent_unschedulable || until_ms >= PERMANENT_PENALTY_UNTIL_MS;
            out.insert(
                vm_id.clone(),
                ActivePenaltyView {
                    vm_id,
                    node_type: CODEX_NODE_TYPE.to_owned(),
                    until_ms,
                    reason,
                    permanent,
                    updated_at_ms,
                },
            );
        }

        for (vm_id, (until_ms, reason, updated_at_ms)) in db_by_vm {
            if live_codex_ids.contains(&vm_id) || until_ms <= now_ms {
                continue;
            }
            out.insert(
                vm_id.clone(),
                ActivePenaltyView {
                    vm_id,
                    node_type: CODEX_NODE_TYPE.to_owned(),
                    until_ms,
                    reason,
                    permanent: until_ms >= PERMANENT_PENALTY_UNTIL_MS,
                    updated_at_ms,
                },
            );
        }
        out
    }

    pub async fn run_once(&self, cp: &CpRoutesState) -> Value {
        let Ok(_guard) = self.inflight.try_lock() else {
            return self
                .last_run
                .lock()
                .clone()
                .unwrap_or_else(|| json!({ "skipped": "inflight" }));
        };

        let started_ms = CpRoutesState::now_ms();
        let cfg = self.config();
        let mut items: Vec<Value> = Vec::new();
        let mut quota_penalties_count: usize = 0;
        let mut probed_count: usize = 0;
        let mut cleared_count: usize = 0;

        if !cfg.enabled {
            let summary = json!({
                "at": vm2_store::jscompat_local::iso_from_ms(started_ms),
                "duration_ms": (CpRoutesState::now_ms() - started_ms).max(0),
                "penalties": 0,
                "quota_penalties": 0,
                "candidates": 0,
                "probed": 0,
                "cleared": 0,
                "items": [],
                "skipped": "disabled",
            });
            *self.last_run.lock() = Some(summary.clone());
            return summary;
        }

        let mut stale = Vec::new();
        let active_map = Self::list_active_codex_penalties(cp, started_ms, Some(&mut stale)).await;
        let penalties_count = active_map.len();
        let min_age_ms = (cfg.min_penalty_age_secs as i64).saturating_mul(1000);
        let min_remaining_ms = (cfg.min_remaining_secs as i64).saturating_mul(1000);
        let mut seen_keys = HashSet::new();
        let mut candidates: Vec<Candidate> = Vec::new();

        {
            let mut tracked = self.tracked.lock();
            for view in active_map.values() {
                if view.node_type != CODEX_NODE_TYPE
                    || view.reason != QUOTA_REASON
                    || view.permanent
                    || view.until_ms <= started_ms
                {
                    continue;
                }
                quota_penalties_count += 1;
                let node_key = format!("{CODEX_NODE_TYPE}:{}", view.vm_id);
                let Some(grant) = cp.engine.config_snapshot().codex_grant(&node_key) else {
                    continue;
                };
                seen_keys.insert(node_key.clone());

                let prev = tracked.get(&node_key).cloned();
                let same_penalty = prev
                    .as_ref()
                    .is_some_and(|p| p.until_ms == view.until_ms && p.grant == grant);
                let first_seen_ms = view.updated_at_ms.unwrap_or_else(|| {
                    if same_penalty {
                        prev.as_ref().map(|p| p.first_seen_ms).unwrap_or(started_ms)
                    } else {
                        started_ms
                    }
                });
                let last_attempt_ms = if same_penalty {
                    prev.as_ref().map(|p| p.last_attempt_ms).unwrap_or(0)
                } else {
                    0
                };
                let next_eligible_ms = if same_penalty {
                    prev.as_ref().map(|p| p.next_eligible_ms).unwrap_or(0)
                } else {
                    0
                };
                tracked.insert(
                    node_key.clone(),
                    TrackedPenalty {
                        grant: grant.clone(),
                        first_seen_ms,
                        until_ms: view.until_ms,
                        last_attempt_ms,
                        next_eligible_ms,
                    },
                );

                if view.until_ms - started_ms <= min_remaining_ms {
                    Self::log_record(&json!({
                        "node_key": node_key,
                        "vm_id": view.vm_id,
                        "action": "skipped",
                        "reason": "expiring_soon",
                    }));
                    items.push(json!({
                        "node_key": node_key,
                        "vm_id": view.vm_id,
                        "action": "skipped",
                        "reason": "expiring_soon",
                    }));
                    continue;
                }
                if same_penalty && next_eligible_ms > started_ms {
                    continue;
                }
                if started_ms - first_seen_ms < min_age_ms {
                    Self::log_record(&json!({
                        "node_key": node_key,
                        "vm_id": view.vm_id,
                        "action": "skipped",
                        "reason": "penalty_too_young",
                    }));
                    items.push(json!({
                        "node_key": node_key,
                        "vm_id": view.vm_id,
                        "action": "skipped",
                        "reason": "penalty_too_young",
                    }));
                    continue;
                }
                candidates.push(Candidate {
                    grant,
                    vm_id: view.vm_id.clone(),
                    node_key,
                    first_seen_ms,
                });
            }
            tracked.retain(|k, _| seen_keys.contains(k));
            candidates.sort_by(|a, b| {
                let la = tracked
                    .get(&a.node_key)
                    .map(|e| e.last_attempt_ms)
                    .unwrap_or(0);
                let lb = tracked
                    .get(&b.node_key)
                    .map(|e| e.last_attempt_ms)
                    .unwrap_or(0);
                la.cmp(&lb)
                    .then_with(|| a.first_seen_ms.cmp(&b.first_seen_ms))
                    .then_with(|| a.node_key.cmp(&b.node_key))
            });
        }

        let candidates_count = candidates.len() + stale.len();

        for cand in candidates.into_iter().take(cfg.max_per_tick) {
            let expected_until = {
                let mut tracked = self.tracked.lock();
                if let Some(entry) = tracked.get_mut(&cand.node_key) {
                    entry.last_attempt_ms = started_ms;
                    Some(entry.until_ms)
                } else {
                    None
                }
            };
            probed_count += 1;

            let probe_result = match tokio::time::timeout(
                Duration::from_secs(PROBE_TIMEOUT_SECS),
                query_quota_for_grant(cp, &cand.vm_id, &cand.grant),
            )
            .await
            {
                Ok(v) => v,
                Err(_) => json!({ "ok": false, "code": "probe_timeout", "error": "probe_timeout" }),
            };

            let sample_res = extract_quota_sample(&probe_result);
            let decision = match &sample_res {
                Ok(sample) => evaluate_quota_cooldown_sample_at(
                    sample,
                    Some(cand.first_seen_ms),
                    CpRoutesState::now_ms(),
                ),
                Err(reason) => QuotaCooldownDecision {
                    clear: false,
                    reason: reason.clone(),
                },
            };

            let mut action = "skipped";
            let mut reason = decision.reason.clone();

            if decision.clear {
                // Re-read penalty before unrest; clear only if the exact same quota_exhausted until still matches.
                let now_check = CpRoutesState::now_ms();
                let fresh_penalties = Self::list_active_codex_penalties(cp, now_check, None).await;
                let still_same = fresh_penalties.get(&cand.vm_id).is_some_and(|cur| {
                    cp.engine
                        .config_snapshot()
                        .codex_grant(&cand.node_key)
                        .as_ref()
                        == Some(&cand.grant)
                        && cur.reason == QUOTA_REASON
                        && !cur.permanent
                        && expected_until.is_none_or(|exp| cur.until_ms == exp)
                });
                if !still_same {
                    reason = "unrest_failed".to_owned();
                    warn!(
                        node_key = %cand.node_key,
                        "quota cooldown penalty changed during probe; refusing to unrest"
                    );
                } else {
                    let until = fresh_penalties[&cand.vm_id].until_ms;
                    let engine_cleared = cp.engine.clear_codex_quota_penalty(
                        &cand.node_key,
                        &cand.grant,
                        until as u64,
                    );
                    let db_deleted = cp
                        .vm2_store
                        .scheduler_pools()
                        .clear_codex_quota_penalty(&cand.vm_id, &cand.grant, until)
                        .await
                        .unwrap_or_else(|err| {
                            warn!(error=%err,"failed to clear Codex quota penalty");
                            false
                        });
                    if engine_cleared || db_deleted {
                        action = "cleared";
                        cleared_count += 1;
                        self.tracked.lock().remove(&cand.node_key);
                        // Do not re-push the probe sample here; persist already pushed it and re-pushing could clobber newer traffic.
                        cp.notify_topology_resync(
                            "quota_cooldown_revalidated",
                            &["scheduler_pools", "vms"],
                        );
                    } else {
                        reason = "unrest_failed".to_owned();
                        warn!(
                            node_key = %cand.node_key,
                            "scheduler rejected unrest during quota cooldown revalidation"
                        );
                    }
                }
            }

            if matches!(reason.as_str(), "window_full" | "window_limited") {
                let mut tracked = self.tracked.lock();
                if let Some(entry) = tracked.get_mut(&cand.node_key) {
                    entry.next_eligible_ms =
                        started_ms + (cfg.recheck_backoff_secs as i64).saturating_mul(1000);
                }
            }

            let (sample_at, primary_pct, secondary_pct) = match &sample_res {
                Ok(s) => (
                    s.updated_at_ms.map(vm2_store::jscompat_local::iso_from_ms),
                    s.snapshot
                        .as_ref()
                        .and_then(|sn| num_val(sn.get("primary_used_percent"))),
                    s.snapshot
                        .as_ref()
                        .and_then(|sn| num_val(sn.get("secondary_used_percent"))),
                ),
                Err(_) => (None, None, None),
            };
            Self::log_record(&json!({
                "node_key": cand.node_key,
                "vm_id": cand.vm_id,
                "action": action,
                "reason": reason,
                "penalty_since": vm2_store::jscompat_local::iso_from_ms(cand.first_seen_ms),
                "penalty_until": expected_until.map(vm2_store::jscompat_local::iso_from_ms),
                "sample_at": sample_at,
                "primary_used_percent": primary_pct,
                "secondary_used_percent": secondary_pct,
            }));
            items.push(json!({
                "node_key": cand.node_key,
                "vm_id": cand.vm_id,
                "action": action,
                "reason": reason,
            }));
        }

        {
            // Rotate across expired balances so a slow tick does not starve the tail of the fleet.
            let mut checks = self.credits.lock();
            stale.sort_by_key(|(id, _)| checks.get(id.as_str()).and_then(|c| c.retry_at));
            let pending: HashSet<_> = stale.iter().map(|(id, _)| id.as_str()).collect();
            let now = Instant::now();
            checks.retain(|id, check| {
                pending.contains(id.as_str()) || check.retry_at.is_none_or(|at| at > now)
            });
        }
        if let Some(check) = cp.engine.codex_credit_recheck.get() {
            for (id, grant) in stale {
                if probed_count >= cfg.max_per_tick {
                    break;
                }
                let Some(mut result) = check(&id, grant) else {
                    continue;
                };
                probed_count += 1;
                let recovered = result.changed().await.is_ok() && *result.borrow();
                items.push(json!({
                    "vm_id": id,
                    "action": "recheck_credits",
                    "recovered": recovered,
                }));
            }
        }

        if quota_penalties_count > 0 {
            Self::log_record(&json!({
                "action": "tick",
                "penalties": penalties_count,
                "quota_penalties": quota_penalties_count,
                "candidates": candidates_count,
                "probed": probed_count,
                "cleared": cleared_count,
            }));
        }

        let summary = json!({
            "at": vm2_store::jscompat_local::iso_from_ms(started_ms),
            "duration_ms": (CpRoutesState::now_ms() - started_ms).max(0),
            "penalties": penalties_count,
            "quota_penalties": quota_penalties_count,
            "candidates": candidates_count,
            "probed": probed_count,
            "cleared": cleared_count,
            "items": items,
        });
        *self.last_run.lock() = Some(summary.clone());
        summary
    }

    fn log_record(payload: &Value) {
        let mut obj = payload.as_object().cloned().unwrap_or_default();
        obj.insert("event".into(), json!("quota_cooldown_revalidation"));
        let line = serde_json::Value::Object(obj);
        info!("[quota-cooldown-revalidation] {line}");
    }
}

#[cfg(test)]
mod tests;
