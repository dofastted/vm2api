//! `#4190` Codex quota cooldown out-of-band revalidation monitor.
//!
//! 1:1 port of `src/lib/scheduler/quota-cooldown-revalidation.mjs`.
//!
//! Periodically revalidates active `codex_vm` `quota_exhausted` node cooldowns on the Leader
//! using the read-only `query_openai_quota_for_slot` probe and clears a cooldown ONLY when
//! all five guards hold:
//! 1. Only `codex_vm`, `reason == "quota_exhausted"`, non-permanent (`until < 8e15`), unexpired.
//! 2. Respects `min_remaining_secs`, `min_penalty_age_secs`, per-slot `recheck_backoff_secs`
//!    after conclusive negative answers (`window_full` / `window_limited`), serial execution
//!    (`concurrency = 1`), `max_per_tick`, and 60s probe timeout.
//! 3. Sample validity: `ok == true`, snapshot has finite `primary_used_percent < 100` &
//!    `secondary_used_percent < 100`, parseable `updated_at` strictly `> penalty_since_ms`,
//!    and neither `quota.status_5h` nor `quota.status_7d` is `"limited"`.
//! 4. Re-read active penalty immediately before `unrest`: clears only while `reason == "quota_exhausted"`
//!    and `until` still matches the penalty that was verified.
//! 5. Hot-configurable via `routing.quota_cooldown_revalidation` and strictly Leader-only.

use crate::cp_routes::CpRoutesState;
use crate::cp_routes::vm_codex::query_openai_quota_for_slot;
use parking_lot::Mutex;
use scheduler_proto::{NodeKey, NodeType, UnrestRequest};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use tracing::{info, warn};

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

fn to_ms(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Null => None,
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()).map(|x| x as i64),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            if let Ok(n) = t.parse::<f64>() {
                if n.is_finite() {
                    return Some(n as i64);
                }
            }
            vm2_core::jscompat_local::time::date_parse(t)
                .filter(|x| x.is_finite())
                .map(|x| x as i64)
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
pub struct QuotaSample {
    pub snapshot: Option<Value>,
    pub quota: Option<Value>,
    pub credits: Option<Value>,
    pub updated_at_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct QuotaCooldownDecision {
    pub clear: bool,
    pub reason: String,
}

/// 1:1 port of `extractQuotaSample(result)`.
pub fn extract_quota_sample(result: &Value) -> Result<QuotaSample, String> {
    let Some(obj) = result.as_object() else {
        return Err("probe_failed".to_owned());
    };
    if obj.get("ok").and_then(Value::as_bool) != Some(true) {
        let reason = obj
            .get("error")
            .or_else(|| obj.get("code"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("probe_failed");
        return Err(reason.to_owned());
    }
    let usage = obj.get("usage").filter(|v| v.is_object());
    let data = obj.get("data").filter(|v| v.is_object());
    let snapshot = usage
        .and_then(|u| u.get("snapshot"))
        .or_else(|| obj.get("snapshot"))
        .or_else(|| {
            data.and_then(|d| d.get("usage"))
                .and_then(|u| u.get("snapshot"))
        })
        .filter(|v| v.is_object())
        .cloned();
    let quota = obj
        .get("quota")
        .or_else(|| usage.and_then(|u| u.get("quota")))
        .or_else(|| data.and_then(|d| d.get("quota")))
        .filter(|v| v.is_object())
        .cloned();
    let credits = obj
        .get("credits")
        .or_else(|| data.and_then(|d| d.get("credits")))
        .filter(|v| v.is_object())
        .cloned();
    let updated_at_ms = to_ms(
        snapshot
            .as_ref()
            .and_then(|s| s.get("updated_at"))
            .or_else(|| obj.get("fetched_at"))
            .or_else(|| data.and_then(|d| d.get("probed_at"))),
    );
    Ok(QuotaSample {
        snapshot,
        quota,
        credits,
        updated_at_ms,
    })
}

fn sample_has_spendable_credits(sample: &QuotaSample, now_ms: i64) -> bool {
    let Some(credits) = sample.credits.as_ref().and_then(Value::as_object) else {
        return false;
    };
    let has_credits = as_bool(
        credits
            .get("has_credits")
            .or_else(|| credits.get("hasCredits")),
        false,
    );
    let unlimited = as_bool(credits.get("unlimited"), false);
    if !unlimited && !has_credits {
        return false;
    }
    let fetched_at_ms = to_ms(credits.get("fetched_at")).or(sample.updated_at_ms);
    let Some(fetched_at_ms) = fetched_at_ms else {
        return false;
    };
    let ttl_ms = scheduler_proto::CODEX_CREDITS_TTL_MS as i64;
    now_ms.saturating_sub(fetched_at_ms) <= ttl_ms
}

/// 1:1 port of `evaluateQuotaCooldownSample`, plus fresh spendable Codex credits early-clear.
pub fn evaluate_quota_cooldown_sample(
    sample: &QuotaSample,
    penalty_since_ms: Option<i64>,
) -> QuotaCooldownDecision {
    let now_ms = sample.updated_at_ms.unwrap_or_else(CpRoutesState::now_ms);
    evaluate_quota_cooldown_sample_at(sample, penalty_since_ms, now_ms)
}

/// Clock-injectable variant of [`evaluate_quota_cooldown_sample`] for TTL-aware credits checks.
pub fn evaluate_quota_cooldown_sample_at(
    sample: &QuotaSample,
    penalty_since_ms: Option<i64>,
    now_ms: i64,
) -> QuotaCooldownDecision {
    let Some(snapshot) = sample.snapshot.as_ref().and_then(Value::as_object) else {
        return QuotaCooldownDecision {
            clear: false,
            reason: "sample_missing".to_owned(),
        };
    };
    let primary = num_val(snapshot.get("primary_used_percent"));
    let secondary = num_val(snapshot.get("secondary_used_percent"));
    let (Some(primary), Some(secondary)) = (primary, secondary) else {
        return QuotaCooldownDecision {
            clear: false,
            reason: "window_missing".to_owned(),
        };
    };
    let Some(updated_at_ms) = sample.updated_at_ms else {
        return QuotaCooldownDecision {
            clear: false,
            reason: "sample_time_missing".to_owned(),
        };
    };
    if let Some(since_ms) = penalty_since_ms {
        if updated_at_ms <= since_ms {
            return QuotaCooldownDecision {
                clear: false,
                reason: "sample_stale".to_owned(),
            };
        }
    }
    if sample_has_spendable_credits(sample, now_ms) {
        return QuotaCooldownDecision {
            clear: true,
            reason: "credits_spendable".to_owned(),
        };
    }
    if primary >= 100.0 || secondary >= 100.0 {
        return QuotaCooldownDecision {
            clear: false,
            reason: "window_full".to_owned(),
        };
    }
    let st5 = sample
        .quota
        .as_ref()
        .and_then(|q| q.get("status_5h"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let st7 = sample
        .quota
        .as_ref()
        .and_then(|q| q.get("status_7d"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if st5 == "limited" || st7 == "limited" {
        return QuotaCooldownDecision {
            clear: false,
            reason: "window_limited".to_owned(),
        };
    }
    QuotaCooldownDecision {
        clear: true,
        reason: "windows_recovered".to_owned(),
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
    first_seen_ms: i64,
    until_ms: i64,
    last_attempt_ms: i64,
    next_eligible_ms: i64,
}

#[derive(Clone, Debug)]
struct Candidate {
    vm_id: String,
    node_key: String,
    first_seen_ms: i64,
}

pub struct CodexCooldownRevalidator {
    config: Mutex<QuotaCooldownRevalidationConfig>,
    tracked: Mutex<HashMap<String, TrackedPenalty>>,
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

    /// Invoked by the Leader `JobRunner` heartbeat tick; respects `config.interval_secs` dynamically.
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
    ) -> HashMap<String, ActivePenaltyView> {
        let db_rows = cp
            .vm2_store
            .scheduler_pools()
            .list_active_node_penalties(Some(now_ms))
            .await
            .unwrap_or_default();
        let mut db_by_vm: HashMap<String, (i64, String, Option<i64>)> = HashMap::new();
        for row in db_rows {
            if row.node_type == CODEX_NODE_TYPE && row.model_scope == "*" {
                let updated_ms = vm2_core::jscompat_local::time::date_parse(&row.updated_at)
                    .filter(|x| x.is_finite())
                    .map(|x| x as i64);
                db_by_vm.insert(row.node_id, (row.cooldown_until_ms, row.reason, updated_ms));
            }
        }

        let live = cp.engine.live_snapshot();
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

        // Also include any PG-persisted `codex_vm` penalties whose node hasn't hydrated into
        // `live.nodes` yet (e.g., immediately after restart before topology push).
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

    /// Execute one serial revalidation pass over active `codex_vm` `quota_exhausted` penalties.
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

        let active_map = Self::list_active_codex_penalties(cp, started_ms).await;
        let penalties_count = active_map.len();
        let min_age_ms = (cfg.min_penalty_age_secs as i64).saturating_mul(1000);
        let min_remaining_ms = (cfg.min_remaining_secs as i64).saturating_mul(1000);
        let mut seen_keys = HashSet::new();
        let mut candidates: Vec<Candidate> = Vec::new();

        {
            let mut tracked = self.tracked.lock();
            for view in active_map.values() {
                // Guard 1: strictly `codex_vm`, `quota_exhausted`, non-permanent, unexpired.
                if view.node_type != CODEX_NODE_TYPE
                    || view.reason != QUOTA_REASON
                    || view.permanent
                    || view.until_ms <= started_ms
                {
                    continue;
                }
                quota_penalties_count += 1;
                let node_key = format!("{CODEX_NODE_TYPE}:{}", view.vm_id);
                seen_keys.insert(node_key.clone());

                let prev = tracked.get(&node_key).cloned();
                let same_penalty = prev.as_ref().is_some_and(|p| p.until_ms == view.until_ms);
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
                        first_seen_ms,
                        until_ms: view.until_ms,
                        last_attempt_ms,
                        next_eligible_ms,
                    },
                );

                // Guard 2a: expiring soon.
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
                // Guard 2b: recent conclusive negative backoff.
                if same_penalty && next_eligible_ms > started_ms {
                    continue;
                }
                // Guard 2c: penalty too young.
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

        let candidates_count = candidates.len();

        // Guard 2d: serial (`concurrency = 1`), capped by `max_per_tick`, 60s probe timeout.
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
                query_openai_quota_for_slot(cp, &cand.vm_id),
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
                // Guard 4: re-read active penalty before unrest; proceed ONLY if exact same
                // `quota_exhausted` penalty with identical `until` is still active.
                let now_check = CpRoutesState::now_ms();
                let fresh_penalties = Self::list_active_codex_penalties(cp, now_check).await;
                let still_same = fresh_penalties.get(&cand.vm_id).is_some_and(|cur| {
                    cur.reason == QUOTA_REASON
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
                    let unrest_resp = cp.engine.unrest(UnrestRequest {
                        node_key: NodeKey::from(cand.node_key.as_str()),
                        model_scope: None,
                        permanent_only: false,
                        clear_ban: false,
                        credential_replaced: false,
                    });
                    let db_deleted = cp
                        .vm2_store
                        .scheduler_pools()
                        .delete_node_penalty(CODEX_NODE_TYPE, &cand.vm_id, Some("*"))
                        .await
                        .unwrap_or(false);
                    let engine_cleared = unrest_resp.ok
                        && (unrest_resp.cleared_cooldowns > 0 || unrest_resp.sink_cleared);
                    if engine_cleared || db_deleted {
                        action = "cleared";
                        cleared_count += 1;
                        self.tracked.lock().remove(&cand.node_key);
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
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn revalidation_clears_quota_cooldown_on_fresh_spendable_credits_even_at_100_pct() {
        let now = 1_700_000_000_000i64;
        let penalty_since = now - 120_000;
        let exhausted_snap = json!({
            "primary_used_percent": 100.0,
            "secondary_used_percent": 100.0,
        });

        let fresh_credits_sample = QuotaSample {
            snapshot: Some(exhausted_snap.clone()),
            quota: None,
            updated_at_ms: Some(now - 5_000),
            credits: Some(json!({
                "has_credits": true,
                "unlimited": false,
                "balance": "8.25",
                "fetched_at": now - 30_000
            })),
        };
        let eval_fresh =
            evaluate_quota_cooldown_sample_at(&fresh_credits_sample, Some(penalty_since), now);
        assert!(eval_fresh.clear);
        assert_eq!(eval_fresh.reason, "credits_spendable");

        let unlimited_sample = QuotaSample {
            snapshot: Some(exhausted_snap.clone()),
            quota: None,
            updated_at_ms: Some(now - 5_000),
            credits: Some(json!({
                "has_credits": false,
                "unlimited": true,
                "fetched_at": now - 10_000
            })),
        };
        let eval_unlim =
            evaluate_quota_cooldown_sample_at(&unlimited_sample, Some(penalty_since), now);
        assert!(eval_unlim.clear);
        assert_eq!(eval_unlim.reason, "credits_spendable");

        // Expired credits (> 10m TTL) must NOT clear a 100%-exhausted slot.
        let expired_credits_sample = QuotaSample {
            snapshot: Some(exhausted_snap.clone()),
            quota: None,
            updated_at_ms: Some(now - 5_000),
            credits: Some(json!({
                "has_credits": true,
                "unlimited": false,
                "fetched_at": now - 11 * 60 * 1000
            })),
        };
        let eval_expired =
            evaluate_quota_cooldown_sample_at(&expired_credits_sample, Some(penalty_since), now);
        assert!(!eval_expired.clear);
        assert_eq!(eval_expired.reason, "window_full");

        // Stale sample predating the penalty must never clear even with credits.
        let stale_sample = QuotaSample {
            snapshot: Some(exhausted_snap),
            quota: None,
            updated_at_ms: Some(penalty_since - 1_000),
            credits: Some(json!({
                "has_credits": true,
                "unlimited": true,
                "fetched_at": now - 1_000
            })),
        };
        let eval_stale = evaluate_quota_cooldown_sample_at(&stale_sample, Some(penalty_since), now);
        assert!(!eval_stale.clear);
        assert_eq!(eval_stale.reason, "sample_stale");
    }
}
