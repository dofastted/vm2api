//! routing.json normalization, ported line by line from Node (`loadRoutingConfig`,
//! admin/routing-runtime.mjs:1046-1094) and the section normalizers it calls. Each function names its
//! Node source. Codex is dropped (user decision 12-10): `codex` passes through untouched and
//! `migrateLegacyOpenAIPolicies` (the only load-time file write) is not ported — see DIFFERENCES.md.

use super::regex_check::assert_safe_tool_description_regex;
use super::tz::valid_timezone;
use crate::config::{DEFAULT_MAX_ACCOUNTS_PER_REQUEST, MAX_ACCOUNTS_PER_REQUEST};
use crate::jscompat_local::number::{is_integer, is_safe_integer, js_max, js_min, math_round};
use crate::jscompat_local::string::{js_lower, js_trim, utf16_len, utf16_prefix};
use crate::jscompat_local::value::{
    Js, as_num, as_str, delete, eq_str, is_nullish, is_true, keys, not_false, number, object_like,
    plain_object, prop, set, spread, to_js_string, to_js_string_or_empty, to_number, truthy,
};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

type Obj = Map<String, Value>;

fn s(v: &str) -> Value {
    Value::String(v.to_owned())
}

/// `Math.max(min, Math.min(max, Math.round(Number(raw))))`, fallback when not finite.
/// `LIST.includes(v) ? v : default` for string enums.
fn one_of<'a>(v: Option<&'a str>, allowed: &[&'static str], default: &'static str) -> &'a str {
    match v {
        Some(x) if allowed.contains(&x) => x,
        _ => default,
    }
}

fn clamp_int(raw: Js<'_>, min: f64, max: f64, fallback: f64) -> f64 {
    let n = to_number(raw);
    if !n.is_finite() {
        return fallback;
    }
    js_max(min, js_min(max, math_round(n)))
}

/// Loaded-document normalization. `Err` carries the inner message Node would throw.
pub fn normalize_routing(doc: &mut Value) -> Result<(), String> {
    if let Some(legacy) = doc.pointer_mut("/codex/ws_limits/warm_target") {
        *legacy = json!(0);
    }
    if let Some(table) = doc.get_mut("capacity_defaults") {
        super::capacity::upgrade(table);
        super::capacity::validate(table)?;
    }
    let root = match doc {
        Value::Object(m) => m,
        Value::Null => return Err("Cannot read properties of null (reading 'failover')".to_owned()),
        Value::Bool(b) => {
            return Err(format!(
                "Cannot create property 'failover' on boolean '{b}'"
            ));
        }
        Value::Number(_) => {
            return Err(format!(
                "Cannot create property 'failover' on number '{}'",
                to_js_string(Some(doc))
            ));
        }
        Value::String(text) => {
            return Err(format!(
                "Cannot create property 'failover' on string '{text}'"
            ));
        }
        Value::Array(_) => return Err("routing config root must be an object".to_owned()),
    };

    // doc.failover = { ...doc.failover, max_accounts_per_request: maxAccountsPerRequest(doc.failover) }
    let failover = root.get("failover");
    let mut next_failover = spread(failover);
    let cap = max_accounts_per_request(failover);
    set(&mut next_failover, "max_accounts_per_request", number(cap));
    set(root, "failover", Value::Object(next_failover));

    let ws = normalize_inference_websocket(root.get("websocket"));
    set(root, "websocket", ws);
    // doc.codex = normalizeCodexRouting(doc.codex): not ported (Codex dropped); left as stored.
    let gemini = normalize_gemini_routing(root.get("gemini"));
    set(root, "gemini", gemini);
    let anthropic = normalize_anthropic_routing(root.get("anthropic"));
    set(root, "anthropic", anthropic);
    let pool = normalize_pool_routing(root.get("pool"));
    set(root, "pool", pool);
    let vm = normalize_vm_config(root.get("vm"));
    set(root, "vm", vm);
    let reap = normalize_dead_slot_reap_config(root.get("dead_slot_reap"));
    set(root, "dead_slot_reap", reap);

    let quota_src = root.get("quota");
    let mut quota = if plain_object(quota_src).is_some() {
        spread(quota_src)
    } else {
        Obj::new()
    };
    let gate = normalize_daily_session_gate(prop(quota_src, "daily_session_gate"));
    set(&mut quota, "daily_session_gate", gate);
    set(root, "quota", Value::Object(quota));

    if !is_nullish(root.get("batch_group")) {
        let bg = merge_batch_group_config(root.get("batch_group"));
        set(root, "batch_group", bg);
    }
    if !is_nullish(root.get("redaction")) {
        let red = normalize_redaction(root.get("redaction"))?;
        set(root, "redaction", red);
    }
    if let Some(compat) = plain_object(root.get("compatibility")) {
        let has_placement = compat.contains_key("craggemini_system_placement");
        let has_ct_mode = compat.contains_key("count_tokens_mode");
        if has_placement || has_ct_mode {
            let mut next = spread(root.get("compatibility"));
            if has_placement {
                let placement = normalize_craggemini_system_placement(
                    compat.get("craggemini_system_placement"),
                );
                set(&mut next, "craggemini_system_placement", s(placement));
            }
            if has_ct_mode {
                set(&mut next, "count_tokens_mode", s("local"));
            }
            set(root, "compatibility", Value::Object(next));
        }
    }
    Ok(())
}

/// Mirror `maxAccountsPerRequest` in core/config.mjs for legacy switch-only configs.
pub fn max_accounts_per_request(failover: Js<'_>) -> f64 {
    let cap = to_number(prop(failover, "max_accounts_per_request"));
    if is_safe_integer(cap) && cap > 0.0 {
        return cap.min(MAX_ACCOUNTS_PER_REQUEST);
    }
    let switches = to_number(prop(failover, "max_account_switches"));
    if switches.is_finite() && switches >= 0.0 {
        (switches.floor() + 1.0).min(MAX_ACCOUNTS_PER_REQUEST)
    } else {
        DEFAULT_MAX_ACCOUNTS_PER_REQUEST
    }
}

/// protocol/codex-route.mjs:75 `normalizeInferenceWebsocket`.
pub fn normalize_inference_websocket(raw: Js<'_>) -> Value {
    json!({ "enabled": not_false(prop(raw, "enabled")) })
}

// ---------------------------------------------------------------- gemini (gemini/routing-config.mjs)

const GEMINI_PROTOCOLS: [(&str, &str, bool); 5] = [
    ("google.gemini", "native", true),
    ("anthropic.messages", "convert", true),
    ("openai.chat", "convert", true),
    ("openai.responses", "convert", true),
    ("google.gemini.session", "native", true),
];

pub fn canonical_strategy_token(raw: Js<'_>) -> Option<&'static str> {
    let value = as_str(raw).map(|v| js_lower(js_trim(v)))?;
    match value.as_str() {
        "fill" => Some("fill"),
        "cache_first" => Some("cache_first"),
        "balanced" | "round_robin" | "least_inflight_swrr" => Some("balanced"),
        _ => None,
    }
}

fn normalize_strategy(raw: Js<'_>, fallback: &str) -> String {
    canonical_strategy_token(raw).unwrap_or(fallback).to_owned()
}

fn normalize_optional_strategy(raw: Js<'_>) -> Value {
    canonical_strategy_token(raw).map(s).unwrap_or(Value::Null)
}

fn normalize_usage_probe_account_ids(raw: Js<'_>) -> Value {
    let Some(Value::Array(items)) = raw else {
        return json!([]);
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let Value::String(item) = item else { continue };
        let trimmed = utf16_prefix(js_trim(item), 128).to_owned();
        if trimmed.is_empty() || seen.contains(&trimmed) {
            continue;
        }
        seen.insert(trimmed.clone());
        out.push(Value::String(trimmed));
        if out.len() >= 512 {
            break;
        }
    }
    Value::Array(out)
}

/// gemini/routing-config.mjs:339 `normalizeGeminiRouting`.
pub fn normalize_gemini_routing(raw: Js<'_>) -> Value {
    let src = raw.filter(|v| plain_object(Some(v)).is_some());
    let raw_protocols = prop(src, "protocols").filter(|v| plain_object(Some(v)).is_some());
    let mut protocols = Obj::new();
    for (key, def_mode, def_enabled) in GEMINI_PROTOCOLS {
        let item = prop(raw_protocols, key).filter(|v| plain_object(Some(v)).is_some());
        let mode_v = prop(item, "mode");
        let mode = match as_str(mode_v) {
            Some(m @ ("native" | "convert" | "reject")) => m,
            _ => def_mode,
        };
        let enabled_v = prop(item, "enabled");
        let enabled = if enabled_v.is_some() {
            not_false(enabled_v) && mode != "reject"
        } else {
            def_enabled
        };
        protocols.insert(key.to_owned(), json!({ "mode": mode, "enabled": enabled }));
    }

    let raw_pool = prop(src, "pool").filter(|v| plain_object(Some(v)).is_some());
    let p = |k: &str| prop(raw_pool, k);
    let base = &super::capacity::STANDARD["gemini_starter"];
    let max_conc = clamp_int(
        p("max_concurrency_per_account"),
        1.0,
        64.0,
        base["max_concurrency"]
            .as_f64()
            .expect("standard concurrency"),
    );
    let max_sessions = clamp_int(
        p("max_sessions_per_account"),
        1.0,
        256.0,
        base["max_sessions"].as_f64().expect("standard sessions"),
    );
    let min_warm = js_min(max_conc, clamp_int(p("min_warm_slots"), 0.0, 16.0, 1.0));
    let zero_or = |k: &str, min: f64, max: f64, def: f64| {
        if as_num(p(k)) == Some(0.0) {
            0.0
        } else {
            clamp_int(p(k), min, max, def)
        }
    };
    let idle_ttl = zero_or("session_idle_ttl_secs", 10.0, 86_400.0, 1800.0);
    let account_check = zero_or("account_check_interval_secs", 60.0, 3_600.0, 300.0);
    let usage_probe = zero_or("usage_probe_interval_secs", 15.0, 3_600.0, 60.0);
    let raw_idle = to_number(p("idle_timeout_ms"));
    let legacy_idle = raw_idle.is_finite() && math_round(raw_idle) == 15_000.0;
    let raw_turn = to_number(p("timeout_ms"));
    let legacy_pair = legacy_idle && raw_turn.is_finite() && math_round(raw_turn) == 120_000.0;
    let timeout_ms = if legacy_pair || as_num(p("timeout_ms")) == Some(0.0) {
        0.0
    } else {
        clamp_int(p("timeout_ms"), 100.0, 3_600_000.0, 0.0)
    };
    let idle_timeout_ms = if legacy_idle {
        180_000.0
    } else {
        clamp_int(p("idle_timeout_ms"), 100.0, 3_600_000.0, 180_000.0)
    };
    let mut pool = Obj::new();
    pool.insert(
        "strategy".into(),
        normalize_optional_strategy(p("strategy")),
    );
    pool.insert(
        "accounts_per_daemon".into(),
        number(clamp_int(p("accounts_per_daemon"), 1.0, 256.0, 50.0)),
    );
    pool.insert(
        "daemon_fault_isolation".into(),
        Value::Bool(not_false(p("daemon_fault_isolation"))),
    );
    pool.insert("max_concurrency_per_account".into(), number(max_conc));
    pool.insert("max_sessions_per_account".into(), number(max_sessions));
    pool.insert("min_warm_slots".into(), number(min_warm));
    pool.insert("session_idle_ttl_secs".into(), number(idle_ttl));
    pool.insert(
        "max_queue".into(),
        number(clamp_int(p("max_queue"), 0.0, 64.0, 32.0)),
    );
    pool.insert(
        "queue_timeout_ms".into(),
        number(clamp_int(
            p("queue_timeout_ms"),
            100.0,
            3_600_000.0,
            20_000.0,
        )),
    );
    pool.insert("timeout_ms".into(), number(timeout_ms));
    pool.insert(
        "first_byte_timeout_ms".into(),
        number(clamp_int(
            p("first_byte_timeout_ms"),
            100.0,
            3_600_000.0,
            180_000.0,
        )),
    );
    pool.insert("idle_timeout_ms".into(), number(idle_timeout_ms));
    pool.insert(
        "mcp_tool_timeout_ms".into(),
        number(clamp_int(
            p("mcp_tool_timeout_ms"),
            100.0,
            3_600_000.0,
            1_800_000.0,
        )),
    );
    pool.insert(
        "circuit_failure_threshold".into(),
        number(clamp_int(p("circuit_failure_threshold"), 0.0, 20.0, 0.0)),
    );
    pool.insert(
        "circuit_open_ms".into(),
        number(clamp_int(
            p("circuit_open_ms"),
            1_000.0,
            600_000.0,
            30_000.0,
        )),
    );
    pool.insert("account_check_interval_secs".into(), number(account_check));
    pool.insert("usage_probe_interval_secs".into(), number(usage_probe));
    pool.insert(
        "usage_probe_concurrency".into(),
        number(clamp_int(p("usage_probe_concurrency"), 1.0, 8.0, 2.0)),
    );
    pool.insert(
        "usage_probe_timeout_ms".into(),
        number(clamp_int(
            p("usage_probe_timeout_ms"),
            5_000.0,
            60_000.0,
            20_000.0,
        )),
    );
    pool.insert(
        "usage_probe_account_ids".into(),
        normalize_usage_probe_account_ids(p("usage_probe_account_ids")),
    );

    let raw_sticky = prop(src, "sticky").filter(|v| plain_object(Some(v)).is_some());
    let sticky = json!({
        "enabled": not_false(prop(raw_sticky, "enabled")),
        "ttl_seconds": number(clamp_int(prop(raw_sticky, "ttl_seconds"), 0.0, 604_800.0, 1800.0)),
    });
    let raw_failover = prop(src, "failover").filter(|v| plain_object(Some(v)).is_some());
    let failover = json!({
        "max_account_switches": number(clamp_int(prop(raw_failover, "max_account_switches"), 0.0, 20.0, 3.0)),
    });
    let raw_shm = prop(src, "shm").filter(|v| plain_object(Some(v)).is_some());
    let shm = json!({
        "require_shm": not_false(prop(raw_shm, "require_shm")),
        "request_mb": number(clamp_int(prop(raw_shm, "request_mb"), 1.0, 64.0, 16.0)),
        "response_mb": number(clamp_int(prop(raw_shm, "response_mb"), 1.0, 64.0, 16.0)),
    });

    let mut out = Obj::new();
    out.insert(
        "enabled".into(),
        Value::Bool(not_false(prop(src, "enabled"))),
    );
    out.insert(
        "official_passthrough".into(),
        Value::Bool(not_false(prop(src, "official_passthrough"))),
    );
    if is_true(prop(src, "gate_derived_sessions")) {
        out.insert("gate_derived_sessions".into(), Value::Bool(true));
    }
    if let Some(search) = prop(src, "default_google_search")
        .or_else(|| prop(src, "defaultGoogleSearch"))
        .and_then(Value::as_bool)
    {
        out.insert("default_google_search".into(), Value::Bool(search));
    }
    out.insert("protocols".into(), Value::Object(protocols));
    out.insert("pool".into(), Value::Object(pool));
    out.insert("sticky".into(), sticky);
    out.insert("failover".into(), failover);
    out.insert("shm".into(), shm);
    out.insert(
        "tool_description_rules".into(),
        normalize_gemini_tool_description_rules(prop(src, "tool_description_rules")),
    );
    out.insert(
        "acp_overrides".into(),
        normalize_gemini_acp_overrides(prop(src, "acp_overrides")),
    );
    out.insert(
        "waf_sanitizer".into(),
        normalize_gemini_waf_sanitizer_config(prop(src, "waf_sanitizer")),
    );
    Value::Object(out)
}

fn is_rule_id(id: &str) -> bool {
    // /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn normalize_flags(flags: Js<'_>, regex_mode: bool) -> String {
    let Some(flags) = as_str(flags) else {
        return if regex_mode {
            "g".to_owned()
        } else {
            String::new()
        };
    };
    let allowed: &[char] = if regex_mode {
        &['g', 'i', 'm', 'u']
    } else {
        &['i']
    };
    let mut seen = HashSet::new();
    let mut out = String::new();
    for ch in flags.chars() {
        if allowed.contains(&ch) && seen.insert(ch) {
            out.push(ch);
        }
    }
    if regex_mode && !out.contains('g') {
        format!("g{out}")
    } else {
        out
    }
}

fn normalize_scope_list(raw: Js<'_>) -> Value {
    let Some(Value::Array(items)) = raw else {
        return json!([]);
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let Value::String(item) = item else { continue };
        let trimmed = js_trim(item);
        if trimmed.is_empty() || seen.contains(trimmed) {
            continue;
        }
        seen.insert(trimmed.to_owned());
        out.push(s(trimmed));
        if out.len() >= 64 {
            break;
        }
    }
    Value::Array(out)
}

/// gemini/tool-description-rules.mjs:351 `normalizeGeminiToolDescriptionRules`.
pub fn normalize_gemini_tool_description_rules(raw: Js<'_>) -> Value {
    let src = raw.filter(|v| plain_object(Some(v)).is_some());
    let enabled = is_true(prop(src, "enabled"));
    let mut seen = HashSet::new();
    let mut rules = Vec::new();
    if let Some(Value::Array(items)) = prop(src, "rules") {
        for item in items {
            if rules.len() >= 32 {
                break;
            }
            let rule = Some(item).filter(|v| plain_object(Some(v)).is_some());
            if rule.is_none() {
                continue;
            }
            let id = as_str(prop(rule, "id")).map(js_trim).unwrap_or("");
            if id.is_empty() || !is_rule_id(id) || seen.contains(id) {
                continue;
            }
            let regex_mode = eq_str(prop(rule, "mode"), "regex");
            let Some(pattern) = as_str(prop(rule, "pattern")).filter(|p| !p.is_empty()) else {
                continue;
            };
            if utf16_len(pattern) > 256 {
                continue;
            }
            let Some(replacement) = as_str(prop(rule, "replacement")) else {
                continue;
            };
            if utf16_len(replacement) > 1024 {
                continue;
            }
            let flags = normalize_flags(prop(rule, "flags"), regex_mode);
            if regex_mode && assert_safe_tool_description_regex(pattern, &flags, 256).is_err() {
                continue;
            }
            seen.insert(id.to_owned());
            let scope = prop(rule, "scope").filter(|v| plain_object(Some(v)).is_some());
            rules.push(json!({
                "id": id,
                "enabled": is_true(prop(rule, "enabled")),
                "mode": if regex_mode { "regex" } else { "literal" },
                "pattern": pattern,
                "flags": flags,
                "replacement": replacement,
                "scope": {
                    "env_ids": normalize_scope_list(prop(scope, "env_ids")),
                    "tool_names": normalize_scope_list(prop(scope, "tool_names")),
                },
            }));
        }
    }
    json!({ "enabled": enabled, "rules": rules })
}

fn normalize_acp_mime(raw: &str) -> String {
    let lower = js_lower(js_trim(raw));
    let first = lower.split(';').next().unwrap_or("");
    let normalized = js_trim(first);
    if normalized == "image/jpg" {
        "image/jpeg".to_owned()
    } else {
        normalized.to_owned()
    }
}

fn is_safe_body_key(k: &str) -> bool {
    // /^[A-Za-z0-9_.-]{1,64}$/
    !k.is_empty()
        && k.len() <= 64
        && k.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

fn is_safe_mime(m: &str) -> bool {
    // /^[a-z0-9][a-z0-9!#$&^_.+-]{0,63}\/[a-z0-9][a-z0-9!#$&^_.+-]{0,127}$/
    fn part(p: &str, max_rest: usize) -> bool {
        let b = p.as_bytes();
        let ok = |c: &u8| c.is_ascii_lowercase() || c.is_ascii_digit();
        !b.is_empty()
            && ok(&b[0])
            && b.len() - 1 <= max_rest
            && b[1..].iter().all(|c| ok(c) || b"!#$&^_.+-".contains(c))
    }
    match m.split_once('/') {
        Some((a, b)) => part(a, 63) && part(b, 127),
        None => false,
    }
}

fn sanitize_string_list(
    items: Js<'_>,
    lowercase: bool,
    safe: fn(&str) -> bool,
    max_count: usize,
) -> Vec<String> {
    let Some(Value::Array(items)) = items else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for raw in items {
        let Value::String(raw) = raw else { continue };
        let token = if lowercase {
            normalize_acp_mime(raw)
        } else {
            js_trim(raw).to_owned()
        };
        if token.is_empty() || seen.contains(&token) || !safe(&token) {
            continue;
        }
        seen.insert(token.clone());
        out.push(token);
        if out.len() >= max_count {
            break;
        }
    }
    out
}

/// gemini/agy-acp-spec.mjs:251 `normalizeGeminiAcpOverrides`.
pub fn normalize_gemini_acp_overrides(raw: Js<'_>) -> Value {
    let src = raw.filter(|v| plain_object(Some(v)).is_some());
    let max = as_num(prop(src, "max_acp_prompt_text_bytes"))
        .filter(|x| is_integer(*x) && *x >= 16_384.0 && *x <= 4_194_304.0)
        .map(number)
        .unwrap_or(Value::Null);
    let policy = match as_str(prop(src, "prompt_overflow_policy")) {
        Some(p @ ("truncate" | "reject")) => s(p),
        _ => Value::Null,
    };
    let keys = sanitize_string_list(
        prop(src, "extra_allowed_body_keys"),
        false,
        is_safe_body_key,
        64,
    );
    let mimes: Vec<String> = sanitize_string_list(
        prop(src, "extra_decodable_text_mimes"),
        true,
        is_safe_mime,
        64,
    )
    .into_iter()
    .filter(|m| m != "image/svg+xml" && !m.starts_with("image/"))
    .collect();
    json!({
        "extra_allowed_body_keys": keys,
        "max_acp_prompt_text_bytes": max,
        "prompt_overflow_policy": policy,
        "extra_decodable_text_mimes": mimes,
    })
}

/// gemini/waf-prompt-sanitizer.mjs:3099 `parseLineGlobPattern(pattern).isEmptyMatch` for a non-empty string:
/// every segment empty ⇔ the pattern is only `*` (any escape or literal adds a character).
fn glob_is_empty_match(pattern: &str) -> bool {
    pattern.is_empty() || pattern.chars().all(|c| c == '*')
}

/// Shared by the Gemini WAF (waf-prompt-sanitizer.mjs:3563) and Anthropic brand sanitizer
/// (anthropic-brand-sanitizer.mjs:337) custom-rule normalizers; they differ only in the id prefix.
fn normalize_custom_rules(raw: Js<'_>, prefix: &str) -> Value {
    let Some(Value::Array(items)) = raw else {
        return json!([]);
    };
    let mut explicit = HashSet::new();
    for item in items {
        if let Some(id) = as_str(prop(Some(item), "id")) {
            let tid = js_trim(id);
            if !tid.is_empty() && utf16_len(tid) <= 64 && is_rule_id(tid) {
                explicit.insert(tid.to_owned());
            }
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut auto_seq = 1u64;
    let mut out = Vec::new();
    for item in items {
        if out.len() >= 64 {
            break;
        }
        let it = Some(item);
        if plain_object(it).is_none() {
            continue;
        }
        let pattern = as_str(prop(it, "pattern")).unwrap_or("");
        if pattern.is_empty() || utf16_len(pattern) > 8192 || glob_is_empty_match(pattern) {
            continue;
        }
        let mut id = String::new();
        if let Some(raw_id) = as_str(prop(it, "id")) {
            let tid = js_trim(raw_id);
            if !tid.is_empty() && utf16_len(tid) <= 64 && is_rule_id(tid) && !seen.contains(tid) {
                id = tid.to_owned();
            }
        }
        if id.is_empty() {
            while explicit.contains(&format!("{prefix}{auto_seq}"))
                || seen.contains(&format!("{prefix}{auto_seq}"))
            {
                auto_seq += 1;
            }
            id = format!("{prefix}{auto_seq}");
            auto_seq += 1;
        }
        seen.insert(id.clone());
        let label = as_str(prop(it, "label"))
            .map(|l| utf16_prefix(js_trim(l), 128).to_owned())
            .unwrap_or_default();
        let scope = one_of(
            as_str(prop(it, "scope")),
            &["all", "prompt", "tools"],
            "all",
        );
        let replacement = as_str(prop(it, "replacement"))
            .map(|r| utf16_prefix(r, 16_384).to_owned())
            .unwrap_or_default();
        out.push(json!({
            "id": id,
            "label": label,
            "enabled": not_false(prop(it, "enabled")),
            "scope": scope,
            "pattern": pattern,
            "replacement": replacement,
        }));
    }
    Value::Array(out)
}

/// gemini/waf-prompt-sanitizer.mjs:3563 `normalizeGeminiWafSanitizerConfig`.
pub fn normalize_gemini_waf_sanitizer_config(raw: Js<'_>) -> Value {
    let src = raw.filter(|v| plain_object(Some(v)).is_some());
    let ctf = one_of(
        as_str(prop(src, "strip_ctf_policy")),
        &["auto", "harness_only", "all", "off"],
        "auto",
    );
    let data_url = one_of(
        as_str(prop(src, "text_data_url_mode")),
        &["attach", "omit", "keep"],
        "attach",
    );
    json!({
        "enabled": not_false(prop(src, "enabled")),
        "strip_billing_headers": not_false(prop(src, "strip_billing_headers")),
        "strip_ctf_policy": ctf,
        "rewrite_agent_guidelines": not_false(prop(src, "rewrite_agent_guidelines")),
        "rewrite_codemode": not_false(prop(src, "rewrite_codemode")),
        "text_data_url_mode": data_url,
        "sanitize_tools_description": not_false(prop(src, "sanitize_tools_description")),
        "custom_rules": normalize_custom_rules(prop(src, "custom_rules"), "waf-rule-"),
    })
}

// ---------------------------------------------------------------- anthropic

pub const DEFAULT_CONTEXT_LIMIT_TOKENS: u64 = 970_000;
pub const LEGACY_DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS: u64 = 1_000_000;
pub const DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS: u64 = DEFAULT_CONTEXT_LIMIT_TOKENS;
pub const MAX_ANTHROPIC_MAX_CONTEXT_TOKENS: u64 = 100_000_000;

pub fn normalize_context_limit_config(raw: Js<'_>, legacy_anthropic: Js<'_>) -> Value {
    let src = raw.filter(|v| plain_object(Some(v)).is_some());
    let legacy_src = legacy_anthropic.filter(|v| plain_object(Some(v)).is_some());
    let legacy_max = as_num(prop(legacy_src, "max_context_tokens")).and_then(|v| {
        (is_safe_integer(v) && (0.0..=MAX_ANTHROPIC_MAX_CONTEXT_TOKENS as f64).contains(&v))
            .then_some(v as u64)
    });

    if src.is_none() {
        let (action, threshold_tokens) = match legacy_max {
            Some(0) => ("off", 0),
            Some(LEGACY_DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS) | None => {
                ("block", DEFAULT_CONTEXT_LIMIT_TOKENS)
            }
            Some(custom) => ("block", custom),
        };
        return json!({
            "action": action,
            "threshold_tokens": threshold_tokens,
        });
    }

    let threshold_tokens = match as_num(prop(src, "threshold_tokens")) {
        Some(v)
            if is_safe_integer(v)
                && (0.0..=MAX_ANTHROPIC_MAX_CONTEXT_TOKENS as f64).contains(&v) =>
        {
            v as u64
        }
        _ => match legacy_max {
            Some(0) => 0,
            Some(LEGACY_DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS) | None => {
                DEFAULT_CONTEXT_LIMIT_TOKENS
            }
            Some(custom) => custom,
        },
    };
    let default_action = if threshold_tokens == 0 {
        "off"
    } else {
        "block"
    };
    let action = one_of(
        as_str(prop(src, "action")),
        &["off", "observe", "block", "compress"],
        default_action,
    );
    json!({
        "action": action,
        "threshold_tokens": threshold_tokens,
    })
}

/// protocol/anthropic-brand-sanitizer.mjs:337 `normalizeAnthropicBrandSanitizerConfig`.
pub fn normalize_anthropic_brand_sanitizer_config(raw: Js<'_>) -> Value {
    let src = raw.filter(|v| plain_object(Some(v)).is_some());
    let enabled = is_true(prop(src, "enabled"));
    let scrub_third_party_agent_headers = match prop(src, "scrub_third_party_agent_headers") {
        Some(Value::Bool(b)) => *b,
        _ => enabled,
    };
    let mode = one_of(
        as_str(prop(src, "replacement_mode")),
        &["claude", "blank"],
        "claude",
    );
    json!({
        "enabled": enabled,
        "scrub_third_party_agent_headers": scrub_third_party_agent_headers,
        "replacement_mode": mode,
        "clean_competitor_brands": not_false(prop(src, "clean_competitor_brands")),
        "clean_open_source_models": not_false(prop(src, "clean_open_source_models")),
        "sanitize_tools_description": not_false(prop(src, "sanitize_tools_description")),
        "custom_rules": normalize_custom_rules(prop(src, "custom_rules"), "brand-rule-"),
    })
}

pub const MAX_ANTHROPIC_THINKING_SIGNATURES: usize = 2048;
pub const MAX_ANTHROPIC_THINKING_SIGNATURE_CHARS: usize = 32_768;
pub const MAX_ANTHROPIC_THINKING_SIGNATURE_ACCOUNT_IDS: usize = 512;
pub const MAX_ANTHROPIC_THINKING_SIGNATURE_ACCOUNT_ID_CHARS: usize = 128;

pub fn is_valid_anthropic_thinking_signature(sig: &str) -> bool {
    !sig.is_empty()
        && sig.chars().count() <= MAX_ANTHROPIC_THINKING_SIGNATURE_CHARS
        && !sig.bytes().any(|b| b <= 0x1f || b == 0x7f)
        && !sig.chars().any(char::is_whitespace)
}

pub fn is_valid_anthropic_thinking_signature_account_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= MAX_ANTHROPIC_THINKING_SIGNATURE_ACCOUNT_ID_CHARS
        && !id.bytes().any(|b| b <= 0x1f || b == 0x7f)
        && !id.chars().any(char::is_whitespace)
}

pub fn normalize_anthropic_thinking_signature_pool(raw: Js<'_>) -> Value {
    let src = raw.filter(|v| plain_object(Some(v)).is_some());
    let enabled = is_true(prop(src, "enabled"));
    let is_compat_mode = prop(src, "mode")
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("compat"));
    let zero_inject_only = is_true(prop(src, "zero_inject_only"));
    let mut signatures: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Some(Value::Array(items)) = prop(src, "signatures") {
        for item in items {
            if signatures.len() >= MAX_ANTHROPIC_THINKING_SIGNATURES {
                break;
            }
            let Some(raw_sig) = item.as_str() else {
                continue;
            };
            let trimmed = raw_sig.trim();
            if !is_valid_anthropic_thinking_signature(trimmed) {
                continue;
            }
            if seen.insert(trimmed.to_owned()) {
                signatures.push(trimmed.to_owned());
            }
        }
    }
    let mut account_ids: Vec<String> = Vec::new();
    let mut seen_accounts = std::collections::HashSet::new();
    if let Some(Value::Array(items)) = prop(src, "account_ids") {
        for item in items {
            if account_ids.len() >= MAX_ANTHROPIC_THINKING_SIGNATURE_ACCOUNT_IDS {
                break;
            }
            let Some(raw_id) = item.as_str() else {
                continue;
            };
            let trimmed = raw_id.trim();
            if !is_valid_anthropic_thinking_signature_account_id(trimmed) {
                continue;
            }
            if seen_accounts.insert(trimmed.to_owned()) {
                account_ids.push(trimmed.to_owned());
            }
        }
    }
    let mut obj = serde_json::Map::new();
    obj.insert("enabled".to_owned(), Value::Bool(enabled));
    if is_compat_mode {
        obj.insert("mode".to_owned(), Value::String("compat".to_owned()));
    }
    if zero_inject_only {
        obj.insert("zero_inject_only".to_owned(), Value::Bool(true));
    }
    obj.insert(
        "signatures".to_owned(),
        Value::Array(signatures.into_iter().map(Value::String).collect()),
    );
    obj.insert(
        "account_ids".to_owned(),
        Value::Array(account_ids.into_iter().map(Value::String).collect()),
    );
    Value::Object(obj)
}

/// protocol/anthropic-brand-sanitizer.mjs:428 `normalizeAnthropicRouting`.
pub fn normalize_anthropic_routing(raw: Js<'_>) -> Value {
    let src = raw.filter(|v| plain_object(Some(v)).is_some());
    let mut out = spread(src);
    let mut bs = normalize_anthropic_brand_sanitizer_config(prop(src, "brand_sanitizer"));
    let third_party_system_prompt_scrub = match prop(src, "third_party_system_prompt_scrub") {
        Some(Value::Bool(b)) => {
            if let Some(obj) = bs.as_object_mut() {
                obj.insert("scrub_third_party_agent_headers".into(), Value::Bool(*b));
            }
            *b
        }
        _ => bs
            .get("scrub_third_party_agent_headers")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    let max_context_tokens = match as_num(prop(src, "max_context_tokens")) {
        Some(v)
            if is_safe_integer(v)
                && (0.0..=MAX_ANTHROPIC_MAX_CONTEXT_TOKENS as f64).contains(&v) =>
        {
            let n = v as u64;
            if n == LEGACY_DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS {
                DEFAULT_CONTEXT_LIMIT_TOKENS
            } else {
                n
            }
        }
        _ => DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS,
    };
    set(&mut out, "brand_sanitizer", bs);
    set(
        &mut out,
        "third_party_system_prompt_scrub",
        Value::Bool(third_party_system_prompt_scrub),
    );
    set(&mut out, "max_context_tokens", json!(max_context_tokens));
    let tsp = normalize_anthropic_thinking_signature_pool(prop(src, "thinking_signature_pool"));
    set(&mut out, "thinking_signature_pool", tsp);
    Value::Object(out)
}

// ---------------------------------------------------------------- pool (pool/pool-scheduler.mjs:102)

fn clamp_number(value: Js<'_>, fallback: f64, min: f64, max: f64) -> f64 {
    if is_nullish(value) || eq_str(value, "") {
        return fallback;
    }
    let n = to_number(value);
    if !n.is_finite() {
        return fallback;
    }
    js_min(max, js_max(min, math_round(n)))
}

fn session_limit(value: Js<'_>, min: f64) -> Value {
    match as_num(value) {
        Some(x) if is_integer(x) && x >= min && x <= 20.0 => number(x),
        _ => Value::Null,
    }
}

/// pool/pool-scheduler.mjs:102 `normalizePoolRouting`.
pub fn normalize_pool_routing(pool: Js<'_>) -> Value {
    let mut next = if object_like(pool) {
        spread(pool)
    } else {
        Obj::new()
    };
    for k in [
        "max_waiters_per_account",
        "circuit_failure_threshold",
        "circuit_open_ms",
        "fresh_account_isolation_ms",
        "family_affinity_first",
    ] {
        delete(&mut next, k);
    }
    let strategy = normalize_strategy(next.get("strategy"), "balanced");
    set(&mut next, "strategy", s(&strategy));
    let mps = session_limit(next.get("max_primary_sessions"), 1.0);
    set(&mut next, "max_primary_sessions", mps);
    let msub = session_limit(next.get("max_subagents_per_session"), 0.0);
    set(&mut next, "max_subagents_per_session", msub);
    let saf = not_false(next.get("session_affinity_first"));
    set(&mut next, "session_affinity_first", Value::Bool(saf));
    let frm = not_false(next.get("fable_requires_max"));
    set(&mut next, "fable_requires_max", Value::Bool(frm));
    let kp = is_true(next.get("keep_pin_on_model_gate"));
    set(&mut next, "keep_pin_on_model_gate", Value::Bool(kp));
    let rp = not_false(next.get("reset_priority"));
    set(&mut next, "reset_priority", Value::Bool(rp));
    let qm = clamp_number(next.get("queue_max"), 50.0, 1.0, 999.0);
    set(&mut next, "queue_max", number(qm));
    let fw = clamp_number(
        next.get("fallback_wait_timeout_ms"),
        30_000.0,
        1_000.0,
        300_000.0,
    );
    set(&mut next, "fallback_wait_timeout_ms", number(fw));
    if next.contains_key("unbound_idle_first_window_seconds") {
        let v = next.get("unbound_idle_first_window_seconds");
        if matches!(v, Some(Value::Null)) || eq_str(v, "") {
            delete(&mut next, "unbound_idle_first_window_seconds");
        } else {
            let w = clamp_number(v, 300.0, 0.0, 86_400.0);
            set(&mut next, "unbound_idle_first_window_seconds", number(w));
        }
    }
    Value::Object(next)
}

// ---------------------------------------------------------------- vm (vm/machine-spec.mjs:217)

const VM_MEMORY_OPTIONS: [&str; 9] = ["256m", "512m", "1g", "1536m", "2g", "3g", "4g", "8g", "16g"];
const VM_KERNELS: [&str; 5] = [
    "ubuntu-24.04",
    "debian-12",
    "archlinux",
    "fedora-41",
    "crag-debian13",
];
const VM_REGIONS: [&str; 7] = [
    "auto",
    "us-west",
    "us-central",
    "us-east",
    "eu-west",
    "ap-east",
    "ap-southeast",
];
const VM_LOCALES: [&str; 4] = ["en_US.UTF-8", "zh_CN.UTF-8", "ja_JP.UTF-8", "C.UTF-8"];
const VM_CPU_MODELS: [&str; 6] = [
    "host",
    "qemu64",
    "Skylake-Client-v4",
    "Cascadelake-Server-v5",
    "EPYC-v4",
    "Haswell-noTSX-IBRS",
];
const SMBIOS_DEFAULTS: [(&str, &str); 4] = [
    ("manufacturer", "Dell Inc."),
    ("product", "OptiPlex 7090"),
    ("version", "1.0"),
    ("family", "OptiPlex"),
];

fn normalize_kernel_value(v: &str) -> &str {
    let raw = js_trim(v);
    if raw == "debian-13" {
        "crag-debian13"
    } else {
        raw
    }
}

fn int_in_range(v: Js<'_>, min: f64, max: f64) -> Option<f64> {
    as_num(v).filter(|x| is_integer(*x) && *x >= min && *x <= max)
}

fn smbios_ok(v: &str) -> bool {
    utf16_len(v) <= 64 && !v.contains(',') && v.chars().all(|c| (0x20..=0x7e).contains(&(c as u32)))
}

fn mac_oui_ok(v: Js<'_>) -> bool {
    let raw = to_js_string_or_empty(v);
    let raw = js_trim(&raw);
    let b = raw.as_bytes();
    if b.len() != 8 || b[2] != b':' || b[5] != b':' {
        return false;
    }
    if ![0, 1, 3, 4, 6, 7].iter().all(|i| b[*i].is_ascii_hexdigit()) {
        return false;
    }
    u8::from_str_radix(&raw[0..2], 16).is_ok_and(|first| first & 1 == 0)
}
/// `routing.vm.default_computer_os` when absent or legacy/invalid.
pub const DEFAULT_COMPUTER_OS: &str = "linux";

/// 3-OS emulation is retired: only `"linux"` is valid (`None` otherwise).
pub fn normalize_computer_os(raw: Option<&str>) -> Option<&'static str> {
    match js_lower(js_trim(raw?)).as_str() {
        "linux" => Some("linux"),
        _ => None,
    }
}

/// vm/machine-spec.mjs:217 `normalizeVmConfig`.
pub fn normalize_vm_config(raw: Js<'_>) -> Value {
    let src = raw.filter(|v| plain_object(Some(v)).is_some());
    let g = |k: &str| prop(src, k);
    let default_platform = one_of(
        as_str(g("default_platform")),
        &["anthropic", "openai"],
        "anthropic",
    );
    let normalized_kernel = match as_str(g("default_kernel")) {
        Some(k) if VM_KERNELS.contains(&normalize_kernel_value(k)) => {
            normalize_kernel_value(k).to_owned()
        }
        _ => "ubuntu-24.04".to_owned(),
    };
    let default_kernel = if default_platform == "openai" && normalized_kernel == "crag-debian13" {
        "ubuntu-24.04".to_owned()
    } else {
        normalized_kernel
    };
    let raw_dataplane = one_of(as_str(g("default_dataplane")), &["wrap", "crag"], "wrap");
    let default_dataplane = if default_platform == "openai" {
        "wrap"
    } else if default_kernel == "crag-debian13" {
        "crag"
    } else {
        raw_dataplane
    };
    let default_region = match as_str(g("default_region")) {
        Some(r) if VM_REGIONS.contains(&js_trim(r)) => js_trim(r).to_owned(),
        _ => "auto".to_owned(),
    };
    let default_locale = match as_str(g("default_locale")) {
        Some(l) if VM_LOCALES.contains(&js_trim(l)) => js_trim(l).to_owned(),
        _ => "en_US.UTF-8".to_owned(),
    };
    let mem_probe = js_lower(js_trim(&to_js_string_or_empty(g("memory"))));
    let memory = if VM_MEMORY_OPTIONS.contains(&mem_probe.as_str()) {
        js_lower(js_trim(&to_js_string(g("memory"))))
    } else {
        "512m".to_owned()
    };
    let vcpus = int_in_range(g("vcpus"), 1.0, 16.0).unwrap_or(2.0);
    let disk_gb = int_in_range(g("disk_gb"), 1.0, 200.0).unwrap_or(1.0);
    let cpu_model = match as_str(g("cpu_model")) {
        Some(c) if VM_CPU_MODELS.contains(&c) => c,
        _ => "host",
    };
    let default_runtime = one_of(as_str(g("default_runtime")), &["docker", "kvm"], "docker");
    let default_computer_os =
        normalize_computer_os(as_str(g("default_computer_os"))).unwrap_or(DEFAULT_COMPUTER_OS);
    let mac_oui = if mac_oui_ok(g("mac_oui")) {
        js_lower(js_trim(&to_js_string(g("mac_oui"))))
    } else {
        "52:54:00".to_owned()
    };
    let allow_tcg = match g("allow_tcg") {
        Some(Value::Bool(b)) => *b,
        _ => false,
    };
    let smbios_src = g("smbios").filter(|v| plain_object(Some(v)).is_some());
    let mut smbios = Obj::new();
    for (key, def) in SMBIOS_DEFAULTS {
        let v = match as_str(prop(smbios_src, key)) {
            Some(v) if smbios_ok(v) && !v.is_empty() => v,
            _ => def,
        };
        smbios.insert(key.to_owned(), s(v));
    }
    json!({
        "default_platform": default_platform,
        "default_dataplane": default_dataplane,
        "default_runtime": default_runtime,
        "default_computer_os": default_computer_os,
        "default_kernel": default_kernel,
        "default_region": default_region,
        "default_locale": default_locale,
        "memory": memory,
        "vcpus": number(vcpus),
        "disk_gb": number(disk_gb),
        "cpu_model": cpu_model,
        "smbios": smbios,
        "mac_oui": mac_oui,
        "allow_tcg": allow_tcg,
    })
}

// ---------------------------------------------------------------- dead slot reap (vm/dead-slot-reaper.mjs:191)

fn as_bool(v: Js<'_>, fallback: bool) -> bool {
    if is_nullish(v) {
        return fallback;
    }
    if let Some(Value::Bool(b)) = v {
        return *b;
    }
    match js_lower(js_trim(&to_js_string(v))).as_str() {
        "true" | "1" | "yes" | "on" => true,
        "false" | "0" | "no" | "off" => false,
        _ => fallback,
    }
}

fn clamp_seconds(v: Js<'_>, min: f64, max: f64, fallback: f64) -> f64 {
    let n = to_number(v);
    if !n.is_finite() || n <= 0.0 {
        return fallback;
    }
    let c = js_min(max, js_max(min, n));
    if c >= 1.0 { math_round(c) } else { c }
}

/// vm/dead-slot-reaper.mjs:191 `normalizeDeadSlotReapConfig`.
pub fn normalize_dead_slot_reap_config(raw: Js<'_>) -> Value {
    let src = if object_like(raw) { raw } else { None };
    let g = |k: &str| match src {
        Some(Value::Object(m)) => m.get(k),
        _ => None,
    };
    json!({
        "enabled": as_bool(g("enabled"), true),
        "delay_sec": number(clamp_seconds(g("delay_sec"), 0.01, 30.0 * 86_400.0, 3600.0)),
        "scan_interval_sec": number(clamp_seconds(g("scan_interval_sec"), 0.01, 3600.0, 30.0)),
    })
}

// ---------------------------------------------------------------- daily session gate (pool/daily-session-gate.mjs:98)

pub const DAILY_SESSION_TIERS: [&str; 6] =
    ["default", "pro", "max_5x", "max_20x", "team", "enterprise"];

fn normalize_limit_int(v: Js<'_>) -> f64 {
    match as_num(v) {
        Some(x) if is_integer(x) && (0.0..=100_000.0).contains(&x) => x,
        _ => 0.0,
    }
}

/// pool/daily-session-gate.mjs:98 `normalizeDailySessionGate`.
pub fn normalize_daily_session_gate(raw: Js<'_>) -> Value {
    let src = raw.filter(|v| plain_object(Some(v)).is_some());
    let tier_map = |key: &str| {
        let limits_src = prop(src, key).filter(|v| plain_object(Some(v)).is_some());
        let mut limits = Obj::new();
        for tier in DAILY_SESSION_TIERS {
            limits.insert(
                tier.to_owned(),
                number(normalize_limit_int(prop(limits_src, tier))),
            );
        }
        limits
    };
    let limits = tier_map("tier_limits");
    let hourly = tier_map("hourly_tier_limits");
    let tz = valid_timezone(prop(src, "reset_timezone"));
    json!({
        "enabled": is_true(prop(src, "enabled")),
        "reset_timezone": if tz.is_empty() { "UTC".to_owned() } else { tz },
        "tier_limits": limits,
        "hourly_tier_limits": hourly,
    })
}

// ---------------------------------------------------------------- batch group (pool/batch-group.mjs:40)

fn pos_int(v: Js<'_>, fallback: f64, min: f64) -> f64 {
    let n = to_number(v);
    if n.is_finite() && n >= min {
        n.floor()
    } else {
        fallback
    }
}

fn or_if_falsy(x: f64, alt: f64) -> f64 {
    if x == 0.0 || x.is_nan() { alt } else { x }
}

/// pool/batch-group.mjs:40 `mergeBatchGroupConfig`.
pub fn merge_batch_group_config(raw: Js<'_>) -> Value {
    let src = if object_like(raw) { raw } else { None };
    let g = |k: &str| match src {
        Some(Value::Object(m)) => m.get(k),
        _ => None,
    };
    let keys: Vec<Value> = match g("keys") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|it| to_js_string(Some(it)))
            .filter(|k| !k.is_empty())
            .map(Value::String)
            .collect(),
        _ => Vec::new(),
    };
    json!({
        "enabled": is_true(g("enabled")),
        "enabled_for_all": is_true(g("enabled_for_all")),
        "keys": keys,
        "min": number(or_if_falsy(pos_int(g("min"), 1.0, 1.0), 1.0)),
        "max": number(pos_int(g("max"), 0.0, 0.0)),
        "per_member_concurrency": number(or_if_falsy(pos_int(g("per_member_concurrency"), 3.0, 1.0), 1.0)),
        "idle_ttl_s": number(or_if_falsy(pos_int(g("idle_ttl_s"), 900.0, 1.0), 900.0)),
        "observe": is_true(g("observe")),
    })
}

// ---------------------------------------------------------------- redaction (redaction/policy.mjs:102)

const REDACTION_FIELDS: [&str; 8] = [
    "enabled",
    "secrets",
    "personal",
    "words",
    "wordsAnyCase",
    "rules",
    "kinds",
    "allow",
];
const REDACTION_KINDS: [&str; 10] = [
    "ssn", "passport", "iban", "birthday", "mac", "serial", "home", "userhost", "ip", "bucket",
];

fn clean_words(words: Js<'_>, field: &str) -> Result<Vec<Value>, String> {
    let Some(Value::Array(items)) = words else {
        return Err(format!("redaction.{field} must be a list"));
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut total = 0usize;
    for raw in items {
        let Value::String(raw) = raw else {
            return Err(format!("redaction.{field} entries must be strings"));
        };
        let word = js_trim(raw);
        if word.is_empty() || seen.contains(word) {
            continue;
        }
        let bytes = word.len();
        if bytes > 1024 {
            return Err(format!("redaction.{field} entry exceeds 1 KiB"));
        }
        total += bytes;
        if total > 64 * 1024 || out.len() >= 256 {
            return Err(format!("redaction.{field} exceeds its limit"));
        }
        seen.insert(word.to_owned());
        out.push(s(word));
    }
    Ok(out)
}

fn or_empty_list(v: Js<'_>) -> Js<'_> {
    static EMPTY: Value = Value::Array(Vec::new());
    if truthy(v) { v } else { Some(&EMPTY) }
}

/// redaction/policy.mjs:102 `normalizeRedaction` (lenient load form, `strict: false`).
pub fn normalize_redaction(value: Js<'_>) -> Result<Value, String> {
    if is_nullish(value) {
        return Ok(json!({
            "enabled": false, "secrets": true, "personal": true, "words": [], "wordsAnyCase": false,
            "rules": [], "kinds": {}, "allow": [],
        }));
    }
    let Some(m) = plain_object(value) else {
        return Err("redaction must be an object".to_owned());
    };
    for key in keys(m) {
        if !REDACTION_FIELDS.contains(&key.as_str()) {
            return Err(format!("unknown redaction field {key}"));
        }
    }
    let flag = |k: &str| match m.get(k) {
        Some(Value::Bool(b)) => Ok(*b),
        _ => Err(format!("redaction.{k} must be boolean")),
    };
    let enabled = flag("enabled")?;
    let secrets = flag("secrets")?;
    let personal = flag("personal")?;
    let any_case = m.get("wordsAnyCase");
    if !is_nullish(any_case) && !matches!(any_case, Some(Value::Bool(_))) {
        return Err("redaction.wordsAnyCase must be boolean".to_owned());
    }
    let words = clean_words(or_empty_list(m.get("words")), "words")?;
    let rules_src = or_empty_list(m.get("rules"));
    let Some(Value::Array(rule_items)) = rules_src else {
        return Err("redaction.rules must be a list".to_owned());
    };
    if rule_items.len() > 32 {
        return Err("redaction.rules exceeds 32".to_owned());
    }
    let mut rules = Vec::new();
    for rule in rule_items {
        let Some(r) = plain_object(Some(rule)) else {
            return Err("redaction.rules entry is invalid".to_owned());
        };
        let field = |k: &str| match r.get(k) {
            None | Some(Value::Null) => String::new(),
            v => to_js_string(v),
        };
        let kind = field("kind");
        let prefix = js_trim(&field("prefix")).to_owned();
        let regex = js_trim(&field("regex")).to_owned();
        if !prefix.is_empty() && !regex.is_empty() {
            return Err("a redaction rule has a prefix or a regex, not both".to_owned());
        }
        if prefix.is_empty() && regex.is_empty() {
            continue;
        }
        rules.push(json!({ "kind": kind, "prefix": prefix, "regex": regex }));
    }
    let kinds = match m.get("kinds") {
        None | Some(Value::Null) => Obj::new(),
        Some(Value::Object(k)) => {
            let mut out = Obj::new();
            for key in keys(k) {
                if !REDACTION_KINDS.contains(&key.as_str()) {
                    return Err(format!("unknown redaction kind {key}"));
                }
                match k.get(&key) {
                    Some(Value::Bool(b)) => {
                        out.insert(key, Value::Bool(*b));
                    }
                    _ => return Err(format!("redaction.kinds.{key} must be boolean")),
                }
            }
            out
        }
        Some(_) => return Err("redaction.kinds must be an object".to_owned()),
    };
    let allow = clean_words(or_empty_list(m.get("allow")), "allow")?;
    if enabled && !secrets && !personal && words.is_empty() && rules.is_empty() {
        return Err("redaction.enabled requires secrets, personal, words, or rules".to_owned());
    }
    Ok(json!({
        "enabled": enabled,
        "secrets": secrets,
        "personal": personal,
        "words": words,
        "wordsAnyCase": is_true(any_case),
        "rules": rules,
        "kinds": kinds,
        "allow": allow,
    }))
}

// ---------------------------------------------------------------- compatibility (gemini/inbound-system-policy.mjs:121)

pub fn normalize_craggemini_system_placement(v: Js<'_>) -> &'static str {
    let raw = as_str(v).map(|x| js_lower(js_trim(x))).unwrap_or_default();
    match raw.as_str() {
        "system_prompt_append" | "system" | "append" | "system_instruction" => {
            "system_prompt_append"
        }
        _ => "contents",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_config_default_computer_os_coerces_legacy_values_to_linux() {
        let pick = |raw: Value| normalize_vm_config(Some(&raw))["default_computer_os"].clone();
        assert_eq!(normalize_vm_config(None)["default_computer_os"], "linux");
        assert_eq!(pick(json!({})), "linux");
        assert_eq!(pick(json!({"default_computer_os": "darwin"})), "linux");
        assert_eq!(pick(json!({"default_computer_os": "macos"})), "linux");
        assert_eq!(pick(json!({"default_computer_os": " Linux "})), "linux");
        assert_eq!(pick(json!({"default_computer_os": "win32"})), "linux");
        assert_eq!(pick(json!({"default_computer_os": "windows"})), "linux");
        assert_eq!(pick(json!({"default_computer_os": "auto"})), "linux");
        assert_eq!(pick(json!({"default_computer_os": "beos"})), "linux");
        assert_eq!(pick(json!({"default_computer_os": 3})), "linux");
    }

    #[test]
    fn account_cap_matches_gateway_defaults_and_legacy_switch_budget() {
        assert_eq!(max_accounts_per_request(None), 4.0);
        for (failover, expected) in [
            (json!({"max_account_switches":0}), 1.0),
            (json!({"max_account_switches":5}), 6.0),
            (json!({"max_account_switches":30}), 16.0),
            (
                json!({"max_accounts_per_request":3,"max_account_switches":5}),
                3.0,
            ),
            (json!({"max_accounts_per_request":99}), 16.0),
        ] {
            assert_eq!(max_accounts_per_request(Some(&failover)), expected);
        }
    }

    #[test]
    fn gemini_routing_strategy_is_optional_and_normalizes_aliases_and_inherit() {
        assert_eq!(
            normalize_gemini_routing(None)["pool"]["strategy"],
            Value::Null
        );
        for raw in [
            json!(null),
            json!(""),
            json!("inherit"),
            json!(" InHeRiT "),
            json!("bogus"),
            json!(123),
        ] {
            let norm = normalize_gemini_routing(Some(&json!({ "pool": { "strategy": raw } })));
            assert_eq!(norm["pool"]["strategy"], Value::Null, "raw={raw}");
        }
        for (raw, expected) in [
            (json!("fill"), json!("fill")),
            (json!(" FILL "), json!("fill")),
            (json!("cache_first"), json!("cache_first")),
            (json!("balanced"), json!("balanced")),
            (json!("round_robin"), json!("balanced")),
            (json!("least_inflight_swrr"), json!("balanced")),
        ] {
            let norm = normalize_gemini_routing(Some(&json!({ "pool": { "strategy": raw } })));
            assert_eq!(norm["pool"]["strategy"], expected, "raw={raw}");
        }
    }

    #[test]
    fn pool_routing_unbound_idle_first_clamps_with_300_fallback() {
        let omitted = normalize_pool_routing(Some(&json!({ "strategy": "cache_first" })));
        assert_eq!(omitted.get("unbound_idle_first_window_seconds"), None);

        let cleared =
            normalize_pool_routing(Some(&json!({ "unbound_idle_first_window_seconds": null })));
        assert_eq!(cleared.get("unbound_idle_first_window_seconds"), None);

        let invalid =
            normalize_pool_routing(Some(&json!({ "unbound_idle_first_window_seconds": "bad" })));
        assert_eq!(
            invalid.get("unbound_idle_first_window_seconds"),
            Some(&json!(300))
        );

        let zero = normalize_pool_routing(Some(&json!({ "unbound_idle_first_window_seconds": 0 })));
        assert_eq!(
            zero.get("unbound_idle_first_window_seconds"),
            Some(&json!(0))
        );
    }

    #[test]
    fn anthropic_routing_defaults_brand_scrub_off_and_normalizes_context_limit() {
        let def = normalize_anthropic_routing(None);
        assert_eq!(def["brand_sanitizer"]["enabled"], json!(false));
        assert_eq!(
            def["brand_sanitizer"]["scrub_third_party_agent_headers"],
            json!(false)
        );
        assert_eq!(def["third_party_system_prompt_scrub"], json!(false));
        assert_eq!(
            def["max_context_tokens"],
            json!(DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS)
        );

        let opt_in = normalize_anthropic_routing(Some(&json!({
            "third_party_system_prompt_scrub": true,
            "max_context_tokens": 0
        })));
        assert_eq!(opt_in["brand_sanitizer"]["enabled"], json!(false));
        assert_eq!(
            opt_in["brand_sanitizer"]["scrub_third_party_agent_headers"],
            json!(true)
        );
        assert_eq!(opt_in["third_party_system_prompt_scrub"], json!(true));
        assert_eq!(opt_in["max_context_tokens"], json!(0));

        let top_override_off = normalize_anthropic_routing(Some(&json!({
            "third_party_system_prompt_scrub": false,
            "brand_sanitizer": {
                "enabled": true,
                "scrub_third_party_agent_headers": true
            }
        })));
        assert_eq!(
            top_override_off["brand_sanitizer"]["scrub_third_party_agent_headers"],
            json!(false)
        );
        assert_eq!(
            top_override_off["third_party_system_prompt_scrub"],
            json!(false)
        );

        let legacy_brand_on = normalize_anthropic_routing(Some(&json!({
            "brand_sanitizer": { "enabled": true }
        })));
        assert_eq!(legacy_brand_on["brand_sanitizer"]["enabled"], json!(true));
        assert_eq!(
            legacy_brand_on["brand_sanitizer"]["scrub_third_party_agent_headers"],
            json!(true)
        );
        assert_eq!(
            legacy_brand_on["third_party_system_prompt_scrub"],
            json!(true)
        );

        let explicit_disable = normalize_anthropic_routing(Some(&json!({
            "brand_sanitizer": {
                "enabled": true,
                "scrub_third_party_agent_headers": false
            },
            "max_context_tokens": -5
        })));
        assert_eq!(
            explicit_disable["brand_sanitizer"]["scrub_third_party_agent_headers"],
            json!(false)
        );
        assert_eq!(
            explicit_disable["third_party_system_prompt_scrub"],
            json!(false)
        );
        assert_eq!(
            explicit_disable["max_context_tokens"],
            json!(DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS)
        );
    }

    #[test]
    fn context_limit_config_migrates_legacy_defaults_and_preserves_custom_values() {
        assert_eq!(
            normalize_context_limit_config(None, None),
            json!({ "action": "block", "threshold_tokens": 970_000 })
        );
        assert_eq!(
            normalize_context_limit_config(None, Some(&json!({ "max_context_tokens": 1_000_000 }))),
            json!({ "action": "block", "threshold_tokens": 970_000 })
        );
        assert_eq!(
            normalize_context_limit_config(None, Some(&json!({ "max_context_tokens": 0 }))),
            json!({ "action": "off", "threshold_tokens": 0 })
        );
        assert_eq!(
            normalize_context_limit_config(None, Some(&json!({ "max_context_tokens": 850_000 }))),
            json!({ "action": "block", "threshold_tokens": 850_000 })
        );
        assert_eq!(
            normalize_context_limit_config(
                Some(&json!({ "action": "observe", "threshold_tokens": 950_000 })),
                Some(&json!({ "max_context_tokens": 1_000_000 }))
            ),
            json!({ "action": "observe", "threshold_tokens": 950_000 })
        );
        assert_eq!(
            normalize_context_limit_config(
                Some(&json!({ "action": "compress", "threshold_tokens": 970_000 })),
                None
            ),
            json!({ "action": "compress", "threshold_tokens": 970_000 })
        );
    }
}
