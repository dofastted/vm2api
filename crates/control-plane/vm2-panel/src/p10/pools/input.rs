use super::*;

const NAME_MAX: usize = 64;
const SLUG_MAX: usize = 64;
const SYSTEM_PROMPT_MAX_BYTES: usize = 64 * 1024;
const MAX_FALLBACK_DEPTH: usize = 3;
const VALID_PROVIDER_SCOPES: [&str; 5] = ["anthropic", "openai", "google", "api", "mixed"];
const VALID_POOL_ROLES: [&str; 5] = ["primary", "standard", "overflow", "downgrade", "dedicated"];
const VALID_INTRA_TIER: [&str; 7] = [
    "least_inflight_swrr",
    "balanced",
    "quota_balanced",
    "fill",
    "cache_first",
    "ordered",
    "inherit",
];
const VALID_OVERFLOW_POLICIES: [&str; 3] = ["spill_immediately", "wait_then_spill", "strict"];
const VALID_PROMPT_MODES: [&str; 6] = [
    "official",
    "zero_inject",
    "override",
    "append",
    "passthrough",
    "inherit_global",
];
const VALID_PROMPT_PRESETS: [&str; 3] = ["official_full", "official", "official_303"];
const VALID_CLIENT_SYSTEM_POLICIES: [&str; 3] = ["prepend_pool", "append_pool", "replace_client"];
const VALID_JEV_PROFILES: [&str; 4] = [
    "inherit_global",
    "enforce",
    "downgrade_only",
    "bypass_trusted",
];
const VALID_NODE_TYPES: [&str; 4] = ["claude_vm", "codex_vm", "gemini_env", "api_endpoint"];

fn default_of(k: &str) -> Value {
    match k {
        "description" | "system_prompt_text" => json!(""),
        "enabled" | "machine_sticky_enabled" | "session_sticky_enabled" => json!(true),
        "exclusive_members" | "allow_cross_prompt_fallback" => json!(false),
        "provider_scope" => json!("mixed"),
        "pool_role" => json!("standard"),
        "sort_order" => json!(0),
        "session_busy_wait_ms" => json!(5000),
        "intra_tier_strategy" => json!("inherit"),
        "session_queue_max" => json!(16),
        "session_queue_timeout_ms" => json!(60000),
        "queue_wait_ms" => json!(15000),
        "queue_max" => json!(50),
        "machine_ttl_seconds" => json!(604800),
        "session_ttl_seconds" => json!(86400),
        "session_overflow_policy" => json!("wait_then_spill"),
        "system_prompt_preset" => json!("official_full"),
        "client_system_policy" => json!("prepend_pool"),
        "jev_profile" => json!("inherit_global"),
        _ => Value::Null,
    }
}

fn parse_int_in_range(v: &Value, min: f64, max: f64, field: &str) -> Result<f64, PoolErr> {
    let x = to_number(v);
    if !x.is_finite() || x.fract() != 0.0 || x < min || x > max {
        return Err(bad(
            &format!("invalid_{field}"),
            format!(
                "{field} 必须是 {}–{} 之间的整数",
                to_js_string(&n(min)),
                to_js_string(&n(max))
            ),
        ));
    }
    Ok(x)
}

fn runtime_capability_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
}

type Pattern<'a> = Option<(fn(&str) -> bool, &'a str)>;

fn string_list(
    raw: &Value,
    code: &str,
    invalid: &str,
    pattern: Pattern<'_>,
) -> Result<Vec<Value>, PoolErr> {
    match raw {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => {
            let mut out: Vec<Value> = Vec::new();
            let mut seen = HashSet::new();
            for item in items {
                if pattern.is_some() && !item.is_string() {
                    return Err(bad(code, pattern.map_or(invalid, |p| p.1)));
                }
                let s = if item.is_null() {
                    String::new()
                } else {
                    js_str(item)
                };
                let t = js_trim(&s).to_owned();
                if t.is_empty() {
                    if let Some((_, m)) = pattern {
                        return Err(bad(code, m));
                    }
                    continue;
                }
                if let Some((f, m)) = pattern {
                    if !f(&t) {
                        return Err(bad(code, m));
                    }
                }
                if !seen.insert(t.clone()) {
                    continue;
                }
                out.push(Value::String(t));
                if out.len() >= 32 {
                    break;
                }
            }
            Ok(out)
        }
        Value::String(s) => {
            let t = js_trim(s);
            if t.is_empty() {
                return Ok(Vec::new());
            }
            if t.starts_with('[') {
                let parsed =
                    vm2_core::jscompat_local::json::parse(t).map_err(|_| bad(code, invalid))?;
                if !parsed.is_array() {
                    return Err(bad(code, invalid));
                }
                return string_list(&parsed, code, invalid, pattern);
            }
            let parts: Vec<Value> = t
                .split(',')
                .map(|p| js_trim(p).to_owned())
                .filter(|p| !p.is_empty())
                .map(Value::String)
                .collect();
            string_list(&Value::Array(parts), code, invalid, pattern)
        }
        _ => Err(bad(code, invalid)),
    }
}

fn validate_prompt_policy(scope: &str, mode: &str, text: &str) -> Result<(), PoolErr> {
    if !VALID_PROMPT_MODES.contains(&mode) {
        return Err(bad(
            "invalid_system_prompt_mode",
            format!("不支持的 system_prompt_mode: {mode}"),
        ));
    }
    if is_prompt_locked_provider(scope) && mode != "passthrough" {
        return Err(bad(
            "pool_prompt_unsupported_provider",
            format!("provider_scope={scope} 不支持池级 System Prompt 注入，必须锁定为 passthrough"),
        ));
    }
    if mode == "override" || mode == "append" {
        if js_trim(text).is_empty() {
            return Err(bad(
                "prompt_empty",
                "override / append 模式下 system_prompt_text 不能为空",
            ));
        }
        let bytes = text.len();
        if bytes > SYSTEM_PROMPT_MAX_BYTES {
            return Err(bad(
                "prompt_too_large",
                format!("提示词正文超出 64 KiB 上限（当前 {bytes} 字节）"),
            ));
        }
    }
    Ok(())
}

fn clamp_default_int(raw: Option<&Value>, min: f64, max: f64, fallback: f64) -> f64 {
    match raw {
        None | Some(Value::Null) | Some(Value::Bool(_)) => fallback,
        Some(Value::String(s)) if s.is_empty() => fallback,
        Some(v) => {
            let x = to_number(v);
            if !x.is_finite() {
                fallback
            } else {
                x.trunc().clamp(min, max)
            }
        }
    }
}

fn normalize_intra_tier_strategy_input(
    raw: Option<&Value>,
    existing: Option<&Value>,
) -> Result<String, PoolErr> {
    if let Some(v) = raw {
        if v.is_null() {
            return Ok("inherit".to_owned());
        }
        let Some(raw_str) = v.as_str() else {
            let shown = js_str(v);
            return Err(bad(
                "invalid_intra_tier_strategy",
                format!("不支持的 intra_tier_strategy: {shown}"),
            ));
        };
        let trimmed = js_trim(raw_str);
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("inherit") {
            return Ok("inherit".to_owned());
        }
        if VALID_INTRA_TIER.contains(&trimmed) {
            return Ok(trimmed.to_owned());
        }
        return Err(bad(
            "invalid_intra_tier_strategy",
            format!("不支持的 intra_tier_strategy: {trimmed}"),
        ));
    }
    let fallback = nn(existing)
        .map(to_js_string)
        .unwrap_or_else(|| "inherit".to_owned());
    let trimmed = js_trim(&fallback);
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("inherit") {
        return Ok("inherit".to_owned());
    }
    if VALID_INTRA_TIER.contains(&trimmed) {
        return Ok(trimmed.to_owned());
    }
    Err(bad(
        "invalid_intra_tier_strategy",
        format!("不支持的 intra_tier_strategy: {trimmed}"),
    ))
}

pub fn validate_pool_input(
    body: &Value,
    existing: Option<&Value>,
    routing: &Value,
) -> Result<Map<String, Value>, PoolErr> {
    let empty = Map::new();
    let raw = body.as_object().unwrap_or(&empty);
    let has = |k: &str| raw.contains_key(k);
    let ex = |k: &str| existing.and_then(|e| e.get(k));
    let ex_or_default = |k: &str| nn(ex(k)).cloned().unwrap_or_else(|| default_of(k));
    let s = |v: &Value| js_str(v);

    let name = if has("name") {
        let v = &raw["name"];
        js_trim(&if truthy(v) { s(v) } else { String::new() }).to_owned()
    } else {
        ex("name").map(to_js_string).unwrap_or_default()
    };
    if name.is_empty() || name.encode_utf16().count() > NAME_MAX {
        return Err(bad(
            "invalid_pool_name",
            format!("分组池名称需要 1–{NAME_MAX} 个字符"),
        ));
    }
    let mut slug = match existing {
        Some(e) => e.get("slug").map(to_js_string).unwrap_or_default(),
        None => slugify_pool_name(&name, ""),
    };
    if has("slug") {
        let v = &raw["slug"];
        let t = js_trim(&if truthy(v) { s(v) } else { String::new() }).to_owned();
        if !t.is_empty() {
            slug = js_trim(&s(v)).to_lowercase();
        }
    }
    let slug_ok = !slug.is_empty()
        && slug.len() <= SLUG_MAX
        && slug.as_bytes()[0].is_ascii_alphanumeric()
        && !slug.as_bytes()[0].is_ascii_uppercase()
        && slug
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-');
    if !slug_ok {
        return Err(bad(
            "invalid_pool_slug",
            format!("slug 须为 1–{SLUG_MAX} 位小写字母/数字/连字符/下划线"),
        ));
    }

    let raw_scope = if has("provider_scope") {
        js_trim(&s(&raw["provider_scope"])).to_lowercase()
    } else if existing.is_some() {
        ex("provider_scope").map(to_js_string).unwrap_or_default()
    } else {
        "mixed".into()
    };
    let provider_scope = if raw_scope == "gemini" {
        "google".to_owned()
    } else {
        raw_scope
    };
    if !VALID_PROVIDER_SCOPES.contains(&provider_scope.as_str()) {
        let shown = raw.get("provider_scope").map_or("undefined".into(), s);
        return Err(bad(
            "invalid_provider_scope",
            format!("不支持的 provider_scope: {shown}"),
        ));
    }

    let pick_enum = |k: &str, valid: &[&str], code: &str| -> Result<String, PoolErr> {
        let v = if has(k) {
            js_trim(&s(&raw[k])).to_owned()
        } else {
            to_js_string(&ex_or_default(k))
        };
        if !valid.contains(&v.as_str()) {
            return Err(bad(code, format!("不支持的 {k}: {v}")));
        }
        Ok(v)
    };
    let pool_role = pick_enum("pool_role", &VALID_POOL_ROLES, "invalid_pool_role")?;
    let intra_tier_strategy = normalize_intra_tier_strategy_input(
        has("intra_tier_strategy").then(|| &raw["intra_tier_strategy"]),
        ex("intra_tier_strategy"),
    )?;
    let session_overflow_policy = pick_enum(
        "session_overflow_policy",
        &VALID_OVERFLOW_POLICIES,
        "invalid_session_overflow_policy",
    )?;
    let jev_profile = pick_enum("jev_profile", &VALID_JEV_PROFILES, "invalid_jev_profile")?;

    let system_prompt_mode = if has("system_prompt_mode") {
        js_trim(&s(&raw["system_prompt_mode"])).to_lowercase()
    } else if existing.is_some() {
        ex("system_prompt_mode")
            .map(to_js_string)
            .unwrap_or_default()
    } else {
        default_system_prompt_mode_for_provider(&provider_scope).to_owned()
    };
    let lower_of = |k: &str| -> String {
        let v = if has(k) {
            raw[k].clone()
        } else {
            ex_or_default(k)
        };
        js_trim(&if v.is_null() && has(k) {
            "null".to_owned()
        } else {
            s(&v)
        })
        .to_lowercase()
    };
    let raw_preset = lower_of("system_prompt_preset");
    if !VALID_PROMPT_PRESETS.contains(&raw_preset.as_str()) {
        return Err(bad(
            "invalid_system_prompt_preset",
            format!("不支持的 system_prompt_preset: {raw_preset}"),
        ));
    }
    let system_prompt_preset = if raw_preset == "official_303" {
        "official_full".to_owned()
    } else {
        raw_preset
    };
    let client_system_policy = lower_of("client_system_policy");
    if !VALID_CLIENT_SYSTEM_POLICIES.contains(&client_system_policy.as_str()) {
        return Err(bad(
            "invalid_client_system_policy",
            format!("不支持的 client_system_policy: {client_system_policy}"),
        ));
    }
    let system_prompt_text = if has("system_prompt_text") {
        match &raw["system_prompt_text"] {
            Value::Null => String::new(),
            v => s(v),
        }
    } else {
        to_js_string(&ex_or_default("system_prompt_text"))
    };
    validate_prompt_policy(&provider_scope, &system_prompt_mode, &system_prompt_text)?;

    let sticky = routing.get("sticky").filter(|v| v.is_object());
    let sticky_default = |k: &str| -> Value {
        if existing.is_some() {
            return default_of(k);
        }
        let g = |a: &str, b: &str| nn(at(sticky, &[a])).or_else(|| at(sticky, &[b]));
        match k {
            "machine_ttl_seconds" => n(clamp_default_int(
                g("machine_ttl_seconds", "device_ttl_seconds"),
                60.0,
                2_592_000.0,
                604_800.0,
            )),
            _ => n(clamp_default_int(
                g("session_ttl_seconds", "ttl_seconds"),
                60.0,
                604_800.0,
                86_400.0,
            )),
        }
    };
    let int_field = |k: &str, min: f64, max: f64, sticky_ttl: bool| -> Result<Value, PoolErr> {
        if has(k) {
            return Ok(n(parse_int_in_range(&raw[k], min, max, k)?));
        }
        Ok(nn(ex(k)).cloned().unwrap_or_else(|| {
            if sticky_ttl {
                sticky_default(k)
            } else {
                default_of(k)
            }
        }))
    };
    let machine_ttl_seconds = int_field("machine_ttl_seconds", 60.0, 2_592_000.0, true)?;
    let session_ttl_seconds = int_field("session_ttl_seconds", 60.0, 604_800.0, true)?;
    let session_queue_max = int_field("session_queue_max", 1.0, 128.0, false)?;
    let session_queue_timeout_ms = int_field("session_queue_timeout_ms", 1000.0, 300_000.0, false)?;
    let queue_wait_ms = int_field("queue_wait_ms", 0.0, 600_000.0, false)?;
    let queue_max = int_field("queue_max", 1.0, 999.0, false)?;
    let session_busy_wait_ms = int_field("session_busy_wait_ms", 0.0, 30_000.0, false)?;
    let unbound_idle = if has("unbound_idle_first_window_seconds") {
        let v = &raw["unbound_idle_first_window_seconds"];
        if v.is_null() || js_trim(&s(v)).is_empty() {
            Value::Null
        } else {
            n(parse_int_in_range(
                v,
                0.0,
                86_400.0,
                "unbound_idle_first_window_seconds",
            )?)
        }
    } else {
        nn(ex("unbound_idle_first_window_seconds"))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let sort_order = int_field("sort_order", -10_000.0, 10_000.0, false)?;

    let plan_tags = if has("plan_tags") || has("plan_tags_json") {
        let v = raw
            .get("plan_tags")
            .or_else(|| raw.get("plan_tags_json"))
            .unwrap();
        Value::Array(string_list(
            v,
            "invalid_plan_tags",
            "plan_tags 必须是字符串数组",
            None,
        )?)
    } else {
        nn(ex("plan_tags")).cloned().unwrap_or(json!([]))
    };
    let caps = if has("required_runtime_capabilities") || has("required_runtime_capabilities_json")
    {
        let v = raw
            .get("required_runtime_capabilities")
            .or_else(|| raw.get("required_runtime_capabilities_json"))
            .unwrap();
        Value::Array(string_list(
            v,
            "invalid_required_runtime_capabilities",
            "required_runtime_capabilities 必须是字符串数组",
            Some((
                runtime_capability_ok,
                "required_runtime_capabilities 项必须是 1–64 位字母/数字/下划线/点/冒号/连字符",
            )),
        )?)
    } else {
        nn(ex("required_runtime_capabilities"))
            .cloned()
            .unwrap_or(json!([]))
    };
    let fallback_pool_id = if has("fallback_pool_id") {
        let v = &raw["fallback_pool_id"];
        if v.is_null() || js_trim(&s(v)).is_empty() {
            Value::Null
        } else {
            json!(js_trim(&s(v)))
        }
    } else {
        nn(ex("fallback_pool_id")).cloned().unwrap_or(Value::Null)
    };
    let flag = |k: &str| -> Value {
        if has(k) {
            Value::Bool(truthy(&raw[k]))
        } else {
            nn(ex(k)).cloned().unwrap_or_else(|| default_of(k))
        }
    };
    let enabled = flag("enabled");
    let exclusive_members = flag("exclusive_members");
    let locked = is_prompt_locked_provider(&provider_scope);
    let allow_cross = if locked {
        Value::Bool(false)
    } else {
        flag("allow_cross_prompt_fallback")
    };
    let description = if has("description") {
        match &raw["description"] {
            Value::Null => String::new(),
            v => s(v),
        }
    } else {
        ex("description").map(to_js_string).unwrap_or_default()
    };

    let mut out = Map::new();
    if existing.is_none() {
        if let Some(id) = raw.get("id").filter(|v| truthy(v)) {
            out.insert("id".into(), json!(js_trim(&s(id))));
        }
    }
    out.insert("name".into(), json!(name));
    out.insert("slug".into(), json!(slug));
    out.insert("description".into(), json!(description));
    out.insert("enabled".into(), enabled);
    out.insert("exclusive_members".into(), exclusive_members);
    out.insert("provider_scope".into(), json!(provider_scope));
    out.insert("plan_tags".into(), plan_tags);
    out.insert("pool_role".into(), json!(pool_role));
    out.insert("sort_order".into(), sort_order);
    out.insert("fallback_pool_id".into(), fallback_pool_id);
    out.insert("allow_cross_prompt_fallback".into(), allow_cross);
    out.insert("intra_tier_strategy".into(), json!(intra_tier_strategy));
    out.insert("session_queue_max".into(), session_queue_max);
    out.insert("session_queue_timeout_ms".into(), session_queue_timeout_ms);
    out.insert("queue_wait_ms".into(), queue_wait_ms);
    out.insert("queue_max".into(), queue_max);
    out.insert(
        "machine_sticky_enabled".into(),
        flag("machine_sticky_enabled"),
    );
    out.insert("machine_ttl_seconds".into(), machine_ttl_seconds);
    out.insert(
        "session_sticky_enabled".into(),
        flag("session_sticky_enabled"),
    );
    out.insert("session_ttl_seconds".into(), session_ttl_seconds);
    out.insert("session_busy_wait_ms".into(), session_busy_wait_ms);
    out.insert(
        "session_overflow_policy".into(),
        json!(session_overflow_policy),
    );
    out.insert("unbound_idle_first_window_seconds".into(), unbound_idle);
    out.insert("system_prompt_mode".into(), json!(system_prompt_mode));
    out.insert("system_prompt_preset".into(), json!(system_prompt_preset));
    out.insert(
        "system_prompt_text".into(),
        json!(if locked {
            String::new()
        } else {
            system_prompt_text
        }),
    );
    out.insert("client_system_policy".into(), json!(client_system_policy));
    out.insert("jev_profile".into(), json!(jev_profile));
    let allowed_models = if has("allowed_models") || has("allowed_models_json") {
        let v = raw
            .get("allowed_models")
            .or_else(|| raw.get("allowed_models_json"))
            .unwrap();
        Value::Array(string_list(
            v,
            "invalid_allowed_models",
            "allowed_models 必须是字符串数组",
            None,
        )?)
    } else {
        nn(ex("allowed_models")).cloned().unwrap_or(json!([]))
    };
    let prompt_mask_mode = if locked {
        "inherit".to_owned()
    } else if has("prompt_mask_mode") {
        let v = &raw["prompt_mask_mode"];
        let s_raw = if v.is_null() {
            String::new()
        } else {
            js_trim(&js_str(v)).to_ascii_lowercase()
        };
        match s_raw.as_str() {
            "" | "inherit" => "inherit".to_owned(),
            "on" => "on".to_owned(),
            "off" => "off".to_owned(),
            other => {
                return Err(bad(
                    "invalid_prompt_mask_mode",
                    format!("不支持的 prompt_mask_mode: {other}"),
                ));
            }
        }
    } else {
        ex("prompt_mask_mode")
            .and_then(Value::as_str)
            .map(|s| match s.trim().to_ascii_lowercase().as_str() {
                "on" => "on",
                "off" => "off",
                _ => "inherit",
            })
            .unwrap_or("inherit")
            .to_owned()
    };
    let parsed_thinking_sig_mode = if has("thinking_signature_replace_mode") {
        let v = &raw["thinking_signature_replace_mode"];
        let s_raw = if v.is_null() {
            String::new()
        } else {
            js_trim(&js_str(v)).to_ascii_lowercase()
        };
        match s_raw.as_str() {
            "" | "inherit" => "inherit".to_owned(),
            "on" => "on".to_owned(),
            "off" => "off".to_owned(),
            other => {
                return Err(bad(
                    "invalid_thinking_signature_replace_mode",
                    format!("不支持的 thinking_signature_replace_mode: {other}"),
                ));
            }
        }
    } else {
        ex("thinking_signature_replace_mode")
            .and_then(Value::as_str)
            .map(|s| match s.trim().to_ascii_lowercase().as_str() {
                "on" => "on",
                "off" => "off",
                _ => "inherit",
            })
            .unwrap_or("inherit")
            .to_owned()
    };
    let thinking_signature_replace_mode = if locked || system_prompt_mode != "zero_inject" {
        "inherit".to_owned()
    } else {
        parsed_thinking_sig_mode
    };
    let parsed_service_tier_policy = if has("service_tier_policy") {
        normalize_service_tier_policy(raw.get("service_tier_policy"))?
    } else if provider_scope == "openai" {
        normalize_service_tier_policy(ex("service_tier_policy"))
            .unwrap_or_else(|_| "follow_client".to_owned())
    } else {
        "follow_client".to_owned()
    };
    if provider_scope != "openai" && parsed_service_tier_policy != "follow_client" {
        return Err(bad(
            "pool_service_tier_unsupported_provider",
            format!("provider_scope={provider_scope} 仅支持 service_tier_policy=follow_client"),
        ));
    }
    let claude_client_policy = if has("claude_client_policy") {
        let v = &raw["claude_client_policy"];
        if v.is_null() {
            Value::Null
        } else {
            let s_raw = js_trim(&js_str(v)).to_ascii_lowercase();
            match s_raw.as_str() {
                "" | "inherit" | "default" => Value::Null,
                "off" | "claude_code" | "claude_code_or_omp" => json!(s_raw),
                other => {
                    return Err(bad(
                        "invalid_claude_client_policy",
                        format!("不支持的 claude_client_policy: {other}"),
                    ));
                }
            }
        }
    } else {
        nn(ex("claude_client_policy"))
            .cloned()
            .unwrap_or(Value::Null)
    };
    out.insert("required_runtime_capabilities".into(), caps);
    out.insert("allowed_models".into(), allowed_models);
    out.insert("prompt_mask_mode".into(), json!(prompt_mask_mode));
    out.insert(
        "thinking_signature_replace_mode".into(),
        json!(thinking_signature_replace_mode),
    );
    out.insert(
        "service_tier_policy".into(),
        json!(parsed_service_tier_policy),
    );
    out.insert("claude_client_policy".into(), claude_client_policy);
    let foreign = raw
        .get("reject_foreign_session")
        .or_else(|| ex("reject_foreign_session"))
        .cloned()
        .unwrap_or(Value::Null);
    if !foreign.is_null() && !matches!(foreign.as_str(), Some("off" | "observe" | "enforce")) {
        return Err(bad(
            "invalid_reject_foreign_session",
            "外来会话策略必须是 null、off、observe 或 enforce",
        ));
    }
    out.insert("reject_foreign_session".into(), foreign);
    Ok(out)
}

pub fn validate_fallback_chain(
    pool_id: &str,
    next_fallback: Option<&str>,
    source: &Value,
    all: &[Value],
) -> Result<Vec<Value>, PoolErr> {
    let id_of = |p: &Value| p.get("id").map(to_js_string).unwrap_or_default();
    let str_of = |p: &Value, k: &str| p.get(k).map(to_js_string).unwrap_or_default();
    let fb_of = |p: &Value| {
        p.get("fallback_pool_id")
            .filter(|v| truthy(v))
            .map(to_js_string)
    };
    let mut simulated: Vec<(String, Value)> = all.iter().map(|p| (id_of(p), p.clone())).collect();
    let mut src = source.clone();
    if let Some(o) = src.as_object_mut() {
        o.insert("id".into(), json!(pool_id));
        o.insert(
            "fallback_pool_id".into(),
            next_fallback.map_or(Value::Null, |f| json!(f)),
        );
    }
    match simulated.iter_mut().find(|(id, _)| id == pool_id) {
        Some(slot) => slot.1 = src.clone(),
        None => simulated.push((pool_id.to_owned(), src.clone())),
    }
    let get = |id: &str| simulated.iter().find(|(k, _)| k == id).map(|(_, v)| v);
    let check_from = |start: &str| -> Result<(), PoolErr> {
        let Some(st) = get(start) else {
            return Ok(());
        };
        let Some(mut cur) = fb_of(st) else {
            return Ok(());
        };
        let mut seen = vec![start.to_owned()];
        loop {
            if cur == start || seen.contains(&cur) {
                let mut chain = seen.clone();
                chain.push(cur.clone());
                return Err(bad(
                    "fallback_cycle",
                    format!("检测到 Fallback 环形引用：{}", chain.join(" -> ")),
                ));
            }
            let Some(target) = get(&cur) else {
                return Err(bad(
                    "fallback_pool_not_found",
                    format!("Fallback 目标池不存在: {cur}"),
                ));
            };
            seen.push(cur.clone());
            if seen.len() > MAX_FALLBACK_DEPTH {
                return Err(bad(
                    "fallback_depth_exceeded",
                    format!("Fallback 链长度不能超过 {MAX_FALLBACK_DEPTH} 层"),
                ));
            }
            match fb_of(target) {
                Some(f) => cur = f,
                None => return Ok(()),
            }
        }
    };
    let mut warnings = Vec::new();
    let locked = |p: &Value| is_prompt_locked_provider(&str_of(p, "provider_scope"));
    if let Some(next) = next_fallback {
        if next == pool_id {
            return Err(bad("fallback_self", "Fallback 目标不能指向自身"));
        }
        let Some(target) = all.iter().find(|p| id_of(p) == next) else {
            return Err(bad(
                "fallback_pool_not_found",
                format!("Fallback 目标池不存在: {next}"),
            ));
        };
        check_from(pool_id)?;
        let involves = !locked(source) && !locked(target);
        let (sm, tm) = (
            str_of(source, "system_prompt_mode"),
            str_of(target, "system_prompt_mode"),
        );
        if involves && sm != tm {
            if !source
                .get("allow_cross_prompt_fallback")
                .is_some_and(truthy)
            {
                return Err(bad(
                    "fallback_cross_prompt_forbidden",
                    format!(
                        "目标池「{}」的 Prompt 模式（{tm}）与本池（{sm}）不一致；默认禁止跨 Prompt 回落",
                        str_of(target, "name")
                    ),
                ));
            }
            warnings.push(json!({
                "code": "fallback_cross_prompt",
                "target_pool_id": target.get("id").cloned().unwrap_or(Value::Null),
                "message": format!("已开启跨 Prompt 回落：{sm} -> {tm}"),
            }));
        }
    }
    for (pid, p) in &simulated {
        if pid != pool_id && fb_of(p).is_some() {
            check_from(pid)?;
            if fb_of(p).as_deref() == Some(pool_id) {
                let involves = !locked(p) && !locked(source);
                let (pm, sm) = (
                    str_of(p, "system_prompt_mode"),
                    str_of(source, "system_prompt_mode"),
                );
                if involves && pm != sm {
                    if !p.get("allow_cross_prompt_fallback").is_some_and(truthy) {
                        return Err(bad(
                            "fallback_cross_prompt_forbidden",
                            format!(
                                "上游池「{}」的 Fallback 指向本池且未开启跨 Prompt 回落（{pm} -> {sm}）",
                                str_of(p, "name")
                            ),
                        ));
                    }
                    warnings.push(json!({
                        "code": "fallback_cross_prompt",
                        "source_pool_id": p.get("id").cloned().unwrap_or(Value::Null),
                        "target_pool_id": pool_id,
                        "message": format!("上游池「{}」已开启跨 Prompt 回落：{pm} -> {sm}", str_of(p, "name")),
                    }));
                }
            }
        }
    }
    Ok(warnings)
}

pub fn normalize_member_list(
    raw: Option<&Value>,
    vm_by_id: &HashMap<String, Value>,
    ep_by_id: &HashMap<String, Value>,
) -> Result<Vec<Value>, PoolErr> {
    let Some(Value::Array(items)) = raw else {
        return Err(bad("invalid_pool_members", "members 必须是数组"));
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (i, item) in items.iter().enumerate() {
        if !item.is_object() && !item.is_array() || !truthy(item) {
            return Err(bad("invalid_pool_members", "成员项必须是对象"));
        }
        let field = |k: &str| {
            let v = item.get(k).filter(|v| truthy(v));
            js_trim(&v.map(js_str).unwrap_or_default()).to_owned()
        };
        let node_type = field("node_type");
        let node_id = field("node_id");
        if !VALID_NODE_TYPES.contains(&node_type.as_str()) {
            return Err(bad(
                "invalid_node_type",
                format!("不支持的节点类型: {node_type}"),
            ));
        }
        if node_id.is_empty() {
            return Err(bad("invalid_node_id", "node_id 不能为空"));
        }
        if !seen.insert(format!("{node_type}:{node_id}")) {
            continue;
        }
        if node_type == "claude_vm" || node_type == "codex_vm" {
            match vm_by_id.get(&node_id) {
                Some(vm) => {
                    let expected = if is_codex_vm(vm) {
                        "codex_vm"
                    } else {
                        "claude_vm"
                    };
                    if expected != node_type {
                        return Err(bad(
                            "member_type_mismatch",
                            format!("槽位 {node_id} 实际类型为 {expected}，与 {node_type} 不符"),
                        ));
                    }
                }
                None if !vm_by_id.is_empty() => {
                    return Err(bad("member_not_found", format!("槽位 {node_id} 不存在")));
                }
                None => {}
            }
        }
        if node_type == "api_endpoint" && !ep_by_id.is_empty() && !ep_by_id.contains_key(&node_id) {
            return Err(bad(
                "member_not_found",
                format!("API 渠道 {node_id} 不存在"),
            ));
        }
        let role = match item.get("member_role") {
            None | Some(Value::Null) => "active".to_owned(),
            Some(v) => js_trim(&js_str(v)).to_owned(),
        };
        if role != "active" && role != "standby" {
            return Err(bad(
                "invalid_member_role",
                "member_role 只能是 active 或 standby",
            ));
        }
        let present = |k: &str| {
            item.get(k)
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        };
        let wt = match present("weight_tier_override") {
            _ if node_type == "codex_vm" => Value::Null,
            Some(v) => n(parse_int_in_range(v, 1.0, 10.0, "weight_tier_override")?),
            None => Value::Null,
        };
        let sw = match present("sub_weight_override") {
            Some(v) => n(parse_int_in_range(v, 1.0, 1000.0, "sub_weight_override")?),
            None => Value::Null,
        };
        let order = match present("member_order") {
            Some(v) => n(parse_int_in_range(v, 0.0, 100_000.0, "member_order")?),
            None => json!(i),
        };
        let prompt_mask_override = match item.get("prompt_mask_override") {
            None | Some(Value::Null) => Value::Null,
            Some(v) => {
                let t = js_trim(&js_str(v)).to_ascii_lowercase();
                match t.as_str() {
                    "" | "inherit" => Value::Null,
                    "on" => json!("on"),
                    "off" => json!("off"),
                    other => {
                        return Err(bad(
                            "invalid_prompt_mask_override",
                            format!("不支持的 prompt_mask_override: {other}"),
                        ));
                    }
                }
            }
        };
        out.push(json!({
            "node_type": node_type,
            "node_id": node_id,
            "enabled": item.get("enabled") != Some(&Value::Bool(false)),
            "member_role": role,
            "weight_tier_override": wt,
            "sub_weight_override": sw,
            "member_order": order,
            "prompt_mask_override": prompt_mask_override,
        }));
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
