use super::*;

/// Panel-only hashed correlation label; never expose raw caller identifiers.
pub fn seat_session_label(value: Option<&Value>) -> Option<String> {
    use sha2::{Digest, Sha256};
    let raw = value?.as_str().filter(|id| !id.is_empty())?;
    Some(hex::encode(&Sha256::digest(raw.as_bytes())[..8]))
}

fn session_limit(v: Option<&Value>, min: f64, max: f64) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.fract() == 0.0 && *f >= min && *f <= max),
        _ => None,
    }
}

fn normalize_session_slots(v: Option<&Value>, fallback: Option<&Value>) -> f64 {
    vm2_slot::engine::normalize_session_slots(
        v.map(from_serde).as_ref(),
        fallback.map(from_serde).as_ref(),
    )
}

pub(super) fn resolve_session_slots(v: &Value, routing: &Value) -> f64 {
    normalize_session_slots(
        coalesce(&[
            path(Some(v), &["policy", "sessionSlots"]),
            v.get("session_slots"),
        ]),
        path(Some(routing), &["inference", "session_slots"]),
    )
}

pub(super) fn family_limits(
    v: &Value,
    routing: &Value,
) -> (Option<f64>, Option<f64>, f64, Option<f64>, Option<f64>) {
    let vendor = if super::summary::is_codex_vm_val(v) {
        "openai"
    } else {
        "anthropic"
    };
    let pool = vm2_core::routing::vendors::scheduler(routing, vendor);
    let max = vm2_core::routing::capacity::session_limit_max(vendor) as f64;
    let default_slots = path(Some(routing), &["inference", "session_slots"]);
    let jv = from_serde(v);
    let jr = from_serde(routing);
    let physical =
        resolve_session_slots_with(v, default_slots).min(vm2_slot::capacity::effective_slot_count(
            &jv,
            &jr,
            &vm2_slot::engine::CragOpts::none(),
            &vm2_slot::env::SlotEnv::empty(),
        ));
    let primary_ov = coalesce(&[
        path(Some(v), &["policy", "maxPrimarySessionsOverride"]),
        v.get("max_primary_sessions_override"),
    ]);
    let child_ov = coalesce(&[
        path(Some(v), &["policy", "maxSubagentsPerSessionOverride"]),
        v.get("max_subagents_per_session_override"),
    ]);
    let inherited_primary = session_limit(at(pool, "max_primary_sessions"), 1.0, max)
        .or_else(|| (!super::summary::is_codex_vm_val(v)).then_some(physical));
    let inherited_sub = if super::summary::is_codex_vm_val(v) {
        session_limit(at(pool, "max_subagents_per_session"), 0.0, max)
    } else {
        vm2_core::routing::capacity::row(routing, vm2_core::routing::capacity::claude_key(v, None))
            ["max_subagents_per_session"]
            .as_f64()
    };
    let primary = if truthy(primary_ov) {
        session_limit(
            coalesce(&[
                path(Some(v), &["policy", "maxPrimarySessions"]),
                v.get("max_primary_sessions"),
            ]),
            1.0,
            max,
        )
    } else {
        None
    }
    .or(inherited_primary);
    let subagents = if truthy(child_ov) {
        session_limit(
            coalesce(&[
                path(Some(v), &["policy", "maxSubagentsPerSession"]),
                v.get("max_subagents_per_session"),
            ]),
            0.0,
            max,
        )
    } else {
        None
    }
    .or(inherited_sub);
    (
        primary,
        subagents,
        physical,
        inherited_primary,
        inherited_sub,
    )
}

fn resolve_session_slots_with(v: &Value, fallback: Option<&Value>) -> f64 {
    normalize_session_slots(
        coalesce(&[
            path(Some(v), &["policy", "sessionSlots"]),
            v.get("session_slots"),
        ]),
        fallback,
    )
}

pub(crate) fn warmup_summary(
    policy: &Value,
    schedulable: bool,
    fatal_window_hours: f64,
    now: f64,
) -> Value {
    let w = policy.get("warmup");
    if !truthy(w) || !truthy(at(w, "started_at")) {
        return Value::Null;
    }
    let fatal_ms = fatal_window_hours * 3_600_000.0;
    let fatal_ms = if fatal_ms.is_finite() { fatal_ms } else { 0.0 };
    let phase = if fatal_ms > 0.0 && truthy(at(w, "last_fatal_at")) && {
        let t = super::js::date_parse(&string(at(w, "last_fatal_at")));
        t.is_some_and(|t| now - t < fatal_ms)
    } {
        "abnormal"
    } else if !schedulable {
        "paused"
    } else {
        "warming"
    };
    json!({
        "phase": phase,
        "started_at": at(w, "started_at").cloned(),
        "accumulated_minutes": num(number_or0(at(w, "accumulated_minutes"))),
        "target_rpm": num(number_or0(at(w, "target_rpm"))),
        "last_fatal_at": or_null(&[at(w, "last_fatal_at")]),
    })
}

fn resolve_anthropic_session_tier(vm: &Value) -> &'static str {
    static MAX20: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:^|_)claude_max_20x(?:_|$)|(?:^|_)max_20x(?:_|$)|^20x$")
            .expect("re")
    });
    static MAX5: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:^|_)claude_max_5x(?:_|$)|(?:^|_)max_5x(?:_|$)|^5x$").expect("re")
    });
    static ENT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:^|_)claude_enterprise(?:_|$)").expect("re")
    });
    static TEAM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:^|_)claude_team(?:_|$)").expect("re")
    });
    let rlt = trim(&string_or_empty(or(&[
        path(Some(vm), &["claude", "rate_limit_tier"]),
        vm.get("rate_limit_tier"),
    ])))
    .to_owned();
    if !rlt.is_empty() {
        if MAX20.is_match(&rlt) {
            return "max_20x";
        }
        if MAX5.is_match(&rlt) {
            return "max_5x";
        }
        if ENT.is_match(&rlt) {
            return "enterprise";
        }
        if TEAM.is_match(&rlt) {
            return "team";
        }
    }
    let raw_sub = string_or_empty(or(&[
        path(Some(vm), &["claude", "subscription_type"]),
        vm.get("subscription_type"),
    ]));
    let sub = trim(&raw_sub).to_lowercase();
    match sub.as_str() {
        "enterprise" => return "enterprise",
        "team" => return "team",
        "pro" => return "pro",
        "max" => return "max_5x",
        "free" => return "default",
        _ => {}
    }
    if rlt.to_lowercase() == "default_claude_ai" {
        return "pro";
    }
    match trim(&string_or_empty(or(&[
        path(Some(vm), &["claude", "account_tier"]),
        vm.get("account_tier"),
    ])))
    .to_lowercase()
    .as_str()
    {
        "max" => "max_5x",
        "pro" => "pro",
        _ => "default",
    }
}

fn daily_gate(cfg: Option<&Value>) -> (bool, String, Map<String, Value>) {
    let src = match cfg {
        Some(v @ Value::Object(_)) => Some(v),
        _ => None,
    };
    let limits = match at(src, "tier_limits") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let mut tl = Map::new();
    for t in ["default", "pro", "max_5x", "max_20x", "team", "enterprise"] {
        let v = limits
            .get(t)
            .and_then(Value::as_f64)
            .filter(|f| f.fract() == 0.0 && (0.0..=100_000.0).contains(f))
            .unwrap_or(0.0);
        tl.insert(t.into(), num(v));
    }
    let tz =
        super::summary::valid_timezone(at(src, "reset_timezone")).unwrap_or_else(|| "UTC".into());
    (at(src, "enabled") == Some(&Value::Bool(true)), tz, tl)
}

pub(super) fn is_anthropic_session_vm(vm: &Value) -> bool {
    for k in ["provider", "platform", "family"] {
        let s = trim(&string_or_empty(vm.get(k))).to_lowercase();
        if !s.is_empty() && s != "anthropic" && s != "claude" {
            return false;
        }
    }
    true
}

pub fn build_daily_session_view(
    vm: &Value,
    routing: &Value,
    used: u32,
    pending: u32,
    now: f64,
) -> Option<Value> {
    let gate_cfg = path(Some(routing), &["quota", "daily_session_gate"]);
    let (enabled, tz, limits) = daily_gate(gate_cfg);
    let is_codex = super::summary::is_codex_vm_val(vm);
    let (gate_enabled, active, limit_f, tier, source) = if is_codex {
        let codex_q =
            super::summary::normalize_openai_quota_policy(path(Some(routing), &["codex", "quota"]));
        let lim = number_or0(codex_q.get("daily_session_limit"));
        if lim <= 0.0 {
            return None;
        }
        (true, true, lim, "codex", "codex_quota")
    } else if is_anthropic_session_vm(vm) {
        let tier = resolve_anthropic_session_tier(vm);
        let (active, limit, source) = if !enabled {
            (false, 0.0, "disabled")
        } else {
            let ov = super::quota::vm_quota_override_of(Some(vm));
            match ov
                .as_ref()
                .and_then(|o| o.get("daily_session_limit"))
                .filter(|v| !v.is_null())
            {
                Some(l) => (number(Some(l)) > 0.0, number(Some(l)), "override"),
                None => {
                    let l = number_or0(limits.get(tier));
                    (l > 0.0, l, "tier")
                }
            }
        };
        (enabled, active, limit, tier, source)
    } else {
        return None;
    };
    let z = super::tz::zone(&tz);
    let (y, m, d, _, _, _) = super::tz::zoned_parts(&z, now as i64);
    let day_key = format!("{y:04}-{m:02}-{d:02}");
    let reset_ms = super::tz::zoned_day_start_ms(&tz, now as i64, 1) as f64;
    let total = used.saturating_add(pending);
    let limit_u = limit_f.max(0.0).floor() as u32;
    let remaining = if active {
        num(limit_u.saturating_sub(total) as f64)
    } else {
        Value::Null
    };
    let blocked = active && total >= limit_u;
    Some(json!({
        "enabled": gate_enabled,
        "active": active,
        "used": used,
        "pending": pending,
        "limit": num(limit_f),
        "remaining": remaining,
        "blocked": blocked,
        "day_key": day_key,
        "timezone": tz,
        "reset_at": super::js::iso(reset_ms),
        "reset_at_ms": num(reset_ms),
        "tier_key": tier,
        "source": source,
    }))
}

pub fn attach_hourly_session_view(
    view: &mut Value,
    vm: &Value,
    routing: &Value,
    hourly_used: u32,
    release_at_ms: u64,
) {
    if super::summary::is_codex_vm_val(vm) || !is_anthropic_session_vm(vm) {
        return;
    }
    let gate_cfg = path(Some(routing), &["quota", "daily_session_gate"]);
    let enabled = at(gate_cfg, "enabled") == Some(&Value::Bool(true));
    let limit = if enabled {
        at(gate_cfg, "hourly_tier_limits")
            .and_then(|m| m.get(resolve_anthropic_session_tier(vm)))
            .and_then(Value::as_f64)
            .filter(|f| f.fract() == 0.0 && (0.0..=100_000.0).contains(f))
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let Some(obj) = view.as_object_mut() else {
        return;
    };
    let limit_u = limit as u32;
    let active = limit_u > 0;
    let hourly_blocked = active && hourly_used >= limit_u;
    obj.insert("hourly_active".into(), Value::Bool(active));
    obj.insert("hourly_used".into(), num(hourly_used as f64));
    obj.insert("hourly_limit".into(), num(limit));
    obj.insert(
        "hourly_remaining".into(),
        if active {
            num(limit_u.saturating_sub(hourly_used) as f64)
        } else {
            Value::Null
        },
    );
    obj.insert("hourly_blocked".into(), Value::Bool(hourly_blocked));
    obj.insert(
        "hourly_release_at_ms".into(),
        if hourly_blocked {
            num(release_at_ms as f64)
        } else {
            Value::Null
        },
    );
}

pub(super) fn daily_sessions_fallback(vm: &Value, gate_cfg: Option<&Value>, now: f64) -> Value {
    let routing = match gate_cfg {
        Some(cfg) => json!({ "quota": { "daily_session_gate": cfg } }),
        None => json!({}),
    };
    build_daily_session_view(vm, &routing, 0, 0, now).unwrap_or(Value::Null)
}

pub(super) fn inherited_daily_session_limit(vm: &Value, gate_cfg: Option<&Value>) -> f64 {
    if !is_anthropic_session_vm(vm) {
        return 0.0;
    }
    let (enabled, _, limits) = daily_gate(gate_cfg);
    if !enabled {
        return 0.0;
    }
    number_or0(limits.get(resolve_anthropic_session_tier(vm)))
}
