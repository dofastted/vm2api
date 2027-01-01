use super::*;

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

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct SampleWindow {
    used_pct: Option<f32>,
    reset_at_ms: Option<u64>,
}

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

pub(super) fn codex_credits_from_sample(sample: &QuotaSample) -> Option<CodexCreditsHeaders> {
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

/// Flagged as an official probe so it stays out of the passive `quota_samples` cache.
pub(super) fn quota_telemetry_from_sample(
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
        // Order credits by their own fetch time, not the windows' sample time.
        codex_credits_sampled_at_ms: credits.as_ref().map(|c| c.fetched_at_ms),
        quota_official_probe: Some(true),
        quota_sampled_at_ms: sampled_at,
        codex_reset_sampled_at_ms: Some([reset_5h.and(sampled_at), w7.reset_at_ms.and(sampled_at)]),
        ..Default::default()
    })
}

/// `unrest` only drops the penalty; push the sample or the closed quota gate keeps blocking.
#[cfg(test)]
pub(super) fn push_fresh_quota_sample(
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
    // Skip when not dataplane-owned; control-plane telemetry owns dynamic Codex quota and would race.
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
pub(super) fn push_persisted_quota_reading(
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

/// Never date missing fields as "now" or use `usage_updated_at` (429s advance it without window data).
#[cfg(test)]
pub(crate) fn seed_scheduler_from_codex_slots(
    engine: &SchedulerEngine,
    slots: impl IntoIterator<Item = (Value, Option<Value>)>,
    now_ms: i64,
) -> usize {
    seed_scheduler_from_codex_slots_read(engine, slots, now_ms, RuntimeRows::Loaded)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RuntimeRows {
    Loaded,
    Failed,
}

/// On a failed PG read, vm.json never replaces a held value on a same-time tie.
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
    // A partial second window is not a single-window account; never infer a missing window from zero.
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
