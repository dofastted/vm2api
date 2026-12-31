//! The health probe monitor (admin/health-probe.mjs `createHealthProbeMonitor`) and the pieces it
//! needs: `normalizeHealthProbeConfig`, `canonicalHealthModelKey`, target selection
//! (`selectHealthProbeTargets(ForModel)`, `slotAllowsModel`), probe-model resolution, the per-model
//! snapshot map with its views (`getSnapshot(s)`), and `decide` (the cache / fail-closed decision
//! the data plane asks before scheduling; the inbound shape match is gateway-proto's port).
//!
//! Real probes go through [`HealthWorld::run_chat`] — in vm2d, the in-process data plane entry with
//! the master key, `x-kin-vm` pin and `x-kin-health-real: 1` (Node `runVmTestChat` loopback). They
//! are strictly serial across models, slots and platforms (`enqueueSerial`). Google keeps Node's
//! bookkeeping (catalog, snapshots); its probe request is a [`HealthWorld`] call owned by G7.
//! OpenAI / Codex is scheduled and probed alongside Anthropic (`health-probe:openai`), using
//! [`HealthWorld::gpt_models`] for `all_models: true` expansion and [`HealthWorld::run_chat`].

use std::collections::HashMap;
use std::sync::Arc;

use gateway_proto::is_claude_56_model_id;
use parking_lot::Mutex;
use serde_json::{Value, json};
use vm2_sched_helpers::dataplane::model_policy::ModelPolicy;
use vm2_slotjobs::world::BoxFut;

use crate::js::{as_bool, clamp_int, iso_ms, number, path, present, string, trim, truthy};

pub const HEALTH_REAL_HEADER: &str = "x-kin-health-real";
pub const HEALTH_VIA_CACHE: &str = "health-cache";
pub const HEALTH_VIA_UNAVAILABLE: &str = "health_unavailable";
pub const PLATFORMS: [&str; 3] = ["anthropic", "openai", "google"];

const DEFAULT_PROBE_PROMPTS: [&str; 15] = [
    "hi", "hello", "ping", "pong", "test", "ok", "check", "alive", "ready", "status", "health",
    "健康", "你好", "测试", "在吗",
];
const DEFAULT_ANTHROPIC_MODEL: &str = "claude-haiku-4-5";
const DEFAULT_PROMPT: &str = "hello";
const DEFAULT_MAX_TOKENS: f64 = 64.0;
const DEFAULT_TIMEOUT_MS: f64 = 60_000.0;

/// `normalizeHealthPlatform(raw, fallback)`.
pub fn normalize_platform(raw: &str) -> &'static str {
    match trim(raw).to_lowercase().as_str() {
        "anthropic" | "claude" => "anthropic",
        "openai" | "gpt" | "codex" | "chatgpt" => "openai",
        "google" | "gemini" => "google",
        _ => "anthropic",
    }
}

fn utf16_prefix(s: &str, n: usize) -> String {
    vm2_core::jscompat_local::utf16_prefix(s, n).to_owned()
}

/// `String(x ?? fb).trim().slice(0, n) || fb`.
fn text_or(v: Option<&Value>, fb: &str, n: usize) -> String {
    let s = if present(v) { string(v) } else { fb.to_owned() };
    let t = utf16_prefix(trim(&s), n);
    if t.is_empty() { fb.to_owned() } else { t }
}

/// `String(x || '')`.
fn str_or_empty(v: Option<&Value>) -> String {
    if truthy(v) { string(v) } else { String::new() }
}

fn obj(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| matches!(v, Value::Object(_) | Value::Array(_)))
}

fn has_own(v: Option<&Value>, k: &str) -> bool {
    match v {
        Some(Value::Object(m)) => m.contains_key(k),
        _ => false,
    }
}

fn bare_model_id(raw: &str) -> String {
    let s = trim(raw);
    if s.is_empty() {
        return String::new();
    }
    s.split('/')
        .rfind(|p| !p.is_empty())
        .unwrap_or(s)
        .to_owned()
}

/// `canonicalizeDottedClaudeId(raw)`: `digit.digit` → `digit-digit` in a `claude-` id.
fn canonicalize_dotted_claude_id(s: &str) -> String {
    if !s.to_lowercase().starts_with("claude-") {
        return s.to_owned();
    }
    let c: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < c.len() {
        if c[i].is_ascii_digit()
            && c.get(i + 1) == Some(&'.')
            && c.get(i + 2).is_some_and(char::is_ascii_digit)
        {
            out.push(c[i]);
            out.push('-');
            i += 2;
            continue;
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

/// `stripClaudeCode1mSuffix` (one `[1m]`, case-insensitive).
fn strip_1m(s: &str) -> &str {
    vm2_sched_helpers::dataplane::model_policy::strip_claude_code_1m_suffix(s)
}

/// The cleaned / base ids of `parseAntigravityModelSpec` (gemini/model-catalog.mjs:346).
fn antigravity_spec(raw_id: &str) -> (String, String) {
    let raw = trim(raw_id);
    if raw.is_empty() {
        return (String::new(), String::new());
    }
    let mut work = raw.to_owned();
    if work.contains('/') {
        if let Some(tail) = work.split('/').rfind(|p| !p.is_empty()) {
            work = tail.to_owned();
        }
    }
    if work.to_lowercase().ends_with("[1m]") {
        work.truncate(work.len() - 4);
    }
    // canonicalizeAntigravityClaudeSlug
    {
        let s = trim(&work).to_owned();
        let has_ag = s.to_lowercase().starts_with("ag-");
        let core = if has_ag { &s[3..] } else { &s[..] };
        work = if core.to_lowercase().starts_with("claude-") {
            let n = canonicalize_dotted_claude_id_any(core);
            if has_ag { format!("{}{n}", &s[..3]) } else { n }
        } else {
            s
        };
    }
    // PAREN_EFFORT_RE = /\(([^()]+)\)$/
    if work.ends_with(')') {
        if let Some(open) = work.rfind('(') {
            let inner = &work[open + 1..work.len() - 1];
            if !inner.is_empty() && !inner.contains('(') && !inner.contains(')') {
                work.truncate(open);
            }
        }
    }
    for suf in ["-latest", "-thinking"] {
        if work.to_lowercase().ends_with(suf) && work.len() > suf.len() {
            work.truncate(work.len() - suf.len());
        }
    }
    let cleaned = work.clone();
    let mut base = cleaned.clone();
    const EFFORTS: [&str; 9] = [
        "minimal",
        "low",
        "medium",
        "high",
        "xhigh",
        "extra-high",
        "extra_high",
        "max",
        "ultra",
    ];
    let lower = cleaned.to_lowercase();
    if let Some(e) = EFFORTS
        .iter()
        .filter(|e| lower.ends_with(&format!("-{e}")))
        .max_by_key(|e| e.len())
    {
        let idx = cleaned.len() - e.len() - 1;
        if idx > 0 {
            base = cleaned[..idx].to_owned();
            if base.to_lowercase().ends_with("-thinking") && base.len() > 9 {
                base.truncate(base.len() - 9);
            }
        }
    }
    let stripped = base.strip_prefix("models/").unwrap_or(&base);
    let core = stripped
        .strip_prefix("ag-")
        .or_else(|| stripped.strip_prefix("AG-"))
        .unwrap_or(stripped);
    let is_claude_base = core.len() > 7
        && core.as_bytes()[..7].eq_ignore_ascii_case(b"claude-")
        && core.as_bytes()[7].is_ascii_alphanumeric();
    if is_claude_base && base.to_lowercase().ends_with("-thinking") && base.len() > 9 {
        base.truncate(base.len() - 9);
    }
    (cleaned, base)
}

fn canonicalize_dotted_claude_id_any(core: &str) -> String {
    let c: Vec<char> = core.chars().collect();
    let mut out = String::with_capacity(core.len());
    let mut i = 0;
    while i < c.len() {
        if c[i].is_ascii_digit()
            && c.get(i + 1) == Some(&'.')
            && c.get(i + 2).is_some_and(char::is_ascii_digit)
        {
            out.push(c[i]);
            out.push('-');
            i += 2;
            continue;
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

/// `canonicalHealthModelKey(platform, rawModel)`.
pub fn canonical_key(policy: &ModelPolicy, platform: &str, raw_model: &str) -> String {
    let p = normalize_platform(platform);
    let raw = trim(raw_model);
    if raw.is_empty() {
        return String::new();
    }
    if p == "google" {
        let stripped = strip_google_prefix(raw);
        let (cleaned, _) = antigravity_spec(stripped);
        let k = if cleaned.is_empty() {
            bare_model_id(stripped)
        } else {
            cleaned
        };
        return trim(&k).to_lowercase();
    }
    if p == "openai" {
        // resolveGptFastAlias: no GPT policy here (platform dropped) → plain bare id.
        return bare_model_id(raw).to_lowercase();
    }
    let bare = canonicalize_dotted_claude_id(strip_1m(&bare_model_id(raw)));
    if bare.is_empty() {
        return String::new();
    }
    if bare.to_lowercase() == "auto" {
        return "auto".into();
    }
    match policy.resolve_id(&bare) {
        Some(r) => trim(&r).to_lowercase(),
        None => bare.to_lowercase(),
    }
}

fn strip_google_prefix(raw: &str) -> &str {
    for p in ["google/", "gemini/"] {
        if raw
            .as_bytes()
            .get(..p.len())
            .is_some_and(|b| b.eq_ignore_ascii_case(p.as_bytes()))
        {
            return &raw[p.len()..];
        }
    }
    raw
}

/// `googleBaseModelKey(rawModel)`.
pub fn google_base_key(raw_model: &str) -> String {
    let raw = trim(raw_model);
    if raw.is_empty() {
        return String::new();
    }
    let stripped = strip_google_prefix(raw);
    let (cleaned, base) = antigravity_spec(stripped);
    let k = if !base.is_empty() {
        base
    } else if !cleaned.is_empty() {
        cleaned
    } else {
        bare_model_id(stripped)
    };
    trim(&k).to_lowercase()
}

/// `normalizeModelList(input, platform)`.
fn model_list(policy: &ModelPolicy, input: Option<&Value>, platform: Option<&str>) -> Vec<String> {
    let items: Vec<String> = match input {
        Some(Value::String(s)) => s.split([',', '，', '\n']).map(str::to_owned).collect(),
        Some(Value::Array(a)) => a.iter().map(|v| str_or_empty(Some(v))).collect(),
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for raw in items {
        let id = utf16_prefix(trim(&raw), 120);
        if id.is_empty() {
            continue;
        }
        let key = match platform {
            Some(p) => canonical_key(policy, p, &id),
            None => id
                .to_lowercase()
                .split('[')
                .next()
                .unwrap_or("")
                .trim()
                .to_owned(),
        };
        if key.is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(id);
    }
    out
}

fn platform_models(
    policy: &ModelPolicy,
    src: Option<&Value>,
    fallback: &[String],
    platform: &str,
) -> Vec<String> {
    if has_own(src, "models") {
        return model_list(policy, src.and_then(|s| s.get("models")), Some(platform));
    }
    if let Some(Value::String(m)) = src.and_then(|s| s.get("model")) {
        if !trim(m).is_empty() {
            return model_list(policy, Some(&json!([m])), Some(platform));
        }
    }
    model_list(policy, Some(&json!(fallback)), Some(platform))
}

fn vm_ids(input: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(a)) = input else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for v in a {
        let id = trim(&str_or_empty(Some(v))).to_owned();
        if vm2_slot::vm_file::is_valid_vm_id(&id) && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

fn prompt_list(input: Option<&Value>) -> Vec<String> {
    let fallback: Vec<String> = DEFAULT_PROBE_PROMPTS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let src: Vec<String> = match input {
        Some(Value::Array(a)) => a.iter().map(|v| str_or_empty(Some(v))).collect(),
        _ => fallback.clone(),
    };
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for raw in src {
        let t = trim(&raw).to_lowercase();
        if t.is_empty() || seen.contains(&t) {
            continue;
        }
        seen.push(t);
        out.push(trim(&raw).to_owned());
    }
    if out.is_empty() { fallback } else { out }
}

fn cache_default(raw: Option<&Value>) -> Value {
    let src = obj(raw);
    let g = |k: &str| src.and_then(|s| s.get(k));
    let usage = obj(g("usage"));
    let fb = obj(g("model_fallback"));
    json!({
        "enabled": as_bool(g("enabled"), false),
        "text": text_or(g("text"), "ok", 200),
        "pong_text": text_or(g("pong_text"), "pong", 200),
        "prefer_live_snapshot": as_bool(g("prefer_live_snapshot"), true),
        "usage": {
            "input_tokens": n(clamp_int(usage.and_then(|u| u.get("input_tokens")), 0.0, 100_000.0, 8.0)),
            "output_tokens": n(clamp_int(usage.and_then(|u| u.get("output_tokens")), 0.0, 100_000.0, 2.0)),
        },
        "model_fallback": {
            "anthropic": text_or(fb.and_then(|f| f.get("anthropic")), "claude-haiku-4-5-20251001", 120),
            "openai": text_or(fb.and_then(|f| f.get("openai")), "gpt-5.4", 120),
            "google": text_or(fb.and_then(|f| f.get("google")), "gemini-2.5-flash", 120),
        },
    })
}

fn n(x: f64) -> Value {
    crate::js::num(x)
}

/// `normalizeHealthProbeConfig(raw)`.
pub fn normalize_config(policy: &ModelPolicy, raw: Option<&Value>) -> Value {
    let mut cfg = normalize_base_config(policy, raw);
    let normalized = vm2_panel::routing::config::normalize_health_probe(raw);
    for name in PLATFORMS {
        for &key in vm2_core::routing::vendors::PROBE_FIELDS {
            if let Some(value) = normalized[name].get(key) {
                cfg[name][key] = value.clone();
            }
        }
    }
    cfg
}

fn normalize_base_config(policy: &ModelPolicy, raw: Option<&Value>) -> Value {
    let src = obj(raw);
    let g = |k: &str| src.and_then(|s| s.get(k));
    let real = obj(g("real"));
    let gem = obj(g("gemini"));
    let matc = obj(g("match"));
    let rg = |k: &str| real.and_then(|s| s.get(k));
    let gg = |k: &str| gem.and_then(|s| s.get(k));
    let explicit = obj(g("anthropic")).is_some()
        || obj(g("openai")).is_some()
        || obj(g("google")).is_some()
        || obj(g("cache_default")).is_some()
        || has_own(src, "realtime_probe");

    let legacy_enabled = as_bool(g("enabled"), false);
    let legacy_interval = clamp_int(g("interval_sec"), 30.0, 86_400.0, 600.0);
    let legacy_ttl_raw = if present(g("cache_ttl_sec")) {
        g("cache_ttl_sec")
    } else {
        g("max_stale_sec")
    };
    let legacy_ttl = clamp_int(legacy_ttl_raw, 30.0, 172_800.0, 900f64.max(legacy_interval));
    let legacy_all = as_bool(g("probe_all_slots"), false);
    let legacy_prompt = text_or(rg("prompt"), DEFAULT_PROMPT, 200);
    let legacy_prompt_v = json!(legacy_prompt);
    let legacy_max_tokens = clamp_int(rg("max_tokens"), 1.0, 128_000.0, DEFAULT_MAX_TOKENS);
    let legacy_timeout = clamp_int(rg("timeout_ms"), 10_000.0, 180_000.0, DEFAULT_TIMEOUT_MS);
    let legacy_mode = if string(Some(&json!(
        str_or_empty(rg("outbound_mode")).to_lowercase()
    ))) == "unofficial"
    {
        "unofficial"
    } else {
        "official"
    };
    let legacy_vm_ids = vm_ids(rg("vm_ids"));
    let legacy_a_model = {
        let m = trim(&str_or_empty(rg("model"))).to_owned();
        if m.is_empty() {
            DEFAULT_ANTHROPIC_MODEL.to_owned()
        } else {
            m
        }
    };
    let legacy_o_model = utf16_prefix(trim(&str_or_empty(rg("openai_model"))), 120);
    let legacy_g_interval = clamp_int(gg("interval_sec"), 60.0, 86_400.0, 3600.0);
    let legacy_g_ttl = clamp_int(
        gg("cache_ttl_sec"),
        60.0,
        172_800.0,
        5400f64.max(legacy_g_interval),
    );
    let legacy_g_models = if has_own(gem, "models") {
        model_list(policy, gg("models"), Some("google"))
    } else if truthy(gg("model")) && !trim(&string(gg("model"))).is_empty() {
        model_list(policy, Some(&json!([gg("model")])), Some("google"))
    } else {
        Vec::new()
    };

    // anthropic
    let a = obj(g("anthropic")).filter(|v| !v.is_null());
    let ag = |k: &str| a.and_then(|s| s.get(k));
    let a_interval = clamp_int(
        ag("interval_sec"),
        30.0,
        86_400.0,
        if explicit { 600.0 } else { legacy_interval },
    );
    let a_ttl_fb = (if explicit { 900.0 } else { legacy_ttl }).max(a_interval);
    let a_ttl = clamp_int(
        ag("cache_ttl_sec"),
        30.0,
        172_800.0,
        if explicit { a_ttl_fb } else { legacy_ttl },
    );
    let a_mode_raw = if truthy(ag("outbound_mode")) {
        string(ag("outbound_mode"))
    } else {
        legacy_mode.into()
    };
    let a_models = platform_models(
        policy,
        a,
        &if explicit {
            vec![DEFAULT_ANTHROPIC_MODEL.to_owned()]
        } else {
            vec![legacy_a_model]
        },
        "anthropic",
    );
    let a_vm_ids = if has_own(a, "vm_ids") {
        vm_ids(ag("vm_ids"))
    } else {
        legacy_vm_ids.clone()
    };
    let anthropic = json!({
        "enabled": if a.is_some() { as_bool(ag("enabled"), false) } else if explicit { false } else { legacy_enabled },
        "interval_sec": n(a_interval),
        "cache_ttl_sec": n(a_ttl),
        "all_models": as_bool(ag("all_models"), false),
        "models": a_models,
        "probe_all_slots": as_bool(ag("probe_all_slots"), if explicit { false } else { legacy_all }),
        "prompt": text_or(if present(ag("prompt")) { ag("prompt") } else { Some(&legacy_prompt_v) }, DEFAULT_PROMPT, 200),
        "max_tokens": n(clamp_int(ag("max_tokens"), 1.0, 128_000.0, legacy_max_tokens)),
        "timeout_ms": n(clamp_int(ag("timeout_ms"), 10_000.0, 180_000.0, legacy_timeout)),
        "outbound_mode": if a_mode_raw.to_lowercase() == "unofficial" { "unofficial" } else { "official" },
        "vm_ids": a_vm_ids,
    });

    // openai
    let o = obj(g("openai")).filter(|v| !v.is_null());
    let og = |k: &str| o.and_then(|s| s.get(k));
    let o_models = platform_models(
        policy,
        o,
        &if explicit || legacy_o_model.is_empty() {
            Vec::new()
        } else {
            vec![legacy_o_model]
        },
        "openai",
    );
    let o_interval = clamp_int(
        og("interval_sec"),
        30.0,
        86_400.0,
        if explicit { 600.0 } else { legacy_interval },
    );
    let o_ttl_fb = (if explicit { 900.0 } else { legacy_ttl }).max(o_interval);
    let o_ttl = clamp_int(
        og("cache_ttl_sec"),
        30.0,
        172_800.0,
        if explicit { o_ttl_fb } else { legacy_ttl },
    );
    let o_enabled = if o.is_some() {
        as_bool(og("enabled"), false)
    } else if explicit {
        false
    } else {
        legacy_enabled && !o_models.is_empty()
    };
    let openai = json!({
        "enabled": o_enabled,
        "interval_sec": n(o_interval),
        "cache_ttl_sec": n(o_ttl),
        "all_models": as_bool(og("all_models"), false),
        "models": o_models,
        "probe_all_slots": as_bool(og("probe_all_slots"), if explicit { false } else { legacy_all }),
        "prompt": text_or(if present(og("prompt")) { og("prompt") } else { Some(&legacy_prompt_v) }, DEFAULT_PROMPT, 200),
        "max_tokens": n(clamp_int(og("max_tokens"), 1.0, 128_000.0, legacy_max_tokens)),
        "timeout_ms": n(clamp_int(og("timeout_ms"), 10_000.0, 180_000.0, legacy_timeout)),
        "vm_ids": if has_own(o, "vm_ids") { vm_ids(og("vm_ids")) } else { legacy_vm_ids.clone() },
    });

    // google
    let gs = obj(g("google")).filter(|v| !v.is_null());
    let gsg = |k: &str| gs.and_then(|s| s.get(k));
    let g_interval = clamp_int(
        gsg("interval_sec"),
        60.0,
        86_400.0,
        if explicit { 3600.0 } else { legacy_g_interval },
    );
    let g_ttl_fb = 5400f64.max(g_interval);
    let g_ttl = clamp_int(
        gsg("cache_ttl_sec"),
        60.0,
        172_800.0,
        if explicit { g_ttl_fb } else { legacy_g_ttl },
    );
    let g_models = platform_models(
        policy,
        gs,
        &if explicit {
            Vec::new()
        } else {
            legacy_g_models
        },
        "google",
    );
    let nullish_or =
        |a: Option<&Value>, b: Option<&Value>| if present(a) { a.cloned() } else { b.cloned() };
    let google = json!({
        "enabled": if gs.is_some() { as_bool(gsg("enabled"), false) } else if explicit { false } else { legacy_enabled && as_bool(gg("enabled"), true) },
        "interval_sec": n(g_interval),
        "cache_ttl_sec": n(g_ttl),
        "all_models": as_bool(nullish_or(gsg("all_models"), gg("all_models")).as_ref(), false),
        "models": g_models,
        "prompt": text_or(
            nullish_or(gsg("prompt"), gg("prompt")).as_ref().or(Some(&json!(DEFAULT_PROMPT))),
            DEFAULT_PROMPT,
            200,
        ),
        "timeout_ms": n(clamp_int(nullish_or(gsg("timeout_ms"), gg("timeout_ms")).as_ref(), 10_000.0, 180_000.0, DEFAULT_TIMEOUT_MS)),
    });

    let cd = cache_default(g("cache_default"));
    let any =
        anthropic["enabled"] == true || openai["enabled"] == true || google["enabled"] == true;
    let top_ttl = anthropic["cache_ttl_sec"].clone();
    let mg = |k: &str| matc.and_then(|s| s.get(k));
    json!({
        "enabled": any || cd["enabled"] == true,
        "realtime_probe": as_bool(g("realtime_probe"), true),
        "interval_sec": anthropic["interval_sec"],
        "cache_ttl_sec": top_ttl,
        "max_stale_sec": top_ttl,
        "cache_models": model_list(policy, g("cache_models"), None),
        "cache_model": utf16_prefix(trim(&str_or_empty(g("cache_model"))), 120),
        "intercept_unofficial": as_bool(g("intercept_unofficial"), true),
        "intercept_warmup": as_bool(g("intercept_warmup"), true),
        "fail_closed": as_bool(g("fail_closed"), true),
        "run_on_start": as_bool(g("run_on_start"), true),
        "probe_all_slots": anthropic["probe_all_slots"],
        "concurrency": 1,
        "cache_default": cd,
        "anthropic": anthropic,
        "openai": openai,
        "google": google,
        "real": {
            "model": anthropic["models"].get(0).cloned().unwrap_or(json!(DEFAULT_ANTHROPIC_MODEL)),
            "prompt": anthropic["prompt"],
            "max_tokens": anthropic["max_tokens"],
            "timeout_ms": anthropic["timeout_ms"],
            "outbound_mode": anthropic["outbound_mode"],
            "vm_ids": anthropic["vm_ids"],
            "openai_model": openai["models"].get(0).cloned().unwrap_or(json!("")),
        },
        "gemini": {
            "enabled": google["enabled"],
            "interval_sec": google["interval_sec"],
            "cache_ttl_sec": google["cache_ttl_sec"],
            "all_models": google["all_models"],
            "models": google["models"],
            "model": google["models"].get(0).cloned().unwrap_or(json!("")),
            "prompt": google["prompt"],
            "timeout_ms": google["timeout_ms"],
        },
        "match": {
            "max_tokens": n(clamp_int(mg("max_tokens"), 1.0, 4096.0, 1024.0)),
            "max_prompt_chars": n(clamp_int(mg("max_prompt_chars"), 1.0, 512.0, 80.0)),
            "prompts": prompt_list(mg("prompts")),
            "instructional_probes": as_bool(mg("instructional_probes"), true),
            "require_no_system": as_bool(mg("require_no_system"), true),
            "require_no_tools": as_bool(mg("require_no_tools"), true),
            "require_single_user": as_bool(mg("require_single_user"), true),
            "skip_official": as_bool(mg("skip_official"), true),
            "allow_missing_max_tokens": as_bool(mg("allow_missing_max_tokens"), true),
            "sub2api_account_test": as_bool(mg("sub2api_account_test"), true),
            "ua_regex": utf16_prefix(trim(&str_or_empty(mg("ua_regex"))), 200),
        },
    })
}

/// `platformConfigOf(cfg, platform)`.
fn platform_cfg<'a>(cfg: &'a Value, p: &str) -> &'a Value {
    match cfg.get(p) {
        Some(v @ Value::Object(_)) => v,
        _ if p == "google" && cfg.get("gemini").is_some_and(Value::is_object) => &cfg["gemini"],
        _ => &Value::Null,
    }
}

/// `cacheTtlSec(cfg, platform)`.
pub fn cache_ttl_sec(cfg: &Value, p: &str) -> f64 {
    let direct = number(platform_cfg(cfg, p).get("cache_ttl_sec"));
    if direct.is_finite() && direct > 0.0 {
        return direct;
    }
    if p == "google" {
        let gem = number(path(Some(cfg), &["gemini", "cache_ttl_sec"]));
        return if gem.is_finite() && gem > 0.0 {
            gem
        } else {
            5400.0
        };
    }
    for k in ["cache_ttl_sec", "max_stale_sec"] {
        let v = number(cfg.get(k));
        if v.is_finite() && v > 0.0 {
            return v;
        }
    }
    900.0
}

// ---- target selection ------------------------------------------------------------------------

const HARD_UNAVAILABLE: [&str; 4] = ["stopped", "dead", "error", "disabled"];

fn grant_dead(s: &str) -> bool {
    let l = s.to_lowercase();
    [
        "invalid_grant",
        "refresh token not found",
        "oauth_revoked",
        "token has been revoked",
        "token_revoked",
        "invalidated oauth token",
    ]
    .iter()
    .any(|p| l.contains(p))
}

fn auth_park(s: &str) -> bool {
    let l = s.to_lowercase();
    [
        "authentication_failed",
        "invalid_grant",
        "oauth_invalid_grant",
        "oauth_revoked",
    ]
    .iter()
    .any(|p| l.contains(p))
}

/// `isHealthProbeTarget(vm, now)` (supports both Claude and Codex/OpenAI slots).
fn is_target(vm: &Value, now: f64) -> bool {
    use vm2_panel::handlers::slots::summary::{
        active_hours_of, evaluate_active_hours, has_access_presence, has_refresh_presence,
        read_vm_temp_park,
    };
    if vm.get("schedulable") == Some(&Value::Bool(false)) {
        return false;
    }
    let st = str_or_empty(vm.get("status")).to_lowercase();
    if HARD_UNAVAILABLE.contains(&st.as_str()) {
        return false;
    }
    let grant = [
        path(Some(vm), &["claude", "refresh_error"]),
        path(Some(vm), &["codex", "refresh_error"]),
        vm.get("refresh_error"),
        vm.get("schedule_disabled_reason"),
    ]
    .iter()
    .copied()
    .find(|v| truthy(*v))
    .map(|v| string(v))
    .unwrap_or_default();
    if grant_dead(&grant) {
        return false;
    }
    let (until, reason) = read_vm_temp_park(vm, now);
    let park_active = number(Some(&until)) > now;
    let park_reason = str_or_empty(Some(&reason));
    let cool = {
        let c = number(vm.get("cooldown_until"));
        if c.is_nan() { 0.0 } else { c }
    };
    let cr = str_or_empty(vm.get("cooldown_reason"));
    if cool > now && auth_park(if !cr.is_empty() { &cr } else { &park_reason }) {
        return false;
    }
    if park_active
        && auth_park(if !park_reason.is_empty() {
            &park_reason
        } else {
            &cr
        })
    {
        return false;
    }
    let hours = active_hours_of(vm);
    if !hours.is_null() && !evaluate_active_hours(&hours, now, vm.get("timezone")).0 {
        return false;
    }
    if vm_platform(vm) == "openai" {
        if let Some(c) = vm.get("codex").filter(|c| truthy(Some(c))) {
            let has_accounts = c
                .get("accounts")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            return has_access_presence(Some(c))
                || has_refresh_presence(Some(c))
                || truthy(c.get("has_token"))
                || truthy(c.get("has_refresh"))
                || has_accounts;
        }
        return truthy(vm.get("has_token")) || truthy(vm.get("has_refresh"));
    }
    if let Some(c) = vm.get("claude").filter(|c| truthy(Some(c))) {
        return has_access_presence(Some(c)) || has_refresh_presence(Some(c));
    }
    truthy(vm.get("has_token")) || truthy(vm.get("has_refresh"))
}

fn vm_platform(vm: &Value) -> &'static str {
    if str_or_empty(vm.get("platform")).to_lowercase() == "openai" || truthy(vm.get("codex_kernel"))
    {
        "openai"
    } else {
        "anthropic"
    }
}

/// `selectHealthProbeTargets(vms, cfg, now, platform)`.
pub fn select_targets(vms: &[Value], cfg: &Value, now: f64, platform: Option<&str>) -> Vec<Value> {
    let p = platform.map(normalize_platform);
    let ids = match p {
        Some(p) => platform_cfg(cfg, p).get("vm_ids"),
        None => None,
    };
    let ids = match ids {
        Some(Value::Array(a)) => a.clone(),
        _ => path(Some(cfg), &["real", "vm_ids"])
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    };
    let allow: Vec<String> = ids.iter().map(|v| string(Some(v))).collect();
    vms.iter()
        .filter(|vm| {
            let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
            if !allow.is_empty() && !allow.iter().any(|a| a == id) {
                return false;
            }
            if let Some(p) = p {
                if vm_platform(vm) != p {
                    return false;
                }
            }
            is_target(vm, now)
        })
        .cloned()
        .collect()
}

/// `slotAllowsModel({ vm, account, model, fableRequiresMax })` for a Claude slot.
fn slot_allows_model(
    policy: &ModelPolicy,
    vm: &Value,
    model: &str,
    fable_requires_max: bool,
    now: f64,
) -> bool {
    let key = trim(model);
    if key.is_empty() {
        return true;
    }
    let codex_model = is_gpt_series_id(key);
    if vm_platform(vm) == "openai" {
        if !codex_model {
            return false;
        }
    } else if codex_model {
        return false;
    }
    let canonical = policy.resolve_id(key).unwrap_or_else(|| key.to_owned());
    let account = vm.get("_account");
    if key.to_lowercase().contains("fable") {
        let routing = json!({ "pool": { "fable_requires_max": fable_requires_max } });
        if vm2_panel::handlers::slots::quota::slot_denies_fable_for_plan(vm, account, &routing) {
            return false;
        }
    }
    let denied = number(path(
        account,
        &["unified", "model_denied_until", &canonical],
    ));
    if denied.is_finite() && denied > now {
        return false;
    }
    // vmForModelGate: the summary's `allowed_models` stands in when the policy has none.
    let allowed = match path(Some(vm), &["policy", "allowed_models"]) {
        Some(v) if !v.is_null() => Some(v.clone()),
        _ => vm.get("allowed_models").filter(|v| v.is_array()).cloned(),
    };
    let list: Vec<String> = match &allowed {
        Some(Value::Array(a)) => {
            let mut out: Vec<String> = Vec::new();
            for v in a {
                let s = trim(&str_or_empty(Some(v))).to_owned();
                if !s.is_empty() && !out.contains(&s) {
                    out.push(s);
                }
            }
            out
        }
        _ => Vec::new(),
    };
    if list.is_empty() {
        return true;
    }
    let keys = |m: &str| -> Vec<String> {
        let raw = trim(m);
        if raw.is_empty() {
            return Vec::new();
        }
        let resolved = policy.resolve_id(raw).unwrap_or_else(|| raw.to_owned());
        let entry = policy.entry(raw);
        let mut out: Vec<String> = Vec::new();
        let mut push = |s: String| {
            if !s.is_empty() && !out.contains(&s) {
                out.push(s);
            }
        };
        push(raw.to_lowercase());
        push(resolved.to_lowercase());
        push(str_or_empty(entry.get("id")).to_lowercase());
        if let Some(Value::Array(a)) = entry.get("aliases") {
            for x in a {
                push(string(Some(x)).to_lowercase());
            }
        }
        out
    };
    let fable51 = |s: &str| {
        s.starts_with("claude-fable-5-1") && (s.len() == 16 || s.as_bytes()[16] == b'-')
            || s.starts_with("claude-fable-5.1") && (s.len() == 16 || s.as_bytes()[16] == b'-')
    };
    let opus55 = |s: &str| {
        (s.starts_with("claude-opus-5-5") || s.starts_with("claude-opus-5.5"))
            && (s.len() == 15 || s.as_bytes()[15] == b'-')
    };
    let req = keys(key);
    if req.is_empty() {
        return false;
    }
    for item in &list {
        for a in &req {
            for b in keys(item) {
                if *a == b {
                    return true;
                }
                if fable51(a) != fable51(&b)
                    || opus55(a) != opus55(&b)
                    || is_claude_56_model_id(a) != is_claude_56_model_id(&b)
                {
                    continue;
                }
                if a.starts_with(&format!("{b}-")) || b.starts_with(&format!("{a}-")) {
                    return true;
                }
            }
        }
    }
    false
}

/// `selectHealthProbeTargetsForModel(vms, cfg, platform, model, now, { fableRequiresMax })`.
pub fn select_targets_for_model(
    policy: &ModelPolicy,
    vms: &[Value],
    cfg: &Value,
    platform: &str,
    model: &str,
    now: f64,
    fable_requires_max: bool,
) -> Vec<Value> {
    let p = normalize_platform(platform);
    let cands = select_targets(vms, cfg, now, Some(p));
    let m = trim(model);
    if m.is_empty() {
        return cands;
    }
    cands
        .into_iter()
        .filter(|vm| slot_allows_model(policy, vm, m, fable_requires_max, now))
        .collect()
}

/// `listPlatformCatalogModels('anthropic')` over the model policy.
pub fn anthropic_catalog(policy: &ModelPolicy) -> Vec<Value> {
    let Some(models) = policy.doc().get("models").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut rows: Vec<(f64, String, &Value)> = models
        .iter()
        .map(|(id, cfg)| {
            let s = number(cfg.get("sort"));
            (
                if s.is_nan() || cfg.get("sort").is_none_or(Value::is_null) {
                    100.0
                } else {
                    s
                },
                id.clone(),
                cfg,
            )
        })
        .collect();
    rows.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| js_locale_cmp(&a.1, &b.1))
    });
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for (_, id, cfg) in rows {
        let id = trim(&id).to_owned();
        if id.is_empty() || id.to_lowercase() == "auto" {
            continue;
        }
        if cfg.get("enabled") == Some(&Value::Bool(false)) {
            continue;
        }
        if id.to_lowercase().starts_with("gpt")
            || str_or_empty(cfg.get("family")).to_lowercase() == "codex"
        {
            continue;
        }
        let key = canonical_key(policy, "anthropic", &id);
        if key.is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let label = [cfg.get("display_name"), cfg.get("label")]
            .iter()
            .copied()
            .find(|v| truthy(*v))
            .flatten()
            .cloned()
            .unwrap_or(json!(id));
        out.push(json!({
            "id": id,
            "label": label,
            "family": cfg.get("family").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("")),
        }));
    }
    out
}

/// `String.prototype.localeCompare` for model ids (ASCII: ICU puts `-` / digits / letters in the
/// usual dictionary order; ids differ in letters or digits).
fn js_locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let key = |s: &str| -> Vec<(u8, u8)> {
        s.bytes()
            .map(|c| {
                let l = c.to_ascii_lowercase();
                let class = if c == b'-' || c == b'_' || c == b'.' {
                    0
                } else if c.is_ascii_digit() {
                    1
                } else {
                    2
                };
                (class, l)
            })
            .collect()
    };
    key(a).cmp(&key(b))
}

/// `listPlatformCatalogModels('openai')` over `listGptPolicyModels()` (`health-probe.mjs:1541-1567`).
pub fn openai_catalog(policy: &ModelPolicy, gpt_models: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for item in gpt_models {
        let id = if let Some(s) = item.as_str() {
            trim(s).to_owned()
        } else {
            trim(&str_or_empty(item.get("id"))).to_owned()
        };
        if id.is_empty() {
            continue;
        }
        if item.is_object() && item.get("enabled") == Some(&Value::Bool(false)) {
            continue;
        }
        let key = canonical_key(policy, "openai", &id);
        if key.is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let label = if item.is_object() {
            [item.get("display_name"), item.get("label")]
                .iter()
                .copied()
                .find(|v| truthy(*v))
                .flatten()
                .cloned()
                .unwrap_or_else(|| json!(id))
        } else {
            json!(id)
        };
        let family = if item.is_object() {
            item.get("family")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| json!("codex"))
        } else {
            json!("codex")
        };
        out.push(json!({
            "id": id,
            "label": label,
            "family": family,
        }));
    }
    out
}

/// `resolvePlatformProbeModels(platform, cfg, { geminiCatalog, gptModels })`.
pub fn resolve_probe_models_with_gpt(
    policy: &ModelPolicy,
    platform: &str,
    cfg: &Value,
    gemini_catalog: Option<&Value>,
    gpt_models: &[Value],
) -> Vec<String> {
    let p = normalize_platform(platform);
    let pc = platform_cfg(cfg, p);
    if pc.get("all_models") == Some(&Value::Bool(true)) {
        return match p {
            "anthropic" => anthropic_catalog(policy)
                .iter()
                .map(|v| string(v.get("id")))
                .collect(),
            "openai" => openai_catalog(policy, gpt_models)
                .iter()
                .map(|v| string(v.get("id")))
                .collect(),
            // Gemini policy catalog expansion is owned by G7.
            _ => Vec::new(),
        };
    }
    let configured = model_list(policy, pc.get("models"), Some(p));
    if !configured.is_empty() {
        return configured;
    }
    if p == "google" {
        let first = path(Some(cfg), &["google", "models"])
            .and_then(|m| m.get(0))
            .or_else(|| path(Some(cfg), &["gemini", "model"]))
            .map(|v| trim(&str_or_empty(Some(v))).to_owned())
            .unwrap_or_default();
        if !first.is_empty() {
            return vec![first];
        }
        return if gemini_catalog.is_some() {
            Vec::new()
        } else {
            vec!["gemini-2.5-flash".into()]
        };
    }
    Vec::new()
}

/// `resolvePlatformProbeModels(platform, cfg, { geminiCatalog })` (convenience wrapper without GPT catalog).
pub fn resolve_probe_models(
    policy: &ModelPolicy,
    platform: &str,
    cfg: &Value,
    gemini_catalog: Option<&Value>,
) -> Vec<String> {
    resolve_probe_models_with_gpt(policy, platform, cfg, gemini_catalog, &[])
}

// ---- snapshots -------------------------------------------------------------------------------

/// `isSnapshotValid(snapshot, cfg, now, platform)`.
pub fn snapshot_valid(snap: Option<&Value>, cfg: &Value, now: f64, p: &str) -> bool {
    let Some(s) = snap else { return false };
    if s.get("ok") != Some(&Value::Bool(true)) || !truthy(s.get("at")) {
        return false;
    }
    let Some(at) = crate::js::date_parse(&string(s.get("at"))) else {
        return false;
    };
    let age = now - at;
    age >= 0.0 && age <= cache_ttl_sec(cfg, p) * 1000.0
}

/// `hasCachedMessage(snapshot)`.
pub fn has_cached_message(snap: Option<&Value>) -> bool {
    let id = trim(&str_or_empty(path(snap, &["body", "id"]))).to_owned();
    !id.is_empty() && snap.and_then(|s| s.get("ok")) == Some(&Value::Bool(true))
}

fn or_null(v: Option<&Value>) -> Value {
    v.filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null)
}

/// `viewSnapshot(snapshot, cfg, now, nextAt, platform)`.
fn view_snapshot(snap: Option<&Value>, cfg: &Value, now: f64, next_at: &Value, p: &str) -> Value {
    let valid = snapshot_valid(snap, cfg, now, p);
    let g = |k: &str| snap.and_then(|s| s.get(k));
    let age = if truthy(g("at")) {
        let a = crate::js::date_parse(&string(g("at"))).unwrap_or(f64::NAN);
        let d = now - a;
        json!(if d.is_nan() || d == 0.0 {
            0.0f64.max(0.0)
        } else {
            d.max(0.0)
        } as i64)
    } else {
        Value::Null
    };
    let status = g("status")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(json!(0));
    json!({
        "ok": truthy(g("ok")) && valid,
        "at": or_null(g("at")),
        "stale": !valid,
        "vm_id": or_null(g("vm_id")),
        "model": or_null(g("model")),
        "message_id": or_null(path(snap, &["body", "id"])),
        "text": or_null(g("text")),
        "status": status,
        "error": or_null(g("error")),
        "last_error": or_null(g("last_error")),
        "last_failed_at": or_null(g("last_failed_at")),
        "duration_ms": or_null(g("duration_ms")),
        "next_at": next_at,
        "age_ms": age,
        "cache_ttl_sec": n(cache_ttl_sec(cfg, p)),
        "cache_models": cfg[p]["cache_models"],
        "cache_model": cfg[p]["cache_model"],
    })
}

/// `sanitizeCachedMessage(body, fallback)`.
fn sanitize_cached_message(body: Option<&Value>, fb: &Value) -> Value {
    let src = body.filter(|b| b.is_object() && !truthy(b.get("error")));
    let sg = |k: &str| src.and_then(|s| s.get(k));
    let content: Vec<Value> = match sg("content") {
        Some(Value::Array(a)) => a
            .iter()
            .filter(|b| b.is_object() || b.is_array())
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let text = utf16_prefix(&str_or_empty(fb.get("text")), 4000);
    let id = trim(&if truthy(sg("id")) {
        string(sg("id"))
    } else {
        str_or_empty(fb.get("id"))
    })
    .to_owned();
    let pick = |a: Option<&Value>, b: Option<&Value>, d: Value| -> Value {
        a.filter(|v| truthy(Some(v)))
            .or(b.filter(|v| truthy(Some(v))))
            .cloned()
            .unwrap_or(d)
    };
    let usage = match (sg("usage"), fb.get("usage")) {
        (Some(u @ Value::Object(_)), _) => u.clone(),
        (_, Some(u @ Value::Object(_))) => u.clone(),
        _ => json!({ "input_tokens": 0, "output_tokens": 0 }),
    };
    json!({
        "id": if id.is_empty() { Value::Null } else { json!(id) },
        "type": "message",
        "role": "assistant",
        "model": pick(sg("model"), fb.get("model"), Value::Null),
        "content": if !content.is_empty() { json!(content) } else if !text.is_empty() { json!([{ "type": "text", "text": text }]) } else { json!([]) },
        "stop_reason": pick(sg("stop_reason"), fb.get("stop_reason"), json!("end_turn")),
        "stop_sequence": if src.is_some_and(|s| s.as_object().is_some_and(|m| m.contains_key("stop_sequence"))) { sg("stop_sequence").cloned().unwrap_or(Value::Null) } else { fb.get("stop_sequence").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null) },
        "usage": usage,
    })
}

#[derive(Default, Clone)]
struct PlatformState {
    /// canonical key → snapshot (insertion order kept like a JS Map).
    by_model: Vec<(String, Value)>,
    planned: Vec<String>,
    last_run_at: i64,
    probing: bool,
}

impl PlatformState {
    fn get(&self, k: &str) -> Option<&Value> {
        self.by_model.iter().find(|(kk, _)| kk == k).map(|(_, v)| v)
    }
    fn set(&mut self, k: String, v: Value) {
        if let Some(e) = self.by_model.iter_mut().find(|(kk, _)| *kk == k) {
            e.1 = v;
        } else {
            self.by_model.push((k, v));
        }
    }
}

/// The world: slot targets and the real probe requests.
pub trait HealthWorld: Send + Sync {
    /// `listTargets()` (slot summaries with the account runtime overlay: `_account`,
    /// `cooldown_until`, `cooldown_reason`).
    fn list_targets(&self) -> Vec<Value>;
    /// Only an explicit `false` disables the plan gate.
    fn fable_requires_max(&self) -> bool {
        true
    }
    /// `runChat(vm, real)` → the test-chat result (`Err` = it threw, message).
    fn run_chat<'a>(&'a self, vm: &'a Value, real: &'a Value) -> BoxFut<'a, Result<Value, String>>;
    /// Whether a Gemini probe is wired (`runGeminiProbe`).
    fn has_gemini(&self) -> bool {
        false
    }
    /// `listGeminiTargets()` (`None` = not wired).
    fn gemini_catalog(&self) -> BoxFut<'_, Option<Result<Value, String>>> {
        Box::pin(async { None })
    }
    /// `runGeminiProbe({ model, prompt, timeout_ms })`.
    fn run_gemini<'a>(&'a self, _req: &'a Value) -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async { Err("gemini probe not wired".into()) })
    }
    /// The model policy (`getModelPolicy()`).
    fn policy(&self) -> Arc<ModelPolicy>;
    /// `listGptPolicyModels()` for `platform: "openai"` (`all_models: true` expansion).
    fn gpt_models(&self) -> Vec<Value> {
        Vec::new()
    }
}

struct Inner {
    config: Value,
    states: HashMap<&'static str, PlatformState>,
    /// `setConfig` turned a platform on (fires at once when `run_on_start`).
    kicks: HashMap<&'static str, bool>,
}

pub struct HealthProbeMonitor {
    pub world: Arc<dyn HealthWorld>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    inner: Mutex<Inner>,
    /// `enqueueSerial`: one real probe at a time across platforms.
    serial: tokio::sync::Mutex<()>,
    /// Per-platform single flight (`st.inflight`).
    inflight: HashMap<&'static str, tokio::sync::Mutex<()>>,
}

impl HealthProbeMonitor {
    pub fn new(
        world: Arc<dyn HealthWorld>,
        config: Option<&Value>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<Self> {
        let policy = world.policy();
        let mut states = HashMap::new();
        let mut inflight = HashMap::new();
        for p in PLATFORMS {
            states.insert(p, PlatformState::default());
            inflight.insert(p, tokio::sync::Mutex::new(()));
        }
        Arc::new(Self {
            world,
            now,
            inner: Mutex::new(Inner {
                config: normalize_config(&policy, config),
                states,
                kicks: HashMap::new(),
            }),
            serial: tokio::sync::Mutex::new(()),
            inflight,
        })
    }

    fn now(&self) -> i64 {
        (self.now)()
    }

    pub fn config(&self) -> Value {
        self.inner.lock().config.clone()
    }

    /// `setConfig(next)` (+ `start({ immediatePlatforms })`).
    pub fn set_config(&self, next: Option<&Value>) {
        let policy = self.world.policy();
        let mut g = self.inner.lock();
        let prev: HashMap<&str, bool> = PLATFORMS
            .iter()
            .map(|p| {
                (
                    *p,
                    g.config[*p]["enabled"] == true && g.config[*p]["realtime_probe"] != false,
                )
            })
            .collect();
        g.config = normalize_config(&policy, next);
        let cfg = g.config.clone();
        for p in PLATFORMS {
            let pc = &cfg[p];
            if pc["enabled"] != true {
                let st = g.states.get_mut(p).unwrap();
                st.by_model.clear();
                st.planned.clear();
                g.kicks.insert(p, false);
                continue;
            }
            if pc["all_models"] != true {
                if let Some(Value::Array(models)) = pc
                    .get("models")
                    .filter(|m| m.as_array().is_some_and(|a| !a.is_empty()))
                {
                    let keep: Vec<String> = models
                        .iter()
                        .map(|m| canonical_key(&policy, p, &string(Some(m))))
                        .collect();
                    g.states
                        .get_mut(p)
                        .unwrap()
                        .by_model
                        .retain(|(k, _)| keep.contains(k));
                }
            }
            let kick = !prev[p] && pc["enabled"] == true && pc["realtime_probe"] != false;
            g.kicks.insert(p, kick);
        }
    }

    /// Whether `start()` would arm this platform's timer: `Some(interval_ms)` or `None`.
    pub fn schedule(&self, p: &str) -> Option<i64> {
        let cfg = self.config();
        if cfg[p]["realtime_probe"] == false {
            return None;
        }
        let pc = platform_cfg(&cfg, p);
        if pc["enabled"] != true {
            return None;
        }
        if p == "google" && !self.world.has_gemini() {
            return None;
        }
        Some((number(pc.get("interval_sec")) * 1000.0) as i64)
    }

    /// One-shot kick of a platform just enabled by `setConfig` (`run_on_start` honored).
    pub fn take_kick(&self, p: &'static str) -> bool {
        let mut g = self.inner.lock();
        let run_on_start = g.config[p]["run_on_start"] != false;
        g.kicks.remove(p).unwrap_or(false) && run_on_start
    }

    fn next_at_iso(&self, cfg: &Value, st: &PlatformState, p: &str) -> Value {
        let pc = platform_cfg(cfg, p);
        if pc["realtime_probe"] == false || pc["enabled"] != true || st.last_run_at == 0 {
            return Value::Null;
        }
        json!(iso_ms(
            st.last_run_at + (number(pc.get("interval_sec")) * 1000.0) as i64
        ))
    }

    fn find_model_snapshot<'a>(
        &self,
        policy: &ModelPolicy,
        p: &str,
        st: &'a PlatformState,
        model: &str,
        cfg: &Value,
        now: f64,
    ) -> Option<&'a Value> {
        let key = canonical_key(policy, p, model);
        if key.is_empty() {
            return None;
        }
        if let Some(s) = st.get(&key) {
            return Some(s);
        }
        for (k, s) in &st.by_model {
            if canonical_key(policy, p, k) == key {
                return Some(s);
            }
        }
        if p == "google" {
            let base = google_base_key(model);
            if base.is_empty() {
                return None;
            }
            if let Some(s) = st.get(&base) {
                return Some(s);
            }
            let mut fallback = None;
            for (k, s) in &st.by_model {
                let m = s
                    .get("model")
                    .filter(|v| truthy(Some(v)))
                    .map(|v| string(Some(v)))
                    .unwrap_or_else(|| k.clone());
                if google_base_key(&m) != base {
                    continue;
                }
                if snapshot_valid(Some(s), cfg, now, "google") && has_cached_message(Some(s)) {
                    return Some(s);
                }
                if fallback.is_none() {
                    fallback = Some(s);
                }
            }
            return fallback;
        }
        None
    }

    /// `getSnapshot(platform, model)`.
    pub fn snapshot(&self, platform: &str, model: &str) -> Value {
        let p = normalize_platform(platform);
        let policy = self.world.policy();
        let now = self.now() as f64;
        let g = self.inner.lock();
        let cfg = &g.config;
        let st = &g.states[p];
        let next_at = self.next_at_iso(cfg, st, p);
        if !model.is_empty() {
            let snap = self.find_model_snapshot(&policy, p, st, model, cfg, now);
            return view_snapshot(snap, cfg, now, &next_at, p);
        }
        self.summarize(&policy, p, st, cfg, now, &next_at)
    }

    fn summarize(
        &self,
        policy: &ModelPolicy,
        p: &str,
        st: &PlatformState,
        cfg: &Value,
        now: f64,
        next_at: &Value,
    ) -> Value {
        let pc = platform_cfg(cfg, p);
        let mut ordered: Vec<(String, String)> = Vec::new();
        for m in &st.planned {
            let k = canonical_key(policy, p, m);
            if !k.is_empty() && !ordered.iter().any(|(kk, _)| *kk == k) {
                ordered.push((k, m.clone()));
            }
        }
        for (k, s) in &st.by_model {
            if !ordered.iter().any(|(kk, _)| kk == k) {
                let m = s
                    .get("model")
                    .filter(|v| truthy(Some(v)))
                    .map(|v| string(Some(v)))
                    .unwrap_or_else(|| k.clone());
                ordered.push((k.clone(), m));
            }
        }
        let models: Vec<Value> = ordered
            .iter()
            .map(|(k, m)| {
                let snap = st.get(k);
                let mut v = view_snapshot(snap, cfg, now, next_at, p);
                v["model"] = snap
                    .and_then(|s| s.get("model"))
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!(m));
                v
            })
            .collect();
        let ok = models.iter().filter(|m| m["ok"] == true).count();
        let failed = models
            .iter()
            .filter(|m| m["ok"] != true && truthy(m.get("at")) && truthy(m.get("error")))
            .count();
        let stale = models
            .iter()
            .filter(|m| m["ok"] != true && truthy(m.get("at")) && !truthy(m.get("error")))
            .count();
        let rep = st
            .by_model
            .iter()
            .map(|(_, s)| s)
            .find(|s| snapshot_valid(Some(s), cfg, now, p))
            .or_else(|| {
                st.by_model
                    .iter()
                    .map(|(_, s)| s)
                    .find(|s| truthy(s.get("at")))
            });
        let mut base = view_snapshot(rep, cfg, now, next_at, p);
        let m = base.as_object_mut().unwrap();
        m.insert("platform".into(), json!(p));
        m.insert("enabled".into(), json!(pc["enabled"] == true));
        m.insert(
            "realtime_probe".into(),
            json!(pc["realtime_probe"] != false),
        );
        m.insert(
            "cache_default_enabled".into(),
            json!(pc["cache_default"]["enabled"] == true),
        );
        m.insert("all_models".into(), json!(pc["all_models"] == true));
        m.insert("probing".into(), json!(st.probing));
        m.insert("cache_ttl_sec".into(), n(cache_ttl_sec(cfg, p)));
        m.insert("next_at".into(), next_at.clone());
        m.insert("total_models".into(), json!(models.len()));
        m.insert("ok_models".into(), json!(ok));
        m.insert("failed_models".into(), json!(failed));
        m.insert("stale_models".into(), json!(stale));
        m.insert("models".into(), json!(models));
        base
    }

    /// `getSnapshots()`.
    pub fn snapshots(&self) -> Value {
        let a = self.snapshot("anthropic", "");
        let o = self.snapshot("openai", "");
        let g = self.snapshot("google", "");
        json!({ "anthropic": a, "openai": o, "google": g.clone(), "gemini": g })
    }

    fn prune(&self, policy: &ModelPolicy, p: &'static str, planned: &[String]) {
        let keep: Vec<String> = planned
            .iter()
            .map(|m| canonical_key(policy, p, m))
            .filter(|k| !k.is_empty())
            .collect();
        self.inner
            .lock()
            .states
            .get_mut(p)
            .unwrap()
            .by_model
            .retain(|(k, _)| keep.contains(k));
    }

    #[allow(clippy::too_many_arguments)]
    fn record_failed(
        &self,
        policy: &ModelPolicy,
        p: &'static str,
        model: &str,
        started: i64,
        vm_id: Value,
        status: Value,
        error: &str,
    ) {
        let key = canonical_key(policy, p, model);
        if key.is_empty() {
            return;
        }
        let now = self.now();
        let failed_at = iso_ms(now);
        let err = utf16_prefix(
            if error.is_empty() {
                "probe_failed"
            } else {
                error
            },
            300,
        );
        let mut g = self.inner.lock();
        let cfg = g.config.clone();
        let st = g.states.get_mut(p).unwrap();
        if let Some(prev) = st.get(&key).cloned() {
            if prev.get("ok") == Some(&Value::Bool(true))
                && snapshot_valid(Some(&prev), &cfg, now as f64, p)
            {
                let mut v = prev;
                v["last_error"] = json!(err);
                v["last_failed_at"] = json!(failed_at);
                st.set(key, v);
                return;
            }
        }
        st.set(
            key.clone(),
            json!({
                "ok": false,
                "at": failed_at,
                "vm_id": vm_id,
                "model": model,
                "canonical_model": key,
                "text": null,
                "status": status,
                "error": err,
                "duration_ms": (now - started).max(0),
            }),
        );
    }

    async fn probe_vm_model(
        &self,
        policy: &ModelPolicy,
        p: &'static str,
        model: &str,
        pc: &Value,
        started: i64,
    ) {
        let key = canonical_key(policy, p, model);
        if key.is_empty() {
            return;
        }
        let cfg = self.config();
        let targets = select_targets_for_model(
            policy,
            &self.world.list_targets(),
            &cfg,
            p,
            model,
            self.now() as f64,
            self.world.fable_requires_max(),
        );
        if targets.is_empty() {
            self.record_failed(
                policy,
                p,
                model,
                started,
                Value::Null,
                json!(0),
                "no_schedulable_credential",
            );
            return;
        }
        let real = json!({
            "model": model,
            "prompt": if truthy(pc.get("prompt")) { pc["prompt"].clone() } else { json!(DEFAULT_PROMPT) },
            "max_tokens": if truthy(pc.get("max_tokens")) { pc["max_tokens"].clone() } else { n(DEFAULT_MAX_TOKENS) },
            "timeout_ms": if truthy(pc.get("timeout_ms")) { pc["timeout_ms"].clone() } else { n(DEFAULT_TIMEOUT_MS) },
            "outbound_mode": if truthy(pc.get("outbound_mode")) { pc["outbound_mode"].clone() } else { json!("official") },
            "vm_ids": pc.get("vm_ids").cloned().unwrap_or(json!([])),
        });
        let mut last_error: Option<String> = None;
        let mut last_status = json!(0);
        let mut wrote = false;
        for vm in &targets {
            let outcome = self.world.run_chat(vm, &real).await;
            match outcome {
                Ok(r) if r.get("ok").is_some_and(|v| truthy(Some(v))) => {
                    if !wrote {
                        wrote = true;
                        let now = self.now();
                        let body = sanitize_cached_message(
                            r.get("body"),
                            &json!({
                                "text": r.get("text").cloned().unwrap_or(Value::Null),
                                "model": r.get("model").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(model)),
                                "stop_reason": r.get("stop_reason").cloned().unwrap_or(Value::Null),
                                "usage": r.get("usage").cloned().unwrap_or(Value::Null),
                            }),
                        );
                        let snap_model = [body.get("model"), r.get("model")]
                            .iter()
                            .copied()
                            .find(|v| truthy(*v))
                            .flatten()
                            .cloned()
                            .unwrap_or(json!(model));
                        let text = if truthy(r.get("text")) {
                            string(r.get("text"))
                        } else {
                            "ok".into()
                        };
                        let snap = json!({
                            "ok": true,
                            "at": iso_ms(now),
                            "vm_id": r.get("vm_id").filter(|v| truthy(Some(v))).cloned().unwrap_or_else(|| vm["id"].clone()),
                            "model": snap_model,
                            "canonical_model": key,
                            "text": utf16_prefix(&text, 4000),
                            "status": r.get("status").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(200)),
                            "error": null,
                            "duration_ms": (now - started).max(0),
                            "body": body,
                        });
                        self.inner
                            .lock()
                            .states
                            .get_mut(p)
                            .unwrap()
                            .set(key.clone(), snap);
                    }
                    if pc.get("probe_all_slots").is_none_or(|v| !truthy(Some(v))) {
                        return;
                    }
                }
                Ok(r) => {
                    let e = match r.get("error") {
                        Some(Value::Object(o)) if truthy(o.get("message")) => {
                            string(o.get("message"))
                        }
                        Some(v) if truthy(Some(v)) => string(Some(v)),
                        _ => "probe_failed".into(),
                    };
                    last_error = Some(e);
                    last_status = r
                        .get("status")
                        .filter(|v| truthy(Some(v)))
                        .cloned()
                        .unwrap_or(json!(0));
                }
                Err(e) => {
                    last_error = Some(utf16_prefix(&e, 300));
                    last_status = json!(0);
                }
            }
        }
        if wrote {
            return;
        }
        self.record_failed(
            policy,
            p,
            model,
            started,
            targets[0].get("id").cloned().unwrap_or(Value::Null),
            last_status,
            last_error.as_deref().unwrap_or("probe_failed"),
        );
    }

    async fn probe_vm_platform(&self, p: &'static str, single: &str, fallback_default: bool) {
        let policy = self.world.policy();
        let cfg = self.config();
        let pc = platform_cfg(&cfg, p).clone();
        let models = if single.is_empty() {
            let gpt_models = if p == "openai" {
                self.world.gpt_models()
            } else {
                Vec::new()
            };
            resolve_probe_models_with_gpt(&policy, p, &cfg, None, &gpt_models)
        } else {
            vec![single.to_owned()]
        };
        let effective = if !models.is_empty() || !fallback_default {
            models
        } else if p == "anthropic" {
            vec![DEFAULT_ANTHROPIC_MODEL.to_owned()]
        } else {
            Vec::new()
        };
        if single.is_empty() {
            self.inner.lock().states.get_mut(p).unwrap().planned = effective.clone();
            self.prune(&policy, p, &effective);
        }
        for m in &effective {
            let started = self.now();
            self.probe_vm_model(&policy, p, m, &pc, started).await;
        }
    }

    async fn probe_google(&self, single: &str) {
        if !self.world.has_gemini() {
            return;
        }
        let policy = self.world.policy();
        let cfg = self.config();
        let pc = cfg["google"].clone();
        let mut catalog: Option<Value> = None;
        if let Some(res) = self.world.gemini_catalog().await {
            match res {
                Err(e) => {
                    let err = utf16_prefix(
                        if e.is_empty() {
                            "gemini_catalog_failed"
                        } else {
                            &e
                        },
                        300,
                    );
                    let fb = if single.is_empty() {
                        resolve_probe_models(&policy, "google", &cfg, None)
                    } else {
                        vec![single.to_owned()]
                    };
                    let mark = if !fb.is_empty() {
                        fb
                    } else {
                        vec![
                            pc["models"]
                                .get(0)
                                .map(|v| string(Some(v)))
                                .unwrap_or_else(|| "gemini-2.5-flash".into()),
                        ]
                    };
                    if single.is_empty() {
                        self.inner.lock().states.get_mut("google").unwrap().planned = mark.clone();
                    }
                    for m in &mark {
                        self.record_failed(
                            &policy,
                            "google",
                            m,
                            self.now(),
                            Value::Null,
                            json!(0),
                            &err,
                        );
                    }
                    return;
                }
                Ok(c) => {
                    let accounts = c
                        .get("accounts")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if accounts.is_empty() {
                        let marks = if single.is_empty() {
                            resolve_probe_models(&policy, "google", &cfg, Some(&c))
                        } else {
                            vec![single.to_owned()]
                        };
                        let list = if !marks.is_empty() {
                            marks
                        } else {
                            pc["models"]
                                .as_array()
                                .map(|a| a.iter().map(|v| string(Some(v))).collect())
                                .unwrap_or_default()
                        };
                        if single.is_empty() {
                            self.inner.lock().states.get_mut("google").unwrap().planned =
                                list.clone();
                            self.prune(&policy, "google", &list);
                        }
                        for m in &list {
                            self.record_failed(
                                &policy,
                                "google",
                                m,
                                self.now(),
                                Value::Null,
                                json!(0),
                                "no_schedulable_credential",
                            );
                        }
                        return;
                    }
                    catalog = Some(c);
                }
            }
        }
        let models = if single.is_empty() {
            resolve_probe_models(&policy, "google", &cfg, catalog.as_ref())
        } else {
            vec![single.to_owned()]
        };
        if single.is_empty() {
            self.inner.lock().states.get_mut("google").unwrap().planned = models.clone();
            self.prune(&policy, "google", &models);
        }
        let accounts = catalog
            .as_ref()
            .and_then(|c| c.get("accounts"))
            .and_then(Value::as_array)
            .cloned();
        for m in &models {
            let started = self.now();
            if let Some(acc) = &accounts {
                if !google_account_supports(acc, m) {
                    self.record_failed(
                        &policy,
                        "google",
                        m,
                        started,
                        Value::Null,
                        json!(0),
                        "no_schedulable_credential",
                    );
                    continue;
                }
            }
            self.probe_google_model(&policy, m, &pc, started).await;
        }
    }

    async fn probe_google_model(
        &self,
        policy: &ModelPolicy,
        model: &str,
        pc: &Value,
        started: i64,
    ) {
        let key = canonical_key(policy, "google", model);
        if key.is_empty() {
            return;
        }
        let req = json!({
            "model": model,
            "prompt": if truthy(pc.get("prompt")) { pc["prompt"].clone() } else { json!(DEFAULT_PROMPT) },
            "timeout_ms": if truthy(pc.get("timeout_ms")) { pc["timeout_ms"].clone() } else { n(DEFAULT_TIMEOUT_MS) },
        });
        let vm_of = |r: &Value| -> Value {
            if let Some(v) = r.get("vm_id").filter(|v| truthy(Some(v))) {
                return v.clone();
            }
            if truthy(r.get("account_id")) {
                return json!(format!("gemini:{}", string(r.get("account_id"))));
            }
            Value::Null
        };
        match self.world.run_gemini(&req).await {
            Ok(r) if truthy(r.get("ok")) => {
                let now = self.now();
                let fallback_id = r
                    .get("id")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!("gem_probe"));
                let body = sanitize_cached_message(
                    r.get("body"),
                    &json!({
                        "id": fallback_id,
                        "text": if truthy(r.get("text")) { r["text"].clone() } else { json!("ok") },
                        "model": r.get("model").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(model)),
                        "stop_reason": r.get("stop_reason").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("end_turn")),
                        "usage": r.get("usage").cloned().unwrap_or(Value::Null),
                    }),
                );
                let vm = {
                    let v = vm_of(&r);
                    if v.is_null() { json!("gemini") } else { v }
                };
                let snap_model = [body.get("model"), r.get("model")]
                    .iter()
                    .copied()
                    .find(|v| truthy(*v))
                    .flatten()
                    .cloned()
                    .unwrap_or(json!(model));
                let text = if truthy(r.get("text")) {
                    string(r.get("text"))
                } else {
                    "ok".into()
                };
                self.inner.lock().states.get_mut("google").unwrap().set(
                    key.clone(),
                    json!({
                        "ok": true,
                        "at": iso_ms(now),
                        "vm_id": vm,
                        "model": snap_model,
                        "canonical_model": key,
                        "text": utf16_prefix(&text, 4000),
                        "status": r.get("status").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(200)),
                        "error": null,
                        "duration_ms": (now - started).max(0),
                        "body": body,
                    }),
                );
            }
            Ok(r) => {
                let e = match r.get("error") {
                    Some(Value::Object(o)) if truthy(o.get("message")) => string(o.get("message")),
                    Some(v) if truthy(Some(v)) => string(Some(v)),
                    _ => "probe_failed".into(),
                };
                let status = r
                    .get("status")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!(0));
                self.record_failed(policy, "google", model, started, vm_of(&r), status, &e);
            }
            Err(e) => {
                self.record_failed(policy, "google", model, started, Value::Null, json!(0), &e)
            }
        }
    }

    /// `runPlatformProbe(platform, { model, fallbackDefault })` → the platform / model view.
    pub async fn run_platform_probe(
        &self,
        platform: &str,
        model: &str,
        fallback_default: bool,
    ) -> Value {
        let p = normalize_platform(platform);
        let single = trim(model).to_owned();
        // `if (!singleModel && st.inflight) return st.inflight`: a full run joins the running one.
        let _flight = if single.is_empty() {
            match self.inflight[p].try_lock() {
                Ok(g) => Some(g),
                Err(_) => {
                    let _w = self.inflight[p].lock().await;
                    return self.snapshot(p, "");
                }
            }
        } else {
            None
        };
        let _serial = self.serial.lock().await;
        {
            let mut g = self.inner.lock();
            let st = g.states.get_mut(p).unwrap();
            st.probing = true;
            if single.is_empty() {
                st.last_run_at = self.now();
            }
        }
        if p == "google" {
            self.probe_google(&single).await;
        } else {
            self.probe_vm_platform(p, &single, fallback_default).await;
        }
        // Node returns the view inside `try` (probing still true), then clears the flag.
        let view = self.snapshot(p, &single);
        self.inner.lock().states.get_mut(p).unwrap().probing = false;
        view
    }

    /// `runFleetProbe()`.
    async fn run_fleet(&self) -> Value {
        let cfg = self.config();
        let any = cfg["anthropic"]["enabled"] == true || cfg["openai"]["enabled"] == true;
        if cfg["anthropic"]["enabled"] == true || !any {
            self.run_platform_probe("anthropic", "", !any).await;
        }
        if cfg["openai"]["enabled"] == true {
            self.run_platform_probe("openai", "", false).await;
        }
        self.snapshot("anthropic", "")
    }

    /// `runRealProbe({ platform, model })` (the panel's manual probe).
    pub async fn run_real_probe(&self, platform: &str, model: &str) -> Value {
        let raw = trim(platform).to_lowercase();
        let raw = if raw.is_empty() {
            "all".to_owned()
        } else {
            raw
        };
        let cfg = self.config();
        match raw.as_str() {
            "anthropic" | "claude" => {
                let fb = model.is_empty()
                    && cfg["anthropic"]["models"]
                        .as_array()
                        .is_none_or(Vec::is_empty);
                self.run_platform_probe("anthropic", model, fb).await
            }
            "openai" | "gpt" | "codex" => self.run_platform_probe("openai", model, false).await,
            "google" | "gemini" => self.run_platform_probe("google", model, false).await,
            "fleet" => self.run_fleet().await,
            _ => {
                let any = cfg["anthropic"]["enabled"] == true
                    || cfg["openai"]["enabled"] == true
                    || cfg["google"]["enabled"] == true;
                if !any {
                    self.run_platform_probe("anthropic", "", true).await;
                    return self.snapshot("anthropic", "");
                }
                if cfg["anthropic"]["enabled"] == true {
                    self.run_platform_probe("anthropic", "", false).await;
                }
                if cfg["openai"]["enabled"] == true {
                    self.run_platform_probe("openai", "", false).await;
                }
                if cfg["google"]["enabled"] == true && self.world.has_gemini() {
                    self.run_platform_probe("google", "", false).await;
                }
                self.snapshot("anthropic", "")
            }
        }
    }

    /// `decide(headers, body, protocol, { model, officialTraffic })` → `(action, snapshot, via,
    /// source)`; the shape match is gateway-proto's `is_health_shape`.
    pub fn decide(
        &self,
        headers: &http::HeaderMap,
        body: &Value,
        official: Option<bool>,
    ) -> Decision {
        self.decide_protocol(
            headers,
            body,
            official,
            gateway_proto::health_probe::HealthProbeProtocol::AnthropicMessages,
            &str_or_empty(body.get("model")),
        )
    }

    pub fn decide_protocol(
        &self,
        headers: &http::HeaderMap,
        body: &Value,
        official: Option<bool>,
        protocol: gateway_proto::health_probe::HealthProbeProtocol,
        model_s: &str,
    ) -> Decision {
        let policy = self.world.policy();
        let mut cfg = self.config();
        let p = health_platform(model_s);
        vm2_core::routing::vendors::project_probe(&mut cfg, p);
        let now = self.now() as f64;
        let pc = platform_cfg(&cfg, p);
        let global = path(Some(&cfg), &["cache_default", "enabled"]) == Some(&Value::Bool(true));
        if (pc["enabled"] != true && !global) || cfg["intercept_unofficial"] == false {
            return Decision::pass();
        }
        let hp = gateway_proto::health_probe::HealthProbeConfig::from_routing_json(
            &json!({ "health_probe": cfg }),
        );
        if !gateway_proto::health_probe::is_health_shape(headers, body, &hp, protocol, official) {
            return Decision::pass();
        }
        if !global && !inbound_matches_cache_models(model_s, &cfg) {
            return Decision::pass();
        }
        let g = self.inner.lock();
        let st = &g.states[p];
        let target = self
            .find_model_snapshot(&policy, p, st, trim(model_s), &cfg, now)
            .cloned();
        drop(g);
        let live = target
            .as_ref()
            .is_some_and(|t| snapshot_valid(Some(t), &cfg, now, p) && has_cached_message(Some(t)));
        let prefer = path(Some(&cfg), &["cache_default", "prefer_live_snapshot"])
            != Some(&Value::Bool(false));
        if live && prefer {
            let explicit_pong = pong_instruction(&hp, body);
            let pong = trim(
                &path(Some(&cfg), &["cache_default", "pong_text"])
                    .map(|v| string(Some(v)))
                    .unwrap_or_else(|| "pong".into()),
            )
            .to_lowercase();
            if explicit_pong
                && trim(&str_or_empty(target.as_ref().and_then(|t| t.get("text")))).to_lowercase()
                    != pong
            {
                return Decision {
                    action: "cache",
                    via: Some(HEALTH_VIA_CACHE),
                    source: Some("default"),
                    snapshot: target,
                    want_pong: true,
                };
            }
            return Decision {
                action: "cache",
                via: Some(HEALTH_VIA_CACHE),
                source: Some("snapshot"),
                snapshot: target,
                want_pong: false,
            };
        }
        if global {
            return Decision {
                action: "cache",
                via: Some(HEALTH_VIA_CACHE),
                source: Some("default"),
                snapshot: None,
                want_pong: false,
            };
        }
        if cfg["fail_closed"] == false {
            return Decision::pass();
        }
        if target.as_ref().and_then(|t| t.get("error")) == Some(&json!("no_schedulable_credential"))
        {
            if p == "google" {
                return Decision::pass();
            }
            let live_targets = select_targets_for_model(
                &policy,
                &self.world.list_targets(),
                &cfg,
                p,
                trim(model_s),
                now,
                self.world.fable_requires_max(),
            );
            if !live_targets.is_empty() {
                return Decision::pass();
            }
            return Decision {
                action: "fail",
                via: Some(HEALTH_VIA_UNAVAILABLE),
                source: None,
                snapshot: target,
                want_pong: false,
            };
        }
        Decision::pass()
    }
}

/// What `decide` answers.
#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub action: &'static str,
    pub via: Option<&'static str>,
    pub source: Option<&'static str>,
    pub snapshot: Option<Value>,
    /// `source: default` built for an explicit pong instruction.
    pub want_pong: bool,
}

impl Decision {
    fn pass() -> Self {
        Self {
            action: "pass",
            via: None,
            source: None,
            snapshot: None,
            want_pong: false,
        }
    }
}

fn pong_instruction(hp: &gateway_proto::health_probe::HealthProbeConfig, body: &Value) -> bool {
    let text = first_user_text(body);
    gateway_proto::health_probe::analyze_probe_prompt(&text, &hp.match_cfg)
        .explicit_pong_instruction
}

fn first_user_text(body: &Value) -> String {
    let Some(Value::Array(msgs)) = body.get("messages") else {
        return String::new();
    };
    let Some(m) = msgs
        .iter()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
    else {
        return String::new();
    };
    match m.get("content") {
        Some(Value::String(s)) => trim(s).to_owned(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_owned(),
        _ => String::new(),
    }
}

/// `inboundMatchesCacheModels(body, cfg)`.
fn inbound_matches_cache_models(model: &str, cfg: &Value) -> bool {
    let list = cfg
        .get("cache_models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if list.is_empty() {
        return true;
    }
    let norm = |s: &str| {
        s.to_lowercase()
            .split('[')
            .next()
            .unwrap_or("")
            .trim()
            .to_owned()
    };
    let inbound = norm(model);
    if inbound.is_empty() {
        return false;
    }
    list.iter().any(|id| {
        let n = norm(&string(Some(id)));
        inbound == n || inbound.starts_with(&n) || n.starts_with(&inbound)
    })
}

/// `healthPlatformOf(body)`.
pub fn health_platform(model: &str) -> &'static str {
    if gateway_proto::health_probe::is_gemini_series_id(model) {
        return "google";
    }
    let raw = trim(model);
    let id = bare_model_id(raw).to_lowercase();
    if !raw.is_empty() && is_gpt_series_id(&id) {
        return "openai";
    }
    "anthropic"
}

/// `googleAccountSupportsModel(accounts, model)` without the quota windows (G7 owns Gemini quota):
/// an account with models serves the model when one of its ids shares the exact or base key.
fn google_account_supports(accounts: &[Value], model: &str) -> bool {
    if accounts.is_empty() {
        return false;
    }
    let with: Vec<&Value> = accounts
        .iter()
        .filter(|a| {
            a.get("models")
                .and_then(Value::as_array)
                .is_some_and(|m| !m.is_empty())
        })
        .collect();
    if with.is_empty() {
        return true;
    }
    let base = google_base_key(model);
    with.iter().any(|a| {
        a["models"].as_array().unwrap().iter().any(|m| {
            let id = if let Some(s) = m.as_str() {
                s.to_owned()
            } else {
                str_or_empty(m.get("id"))
            };
            google_base_key(&id) == base
        })
    })
}

/// The S9 port: scheduled per-platform runs on the monitor's own config.
impl vm2_slotjobs::misc::HealthProbePort for HealthProbeMonitor {
    fn probe<'a>(&'a self, p: vm2_slotjobs::misc::ProbePlatform) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let name = match p {
                vm2_slotjobs::misc::ProbePlatform::Anthropic => "anthropic",
                vm2_slotjobs::misc::ProbePlatform::OpenAi => "openai",
                vm2_slotjobs::misc::ProbePlatform::Google => "google",
            };
            let _ = self.run_platform_probe(name, "", false).await;
        })
    }
    fn schedule(&self, p: vm2_slotjobs::misc::ProbePlatform) -> Option<Option<i64>> {
        Some(match p {
            vm2_slotjobs::misc::ProbePlatform::Anthropic => {
                HealthProbeMonitor::schedule(self, "anthropic")
            }
            vm2_slotjobs::misc::ProbePlatform::OpenAi => {
                HealthProbeMonitor::schedule(self, "openai")
            }
            vm2_slotjobs::misc::ProbePlatform::Google => {
                HealthProbeMonitor::schedule(self, "google")
            }
        })
    }
    fn take_kick(&self, p: vm2_slotjobs::misc::ProbePlatform) -> bool {
        HealthProbeMonitor::take_kick(
            self,
            match p {
                vm2_slotjobs::misc::ProbePlatform::Anthropic => "anthropic",
                vm2_slotjobs::misc::ProbePlatform::OpenAi => "openai",
                vm2_slotjobs::misc::ProbePlatform::Google => "google",
            },
        )
    }
    fn run_on_start(&self, p: vm2_slotjobs::misc::ProbePlatform) -> Option<bool> {
        Some(self.config()[p.name()]["run_on_start"] != false)
    }
}

/// `isGptSeriesId(id)` (`/^gpt/i` minus the non-chat families).
fn is_gpt_series_id(id: &str) -> bool {
    let s = trim(id).to_lowercase();
    const SKIP: [&str; 12] = [
        "whisper",
        "tts-",
        "dall-e",
        "chatgpt-image",
        "gpt-image",
        "text-embedding",
        "text-moderation",
        "omni-moderation",
        "davinci",
        "babbage",
        "curie",
        "",
    ];
    s.starts_with("gpt") && !SKIP[..11].iter().any(|p| s.starts_with(p))
}

#[cfg(test)]
mod openai_health_probe_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vm2_slotjobs::misc::{HealthProbePort, ProbePlatform};

    struct MockOpenAiWorld {
        policy: Arc<ModelPolicy>,
        targets: Vec<Value>,
        gpt_models: Vec<Value>,
        calls: Arc<AtomicUsize>,
    }

    impl HealthWorld for MockOpenAiWorld {
        fn list_targets(&self) -> Vec<Value> {
            self.targets.clone()
        }

        fn run_chat<'a>(
            &'a self,
            vm: &'a Value,
            real: &'a Value,
        ) -> BoxFut<'a, Result<Value, String>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let model = real["model"].as_str().unwrap_or("");
                let vm_id = vm["id"].as_str().unwrap_or("");
                Ok(json!({
                    "ok": true,
                    "status": 200,
                    "vm_id": vm_id,
                    "model": model,
                    "text": "pong",
                    "body": {
                        "id": format!("resp_{model}"),
                        "model": model,
                        "content": [{ "type": "text", "text": "pong" }],
                    }
                }))
            })
        }

        fn policy(&self) -> Arc<ModelPolicy> {
            self.policy.clone()
        }

        fn gpt_models(&self) -> Vec<Value> {
            self.gpt_models.clone()
        }
    }

    #[tokio::test]
    async fn openai_platform_schedules_expands_all_models_and_probes_codex_slots() {
        let policy = Arc::new(ModelPolicy::new(json!({ "models": {} })));
        let calls = Arc::new(AtomicUsize::new(0));
        let world = Arc::new(MockOpenAiWorld {
            policy: policy.clone(),
            targets: vec![
                // Valid Codex slot with codex access_token
                json!({
                    "id": "codex-slot-1",
                    "platform": "openai",
                    "codex_kernel": true,
                    "status": "running",
                    "schedulable": true,
                    "codex": { "access_token": "tok-1" }
                }),
                // Revoked Codex slot must be filtered out by is_target
                json!({
                    "id": "codex-slot-revoked",
                    "platform": "openai",
                    "codex_kernel": true,
                    "status": "running",
                    "schedulable": true,
                    "codex": {
                        "access_token": "tok-2",
                        "refresh_error": "oauth_revoked"
                    }
                }),
                // Claude slot must not be picked for openai probe
                json!({
                    "id": "claude-slot-1",
                    "status": "running",
                    "schedulable": true,
                    "claude": { "access_token": "claude-tok" }
                }),
            ],
            gpt_models: vec![
                json!({ "id": "gpt-5.4", "display_name": "GPT-5.4", "family": "codex", "enabled": true }),
                json!({ "id": "gpt-5.4-mini", "display_name": "GPT-5.4 Mini", "family": "codex", "enabled": true }),
                json!({ "id": "gpt-5.3-codex", "display_name": "GPT-5.3 Codex", "family": "codex", "enabled": false }),
            ],
            calls: calls.clone(),
        });

        let cfg = json!({
            "realtime_probe": true,
            "run_on_start": true,
            "openai": {
                "enabled": true,
                "interval_sec": 180,
                "all_models": true
            }
        });
        let monitor = HealthProbeMonitor::new(world, Some(&cfg), Arc::new(|| 1_700_000_000_000));

        // 1. Scheduling is enabled for OpenAI both directly and via HealthProbePort
        assert_eq!(monitor.schedule("openai"), Some(180_000));
        assert_eq!(
            HealthProbePort::schedule(monitor.as_ref(), ProbePlatform::OpenAi),
            Some(Some(180_000))
        );

        // 2. all_models=true expands enabled GPT catalog models
        let norm_cfg = monitor.config();
        let expanded = resolve_probe_models_with_gpt(
            &policy,
            "openai",
            &norm_cfg,
            None,
            &monitor.world.gpt_models(),
        );
        assert_eq!(expanded, vec!["gpt-5.4", "gpt-5.4-mini"]);

        // 3. Real probe runs against codex-slot-1 and populates openai snapshot view
        let snap = monitor.run_real_probe("openai", "").await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(snap["platform"], "openai");
        assert_eq!(snap["ok"], true);
        assert_eq!(snap["total_models"], 2);
        assert_eq!(snap["ok_models"], 2);
        assert_eq!(snap["failed_models"], 0);
        let models = snap["models"].as_array().expect("models array");
        assert_eq!(models[0]["vm_id"], "codex-slot-1");
        assert_eq!(models[0]["model"], "gpt-5.4");
        assert_eq!(models[1]["model"], "gpt-5.4-mini");
    }

    #[test]
    fn v2_p2_health_probe_multibyte_model_id_does_not_panic() {
        let policy = ModelPolicy::new(json!({ "models": {} }));
        assert_eq!(
            canonical_key(&policy, "google", "一二三/gemini-2.5-flash"),
            "gemini-2.5-flash"
        );
        assert_eq!(
            google_base_key("一二三/gemini-2.5-flash"),
            "gemini-2.5-flash"
        );
        assert_eq!(
            canonical_key(&policy, "google", "ag-一二三/gemini-2.5-flash"),
            "gemini-2.5-flash"
        );
        assert_eq!(google_base_key("ag-一二三测试"), "ag-一二三测试");
        assert_eq!(
            canonical_key(&policy, "google", "google/gemini-2.5-flash"),
            "gemini-2.5-flash"
        );
    }
}
