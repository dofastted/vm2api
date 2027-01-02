use super::*;

fn window_span_ms(key: &str) -> f64 {
    if key == "5h" {
        WINDOW_5H_MS
    } else {
        WINDOW_7D_MS
    }
}

fn resolve_window_start(
    key: &str,
    cost: Option<&Value>,
    billing: Option<&Value>,
    reset: Option<&Value>,
    now: f64,
) -> Value {
    let field = if key == "5h" {
        "window_5h_start"
    } else {
        "window_7d_start"
    };
    if let Some(s) = at(cost, field).filter(|v| truthy(Some(v))) {
        return s.clone();
    }
    let reset_ms = parse_reset_ms(reset);
    if reset_ms.is_finite() {
        let start_ms = if reset_ms > now {
            reset_ms - window_span_ms(key)
        } else {
            reset_ms
        };
        return json!(super::js::iso(start_ms));
    }
    or_null(&[at(billing, field)])
}

fn coverage_covers_start(covered: Option<&Value>, start_iso: &str) -> bool {
    let start = super::js::date_parse(start_iso).unwrap_or(f64::NAN);
    let cov = super::js::date_parse(&super::js::string_or_empty(covered)).unwrap_or(f64::NAN);
    start.is_finite() && cov.is_finite() && cov <= start
}

pub fn detail_billing_scope(
    raw: &Value,
    inputs: &ListInputs,
    facts: &DetailFacts,
    role: &str,
    owner_user_id: Option<&str>,
    has_tracker: bool,
    now: f64,
) -> BillingScope {
    let (lc, summary, acc) =
        detail_summary(raw, inputs, facts, role, owner_user_id, has_tracker, now);
    let codex_org = super::summary::is_codex_vm_val(&summary)
        .then(|| summary.get("org_uuid"))
        .flatten();
    let account_id = super::js::or(&[
        scoped_billing_uuid(&summary),
        at(acc.as_ref(), "account_id"),
        summary.get("account_uuid"),
        codex_org,
    ])
    .filter(|v| truthy(Some(v)))
    .cloned();
    let billing = inputs.billing.as_ref().filter(|b| truthy(Some(b)));
    let since_change = cost_since_change(inputs, &summary);
    let owner_change = since_change
        .as_ref()
        .and_then(|_| inputs.billing_restarted.get(&string(summary.get("id"))))
        .copied();
    let (cost_row, covered) = match &since_change {
        Some((c, cov)) => (c.clone(), cov.clone()),
        None => (
            billing.and_then(|b| {
                let idx = index_billing_accounts(b);
                lookup_billing(&idx, &summary).cloned()
            }),
            billing.and_then(|b| b.get("log_coverage_start")).cloned(),
        ),
    };
    let credential_loaded_at_ms = resolve_loaded_at_ms(&summary, lc.as_ref());
    let history = resolve_window_history(raw, &summary, acc.as_ref());
    let mut closed_windows = Vec::new();
    let mut closed_window_meta = Vec::new();
    for key in ["5h", "7d"] {
        if let Some(w) = last_closed_window(history, key, now) {
            let start_str = super::js::string_or_empty(w.get("start"));
            let end_str = super::js::string_or_empty(w.get("end"));
            let start_ms = super::js::date_parse(&start_str)
                .filter(|ms| ms.is_finite())
                .map(|ms| ms.trunc() as i64);
            let end = super::js::date_parse(&end_str).unwrap_or(f64::NAN);
            let until_ms = end.is_finite().then(|| (end - 1.0).trunc() as i64);
            if let (Some(loaded_ms), Some(u)) = (credential_loaded_at_ms, until_ms)
                && loaded_ms > u
            {
                continue;
            }
            let clamped_by_loaded_at = credential_loaded_at_ms
                .is_some_and(|loaded_ms| start_ms.is_some_and(|s| loaded_ms > s));
            closed_windows.push((
                key,
                w.get("start").cloned().unwrap_or(Value::Null),
                end - 1.0,
            ));
            if !start_str.is_empty() && !end_str.is_empty() {
                closed_window_meta.push(ClosedWindowMeta {
                    key,
                    coverage_complete: !clamped_by_loaded_at
                        && coverage_covers_start(covered.as_ref(), &start_str),
                    start: start_str,
                    end: end_str,
                    used_ratio: super::js::number(w.get("used_ratio")).clamp(0.0, 1.0),
                });
            }
        }
    }
    let mut open_windows = Vec::new();
    for (key, util_key, reset_key, period_key, unpriced_key) in [
        (
            "5h",
            "utilization_5h",
            "reset_5h",
            "window_5h",
            "window_5h_unpriced",
        ),
        (
            "7d",
            "utilization_7d",
            "reset_7d",
            "window_7d",
            "window_7d_unpriced",
        ),
    ] {
        let reset_val = summary.get(reset_key);
        let reset_ms = parse_reset_ms(reset_val);
        if !reset_ms.is_finite() || reset_ms <= now {
            continue;
        }
        let end_iso = super::js::iso(reset_ms);
        let start_val = resolve_window_start(key, cost_row.as_ref(), billing, reset_val, now);
        let start_iso = super::js::string_or_empty(Some(&start_val));
        if start_iso.is_empty() {
            continue;
        }
        let start_ms = super::js::date_parse(&start_iso)
            .filter(|ms| ms.is_finite())
            .map(|ms| ms.trunc() as i64);
        let clamped_by_loaded_at = credential_loaded_at_ms
            .is_some_and(|loaded_ms| start_ms.is_some_and(|s| loaded_ms > s));
        let ratio = to_percent_used(summary.get(util_key))
            .map(|p| (p / 100.0).clamp(0.0, 1.0))
            .unwrap_or(0.0);
        let period = period_view(at(cost_row.as_ref(), period_key))
            .unwrap_or_else(|| flat_period(cost_row.as_ref(), period_key, key == "5h"));
        let unpriced = number_or0(at(cost_row.as_ref(), unpriced_key)).max(0.0) as i64;
        open_windows.push(OpenWindowSnapshot {
            key,
            coverage_complete: !clamped_by_loaded_at
                && coverage_covers_start(covered.as_ref(), &start_iso),
            start: start_iso,
            end: end_iso,
            used_ratio: ratio,
            period,
            unpriced,
        });
    }
    let credential_key = resolve_credential_key(&summary, lc.as_ref());
    let provider = if super::summary::is_codex_vm_val(&summary) {
        "openai".to_owned()
    } else {
        "anthropic".to_owned()
    };
    let lifecycle_id = lc
        .as_ref()
        .and_then(|d| d.get("credential_lifecycle"))
        .and_then(|l| l.get("lifecycle_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let slot_owner = normalize_owner(raw.get("owner_user_id"))
        .or_else(|| normalize_owner(owner_user_id.map(|s| json!(s)).as_ref()));
    BillingScope {
        vm_id: summary.get("id").filter(|v| truthy(Some(v))).cloned(),
        account_id,
        credential_key,
        provider,
        owner_user_id: slot_owner,
        lifecycle_id,
        credential_loaded_at_ms,
        caller_role: role.to_owned(),
        closed_windows,
        closed_window_meta,
        open_windows,
        has_cost: cost_row.is_some(),
        owner_change,
        now,
    }
}

fn period_view(row: Option<&Value>) -> Option<Value> {
    let Some(r @ Value::Object(_)) = row else {
        return None;
    };
    let n = |k: &str| num(number_or0(r.get(k)));
    Some(json!({
        "requests": n("requests"),
        "input_tokens": n("input_tokens"),
        "output_tokens": n("output_tokens"),
        "cache_read_tokens": n("cache_read_tokens"),
        "cache_creation_tokens": n("cache_creation_tokens"),
        "input_cost": n("input_cost"),
        "output_cost": n("output_cost"),
        "cache_read_cost": n("cache_read_cost"),
        "cache_creation_cost": n("cache_creation_cost"),
        "cache_cost": num(number_or0(r.get("cache_read_cost")) + number_or0(r.get("cache_creation_cost"))),
        "total_cost": n("total_cost"),
    }))
}

fn token_total(r: Option<&Value>) -> f64 {
    [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_creation_tokens",
    ]
    .iter()
    .map(|k| number_or0(at(r, k)))
    .sum()
}

fn flat_period(cost: Option<&Value>, prefix: &str, with_split: bool) -> Value {
    let n = |k: &str| num(number_or0(at(cost, &format!("{prefix}_{k}"))));
    if !with_split {
        return json!({
            "requests": n("requests"), "input_tokens": 0, "output_tokens": 0, "cache_read_tokens": 0,
            "cache_creation_tokens": 0, "input_cost": 0, "output_cost": 0, "cache_cost": 0,
            "cache_read_cost": 0, "cache_creation_cost": 0, "total_cost": n("cost"),
        });
    }
    json!({
        "requests": n("requests"),
        "input_tokens": n("input_tokens"),
        "output_tokens": n("output_tokens"),
        "cache_read_tokens": n("cache_read_tokens"),
        "cache_creation_tokens": n("cache_creation_tokens"),
        "input_cost": n("input_cost"),
        "output_cost": n("output_cost"),
        "cache_cost": n("cache_cost"),
        "cache_read_cost": 0,
        "cache_creation_cost": 0,
        "total_cost": n("cost"),
    })
}

pub fn last_closed_window(history: Option<&Value>, key: &str, now: f64) -> Option<Value> {
    let slot = at(history, key);
    let cur = at(slot, "current");
    let cur_ms = super::quota::parse_reset_ms(at(cur, "reset"));
    if truthy(cur) && cur_ms.is_finite() && cur_ms <= now {
        let span = if key == "5h" {
            5.0 * 3_600_000.0
        } else {
            7.0 * 86_400_000.0
        };
        return Some(json!({
            "start": super::js::iso(cur_ms - span),
            "end": super::js::iso(cur_ms),
            "used_ratio": num(super::js::number(at(cur, "used_ratio"))),
        }));
    }
    at(slot, "prev").filter(|v| truthy(Some(v))).cloned()
}

fn summary_period_view(rec: &WindowSummaryRecord) -> Value {
    json!({
        "requests": num(rec.requests as f64),
        "input_tokens": num(rec.input_tokens as f64),
        "output_tokens": num(rec.output_tokens as f64),
        "cache_read_tokens": num(rec.cache_read_tokens as f64),
        "cache_creation_tokens": num(rec.cache_creation_tokens as f64),
        "input_cost": num(rec.input_cost),
        "output_cost": num(rec.output_cost),
        "cache_read_cost": num(rec.cache_read_cost),
        "cache_creation_cost": num(rec.cache_creation_cost),
        "cache_cost": num(rec.cache_read_cost + rec.cache_creation_cost),
        "total_cost": num(rec.total_cost),
    })
}

fn merge_period_monotonic(live: &Value, persisted: Option<&WindowSummaryRecord>) -> Value {
    let Some(p) = persisted else {
        return live.clone();
    };
    let max_i = |k: &str, pv: i64| num(number_or0(live.get(k)).max(pv as f64));
    let max_f = |k: &str, pv: f64| num(number_or0(live.get(k)).max(pv));
    let cr = number_or0(live.get("cache_read_cost")).max(p.cache_read_cost);
    let cc = number_or0(live.get("cache_creation_cost")).max(p.cache_creation_cost);
    let cache_cost = number_or0(live.get("cache_cost")).max(cr + cc);
    json!({
        "requests": max_i("requests", p.requests),
        "input_tokens": max_i("input_tokens", p.input_tokens),
        "output_tokens": max_i("output_tokens", p.output_tokens),
        "cache_read_tokens": max_i("cache_read_tokens", p.cache_read_tokens),
        "cache_creation_tokens": max_i("cache_creation_tokens", p.cache_creation_tokens),
        "input_cost": max_f("input_cost", p.input_cost),
        "output_cost": max_f("output_cost", p.output_cost),
        "cache_read_cost": num(cr),
        "cache_creation_cost": num(cc),
        "cache_cost": num(cache_cost),
        "total_cost": max_f("total_cost", p.total_cost),
    })
}

fn find_persisted_open<'a>(
    summaries: &'a [WindowSummaryRecord],
    key: &str,
    reset_val: Option<&Value>,
    now: f64,
) -> Option<&'a WindowSummaryRecord> {
    let reset_ms = parse_reset_ms(reset_val);
    if !reset_ms.is_finite() || reset_ms <= now {
        return None;
    }
    let end_iso = super::js::iso(reset_ms);
    summaries
        .iter()
        .find(|r| r.window_kind == key && same_cycle_end(key, &r.window_end, &end_iso))
}

fn find_persisted_closed<'a>(
    summaries: &'a [WindowSummaryRecord],
    key: &str,
    win: Option<&Value>,
    current_reset: Option<&Value>,
    now: f64,
) -> Option<&'a WindowSummaryRecord> {
    if let Some(w) = win {
        let end_iso = super::js::string_or_empty(w.get("end"));
        if !end_iso.is_empty() {
            if let Some(hit) = summaries
                .iter()
                .find(|r| r.window_kind == key && same_cycle_end(key, &r.window_end, &end_iso))
            {
                return Some(hit);
            }
        }
    }
    let cur_reset_ms = parse_reset_ms(current_reset);
    let cur_end_iso =
        (cur_reset_ms.is_finite() && cur_reset_ms > now).then(|| super::js::iso(cur_reset_ms));
    summaries.iter().find(|r| {
        if r.window_kind != key {
            return false;
        }
        if let Some(cur) = cur_end_iso.as_deref()
            && same_cycle_end(key, &r.window_end, cur)
        {
            return false;
        }
        r.status == WINDOW_STATUS_CLOSED
            || super::js::date_parse(&r.window_end).is_some_and(|ms| ms <= now)
    })
}

fn estimate_capacity_usd(used_ratio: f64, total_cost: f64, unpriced: f64, covered: bool) -> Value {
    if !covered
        || !used_ratio.is_finite()
        || used_ratio < 0.05
        || unpriced > 0.0
        || total_cost.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater)
    {
        return Value::Null;
    }
    let total = total_cost / used_ratio.min(1.0);
    if total.is_finite() {
        num(super::js::round(total * 1e6) / 1e6)
    } else {
        Value::Null
    }
}

fn closed_window_view(
    history: Option<&Value>,
    key: &str,
    current_reset: Option<&Value>,
    covered: Option<&Value>,
    credential_loaded_at_ms: Option<i64>,
    facts: &DetailFacts,
    now: f64,
) -> Value {
    let win = last_closed_window(history, key, now).filter(|w| {
        let Some(loaded_ms) = credential_loaded_at_ms else {
            return true;
        };
        let end_str = super::js::string_or_empty(w.get("end"));
        let end_ms = super::js::date_parse(&end_str)
            .filter(|ms| ms.is_finite())
            .map(|ms| ms.trunc() as i64);
        // Ignore closed windows that ended before the active credential was loaded onto this reused slot.
        end_ms.is_none_or(|e| loaded_ms <= e.saturating_sub(1))
    });
    let persisted = find_persisted_closed(
        &facts.persisted_window_summaries,
        key,
        win.as_ref(),
        current_reset,
        now,
    );
    if win.is_none() && persisted.is_none() {
        return Value::Null;
    }
    let row = facts.prev_window_costs.get(key).filter(|v| truthy(Some(v)));
    let (start_iso, end_iso, base_ratio) = match (&win, persisted) {
        (Some(w), Some(p)) => (
            super::js::string_or_empty(w.get("start")),
            super::js::string_or_empty(w.get("end")),
            super::js::number(w.get("used_ratio"))
                .max(p.used_ratio)
                .clamp(0.0, 1.0),
        ),
        (Some(w), None) => (
            super::js::string_or_empty(w.get("start")),
            super::js::string_or_empty(w.get("end")),
            super::js::number(w.get("used_ratio")).clamp(0.0, 1.0),
        ),
        (None, Some(p)) => (
            p.window_start.clone(),
            p.window_end.clone(),
            p.used_ratio.clamp(0.0, 1.0),
        ),
        (None, None) => return Value::Null,
    };
    let live_period =
        period_view(row).unwrap_or_else(|| period_view(Some(&json!({}))).unwrap_or_default());
    let merged_period = match (row, persisted) {
        (Some(_), Some(p)) => merge_period_monotonic(&live_period, Some(p)),
        (None, Some(p)) => summary_period_view(p),
        _ => live_period,
    };
    let tokens = token_total(Some(&merged_period))
        .max(persisted.map(|p| p.total_tokens as f64).unwrap_or(0.0));
    let unpriced =
        number_or0(at(row, "unpriced")).max(persisted.map(|p| p.unpriced as f64).unwrap_or(0.0));
    let row_partial = at(row, "partial_rollup_gap") == Some(&Value::Bool(true));
    let loaded_mid_window = credential_loaded_at_ms.is_some_and(|loaded_ms| {
        super::js::date_parse(&start_iso)
            .filter(|ms| ms.is_finite())
            .is_some_and(|s| loaded_ms > s.trunc() as i64)
    });
    let coverage_complete =
        (!row_partial && !loaded_mid_window && coverage_covers_start(covered, &start_iso))
            || persisted.is_some_and(|p| p.coverage_complete);
    let total_cost = number_or0(merged_period.get("total_cost"));
    let estimated_total_usd = if unpriced > 0.0 {
        Value::Null
    } else {
        let computed = estimate_capacity_usd(base_ratio, total_cost, unpriced, coverage_complete);
        if !computed.is_null() {
            computed
        } else {
            persisted
                .and_then(|p| p.estimated_total_usd)
                .map(num)
                .filter(|v| !v.is_null())
                .unwrap_or(Value::Null)
        }
    };
    let source = match (row.is_some(), persisted.is_some()) {
        (true, true) => "merged",
        (false, true) => "persisted",
        _ => "logs",
    };
    let mut o = Obj::new();
    o.set("start", start_iso)
        .set("end", end_iso)
        .set("used_ratio", num(base_ratio));
    o.spread(Some(&merged_period));
    o.set("tokens", num(tokens))
        .set("unpriced", num(unpriced))
        .set("coverage_complete", coverage_complete)
        .set("estimated_total_usd", estimated_total_usd)
        .set("source", source);
    o.build()
}

fn project_window_remaining(
    live: Option<&Value>,
    closed: &Value,
    spent: Option<&Value>,
    covered: Option<&Value>,
) -> Value {
    if at(live, "status").and_then(Value::as_str) == Some("ok")
        && super::js::present(at(live, "total_usd"))
    {
        return json!({ "source": "current", "total_usd": at(live, "total_usd"), "remaining_usd": at(live, "remaining_usd") });
    }
    let none = json!({ "source": null, "total_usd": null, "remaining_usd": null });
    let ratio = super::js::number(closed.get("used_ratio"));
    let cost = super::js::number(closed.get("total_cost"));
    if !ratio.is_finite()
        || ratio < 0.05
        || cost.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater)
    {
        return none;
    }
    if super::js::number(closed.get("unpriced")) > 0.0 {
        return none;
    }
    let persisted_covered = closed.get("coverage_complete") == Some(&Value::Bool(true));
    if !persisted_covered {
        let start = super::js::date_parse(&super::js::string_or_empty(closed.get("start")))
            .unwrap_or(f64::NAN);
        let cov = super::js::date_parse(&super::js::string_or_empty(covered)).unwrap_or(f64::NAN);
        if !start.is_finite() || !cov.is_finite() || cov > start {
            return none;
        }
    }
    let total = closed
        .get("estimated_total_usd")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or_else(|| cost / ratio.min(1.0));
    let r6 = |v: f64| super::js::round(v * 1e6) / 1e6;
    json!({
        "source": "previous",
        "total_usd": num(r6(total)),
        "remaining_usd": num(r6((total - number_or0(spent)).max(0.0))),
    })
}

fn build_cycle_delta(current: &Value, previous: &Value) -> Value {
    if !truthy(Some(previous)) {
        return Value::Null;
    }
    let cur_cost = number_or0(current.get("total_cost"));
    let prev_cost = number_or0(previous.get("total_cost"));
    let cost_diff = super::js::round((cur_cost - prev_cost) * 1e6) / 1e6;
    let cost_diff_pct = if prev_cost > 0.0 {
        num(super::js::round(((cur_cost - prev_cost) / prev_cost) * 1000.0) / 10.0)
    } else {
        Value::Null
    };
    let cur_tok = number_or0(current.get("tokens"));
    let prev_tok = number_or0(previous.get("tokens"));
    let cur_req = number_or0(current.get("requests"));
    let prev_req = number_or0(previous.get("requests"));
    let used_ratio_diff = match (
        current.get("used_ratio").and_then(Value::as_f64),
        previous.get("used_ratio").and_then(Value::as_f64),
    ) {
        (Some(c), Some(p)) if c.is_finite() && p.is_finite() => {
            num(super::js::round((c - p) * 10000.0) / 10000.0)
        }
        _ => Value::Null,
    };
    let estimated_total_diff_usd = match (
        current.get("estimated_total_usd").and_then(Value::as_f64),
        previous.get("estimated_total_usd").and_then(Value::as_f64),
    ) {
        (Some(c), Some(p)) if c.is_finite() && p.is_finite() => {
            num(super::js::round((c - p) * 1e6) / 1e6)
        }
        _ => Value::Null,
    };
    json!({
        "cost_diff_usd": num(cost_diff),
        "cost_diff_pct": cost_diff_pct,
        "tokens_diff": num(cur_tok - prev_tok),
        "requests_diff": num(cur_req - prev_req),
        "used_ratio_diff": used_ratio_diff,
        "estimated_total_diff_usd": estimated_total_diff_usd,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_cycle_entry(
    start: &Value,
    reset: Option<&Value>,
    used_ratio: Option<f64>,
    period: &Value,
    unpriced: f64,
    estimate: Option<&Value>,
    projection: &Value,
    previous: &Value,
    coverage_complete: bool,
) -> Value {
    let reset_ms = parse_reset_ms(reset);
    let end = if reset_ms.is_finite() {
        json!(super::js::iso(reset_ms))
    } else {
        Value::Null
    };
    let current = json!({
        "start": start.clone(),
        "end": end,
        "used_ratio": used_ratio.map(num).unwrap_or(Value::Null),
        "requests": period.get("requests").cloned().unwrap_or(json!(0)),
        "input_tokens": period.get("input_tokens").cloned().unwrap_or(json!(0)),
        "output_tokens": period.get("output_tokens").cloned().unwrap_or(json!(0)),
        "cache_read_tokens": period.get("cache_read_tokens").cloned().unwrap_or(json!(0)),
        "cache_creation_tokens": period.get("cache_creation_tokens").cloned().unwrap_or(json!(0)),
        "tokens": num(token_total(Some(period))),
        "total_cost": period.get("total_cost").cloned().unwrap_or(json!(0)),
        "unpriced": num(unpriced),
        "estimated_total_usd": at(estimate, "total_usd").filter(|v| !v.is_null()).cloned()
            .or_else(|| projection.get("total_usd").filter(|v| !v.is_null()).cloned())
            .unwrap_or(Value::Null),
        "remaining_usd": projection.get("remaining_usd").cloned().unwrap_or(Value::Null),
        "estimate_status": at(estimate, "status").cloned().unwrap_or(Value::Null),
        "coverage_complete": coverage_complete,
    });
    let delta = build_cycle_delta(&current, previous);
    json!({
        "current": current,
        "previous": previous.clone(),
        "projection": projection.clone(),
        "delta": delta,
    })
}

fn build_recent_cycles(
    summaries: &[WindowSummaryRecord],
    kind: &str,
    current_reset: Option<&Value>,
    now: f64,
) -> Vec<Value> {
    let cur_reset_ms = parse_reset_ms(current_reset);
    let cur_end_iso =
        (cur_reset_ms.is_finite() && cur_reset_ms > now).then(|| super::js::iso(cur_reset_ms));
    let mut rows: Vec<&WindowSummaryRecord> = summaries
        .iter()
        .filter(|r| {
            if r.window_kind != kind {
                return false;
            }
            let is_archived = r.status == WINDOW_STATUS_CLOSED
                || super::js::date_parse(&r.window_end).is_some_and(|ms| ms <= now);
            if !is_archived {
                return false;
            }
            if let Some(cur) = cur_end_iso.as_deref()
                && r.status != WINDOW_STATUS_CLOSED
                && same_cycle_end(kind, &r.window_end, cur)
            {
                return false;
            }
            true
        })
        .collect();
    rows.sort_by(|a, b| {
        let end_cmp = match (
            super::js::date_parse(&b.window_end),
            super::js::date_parse(&a.window_end),
        ) {
            (Some(be), Some(ae)) => be.total_cmp(&ae),
            _ => b.window_end.cmp(&a.window_end),
        };
        end_cmp.then_with(|| {
            match (
                super::js::date_parse(&b.window_start),
                super::js::date_parse(&a.window_start),
            ) {
                (Some(bs), Some(as_)) => bs.total_cmp(&as_),
                _ => b.window_start.cmp(&a.window_start),
            }
        })
    });
    let mut kept: Vec<&WindowSummaryRecord> = Vec::new();
    for r in rows {
        if kept.iter().any(|k| {
            k.window_start == r.window_start || same_cycle_end(kind, &k.window_end, &r.window_end)
        }) {
            continue;
        }
        kept.push(r);
        if kept.len() >= 12 {
            break;
        }
    }
    kept.into_iter()
        .map(|r| {
            let est = if r.unpriced > 0 {
                Value::Null
            } else {
                r.compute_estimated_total_usd()
                    .or(r.estimated_total_usd)
                    .map(num)
                    .unwrap_or(Value::Null)
            };
            json!({
                "start": r.window_start,
                "end": r.window_end,
                "status": r.status,
                "used_ratio": num(r.used_ratio.clamp(0.0, 1.0)),
                "requests": num(r.requests as f64),
                "tokens": num(r.total_tokens as f64),
                "total_cost": num(r.total_cost),
                "unpriced": num(r.unpriced as f64),
                "estimated_total_usd": est,
                "coverage_complete": r.coverage_complete,
                "closed_at": r.closed_at.as_ref().map(|s| json!(s)).unwrap_or(Value::Null),
            })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_account_billing(
    cost: Option<&Value>,
    billing: Option<&Value>,
    summary: &Value,
    account_id: Option<&Value>,
    credential_key: Option<&str>,
    credential_loaded_at_ms: Option<i64>,
    history: Option<&Value>,
    covered: Option<&Value>,
    facts: &DetailFacts,
    now: f64,
) -> (Value, Option<Value>, Option<Value>) {
    let vm_id = summary.get("id");
    if cost.is_none()
        && !truthy(vm_id)
        && !truthy(account_id)
        && facts.persisted_window_summaries.is_empty()
    {
        return (Value::Null, None, None);
    }
    let today = period_view(at(cost, "today")).unwrap_or_else(|| flat_period(cost, "today", true));
    let raw_w5 =
        period_view(at(cost, "window_5h")).unwrap_or_else(|| flat_period(cost, "window_5h", true));
    let raw_w7 =
        period_view(at(cost, "window_7d")).unwrap_or_else(|| flat_period(cost, "window_7d", false));
    let persisted_open_5 = find_persisted_open(
        &facts.persisted_window_summaries,
        "5h",
        summary.get("reset_5h"),
        now,
    );
    let persisted_open_7 = find_persisted_open(
        &facts.persisted_window_summaries,
        "7d",
        summary.get("reset_7d"),
        now,
    );
    let w5 = merge_period_monotonic(&raw_w5, persisted_open_5);
    let w7 = merge_period_monotonic(&raw_w7, persisted_open_7);
    let total = period_view(cost);
    let prev5 = closed_window_view(
        history,
        "5h",
        summary.get("reset_5h"),
        covered,
        credential_loaded_at_ms,
        facts,
        now,
    );
    let prev7 = closed_window_view(
        history,
        "7d",
        summary.get("reset_7d"),
        covered,
        credential_loaded_at_ms,
        facts,
        now,
    );
    let has_any_summary = !prev5.is_null()
        || !prev7.is_null()
        || persisted_open_5.is_some()
        || persisted_open_7.is_some();
    if cost.is_none() && facts.cost_by_model.is_empty() && !has_any_summary {
        return (Value::Null, None, None);
    }
    let is_weekly_only_codex = super::summary::is_codex_vm_val(summary)
        && (summary
            .pointer("/codex_usage/quota/window_mode")
            .and_then(Value::as_str)
            == Some("weekly_only")
            || summary.get("codex_window_mode").and_then(Value::as_str) == Some("weekly_only"));
    let w5_start = if is_weekly_only_codex && !truthy(summary.get("reset_5h")) {
        Value::Null
    } else {
        resolve_window_start("5h", cost, billing, summary.get("reset_5h"), now)
    };
    let w7_start = resolve_window_start("7d", cost, billing, summary.get("reset_7d"), now);
    let w5_start_str = super::js::string_or_empty(Some(&w5_start));
    let w7_start_str = super::js::string_or_empty(Some(&w7_start));
    let cov5_complete = coverage_covers_start(covered, &w5_start_str)
        || persisted_open_5.is_some_and(|p| p.coverage_complete);
    let cov7_complete = coverage_covers_start(covered, &w7_start_str)
        || persisted_open_7.is_some_and(|p| p.coverage_complete);
    let unpriced5 = number_or0(at(cost, "window_5h_unpriced"))
        .max(persisted_open_5.map(|p| p.unpriced as f64).unwrap_or(0.0));
    let unpriced7 = number_or0(at(cost, "window_7d_unpriced"))
        .max(persisted_open_7.map(|p| p.unpriced as f64).unwrap_or(0.0));
    let merge_open_ratio =
        |live: Option<f64>, persisted: Option<&WindowSummaryRecord>| -> Option<f64> {
            let p_ratio = persisted
                .map(|p| p.used_ratio)
                .filter(|r| r.is_finite() && *r > 0.0);
            match (live, p_ratio) {
                (Some(l), Some(p)) => Some(l.max(p).clamp(0.0, 1.0)),
                (Some(l), None) => Some(l.clamp(0.0, 1.0)),
                (None, Some(p)) => Some(p.clamp(0.0, 1.0)),
                (None, None) => None,
            }
        };
    let ratio5 = merge_open_ratio(
        to_percent_used(summary.get("utilization_5h")).map(|p| p / 100.0),
        persisted_open_5,
    );
    let ratio7 = merge_open_ratio(
        to_percent_used(summary.get("utilization_7d")).map(|p| p / 100.0),
        persisted_open_7,
    );
    let effective_cov5 = if cov5_complete && !w5_start_str.is_empty() {
        Some(w5_start.clone())
    } else {
        covered.cloned()
    };
    let effective_cov7 = if cov7_complete && !w7_start_str.is_empty() {
        Some(w7_start.clone())
    } else {
        covered.cloned()
    };
    let upgraded_est5 = persisted_open_5.map(|_| {
        let tok5 = num(token_total(Some(&w5)));
        let unp5 = num(unpriced5);
        estimate_window(
            w5.get("total_cost"),
            Some(&tok5),
            ratio5,
            summary.get("reset_5h"),
            Some(&w5_start),
            effective_cov5.as_ref(),
            Some(&unp5),
            now,
        )
    });
    let upgraded_est7 = persisted_open_7.map(|_| {
        let tok7 = num(token_total(Some(&w7)));
        let unp7 = num(unpriced7);
        estimate_window(
            w7.get("total_cost"),
            Some(&tok7),
            ratio7,
            summary.get("reset_7d"),
            Some(&w7_start),
            effective_cov7.as_ref(),
            Some(&unp7),
            now,
        )
    });
    let est5_eff = upgraded_est5
        .as_ref()
        .or_else(|| summary.get("estimate_5h"));
    let est7_eff = upgraded_est7
        .as_ref()
        .or_else(|| summary.get("estimate_7d"));
    let proj5 = project_window_remaining(est5_eff, &prev5, w5.get("total_cost"), covered);
    let proj7 = project_window_remaining(est7_eff, &prev7, w7.get("total_cost"), covered);
    let recent_cycles_5h = if is_weekly_only_codex {
        Vec::new()
    } else {
        build_recent_cycles(
            &facts.persisted_window_summaries,
            "5h",
            summary.get("reset_5h"),
            now,
        )
    };
    let recent_cycles_7d = build_recent_cycles(
        &facts.persisted_window_summaries,
        "7d",
        summary.get("reset_7d"),
        now,
    );
    let cycle_comparison = json!({
        "credential_key": credential_key.map(|k| json!(k)).unwrap_or(Value::Null),
        "storage": "summary_only",
        "window_5h": build_cycle_entry(
            &w5_start,
            summary.get("reset_5h"),
            ratio5,
            &w5,
            unpriced5,
            est5_eff,
            &proj5,
            &prev5,
            cov5_complete,
        ),
        "window_7d": build_cycle_entry(
            &w7_start,
            summary.get("reset_7d"),
            ratio7,
            &w7,
            unpriced7,
            est7_eff,
            &proj7,
            &prev7,
            cov7_complete,
        ),
        "recent_cycles_5h": recent_cycles_5h,
        "recent_cycles_7d": recent_cycles_7d,
    });
    let t = |k: &str| {
        total
            .as_ref()
            .and_then(|x| x.get(k))
            .cloned()
            .filter(|v| truthy(Some(v)))
            .unwrap_or(json!(0))
    };
    let billing_val = json!({
        "source": super::js::or(&[at(billing, "source")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("anthropic-official")),
        "currency": super::js::or(&[at(billing, "currency")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("USD")),
        "today_start": or_null(&[at(billing, "today_start")]),
        "window_5h_start": w5_start,
        "window_7d_start": w7_start,
        "today": today,
        "window_5h": w5,
        "window_7d": w7,
        "prev_window_5h": prev5,
        "prev_window_7d": prev7,
        "window_5h_projection": proj5,
        "window_7d_projection": proj7,
        "cycle_comparison": cycle_comparison,
        "total": total.clone().unwrap_or(Value::Null),
        "by_model": facts.cost_by_model,
        "usage_stats": if truthy(vm_id) { facts.usage_stats.clone() } else { Value::Null },
        "today_cost": super::js::or(&[today.get("total_cost")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(0)),
        "total_cost": t("total_cost"),
        "window_5h_cost": super::js::or(&[w5.get("total_cost")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(0)),
        "window_7d_cost": super::js::or(&[w7.get("total_cost")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(0)),
        "today_requests": super::js::or(&[today.get("requests")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(0)),
        "requests": t("requests"),
        "input_cost": t("input_cost"),
        "output_cost": t("output_cost"),
        "cache_cost": t("cache_cost"),
    });
    (billing_val, upgraded_est5, upgraded_est7)
}

#[cfg(test)]
mod tests;
