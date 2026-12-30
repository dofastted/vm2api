//! Section normalizers / mergers of routing.json that `GET` / `PUT /api/panel/routing` use and
//! vm2-core does not have yet. Each names its Node source; output key order is Node's.

use super::js::*;
use serde_json::{Value, json};

// ------------------------------------------------------------------------------ tiers

const TIER_KEYS: [&str; 3] = ["default", "pro", "max"];

fn tier_default(key: &str) -> (f64, f64, f64, f64) {
    // (max_concurrency, limit_5h, limit_7d, warn_ratio)
    match key {
        "max" => (
            vm2_core::routing::capacity::STANDARD["anthropic_max"]["max_concurrency"]
                .as_f64()
                .expect("standard concurrency"),
            0.95,
            0.95,
            0.85,
        ),
        _ => (
            vm2_core::routing::capacity::STANDARD["anthropic_pro"]["max_concurrency"]
                .as_f64()
                .expect("standard concurrency"),
            0.85,
            0.8,
            0.75,
        ),
    }
}

/// quota-tiers.mjs:48 `clampRatio`.
fn clamp_ratio(v: Js<'_>, fb: f64) -> f64 {
    let n = to_number(v);
    if !n.is_finite() {
        return fb;
    }
    1f64.min(0.3f64.max(n))
}

fn clamp_capped(v: Js<'_>, fb: f64, cap: f64) -> f64 {
    let n = to_number(v);
    if !n.is_finite() || n < 0.0 {
        return fb;
    }
    cap.min(round(n))
}

/// `a ?? b` over property reads.
fn coalesce<'a>(a: Js<'a>, b: Js<'a>) -> Js<'a> {
    if is_nullish(a) { b } else { a }
}

/// quota-tiers.mjs:90 `normalizeTiers(raw)`.
pub fn normalize_tiers(raw: Js<'_>) -> Value {
    let src = raw.filter(|v| is_objlike(Some(v)));
    let mut out = Obj::new();
    for key in TIER_KEYS {
        let t = prop(src, key).filter(|v| is_objlike(Some(v)));
        let (conc, l5, l7, warn) = tier_default(key);
        let limit5 = clamp_ratio(coalesce(prop(t, "limit_5h"), prop(t, "safety_ratio")), l5);
        let limit7 = clamp_ratio(
            coalesce(
                prop(t, "limit_7d"),
                coalesce(prop(t, "weekly_safety_ratio"), prop(t, "weekly_ratio")),
            ),
            l7,
        );
        let mut w = clamp_ratio(prop(t, "warn_ratio"), warn);
        if w > limit5 {
            w = limit5;
        }
        out.insert(
            key.into(),
            json!({
                "max_concurrency": num(clamp_capped(prop(t, "max_concurrency"), conc, 256.0)),
                "max_rpm": num(clamp_capped(prop(t, "max_rpm"), 0.0, 1e6)),
                "limit_5h": num(limit5),
                "limit_7d": num(limit7),
                "safety_ratio": num(limit5),
                "weekly_safety_ratio": num(limit7),
                "warn_ratio": num(w),
            }),
        );
    }
    Value::Object(out)
}

/// quota-tiers.mjs:71 `mergeTierMaps(prev, next)`.
pub fn merge_tier_maps(prev: Js<'_>, next: Js<'_>) -> Value {
    let mut out = spread(prev);
    if !is_objlike(next) {
        return Value::Object(out);
    }
    for key in TIER_KEYS {
        let n = prop(next, key);
        if truthy(n) && is_objlike(n) {
            let merged = merge2(prop(prev, key).filter(|v| truthy(Some(v))), n);
            set(&mut out, key, Value::Object(merged));
        }
    }
    Value::Object(out)
}

/// routing-runtime.mjs:374 `syncTierDefaultsIntoRouting(target)`.
pub fn sync_tier_defaults(r: &mut Obj) {
    let def = prop(prop(Some(&Value::Object(r.clone())), "tiers"), "default").cloned();
    let d = def.as_ref();
    let cap_pro = vm2_core::routing::capacity::table(&Value::Object(r.clone()))["anthropic_pro"]
        ["max_concurrency"]
        .clone();
    let conc_v = r.get("concurrency").cloned();
    let mut conc = spread(conc_v.as_ref().filter(|v| truthy(Some(v))));
    let mc = prop(d, "max_concurrency");
    // `capacity_defaults` is the single source of truth for account concurrency.
    if is_nullish(prop(conc_v.as_ref(), "default_max_per_account")) {
        set(&mut conc, "default_max_per_account", cap_pro.clone());
    }
    let key_conc = if !is_nullish(mc) {
        to_number(mc)
    } else if !is_nullish(prop(conc_v.as_ref(), "default_key_concurrency")) {
        to_number(prop(conc_v.as_ref(), "default_key_concurrency"))
    } else {
        to_number(Some(&cap_pro))
    };
    set(&mut conc, "default_key_concurrency", num(key_conc));
    let rpm = prop(d, "max_rpm");
    set(
        &mut conc,
        "default_max_rpm",
        num(if is_nullish(rpm) { 0.0 } else { to_number(rpm) }),
    );
    r.insert("concurrency".into(), Value::Object(conc));
    let quota_v = r.get("quota").cloned();
    let mut quota = spread(quota_v.as_ref().filter(|v| truthy(Some(v))));
    let pick = |a: Js<'_>, b: Js<'_>, fb: f64| {
        let v = coalesce(a, b);
        if is_nullish(v) { fb } else { to_number(v) }
    };
    set(
        &mut quota,
        "safety_ratio",
        num(pick(prop(d, "limit_5h"), prop(d, "safety_ratio"), 0.85)),
    );
    set(
        &mut quota,
        "weekly_safety_ratio",
        num(pick(
            prop(d, "limit_7d"),
            prop(d, "weekly_safety_ratio"),
            0.8,
        )),
    );
    set(
        &mut quota,
        "warn_ratio",
        num(pick(prop(d, "warn_ratio"), None, 0.75)),
    );
    r.insert("quota".into(), Value::Object(quota));
}

// ------------------------------------------------------------------------------ logging

/// Preserve inheritance when editing another logging field, even after a manual file edit.
pub fn present_logging(raw: &Value) -> Obj {
    let mut out = spread(Some(raw));
    set(
        &mut out,
        "debug_body_chars",
        json!(
            raw.get("debug_body_chars")
                .and_then(gateway_store::debug_body_chars_override)
        ),
    );
    out
}

/// request-log.mjs:189 `clampInt` (null / '' → fallback; truncates).
fn clamp_trunc(v: Js<'_>, min: f64, max: f64, fb: f64) -> f64 {
    if is_nullish(v) || matches!(v, Some(Value::String(s)) if s.is_empty()) {
        return fb;
    }
    let n = to_number(v);
    if !n.is_finite() {
        return fb;
    }
    max.min(min.max(n.trunc()))
}

/// request-log.mjs:197 `normalizeLoggingConfig(raw)`.
pub fn normalize_logging_config(raw: &Value) -> Obj {
    let r = Some(raw);
    let mode_raw = lower(trim(&str_truthy_or(prop(r, "mode"), "normal")));
    let mode = if ["off", "normal", "debug"].contains(&mode_raw.as_str()) {
        mode_raw
    } else {
        "normal".into()
    };
    let retain = clamp_trunc(
        coalesce(prop(r, "retain_days"), prop(r, "retainDays")),
        1.0,
        90.0,
        7.0,
    );
    let mut debug = clamp_trunc(
        coalesce(prop(r, "debug_retain_days"), prop(r, "debugRetainDays")),
        1.0,
        90.0,
        3f64.min(retain),
    );
    if debug > retain {
        debug = retain;
    }
    let mut attempts = clamp_trunc(
        coalesce(
            prop(r, "attempts_retain_days"),
            prop(r, "attemptsRetainDays"),
        ),
        1.0,
        90.0,
        3f64.min(retain),
    );
    if attempts > retain {
        attempts = retain;
    }
    let audit = clamp_trunc(
        coalesce(prop(r, "audit_retain_days"), prop(r, "auditRetainDays")),
        1.0,
        365.0,
        7.0,
    );
    let archive_enabled = match coalesce(prop(r, "archive_enabled"), prop(r, "archiveEnabled")) {
        Some(Value::Bool(b)) => *b,
        _ => true,
    };
    let archive_retain = clamp_trunc(
        coalesce(prop(r, "archive_retain_days"), prop(r, "archiveRetainDays")),
        7.0,
        365.0,
        30f64.max(retain),
    )
    .max(retain);
    let archive_rows = clamp_trunc(
        coalesce(
            prop(r, "archive_rows_per_scope"),
            prop(r, "archiveRowsPerScope"),
        ),
        10.0,
        2000.0,
        100.0,
    );
    let archive_scope_raw = lower(trim(&str_truthy_or(
        coalesce(prop(r, "archive_scope"), prop(r, "archiveScope")),
        "user",
    )));
    let archive_scope =
        if ["user", "api_key", "slot", "user_and_slot"].contains(&archive_scope_raw.as_str()) {
            archive_scope_raw
        } else {
            "user".into()
        };
    let mut out = present_logging(raw);
    set(&mut out, "mode", s(&mode));
    set(&mut out, "retain_days", num(retain));
    set(&mut out, "debug_retain_days", num(debug));
    set(&mut out, "attempts_retain_days", num(attempts));
    set(&mut out, "audit_retain_days", num(audit));
    set(&mut out, "archive_enabled", Value::Bool(archive_enabled));
    set(&mut out, "archive_retain_days", num(archive_retain));
    set(&mut out, "archive_rows_per_scope", num(archive_rows));
    set(&mut out, "archive_scope", s(&archive_scope));
    set(
        &mut out,
        "max_mb",
        num(clamp_trunc(
            coalesce(prop(r, "max_mb"), prop(r, "maxMb")),
            0.0,
            102_400.0,
            2048.0,
        )),
    );
    out
}

// ------------------------------------------------------------------------------ daily gate

/// daily-session-gate.mjs:113 `mergeDailySessionGate(prev, patch)`.
pub fn merge_daily_session_gate(prev: Js<'_>, patch: Js<'_>) -> Value {
    let base = vm2_core::routing::normalize::normalize_daily_session_gate(prev);
    let Some(p) = plain_object(patch) else {
        return base;
    };
    let merge_tiers = |field: &str| {
        let mut limits = base[field].as_object().cloned().unwrap_or_default();
        if let Some(tl) = plain_object(p.get(field)) {
            for tier in super::validate::DAILY_TIERS {
                if tl.contains_key(tier) {
                    let n = match int_of(tl.get(tier)) {
                        Some(n) if (0.0..=100_000.0).contains(&n) => n,
                        _ => 0.0,
                    };
                    set(&mut limits, tier, num(n));
                }
            }
        }
        limits
    };
    let limits = merge_tiers("tier_limits");
    let hourly = merge_tiers("hourly_tier_limits");
    let enabled = if p.contains_key("enabled") {
        is_true(p.get("enabled"))
    } else {
        is_true(base.get("enabled"))
    };
    let tz = if p.contains_key("reset_timezone") {
        let t = vm2_core::routing::tz::valid_timezone(p.get("reset_timezone"));
        if t.is_empty() {
            to_js_string(base.get("reset_timezone"))
        } else {
            t
        }
    } else {
        to_js_string(base.get("reset_timezone"))
    };
    json!({
        "enabled": enabled,
        "reset_timezone": tz,
        "tier_limits": limits,
        "hourly_tier_limits": hourly,
    })
}

// ------------------------------------------------------------------------------ captcha solver

fn captcha_cfg(raw: Js<'_>) -> (String, String) {
    let src = plain_object(raw);
    (
        trim(&to_js_string_or_empty(get(src, "base_url"))).to_owned(),
        trim(&to_js_string_or_empty(get(src, "client_key"))).to_owned(),
    )
}

/// profile-policy.mjs:42 `publicCaptchaSolverConfig(raw)`.
pub fn public_captcha_solver(raw: Js<'_>) -> Value {
    let (base, key) = captcha_cfg(raw);
    json!({ "base_url": base, "client_key": "", "client_key_set": !key.is_empty() })
}

/// profile-policy.mjs:55 `mergeCaptchaSolverConfig(previous, patch)`.
pub fn merge_captcha_solver(prev: Js<'_>, patch: Js<'_>) -> Result<Value, super::validate::Bad> {
    let invalid = || {
        super::validate::bad(
            "invalid_captcha_solver",
            "captcha solver requires a valid HTTP(S) URL and client key, or both cleared",
        )
    };
    let (pb, pk) = captcha_cfg(prev);
    let src = plain_object(patch);
    let supplied = trim(&to_js_string_or_empty(get(src, "client_key"))).to_owned();
    let mut base = if has(src, "base_url") {
        trim(&to_js_string_or_empty(get(src, "base_url"))).to_owned()
    } else {
        pb
    };
    let mut key = if supplied.is_empty() { pk } else { supplied };
    if is_true(get(src, "clear_client_key")) {
        key = String::new();
    }
    if base.is_empty() != key.is_empty() {
        return Err(invalid());
    }
    if base.is_empty() {
        return Ok(json!({ "base_url": base, "client_key": key }));
    }
    let u = url::Url::parse(&base).map_err(|_| invalid())?;
    let ok = (u.scheme() == "http" || u.scheme() == "https")
        && u.host_str().is_some_and(|h| !h.is_empty())
        && u.username().is_empty()
        && u.password().is_none_or(str::is_empty)
        && u.query().is_none_or(str::is_empty)
        && u.fragment().is_none_or(str::is_empty);
    if !ok {
        return Err(invalid());
    }
    while base.ends_with('/') {
        base.pop();
    }
    Ok(json!({ "base_url": base, "client_key": key }))
}

// ------------------------------------------------------------------------------ small sections

/// usage-probe-monitor.mjs:92 `normalizeUsageProbeConfig`.
pub fn normalize_usage_probe(raw: Js<'_>) -> Value {
    let s_ = raw.filter(|v| is_objlike(Some(v)));
    let g = |k: &str| prop(s_, k);
    json!({
        "enabled": as_bool(g("enabled"), false),
        "interval_sec": num(clamp_pos_int(g("interval_sec"), 30.0, 3600.0, 60.0)),
        "stale_sec": num(clamp_pos_int(g("stale_sec"), 60.0, 86_400.0, 300.0)),
        "reset_delay_sec": num(clamp_pos_int(g("reset_delay_sec"), 0.0, 3600.0, 0.0)),
        "reset_jitter_sec": num(clamp_pos_int(g("reset_jitter_sec"), 0.0, 3600.0, 0.0)),
        "run_on_start": as_bool(g("run_on_start"), true),
        "concurrency": num(clamp_pos_int(g("concurrency"), 1.0, 8.0, 2.0)),
        "timeout_ms": num(clamp_pos_int(g("timeout_ms"), 10_000.0, 180_000.0, 60_000.0)),
    })
}

/// quota-cooldown-revalidation.mjs:76 `normalizeQuotaCooldownRevalidationConfig` (#4190).
pub fn normalize_quota_cooldown_revalidation(raw: Js<'_>) -> Value {
    let s_ = raw.filter(|v| is_objlike(Some(v)));
    let g = |k: &str| prop(s_, k);
    let clamp = |v: Js<'_>, min: f64, max: f64, fb: f64| -> f64 {
        if is_nullish(v) || matches!(v, Some(Value::String(x)) if x.is_empty()) {
            return fb;
        }
        let n = to_number(v);
        if !n.is_finite() {
            return fb;
        }
        max.min(min.max(round(n)))
    };
    json!({
        "enabled": as_bool(g("enabled"), true),
        "interval_secs": num(clamp(g("interval_secs"), 60.0, 3600.0, 600.0)),
        "min_penalty_age_secs": num(clamp(g("min_penalty_age_secs"), 0.0, 86_400.0, 1800.0)),
        "min_remaining_secs": num(clamp(g("min_remaining_secs"), 0.0, 86_400.0, 900.0)),
        "recheck_backoff_secs": num(clamp(g("recheck_backoff_secs"), 0.0, 86_400.0, 1800.0)),
        "max_per_tick": num(clamp(g("max_per_tick"), 1.0, 50.0, 3.0)),
        "concurrency": 1,
    })
}

/// codex-route.mjs:205 `normalizeCodexRouting(raw)`.
pub fn normalize_codex_routing(raw: Js<'_>) -> Value {
    let src = plain_object(raw);
    let g = |k: &str| get(src, k);
    let norm_toggle = |v: Js<'_>, def: bool| -> Value {
        let obj = plain_object(v);
        let en = if def {
            get(obj, "enabled") != Some(&Value::Bool(false))
        } else {
            get(obj, "enabled") == Some(&Value::Bool(true))
        };
        json!({ "enabled": en })
    };
    let transport = match g("upstream_transport").and_then(Value::as_str) {
        Some("http") => "http",
        _ => "prefer_websocket",
    };
    let ua = g("user_agent")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .unwrap_or("auto");
    let catalog_ver = g("catalog_client_version")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto");
    let strategy = match g("pool")
        .and_then(|p| prop(Some(p), "strategy"))
        .and_then(Value::as_str)
        .map(|s| lower(trim(s)))
        .as_deref()
    {
        Some("fill") => json!("fill"),
        Some("cache_first") => json!("cache_first"),
        Some("balanced" | "least_inflight_swrr" | "round_robin") => json!("balanced"),
        _ => Value::Null,
    };

    let mut protocols = Obj::new();
    for (k, def_mode, def_en) in [
        ("openai.responses", "native", true),
        ("openai.chat", "convert", true),
        ("openai.completions", "convert", true),
        ("anthropic.messages", "reject", false),
    ] {
        let item = prop(g("protocols"), k);
        let mode = item
            .and_then(|v| prop(Some(v), "mode"))
            .and_then(Value::as_str)
            .filter(|m| matches!(*m, "native" | "convert" | "reject"))
            .unwrap_or(def_mode);
        let en = item
            .and_then(|v| prop(Some(v), "enabled"))
            .map(|v| v != &Value::Bool(false))
            .unwrap_or(def_en)
            && mode != "reject";
        protocols.insert(k.into(), json!({ "mode": mode, "enabled": en }));
    }
    if let Some(pm) = plain_object(g("protocols")) {
        for (k, v) in pm {
            if protocols.contains_key(k) {
                continue;
            }
            let mode = prop(Some(v), "mode")
                .and_then(Value::as_str)
                .filter(|m| matches!(*m, "native" | "convert" | "reject"))
                .unwrap_or("reject");
            let en = prop(Some(v), "enabled") != Some(&Value::Bool(false)) && mode != "reject";
            protocols.insert(k.clone(), json!({ "mode": mode, "enabled": en }));
        }
    }

    let mut clients = Obj::new();
    for (k, def) in [
        ("official_codex", "allow"),
        ("openai_compatible", "allow"),
        ("claude_code", "reject"),
        ("unknown", "allow"),
    ] {
        let val = prop(g("clients"), k).and_then(Value::as_str).unwrap_or(def);
        clients.insert(
            k.into(),
            json!(if val == "allow" { "allow" } else { "reject" }),
        );
    }
    if let Some(cm) = plain_object(g("clients")) {
        for (k, v) in cm {
            if clients.contains_key(k) {
                continue;
            }
            let allow = v.as_str() == Some("allow");
            clients.insert(k.clone(), json!(if allow { "allow" } else { "reject" }));
        }
    }

    let conv = g("convert");
    let quota = crate::handlers::slots::summary::normalize_openai_quota_policy(g("quota"));
    let model_mappings = g("model_mappings")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));

    let norm_limits = |raw: Js<'_>, allowed: &[&str]| -> Option<Obj> {
        let map = plain_object(raw)?;
        let mut out = Obj::new();
        for &key in allowed {
            if let Some(val) = map.get(key).and_then(Value::as_u64) {
                out.insert(key.into(), json!(val));
            }
        }
        (!out.is_empty()).then_some(out)
    };
    let ws_limits = norm_limits(
        g("ws_limits"),
        &[
            "global_connecting",
            "proxy_connecting",
            "proxy_retries_per_second",
            "proxy_connections",
            "fallback_after_ms",
            "read_idle_ms",
            "max_age_ms",
            "idle_ttl_ms",
            "idle_limit",
        ],
    );
    let ingress_limits = norm_limits(g("ingress_limits"), &["requests", "body_mib", "images"]);

    let mut out = serde_json::Map::new();
    out.insert(
        "enabled".into(),
        Value::Bool(g("enabled") != Some(&Value::Bool(false))),
    );
    out.insert(
        "skip_session_gate".into(),
        Value::Bool(g("skip_session_gate") == Some(&Value::Bool(true))),
    );
    out.insert(
        "session_isolation_by_key".into(),
        Value::Bool(g("session_isolation_by_key") == Some(&Value::Bool(true))),
    );
    out.insert("catalog_client_version".into(), json!(catalog_ver));
    out.insert("user_agent".into(), json!(ua));
    out.insert("upstream_transport".into(), json!(transport));
    out.insert("websocket".into(), norm_toggle(g("websocket"), true));
    out.insert(
        "client_features".into(),
        norm_toggle(g("client_features"), false),
    );
    out.insert("analytics".into(), norm_toggle(g("analytics"), false));
    out.insert(
        "media".into(),
        vm2_core::routing::CodexMedia::of(raw.unwrap_or(&Value::Null)).to_json(),
    );
    out.insert(
        "workspace_privacy".into(),
        norm_toggle(g("workspace_privacy"), false),
    );
    out.insert(
        "media_prices".into(),
        vm2_core::routing::CodexMediaPrices::of(raw.unwrap_or(&Value::Null)).to_json(),
    );
    out.insert("protocols".into(), Value::Object(protocols));
    out.insert(
        "convert".into(),
        json!({
            "chat_to_codex": prop(conv, "chat_to_codex") != Some(&Value::Bool(false)),
            "completions_to_codex": prop(conv, "completions_to_codex") != Some(&Value::Bool(false)),
        }),
    );
    out.insert("clients".into(), Value::Object(clients));
    out.insert("pool".into(), json!({ "strategy": strategy }));
    out.insert("quota".into(), quota);
    out.insert("model_mappings".into(), model_mappings);
    let mut ws = ws_limits.unwrap_or_default();
    ws.insert("warm_target".into(), json!(0));
    out.insert("ws_limits".into(), Value::Object(ws));
    if let Some(ing) = ingress_limits {
        out.insert("ingress_limits".into(), Value::Object(ing));
    }
    Value::Object(out)
}

/// Merge a validated `codex` routing patch into the existing `codex` section.
pub fn merge_codex_routing(prev: Js<'_>, patch: Js<'_>) -> Value {
    let base = normalize_codex_routing(prev);
    let Some(pm) = plain_object(patch) else {
        return base;
    };
    let mut next = spread(Some(&base));
    for (k, v) in pm {
        if matches!(
            k.as_str(),
            "websocket"
                | "client_features"
                | "analytics"
                | "media"
                | "workspace_privacy"
                | "media_prices"
                | "protocols"
                | "convert"
                | "clients"
                | "pool"
                | "quota"
                | "ws_limits"
                | "ingress_limits"
        ) && plain_object(Some(v)).is_some()
        {
            let merged = merge2(base.get(k), Some(v));
            set(&mut next, k, Value::Object(merged));
        } else {
            set(&mut next, k, v.clone());
        }
    }
    normalize_codex_routing(Some(&Value::Object(next)))
}

/// account-warmup.mjs:30 `clampNum` (no rounding).
fn clamp_num(v: Js<'_>, min: f64, max: f64, fb: f64) -> f64 {
    let n = to_number(v);
    if !n.is_finite() || n <= 0.0 {
        return fb;
    }
    max.min(min.max(n))
}

/// account-warmup.mjs:45 `normalizeWarmupConfig`.
pub fn normalize_warmup(raw: Js<'_>) -> Value {
    let s_ = raw.filter(|v| is_objlike(Some(v)));
    let g = |k: &str| prop(s_, k);
    json!({
        "enabled": as_bool(g("enabled"), false),
        "target_rpm": num(clamp_num(g("target_rpm"), 1.0, 200.0, 30.0)),
        "min_hours": num(clamp_num(g("min_hours"), 1.0, 720.0, 24.0)),
        "min_requests": num(clamp_num(g("min_requests"), 1.0, 1_000_000.0, 100.0)),
        "fatal_window_hours": num(clamp_num(g("fatal_window_hours"), 1.0, 168.0, 6.0)),
        "interval_sec": num(clamp_num(g("interval_sec"), 60.0, 3600.0, 600.0)),
        "max_events": num(clamp_num(g("max_events"), 1.0, 200.0, 20.0)),
    })
}

/// crag-zombie-guard.mjs:46 `normalizeCragZombieGuardConfig`.
pub fn normalize_crag_zombie_guard(raw: Js<'_>) -> Value {
    let s_ = raw.filter(|v| is_objlike(Some(v)));
    let g = |k: &str| prop(s_, k);
    json!({
        "enabled": is_true(g("enabled")),
        "interval_sec": num(clamp_pos_int(g("interval_sec"), 60.0, 86_400.0, 600.0)),
        "zombie_threshold": num(clamp_pos_int(g("zombie_threshold"), 1.0, 10_000.0, 4.0)),
        "cooldown_sec": num(clamp_pos_int(g("cooldown_sec"), 600.0, 7.0 * 86_400.0, 3600.0)),
        "restart_on_kernel_fault": not_false(g("restart_on_kernel_fault")),
        "scan_timeout_ms": num(clamp_pos_int(g("scan_timeout_ms"), 2000.0, 30_000.0, 8000.0)),
    })
}

/// slot-engine.mjs:717 `normalizeOfficialCcInference(value)` (non-inherit).
fn official_cc_inference(v: Js<'_>) -> &'static str {
    let raw = lower(trim(&str_or(v, ""))).replace('_', "-");
    match raw.as_str() {
        "cli-hop" | "clihop" | "local-cli" => "cli-hop",
        _ => "http",
    }
}

/// official-cc-bootstrap.mjs:72 `normalizeOfficialCcConfig`.
pub fn normalize_official_cc(raw: Js<'_>) -> Value {
    let s_ = raw.filter(|v| is_objlike(Some(v)));
    let g = |k: &str| prop(s_, k);
    let timeout = to_number(g("timeout_ms"));
    let mem = lower(trim(&str_truthy_or(g("memory"), "500m")));
    let hello = slice16(trim(&str_or(g("hello_prompt"), "hello")), 200);
    let mem_ok = ["250m", "500m", "512m", "1g", "2g", "4g", "8g"].contains(&mem.as_str());
    let inf = g("inference");
    json!({
        "enabled": not_false(g("enabled")),
        "wipe": not_false(g("wipe")),
        "apply_seed": not_false(g("apply_seed")),
        "reconcile_fingerprint": not_false(g("reconcile_fingerprint")),
        "sync_telemetry": is_true(g("sync_telemetry")),
        "hello_prompt": if hello.is_empty() { "hello".to_owned() } else { hello },
        "timeout_ms": num(if timeout.is_finite() && (30_000.0..=900_000.0).contains(&timeout) { round(timeout) } else { 240_000.0 }),
        "memory": if mem_ok { mem } else { "500m".into() },
        "resident": is_true(g("resident")),
        "inference": if is_nullish(inf) || matches!(inf, Some(Value::String(x)) if x.is_empty()) { "cli-hop" } else { official_cc_inference(inf) },
    })
}

// ------------------------------------------------------------------------------ inference

/// slot-engine.mjs:399 `normalizeSessionSlots(value, 20)`.
pub fn normalize_session_slots(v: Js<'_>) -> f64 {
    if is_nullish(v) || matches!(v, Some(Value::String(x)) if x.is_empty()) {
        return 20.0;
    }
    let n = to_number(v);
    if !n.is_finite() {
        return 20.0;
    }
    20f64.min(1f64.max(round(n)))
}

/// slot-engine.mjs:386 `normalizeSessionIdleTtlSeconds(value)`.
pub fn normalize_session_idle_ttl(v: Js<'_>) -> f64 {
    match int_of(v) {
        Some(n) if (1.0..=86_400.0).contains(&n) => n,
        _ => 600.0,
    }
}

/// slot-engine.mjs:342 `normalizeModeBBuilderProfile(value)`.
pub fn normalize_mode_b_builder_profile(v: Js<'_>) -> String {
    if is_nullish(v) || matches!(v, Some(Value::String(x)) if x.is_empty()) {
        return "auto".into();
    }
    let raw = lower(trim(&to_js_string(v)));
    if ["auto", "eco", "balanced", "performance"].contains(&raw.as_str()) {
        raw
    } else {
        "auto".into()
    }
}

/// slot-engine.mjs:363 `normalizeModeBMaxBuilders(value)`.
pub fn normalize_mode_b_max_builders(v: Js<'_>) -> Value {
    if is_nullish(v) || matches!(v, Some(Value::String(x)) if x.is_empty()) {
        return Value::Null;
    }
    let n = to_number(v);
    if n.is_finite() && n.trunc() == n && (1.0..=20.0).contains(&n) {
        num(n)
    } else {
        Value::Null
    }
}

fn opt_bool(v: Js<'_>, fb: bool) -> bool {
    if is_nullish(v) || matches!(v, Some(Value::String(x)) if x.is_empty()) {
        fb
    } else {
        is_true(v)
    }
}

fn opt_ttl(v: Js<'_>, fb: f64) -> f64 {
    if is_nullish(v) || matches!(v, Some(Value::String(x)) if x.is_empty()) {
        return fb;
    }
    let n = to_number(v);
    if !n.is_finite() || n < 0.0 { fb } else { n }
}

/// slot-engine.mjs:481 `normalizeKernelDataplane(value)` (non-inherit).
fn kernel_dataplane(v: Js<'_>) -> &'static str {
    match lower(trim(&str_or(v, ""))).replace('_', "-").as_str() {
        "cc" | "cc-node" => "cc",
        "crag" | "official-cli" | "official-cc" | "claude-code" => "crag",
        _ => "wrap",
    }
}

/// slot-engine.mjs:449 `normalizeInferenceConfig(raw)`.
pub fn normalize_inference(raw: Js<'_>) -> Value {
    let g = |k: &str| prop(raw, k);
    let shm = match lower(trim(&str_or(g("shm_profile"), "")))
        .replace('-', "_")
        .as_str()
    {
        "co_located_256m" | "co_located" => "co_located_256m",
        _ => "native_multisession",
    };
    json!({
        "engine": "rust",
        "strict": is_true(g("strict")),
        "eager_start": opt_bool(g("eager_start"), true),
        "health_ttl_ms": num(opt_ttl(g("health_ttl_ms"), 2000.0)),
        "health_timeout_ms": num(opt_ttl(g("health_timeout_ms"), 800.0)),
        "kernel_down_reprobe_ms": num(10_000f64.min(round(opt_ttl(g("kernel_down_reprobe_ms"), 2500.0)))),
        "tcp_nodelay": opt_bool(g("tcp_nodelay"), true),
        "session_slots": num(normalize_session_slots(g("session_slots"))),
        "prewarm_enabled": is_true(g("prewarm_enabled")),
        "session_idle_ttl_seconds": num(normalize_session_idle_ttl(g("session_idle_ttl_seconds"))),
        "dataplane": kernel_dataplane(g("dataplane")),
        "crag_kernel_version": "v2",
        "shm_profile": shm,
        "mode_b_builder_profile": normalize_mode_b_builder_profile(g("mode_b_builder_profile")),
        "mode_b_max_builders": normalize_mode_b_max_builders(g("mode_b_max_builders")),
    })
}

/// tool-result-prune-cache.mjs:12.
pub fn normalize_prune_cache_mib(v: Js<'_>) -> Value {
    match v {
        Some(Value::Number(n))
            if n.as_f64()
                .is_some_and(|x| [16.0, 32.0, 64.0, 128.0].contains(&x)) =>
        {
            Value::Number(n.clone())
        }
        _ => num(32.0),
    }
}

// ------------------------------------------------------------------------------ gemini / anthropic merges

use vm2_core::routing::normalize as core;

/// gemini/routing-config.mjs:314 `mergeGeminiRouting(previous, patch)`.
pub fn merge_gemini_routing(prev: Js<'_>, patch: Js<'_>) -> Value {
    let p = core::normalize_gemini_routing(prev);
    let src = plain_object(patch).cloned().unwrap_or_default();
    let srcv = Value::Object(src.clone());
    let sp = |k: &str| prop(Some(&srcv), k).filter(|v| plain_object(Some(v)).is_some());
    let mut protocols = p["protocols"].as_object().cloned().unwrap_or_default();
    if let Some(sprot) = sp("protocols") {
        for key in super::validate::GEMINI_PROTOCOL_KEYS {
            if let Some(it) = prop(Some(sprot), key).filter(|v| plain_object(Some(v)).is_some()) {
                let merged = merge2(protocols.get(key), Some(it));
                set(&mut protocols, key, Value::Object(merged));
            }
        }
    }
    let mut next = spread(Some(&p));
    for (k, v) in src.iter() {
        set(&mut next, k, v.clone());
    }
    set(&mut next, "protocols", Value::Object(protocols));
    for k in ["pool", "sticky", "failover", "shm"] {
        set(&mut next, k, Value::Object(merge2(p.get(k), sp(k))));
    }
    // mergeGeminiToolDescriptionRules
    let base_tdr = core::normalize_gemini_tool_description_rules(p.get("tool_description_rules"));
    let tdr = match sp("tool_description_rules") {
        None => base_tdr,
        Some(pp) => {
            let en = prop(Some(pp), "enabled")
                .cloned()
                .unwrap_or_else(|| base_tdr["enabled"].clone());
            let rules = prop(Some(pp), "rules")
                .cloned()
                .unwrap_or_else(|| base_tdr["rules"].clone());
            core::normalize_gemini_tool_description_rules(Some(
                &json!({ "enabled": en, "rules": rules }),
            ))
        }
    };
    set(&mut next, "tool_description_rules", tdr);
    // mergeGeminiAcpOverrides
    let base_acp = core::normalize_gemini_acp_overrides(p.get("acp_overrides"));
    let acp = match sp("acp_overrides") {
        None => base_acp,
        Some(pp) => core::normalize_gemini_acp_overrides(Some(&Value::Object(merge2(
            Some(&base_acp),
            Some(pp),
        )))),
    };
    set(&mut next, "acp_overrides", acp);
    // mergeGeminiWafSanitizerConfig
    let base_waf = core::normalize_gemini_waf_sanitizer_config(p.get("waf_sanitizer"));
    let waf = match sp("waf_sanitizer") {
        None => base_waf,
        Some(pp) => {
            let mut m = base_waf.as_object().cloned().unwrap_or_default();
            for k in [
                "enabled",
                "strip_billing_headers",
                "strip_ctf_policy",
                "rewrite_agent_guidelines",
                "rewrite_codemode",
                "text_data_url_mode",
                "sanitize_tools_description",
                "custom_rules",
            ] {
                if let Some(v) = prop(Some(pp), k) {
                    set(&mut m, k, v.clone());
                }
            }
            core::normalize_gemini_waf_sanitizer_config(Some(&Value::Object(m)))
        }
    };
    set(&mut next, "waf_sanitizer", waf);
    core::normalize_gemini_routing(Some(&Value::Object(next)))
}

/// anthropic-brand-sanitizer.mjs:436 `mergeAnthropicRouting(previous, patch)`.
pub fn merge_anthropic_routing(prev: Js<'_>, patch: Js<'_>) -> Value {
    let base = core::normalize_anthropic_routing(prev);
    let Some(pm) = plain_object(patch) else {
        return base;
    };
    let mut next = spread(Some(&base));
    for (k, v) in pm.iter() {
        set(&mut next, k, v.clone());
    }
    let patch_bs_scrub = pm
        .get("brand_sanitizer")
        .and_then(|v| plain_object(Some(v)))
        .and_then(|pp| pp.get("scrub_third_party_agent_headers"))
        .and_then(Value::as_bool);
    let patch_top_scrub = pm
        .get("third_party_system_prompt_scrub")
        .and_then(Value::as_bool);
    let bs = if pm.contains_key("brand_sanitizer") || patch_top_scrub.is_some() {
        let b = core::normalize_anthropic_brand_sanitizer_config(base.get("brand_sanitizer"));
        let mut m = b.as_object().cloned().unwrap_or_default();
        if let Some(pp) = plain_object(pm.get("brand_sanitizer")) {
            for k in [
                "enabled",
                "scrub_third_party_agent_headers",
                "replacement_mode",
                "clean_competitor_brands",
                "clean_open_source_models",
                "sanitize_tools_description",
                "custom_rules",
            ] {
                if let Some(v) = pp.get(k) {
                    set(&mut m, k, v.clone());
                }
            }
        }
        if let (Some(top), None) = (patch_top_scrub, patch_bs_scrub) {
            set(&mut m, "scrub_third_party_agent_headers", Value::Bool(top));
        }
        core::normalize_anthropic_brand_sanitizer_config(Some(&Value::Object(m)))
    } else {
        base.get("brand_sanitizer").cloned().unwrap_or(Value::Null)
    };
    if let (None, Some(scrub)) = (patch_top_scrub, patch_bs_scrub) {
        set(
            &mut next,
            "third_party_system_prompt_scrub",
            Value::Bool(scrub),
        );
    }
    set(&mut next, "brand_sanitizer", bs);
    let tsp = if pm.contains_key("thinking_signature_pool") {
        let base_pool =
            core::normalize_anthropic_thinking_signature_pool(base.get("thinking_signature_pool"));
        match plain_object(pm.get("thinking_signature_pool")) {
            None => base_pool,
            Some(pp) => {
                let mut m = base_pool.as_object().cloned().unwrap_or_default();
                for k in [
                    "enabled",
                    "mode",
                    "zero_inject_only",
                    "signatures",
                    "account_ids",
                ] {
                    if let Some(v) = pp.get(k) {
                        set(&mut m, k, v.clone());
                    }
                }
                core::normalize_anthropic_thinking_signature_pool(Some(&Value::Object(m)))
            }
        }
    } else {
        base.get("thinking_signature_pool")
            .cloned()
            .unwrap_or_else(|| core::normalize_anthropic_thinking_signature_pool(None))
    };
    set(&mut next, "thinking_signature_pool", tsp);
    core::normalize_anthropic_routing(Some(&Value::Object(next)))
}

// ------------------------------------------------------------------------------ health probe

fn model_key(platform: &str, raw: &str) -> String {
    // canonicalHealthModelKey: dedup key only (output keeps the ids as given). Model-policy alias
    // resolution is approximated lexically (DIFFERENCES.md P5-R4).
    let bare = raw.rsplit('/').find(|s| !s.is_empty()).unwrap_or(raw);
    let mut k = lower(bare);
    if platform == "anthropic" {
        while k.ends_with("[1m]") {
            k.truncate(k.len() - 4);
        }
        if k.starts_with("claude-") {
            let b: Vec<char> = k.chars().collect();
            let mut out = String::new();
            for (i, c) in b.iter().enumerate() {
                if *c == '.'
                    && i > 0
                    && b[i - 1].is_ascii_digit()
                    && b.get(i + 1).is_some_and(char::is_ascii_digit)
                {
                    out.push('-');
                } else {
                    out.push(*c);
                }
            }
            k = out;
        }
    }
    k
}

/// health-probe.mjs:233 `normalizeModelList(input, platform)`.
fn model_list(input: Js<'_>, platform: Option<&str>) -> Vec<String> {
    let items: Vec<String> = match input {
        Some(Value::String(s)) => s.split([',', '，', '\n']).map(str::to_owned).collect(),
        Some(Value::Array(a)) => a.iter().map(|v| to_js_string_or_empty(Some(v))).collect(),
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for raw in items {
        let id = slice16(trim(&raw), 120);
        if id.is_empty() {
            continue;
        }
        let key = match platform {
            Some(p) => model_key(p, &id),
            None => lower(&id).split('[').next().unwrap_or("").trim().to_owned(),
        };
        if key.is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(id);
    }
    out
}

fn platform_models(src: Js<'_>, fallback: &[String], platform: &str) -> Vec<String> {
    if let Some(m) = plain_object(src) {
        if m.contains_key("models") {
            return model_list(m.get("models"), Some(platform));
        }
        if let Some(Value::String(x)) = m.get("model") {
            if !trim(x).is_empty() {
                return model_list(Some(&json!([x])), Some(platform));
            }
        }
    }
    model_list(Some(&json!(fallback)), Some(platform))
}

fn vm_ids(input: Js<'_>) -> Vec<String> {
    let Some(Value::Array(a)) = input else {
        return Vec::new();
    };
    uniq(
        a.iter()
            .map(|v| trim(&to_js_string_or_empty(Some(v))).to_owned())
            .filter(|id| is_valid_vm_id(id))
            .collect(),
    )
}

const PROBE_PROMPTS: [&str; 15] = [
    "hi", "hello", "ping", "pong", "test", "ok", "check", "alive", "ready", "status", "health",
    "健康", "你好", "测试", "在吗",
];

fn prompt_list(input: Js<'_>) -> Vec<String> {
    let fallback: Vec<String> = PROBE_PROMPTS.iter().map(|s| s.to_string()).collect();
    let srcv: Vec<String> = match input {
        Some(Value::Array(a)) => a.iter().map(|v| to_js_string_or_empty(Some(v))).collect(),
        _ => fallback.clone(),
    };
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for raw in srcv {
        let t = lower(trim(&raw));
        if t.is_empty() || seen.contains(&t) {
            continue;
        }
        seen.push(t);
        out.push(trim(&raw).to_owned());
    }
    if out.is_empty() { fallback } else { out }
}

fn text_or(v: Js<'_>, fb: &str, n: usize) -> String {
    let t = slice16(trim(&str_or(v, fb)), n);
    if t.is_empty() { fb.to_owned() } else { t }
}

/// GET, PUT and capacity receipts share these projections. They must never be
/// merged into the persisted patch as that would pin omitted settings.
pub(super) fn fill_effective_settings(data: &mut Value, routing: &Value, ceiling: f64) {
    use vm2_slot::{json_bridge::from_serde, kernel_config};
    let anthropic = vm2_schedcfg::pools::anthropic_quota_policy(routing, None);
    for field in [
        "exhaustion_guard",
        "exhaustion_guard_new_session",
        "exhaustion_guard_stop",
    ] {
        data["quota"][field] = anthropic["quota"][field].clone();
    }
    let codex = vm2_schedcfg::pools::codex_quota(routing);
    let defaults = scheduler_proto::CodexQuotaPolicy::default();
    data["codex"]["quota"]["daily_session_limit"] = codex
        .get("daily_session_limit")
        .cloned()
        .unwrap_or_else(|| json!(defaults.daily_session_limit));
    data["codex"]["quota"]["daily_image_limit"] = codex
        .get("daily_image_limit")
        .cloned()
        .unwrap_or_else(|| json!(defaults.daily_image_limit));
    data["codex"]["quota"]["new_session_ratio"] = codex
        .get("new_session_ratio")
        .cloned()
        .unwrap_or_else(|| json!(defaults.new_session_ratio));
    data["gemini"]["default_google_search"] =
        json!(gateway_platform::gemini_native::resolve_gemini_default_google_search(routing));
    for (block, field) in [
        ("failover", "account_auto_stop"),
        ("failover", "refusal_account_cooldown"),
        ("concurrency", "small_pool_key_cap"),
    ] {
        data[block][field] = json!(routing[block][field] == true);
    }
    data["failover"]["max_request_mib"] =
        num(vm2_core::config::inbound_body_limit(Some(routing), ceiling) / (1024. * 1024.));
    let kernel = from_serde(routing);
    data["inference"]["prewarm_enabled"] = json!(kernel_config::prewarm_enabled(&kernel));
    let ant_sig_cfg =
        gateway_sanitize::anthropic::AnthropicSanitizerConfig::from_routing_json(routing);
    data["anthropic"] =
        vm2_core::routing::normalize::normalize_anthropic_routing(routing.get("anthropic"));
    let mut tsp_proj = serde_json::Map::new();
    tsp_proj.insert(
        "enabled".to_owned(),
        Value::Bool(ant_sig_cfg.thinking_signature_pool.enabled),
    );
    if ant_sig_cfg.thinking_signature_pool.mode
        == gateway_sanitize::anthropic::ThinkingSignaturePoolMode::Compat
    {
        tsp_proj.insert("mode".to_owned(), Value::String("compat".to_owned()));
    }
    if ant_sig_cfg.thinking_signature_pool.zero_inject_only {
        tsp_proj.insert("zero_inject_only".to_owned(), Value::Bool(true));
    }
    tsp_proj.insert(
        "signatures".to_owned(),
        json!(ant_sig_cfg.thinking_signature_pool.signatures.as_ref()),
    );
    tsp_proj.insert(
        "account_ids".to_owned(),
        json!(ant_sig_cfg.thinking_signature_pool.account_ids.as_ref()),
    );
    data["anthropic"]["thinking_signature_pool"] = Value::Object(tsp_proj);
    let compat = &mut data["compatibility"];
    compat["home_path_unify"] =
        json!(gateway_sanitize::home_path_unify::home_path_unify_from_routing(routing));
    compat["preserve_thinking_signatures"] = json!(ant_sig_cfg.preserve_thinking_signatures);
    compat["preserve_thinking_signatures_on_switch"] =
        json!(ant_sig_cfg.preserve_thinking_signatures_on_switch);
    compat["cc_entrypoint"] = json!(kernel_config::cc_entrypoint_from_routing(&kernel));
    let admission = vm2_admission::AdmissionRouting::from_routing(routing);
    compat["claude_client_policy"] = json!(admission.policy.as_str());
    compat["claude_code_only"] = json!(admission.restricts_clients());
    compat["detect_proxied_official_cc"] = json!(
        gateway_proto::detect_proxied_official_cc_from_routing(routing)
    );
    compat["official_cc_passthrough"] =
        json!(gateway_proto::official_cc_passthrough_from_routing(routing));
    for client in &vm2_admission::blocked::BLOCKABLE_CLIENTS {
        compat["blocked_clients"][client.id] = json!(admission.blocked_clients.contains(&client));
    }
    compat["client_version_gate"] = vm2_admission::client_version_gate_from_routing(Some(routing));
}

pub fn min_max_tokens(raw: Option<&Value>) -> Value {
    let raw = raw.unwrap_or(&Value::Null);
    let mode = match raw
        .get("mode")
        .or_else(|| raw.get("tier"))
        .and_then(Value::as_str)
    {
        Some("preserve" | "不改" | "unchanged" | "no_raise") => "preserve",
        Some("floor" | "default" | "raise") => "floor",
        _ if raw["no_raise"] == true || raw["raise"] == false => "preserve",
        _ => "floor",
    };
    let value = raw
        .get("value")
        .unwrap_or(raw)
        .as_f64()
        .map(f64::round)
        .filter(|n| *n >= 1.)
        .unwrap_or(128.)
        .min(4096.) as u64;
    json!({"enabled":raw!=false && raw["enabled"]!=false,"value":value,"mode":mode})
}

pub fn merge_min_max_tokens(previous: Option<&Value>, patch: &Value) -> Result<Value, String> {
    let mut result = min_max_tokens(previous);
    for (key, value) in patch
        .as_object()
        .ok_or("compatibility.min_max_tokens 必须是对象")?
    {
        let valid = match key.as_str() {
            "enabled" => value.is_boolean(),
            "value" => value
                .as_f64()
                .is_some_and(|n| n.fract() == 0. && (1.0..=4096.0).contains(&n)),
            "mode" => matches!(value.as_str(), Some("floor" | "preserve")),
            _ => false,
        };
        if !valid {
            return Err(format!("compatibility.min_max_tokens.{key} 无效"));
        }
        result[key] = value.clone();
    }
    Ok(result)
}

/// Shared by panel saves, migration and the Google AI Plan endpoint. Hold only
/// across synchronous file operations, never while awaiting hot-apply hooks.
pub static ROUTING_FILE_WRITE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Only a missing file permits bootstrapping from memory. Overwriting an unreadable
/// document would silently discard settings owned by the other writer.
pub fn read_routing_for_update(path: &std::path::Path) -> std::io::Result<Option<Value>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    match serde_json::from_slice(&bytes) {
        Ok(doc @ Value::Object(_)) => Ok(Some(doc)),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid routing.json",
        )),
    }
}

/// The normalized panel view also feeds responses, logs and Gemini hosts. Keep
/// gateway-only settings out of it; restore them only for disk and receipt comparison.
pub(super) fn with_gateway_gemini(doc: &Value, raw: &Value) -> Value {
    let mut full = doc.clone();
    let gemini = &raw["gemini"];
    for key in [
        "official_forward",
        "acp_policy",
        "target_protocol_capabilities",
        "protocol_capabilities",
        "capabilities",
        "acp_admission_v1",
        "acp_custom_agent_v1",
    ] {
        if let Some(value) = gemini.get(key) {
            full["gemini"][key] = value.clone();
        }
    }
    if let Some(value) = gemini["acp_overrides"].get("acp_admission_v1") {
        full["gemini"]["acp_overrides"]["acp_admission_v1"] = value.clone();
    }
    full
}

pub(super) fn persist_panel_routing(path: &std::path::Path, doc: &Value) -> std::io::Result<()> {
    let _guard = ROUTING_FILE_WRITE_LOCK.lock();
    let current = read_routing_for_update(path)?;
    let full = with_gateway_gemini(doc, current.as_ref().unwrap_or(&Value::Null));
    let text = vm2_core::routing::serialize_routing(&full);
    vm2_core::routing::atomic_write(path, text.as_bytes(), 0o600)
}

/// Only the owner of routing.json writes the migration. Preserve the original
/// sections before any panel allow-list can discard rollback-only keys.
pub fn load_vendor_routing(path: &std::path::Path) -> Result<Value, String> {
    let _guard = ROUTING_FILE_WRITE_LOCK.lock();
    let mut doc: Value = serde_json::from_slice(&std::fs::read(path).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let mut changed = vm2_core::routing::vendors::migrate(&mut doc)?;
    // Persist the compatibility sentinel on upgrade. A later rollback to a reload-only
    // controller must not restore the retired shared pool or its implicit default.
    if (doc["codex"].is_null() || doc["codex"].is_object())
        && (doc["codex"]["ws_limits"].is_null() || doc["codex"]["ws_limits"].is_object())
        && doc["codex"]["ws_limits"]["warm_target"] != 0
    {
        doc["codex"]["ws_limits"]["warm_target"] = json!(0);
        changed = true;
    }
    let limits = min_max_tokens(doc.pointer("/compatibility/min_max_tokens"));
    if doc["compatibility"]["min_max_tokens"] != limits {
        if !doc["compatibility"].is_null() && !doc["compatibility"].is_object() {
            return Err("invalid compatibility".into());
        }
        doc["compatibility"]["min_max_tokens"] = limits;
        changed = true;
    }
    if doc["compatibility"]
        .get("home_path_unify")
        .is_none_or(Value::is_null)
    {
        if !doc["compatibility"].is_null() && !doc["compatibility"].is_object() {
            return Err("invalid compatibility".into());
        }
        doc["compatibility"]["home_path_unify"] = Value::Bool(true);
        changed = true;
    }
    let hp = normalize_health_probe(doc.get("health_probe"));
    if !doc["health_probe"].is_object() {
        doc["health_probe"] = json!({});
    }
    for name in vm2_core::routing::vendors::NAMES {
        if doc["health_probe"][name].get("cache_default").is_none()
            || (name == "google" && doc["health_probe"][name].get("fail_closed").is_some())
        {
            doc["health_probe"][name] = hp[name].clone();
            changed = true;
        }
    }
    let mut normalized = doc.clone();
    vm2_core::routing::normalize_routing(&mut normalized)?;
    if changed {
        vm2_core::routing::persist_routing(path, &doc).map_err(|e| e.to_string())?;
    }
    vm2_core::routing::vendors::preserve_legacy(&doc, &mut normalized);
    Ok(normalized)
}

/// health-probe.mjs:405 `normalizeHealthProbeConfig(raw)`.
fn normalize_legacy_health_probe(raw: Js<'_>) -> Value {
    let src = raw.filter(|v| is_objlike(Some(v)));
    let g = |k: &str| prop(src, k);
    let objp = |v: Js<'_>| v.is_some_and(|x| !x.is_null() && is_objlike(Some(x)));
    let real = g("real").filter(|v| is_objlike(Some(v)));
    let gem = g("gemini").filter(|v| is_objlike(Some(v)));
    let matc = g("match").filter(|v| is_objlike(Some(v)));
    let blk = g("block").filter(|v| is_objlike(Some(v)));
    let explicit = objp(g("anthropic"))
        || objp(g("openai"))
        || objp(g("google"))
        || objp(g("cache_default"))
        || plain_object(src).is_some_and(|m| m.contains_key("realtime_probe"));
    let legacy_enabled = as_bool(g("enabled"), false);
    let legacy_interval = clamp_pos_int(g("interval_sec"), 30.0, 86_400.0, 600.0);
    let legacy_ttl = clamp_pos_int(
        coalesce(g("cache_ttl_sec"), g("max_stale_sec")),
        30.0,
        172_800.0,
        900f64.max(legacy_interval),
    );
    let legacy_all_slots = as_bool(g("probe_all_slots"), false);
    let legacy_prompt = text_or(prop(real, "prompt"), "hello", 200);
    let legacy_max_tokens = clamp_pos_int(prop(real, "max_tokens"), 1.0, 128_000.0, 64.0);
    let legacy_timeout = clamp_pos_int(prop(real, "timeout_ms"), 10_000.0, 180_000.0, 60_000.0);
    let legacy_mode =
        if lower(&str_truthy_or(prop(real, "outbound_mode"), "official")) == "unofficial" {
            "unofficial"
        } else {
            "official"
        };
    let legacy_vm_ids = vm_ids(prop(real, "vm_ids"));
    let legacy_anth_model = {
        let t = trim(&str_truthy_or(prop(real, "model"), "claude-haiku-4-5")).to_owned();
        if t.is_empty() {
            "claude-haiku-4-5".to_owned()
        } else {
            t
        }
    };
    let legacy_openai_model = slice16(
        trim(&to_js_string_or_empty(prop(real, "openai_model"))),
        120,
    );
    let legacy_gem_interval = clamp_pos_int(prop(gem, "interval_sec"), 60.0, 86_400.0, 3600.0);
    let legacy_gem_ttl = clamp_pos_int(
        prop(gem, "cache_ttl_sec"),
        60.0,
        172_800.0,
        5400f64.max(legacy_gem_interval),
    );
    let legacy_gem_models = if plain_object(gem).is_some_and(|m| m.contains_key("models")) {
        model_list(prop(gem, "models"), Some("google"))
    } else if truthy(prop(gem, "model")) && !trim(&to_js_string(prop(gem, "model"))).is_empty() {
        model_list(
            Some(&json!([prop(gem, "model").cloned().unwrap_or(Value::Null)])),
            Some("google"),
        )
    } else {
        Vec::new()
    };
    // --- anthropic
    let a = g("anthropic").filter(|v| objp(Some(v)));
    let a_int = clamp_pos_int(
        prop(a, "interval_sec"),
        30.0,
        86_400.0,
        if explicit { 600.0 } else { legacy_interval },
    );
    let a_ttl_fb = (if explicit { 900.0 } else { legacy_ttl }).max(a_int);
    let a_ttl = clamp_pos_int(
        prop(a, "cache_ttl_sec"),
        30.0,
        172_800.0,
        if explicit { a_ttl_fb } else { legacy_ttl },
    );
    let a_mode = lower(&str_truthy_or(prop(a, "outbound_mode"), legacy_mode));
    let a_models = platform_models(
        a,
        &if explicit {
            vec!["claude-haiku-4-5".to_owned()]
        } else {
            vec![legacy_anth_model]
        },
        "anthropic",
    );
    let a_vm = if plain_object(a).is_some_and(|m| m.contains_key("vm_ids")) {
        vm_ids(prop(a, "vm_ids"))
    } else {
        legacy_vm_ids.clone()
    };
    let anthropic = json!({
        "enabled": if a.is_some() { as_bool(prop(a, "enabled"), false) } else if explicit { false } else { legacy_enabled },
        "interval_sec": num(a_int),
        "cache_ttl_sec": num(a_ttl),
        "all_models": as_bool(prop(a, "all_models"), false),
        "models": a_models,
        "probe_all_slots": as_bool(prop(a, "probe_all_slots"), if explicit { false } else { legacy_all_slots }),
        "prompt": text_or(coalesce(prop(a, "prompt"), Some(&json!(legacy_prompt))), "hello", 200),
        "max_tokens": num(clamp_pos_int(prop(a, "max_tokens"), 1.0, 128_000.0, legacy_max_tokens)),
        "timeout_ms": num(clamp_pos_int(prop(a, "timeout_ms"), 10_000.0, 180_000.0, legacy_timeout)),
        "outbound_mode": if a_mode == "unofficial" { "unofficial" } else { "official" },
        "vm_ids": a_vm,
    });
    // --- openai
    let o = g("openai").filter(|v| objp(Some(v)));
    let o_models = platform_models(
        o,
        &if explicit || legacy_openai_model.is_empty() {
            Vec::new()
        } else {
            vec![legacy_openai_model.clone()]
        },
        "openai",
    );
    let o_int = clamp_pos_int(
        prop(o, "interval_sec"),
        30.0,
        86_400.0,
        if explicit { 600.0 } else { legacy_interval },
    );
    let o_ttl_fb = (if explicit { 900.0 } else { legacy_ttl }).max(o_int);
    let o_ttl = clamp_pos_int(
        prop(o, "cache_ttl_sec"),
        30.0,
        172_800.0,
        if explicit { o_ttl_fb } else { legacy_ttl },
    );
    let o_vm = if plain_object(o).is_some_and(|m| m.contains_key("vm_ids")) {
        vm_ids(prop(o, "vm_ids"))
    } else {
        legacy_vm_ids.clone()
    };
    let openai = json!({
        "enabled": if o.is_some() { as_bool(prop(o, "enabled"), false) } else if explicit { false } else { legacy_enabled && !o_models.is_empty() },
        "interval_sec": num(o_int),
        "cache_ttl_sec": num(o_ttl),
        "all_models": as_bool(prop(o, "all_models"), false),
        "models": o_models,
        "probe_all_slots": as_bool(prop(o, "probe_all_slots"), if explicit { false } else { legacy_all_slots }),
        "prompt": text_or(coalesce(prop(o, "prompt"), Some(&json!(legacy_prompt))), "hello", 200),
        "max_tokens": num(clamp_pos_int(prop(o, "max_tokens"), 1.0, 128_000.0, legacy_max_tokens)),
        "timeout_ms": num(clamp_pos_int(prop(o, "timeout_ms"), 10_000.0, 180_000.0, legacy_timeout)),
        "vm_ids": o_vm,
    });
    // --- google
    let gg = g("google").filter(|v| objp(Some(v)));
    let g_int = clamp_pos_int(
        prop(gg, "interval_sec"),
        60.0,
        86_400.0,
        if explicit {
            3600.0
        } else {
            legacy_gem_interval
        },
    );
    let g_ttl = clamp_pos_int(
        prop(gg, "cache_ttl_sec"),
        60.0,
        172_800.0,
        if explicit {
            5400f64.max(g_int)
        } else {
            legacy_gem_ttl
        },
    );
    let g_models = platform_models(
        gg,
        &if explicit {
            Vec::new()
        } else {
            legacy_gem_models
        },
        "google",
    );
    let google = json!({
        "enabled": if gg.is_some() { as_bool(prop(gg, "enabled"), false) } else if explicit { false } else { legacy_enabled && as_bool(prop(gem, "enabled"), true) },
        "interval_sec": num(g_int),
        "cache_ttl_sec": num(g_ttl),
        "all_models": as_bool(coalesce(prop(gg, "all_models"), prop(gem, "all_models")), false),
        "models": g_models,
        "prompt": text_or(coalesce(prop(gg, "prompt"), prop(gem, "prompt")), "hello", 200),
        "timeout_ms": num(clamp_pos_int(coalesce(prop(gg, "timeout_ms"), prop(gem, "timeout_ms")), 10_000.0, 180_000.0, 60_000.0)),
    });
    // --- cache_default
    let cd = g("cache_default").filter(|v| is_objlike(Some(v)));
    let usage = prop(cd, "usage").filter(|v| is_objlike(Some(v)));
    let mf = prop(cd, "model_fallback").filter(|v| is_objlike(Some(v)));
    let cache_default = json!({
        "enabled": as_bool(prop(cd, "enabled"), false),
        "text": text_or(prop(cd, "text"), "ok", 200),
        "pong_text": text_or(prop(cd, "pong_text"), "pong", 200),
        "prefer_live_snapshot": as_bool(prop(cd, "prefer_live_snapshot"), true),
        "usage": {
            "input_tokens": num(clamp_pos_int(prop(usage, "input_tokens"), 0.0, 100_000.0, 8.0)),
            "output_tokens": num(clamp_pos_int(prop(usage, "output_tokens"), 0.0, 100_000.0, 2.0)),
        },
        "model_fallback": {
            "anthropic": text_or(prop(mf, "anthropic"), "claude-haiku-4-5-20251001", 120),
            "openai": text_or(prop(mf, "openai"), "gpt-5.4", 120),
            "google": text_or(prop(mf, "google"), "gemini-2.5-flash", 120),
        },
    });
    let any = is_true(anthropic.get("enabled"))
        || is_true(openai.get("enabled"))
        || is_true(google.get("enabled"));
    let top_ttl = anthropic["cache_ttl_sec"].clone();
    let a_models_v = anthropic["models"].as_array().cloned().unwrap_or_default();
    let o_models_v = openai["models"].as_array().cloned().unwrap_or_default();
    let g_models_v = google["models"].as_array().cloned().unwrap_or_default();
    json!({
        "enabled": any || is_true(cache_default.get("enabled")),
        "realtime_probe": as_bool(g("realtime_probe"), true),
        "interval_sec": anthropic["interval_sec"].clone(),
        "cache_ttl_sec": top_ttl.clone(),
        "max_stale_sec": top_ttl,
        "cache_models": model_list(g("cache_models"), None),
        "cache_model": slice16(trim(&to_js_string_or_empty(g("cache_model"))), 120),
        "intercept_unofficial": as_bool(g("intercept_unofficial"), true),
        "intercept_warmup": as_bool(g("intercept_warmup"), true),
        "fail_closed": as_bool(g("fail_closed"), true),
        "run_on_start": as_bool(g("run_on_start"), true),
        "probe_all_slots": anthropic["probe_all_slots"].clone(),
        "concurrency": 1,
        "cache_default": cache_default,
        "anthropic": anthropic.clone(),
        "openai": openai.clone(),
        "google": google.clone(),
        "real": {
            "model": a_models_v.first().cloned().unwrap_or_else(|| json!("claude-haiku-4-5")),
            "prompt": anthropic["prompt"].clone(),
            "max_tokens": anthropic["max_tokens"].clone(),
            "timeout_ms": anthropic["timeout_ms"].clone(),
            "outbound_mode": anthropic["outbound_mode"].clone(),
            "vm_ids": anthropic["vm_ids"].clone(),
            "openai_model": o_models_v.first().cloned().unwrap_or_else(|| json!("")),
        },
        "gemini": {
            "enabled": google["enabled"].clone(),
            "interval_sec": google["interval_sec"].clone(),
            "cache_ttl_sec": google["cache_ttl_sec"].clone(),
            "all_models": google["all_models"].clone(),
            "models": g_models_v.clone(),
            "model": g_models_v.first().cloned().unwrap_or_else(|| json!("")),
            "prompt": google["prompt"].clone(),
            "timeout_ms": google["timeout_ms"].clone(),
        },
        "match": {
            "max_tokens": num(clamp_pos_int(prop(matc, "max_tokens"), 1.0, 4096.0, 1024.0)),
            "max_prompt_chars": num(clamp_pos_int(prop(matc, "max_prompt_chars"), 1.0, 512.0, 80.0)),
            "prompts": prompt_list(prop(matc, "prompts")),
            "instructional_probes": as_bool(prop(matc, "instructional_probes"), true),
            "require_no_system": as_bool(prop(matc, "require_no_system"), true),
            "require_no_tools": as_bool(prop(matc, "require_no_tools"), true),
            "require_single_user": as_bool(prop(matc, "require_single_user"), true),
            "skip_official": as_bool(prop(matc, "skip_official"), true),
            "allow_missing_max_tokens": as_bool(prop(matc, "allow_missing_max_tokens"), true),
            "sub2api_account_test": as_bool(prop(matc, "sub2api_account_test"), true),
            "ua_regex": slice16(trim(&to_js_string_or_empty(prop(matc, "ua_regex"))), 200),
        },
        "block": {
            "enabled": as_bool(prop(blk, "enabled"), false),
            "block_arithmetic": as_bool(prop(blk, "block_arithmetic"), true),
            "block_tiny_max_tokens": as_bool(prop(blk, "block_tiny_max_tokens"), true),
            "tiny_max_tokens_threshold": num(clamp_pos_int(prop(blk, "tiny_max_tokens_threshold"), 1.0, 64.0, 8.0)),
            "tiny_max_prompt_chars": num(clamp_pos_int(prop(blk, "tiny_max_prompt_chars"), 1.0, 512.0, 64.0)),
            "block_standard_probes": as_bool(prop(blk, "block_standard_probes"), false),
            "skip_official": as_bool(prop(blk, "skip_official"), false),
            "status_code": num(clamp_pos_int(prop(blk, "status_code"), 400.0, 499.0, 403.0)),
            "message": text_or(prop(blk, "message"), "Probe requests are not allowed on this endpoint.", 300),
        },
    })
}

use vm2_core::routing::vendors::PROBE_FIELDS;

/// Resolve legacy defaults once, then keep all subsequent merges local to one platform.
pub fn normalize_health_probe(raw: Js<'_>) -> Value {
    let mut probes = normalize_legacy_health_probe(raw);
    for name in vm2_core::routing::vendors::NAMES {
        let local = raw.and_then(|v| v.get(name));
        for &key in PROBE_FIELDS {
            if (name == "openai" && key == "intercept_warmup")
                || (name == "google" && key == "fail_closed")
            {
                continue;
            }
            let mut value = probes[key].clone();
            if key == "cache_default" {
                value["model_fallback"] = value["model_fallback"][name].clone();
            }
            if let Some(override_value) = local.and_then(|v| v.get(key)) {
                merge_probe_fields(&mut value, override_value);
            }
            probes[name][key] = value;
        }
    }
    probes
}

fn merge_probe_fields(target: &mut Value, patch: &Value) {
    if let (Some(fields), true) = (patch.as_object(), target.is_object()) {
        for (key, value) in fields {
            merge_probe_fields(&mut target[key], value);
        }
    } else {
        *target = patch.clone();
    }
}

fn validate_probe_patch(base: &Value, patch: &Value, path: &str) -> Result<(), String> {
    let fields = patch
        .as_object()
        .ok_or_else(|| format!("{path} must be an object"))?;
    for (key, value) in fields {
        let field = format!("{path}.{key}");
        let Some(previous) = base.get(key) else {
            return Err(format!("unknown {field}"));
        };
        let valid = match previous {
            Value::Bool(_) => value.is_boolean(),
            Value::String(_) => value.as_str().is_some_and(|s| match key.as_str() {
                "model_fallback" => !s.trim().is_empty() && s.chars().count() <= 120,
                "cache_model" => s.chars().count() <= 120,
                "text" | "pong_text" => !s.trim().is_empty() && s.chars().count() <= 200,
                "message" => !s.trim().is_empty() && s.chars().count() <= 300,
                "ua_regex" => s.chars().count() <= 200 && regex::Regex::new(s).is_ok(),
                _ => true,
            }),
            Value::Array(_) => value.as_array().is_some_and(|items| {
                (key != "prompts" || !items.is_empty())
                    && items.iter().all(|item| {
                        item.as_str().is_some_and(|s| {
                            !s.trim().is_empty()
                                && (key != "cache_models" || s.chars().count() <= 120)
                        })
                    })
            }),
            Value::Number(_) => value.as_f64().is_some_and(|n| {
                n.fract() == 0.0
                    && match key.as_str() {
                        "interval_sec" => {
                            let min = if path.starts_with("health_probe.google") {
                                60.0
                            } else {
                                30.0
                            };
                            (min..=86_400.0).contains(&n)
                        }
                        "cache_ttl_sec" => {
                            let min = if path.starts_with("health_probe.google") {
                                60.0
                            } else {
                                30.0
                            };
                            (min..=172_800.0).contains(&n)
                        }
                        "max_tokens" if path.ends_with(".match") => (1.0..=4096.0).contains(&n),
                        "max_prompt_chars" => (1.0..=512.0).contains(&n),
                        "tiny_max_tokens_threshold" => (1.0..=64.0).contains(&n),
                        "tiny_max_prompt_chars" => (1.0..=512.0).contains(&n),
                        "status_code" => (400.0..=499.0).contains(&n),
                        "input_tokens" | "output_tokens" => (0.0..=100000.0).contains(&n),
                        _ => true,
                    }
            }),
            Value::Object(_) => {
                validate_probe_patch(previous, value, &field)?;
                true
            }
            Value::Null => false,
        };
        if !valid {
            return Err(format!("invalid {field}"));
        }
    }
    Ok(())
}

pub fn merge_health_probe(patch: &Value, previous: Js<'_>) -> Result<Value, String> {
    let mut next = normalize_health_probe(previous);
    for (name, fields) in patch.as_object().ok_or("invalid health_probe")? {
        if !vm2_core::routing::vendors::NAMES.contains(&name.as_str()) {
            return Err(format!(
                "health_probe.{name} 已迁移，请使用 health_probe.<vendor>.{name}"
            ));
        }
        validate_probe_patch(&next[name], fields, &format!("health_probe.{name}"))?;
        merge_probe_fields(&mut next[name], fields);
    }
    Ok(normalize_health_probe(Some(&next)))
}

// ------------------------------------------------------------------------------ notify

fn notify_clamp_int(v: Js<'_>, min: f64, max: f64, fb: f64) -> f64 {
    if is_nullish(v) || is_bool(v) || matches!(v, Some(Value::String(x)) if trim(x).is_empty()) {
        return fb;
    }
    let n = to_number(v);
    if !n.is_finite() {
        return fb;
    }
    max.min(min.max(round(n)))
}

fn notify_clamp_float(v: Js<'_>, min: f64, max: f64, fb: f64) -> f64 {
    if is_nullish(v) || is_bool(v) || matches!(v, Some(Value::String(x)) if trim(x).is_empty()) {
        return fb;
    }
    let n = to_number(v);
    if !n.is_finite() {
        return fb;
    }
    max.min(min.max(round(n * 100.0) / 100.0))
}

fn norm_enum(v: Js<'_>, allowed: &[&str], fb: &str) -> String {
    let x = lower(trim(&str_or(v, "")));
    if allowed.contains(&x.as_str()) {
        x
    } else {
        fb.to_owned()
    }
}

fn norm_clock(v: Js<'_>, fb: &str) -> String {
    let x = trim(&to_js_string_or_empty(v)).to_owned();
    let b = x.as_bytes();
    if b.len() == 5 && b[2] == b':' && [0, 1, 3, 4].iter().all(|i| b[*i].is_ascii_digit()) {
        x
    } else {
        fb.to_owned()
    }
}

fn norm_emails(input: Js<'_>) -> Vec<String> {
    let raw: Vec<String> = match input {
        Some(Value::Array(a)) => a.iter().map(|v| to_js_string_or_empty(Some(v))).collect(),
        other => to_js_string_or_empty(other)
            .split(|c: char| c == ',' || c == ';' || vm2_core::jscompat_local::is_js_space(c))
            .map(str::to_owned)
            .collect(),
    };
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for item in raw {
        let e = trim(&item).to_owned();
        if e.is_empty() || !e.contains('@') || seen.contains(&lower(&e)) {
            continue;
        }
        seen.push(lower(&e));
        out.push(slice16(&e, 200));
    }
    out
}

fn report_spec(raw: Js<'_>, cron: &str) -> Value {
    let s_ = raw.filter(|v| is_objlike(Some(v)));
    let c = slice16(trim(&str_truthy_or(prop(s_, "cron"), cron)), 64);
    json!({
        "enabled": as_bool(prop(s_, "enabled"), true),
        "cron": if c.is_empty() { cron.to_owned() } else { c },
        "skip_if_unchanged": as_bool(prop(s_, "skip_if_unchanged"), false),
    })
}

const NOTIFY_EVENTS: [(&str, bool); 24] = [
    ("pool_empty", true),
    ("pool_low", true),
    ("pool_recovered", true),
    ("digest", true),
    ("revoked", true),
    ("invalid", true),
    ("account_down", false),
    ("account_up", false),
    ("account_quota_5h", false),
    ("account_quota_7d", false),
    ("account_quota_5h_recovered", false),
    ("account_quota_7d_recovered", false),
    ("pool_quota_5h", true),
    ("pool_quota_7d", true),
    ("pool_quota_5h_recovered", true),
    ("pool_quota_7d_recovered", true),
    ("vm_down", true),
    ("anthropic_400_burst", true),
    ("account_upstream_error_burst", false),
    ("platform_error_spike", true),
    ("server_resource_high", true),
    ("subscription_expiring", true),
    ("api_key_expiring", true),
    ("crag_license_expiring", true),
];

/// Optional per-route Telegram target override.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TelegramRouteTarget {
    pub chat_id: String,
    #[serde(default)]
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_token: Option<String>,
}

/// Optional multi-route Telegram overrides (`ops_alert`, `ops_summary`, `supplier_notice`).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TelegramRoutes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ops_alert: Option<TelegramRouteTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ops_summary: Option<TelegramRouteTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_notice: Option<TelegramRouteTarget>,
}

/// Typed view of `notify.telegram` config (backward-compatible with top-level `chat_id`/`thread_id`).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TelegramConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub chat_id: String,
    #[serde(default)]
    pub thread_id: String,
    #[serde(default)]
    pub parse_mode: String,
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default)]
    pub disable_notification_low: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routes: Option<TelegramRoutes>,
}

const TELEGRAM_ROUTE_KEYS: [&str; 3] = ["ops_alert", "ops_summary", "supplier_notice"];

fn normalize_telegram_routes(raw: Js<'_>) -> Option<Value> {
    let src = raw.filter(|v| truthy(Some(v)) && is_objlike(Some(v)))?;
    let mut out = Obj::new();
    for key in TELEGRAM_ROUTE_KEYS {
        let Some(item) = prop(Some(src), key).filter(|v| truthy(Some(v)) && is_objlike(Some(v)))
        else {
            continue;
        };
        let chat_id = slice16(
            trim(&to_js_string_or_empty(prop(Some(item), "chat_id"))),
            80,
        );
        let thread_id = slice16(
            trim(&to_js_string_or_empty(prop(Some(item), "thread_id"))),
            32,
        );
        let bot_token = trim(&to_js_string_or_empty(prop(Some(item), "bot_token"))).to_owned();
        if chat_id.is_empty() && thread_id.is_empty() && bot_token.is_empty() {
            continue;
        }
        let mut t = Obj::new();
        t.insert("chat_id".into(), s(&chat_id));
        t.insert("thread_id".into(), s(&thread_id));
        if !bot_token.is_empty() {
            t.insert("bot_token".into(), s(&bot_token));
        }
        out.insert(key.into(), Value::Object(t));
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

/// notify.mjs:265 `normalizeNotifyConfig(raw)`.
pub fn normalize_notify(raw: Js<'_>) -> Value {
    let src = raw.filter(|v| is_objlike(Some(v)));
    let sub = |k: &str| prop(src, k).filter(|v| truthy(Some(v)) && is_objlike(Some(v)));
    let (email, tg, wecom, feishu, ding, ev, anti, th, rep) = (
        sub("email"),
        sub("telegram"),
        sub("wecom"),
        sub("feishu"),
        sub("dingtalk"),
        sub("events"),
        sub("anti_noise"),
        sub("thresholds"),
        sub("reports"),
    );
    let qh = prop(anti, "quiet_hours").filter(|v| truthy(Some(v)) && is_objlike(Some(v)));
    let port = notify_clamp_int(prop(email, "port"), 1.0, 65_535.0, 587.0);
    let parse_mode = trim(&str_truthy_or(prop(tg, "parse_mode"), "HTML")).to_uppercase();
    let tz = slice16(
        trim(&str_truthy_or(prop(src, "timezone"), "Asia/Shanghai")),
        64,
    );
    let console = slice16(trim(&str_truthy_or(prop(src, "console_url"), "")), 200);
    let mut events = Obj::new();
    for (k, d) in NOTIFY_EVENTS {
        events.insert(k.into(), Value::Bool(as_bool(prop(ev, k), d)));
    }
    let th_ = |k: &str, min: f64, max: f64, d: f64| num(notify_clamp_int(prop(th, k), min, max, d));
    let st = |v: Js<'_>| trim(&to_js_string_or_empty(v)).to_owned();
    let tg_value = {
        let mut tg_obj = serde_json::Map::new();
        tg_obj.insert(
            "enabled".into(),
            Value::Bool(as_bool(prop(tg, "enabled"), false)),
        );
        tg_obj.insert("bot_token".into(), s(&st(prop(tg, "bot_token"))));
        tg_obj.insert("chat_id".into(), s(&slice16(&st(prop(tg, "chat_id")), 80)));
        tg_obj.insert(
            "thread_id".into(),
            s(&slice16(&st(prop(tg, "thread_id")), 32)),
        );
        tg_obj.insert(
            "parse_mode".into(),
            s(if parse_mode == "TEXT" { "TEXT" } else { "HTML" }),
        );
        tg_obj.insert(
            "proxy_url".into(),
            s(&slice16(&st(prop(tg, "proxy_url")), 500)),
        );
        tg_obj.insert(
            "disable_notification_low".into(),
            Value::Bool(as_bool(prop(tg, "disable_notification_low"), true)),
        );
        if let Some(routes) = normalize_telegram_routes(prop(tg, "routes")) {
            tg_obj.insert("routes".into(), routes);
        }
        Value::Object(tg_obj)
    };
    json!({
        "enabled": as_bool(prop(src, "enabled"), false),
        "timezone": if tz.is_empty() { "Asia/Shanghai".to_owned() } else { tz },
        "interval_sec": num(notify_clamp_int(prop(src, "interval_sec"), 15.0, 86_400.0, 60.0)),
        "cooldown_sec": num(notify_clamp_int(prop(src, "cooldown_sec"), 30.0, 86_400.0, 300.0)),
        "digest_sec": num(notify_clamp_int(prop(src, "digest_sec"), 300.0, 86_400.0, 21_600.0)),
        "min_available": num(notify_clamp_int(prop(src, "min_available"), 1.0, 1000.0, 1.0)),
        "quota_scope": norm_enum(prop(src, "quota_scope"), &["all", "hard_only"], "all"),
        "pool_quota_mode": norm_enum(prop(src, "pool_quota_mode"), &["exhausted", "ratio", "min_available"], "exhausted"),
        "pool_quota_ratio_pct": num(notify_clamp_int(prop(src, "pool_quota_ratio_pct"), 1.0, 100.0, 80.0)),
        "pool_quota_min_available": num(notify_clamp_int(prop(src, "pool_quota_min_available"), 1.0, 1000.0, 1.0)),
        "run_on_start": as_bool(prop(src, "run_on_start"), true),
        "console_url": console,
        "anti_noise": {
            "debounce_sec": num(notify_clamp_int(prop(anti, "debounce_sec"), 0.0, 3600.0, 120.0)),
            "aggregate_window_sec": num(notify_clamp_int(prop(anti, "aggregate_window_sec"), 0.0, 600.0, 30.0)),
            "escalation_multiplier": num(notify_clamp_float(prop(anti, "escalation_multiplier"), 1.1, 10.0, 1.5)),
            "skip_healthy_digest": as_bool(prop(anti, "skip_healthy_digest"), true),
            "quiet_hours": {
                "enabled": as_bool(prop(qh, "enabled"), false),
                "start": norm_clock(prop(qh, "start"), "00:00"),
                "end": norm_clock(prop(qh, "end"), "08:00"),
                "allow_p0": as_bool(prop(qh, "allow_p0"), true),
            },
        },
        "thresholds": {
            "anthropic_400_window_min": th_("anthropic_400_window_min", 1.0, 120.0, 10.0),
            "anthropic_400_threshold": th_("anthropic_400_threshold", 1.0, 10_000.0, 20.0),
            "account_error_window_min": th_("account_error_window_min", 1.0, 60.0, 5.0),
            "account_error_threshold": th_("account_error_threshold", 1.0, 10_000.0, 5.0),
            "platform_error_rate_pct": th_("platform_error_rate_pct", 1.0, 100.0, 15.0),
            "platform_error_min_req": th_("platform_error_min_req", 1.0, 100_000.0, 30.0),
            "cpu_pct": th_("cpu_pct", 10.0, 100.0, 90.0),
            "mem_pct": th_("mem_pct", 10.0, 100.0, 90.0),
            "disk_pct": th_("disk_pct", 10.0, 100.0, 85.0),
            "subscription_expiry_warn_days": th_("subscription_expiry_warn_days", 1.0, 365.0, 7.0),
            "api_key_expiry_warn_days": th_("api_key_expiry_warn_days", 1.0, 365.0, 7.0),
            "crag_license_expiry_warn_days": th_("crag_license_expiry_warn_days", 1.0, 365.0, 14.0),
        },
        "reports": {
            "daily": report_spec(prop(rep, "daily"), "0 9 * * *"),
            "weekly": report_spec(prop(rep, "weekly"), "0 9 * * 1"),
            "monthly": report_spec(prop(rep, "monthly"), "0 9 1 * *"),
        },
        "events": events,
        "email": {
            "enabled": as_bool(prop(email, "enabled"), false),
            "host": slice16(&st(prop(email, "host")), 200),
            "port": num(port),
            "secure": as_bool(prop(email, "secure"), port == 465.0),
            "user": slice16(&st(prop(email, "user")), 200),
            "pass": to_js_string_or_empty(prop(email, "pass")),
            "from": slice16(trim(&to_js_string_or_empty(if truthy(prop(email, "from")) { prop(email, "from") } else { prop(email, "user") })), 200),
            "to": norm_emails(prop(email, "to")),
        },
        "telegram": tg_value,
        "wecom": {
            "enabled": as_bool(prop(wecom, "enabled"), false),
            "webhook": slice16(&st(prop(wecom, "webhook")), 500),
            "mention_all": as_bool(prop(wecom, "mention_all"), false),
        },
        "feishu": {
            "enabled": as_bool(prop(feishu, "enabled"), false),
            "webhook": slice16(&st(prop(feishu, "webhook")), 500),
            "secret": st(prop(feishu, "secret")),
        },
        "dingtalk": {
            "enabled": as_bool(prop(ding, "enabled"), false),
            "webhook": slice16(&st(prop(ding, "webhook")), 500),
            "secret": st(prop(ding, "secret")),
            "mention_all": as_bool(prop(ding, "mention_all"), false),
        },
    })
}

/// telegram-client.mjs:101 `proxyUrlHasCredentials(raw)`.
pub fn proxy_url_has_credentials(raw: &str) -> bool {
    let s_ = trim(raw);
    if s_.is_empty() {
        return false;
    }
    match url::Url::parse(s_) {
        Ok(u) => !u.username().is_empty() || u.password().is_some_and(|p| !p.is_empty()),
        Err(_) => s_.contains('@'),
    }
}

/// telegram-client.mjs:85 `redactProxyUrl(raw)`.
fn redact_proxy_url(raw: &str) -> String {
    let s_ = trim(raw);
    if s_.is_empty() {
        return String::new();
    }
    match url::Url::parse(s_) {
        Ok(mut u) => {
            if !u.username().is_empty() || u.password().is_some_and(|p| !p.is_empty()) {
                let _ = u.set_username("***");
                let _ = u.set_password(Some("***"));
                u.to_string()
            } else {
                s_.to_owned()
            }
        }
        Err(_) => "***".into(),
    }
}

/// notify.mjs:458 `mergeNotifyConfig(previous, patch)`.
pub fn merge_notify(previous: Js<'_>, patch: Js<'_>) -> Value {
    let prev = normalize_notify(previous);
    let ns = patch.filter(|v| truthy(Some(v)) && is_objlike(Some(v)));
    let sub = |k: &str| prop(ns, k).filter(|v| truthy(Some(v)) && is_objlike(Some(v)));
    let (ep, tp, wp, fp, dp, ap, thp, rp) = (
        sub("email"),
        sub("telegram"),
        sub("wecom"),
        sub("feishu"),
        sub("dingtalk"),
        sub("anti_noise"),
        sub("thresholds"),
        sub("reports"),
    );
    let pv = Some(&prev);
    let mut m = merge2(pv, ns);
    let mut anti = merge2(prop(pv, "anti_noise"), ap);
    set(
        &mut anti,
        "quiet_hours",
        Value::Object(merge2(
            prop(prop(pv, "anti_noise"), "quiet_hours"),
            prop(ap, "quiet_hours").filter(|v| truthy(Some(v))),
        )),
    );
    set(&mut m, "anti_noise", Value::Object(anti));
    set(
        &mut m,
        "thresholds",
        Value::Object(merge2(prop(pv, "thresholds"), thp)),
    );
    let mut reports = Obj::new();
    for k in ["daily", "weekly", "monthly"] {
        reports.insert(
            k.into(),
            Value::Object(merge2(
                prop(prop(pv, "reports"), k),
                prop(rp, k).filter(|v| truthy(Some(v))),
            )),
        );
    }
    set(&mut m, "reports", Value::Object(reports));
    set(
        &mut m,
        "events",
        Value::Object(merge2(
            prop(pv, "events"),
            prop(ns, "events").filter(|v| truthy(Some(v))),
        )),
    );
    for (k, p) in [
        ("email", ep),
        ("telegram", tp),
        ("wecom", wp),
        ("feishu", fp),
        ("dingtalk", dp),
    ] {
        set(&mut m, k, Value::Object(merge2(prop(pv, k), p)));
    }
    let mut merged = normalize_notify(Some(&Value::Object(m)));
    let keep = super::validate::is_secret_keep;
    let pick = |path: [&str; 2]| prev[path[0]][path[1]].clone();
    if keep(prop(ep, "pass")) {
        merged["email"]["pass"] = pick(["email", "pass"]);
    }
    if keep(prop(tp, "bot_token")) {
        merged["telegram"]["bot_token"] = pick(["telegram", "bot_token"]);
    }
    if let (Some(prev_routes), Some(patch_routes)) = (
        prev["telegram"].get("routes").and_then(Value::as_object),
        prop(tp, "routes").and_then(Value::as_object),
    ) {
        if let Some(merged_routes) = merged["telegram"]
            .get_mut("routes")
            .and_then(Value::as_object_mut)
        {
            for key in TELEGRAM_ROUTE_KEYS {
                let patch_tok = patch_routes.get(key).and_then(|r| r.get("bot_token"));
                if keep(patch_tok) {
                    if let Some(prev_tok) = prev_routes
                        .get(key)
                        .and_then(|r| r.get("bot_token"))
                        .cloned()
                    {
                        if let Some(target) =
                            merged_routes.get_mut(key).and_then(Value::as_object_mut)
                        {
                            target.insert("bot_token".into(), prev_tok);
                        }
                    }
                }
            }
        }
    }
    let proxy = prop(tp, "proxy_url");
    if is_true(prop(tp, "clear_proxy_url")) {
        merged["telegram"]["proxy_url"] = s("");
    } else {
        let empty = matches!(proxy, Some(Value::String(x)) if x.is_empty());
        // Keep the previous URL for a masked value, a missing field, or an empty string over a
        // URL that carries credentials (notify.mjs:493-500).
        let keep_prev = (keep(proxy) && !empty)
            || proxy.is_none()
            || (empty
                && proxy_url_has_credentials(prev["telegram"]["proxy_url"].as_str().unwrap_or("")));
        if keep_prev {
            merged["telegram"]["proxy_url"] = pick(["telegram", "proxy_url"]);
        }
    }
    if keep(prop(wp, "webhook")) {
        merged["wecom"]["webhook"] = pick(["wecom", "webhook"]);
    }
    if keep(prop(fp, "webhook")) {
        merged["feishu"]["webhook"] = pick(["feishu", "webhook"]);
    }
    if is_true(prop(fp, "clear_secret")) {
        merged["feishu"]["secret"] = s("");
    } else if keep(prop(fp, "secret")) {
        merged["feishu"]["secret"] = pick(["feishu", "secret"]);
    }
    if keep(prop(dp, "webhook")) {
        merged["dingtalk"]["webhook"] = pick(["dingtalk", "webhook"]);
    }
    if is_true(prop(dp, "clear_secret")) {
        merged["dingtalk"]["secret"] = s("");
    } else if keep(prop(dp, "secret")) {
        merged["dingtalk"]["secret"] = pick(["dingtalk", "secret"]);
    }
    merged
}

/// notify.mjs:510 `publicNotifyConfig(raw)`.
pub fn public_notify(raw: Js<'_>) -> Value {
    let cfg = normalize_notify(raw);
    let proxy = cfg["telegram"]["proxy_url"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let auth = proxy_url_has_credentials(&proxy);
    let mut out = cfg.as_object().cloned().unwrap_or_default();
    let mut email = cfg["email"].as_object().cloned().unwrap_or_default();
    email.insert("pass".into(), s(""));
    email.insert(
        "pass_set".into(),
        Value::Bool(truthy(cfg["email"].get("pass"))),
    );
    out.insert("email".into(), Value::Object(email));
    let mut tg = cfg["telegram"].as_object().cloned().unwrap_or_default();
    tg.insert("bot_token".into(), s(""));
    tg.insert(
        "bot_token_set".into(),
        Value::Bool(truthy(cfg["telegram"].get("bot_token"))),
    );
    tg.insert(
        "proxy_url".into(),
        s(&if auth {
            redact_proxy_url(&proxy)
        } else {
            proxy.clone()
        }),
    );
    tg.insert("proxy_url_set".into(), Value::Bool(!proxy.is_empty()));
    tg.insert("proxy_url_has_auth".into(), Value::Bool(auth));
    if let Some(routes) = tg.get_mut("routes").and_then(Value::as_object_mut) {
        for key in TELEGRAM_ROUTE_KEYS {
            if let Some(target) = routes.get_mut(key).and_then(Value::as_object_mut) {
                let has_tok = truthy(target.get("bot_token"));
                if target.contains_key("bot_token") {
                    target.insert("bot_token".into(), s(""));
                }
                target.insert("bot_token_set".into(), Value::Bool(has_tok));
            }
        }
    }
    out.insert("telegram".into(), Value::Object(tg));
    let mut wc = cfg["wecom"].as_object().cloned().unwrap_or_default();
    wc.insert("webhook".into(), s(""));
    wc.insert(
        "webhook_set".into(),
        Value::Bool(truthy(cfg["wecom"].get("webhook"))),
    );
    out.insert("wecom".into(), Value::Object(wc));
    out.insert(
        "feishu".into(),
        json!({
            "enabled": cfg["feishu"]["enabled"].clone(),
            "webhook": "",
            "webhook_set": truthy(cfg["feishu"].get("webhook")),
            "secret": "",
            "secret_set": truthy(cfg["feishu"].get("secret")),
        }),
    );
    out.insert(
        "dingtalk".into(),
        json!({
            "enabled": cfg["dingtalk"]["enabled"].clone(),
            "webhook": "",
            "webhook_set": truthy(cfg["dingtalk"].get("webhook")),
            "secret": "",
            "secret_set": truthy(cfg["dingtalk"].get("secret")),
            "mention_all": cfg["dingtalk"]["mention_all"].clone(),
        }),
    );
    Value::Object(out)
}

/// notify.mjs:551 `publicRoutingConfig(routing)`.
pub fn public_routing_config(routing: &Value) -> Value {
    let mut out = spread(Some(routing));
    set(
        &mut out,
        "oauth",
        json!({ "captcha_solver": public_captcha_solver(prop(prop(Some(routing), "oauth"), "captcha_solver")) }),
    );
    set(
        &mut out,
        "notify",
        public_notify(prop(Some(routing), "notify")),
    );
    Value::Object(out)
}
