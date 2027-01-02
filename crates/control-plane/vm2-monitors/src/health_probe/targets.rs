use super::*;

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

pub fn resolve_probe_models(
    policy: &ModelPolicy,
    platform: &str,
    cfg: &Value,
    gemini_catalog: Option<&Value>,
) -> Vec<String> {
    resolve_probe_models_with_gpt(policy, platform, cfg, gemini_catalog, &[])
}

pub(super) fn is_gpt_series_id(id: &str) -> bool {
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
