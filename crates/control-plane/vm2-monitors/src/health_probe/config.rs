use super::*;

pub(super) fn bare_model_id(raw: &str) -> String {
    let s = trim(raw);
    if s.is_empty() {
        return String::new();
    }
    s.split('/')
        .rfind(|p| !p.is_empty())
        .unwrap_or(s)
        .to_owned()
}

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

fn strip_1m(s: &str) -> &str {
    vm2_sched_helpers::dataplane::model_policy::strip_claude_code_1m_suffix(s)
}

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

pub(super) fn n(x: f64) -> Value {
    crate::js::num(x)
}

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

pub(super) fn platform_cfg<'a>(cfg: &'a Value, p: &str) -> &'a Value {
    match cfg.get(p) {
        Some(v @ Value::Object(_)) => v,
        _ if p == "google" && cfg.get("gemini").is_some_and(Value::is_object) => &cfg["gemini"],
        _ => &Value::Null,
    }
}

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
