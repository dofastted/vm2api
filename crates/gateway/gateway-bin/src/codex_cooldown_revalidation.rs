//! `#4190` Codex quota cooldown out-of-band revalidation monitor.
//!
//! Periodically revalidates active `codex_vm` `quota_exhausted` node cooldowns on the Leader
//! using the read-only `query_openai_quota_for_slot` probe and clears a cooldown ONLY when
//! all five guards hold:
//! 1. Only `codex_vm`, `reason == "quota_exhausted"`, non-permanent (`until < 8e15`), unexpired.
//! 2. Respects `min_remaining_secs`, `min_penalty_age_secs`, per-slot `recheck_backoff_secs`
//!    after conclusive negative answers (`window_full` / `window_limited`), serial execution
//!    (`concurrency = 1`), `max_per_tick`, and 60s probe timeout.
//! 3. Require a complete, fresh sample (two readings or an explicit weekly-only primary).
//!    Unless fresh spendable credits apply, no window may be full or limited.
//! 4. Re-read active penalty immediately before `unrest`: clears only while `reason == "quota_exhausted"`
//!    and `until` still matches the penalty that was verified.
//! 5. Hot-configurable via `routing.quota_cooldown_revalidation` and strictly Leader-only.
//!
//! An expired positive balance behind a plan gate has no penalty to clear. Selection and
//! the periodic scan share a read-only refresh for these slots and never call `unrest`.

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

/// One standard window of a probe sample, as the scheduler node stores it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct SampleWindow {
    used_pct: Option<f32>,
    reset_at_ms: Option<u64>,
}

/// The 5h / 7d readings of a probe sample, classified by the same normalizer the panel, the
/// persisted `codex.usage` view and the control-plane telemetry use
/// (`vm2_schedcfg::codex::normalize_codex_limits`): a window without `window_minutes` takes the
/// role its sibling leaves free, and a custom-length window (24h, …) is neither 5h nor 7d. A
/// relative reset (`reset_after_seconds`) counts from the sample's own time, not the push time.
fn sample_windows(sample: &QuotaSample) -> (SampleWindow, SampleWindow) {
    let Some(snapshot) = sample.snapshot.as_ref().filter(|s| s.is_object()) else {
        return Default::default();
    };
    let limits = vm2_schedcfg::codex::normalize_codex_limits(snapshot);
    let window = |key: &str| {
        let used_pct = limits
            .get(format!("used_{key}_percent"))
            .and_then(Value::as_f64)
            .filter(|p| p.is_finite())
            .map(|p| p.clamp(0.0, 100.0) as f32);
        let reset_at_ms = to_ms(limits.get(format!("reset_{key}_at")))
            .or_else(|| {
                let after = limits
                    .get(format!("reset_{key}_seconds"))
                    .and_then(Value::as_f64)
                    .filter(|s| s.is_finite() && *s > 0.0)?;
                Some(sample.updated_at_ms? + (after * 1000.0).ceil() as i64)
            })
            .filter(|ms| *ms > 0)
            .map(|ms| ms as u64);
        SampleWindow {
            used_pct,
            reset_at_ms,
        }
    };
    (window("5h"), window("7d"))
}

/// Credits reading of a probe sample in the passive `CodexCreditsHeaders` shape. The sample
/// carries its own fetch time, so the TTL keeps the real age of the reading instead of the
/// push time. A sample without both flags or without a timestamp yields `None` and leaves the
/// node state untouched.
fn codex_credits_from_sample(sample: &QuotaSample) -> Option<CodexCreditsHeaders> {
    let credits = sample.credits.as_ref()?.as_object()?;
    let flag = |key: &str| -> Option<bool> {
        match credits.get(key)? {
            Value::Bool(b) => Some(*b),
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => None,
            },
            Value::Number(n) => Some(n.as_f64().unwrap_or(0.0) != 0.0),
            _ => None,
        }
    };
    let has_credits = flag("has_credits").or_else(|| flag("hasCredits"))?;
    let unlimited = flag("unlimited")?;
    let balance = credits
        .get("balance")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let fetched_at_ms = to_ms(credits.get("fetched_at"))
        .or(sample.updated_at_ms)
        .filter(|ms| *ms > 0)?;
    Some(CodexCreditsHeaders {
        has_credits,
        unlimited,
        balance,
        fetched_at_ms: fetched_at_ms as u64,
    })
}

/// Build the `DataPlane` telemetry update that installs a probe sample on a node. A window the
/// sample does not carry stays untouched unless explicitly retired by WHAM. The batch is flagged as an
/// official probe reading: it is an admission fact, not a traffic observation, and must stay out
/// of the passive `quota_samples` cache.
fn quota_telemetry_from_sample(
    node_key: NodeKey,
    sample: &QuotaSample,
    [clear_used, clear_reset]: [bool; 2],
) -> Option<NodeTelemetryUpdate> {
    let (w5, w7) = sample_windows(sample);
    let credits = codex_credits_from_sample(sample);
    if !clear_used
        && !clear_reset
        && w5 == SampleWindow::default()
        && w7 == SampleWindow::default()
        && credits.is_none()
    {
        return None;
    }
    let sampled_at = sample
        .updated_at_ms
        .filter(|ms| *ms > 0)
        .map(|ms| ms as u64);
    let reset_5h = w5.reset_at_ms.map(Some).or(clear_reset.then_some(None));
    Some(NodeTelemetryUpdate {
        node_key,
        quota_util_5h_pct: w5.used_pct.or(clear_used.then_some(0.0)),
        codex_5h_absent: clear_used,
        quota_util_7d_pct: w7.used_pct,
        quota_reset_5h_at_ms: reset_5h,
        quota_reset_7d_at_ms: w7.reset_at_ms.map(Some),
        has_spendable_credits: credits.as_ref().map(CodexCreditsHeaders::is_spendable),
        codex_credits_expires_at_ms: credits.as_ref().map(CodexCreditsHeaders::expires_at_ms),
        codex_credits_balance: credits
            .as_ref()
            .map(|c| c.balance.as_deref().map(CompactString::from)),
        // The credits are ordered by their own fetch time, not the windows' (#4635 review P1-1).
        codex_credits_sampled_at_ms: credits.as_ref().map(|c| c.fetched_at_ms),
        quota_official_probe: Some(true),
        quota_sampled_at_ms: sampled_at,
        codex_reset_sampled_at_ms: Some([reset_5h.and(sampled_at), w7.reset_at_ms.and(sampled_at)]),
        ..Default::default()
    })
}

/// Push a revalidated probe sample into the scheduler node state. `unrest` only drops the
/// penalty; the quota reading that closed the gate stays in memory and a cleared slot gets no
/// traffic to refresh it. Returns whether the engine accepted an update.
#[cfg(test)]
fn push_fresh_quota_sample(
    engine: &SchedulerEngine,
    node_key: NodeKey,
    sample: &QuotaSample,
) -> bool {
    let Some(grant) = engine.config_snapshot().codex_grant(&node_key) else {
        return false;
    };
    push_quota_sample(
        engine,
        node_key,
        sample,
        [false; 2],
        Default::default(),
        None,
        &grant,
    )
}

fn push_quota_sample(
    engine: &SchedulerEngine,
    node_key: NodeKey,
    sample: &QuotaSample,
    clear_5h: [bool; 2],
    future: [Option<scheduler_proto::codex_quota::FutureClamp>; 5],
    seed_origin: Option<scheduler_proto::codex_quota::QuotaOrigin>,
    grant: &scheduler_proto::CodexGrant,
) -> bool {
    // Not owned by the Rust dataplane: the control-plane telemetry carries the dynamic Codex
    // quota itself, a second writer would only race it.
    if !engine.is_dataplane_owned(NodeType::CodexVm) || !engine.node_configured(node_key.as_str()) {
        return false;
    }
    let Some(mut update) = quota_telemetry_from_sample(node_key, sample, clear_5h) else {
        return false;
    };
    update.codex_quota_future = future;
    update.codex_seed_origin = seed_origin;
    let source = TelemetrySource::DataPlane;
    engine
        .update_telemetry_from_at(
            source,
            TelemetryBatchRequest {
                source,
                nodes: vec![update],
            },
            engine.now_ms(),
            grant,
        )
        .updated
        > 0
}

/// Install the Codex quota reading a `query_openai_quota_upstream` caller (`openai-quota/refresh`,
/// the slot probe, the usage-probe monitor) just persisted. While the Rust dataplane owns Codex
/// the control-plane telemetry omits dynamic quota (`omit_codex_dynamic`), so without this push
/// the reading reaches vm.json and `codex_slot_runtime` but never the scheduler node; only live
/// traffic headers would move it. `usage` is the persisted `build_codex_usage_view` shape.
pub(crate) fn push_grant_quota_reading(
    engine: &SchedulerEngine,
    vm_id: &str,
    usage: &Value,
    credits: Option<&Value>,
    fetched_at_ms: i64,
    grant: &scheduler_proto::CodexGrant,
    extra: &serde_json::Map<String, Value>,
) -> bool {
    let sample = QuotaSample {
        snapshot: usage.get("snapshot").filter(|v| v.is_object()).cloned(),
        quota: usage.get("quota").filter(|v| v.is_object()).cloned(),
        credits: credits.filter(|v| v.is_object()).cloned(),
        updated_at_ms: Some(fetched_at_ms),
    };
    push_quota_sample(
        engine,
        NodeKey::from(format!("{CODEX_NODE_TYPE}:{vm_id}")),
        &sample,
        CLEARED_5H.map(|(_, key)| extra.contains_key(key)),
        Default::default(),
        None,
        grant,
    )
}

#[cfg(test)]
fn push_persisted_quota_reading(
    engine: &SchedulerEngine,
    vm_id: &str,
    usage: &Value,
    credits: Option<&Value>,
    fetched_at_ms: i64,
) -> bool {
    let Some(grant) = engine
        .config_snapshot()
        .codex_grant(&format!("{CODEX_NODE_TYPE}:{vm_id}"))
    else {
        return false;
    };
    push_grant_quota_reading(
        engine,
        vm_id,
        usage,
        credits,
        fetched_at_ms,
        &grant,
        &Default::default(),
    )
}

/// A probe sample carrying only the given standard windows, filed under their canonical roles
/// (`primary` = 5h, `secondary` = 7d) and dated by their own sample time (the caller groups
/// windows that share one).
fn window_sample(
    windows: &[(&str, &vm2_schedcfg::codex::CodexWindowReading)],
    sampled_ms: u64,
) -> QuotaSample {
    let mut snapshot = serde_json::Map::new();
    for (id, w) in windows {
        let (role, minutes) = if *id == "5h" {
            ("primary", 300)
        } else {
            ("secondary", 10080)
        };
        if let Some(used) = w.used_percent {
            snapshot.insert(format!("{role}_used_percent"), json!(used));
        }
        snapshot.insert(format!("{role}_window_minutes"), json!(minutes));
        if let reset = w.absolute_reset()
            && !reset.is_null()
        {
            snapshot.insert(format!("{role}_reset_at"), reset);
        }
    }
    snapshot.insert("updated_at".into(), json!(sampled_ms));
    QuotaSample {
        snapshot: Some(Value::Object(snapshot)),
        quota: None,
        credits: None,
        updated_at_ms: Some(sampled_ms as i64),
    }
}

/// Restart / promotion: re-enter each Codex slot's persisted quota reading into the scheduler.
/// While the Rust dataplane owns Codex the control-plane telemetry omits dynamic Codex quota, so
/// without this seed every Codex node boots at 0% until live traffic or a new probe.
///
/// vm.json (`codex.extra`, `codex.usage`) and the `codex_slot_runtime` row are both candidates
/// (either write can fail after the other, and the data plane's write-behind only updates the
/// row), picked field by field (#4635 review P1-1 / P1-3): each standard window from the reading
/// that sampled it last, the credits by their own `fetched_at`. Each is pushed with its own
/// sample time, so the node orders it against traffic a deferred seed lands after. A field that
/// cannot be dated is not seeded: stamped "now", it would outrank that traffic. The row's
/// `usage_updated_at` is not a window time: the data plane advances it on every event, a 429 that
/// only left `codex_limited_until` included. `slots` yields `(vm record, runtime row)`; returns
/// how many nodes accepted a reading.
#[cfg(test)]
pub(crate) fn seed_scheduler_from_codex_slots(
    engine: &SchedulerEngine,
    slots: impl IntoIterator<Item = (Value, Option<Value>)>,
    now_ms: i64,
) -> usize {
    seed_scheduler_from_codex_slots_read(engine, slots, now_ms, RuntimeRows::Loaded)
}

/// Whether the seed's runtime rows were read. A `None` row of a [`Self::Loaded`] read means the
/// slot has no row; after a [`Self::Failed`] read nothing is known about the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RuntimeRows {
    Loaded,
    Failed,
}

/// [`seed_scheduler_from_codex_slots`] stating whether the runtime rows were read. Each field is
/// pushed with its origin (`QuotaOrigin`): the row at its commit revision, or vm.json. vm.json
/// read because the rows failed is not known to be the committed reading, so on a same-time tie
/// it never replaces a held value (#4680 review P1-3).
pub(crate) fn seed_scheduler_from_codex_slots_read(
    engine: &SchedulerEngine,
    slots: impl IntoIterator<Item = (Value, Option<Value>)>,
    now_ms: i64,
    rows: RuntimeRows,
) -> usize {
    use scheduler_proto::codex_quota::QuotaOrigin;
    use vm2_schedcfg::codex_quota_record::ReadingSource;
    let mut seeded = 0;
    for (vm, runtime) in slots {
        if !vm2_schedcfg::codex::is_codex_vm(&vm) {
            continue;
        }
        let Some(vm_id) = vm
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        // Field by field under the one merge rule (#4649 review round 4): each of 5h / 7d /
        // credits from the stored reading that sampled it last, readings of another account
        // skipped, a sample time ahead of the clock ranked oldest.
        let Ok(now_ms) = u64::try_from(now_ms) else {
            continue;
        };
        let (picked, from) = vm2_schedcfg::codex_quota_record::newest_codex_reading_sourced(
            &vm,
            runtime.as_ref(),
            now_ms,
        );
        let revision = runtime
            .as_ref()
            .map_or(0, vm2_schedcfg::codex_quota_record::runtime_revision);
        let origin = |f: QuotaField| match (from[f as usize], rows) {
            (Some(ReadingSource::Row), _) => QuotaOrigin::Row(revision),
            (_, RuntimeRows::Loaded) => QuotaOrigin::Disk,
            (_, RuntimeRows::Failed) => QuotaOrigin::DiskFallback,
        };
        // Keep equal-time utilization and reset fields of one origin in the same update.
        let mut by_time = std::collections::BTreeMap::new();
        for f in QuotaField::WINDOWS.into_iter().chain(QuotaField::RESETS) {
            if let Some(Stamped {
                value,
                at: Some(at),
            }) = picked.get(f)
            {
                let origin = origin(f);
                let group = u8::from(matches!(origin, QuotaOrigin::Row(_)));
                let (_, windows, clear) =
                    by_time
                        .entry((*at, group))
                        .or_insert((origin, Vec::new(), [false; 2]));
                match value {
                    FieldValue::Window(w) => windows.push((f.id(), w)),
                    FieldValue::Cleared5h => clear[usize::from(f == QuotaField::Reset5h)] = true,
                    FieldValue::Credits(_) => unreachable!("window field"),
                }
            }
        }
        let mut samples: Vec<_> = by_time
            .into_iter()
            .map(|((at, _), (origin, windows, clear))| (window_sample(&windows, at), origin, clear))
            .collect();
        if let Some(Stamped {
            value: FieldValue::Credits(credits),
            at: Some(at),
        }) = picked.get(QuotaField::Credits)
        {
            samples.push((
                QuotaSample {
                    snapshot: None,
                    quota: None,
                    credits: Some(credits.clone()),
                    updated_at_ms: Some(*at as i64),
                },
                origin(QuotaField::Credits),
                [false; 2],
            ));
        }
        let node_key = NodeKey::from(format!("{CODEX_NODE_TYPE}:{vm_id}"));
        if rows == RuntimeRows::Failed {
            engine.set_codex_seed_pending(&node_key, true);
        }
        let grant = vm2_schedcfg::codex::quota_grant(&vm);
        let mut accepted = false;
        for (sample, origin, clear) in &samples {
            accepted |= push_quota_sample(
                engine,
                node_key.clone(),
                sample,
                *clear,
                picked.future.clone(),
                Some(*origin),
                &grant,
            );
        }
        if accepted {
            seeded += 1;
        }
    }
    seeded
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
    // WHAM can return just a weekly primary. A partial second window is not
    // evidence of a single-window account; never infer a missing window from zero.
    let weekly_only = primary.is_some_and(|p| p >= 0.0)
        && num_val(snapshot.get("primary_window_minutes")) == Some(WINDOW_7D_MINUTES as f64)
        && [
            "secondary_used_percent",
            "secondary_window_minutes",
            "secondary_reset_at",
            "secondary_reset_after_seconds",
        ]
        .iter()
        .all(|key| snapshot.get(*key).is_none_or(Value::is_null));
    if primary.is_none() || (secondary.is_none() && !weekly_only) {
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
    if primary.is_some_and(|p| p >= 100.0) || secondary.is_some_and(|p| p >= 100.0) {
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
        // Reimports have no cooldown to revalidate. Probe independently of the
        // periodic job's enable switch and backoff, with one pending grant per slot.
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
        // Bound fan-out even across disjoint pools. No task queues behind a slow read.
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
            // A successful query already pushed telemetry. Only a new admission pass can
            // authorize the slot, including any 429 that arrived while the read was pending.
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
                // Guard 4: re-read active penalty before unrest; proceed ONLY if exact same
                // `quota_exhausted` penalty with identical `until` is still active.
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
                        // The penalty is gone; the reading that closed the quota gate was
                        // already replaced when the probe persisted its sample
                        // (`persist_quota_snapshot_and_runtime` → `push_persisted_quota_reading`,
                        // ordered against newer traffic samples). Pushing it again here would
                        // overwrite a traffic reading that arrived since.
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
            // A tick can run less often than the credit TTL. Rotate through the fleet
            // instead of spending every tick on the same first few expired balances.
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

    const NODE_KEY: &str = "codex_vm:vm-test";
    /// The fixture clock's start: every test reads time from the engine's manual clock and moves
    /// it explicitly, so a sample and the reading after it never share or straddle a millisecond.
    const CLOCK_T0: u64 = 1_800_000_000_000;

    fn boot_codex_engine() -> SchedulerEngine {
        boot_codex_engine_with_clock().0
    }

    /// A Codex-owning engine on a manual clock, bootstrapped with the hand-written fixture node.
    fn boot_codex_engine_with_clock()
    -> (SchedulerEngine, std::sync::Arc<scheduler_core::ManualClock>) {
        let clock = std::sync::Arc::new(scheduler_core::ManualClock::new(CLOCK_T0));
        let engine = SchedulerEngine::with_clock(
            scheduler_core::EngineOptions::default(),
            std::sync::Arc::clone(&clock) as std::sync::Arc<dyn scheduler_core::Clock>,
        );
        engine.set_dataplane_owned_node_types(&[NodeType::CodexVm]);
        engine.bootstrap(codex_bootstrap_request());
        (engine, clock)
    }

    /// A Codex-owning engine whose topology is built the way the gateway builds it: the raw
    /// vm.json record and its `codex_slot_runtime` row go through `vm2_schedcfg::list_vms` and
    /// `build_config_snapshot`, so the node's `account_session_key` is whatever the real builder
    /// derives (nothing is filled in by hand).
    fn boot_codex_engine_from_records(
        vm: &Value,
        runtime: Option<&Value>,
    ) -> (SchedulerEngine, std::sync::Arc<scheduler_core::ManualClock>) {
        let clock = std::sync::Arc::new(scheduler_core::ManualClock::new(CLOCK_T0));
        let engine = SchedulerEngine::with_clock(
            scheduler_core::EngineOptions::default(),
            std::sync::Arc::clone(&clock) as std::sync::Arc<dyn scheduler_core::Clock>,
        );
        engine.set_dataplane_owned_node_types(&[NodeType::CodexVm]);
        let routing = json!({});
        let mut codex_runtime = HashMap::new();
        if let Some(rt) = runtime {
            codex_runtime.insert(vm["id"].as_str().unwrap().to_owned(), rt.clone());
        }
        let input = vm2_schedcfg::TopologyInput {
            vms: vm2_schedcfg::list_vms(std::slice::from_ref(vm), &routing, CLOCK_T0 as f64),
            codex_runtime,
            routing,
            config_version: 1,
            now_ms: CLOCK_T0 as f64,
            ..Default::default()
        };
        let snapshot = vm2_schedcfg::build_config_snapshot(&input)
            .config_snapshot()
            .expect("built topology decodes");
        assert!(
            snapshot
                .nodes
                .iter()
                .any(|n| n.node_key.as_str() == format!("codex_vm:{}", vm["id"].as_str().unwrap())),
            "the builder made the Codex node"
        );
        engine.bootstrap(scheduler_proto::BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-quota-reval-built"),
            role: scheduler_proto::Role::Leader,
            config_version: Some(1),
            config_snapshot: snapshot,
            ..Default::default()
        });
        (engine, clock)
    }

    /// A Codex slot record whose vm.json knows its ChatGPT account (`codex.chatgpt_account_id`).
    fn codex_vm_with_account(account: &str) -> Value {
        json!({
            "id": "vm-test",
            "platform": "openai",
            "status": "running",
            "schedulable": true,
            "codex": { "chatgpt_account_id": account },
        })
    }

    /// A `codex_slot_runtime` row as the data plane's write-behind creates it from a passive frame
    /// (`apply_codex_runtime_event_to_record` on no existing row): no `chatgpt_account_id`.
    fn passive_runtime_row(now_ms: u64, used_5h: &str, used_7d: &str) -> Value {
        let headers = codex_rate_limit_headers(used_5h, used_7d);
        let ev = gateway_upstream::quota_headers::extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-test",
            http::StatusCode::OK,
            &headers,
            None,
            now_ms,
        )
        .expect("passive frame yields a runtime event");
        let (rec, _) = crate::wiring::apply_codex_runtime_event_to_record(None, &ev, now_ms);
        assert!(rec.chatgpt_account_id.is_none());
        serde_json::to_value(rec).unwrap()
    }

    fn codex_rate_limit_headers(used_5h: &str, used_7d: &str) -> http::HeaderMap {
        let mut headers = http::HeaderMap::new();
        for (name, value) in [
            ("x-codex-primary-used-percent", used_5h),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-reset-after-seconds", "3600"),
            ("x-codex-secondary-used-percent", used_7d),
            ("x-codex-secondary-window-minutes", "10080"),
            ("x-codex-secondary-reset-after-seconds", "86400"),
        ] {
            headers.insert(
                http::HeaderName::from_static(name),
                http::HeaderValue::from_str(value).unwrap(),
            );
        }
        headers
    }

    /// The in-stream traffic path (`apply_passive_quota_headers`, the same engine entry the
    /// `codex.rate_limits` tap uses) at the engine clock's current time.
    fn push_traffic_headers(engine: &SchedulerEngine, headers: &http::HeaderMap) {
        let grant = engine.config_snapshot().codex_grant(NODE_KEY).unwrap();
        gateway_upstream::FailoverRunner::apply_codex_response_on(
            engine,
            None,
            NodeKey::from(NODE_KEY),
            ("vm-test", &grant),
            http::StatusCode::OK,
            headers,
            None,
        );
    }

    fn codex_bootstrap_request() -> scheduler_proto::BootstrapRequest {
        scheduler_proto::BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-quota-reval-test"),
            role: scheduler_proto::Role::Leader,
            config_version: Some(1),
            config_snapshot: scheduler_proto::ConfigSnapshot {
                config_version: 1,
                nodes: vec![scheduler_proto::BackendNodeConfig {
                    node_key: NodeKey::from(NODE_KEY),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("vm-test"),
                    provider: scheduler_proto::Provider::Openai,
                    protocol: Some(CompactString::const_new("openai")),
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: scheduler_proto::WeightTierMode::Manual,
                    weight_tier: 5,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: scheduler_proto::NodeCapacityConfig {
                        max_concurrency: 8,
                        ..Default::default()
                    },
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: Some(NodeKey::from(NODE_KEY)),
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                }],
                pools: vec![scheduler_proto::PoolConfig {
                    id: CompactString::const_new("__virtual_codex__"),
                    members: vec![scheduler_proto::PoolMemberConfig {
                        node_key: NodeKey::from(NODE_KEY),
                        node_type: NodeType::CodexVm,
                        node_id: CompactString::const_new("vm-test"),
                        enabled: true,
                        member_role: scheduler_proto::MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            ..Default::default()
        }
    }

    /// A store whose PG is unreachable: every runtime row read fails.
    fn unreachable_scheduler_store() -> std::sync::Arc<gateway_store::SchedulerPersistenceStore> {
        let pool = gateway_store::build_pg_pool("postgres://127.0.0.1:1/nonexistent", 1)
            .expect("lazy deadpool");
        std::sync::Arc::new(gateway_store::SchedulerPersistenceStore::new(
            gateway_store::StoreDatabase::Postgres(pool),
        ))
    }

    /// A vms dir holding one slot record; removed by the caller.
    fn vms_dir_with(tag: &str, vm: &Value) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("codex-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let id = vm["id"].as_str().unwrap();
        std::fs::write(
            dir.join(format!("{id}.json")),
            serde_json::to_vec(vm).unwrap(),
        )
        .unwrap();
        dir
    }

    /// Install a passive traffic reading, the shape that put the slot behind the quota gate.
    fn push_passive_reading(
        engine: &SchedulerEngine,
        util_5h: f32,
        util_7d: f32,
        reset_5h_at_ms: Option<u64>,
        reset_7d_at_ms: Option<u64>,
    ) {
        let source = TelemetrySource::DataPlane;
        engine.update_telemetry_from_at(
            source,
            TelemetryBatchRequest {
                source,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: NodeKey::from(NODE_KEY),
                    quota_util_5h_pct: Some(util_5h),
                    quota_util_7d_pct: Some(util_7d),
                    quota_reset_5h_at_ms: reset_5h_at_ms.map(Some),
                    quota_reset_7d_at_ms: reset_7d_at_ms.map(Some),
                    ..Default::default()
                }],
            },
            engine.now_ms(),
            &engine.config_snapshot().codex_grant(NODE_KEY).unwrap(),
        );
    }

    fn iso(ms: u64) -> String {
        vm2_store::jscompat_local::iso_from_ms(ms as i64)
    }

    fn live_node(engine: &SchedulerEngine) -> scheduler_proto::ipc::LiveNodeSnapshot {
        engine
            .live_snapshot()
            .nodes
            .into_iter()
            .find(|n| n.node_key.as_str() == NODE_KEY)
            .expect("node present")
    }

    /// The persisted shape `openai-quota/refresh` writes, built by the real wham parser:
    /// primary = 5h (300 min), secondary = 7d (10080 min).
    fn refreshed_usage(now_ms: u64, used_5h: f64, used_7d: f64) -> (Value, Value) {
        let now_s = (now_ms / 1000) as i64;
        let (_, usage) = crate::cp_routes::vm_codex::build_extra_and_usage(
            &json!({
                "primary_window": {
                    "used_percent": used_5h, "limit_window_seconds": 18000,
                    "reset_after_seconds": 3600, "reset_at": now_s + 3600,
                },
                "secondary_window": {
                    "used_percent": used_7d, "limit_window_seconds": 604800,
                    "reset_after_seconds": 86400, "reset_at": now_s + 86400,
                },
            }),
            now_ms as i64,
        );
        let credits = json!({
            "has_credits": true, "unlimited": false, "balance": "12.5",
            "fetched_at": iso(now_ms),
        });
        (usage, credits)
    }

    #[test]
    fn reimport_probes_only_a_known_spent_week_and_accepts_a_fresh_grant_reading() {
        let (engine, clock) = boot_codex_engine_from_records(&codex_vm_with_account("a"), None);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        engine
            .codex_reimport_refresh
            .get_or_init(|| Box::new(move |id, grant| tx.try_send((id, grant)).unwrap()));
        let replace = |account: &str, member: u8| {
            let mut snap = engine.config_snapshot().raw.clone();
            let version = snap.config_version + 1;
            snap.nodes[0].account_session_key = Some(account.into());
            snap.codex_grant_versions.insert(NODE_KEY.into(), version);
            snap.codex_member_hashes
                .insert(NODE_KEY.into(), [member; 32]);
            engine.sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: version,
                config_snapshot: snap,
            });
            engine.config_snapshot().codex_grant(NODE_KEY).unwrap()
        };
        let reset = CLOCK_T0 + 60_000;
        let owner = engine
            .config_snapshot()
            .codex_grant(NODE_KEY)
            .unwrap()
            .account_key;
        let old = replace(&owner, 1);
        assert!(rx.try_recv().is_err());
        push_passive_reading(&engine, 82.0, 100.0, Some(reset), Some(reset));
        clock.advance_ms(1_000);
        let new = replace(&owner, 1);
        assert_eq!(rx.try_recv().unwrap(), ("vm-test".into(), new.clone()));
        assert_eq!(live_node(&engine).quota_util_5h_pct, 0.0);
        assert!(
            engine
                .node_quota_samples(NODE_KEY, &owner)
                .iter()
                .all(Option::is_none)
        );

        let probe = |grant, at| {
            let (usage, _) = refreshed_usage(at, 12.0, 21.0);
            push_grant_quota_reading(
                &engine,
                "vm-test",
                &usage,
                None,
                at as i64,
                grant,
                &Default::default(),
            )
        };
        assert!(!probe(&old, engine.now_ms()));
        push_passive_reading(&engine, 12.0, 100.0, None, None);
        probe(&new, CLOCK_T0 + 500);
        assert_eq!(live_node(&engine).quota_util_7d_pct, 100.0);
        assert_eq!(live_node(&engine).quota_reset_7d_at_ms, Some(reset));
        clock.advance_ms(1_000);
        assert!(probe(&new, engine.now_ms()));
        assert_eq!(live_node(&engine).quota_util_7d_pct, 21.0);
        assert!(!live_node(&engine).restricted);

        for (account, member, pct, until) in [
            (owner.as_str(), 1, 99.0, Some(reset)),
            (owner.as_str(), 1, 100.0, Some(CLOCK_T0)),
            (owner.as_str(), 1, 100.0, None),
            (owner.as_str(), 2, 100.0, Some(reset)),
            ("openai:b", 2, 100.0, Some(reset)),
            (NODE_KEY, 2, 100.0, Some(reset)),
            (NODE_KEY, 2, 100.0, Some(reset)),
        ] {
            push_passive_reading(&engine, 100.0, pct, Some(reset), until);
            replace(account, member);
            assert_eq!(live_node(&engine).quota_util_7d_pct, 0.0);
            assert!(rx.try_recv().is_err());
        }
    }

    /// Codex owned by the Rust dataplane: a refreshed GPT quota reading must reach the
    /// scheduler node (the control-plane resync omits dynamic Codex quota), with both reset
    /// boundaries, and stay out of the passive sample cache.
    #[test]
    fn refreshed_openai_quota_reaches_the_owned_scheduler_node() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let (usage, credits) = refreshed_usage(now, 44.0, 21.0);

        assert!(push_persisted_quota_reading(
            &engine,
            "vm-test",
            &usage,
            Some(&credits),
            now as i64
        ));

        let node = live_node(&engine);
        assert!(
            (node.quota_util_5h_pct - 44.0).abs() < 0.01,
            "5h: {}",
            node.quota_util_5h_pct
        );
        assert!(
            (node.quota_util_7d_pct - 21.0).abs() < 0.01,
            "7d: {}",
            node.quota_util_7d_pct
        );
        let reset_7d = node.quota_reset_7d_at_ms.expect("7d reset installed");
        assert!(
            reset_7d.abs_diff(now + 86_400_000) < 2_000,
            "7d reset: {reset_7d}"
        );
        assert!(
            engine
                .node_quota_samples(NODE_KEY, NODE_KEY)
                .iter()
                .all(Option::is_none),
            "a probe reading is not a traffic observation"
        );
    }

    /// A refresh sampled before a traffic response that already moved the node to 100% (the
    /// reset-credit detail request and the writes run in between) must not reopen the gate.
    #[test]
    fn a_refresh_sampled_before_a_newer_traffic_frame_keeps_the_traffic_reading() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let sampled_at = now - 5_000;
        // The in-stream `codex.rate_limits` frame lands after the wham response was read.
        push_passive_reading(&engine, 100.0, 40.0, Some(now + 3_600_000), None);
        // No spendable credits on the account: the windows alone decide the gate.
        let (usage, _) = refreshed_usage(sampled_at, 30.0, 12.0);

        push_persisted_quota_reading(&engine, "vm-test", &usage, None, sampled_at as i64);

        let node = live_node(&engine);
        assert_eq!(
            node.quota_util_5h_pct, 100.0,
            "older probe must not reopen the gate"
        );
        assert_eq!(node.quota_util_7d_pct, 40.0);
        assert!(
            node.restrict_reasons
                .contains(&scheduler_proto::RestrictReason::QuotaGateReached)
        );
    }

    fn gate_reached(engine: &SchedulerEngine) -> bool {
        live_node(engine)
            .restrict_reasons
            .contains(&scheduler_proto::RestrictReason::QuotaGateReached)
    }

    fn weekly_reading(engine: &SchedulerEngine, spendable: bool) -> Value {
        let now = engine.now_ms();
        let (_, usage) = crate::cp_routes::vm_codex::build_extra_and_usage(
            &json!({"primary_window": {
                "used_percent": 100, "limit_window_seconds": 604800, "reset_after_seconds": 86400
            }}),
            now as i64,
        );
        let credits = json!({
            "has_credits": spendable, "unlimited": false, "fetched_at": iso(now)
        });
        assert!(push_persisted_quota_reading(
            engine,
            "vm-test",
            &usage,
            Some(&credits),
            now as i64
        ));
        json!({"ok": true, "usage": usage, "credits": credits})
    }

    fn credit_request(id: &str) -> scheduler_proto::AcquireRequest {
        scheduler_proto::AcquireRequest {
            request_id: id.into(),
            origin_pool_id: "__virtual_codex__".into(),
            api_key_scope: scheduler_proto::ApiKeyScope {
                default_pool_id: Some("__virtual_codex__".into()),
                ..Default::default()
            },
            model: "gpt-5.4".into(),
            model_family: scheduler_proto::ModelFamily::Openai,
            protocol: "openai_responses".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn stale_weekly_credits_share_one_read_and_reselect() {
        let (engine, clock) = boot_codex_engine_with_clock();
        let engine = Arc::new(engine);
        weekly_reading(&engine, true);
        clock.advance_ms(scheduler_proto::CODEX_CREDITS_TTL_MS);
        assert!(!gate_reached(&engine));
        clock.advance_ms(1);
        let mut stale = Vec::new();
        let live = engine.live_snapshot_with_credit_checks(Some(&mut stale));
        assert_eq!(live.nodes[0].node_cooldown_until_ms, 0);
        assert_eq!(stale.len(), 1);
        let monitor = Arc::new(CodexCooldownRevalidator::new(None));
        let calls = Arc::new(AtomicI64::new(0));
        let count = calls.clone();
        let weak = Arc::downgrade(&engine);
        engine.codex_credit_recheck.get_or_init(|| {
            Box::new(move |id, grant| {
                let engine = weak.upgrade()?;
                assert!(engine.codex_credit_check_pending(NODE_KEY, &grant));
                let count = count.clone();
                monitor.check_credits(id, grant, async move {
                    count.fetch_add(1, Ordering::Relaxed);
                    weekly_reading(&engine, true)
                })
            })
        });
        assert!(!engine.explain(credit_request("dry")).await.unwrap().ok);
        let (id, grant) = stale.pop().unwrap();
        let mut scheduled = engine.codex_credit_recheck.get().unwrap()(&id, grant).unwrap();
        let (a, b) = tokio::join!(
            engine.acquire(credit_request("a")),
            engine.acquire(credit_request("b"))
        );
        scheduled.changed().await.unwrap();
        assert!(*scheduled.borrow());
        assert_eq!(a.unwrap().selected_node.node_key, NODE_KEY);
        assert_eq!(b.unwrap().selected_node.node_key, NODE_KEY);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(!gate_reached(&engine));
    }

    #[tokio::test(start_paused = true)]
    async fn stale_credit_failure_backs_off_and_independent_cooldowns_stay_closed() {
        let (engine, clock) = boot_codex_engine_with_clock();
        weekly_reading(&engine, true);
        clock.advance_ms(scheduler_proto::CODEX_CREDITS_TTL_MS + 1);
        let grant = engine.config_snapshot().codex_grant(NODE_KEY).unwrap();
        let monitor = Arc::new(CodexCooldownRevalidator::new(None));
        let failed =
            || monitor.check_credits("vm-test", grant.clone(), async { json!({"ok":false}) });
        let mut result = failed().unwrap();
        result.changed().await.unwrap();
        assert!(!*result.borrow());
        assert!(failed().is_none());
        assert!(gate_reached(&engine));
        for reason in ["rate_limit_429", "quota_exhausted", "auth_error"] {
            let until = engine.now_ms() + 60_000;
            let penalty = scheduler_proto::NodePenaltyDto {
                codex_grant: grant.clone(),
                node_key: NODE_KEY.into(),
                node_type: NodeType::CodexVm,
                node_id: "vm-test".into(),
                model_scope: "*".into(),
                reason: reason.into(),
                cooldown_until_ms: until,
                ladder_step: 1,
                permanent: false,
                updated_at_ms: engine.now_ms(),
            };
            engine.hydrate_persisted_state(&[], &[penalty], &[]);
            let mut stale = Vec::new();
            let live = engine.live_snapshot_with_credit_checks(Some(&mut stale));
            assert!(stale.is_empty());
            assert_eq!(live.nodes[0].node_cooldown_until_ms, until);
            clock.advance_ms(60_001);
        }
        tokio::time::advance(Duration::from_secs(1801)).await;
        let empty = weekly_reading(&engine, false);
        let mut result = monitor
            .check_credits("vm-test", grant.clone(), async move { empty })
            .unwrap();
        result.changed().await.unwrap();
        assert!(!*result.borrow());
        assert!(failed().is_none());
        let mut stale = Vec::new();
        engine.live_snapshot_with_credit_checks(Some(&mut stale));
        assert!(stale.is_empty() && gate_reached(&engine));
    }

    fn stale_credit_pool_with_peer() -> (SchedulerEngine, Arc<scheduler_core::ManualClock>) {
        let (engine, clock) = boot_codex_engine_with_clock();
        let mut boot = codex_bootstrap_request();
        let mut peer = boot.config_snapshot.nodes[0].clone();
        peer.node_id = "peer".into();
        peer.node_key = "codex_vm:peer".into();
        peer.account_session_key = Some(peer.node_key.clone());
        let pool = &mut boot.config_snapshot.pools[0];
        let mut member = pool.members[0].clone();
        member.node_key = peer.node_key.clone();
        member.node_id = peer.node_id.clone();
        pool.members.push(member);
        boot.config_snapshot.nodes.push(peer);
        boot.config_snapshot.config_version = 2;
        boot.config_version = Some(2);
        engine.bootstrap(boot);
        weekly_reading(&engine, true);
        clock.advance_ms(scheduler_proto::CODEX_CREDITS_TTL_MS + 1);
        (engine, clock)
    }

    #[tokio::test(start_paused = true)]
    async fn stale_credit_check_never_delays_a_peer_and_obeys_the_request_deadline() {
        let (engine, _) = stale_credit_pool_with_peer();
        let monitor = Arc::new(CodexCooldownRevalidator::new(None));
        let checks = monitor.clone();
        engine.codex_credit_recheck.get_or_init(|| {
            Box::new(move |id, grant| checks.check_credits(id, grant, std::future::pending()))
        });
        let start = Instant::now();
        let lease = engine.acquire(credit_request("peer")).await.unwrap();
        assert_eq!(lease.selected_node.node_id, "peer");
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert!(monitor.credits.lock().contains_key("vm-test"));
        let mut req = credit_request("alone");
        req.exclude_nodes.push("codex_vm:peer".into());
        req.max_wait_ms = Some(50);
        assert!(engine.acquire(req).await.is_err());
        assert_eq!(start.elapsed(), Duration::from_millis(50));
    }

    async fn assert_credit_check_recovery(timeout: bool) {
        use scheduler_proto::QueueKind;

        let (engine, clock) = stale_credit_pool_with_peer();
        let key = "codex_vm:peer";
        let penalty = scheduler_proto::NodePenaltyDto {
            codex_grant: engine.config_snapshot().codex_grant(key).unwrap(),
            node_key: key.into(),
            node_type: NodeType::CodexVm,
            node_id: "peer".into(),
            model_scope: "*".into(),
            reason: "rate_limit_429".into(),
            cooldown_until_ms: engine.now_ms() + 5_000,
            ladder_step: 1,
            permanent: false,
            updated_at_ms: engine.now_ms(),
        };
        engine.hydrate_persisted_state(&[], std::slice::from_ref(&penalty), &[]);
        let (tx, rx) = watch::channel(false);
        let calls = Arc::new(AtomicI64::new(0));
        let count = calls.clone();
        engine.codex_credit_recheck.get_or_init(|| {
            Box::new(move |id, _| {
                assert_eq!(id, "vm-test");
                count.fetch_add(1, Ordering::Relaxed);
                Some(rx.clone())
            })
        });
        if !timeout {
            let mut fast = credit_request("no-queue");
            fast.no_queue = true;
            fast.exclude_nodes.push(key.into());
            let start = Instant::now();
            assert!(engine.acquire(fast).await.is_err());
            assert_eq!(start.elapsed(), Duration::ZERO);
            assert_eq!(calls.swap(0, Ordering::Relaxed), 1);
            tx.send(false).unwrap();
        }

        let mut req = credit_request("recover");
        req.max_wait_ms = Some(8_000);
        let acquire = engine.acquire(req);
        tokio::pin!(acquire);
        if timeout {
            let before = tokio::time::timeout(Duration::from_millis(2_900), &mut acquire).await;
            assert!(before.is_err());
            assert_eq!(engine.live_snapshot().global_queue_depth, 0);
            clock.advance_ms(3_000);
        }
        let queued = tokio::time::timeout(Duration::from_millis(200), &mut acquire).await;
        assert!(queued.is_err());
        assert_eq!(engine.live_snapshot().global_queue_depth, 1);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        clock.set(penalty.cooldown_until_ms + 1);
        engine.process_due_cooldown_wakeups();
        let lease = acquire.await.unwrap();
        assert_eq!(lease.selected_node.node_key, key);
        assert_eq!(lease.explain.queue_kind, Some(QueueKind::Recovery));
    }

    #[tokio::test(start_paused = true)]
    async fn negative_credit_check_preserves_peer_recovery_and_no_queue() {
        assert_credit_check_recovery(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_credit_check_preserves_peer_recovery() {
        assert_credit_check_recovery(true).await;
    }

    /// vm.json knows the ChatGPT account but the runtime row does not (the data plane's
    /// write-behind created it from a passive frame). The node built by the real topology path
    /// must still be keyed, or the older probe reopens the gate the newer traffic closed.
    #[test]
    fn older_probe_keeps_newer_traffic_when_only_vm_json_has_the_account() {
        let sampled_at = CLOCK_T0;
        let row = passive_runtime_row(CLOCK_T0 - 60_000, "20", "8");
        let (engine, clock) =
            boot_codex_engine_from_records(&codex_vm_with_account("acct-fixture-1"), Some(&row));
        clock.advance_ms(2_000);
        push_traffic_headers(&engine, &codex_rate_limit_headers("100", "40"));
        assert!(gate_reached(&engine));
        clock.advance_ms(3_000);
        let (usage, _) = refreshed_usage(sampled_at, 30.0, 12.0);

        push_persisted_quota_reading(&engine, "vm-test", &usage, None, sampled_at as i64);

        let node = live_node(&engine);
        assert_eq!(
            node.quota_util_5h_pct, 100.0,
            "older probe must not reopen the gate"
        );
        assert!(gate_reached(&engine));
        // Keyed by vm.json's account (shared across slots of that account), not the per-slot
        // fallback.
        let snapshot = engine.config_snapshot();
        let key = snapshot
            .get_node(NODE_KEY)
            .and_then(|n| n.account_session_key.as_deref());
        assert_eq!(
            key,
            Some(
                vm2_schedcfg::codex::resolve_codex_account_session_key(&codex_vm_with_account(
                    "acct-fixture-1"
                ))
                .as_str()
            )
        );
        assert!(key.is_some_and(|k| k.starts_with("openai:")));
    }

    /// Neither vm.json nor the runtime row knows the account: the node is keyed per slot, and
    /// the ordering still holds.
    #[test]
    fn older_probe_keeps_newer_traffic_on_a_slot_without_any_account() {
        let sampled_at = CLOCK_T0;
        let vm = json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} });
        let (engine, clock) = boot_codex_engine_from_records(&vm, None);
        clock.advance_ms(2_000);
        push_traffic_headers(&engine, &codex_rate_limit_headers("100", "40"));
        clock.advance_ms(3_000);
        let (usage, _) = refreshed_usage(sampled_at, 30.0, 12.0);

        push_persisted_quota_reading(&engine, "vm-test", &usage, None, sampled_at as i64);

        assert_eq!(live_node(&engine).quota_util_5h_pct, 100.0);
        assert!(gate_reached(&engine));
    }

    /// The probe read `credits=true` before a traffic response reported none spendable: pushed
    /// after that response, it must not waive the 100% gate with the stale credits.
    #[test]
    fn older_probe_credits_do_not_reopen_the_gate_newer_traffic_closed() {
        let (engine, clock) = boot_codex_engine_with_clock();
        let sampled_at = clock.current_ms();
        clock.advance_ms(2_000);
        let mut headers = codex_rate_limit_headers("100", "40");
        headers.insert(
            "x-codex-credits-has-credits",
            http::HeaderValue::from_static("false"),
        );
        headers.insert(
            "x-codex-credits-unlimited",
            http::HeaderValue::from_static("false"),
        );
        push_traffic_headers(&engine, &headers);
        assert!(gate_reached(&engine));
        clock.advance_ms(3_000);
        let (usage, credits) = refreshed_usage(sampled_at, 30.0, 12.0);
        assert_eq!(credits["has_credits"], json!(true));

        push_persisted_quota_reading(
            &engine,
            "vm-test",
            &usage,
            Some(&credits),
            sampled_at as i64,
        );

        let node = live_node(&engine);
        assert_eq!(node.quota_util_5h_pct, 100.0);
        assert!(
            gate_reached(&engine),
            "stale probe credits must not waive the gate: {:?}",
            node.restrict_reasons
        );
    }

    /// Two official probes return out of order: the probe sent first (sampled at t0, 30%)
    /// answers after the one sent second (sampled at t1, 100%). The later sample stays.
    #[test]
    fn probes_returning_out_of_order_keep_the_newer_sample() {
        let (engine, clock) = boot_codex_engine_with_clock();
        let first = clock.current_ms();
        let second = first + 1_000;
        clock.advance_ms(3_000);
        let (newer, _) = refreshed_usage(second, 100.0, 40.0);
        push_persisted_quota_reading(&engine, "vm-test", &newer, None, second as i64);
        assert!(gate_reached(&engine));
        clock.advance_ms(2_000);
        let (older, _) = refreshed_usage(first, 30.0, 12.0);

        push_persisted_quota_reading(&engine, "vm-test", &older, None, first as i64);

        assert_eq!(live_node(&engine).quota_util_5h_pct, 100.0);
        assert!(gate_reached(&engine));
    }

    /// The deferred startup seed lands after the promotion seed already installed a newer
    /// persisted reading: the startup copy is older and stays out.
    #[test]
    fn a_late_seed_of_an_older_record_keeps_the_newer_seeded_reading() {
        let (engine, _clock) = boot_codex_engine_with_clock();
        let now = engine.now_ms();
        let newer = persisted_codex_vm("vm-test", now - 60_000, 100.0, 40.0);
        let older = persisted_codex_vm("vm-test", now - 600_000, 30.0, 12.0);
        assert_eq!(
            seed_scheduler_from_codex_slots(&engine, [(newer, None)], now as i64),
            1
        );

        seed_scheduler_from_codex_slots(&engine, [(older, None)], now as i64);

        assert_eq!(live_node(&engine).quota_util_5h_pct, 100.0);
    }

    /// A later refresh replaces an earlier exhausted reading: the gate reopens on the probe.
    #[test]
    fn refreshed_openai_quota_replaces_an_exhausted_reading() {
        let (engine, clock) = boot_codex_engine_with_clock();
        let now = engine.now_ms();
        push_passive_reading(&engine, 100.0, 40.0, Some(now + 3_600_000), None);
        clock.advance_ms(1_000);
        let now = engine.now_ms();
        assert!(
            live_node(&engine)
                .restrict_reasons
                .contains(&scheduler_proto::RestrictReason::QuotaGateReached)
        );
        let (usage, credits) = refreshed_usage(now, 30.0, 40.0);

        assert!(push_persisted_quota_reading(
            &engine,
            "vm-test",
            &usage,
            Some(&credits),
            now as i64
        ));

        let node = live_node(&engine);
        assert!((node.quota_util_5h_pct - 30.0).abs() < 0.01);
        assert!(
            !node
                .restrict_reasons
                .contains(&scheduler_proto::RestrictReason::QuotaGateReached),
            "quota gate must reopen on the refreshed reading"
        );
    }

    /// A slot the scheduler does not know (removed, never bootstrapped) gets no telemetry.
    #[test]
    fn refreshed_openai_quota_for_an_unconfigured_slot_is_not_pushed() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let (usage, credits) = refreshed_usage(now, 44.0, 21.0);

        assert!(!push_persisted_quota_reading(
            &engine,
            "vm-ghost",
            &usage,
            Some(&credits),
            now as i64
        ));
        let node = live_node(&engine);
        assert_eq!(node.quota_util_5h_pct, 0.0);
    }

    /// A slot record as `openai-quota/refresh` leaves it on disk (`codex.extra` + `codex.usage`).
    fn persisted_codex_vm(id: &str, now_ms: u64, used_5h: f64, used_7d: f64) -> Value {
        let now_s = (now_ms / 1000) as i64;
        let (extra, usage) = crate::cp_routes::vm_codex::build_extra_and_usage(
            &json!({
                "primary_window": {
                    "used_percent": used_5h, "limit_window_seconds": 18000,
                    "reset_after_seconds": 3600, "reset_at": now_s + 3600,
                },
                "secondary_window": {
                    "used_percent": used_7d, "limit_window_seconds": 604800,
                    "reset_after_seconds": 86400, "reset_at": now_s + 86400,
                },
            }),
            now_ms as i64,
        );
        json!({
            "id": id,
            "platform": "openai",
            "codex": { "extra": extra, "usage": usage },
        })
    }

    /// A probe sample whose primary is an explicit 300-minute window and whose secondary carries
    /// no `window_minutes`: the panel/runtime normalizer files the secondary under 7d, so the
    /// scheduler node must too (not let it overwrite the primary's 5h reading).
    #[test]
    fn probe_sample_with_a_durationless_secondary_files_it_under_7d() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let sample = QuotaSample {
            snapshot: Some(json!({
                "primary_used_percent": 64.0,
                "primary_window_minutes": 300,
                "primary_reset_at": iso(now + 3_600_000),
                "secondary_used_percent": 18.0,
                "secondary_reset_at": iso(now + 86_400_000),
            })),
            quota: None,
            credits: None,
            updated_at_ms: Some(now as i64),
        };
        let limits = vm2_schedcfg::codex::normalize_codex_limits(sample.snapshot.as_ref().unwrap());
        assert_eq!(limits["used_5h_percent"].as_f64(), Some(64.0));
        assert_eq!(limits["used_7d_percent"].as_f64(), Some(18.0));

        assert!(push_fresh_quota_sample(
            &engine,
            NodeKey::from(NODE_KEY),
            &sample
        ));

        let node = live_node(&engine);
        assert!(
            (node.quota_util_5h_pct - 64.0).abs() < 0.01,
            "5h: {}",
            node.quota_util_5h_pct
        );
        assert!(
            (node.quota_util_7d_pct - 18.0).abs() < 0.01,
            "7d: {}",
            node.quota_util_7d_pct
        );
    }

    /// A custom 24h (1440-minute) window is neither 5h nor 7d: it must not overwrite the 5h
    /// reading of the standard window next to it.
    #[test]
    fn probe_sample_with_a_custom_24h_window_leaves_the_5h_reading_alone() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let sample = QuotaSample {
            snapshot: Some(json!({
                "primary_used_percent": 40.0,
                "primary_window_minutes": 300,
                "primary_reset_at": iso(now + 3_600_000),
                "secondary_used_percent": 95.0,
                "secondary_window_minutes": 1440,
                "secondary_reset_at": iso(now + 43_200_000),
            })),
            quota: None,
            credits: None,
            updated_at_ms: Some(now as i64),
        };

        assert!(push_fresh_quota_sample(
            &engine,
            NodeKey::from(NODE_KEY),
            &sample
        ));

        let node = live_node(&engine);
        assert!(
            (node.quota_util_5h_pct - 40.0).abs() < 0.01,
            "5h: {}",
            node.quota_util_5h_pct
        );
        assert_eq!(
            node.quota_util_7d_pct, 0.0,
            "a 24h window is not the 7d window"
        );
    }

    /// A lone 24h window maps to neither standard window.
    #[test]
    fn probe_sample_with_only_a_24h_window_is_not_filed_under_7d() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let sample = QuotaSample {
            snapshot: Some(json!({
                "primary_used_percent": 88.0,
                "primary_window_minutes": 1440,
                "primary_reset_at": iso(now + 43_200_000),
            })),
            quota: None,
            credits: None,
            updated_at_ms: Some(now as i64),
        };

        push_fresh_quota_sample(&engine, NodeKey::from(NODE_KEY), &sample);

        let node = live_node(&engine);
        assert_eq!(node.quota_util_5h_pct, 0.0);
        assert_eq!(
            node.quota_util_7d_pct, 0.0,
            "a 24h window is not the 7d window"
        );
    }

    /// Restart with Codex owned by the Rust dataplane: the persisted reading re-enters the
    /// node (the control-plane telemetry omits it) without entering the passive sample cache.
    #[test]
    fn restart_seed_restores_the_persisted_codex_reading() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let vm = persisted_codex_vm("vm-test", now - 60_000, 52.0, 27.0);

        let seeded = seed_scheduler_from_codex_slots(&engine, [(vm, None)], now as i64);

        assert_eq!(seeded, 1);
        let node = live_node(&engine);
        assert!(
            (node.quota_util_5h_pct - 52.0).abs() < 0.01,
            "5h: {}",
            node.quota_util_5h_pct
        );
        assert!(
            (node.quota_util_7d_pct - 27.0).abs() < 0.01,
            "7d: {}",
            node.quota_util_7d_pct
        );
        assert!(node.quota_reset_7d_at_ms.is_some_and(|r| r > now));
        assert!(
            engine
                .node_quota_samples(NODE_KEY, NODE_KEY)
                .iter()
                .all(Option::is_none)
        );
    }

    /// The runtime row carries newer passive traffic than vm.json: the merged view wins, the
    /// same precedence the topology telemetry applies when it is not omitted.
    #[test]
    fn restart_seed_prefers_the_newer_runtime_row_over_the_vm_record() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let vm = persisted_codex_vm("vm-test", now - 600_000, 52.0, 27.0);
        let newer = persisted_codex_vm("vm-test", now - 60_000, 71.0, 33.0);
        let runtime = json!({
            "vm_id": "vm-test",
            "extra": newer["codex"]["extra"],
            "usage_updated_at": iso(now - 60_000),
        });

        assert_eq!(
            seed_scheduler_from_codex_slots(&engine, [(vm, Some(runtime))], now as i64),
            1
        );
        let node = live_node(&engine);
        assert!(
            (node.quota_util_5h_pct - 71.0).abs() < 0.01,
            "5h: {}",
            node.quota_util_5h_pct
        );
    }

    /// vm.json carries a newer reading than the runtime row (the PG upsert failed after the
    /// file write): the newer sample wins, not the row just because it has `usage_updated_at`.
    #[test]
    fn restart_seed_prefers_a_newer_vm_record_over_a_stale_runtime_row() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let vm = persisted_codex_vm("vm-test", now - 60_000, 71.0, 33.0);
        let older = persisted_codex_vm("vm-test", now - 600_000, 52.0, 27.0);
        let runtime = json!({
            "vm_id": "vm-test",
            "extra": older["codex"]["extra"],
            "usage_updated_at": iso(now - 600_000),
        });

        assert_eq!(
            seed_scheduler_from_codex_slots(&engine, [(vm, Some(runtime))], now as i64),
            1
        );
        let node = live_node(&engine);
        assert!(
            (node.quota_util_5h_pct - 71.0).abs() < 0.01,
            "5h: {}",
            node.quota_util_5h_pct
        );
    }

    /// A 429 newer than vm.json's 100% reading, carrying no rate-limit headers: the write-behind
    /// leaves only `codex_limited_until` on the row but advances its `usage_updated_at`. That row
    /// has no window reading and cannot be the newer one: the 100% from vm.json is seeded.
    #[test]
    fn restart_seed_keeps_the_vm_reading_over_a_newer_limited_until_only_row() {
        let (engine, _clock) = boot_codex_engine_with_clock();
        let now = engine.now_ms();
        let vm = persisted_codex_vm("vm-test", now - 600_000, 100.0, 40.0);
        let ev = gateway_upstream::quota_headers::extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-test",
            http::StatusCode::TOO_MANY_REQUESTS,
            &http::HeaderMap::new(),
            Some(r#"{"error":{"type":"usage_limit_reached"}}"#),
            now - 60_000,
        )
        .expect("a 429 yields a runtime event");
        let (row, _) = crate::wiring::apply_codex_runtime_event_to_record(None, &ev, now);
        assert!(row.extra.get("codex_limited_until").is_some());
        assert!(row.extra.get("codex_primary_used_percent").is_none());
        assert!(row.usage_updated_at.is_some());
        let row = serde_json::to_value(row).unwrap();

        let seeded = seed_scheduler_from_codex_slots(&engine, [(vm, Some(row))], now as i64);

        assert_eq!(seeded, 1);
        let node = live_node(&engine);
        assert_eq!(node.quota_util_5h_pct, 100.0);
        assert!(gate_reached(&engine));
    }

    #[test]
    fn restart_seed_accepts_sql_only_codex_slot_runtime_window_columns() {
        let (engine, _clock) =
            boot_codex_engine_from_records(&codex_vm_with_account("acct-sql-seed"), None);
        let now = engine.now_ms();
        let reset_7d_ms = now + 2 * 86_400_000 + 12 * 3_600_000;
        let reset_7d_iso = vm2_core::jscompat_local::time::iso_millis(reset_7d_ms as f64).unwrap();
        let sampled_iso =
            vm2_core::jscompat_local::time::iso_millis((now - 30_000) as f64).unwrap();
        let vm = json!({
            "id": "vm-test",
            "platform": "openai",
            "status": "running",
            "schedulable": true,
            "codex": { "chatgpt_account_id": "acct-sql-seed" }
        });
        let row = json!({
            "vm_id": "vm-test",
            "chatgpt_account_id": "acct-sql-seed",
            "extra": {
                "codex_primary_reset_at": null,
                "codex_secondary_reset_at": null
            },
            "used_7d_pct": 44.0,
            "reset_7d_at": reset_7d_iso,
            "usage_updated_at": sampled_iso
        });

        let seeded = seed_scheduler_from_codex_slots(&engine, [(vm, Some(row))], now as i64);
        assert_eq!(seeded, 1);
        let node = live_node(&engine);
        assert_eq!(node.quota_util_7d_pct, 44.0);
        assert_eq!(node.quota_reset_7d_at_ms, Some(reset_7d_ms));
    }

    /// Two probes answer in reverse order: the older answer's vm.json write is skipped, so the
    /// file keeps the newer reading the restart / promotion seed reads back.
    #[test]
    fn an_older_probe_answer_does_not_overwrite_the_newer_vm_record() {
        let root =
            std::env::temp_dir().join(format!("codex-quota-file-order-{}", std::process::id()));
        std::fs::create_dir_all(root.join("vms")).unwrap();
        let store = vm2_slot::vm_file::VmStore::new(
            root.to_string_lossy().into_owned(),
            std::sync::Arc::new(vm2_slot::util::FixedClock(CLOCK_T0 as i64)),
        );
        std::fs::write(
            root.join("vms").join("vm-test.json"),
            serde_json::to_vec(&json!({ "id": "vm-test", "platform": "openai", "codex": {} }))
                .unwrap(),
        )
        .unwrap();
        let first = CLOCK_T0 - 5_000;
        let second = CLOCK_T0 - 4_000;
        let write = |sampled_at: u64, used_5h: f64| {
            let now_s = (sampled_at / 1000) as i64;
            let (extra, usage) = crate::cp_routes::vm_codex::build_extra_and_usage(
                &json!({ "primary_window": {
                    "used_percent": used_5h, "limit_window_seconds": 18000,
                    "reset_at": now_s + 3600,
                } }),
                sampled_at as i64,
            );
            crate::cp_routes::vm_codex::patch_vm_quota_record_for_test(
                &store,
                &extra,
                &usage,
                sampled_at as i64,
            )
        };

        assert_eq!(write(second, 100.0), Some(true));
        assert_eq!(
            write(first, 30.0),
            Some(false),
            "the older answer is skipped"
        );

        let on_disk: Value =
            serde_json::from_slice(&std::fs::read(root.join("vms").join("vm-test.json")).unwrap())
                .unwrap();
        std::fs::remove_dir_all(&root).ok();
        assert_eq!(
            on_disk["codex"]["extra"]["codex_5h_used_percent"].as_f64(),
            Some(100.0)
        );
    }

    /// A slot without a runtime row whose vm.json only carries `codex.extra` (no built
    /// `codex.usage` view, the shape older writers leave) is rebuilt from the extra.
    #[test]
    fn restart_seed_rebuilds_a_vm_record_that_only_has_the_extra() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let mut vm = persisted_codex_vm("vm-test", now - 60_000, 58.0, 22.0);
        vm["codex"].as_object_mut().unwrap().remove("usage");

        assert_eq!(
            seed_scheduler_from_codex_slots(&engine, [(vm, None)], now as i64),
            1
        );
        let node = live_node(&engine);
        assert!(
            (node.quota_util_5h_pct - 58.0).abs() < 0.01,
            "5h: {}",
            node.quota_util_5h_pct
        );
        assert!(
            (node.quota_util_7d_pct - 22.0).abs() < 0.01,
            "7d: {}",
            node.quota_util_7d_pct
        );
    }

    /// Blue-green promotion: the old leader refreshed the slot after this standby booted and
    /// wrote vm.json (#4016 parity with the Claude account book). Promotion re-enters the newer
    /// reading instead of keeping the standby's boot-time copy. PG is unreachable here, so the
    /// runtime row read fails and vm.json alone is the source.
    #[tokio::test]
    async fn promotion_reseeds_the_codex_reading_the_old_leader_persisted() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let boot = persisted_codex_vm("vm-test", now - 600_000, 30.0, 10.0);
        assert_eq!(
            seed_scheduler_from_codex_slots(&engine, [(boot, None)], now as i64),
            1
        );

        let newer = persisted_codex_vm("vm-test", now - 60_000, 88.0, 41.0);
        let dir = vms_dir_with("promotion-reseed", &newer);
        let store = unreachable_scheduler_store();

        crate::control_plane::reseed_scheduler_quota_on_promotion(
            &engine,
            &crate::cp_wire::p6r::AccountQuotaBook::new(None),
            &store,
            dir.to_str().unwrap(),
        )
        .await;
        std::fs::remove_dir_all(&dir).ok();

        let node = live_node(&engine);
        assert!(
            (node.quota_util_5h_pct - 88.0).abs() < 0.01,
            "5h: {}",
            node.quota_util_5h_pct
        );
        assert!(
            (node.quota_util_7d_pct - 41.0).abs() < 0.01,
            "7d: {}",
            node.quota_util_7d_pct
        );
    }

    /// Codex not owned by the Rust dataplane (only Anthropic is): the control-plane telemetry
    /// carries the dynamic Codex quota itself, so a refresh must not push a second copy that
    /// the next resync and this push keep overwriting.
    #[test]
    fn refreshed_openai_quota_is_not_pushed_while_codex_is_not_dataplane_owned() {
        let engine = boot_codex_engine();
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
        let now = engine.now_ms();
        let (usage, credits) = refreshed_usage(now, 44.0, 21.0);

        assert!(!push_persisted_quota_reading(
            &engine,
            "vm-test",
            &usage,
            Some(&credits),
            now as i64
        ));
        let node = live_node(&engine);
        assert!(
            node.quota_util_5h_pct.abs() < 0.01,
            "5h: {}",
            node.quota_util_5h_pct
        );
    }

    /// The initial topology sync failed (PG down at boot), so the scheduler has no Codex node
    /// when the startup seed runs: the seed must land once the topology arrives instead of
    /// seeding nothing and never retrying.
    #[tokio::test]
    async fn startup_seed_waits_for_the_first_topology() {
        let engine = std::sync::Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        engine.set_dataplane_owned_node_types(&[NodeType::CodexVm]);
        let now = engine.now_ms();
        let vm = persisted_codex_vm("vm-test", now - 60_000, 63.0, 29.0);
        let dir = vms_dir_with("startup-seed-wait", &vm);

        let seed = tokio::spawn(
            crate::control_plane::seed_scheduler_codex_quota_when_topology_ready(
                std::sync::Arc::clone(&engine),
                unreachable_scheduler_store(),
                dir.to_str().unwrap().to_owned(),
            ),
        );
        // Long enough for the (refused) runtime row read; a seed that does not wait for the
        // topology has finished by now, with nothing seeded.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !seed.is_finished(),
            "the seed must wait for the first topology"
        );
        engine.bootstrap(codex_bootstrap_request());
        let seeded = tokio::time::timeout(std::time::Duration::from_secs(5), seed)
            .await
            .expect("seed finishes once the topology is applied")
            .unwrap();
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(seeded, 1);
        let node = live_node(&engine);
        assert!(
            (node.quota_util_5h_pct - 63.0).abs() < 0.01,
            "5h: {}",
            node.quota_util_5h_pct
        );
    }

    /// A probe sample whose windows only carry a relative reset (`reset_after_seconds`, no
    /// absolute `reset_at`): the boundary counts from when the sample was taken, not from when
    /// it is pushed (a restart seed pushes a reading that may be hours old).
    #[test]
    fn relative_reset_of_a_probe_sample_counts_from_its_sample_time() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let sampled_at = now - 1_800_000;
        let sample = QuotaSample {
            snapshot: Some(json!({
                "primary_used_percent": 47.0,
                "primary_window_minutes": 300,
                "primary_reset_after_seconds": 3600,
                "secondary_used_percent": 12.0,
                "secondary_window_minutes": 10080,
                "secondary_reset_after_seconds": 86400,
            })),
            quota: None,
            credits: None,
            updated_at_ms: Some(sampled_at as i64),
        };

        assert!(push_fresh_quota_sample(
            &engine,
            NodeKey::from(NODE_KEY),
            &sample
        ));

        let node = live_node(&engine);
        assert_eq!(node.quota_reset_7d_at_ms, Some(sampled_at + 86_400_000));
    }

    /// A persisted exhausted window whose reset passed while the gateway was down must not
    /// close the gate after the restart.
    #[test]
    fn restart_seed_of_an_elapsed_exhausted_window_keeps_the_gate_open() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        // Probed 6h ago: the 5h window (reset +1h) elapsed 5h ago.
        let vm = persisted_codex_vm("vm-test", now - 6 * 3_600_000, 100.0, 27.0);

        seed_scheduler_from_codex_slots(&engine, [(vm, None)], now as i64);

        let node = live_node(&engine);
        assert!(
            !node
                .restrict_reasons
                .contains(&scheduler_proto::RestrictReason::QuotaGateReached),
            "elapsed window must not gate: {:?}",
            node.restrict_reasons
        );
    }

    /// A temp project root with an empty `vms/` dir and a `VmStore` on the fixture clock.
    fn temp_vm_store(tag: &str) -> (std::path::PathBuf, vm2_slot::vm_file::VmStore) {
        let root = std::env::temp_dir().join(format!("codex-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(root.join("vms")).unwrap();
        let store = vm2_slot::vm_file::VmStore::new(
            root.to_string_lossy().into_owned(),
            std::sync::Arc::new(vm2_slot::util::FixedClock(CLOCK_T0 as i64)),
        );
        (root, store)
    }

    fn write_vm(root: &std::path::Path, vm: &Value) {
        let id = vm["id"].as_str().unwrap();
        std::fs::write(
            root.join("vms").join(format!("{id}.json")),
            serde_json::to_vec(vm).unwrap(),
        )
        .unwrap();
    }

    fn read_vm(root: &std::path::Path, id: &str) -> Value {
        serde_json::from_slice(&std::fs::read(root.join("vms").join(format!("{id}.json"))).unwrap())
            .unwrap()
    }

    /// A wham `/usage` answer: `primary` = 5h (300 min), `secondary` = 7d (10080 min); either
    /// window may be left out. `credits` = `(has_credits, unlimited)`.
    fn wham_payload(
        sampled_at_ms: u64,
        used_5h: Option<f64>,
        used_7d: Option<f64>,
        credits: Option<(bool, bool)>,
    ) -> Value {
        let now_s = (sampled_at_ms / 1000) as i64;
        let mut rate_limit = serde_json::Map::new();
        if let Some(p) = used_5h {
            rate_limit.insert(
                "primary_window".into(),
                json!({ "used_percent": p, "limit_window_seconds": 18000,
                        "reset_after_seconds": 3600, "reset_at": now_s + 3600 }),
            );
        }
        if let Some(p) = used_7d {
            rate_limit.insert(
                "secondary_window".into(),
                json!({ "used_percent": p, "limit_window_seconds": 604800,
                        "reset_after_seconds": 86400, "reset_at": now_s + 86400 }),
            );
        }
        let mut payload = json!({ "rate_limit": Value::Object(rate_limit) });
        if let Some((has, unlimited)) = credits {
            payload["credits"] =
                json!({ "has_credits": has, "unlimited": unlimited, "balance": "9.5" });
        }
        payload
    }

    /// A passive response as the data plane sees it, run through the real persist-event parser
    /// and the write-behind row merge (`apply_codex_runtime_event_to_record`).
    fn passive_frame_into_row(
        row: Option<vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord>,
        headers: &http::HeaderMap,
        observed_at_ms: u64,
    ) -> vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord {
        let ev = gateway_upstream::quota_headers::extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-test",
            http::StatusCode::OK,
            headers,
            None,
            observed_at_ms,
        )
        .expect("passive frame yields a runtime event");
        crate::wiring::apply_codex_runtime_event_to_record(row, &ev, CLOCK_T0 + 2 * 86_400_000).0
    }

    fn credits_headers(has_credits: &str, unlimited: &str) -> http::HeaderMap {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "x-codex-credits-has-credits",
            http::HeaderValue::from_str(has_credits).unwrap(),
        );
        headers.insert(
            "x-codex-credits-unlimited",
            http::HeaderValue::from_str(unlimited).unwrap(),
        );
        headers
    }

    /// One control-plane telemetry tick for the slot, built by the real `build_telemetry_batch`
    /// over the raw record and its runtime row (Codex owned by the data plane: dynamic quota
    /// omitted), decoded and pushed as `TelemetrySource::ControlPlane` the way the topology
    /// controller pushes it.
    fn control_plane_tick(engine: &SchedulerEngine, vm: &Value, runtime: Option<&Value>) {
        let routing = json!({});
        let mut codex_runtime = HashMap::new();
        if let Some(rt) = runtime {
            codex_runtime.insert(vm["id"].as_str().unwrap().to_owned(), rt.clone());
        }
        let now = engine.now_ms() as f64;
        let input = vm2_schedcfg::TopologyInput {
            vms: vm2_schedcfg::list_vms(std::slice::from_ref(vm), &routing, now),
            codex_runtime,
            routing,
            config_version: 1,
            now_ms: now,
            ..Default::default()
        };
        let live_ctx = vm2_schedcfg::telemetry::LiveCtx::default();
        let slot_live = |_: &Value| vm2_schedcfg::telemetry::SlotLive::default();
        let gemini_external = |_: &str, _: &str| 0.0;
        let batch = vm2_schedcfg::telemetry::build_telemetry_batch(
            &input,
            &vm2_schedcfg::telemetry::BatchLive {
                ipv6_enabled: false,
                proxy_pool: None,
                ctx: &live_ctx,
                omit_codex_dynamic: true,
                slot_live: &slot_live,
                gemini_external: &gemini_external,
            },
        );
        let nodes: Vec<NodeTelemetryUpdate> = batch
            .into_iter()
            .map(|u| serde_json::from_value(u).expect("telemetry decodes"))
            .collect();
        assert!(nodes.iter().any(|n| n.node_key.as_str() == NODE_KEY));
        engine.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes,
            },
        );
    }

    fn live_spendable(engine: &SchedulerEngine) -> Option<bool> {
        engine
            .config_snapshot()
            .get_node_rt(NODE_KEY)
            .expect("node runtime")
            .inner
            .lock()
            .has_spendable_credits_live
    }

    /// P1-1 (#4635 review): a probe read 100% / 100% with spendable credits and wrote vm.json and
    /// the runtime row. A later passive frame carrying only credits headers said none are
    /// spendable; the write-behind put that on the row but left the window sample time alone.
    /// The restart seed must take the credits from the row (newer) and the windows from wherever
    /// they are newest, so after the restart and one control-plane tick the 100% gate stays shut.
    #[test]
    fn restart_seed_takes_newer_passive_credits_even_when_window_times_tie() {
        let (root, store) = temp_vm_store("p11-seed-credits");
        write_vm(
            &root,
            &json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} }),
        );
        let probed_at = CLOCK_T0 - 120_000;
        let (vm_after, probe_row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(probed_at, Some(100.0), Some(100.0), Some((true, false))),
            probed_at as i64,
            CLOCK_T0 as i64,
            None,
        );
        let vm = vm_after.expect("vm.json written");
        assert_eq!(vm["codex"]["credits"]["has_credits"], json!(true));
        let row = passive_frame_into_row(
            Some(probe_row),
            &credits_headers("false", "false"),
            CLOCK_T0 - 60_000,
        );
        assert_eq!(row.credits.as_ref().unwrap()["has_credits"], json!(false));
        let row = serde_json::to_value(row).unwrap();
        std::fs::remove_dir_all(&root).ok();

        let (engine, _clock) = boot_codex_engine_from_records(&vm, Some(&row));
        let seeded = seed_scheduler_from_codex_slots(
            &engine,
            [(vm.clone(), Some(row.clone()))],
            CLOCK_T0 as i64,
        );
        assert_eq!(seeded, 1);
        assert_eq!(live_node(&engine).quota_util_5h_pct, 100.0);
        assert_eq!(
            live_spendable(&engine),
            Some(false),
            "the newer passive credits=false must win over vm.json's older credits=true"
        );
        control_plane_tick(&engine, &vm, Some(&row));

        assert_eq!(live_spendable(&engine), Some(false));
        assert!(
            gate_reached(&engine),
            "after restart and one control-plane tick the 100% gate must stay shut: {:?}",
            live_node(&engine).restrict_reasons
        );
    }

    /// P1-1: a deferred seed must not stamp vm.json's older credits with a newer window time.
    /// vm.json: credits=true from a probe at t0, windows from a later probe at t2 whose answer
    /// carried no credits. Traffic at t1 (t0 < t1 < t2) said none are spendable. The seed lands
    /// after all of it and must not turn the t0 credits back on.
    #[test]
    fn deferred_seed_does_not_stamp_old_credits_with_a_newer_window_time() {
        let (root, store) = temp_vm_store("p11-deferred-seed");
        let vm0 =
            json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} });
        write_vm(&root, &vm0);
        let (engine, clock) = boot_codex_engine_from_records(&vm0, None);
        let first = CLOCK_T0 - 300_000;
        crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(first, Some(100.0), Some(100.0), Some((true, false))),
            first as i64,
            CLOCK_T0 as i64,
            None,
        );
        clock.advance_ms(1_000);
        let mut traffic = codex_rate_limit_headers("100", "100");
        traffic.extend(credits_headers("false", "false"));
        push_traffic_headers(&engine, &traffic);
        assert_eq!(live_spendable(&engine), Some(false));
        clock.advance_ms(1_000);
        let second = engine.now_ms();
        let (vm_after, row, usage) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(second, Some(100.0), Some(100.0), None),
            second as i64,
            CLOCK_T0 as i64,
            None,
        );
        push_persisted_quota_reading(&engine, "vm-test", &usage, None, second as i64);
        let vm = vm_after.expect("vm.json written");
        std::fs::remove_dir_all(&root).ok();
        assert_eq!(vm["codex"]["credits"]["has_credits"], json!(true));
        clock.advance_ms(1_000);

        seed_scheduler_from_codex_slots(
            &engine,
            [(vm, Some(serde_json::to_value(row).unwrap()))],
            engine.now_ms() as i64,
        );

        assert_eq!(
            live_spendable(&engine),
            Some(false),
            "vm.json's credits are older than the traffic reading and must stay out"
        );
        assert!(gate_reached(&engine));
    }

    /// P1-3 (#4635 review): the probe wrote both windows to vm.json, but its runtime-row upsert
    /// failed (or the row predates it), so the row the data plane's write-behind holds was created
    /// by a newer passive frame that only carried the 7d window. The restart seed must keep the 5h
    /// reading from vm.json instead of zeroing it: (100, 50), not (0, 50).
    #[test]
    fn restart_seed_keeps_the_5h_window_when_the_newer_row_only_has_7d() {
        let (root, store) = temp_vm_store("p13-seed-7d-only");
        write_vm(
            &root,
            &json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} }),
        );
        let probed_at = CLOCK_T0 - 120_000;
        let (vm_after, probe_row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(probed_at, Some(100.0), Some(40.0), None),
            probed_at as i64,
            CLOCK_T0 as i64,
            None,
        );
        let vm = vm_after.expect("vm.json written");
        std::fs::remove_dir_all(&root).ok();
        let mut headers = http::HeaderMap::new();
        for (name, value) in [
            ("x-codex-secondary-used-percent", "50"),
            ("x-codex-secondary-window-minutes", "10080"),
            ("x-codex-secondary-reset-after-seconds", "86400"),
        ] {
            headers.insert(
                http::HeaderName::from_static(name),
                http::HeaderValue::from_static(value),
            );
        }
        drop(probe_row);
        let row = passive_frame_into_row(None, &headers, CLOCK_T0 - 60_000);
        let row = serde_json::to_value(row).unwrap();
        let engine = boot_codex_engine();

        let seeded = seed_scheduler_from_codex_slots(&engine, [(vm, Some(row))], CLOCK_T0 as i64);

        assert_eq!(seeded, 1);
        let node = live_node(&engine);
        assert_eq!(
            (node.quota_util_5h_pct, node.quota_util_7d_pct),
            (100.0, 50.0),
            "a 7d-only frame must not zero the 5h window"
        );
        assert!(gate_reached(&engine));
    }

    /// P1-3: an official answer that only carries the 7d window, persisted after an earlier full
    /// answer. Before the restart the scheduler keeps the 5h reading; the restart seed of what
    /// the probe left on disk and in the row must too.
    #[test]
    fn a_7d_only_probe_answer_keeps_the_5h_window_before_and_after_restart() {
        let (root, store) = temp_vm_store("p13-probe-7d-only");
        write_vm(
            &root,
            &json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} }),
        );
        let (engine, _clock) = boot_codex_engine_with_clock();
        let first = CLOCK_T0 - 120_000;
        let (_, first_row, usage) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(first, Some(100.0), Some(40.0), None),
            first as i64,
            CLOCK_T0 as i64,
            None,
        );
        push_persisted_quota_reading(&engine, "vm-test", &usage, None, first as i64);
        let second = CLOCK_T0 - 60_000;
        // The second answer's row upsert lands on the row the first answer wrote.
        let (vm_after, row, usage) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(second, None, Some(50.0), None),
            second as i64,
            CLOCK_T0 as i64,
            Some(&first_row),
        );
        push_persisted_quota_reading(&engine, "vm-test", &usage, None, second as i64);
        let node = live_node(&engine);
        assert_eq!(
            (node.quota_util_5h_pct, node.quota_util_7d_pct),
            (100.0, 50.0),
            "before restart"
        );
        let vm = vm_after.expect("vm.json written");
        let on_disk = read_vm(&root, "vm-test");
        std::fs::remove_dir_all(&root).ok();
        assert_eq!(on_disk, vm);
        let row = serde_json::to_value(row).unwrap();
        let restarted = boot_codex_engine();

        seed_scheduler_from_codex_slots(&restarted, [(vm, Some(row))], CLOCK_T0 as i64);

        let node = live_node(&restarted);
        assert_eq!(
            (node.quota_util_5h_pct, node.quota_util_7d_pct),
            (100.0, 50.0),
            "after restart"
        );
    }

    #[test]
    fn weekly_only_plan_retires_exhausted_5h_until_a_newer_window_arrives() {
        use crate::cp_routes::vm_codex::persist_probe_answer_for_test;

        let (root, store) = temp_vm_store("weekly-only-plan");
        write_vm(
            &root,
            &json!({"id":"vm-test", "platform":"openai", "status":"running", "codex":{}}),
        );
        let engine = boot_codex_engine();
        let first = CLOCK_T0 - 120_000;
        let plus = wham_payload(first, Some(100.0), Some(40.0), Some((false, false)));
        let probe = |payload: &Value, at: u64, row: Option<&_>| {
            let at = at as i64;
            let (vm, row, usage) =
                persist_probe_answer_for_test(&store, "vm-test", payload, at, CLOCK_T0 as i64, row);
            let (extra, _) = crate::cp_routes::vm_codex::probe_reading(payload, 200, at);
            let grant = engine.config_snapshot().codex_grant(NODE_KEY).unwrap();
            push_grant_quota_reading(&engine, "vm-test", &usage, None, at, &grant, &extra);
            (vm, row)
        };
        let (old_vm, old_row) = probe(&plus, first, None);
        assert!(gate_reached(&engine));

        let second = CLOCK_T0 - 60_000;
        let weekly = json!({"plan_type":"prolite", "rate_limit":{
            "allowed":true, "limit_reached":false,
            "primary_window":{"used_percent":0, "limit_window_seconds":604800,
                "reset_after_seconds":86400, "reset_at":second / 1000 + 86400},
            "secondary_window":null
        }});
        let (_, row) = probe(&weekly, second, Some(&old_row));
        let vm = read_vm(&root, "vm-test");
        let assert_retired = |engine: &SchedulerEngine| {
            let grant = engine.config_snapshot().codex_grant(NODE_KEY).unwrap();
            let five = engine.codex_panel_samples(NODE_KEY, &grant)[0];
            assert!(!gate_reached(engine));
            assert_eq!(five.used, None);
            assert_eq!(five.reset, None);
        };
        assert_retired(&engine);
        assert!(vm["codex"]["extra"]["codex_5h_used_percent"].is_null());
        assert!(vm["codex"]["usage"]["limits"]["reset_5h_at"].is_null());
        assert_eq!(row.used_5h_pct, None);
        assert_eq!(row.reset_5h_at, None);
        assert_eq!(row.used_7d_pct, Some(0.0));
        assert_eq!(row.credits, old_row.credits);

        let saved = serde_json::to_value(&row).unwrap();
        for (disk, runtime) in [
            (vm.clone(), saved.clone()),
            (old_vm.unwrap(), saved),
            (vm, serde_json::to_value(&old_row).unwrap()),
        ] {
            let restarted = boot_codex_engine();
            seed_scheduler_from_codex_slots(&restarted, [(disk, Some(runtime))], CLOCK_T0 as i64);
            assert_retired(&restarted);
            push_persisted_quota_reading(
                &restarted,
                "vm-test",
                &refreshed_usage(first, 100.0, 40.0).0,
                None,
                first as i64,
            );
            assert_retired(&restarted);
        }

        let late_frame = passive_frame_into_row(
            Some(row.clone()),
            &codex_rate_limit_headers("100", "40"),
            first,
        );
        assert_eq!(late_frame.used_5h_pct, None);
        assert_eq!(late_frame.reset_5h_at, None);
        let (_, restored) = probe(&plus, CLOCK_T0, Some(&row));
        assert!(gate_reached(&engine));
        let (_, late) = probe(&weekly, second, Some(&restored));
        assert!(gate_reached(&engine));
        assert_eq!(late.used_5h_pct, Some(100.0));
        assert_eq!(late.reset_5h_at, old_row.reset_5h_at);
        let after = read_vm(&root, "vm-test");
        assert_eq!(
            after["codex"]["extra"]["codex_5h_used_percent"].as_f64(),
            Some(100.0)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// P1-2 (#4635 review), on the real topology: the control-plane tick reads a newer
    /// `credits=false` from vm.json first; the official `credits=true` sampled before it arrives
    /// late and must not reopen the 100% gate; the next tick sending the same false keeps it shut.
    #[test]
    fn control_plane_false_first_then_late_official_true_keeps_the_gate_shut() {
        let probed_at = CLOCK_T0 - 60_000;
        let (usage, credits) = refreshed_usage(probed_at, 100.0, 100.0);
        let vm = json!({
            "id": "vm-test", "platform": "openai", "status": "running",
            "codex": {
                "chatgpt_account_id": "acct-fixture-2",
                "extra": { "codex_quota_account": vm2_schedcfg::codex::resolve_codex_account_session_key(&codex_vm_with_account("acct-fixture-2")) },
                "credits": { "has_credits": false, "unlimited": false,
                             "fetched_at": iso(CLOCK_T0 - 30_000) },
            },
        });
        let (engine, clock) = boot_codex_engine_from_records(&vm, None);
        push_traffic_headers(&engine, &codex_rate_limit_headers("100", "100"));
        clock.advance_ms(1_000);
        control_plane_tick(&engine, &vm, None);
        assert_eq!(live_spendable(&engine), Some(false));
        clock.advance_ms(1_000);

        push_persisted_quota_reading(&engine, "vm-test", &usage, Some(&credits), probed_at as i64);

        assert_eq!(live_spendable(&engine), Some(false));
        assert!(gate_reached(&engine));
        clock.advance_ms(1_000);
        control_plane_tick(&engine, &vm, None);
        assert_eq!(live_spendable(&engine), Some(false));
        assert!(gate_reached(&engine));
    }

    /// P2-2 (#4635 review): an official reading stamped a day ahead (skewed upstream or host
    /// clock) installed 100%; a normal 30% reading sampled a minute later must replace it.
    #[test]
    fn a_future_stamped_probe_does_not_block_a_later_normal_probe() {
        let (engine, clock) = boot_codex_engine_with_clock();
        let skewed = CLOCK_T0 + 86_400_000;
        let (future, _) = refreshed_usage(skewed, 100.0, 40.0);
        push_persisted_quota_reading(&engine, "vm-test", &future, None, skewed as i64);
        assert!(gate_reached(&engine));
        clock.advance_ms(60_000);
        let now = engine.now_ms();
        let (normal, _) = refreshed_usage(now, 30.0, 12.0);

        push_persisted_quota_reading(&engine, "vm-test", &normal, None, now as i64);

        assert_eq!(live_node(&engine).quota_util_5h_pct, 30.0);
        assert!(!gate_reached(&engine));
    }

    /// P2-1 (#4635 review): a sample time stored as a numeric-milliseconds string (older writers
    /// stringify epoch ms) was seeded before #4635; since then the seed finds no datable reading
    /// and seeds nothing.
    #[test]
    fn restart_seed_accepts_a_numeric_millisecond_sample_time() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let mut vm = persisted_codex_vm("vm-test", now - 60_000, 52.0, 27.0);
        vm["codex"]["extra"]["codex_usage_updated_at"] = json!((now - 60_000).to_string());
        vm["codex"].as_object_mut().unwrap().remove("usage");

        let seeded = seed_scheduler_from_codex_slots(&engine, [(vm, None)], now as i64);

        assert_eq!(seeded, 1);
        let node = live_node(&engine);
        assert_eq!(
            (node.quota_util_5h_pct, node.quota_util_7d_pct),
            (52.0, 27.0)
        );
    }

    /// P2-2 (#4635 review): vm.json holds a reading stamped a day ahead (skewed clock). A normal
    /// probe a minute later must still be written to disk; the skewed time counts as "now".
    #[test]
    fn a_future_stamped_vm_record_does_not_block_a_later_probe_write() {
        let (root, store) = temp_vm_store("p22-future-disk");
        write_vm(
            &root,
            &json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} }),
        );
        let skewed = CLOCK_T0 + 86_400_000;
        crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(skewed, Some(100.0), Some(40.0), None),
            skewed as i64,
            CLOCK_T0 as i64,
            None,
        );
        let later = CLOCK_T0 + 60_000;

        crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(later, Some(30.0), Some(12.0), None),
            later as i64,
            later as i64,
            None,
        );

        let on_disk = read_vm(&root, "vm-test");
        std::fs::remove_dir_all(&root).ok();
        assert_eq!(
            on_disk["codex"]["extra"]["codex_5h_used_percent"].as_f64(),
            Some(30.0)
        );
    }

    /// Slots the scheduler does not know, and non-Codex records, are skipped.
    #[test]
    fn restart_seed_skips_unconfigured_and_non_codex_slots() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let ghost = persisted_codex_vm("vm-ghost", now - 60_000, 52.0, 27.0);
        let claude = json!({ "id": "vm-test", "claude": { "account_uuid": "a" } });

        let seeded =
            seed_scheduler_from_codex_slots(&engine, [(ghost, None), (claude, None)], now as i64);

        assert_eq!(seeded, 0);
        assert_eq!(live_node(&engine).quota_util_5h_pct, 0.0);
    }

    #[test]
    fn weekly_only_refresh_reopens_the_gate_and_allows_cooldown_recovery() {
        let (engine, clock) = boot_codex_engine_with_clock();
        let before = engine.now_ms();
        push_passive_reading(&engine, 0.0, 100.0, None, Some(before + 41 * 3_600_000));
        assert!(
            live_node(&engine)
                .restrict_reasons
                .contains(&scheduler_proto::RestrictReason::QuotaGateReached)
        );
        clock.advance_ms(1_000);
        let now = engine.now_ms() as i64;
        let (_, usage) = crate::cp_routes::vm_codex::build_extra_and_usage(
            &json!({"primary_window": {
                "used_percent": 0, "limit_window_seconds": 604800, "reset_after_seconds": 604800
            }}),
            now,
        );
        let sample = extract_quota_sample(&json!({"ok": true, "usage": usage})).unwrap();
        assert!(push_persisted_quota_reading(
            &engine, "vm-test", &usage, None, now
        ));
        let node = live_node(&engine);
        assert_eq!(node.quota_util_7d_pct, 0.0);
        assert_eq!(node.quota_reset_7d_at_ms, Some(now as u64 + 604_800_000));
        assert!(!node.restricted);
        let decision = evaluate_quota_cooldown_sample_at(&sample, Some(before as i64), now);
        assert!(decision.clear, "{}", decision.reason);
    }

    #[test]
    fn weekly_revalidation_keeps_incomplete_stale_and_limited_samples_closed() {
        let now = 1_700_000_000_000;
        let check = |patch: Value, status: &str, at| {
            let mut snapshot = json!({"primary_window_minutes": 10080, "primary_used_percent": 0});
            snapshot
                .as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            let sample = QuotaSample {
                snapshot: Some(snapshot),
                quota: Some(json!({"status_7d": status})),
                credits: None,
                updated_at_ms: Some(at),
            };
            let decision = evaluate_quota_cooldown_sample_at(&sample, Some(now - 1), now);
            assert!(!decision.clear);
            decision.reason
        };
        for partial in [
            json!({"primary_window_minutes": 300}),
            json!({"primary_window_minutes": null}),
            json!({"primary_used_percent": null}),
            json!({"secondary_window_minutes": 300}),
            json!({"secondary_reset_after_seconds": 600}),
            json!({"secondary_used_percent": "unknown"}),
        ] {
            assert_eq!(check(partial, "ok", now), "window_missing");
        }
        assert_eq!(check(json!({}), "ok", now - 1), "sample_stale");
        assert_eq!(check(json!({}), "limited", now), "window_limited");
        assert_eq!(
            check(json!({"primary_used_percent": 100}), "ok", now),
            "window_full"
        );
    }

    #[test]
    fn revalidated_sample_installs_fresh_reading_and_reopens_quota_gate() {
        let (engine, clock) = boot_codex_engine_with_clock();
        let reset_5h_at_ms = clock.current_ms() + 3_600_000;
        let reset_7d_at_ms = clock.current_ms() + 86_400_000;
        push_passive_reading(
            &engine,
            100.0,
            100.0,
            Some(reset_5h_at_ms),
            Some(reset_7d_at_ms),
        );
        // The revalidation probe is sampled after the traffic reading it replaces.
        clock.advance_ms(1_000);
        let now = engine.now_ms();
        {
            let live = engine.live_snapshot();
            let node = live
                .nodes
                .iter()
                .find(|n| n.node_key.as_str() == NODE_KEY)
                .expect("node present");
            assert!(
                node.restrict_reasons
                    .contains(&scheduler_proto::RestrictReason::QuotaGateReached),
                "stale 100% reading must keep the node behind the quota gate"
            );
        }
        let samples_before = format!("{:?}", engine.node_quota_samples(NODE_KEY, NODE_KEY));

        let fresh = QuotaSample {
            snapshot: Some(json!({
                "primary_used_percent": 30.0,
                "primary_window_minutes": 300,
                "primary_reset_at": iso(reset_5h_at_ms),
                "secondary_used_percent": 12.0,
                "secondary_window_minutes": 10080,
                "secondary_reset_at": iso(reset_7d_at_ms),
            })),
            quota: None,
            credits: None,
            updated_at_ms: Some(now as i64),
        };
        let decision =
            evaluate_quota_cooldown_sample_at(&fresh, Some(now as i64 - 60_000), now as i64);
        assert!(
            decision.clear,
            "fresh sample must clear: {}",
            decision.reason
        );
        assert!(push_fresh_quota_sample(
            &engine,
            NodeKey::from(NODE_KEY),
            &fresh
        ));

        let live = engine.live_snapshot();
        let node = live
            .nodes
            .iter()
            .find(|n| n.node_key.as_str() == NODE_KEY)
            .expect("node present");
        assert!((node.quota_util_5h_pct - 30.0).abs() < 0.01);
        assert!((node.quota_util_7d_pct - 12.0).abs() < 0.01);
        assert_eq!(node.quota_reset_7d_at_ms, Some(reset_7d_at_ms));
        assert!(!node.restricted, "quota gate must reopen");
        assert!(
            !node
                .restrict_reasons
                .contains(&scheduler_proto::RestrictReason::QuotaGateReached)
        );
        assert_eq!(
            format!("{:?}", engine.node_quota_samples(NODE_KEY, NODE_KEY)),
            samples_before,
            "a probe reading must stay out of the passive quota sample cache"
        );
    }

    #[test]
    fn revalidated_sample_leaves_absent_fields_untouched() {
        let (engine, clock) = boot_codex_engine_with_clock();
        let past_5h_reset = clock.current_ms() - 60_000;
        let reset_7d_at_ms = clock.current_ms() + 86_400_000;
        push_passive_reading(
            &engine,
            100.0,
            42.0,
            Some(past_5h_reset),
            Some(reset_7d_at_ms),
        );
        clock.advance_ms(1_000);
        let now = engine.now_ms();

        let partial = QuotaSample {
            snapshot: Some(json!({
                "primary_used_percent": 30.0,
                "primary_window_minutes": 300,
            })),
            quota: None,
            credits: None,
            updated_at_ms: Some(now as i64),
        };
        let update = quota_telemetry_from_sample(NodeKey::from(NODE_KEY), &partial, [false; 2])
            .expect("partial sample still yields an update");
        assert_eq!(update.quota_util_5h_pct, Some(30.0));
        assert_eq!(update.quota_util_7d_pct, None);
        assert_eq!(update.quota_reset_5h_at_ms, None);
        assert_eq!(update.quota_reset_7d_at_ms, None);
        assert_eq!(update.has_spendable_credits, None);
        assert_eq!(update.quota_official_probe, Some(true));

        assert!(push_fresh_quota_sample(
            &engine,
            NodeKey::from(NODE_KEY),
            &partial
        ));
        let live = engine.live_snapshot();
        let node = live
            .nodes
            .iter()
            .find(|n| n.node_key.as_str() == NODE_KEY)
            .expect("node present");
        // The 5h reset already passed, so the live view reports 0% only while that reset
        // survives; a zeroed or cleared reset would surface the raw 30%.
        assert_eq!(node.quota_util_5h_pct, 0.0);
        assert!((node.quota_util_7d_pct - 42.0).abs() < 0.01);
        assert_eq!(node.quota_reset_7d_at_ms, Some(reset_7d_at_ms));
    }

    #[test]
    fn spendable_credits_sample_reopens_gate_while_windows_stay_full() {
        let (engine, clock) = boot_codex_engine_with_clock();
        let reset_at_ms = clock.current_ms() + 3_600_000;
        push_passive_reading(&engine, 100.0, 100.0, Some(reset_at_ms), Some(reset_at_ms));
        clock.advance_ms(1_000);
        let now = engine.now_ms();

        let sample = QuotaSample {
            snapshot: Some(json!({
                "primary_used_percent": 100.0,
                "primary_window_minutes": 300,
                "primary_reset_at": iso(reset_at_ms),
                "secondary_used_percent": 100.0,
                "secondary_window_minutes": 10080,
                "secondary_reset_at": iso(reset_at_ms),
            })),
            quota: None,
            credits: Some(json!({
                "has_credits": true,
                "unlimited": false,
                "balance": "8.25",
                "fetched_at": iso(now),
            })),
            updated_at_ms: Some(now as i64),
        };
        let decision =
            evaluate_quota_cooldown_sample_at(&sample, Some(now as i64 - 60_000), now as i64);
        assert!(decision.clear);
        assert_eq!(decision.reason, "credits_spendable");
        assert!(push_fresh_quota_sample(
            &engine,
            NodeKey::from(NODE_KEY),
            &sample
        ));

        let live = engine.live_snapshot();
        let node = live
            .nodes
            .iter()
            .find(|n| n.node_key.as_str() == NODE_KEY)
            .expect("node present");
        assert!(
            (node.quota_util_5h_pct - 100.0).abs() < 0.01,
            "the reading stays what the probe reported"
        );
        assert!(
            !node.restricted,
            "spendable credits must waive the quota gate"
        );
    }

    #[test]
    fn push_skips_empty_sample_and_unconfigured_node() {
        let engine = boot_codex_engine();
        let now = engine.now_ms();
        let empty = QuotaSample {
            snapshot: None,
            quota: None,
            credits: None,
            updated_at_ms: None,
        };
        assert!(!push_fresh_quota_sample(
            &engine,
            NodeKey::from(NODE_KEY),
            &empty
        ));

        let sample = QuotaSample {
            snapshot: Some(json!({ "primary_used_percent": 30.0 })),
            quota: None,
            credits: None,
            updated_at_ms: Some(now as i64),
        };
        let bare = SchedulerEngine::new(scheduler_core::EngineOptions::default());
        assert!(!push_fresh_quota_sample(
            &bare,
            NodeKey::from("codex_vm:vm-ghost"),
            &sample
        ));
    }

    /// #4649 review (round 4): one end-to-end case per finding, each through the real entries (wham
    /// parser + vm.json patch + runtime row, passive persist-event parser + batch coalescing +
    /// write-behind merge, restart / promotion seed, control-plane tick builder, topology builder).
    /// The per-field rule itself is table-tested in `scheduler_proto::codex_quota`.
    mod merge_rule_e2e {
        use super::*;

        mod round5;
        mod round8;

        fn header_map(pairs: &[(&str, &str)]) -> http::HeaderMap {
            let mut headers = http::HeaderMap::new();
            for (name, value) in pairs {
                headers.insert(
                    http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    http::HeaderValue::from_str(value).unwrap(),
                );
            }
            headers
        }

        fn passive_event(
            headers: &http::HeaderMap,
            observed_at_ms: u64,
        ) -> gateway_upstream::quota_headers::CodexRuntimePersistEvent {
            gateway_upstream::quota_headers::extract_codex_runtime_persist_event(
                &scheduler_proto::CodexGrant::default(),
                "vm-test",
                http::StatusCode::OK,
                headers,
                None,
                observed_at_ms,
            )
            .expect("passive frame yields a runtime event")
        }

        fn blank_vm() -> Value {
            json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} })
        }

        fn windows(engine: &SchedulerEngine) -> (f32, f32) {
            let node = live_node(engine);
            (node.quota_util_5h_pct, node.quota_util_7d_pct)
        }

        #[test]
        fn legacy_usage_seeds_when_extra_is_empty() {
            let (engine, _) = boot_codex_engine_with_clock();
            let mut vm = persisted_codex_vm("vm-test", CLOCK_T0 - 60_000, 78.0, 32.0);
            vm["codex"]["extra"] = json!({});
            seed_scheduler_from_codex_slots(&engine, [(vm, None)], CLOCK_T0 as i64);
            assert_eq!(windows(&engine), (78.0, 32.0));
        }

        /// P1-1: a probe answer without credits must not clear the newer passive `credits=false` on
        /// the runtime row; the restart seed must then keep the gate shut at 100%.
        #[test]
        fn a_probe_without_credits_keeps_the_newer_passive_credits_through_restart() {
            let (root, store) = temp_vm_store("r4-p11-credits");
            write_vm(&root, &blank_vm());
            let t0 = CLOCK_T0 - 300_000;
            let (_, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
                &store,
                "vm-test",
                &wham_payload(t0, Some(100.0), Some(100.0), Some((true, false))),
                t0 as i64,
                t0 as i64,
                None,
            );
            let row = passive_frame_into_row(
                Some(row),
                &credits_headers("false", "false"),
                CLOCK_T0 - 200_000,
            );
            let t2 = CLOCK_T0 - 100_000;
            let (vm_after, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
                &store,
                "vm-test",
                &wham_payload(t2, Some(100.0), Some(100.0), None),
                t2 as i64,
                t2 as i64,
                Some(&row),
            );
            std::fs::remove_dir_all(&root).ok();
            assert_eq!(
                row.credits.as_ref().map(|c| c["has_credits"].clone()),
                Some(json!(false)),
                "a probe without credits must leave the row's newer credits alone"
            );
            let vm = vm_after.expect("vm.json written");
            let row = serde_json::to_value(row).unwrap();
            let (engine, _clock) = boot_codex_engine_from_records(&vm, Some(&row));

            seed_scheduler_from_codex_slots(&engine, [(vm, Some(row))], CLOCK_T0 as i64);

            assert_eq!(live_spendable(&engine), Some(false));
            assert!(
                gate_reached(&engine),
                "100% with no spendable credits stays shut"
            );
        }

        /// P1-2 (vm.json and the row the probe upserts): a 5h reading sampled between the full
        /// reading (t0) and a later 7d-only reading (t2) is newer than the 5h on disk and lands;
        /// the 7d from t2 stays. Expected (30, 50).
        #[test]
        fn a_probe_window_sampled_between_two_readings_lands_on_disk_and_row() {
            let (root, store) = temp_vm_store("r4-p12-probe");
            write_vm(&root, &blank_vm());
            let t0 = CLOCK_T0 - 300_000;
            let t1 = CLOCK_T0 - 200_000;
            let t2 = CLOCK_T0 - 100_000;
            let (_, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
                &store,
                "vm-test",
                &wham_payload(t0, Some(100.0), Some(40.0), None),
                t0 as i64,
                t0 as i64,
                None,
            );
            let (_, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
                &store,
                "vm-test",
                &wham_payload(t2, None, Some(50.0), None),
                t2 as i64,
                t2 as i64,
                Some(&row),
            );
            let (vm_after, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
                &store,
                "vm-test",
                &wham_payload(t1, Some(30.0), None, None),
                t1 as i64,
                t2 as i64,
                Some(&row),
            );
            std::fs::remove_dir_all(&root).ok();
            let vm = vm_after.expect("vm.json read");
            let disk = |id: &str| {
                vm2_schedcfg::codex::codex_window_reading(&vm["codex"]["extra"], id)
                    .and_then(|w| w.used_percent)
            };
            assert_eq!(
                (disk("5h"), disk("7d")),
                (Some(30.0), Some(50.0)),
                "vm.json"
            );
            assert_eq!(
                (row.used_5h_pct, row.used_7d_pct),
                (Some(30.0), Some(50.0)),
                "row"
            );

            let row = serde_json::to_value(row).unwrap();
            let engine = boot_codex_engine();
            seed_scheduler_from_codex_slots(&engine, [(vm, Some(row))], CLOCK_T0 as i64);
            assert_eq!(windows(&engine), (30.0, 50.0));
            assert!(!gate_reached(&engine));
        }

        /// P1-2 (data-plane write-behind): the same ordering through passive frames. A frame
        /// observed at t1 drains after the 7d-only frame of t2 was written.
        #[test]
        fn a_passive_window_sampled_between_two_frames_lands_on_the_row() {
            let t0 = CLOCK_T0 - 300_000;
            let t1 = CLOCK_T0 - 200_000;
            let t2 = CLOCK_T0 - 100_000;
            let row = passive_frame_into_row(None, &codex_rate_limit_headers("100", "40"), t0);
            let only_7d = header_map(&[
                ("x-codex-secondary-used-percent", "50"),
                ("x-codex-secondary-window-minutes", "10080"),
                ("x-codex-secondary-reset-after-seconds", "86400"),
            ]);
            let row = passive_frame_into_row(Some(row), &only_7d, t2);
            let only_5h = header_map(&[
                ("x-codex-primary-used-percent", "30"),
                ("x-codex-primary-window-minutes", "300"),
                ("x-codex-primary-reset-after-seconds", "3600"),
            ]);
            let row = passive_frame_into_row(Some(row), &only_5h, t1);
            assert_eq!((row.used_5h_pct, row.used_7d_pct), (Some(30.0), Some(50.0)));

            let engine = boot_codex_engine();
            let vm = blank_vm();
            seed_scheduler_from_codex_slots(
                &engine,
                [(vm, Some(serde_json::to_value(row).unwrap()))],
                CLOCK_T0 as i64,
            );
            assert_eq!(windows(&engine), (30.0, 50.0));
        }

        /// P1-3 (same batch): two frames coalesced in one write-behind batch, the second filing
        /// its 7d under `primary`. The restart seed must still see the 5h of the first: (100, 45).
        #[test]
        fn frames_that_swap_roles_within_one_batch_keep_the_5h_after_restart() {
            let first = passive_event(&codex_rate_limit_headers("100", "40"), CLOCK_T0 - 2_000);
            let second = passive_event(
                &header_map(&[
                    ("x-codex-primary-used-percent", "45"),
                    ("x-codex-primary-window-minutes", "10080"),
                    ("x-codex-primary-reset-after-seconds", "86400"),
                ]),
                CLOCK_T0 - 1_000,
            );
            let mut pending = first;
            crate::wiring::merge_codex_runtime_event(&mut pending, second);
            let (row, _) =
                crate::wiring::apply_codex_runtime_event_to_record(None, &pending, CLOCK_T0);
            assert_eq!(
                (row.used_5h_pct, row.used_7d_pct),
                (Some(100.0), Some(45.0))
            );

            let engine = boot_codex_engine();
            seed_scheduler_from_codex_slots(
                &engine,
                [(blank_vm(), Some(serde_json::to_value(row).unwrap()))],
                CLOCK_T0 as i64,
            );
            assert_eq!(windows(&engine), (100.0, 45.0));
            assert!(gate_reached(&engine));
        }

        /// P1-3 (across batches): the 7d window moves from `primary` to `secondary`. The row column
        /// says 100; the seed (which reads the row's extra) must say 100 too, not the older 20.
        #[test]
        fn a_7d_window_moving_from_primary_to_secondary_seeds_the_newer_value() {
            let row = passive_frame_into_row(
                None,
                &header_map(&[
                    ("x-codex-primary-used-percent", "20"),
                    ("x-codex-primary-window-minutes", "10080"),
                    ("x-codex-primary-reset-after-seconds", "86400"),
                ]),
                CLOCK_T0 - 2_000,
            );
            let row = passive_frame_into_row(
                Some(row),
                &header_map(&[
                    ("x-codex-secondary-used-percent", "100"),
                    ("x-codex-secondary-window-minutes", "10080"),
                    ("x-codex-secondary-reset-after-seconds", "86400"),
                ]),
                CLOCK_T0 - 1_000,
            );
            assert_eq!(row.used_7d_pct, Some(100.0));

            let engine = boot_codex_engine();
            seed_scheduler_from_codex_slots(
                &engine,
                [(blank_vm(), Some(serde_json::to_value(row).unwrap()))],
                CLOCK_T0 as i64,
            );
            assert_eq!(windows(&engine).1, 100.0);
            assert!(gate_reached(&engine));
        }

        /// P1-4: the slot switches from account A to account B. B's first probe answer only has
        /// the 7d window; A's 5h=100 must not be relabelled as B's (vm.json, row, seed). B's 5h is
        /// unknown, so the node admits.
        #[test]
        fn a_new_account_does_not_inherit_the_old_accounts_windows() {
            let (root, store) = temp_vm_store("r4-p14-account");
            let mut vm = codex_vm_with_account("acct-fixture-a");
            write_vm(&root, &vm);
            let t0 = CLOCK_T0 - 300_000;
            let (_, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
                &store,
                "vm-test",
                &wham_payload(t0, Some(100.0), Some(40.0), None),
                t0 as i64,
                t0 as i64,
                None,
            );
            vm = read_vm(&root, "vm-test");
            vm["codex"]["chatgpt_account_id"] = json!("acct-fixture-b");
            write_vm(&root, &vm);
            let t1 = CLOCK_T0 - 100_000;
            let (vm_after, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
                &store,
                "vm-test",
                &wham_payload(t1, None, Some(20.0), None),
                t1 as i64,
                t1 as i64,
                Some(&row),
            );
            std::fs::remove_dir_all(&root).ok();
            let vm = vm_after.expect("vm.json written");
            assert_eq!(
                vm2_schedcfg::codex::codex_window_reading(&vm["codex"]["extra"], "5h")
                    .and_then(|w| w.used_percent),
                None,
                "vm.json must not carry account A's 5h into account B"
            );
            assert_eq!(
                row.used_5h_pct, None,
                "the row must not carry account A's 5h"
            );
            let row = serde_json::to_value(row).unwrap();
            let (engine, _clock) = boot_codex_engine_from_records(&vm, Some(&row));

            seed_scheduler_from_codex_slots(&engine, [(vm, Some(row))], CLOCK_T0 as i64);

            assert_eq!(windows(&engine), (0.0, 20.0));
            assert!(!gate_reached(&engine));
        }

        /// P2-1 (vm.json): the record holds a reading stamped a day ahead (skewed clock). A normal
        /// probe written 1 ms after it was sampled must land.
        #[test]
        fn a_probe_written_a_millisecond_after_sampling_replaces_a_future_record() {
            let (root, store) = temp_vm_store("r4-p21-disk");
            write_vm(&root, &blank_vm());
            let skewed = CLOCK_T0 + 86_400_000;
            crate::cp_routes::vm_codex::persist_probe_answer_for_test(
                &store,
                "vm-test",
                &wham_payload(skewed, Some(100.0), Some(40.0), None),
                skewed as i64,
                CLOCK_T0 as i64,
                None,
            );
            let sampled = CLOCK_T0 + 60_000;

            crate::cp_routes::vm_codex::persist_probe_answer_for_test(
                &store,
                "vm-test",
                &wham_payload(sampled, Some(31.0), Some(12.0), None),
                sampled as i64,
                sampled as i64 + 1,
                None,
            );

            let on_disk = read_vm(&root, "vm-test");
            std::fs::remove_dir_all(&root).ok();
            assert_eq!(
                vm2_schedcfg::codex::codex_window_reading(&on_disk["codex"]["extra"], "5h")
                    .and_then(|w| w.used_percent),
                Some(31.0)
            );
        }

        /// P2-1 (seed / promotion): the runtime row was written by a host whose clock ran a day
        /// ahead (100%); vm.json holds the normal 31% sampled since. The seed must take 31%.
        #[test]
        fn the_seed_does_not_prefer_a_future_stamped_row_over_a_normal_record() {
            let (root, store) = temp_vm_store("r4-p21-seed");
            write_vm(&root, &blank_vm());
            let sampled = CLOCK_T0 - 1_000;
            let (vm_after, _, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
                &store,
                "vm-test",
                &wham_payload(sampled, Some(31.0), Some(12.0), None),
                sampled as i64,
                sampled as i64,
                None,
            );
            std::fs::remove_dir_all(&root).ok();
            let row = passive_frame_into_row(
                None,
                &codex_rate_limit_headers("100", "40"),
                CLOCK_T0 + 86_400_000,
            );
            let engine = boot_codex_engine();

            seed_scheduler_from_codex_slots(
                &engine,
                [(vm_after.unwrap(), Some(serde_json::to_value(row).unwrap()))],
                CLOCK_T0 as i64,
            );

            assert_eq!(windows(&engine), (31.0, 12.0));
        }

        /// P2-1 (node, control plane): a vm.json credits reading stamped a day ahead re-sent by
        /// every control-plane tick must not overwrite the newer traffic `credits=false`.
        #[test]
        fn a_future_credits_heartbeat_does_not_overwrite_newer_traffic_credits() {
            let vm = json!({
                "id": "vm-test", "platform": "openai", "status": "running",
                "codex": {
                    "chatgpt_account_id": "acct-fixture-4",
                    "extra": { "codex_quota_account": vm2_schedcfg::codex::resolve_codex_account_session_key(&codex_vm_with_account("acct-fixture-4")) },
                    "credits": { "has_credits": true, "unlimited": false,
                                 "fetched_at": iso(CLOCK_T0 + 86_400_000) },
                },
            });
            let (engine, clock) = boot_codex_engine_from_records(&vm, None);
            push_traffic_headers(&engine, &codex_rate_limit_headers("100", "100"));
            clock.advance_ms(1_000);
            control_plane_tick(&engine, &vm, None);
            clock.advance_ms(1_000);
            let mut traffic = codex_rate_limit_headers("100", "100");
            traffic.extend(credits_headers("false", "false"));
            push_traffic_headers(&engine, &traffic);
            assert_eq!(live_spendable(&engine), Some(false));
            clock.advance_ms(1_000);

            control_plane_tick(&engine, &vm, None);

            assert_eq!(live_spendable(&engine), Some(false));
            assert!(gate_reached(&engine));
        }

        /// P2-1 (node, clock rollback): the host clock is set back an hour after an official
        /// reading was installed. A normal probe sampled after the rollback must still land.
        #[test]
        fn a_clock_rollback_does_not_block_later_probes() {
            let (engine, clock) = boot_codex_engine_with_clock();
            let (before, _) = refreshed_usage(CLOCK_T0, 100.0, 40.0);
            push_persisted_quota_reading(&engine, "vm-test", &before, None, CLOCK_T0 as i64);
            assert!(gate_reached(&engine));
            clock.set(CLOCK_T0 - 3_600_000);
            clock.advance_ms(60_000);
            let now = engine.now_ms();
            let (after, _) = refreshed_usage(now, 30.0, 12.0);

            push_persisted_quota_reading(&engine, "vm-test", &after, None, now as i64);

            assert_eq!(windows(&engine), (30.0, 12.0));
        }

        /// P2-2: vm.json's credits carry `fetched_at` as a numeric-milliseconds string. The
        /// control-plane tick's newer `false` must replace the older official `true`.
        #[test]
        fn a_numeric_string_credits_fetch_time_orders_the_control_plane_reading() {
            let vm = json!({
                "id": "vm-test", "platform": "openai", "status": "running",
                "codex": {
                    "chatgpt_account_id": "acct-fixture-5",
                    "extra": { "codex_quota_account": vm2_schedcfg::codex::resolve_codex_account_session_key(&codex_vm_with_account("acct-fixture-5")) },
                    "credits": { "has_credits": false, "unlimited": false,
                                 "fetched_at": (CLOCK_T0 + 30_000).to_string() },
                },
            });
            let (engine, clock) = boot_codex_engine_from_records(&vm, None);
            let (usage, credits) = refreshed_usage(CLOCK_T0, 100.0, 100.0);
            push_persisted_quota_reading(
                &engine,
                "vm-test",
                &usage,
                Some(&credits),
                CLOCK_T0 as i64,
            );
            assert_eq!(live_spendable(&engine), Some(true));
            clock.advance_ms(60_000);

            control_plane_tick(&engine, &vm, None);

            assert_eq!(live_spendable(&engine), Some(false));
            assert!(gate_reached(&engine));
        }
    }
}
