//! One schema for migration, partial panel updates and the runtime adapters. Legacy
//! fields are retained on disk for rollback, never as overrides of a vendor policy.
use super::capacity::session_limit_max;
use super::normalize::{canonical_strategy_token, max_accounts_per_request, normalize_redaction};
use serde_json::{Value, json};

pub const NAMES: [&str; 3] = ["anthropic", "openai", "google"];

pub fn scheduler<'a>(doc: &'a Value, name: &str) -> Option<&'a Value> {
    match doc.get("vendors") {
        Some(policies) => policies[name].get("scheduler"),
        None => doc.get("pool"),
    }
}
pub const PROBE_FIELDS: &[&str] = &[
    "cache_default",
    "match",
    "block",
    "cache_models",
    "cache_model",
    "intercept_unofficial",
    "intercept_warmup",
    "fail_closed",
    "run_on_start",
    "realtime_probe",
];

pub fn project_probe(hp: &mut Value, name: &str) {
    for &key in PROBE_FIELDS {
        if let Some(value) = hp[name].get(key) {
            hp[key] = value.clone();
        }
    }
    if hp["cache_default"]["model_fallback"].is_string() {
        hp["cache_default"]["model_fallback"] =
            json!({(name):hp["cache_default"]["model_fallback"]});
    }
}

// Wire adapters for existing kernel, scheduler and host readers. Each tuple is
// (legacy section, vendor section, fields with identical spelling).
const SECTIONS: &[(&str, &str, &[&str])] = &[
    (
        "pool",
        "scheduler",
        &[
            "strategy",
            "reset_priority",
            "queue_max",
            "max_primary_sessions",
            "max_subagents_per_session",
            "fable_requires_max",
            "fable_7d_gate",
        ],
    ),
    (
        "pool",
        "session",
        &[
            "session_affinity_first",
            "keep_pin_on_model_gate",
            "reject_foreign_session",
            "foreign_session_retention_days",
            "session_busy_wait_ms",
            "session_overflow_policy",
        ],
    ),
    (
        "failover",
        "scheduler",
        &[
            "max_account_switches",
            "max_accounts_per_request",
            "max_total_attempts",
            "total_retry_deadline_ms",
            "max_same_account_retries",
            "same_account_retry_delay_ms",
            "same_account_retry_max_hop_ms",
            "first_byte_timeout_ms",
            "stream_idle_timeout_ms",
            "keep_session_home",
            "home_slot_busy_retry_ms",
            "home_slot_busy_max_wait_ms",
            "delivery_mode",
            "eager_tool_streaming",
            "signature_repair",
            "queue_keepalive_delay_ms",
            "stream_keepalive_ms",
            "cancel_drain_timeout_ms",
        ],
    ),
    (
        "sticky",
        "session",
        &[
            "enabled",
            "session_ttl_seconds",
            "machine_enabled",
            "machine_ttl_seconds",
            "outbound_session",
        ],
    ),
    (
        "gemini",
        "scheduler",
        &[
            "attach_native_side_requests",
            "intercept_side_requests",
            "side_request_block_list",
            "prompt_policy",
            "acp_spec",
        ],
    ),
];

const MOVED: &[(&str, &str)] = &[
    ("/redaction", "<vendor>.redaction"),
    ("/credential_health", "<vendor>.scheduler.credential_health"),
    ("/websocket", "<vendor>.scheduler.websocket_enabled"),
    ("/codex/websocket", "openai.scheduler.websocket_enabled"),
    (
        "/pool/fallback_wait_timeout_ms",
        "<vendor>.scheduler.queue_timeout_ms",
    ),
    (
        "/pool/queue_timeout_ms",
        "<vendor>.scheduler.queue_timeout_ms",
    ),
    (
        "/pool/sticky_wait_timeout_ms",
        "<vendor>.session.session_busy_wait_ms",
    ),
    (
        "/sticky/busy_wait_ms",
        "<vendor>.session.session_busy_wait_ms",
    ),
    (
        "/sticky/ttl_seconds",
        "<vendor>.session.session_ttl_seconds",
    ),
    (
        "/sticky/device_ttl_seconds",
        "<vendor>.session.machine_ttl_seconds",
    ),
    ("/codex/pool/strategy", "openai.scheduler.strategy"),
    (
        "/codex/pool/queue_timeout_ms",
        "openai.scheduler.queue_timeout_ms",
    ),
    (
        "/codex/pool/fallback_wait_timeout_ms",
        "openai.scheduler.queue_timeout_ms",
    ),
    (
        "/codex/quota/account_max_concurrency",
        "openai.scheduler.account_max_concurrency",
    ),
    (
        "/codex/skip_session_gate",
        "openai.session.skip_session_gate",
    ),
    (
        "/codex/gate_derived_sessions",
        "openai.session.gate_derived_sessions",
    ),
    (
        "/claude/gate_derived_sessions",
        "anthropic.session.gate_derived_sessions",
    ),
    (
        "/gemini/gate_derived_sessions",
        "google.session.gate_derived_sessions",
    ),
    ("/gemini/pool/strategy", "google.scheduler.strategy"),
    ("/gemini/pool/max_queue", "google.scheduler.queue_max"),
    (
        "/gemini/pool/queue_timeout_ms",
        "google.scheduler.queue_timeout_ms",
    ),
    (
        "/gemini/pool/first_byte_timeout_ms",
        "google.scheduler.first_byte_timeout_ms",
    ),
    (
        "/gemini/pool/idle_timeout_ms",
        "google.scheduler.stream_idle_timeout_ms",
    ),
    (
        "/gemini/failover/max_account_switches",
        "google.scheduler.max_account_switches",
    ),
    (
        "/gemini/sticky/ttl_seconds",
        "google.session.session_ttl_seconds",
    ),
    ("/gemini/sticky/enabled", "google.session.enabled"),
    (
        "/gemini/sticky/machine_enabled",
        "google.session.machine_enabled",
    ),
    ("/failover/oauth_401_cooldown_ms", ""),
    ("/gemini/failover/quota_cooldown_ms", ""),
];

fn legacy_paths(mut visit: impl FnMut(&str, &str)) {
    for &(section, block, keys) in SECTIONS {
        for key in keys {
            let vendor = match *key {
                "reject_foreign_session"
                | "foreign_session_retention_days"
                | "fable_requires_max"
                | "fable_7d_gate"
                | "eager_tool_streaming"
                | "delivery_mode"
                | "signature_repair" => "anthropic",
                _ if section == "gemini" => "google",
                _ => "<vendor>",
            };
            visit(
                &format!("/{section}/{key}"),
                &format!("{vendor}.{block}.{key}"),
            );
        }
    }
    for &(path, target) in MOVED {
        visit(path, target);
    }
}

pub fn reject_legacy(body: &Value) -> Result<(), String> {
    let mut result = Ok(());
    legacy_paths(|path, target| {
        if result.is_ok() && body.pointer(path).is_some() {
            result = Err(if target.is_empty() {
                format!("{path} 已移除")
            } else {
                format!("{path} 已迁移，请使用 vendors.{target}")
            });
        }
    });
    result
}

fn copy_legacy(src: Option<&Value>, dst: &mut Value) {
    legacy_paths(|path, _| {
        let Some((parent, key)) = path.rsplit_once('/') else {
            return;
        };
        if let Some(value) = src.and_then(|s| s.pointer(path)) {
            let mut node = &mut *dst;
            for segment in parent.split('/').skip(1) {
                node = &mut node[segment];
            }
            node[key] = value.clone();
        } else if let Some(map) = dst.pointer_mut(parent).and_then(Value::as_object_mut) {
            map.remove(key);
        }
    });
}

pub fn preserve_legacy(src: &Value, dst: &mut Value) {
    copy_legacy(Some(src), dst);
}
pub fn hide_legacy(doc: &mut Value) {
    copy_legacy(None, doc);
}

/// Materialize once per snapshot. Existing readers see a complete, immutable
/// request-specific policy without cloning the routing document per request.
pub fn project(doc: &Value, name: &str) -> Value {
    let mut out = doc.clone();
    let policy = &doc["vendors"][name];
    if !policy.is_object() {
        return out;
    }
    hide_legacy(&mut out);
    if let Some(hp) = out.get_mut("health_probe") {
        project_probe(hp, name);
    }
    for &(section, block, keys) in SECTIONS {
        for &key in keys {
            if let Some(value) = policy[block].get(key) {
                out[section][key] = value.clone();
            }
        }
    }
    let scheduler = &policy["scheduler"];
    let session = &policy["session"];
    out["pool"]["fallback_wait_timeout_ms"] = scheduler["queue_timeout_ms"].clone();
    out["redaction"] = policy["redaction"].clone();
    out["websocket"]["enabled"] = scheduler["websocket_enabled"].clone();
    for (vendor, platform) in [
        ("anthropic", "claude"),
        ("openai", "codex"),
        ("google", "gemini"),
    ] {
        out["credential_health"][platform] =
            doc["vendors"][vendor]["scheduler"]["credential_health"].clone();
        out[platform]["gate_derived_sessions"] =
            doc["vendors"][vendor]["session"]["gate_derived_sessions"].clone();
    }
    let openai = &doc["vendors"]["openai"];
    out["codex"]["quota"]["account_max_concurrency"] =
        openai["scheduler"]["account_max_concurrency"].clone();
    out["codex"]["skip_session_gate"] = openai["session"]["skip_session_gate"].clone();
    if name == "google" {
        for (key, field) in [
            ("strategy", "strategy"),
            ("max_queue", "queue_max"),
            ("queue_timeout_ms", "queue_timeout_ms"),
            ("first_byte_timeout_ms", "first_byte_timeout_ms"),
            ("idle_timeout_ms", "stream_idle_timeout_ms"),
        ] {
            out["gemini"]["pool"][key] = scheduler[field].clone();
        }
        out["gemini"]["sticky"] = json!({"enabled":session["enabled"],"ttl_seconds":session["session_ttl_seconds"],"machine_enabled":session["machine_enabled"]});
        out["gemini"]["failover"]["max_account_switches"] =
            scheduler["max_account_switches"].clone();
        out["acp_policy"] = scheduler["acp_spec"].clone();
        if let Some(legacy) = out.get_mut("crag_gemini").and_then(Value::as_object_mut) {
            legacy.remove("prompt_policy");
        }
    }
    out
}

fn number(v: &Value) -> Option<u64> {
    v.as_f64()
        .or_else(|| v.as_str()?.trim().parse().ok())
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| n.round() as u64)
}

pub fn legacy_policy(doc: &Value, vendor: &str) -> Value {
    let pool = &doc["pool"];
    let sticky = &doc["sticky"];
    let fail = &doc["failover"];
    let google = vendor == "google";
    let platform = match vendor {
        "google" => "gemini",
        "openai" => "codex",
        _ => "claude",
    };
    let local = &doc[platform];
    let local_pool = &local["pool"];
    let strategy = canonical_strategy_token(local_pool.get("strategy"))
        .or_else(|| canonical_strategy_token(pool.get("strategy")))
        .unwrap_or("balanced");
    let queue_wait = number(&local_pool["queue_timeout_ms"])
        .or_else(|| number(&local_pool["fallback_wait_timeout_ms"]))
        .or_else(|| number(&pool["fallback_wait_timeout_ms"]))
        .or_else(|| number(&pool["queue_timeout_ms"]))
        .unwrap_or(15000);
    let queue_max = number(&pool["queue_max"]).unwrap_or(50).clamp(1, 999);
    let busy = number(&pool["session_busy_wait_ms"])
        .or_else(|| number(&sticky["busy_wait_ms"]))
        .or_else(|| number(&pool["sticky_wait_timeout_ms"]))
        .unwrap_or(5000)
        .min(30000);
    let overflow = pool["session_overflow_policy"]
        .as_str()
        .filter(|v| matches!(*v, "wait_then_spill" | "spill_immediately" | "strict"))
        .unwrap_or("wait_then_spill");
    let enabled = sticky["enabled"] != false;
    let machine = sticky["machine_enabled"].as_bool().unwrap_or(enabled);
    let session_ttl = number(&sticky["session_ttl_seconds"])
        .or_else(|| number(&sticky["ttl_seconds"]))
        .unwrap_or(if vendor == "openai" { 3600 } else { 86400 })
        .clamp(60, 604800);
    let positive = |key: &str, default| number(&fail[key]).filter(|&n| n > 0).unwrap_or(default);
    let deadline = positive("total_retry_deadline_ms", 120000);
    // The Codex FIFO accepted JSON numbers only, unlike failover's numeric strings.
    let session_deadline = if vendor == "openai" {
        fail["total_retry_deadline_ms"]
            .as_f64()
            .map(|n| n.round() as u64)
            .filter(|&v| v > 0)
            .unwrap_or(120000)
            .clamp(60000, 300000)
    } else {
        60000
    };
    let switches = number(&fail["max_account_switches"]).unwrap_or(3);
    let stream_idle = positive("stream_idle_timeout_ms", 180000).clamp(30000, 3600000);
    let ws = doc["websocket"]["enabled"] != false && doc["codex"]["websocket"]["enabled"] != false;
    let credential = doc["credential_health"][platform]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let rp_locked_off = std::env::var("KIN_LOCK_RESET_PRIORITY_OFF")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"))
        .unwrap_or(false);
    let mut scheduler = json!({
        "strategy": strategy, "reset_priority": !rp_locked_off && pool["reset_priority"] != false,
        "queue_timeout_ms":queue_wait.clamp(if google {100} else {0},600000),
        "queue_max":queue_max,
        "max_primary_sessions": number(&pool["max_primary_sessions"]).filter(|n| (1..=session_limit_max(vendor)).contains(n)),
        "credential_health": if matches!(credential.as_str(),"off"|"shadow") { credential.as_str() } else {"enforce"},
        "max_account_switches":switches,
        "max_accounts_per_request":max_accounts_per_request(doc.get("failover")) as u64,
        "max_total_attempts":positive("max_total_attempts",12),
        "total_retry_deadline_ms":deadline,
        "max_same_account_retries":number(&fail["max_same_account_retries"]).unwrap_or(1),
        "same_account_retry_delay_ms":number(&fail["same_account_retry_delay_ms"]).unwrap_or(500),
        // Prior to migration zero was ignored, so preserve the old effective limit once.
        "same_account_retry_max_hop_ms":positive("same_account_retry_max_hop_ms",10000),
        "first_byte_timeout_ms":positive("first_byte_timeout_ms",if google {180000} else {600000}).clamp(100,3600000),
        "stream_idle_timeout_ms":stream_idle,
        "queue_keepalive_delay_ms":number(&fail["queue_keepalive_delay_ms"]).or_else(|| std::env::var("KIN_QUEUE_KEEPALIVE_DELAY").ok()?.parse().ok()).unwrap_or(50000).min(90000),
        "stream_keepalive_ms":number(&fail["stream_keepalive_ms"]).unwrap_or(15000),
        "cancel_drain_timeout_ms":number(&fail["cancel_drain_timeout_ms"]).unwrap_or(5000).min(5000),
        "websocket_enabled":ws,
    });
    let mut session = json!({
        "enabled":enabled,"machine_enabled":machine,"session_ttl_seconds":session_ttl,
        "machine_ttl_seconds":number(&sticky["machine_ttl_seconds"]).or_else(||number(&sticky["device_ttl_seconds"])).unwrap_or(604800).clamp(60,2592000),
        "session_busy_wait_ms":busy,"session_overflow_policy":overflow,
        "session_queue_max":16,"session_queue_timeout_ms":session_deadline,
        "sticky_escape_enabled":true,"sticky_escape_ttft_ms":15000,"sticky_escape_error_rate":0.5,"sticky_escape_cooldown_ms":180000,
        "session_affinity_first":pool["session_affinity_first"] != false,
        "keep_pin_on_model_gate":pool["keep_pin_on_model_gate"] == true,
        "gate_derived_sessions":local["gate_derived_sessions"] == true,
    });
    if vendor != "anthropic" {
        scheduler["max_subagents_per_session"] = json!(
            number(&pool["max_subagents_per_session"]).filter(|&n| n <= session_limit_max(vendor))
        );
    }
    if !google {
        scheduler["keep_session_home"] = json!(fail["keep_session_home"] == true);
        scheduler["home_slot_busy_retry_ms"] =
            json!(number(&fail["home_slot_busy_retry_ms"]).unwrap_or(2000));
        scheduler["home_slot_busy_max_wait_ms"] =
            json!(number(&fail["home_slot_busy_max_wait_ms"]).unwrap_or(0));
        session["outbound_session"] = json!(if sticky["outbound_session"]
            .as_str()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("passthrough"))
        {
            "passthrough"
        } else {
            "rebuild"
        });
    }
    match vendor {
        "anthropic" => {
            scheduler["delivery_mode"] = json!(if fail["delivery_mode"] == "verified" {
                "verified"
            } else {
                "realtime"
            });
            scheduler["eager_tool_streaming"] = json!(
                fail["eager_tool_streaming"]
                    .as_bool()
                    .or_else(|| doc["compatibility"]["eager_tool_streaming"].as_bool())
                    .unwrap_or(true)
            );
            scheduler["signature_repair"] = json!(fail["signature_repair"] != false);
            scheduler["fable_requires_max"] = json!(pool["fable_requires_max"] != false);
            scheduler["fable_7d_gate"] = json!(pool["fable_7d_gate"] == true);
            session["reject_foreign_session"] =
                json!(pool["reject_foreign_session"].as_str().unwrap_or("off"));
            session["foreign_session_retention_days"] = json!(
                number(&pool["foreign_session_retention_days"])
                    .filter(|v| matches!(v, 7 | 30 | 90 | 180))
                    .unwrap_or(0)
            );
        }
        "openai" => {
            scheduler["account_max_concurrency"] = json!(
                number(&local["quota"]["account_max_concurrency"])
                    .filter(|n| (1..=1024).contains(n))
            );
            session["skip_session_gate"] = json!(local["skip_session_gate"] == true);
        }
        _ => {
            scheduler["max_account_switches"] =
                json!(number(&local["failover"]["max_account_switches"]).unwrap_or(switches));
            scheduler["queue_max"] = json!(
                number(&local_pool["max_queue"])
                    .unwrap_or(queue_max)
                    .min(64)
            );
            if let Some(ms) = number(&local_pool["first_byte_timeout_ms"]).filter(|&n| n > 0) {
                scheduler["first_byte_timeout_ms"] = json!(ms.clamp(100, 3600000));
            }
            scheduler["stream_idle_timeout_ms"] = json!(
                number(&local_pool["idle_timeout_ms"])
                    .filter(|&n| n > 0)
                    .unwrap_or(stream_idle)
                    .clamp(100, 3600000)
            );
            let ttl = number(&local["sticky"]["ttl_seconds"])
                .unwrap_or(session_ttl)
                .min(604800);
            session["session_ttl_seconds"] = json!(ttl);
            session["enabled"] =
                json!(local["sticky"]["enabled"].as_bool().unwrap_or(enabled) && ttl > 0);
            session["machine_enabled"] = json!(
                local["sticky"]["machine_enabled"]
                    .as_bool()
                    .unwrap_or(machine)
            );
            for key in ["attach_native_side_requests", "intercept_side_requests"] {
                scheduler[key] = json!(local[key] != false);
            }
            scheduler["side_request_block_list"] = local
                .get("side_request_block_list")
                .cloned()
                .unwrap_or_else(|| json!(["/v1internal:writeTrajectoryAcls"]));
            scheduler["prompt_policy"] = json!({"preset":if local["prompt_policy"]["preset"] == "zero" || doc["crag_gemini"]["prompt_policy"]["preset"] == "zero" {"zero"} else {"default"}});
            scheduler["acp_spec"] = doc
                .get("acp_policy")
                .or_else(|| local.get("acp_policy"))
                .or_else(|| local.get("acp_spec"))
                .cloned()
                .unwrap_or_else(|| json!({}));
        }
    }
    json!({"scheduler":scheduler,"session":session})
}

pub fn migrate(doc: &mut Value) -> Result<bool, String> {
    if doc.get("vendors").is_some() {
        // Earlier previews copied this pool setting into each policy.
        let mut changed = false;
        if let Some(session) = doc
            .pointer_mut("/vendors/openai/session")
            .and_then(Value::as_object_mut)
            && !session.contains_key("session_ttl_seconds")
        {
            session.insert("session_ttl_seconds".into(), json!(3600));
            changed = true;
        }
        for path in [
            "/vendors/anthropic/scheduler",
            "/vendors/openai/scheduler",
            "/vendors/google/scheduler",
            "/mixed_pool_defaults",
        ] {
            if let Some(fields) = doc.pointer_mut(path).and_then(Value::as_object_mut) {
                changed |= fields.remove("unbound_idle_first_window_seconds").is_some();
            }
        }
        return Ok(changed);
    }
    if !doc.is_object() {
        return Err("routing must be an object".into());
    }
    let mut policies = json!({});
    let redaction = normalize_redaction(doc.get("redaction"))?;
    for name in NAMES {
        policies[name] = legacy_policy(doc, name);
        policies[name]["redaction"] = redaction.clone();
    }
    let base = &policies["anthropic"]["scheduler"];
    doc["mixed_pool_defaults"] = json!({"strategy":base["strategy"]});
    doc["vendors"] = policies;
    Ok(true)
}

fn valid_field(vendor: &str, key: &str, value: &Value) -> bool {
    let integer = |min, max| {
        value
            .as_f64()
            .is_some_and(|v| v.fract() == 0.0 && (min as f64..=max as f64).contains(&v))
    };
    let google = vendor == "google";
    match key {
        "strategy" => matches!(value.as_str(), Some("balanced" | "fill" | "cache_first")),
        "credential_health" => matches!(value.as_str(), Some("off" | "shadow" | "enforce")),
        "reject_foreign_session" => matches!(value.as_str(), Some("off" | "observe" | "enforce")),
        "delivery_mode" => matches!(value.as_str(), Some("realtime" | "verified")),
        "session_overflow_policy" => matches!(
            value.as_str(),
            Some("strict" | "wait_then_spill" | "spill_immediately")
        ),
        "outbound_session" => matches!(value.as_str(), Some("rebuild" | "passthrough")),
        "foreign_session_retention_days" => {
            integer(0, 180) && matches!(number(value), Some(0 | 7 | 30 | 90 | 180))
        }
        "queue_max" if google => integer(0, 64),
        "queue_max" => integer(1, 999),
        "queue_timeout_ms" => integer(if google { 100 } else { 0 }, 600000),
        "max_primary_sessions" => value.is_null() || integer(1, session_limit_max(vendor)),
        "max_subagents_per_session" => value.is_null() || integer(0, session_limit_max(vendor)),
        "account_max_concurrency" => value.is_null() || integer(1, 1024),
        "max_account_switches" => integer(0, 20),
        "max_accounts_per_request" => integer(1, 16),
        "max_total_attempts" => integer(1, 100),
        "total_retry_deadline_ms" => integer(1, 3600000),
        "max_same_account_retries" => integer(0, 100),
        "same_account_retry_delay_ms" | "home_slot_busy_retry_ms" => integer(0, 600000),
        "same_account_retry_max_hop_ms"
        | "home_slot_busy_max_wait_ms"
        | "sticky_escape_ttft_ms"
        | "sticky_escape_cooldown_ms"
        | "stream_keepalive_ms" => integer(0, 3600000),
        "queue_keepalive_delay_ms" => integer(0, 90000),
        "cancel_drain_timeout_ms" => integer(0, 5000),
        "first_byte_timeout_ms" => integer(100, 3600000),
        "stream_idle_timeout_ms" => integer(if google { 100 } else { 30000 }, 3600000),
        "session_queue_max" => integer(1, 128),
        "session_queue_timeout_ms" => integer(1000, 300000),
        "session_busy_wait_ms" => integer(0, 30000),
        "sticky_escape_error_rate" => value.as_f64().is_some_and(|n| (0.0..=1.0).contains(&n)),
        "session_ttl_seconds" => integer(if google { 0 } else { 60 }, 604800),
        "machine_ttl_seconds" => integer(60, 2592000),
        "prompt_policy" => {
            value.as_object().is_some_and(|m| m.len() == 1)
                && matches!(value["preset"].as_str(), Some("default" | "zero"))
        }
        "acp_spec" => value.as_object().is_some_and(|m| {
            m.iter()
                .all(|(k, v)| k == "acp_admission_v1" && v.is_boolean())
        }),
        "side_request_block_list" => value.as_array().is_some_and(|paths| {
            let mut seen = std::collections::HashSet::new();
            paths.len() <= 64
                && paths.iter().all(|v| {
                    v.as_str().is_some_and(|p| {
                        p.starts_with('/')
                            && p != "/internal"
                            && !p.starts_with("/internal/")
                            && p.chars().count() <= 256
                            && !p.chars().any(|c| c.is_whitespace() || c.is_control())
                            && seen.insert(p)
                    })
                })
        }),
        _ => value.is_boolean(),
    }
}

pub fn merge(current: &Value, patch: &Value) -> Result<Value, String> {
    let mut next = current.clone();
    for (vendor, blocks) in patch.as_object().ok_or("vendors must be an object")? {
        if !NAMES.contains(&vendor.as_str()) {
            return Err(format!("unknown vendors.{vendor}"));
        }
        for (block, fields) in blocks
            .as_object()
            .ok_or_else(|| format!("invalid vendors.{vendor}"))?
        {
            let path = format!("vendors.{vendor}.{block}");
            let target = next[vendor]
                .get_mut(block)
                .ok_or_else(|| format!("unknown {path}"))?;
            for (key, value) in fields
                .as_object()
                .ok_or_else(|| format!("invalid {path}"))?
            {
                if target.get(key).is_none() {
                    return Err(format!("unknown {path}.{key}"));
                }
                if block != "redaction" && !valid_field(vendor, key, value) {
                    return Err(format!("invalid {path}.{key}"));
                }
                // A partial PATCH of one detector must not reset its siblings to
                // their defaults. Retain explicit null/empty-object reset semantics.
                if block == "redaction"
                    && key == "kinds"
                    && let Some(changes) = value.as_object().filter(|m| !m.is_empty())
                    && let Some(kinds) = target[key].as_object_mut()
                {
                    kinds.extend(changes.clone());
                } else {
                    target[key] = value.clone();
                }
            }
            if block == "redaction" {
                *target = normalize_redaction(Some(target)).map_err(|e| format!("{path}: {e}"))?;
            }
            if vendor == "google"
                && block == "session"
                && number(&target["session_ttl_seconds"]) == Some(0)
            {
                target["enabled"] = json!(false);
            }
        }
    }
    Ok(next)
}

#[test]
fn redaction_patch_isolates_vendor_and_detector() {
    let mut doc = json!({});
    migrate(&mut doc).unwrap();
    for vendor in NAMES {
        let mut policies = doc["vendors"].clone();
        let baseline = policies.clone();
        for on in [true, false, true] {
            policies = merge(
                &policies,
                &json!({(vendor): {"redaction": {
                    "enabled": on, "kinds": {"ssn": false, "ip": on}
                }}}),
            )
            .unwrap();
            policies = merge(
                &policies,
                &json!({(vendor): {"redaction": {
                    "kinds": {"home": on}
                }}}),
            )
            .unwrap();
            let snapshot = json!({"vendors": policies});
            for other in NAMES {
                let projected = project(&snapshot, other);
                if other == vendor {
                    assert_eq!(projected["redaction"]["enabled"], on);
                    assert_eq!(
                        projected["redaction"]["kinds"],
                        json!({"ssn":false,"ip":on,"home":on})
                    );
                } else {
                    assert_eq!(projected["redaction"], baseline[other]["redaction"]);
                }
            }
        }
        assert!(
            merge(
                &policies,
                &json!({(vendor): {"redaction": {"kinds": {"ip": 1}}}})
            )
            .is_err()
        );
    }
}
