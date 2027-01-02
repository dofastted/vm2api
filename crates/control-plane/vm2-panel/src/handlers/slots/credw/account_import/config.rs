use super::*;

pub fn validate_account_config(
    config: &Map<String, Value>,
    is_codex: bool,
) -> Result<(), (u16, String, String)> {
    fn bad(code: &str, m: impl Into<String>) -> Result<(), (u16, String, String)> {
        Err((400, code.to_owned(), m.into()))
    }
    if let Some(name) = config.get("name")
        && !name.is_null()
        && let Err(m) = vm2_slot::slot_code::parse_vm_display_name(&from_serde(name))
    {
        return bad("invalid_name", m);
    }
    if let Some(exp) = config.get("subscription_expires_at")
        && let Err(m) = parse_subscription_expires_at(exp)
    {
        return bad("invalid_subscription_expires_at", m);
    }
    if let Some(hours) = config.get("active_hours")
        && let Err(m) = parse_active_hours(hours)
    {
        return bad("invalid_active_hours", m);
    }
    if let Some(tz) = config.get("timezone")
        && !tz.is_null()
        && !trim(&string_or_empty(Some(tz))).is_empty()
        && valid_timezone(Some(tz)).is_none()
    {
        return bad(
            "invalid_timezone",
            "时区必须是有效的 IANA 名称，如 Asia/Tokyo",
        );
    }
    if let Some(v) = config.get("max_concurrency").filter(|v| !v.is_null())
        && let Err(m) = strict_integer(v, 1.0, 256.0, "max_concurrency")
    {
        return bad("invalid_scheduling_value", m);
    }
    if let Some(v) = config.get("max_rpm").filter(|v| !v.is_null())
        && let Err(m) = strict_integer(v, 0.0, 1_000_000.0, "max_rpm")
    {
        return bad("invalid_scheduling_value", m);
    }
    if let Some(v) = config.get("session_slots").filter(|v| !v.is_null())
        && let Err(m) = strict_integer(v, 1.0, 20.0, "session_slots")
    {
        return bad("invalid_scheduling_value", m);
    }
    if let Some(v) = config.get("max_primary_sessions").filter(|v| !v.is_null())
        && let Err(m) = strict_integer(v, 1.0, 256.0, "max_primary_sessions")
    {
        return bad("invalid_scheduling_value", m);
    }
    if let Some(v) = config
        .get("max_subagents_per_session")
        .filter(|v| !v.is_null())
        && let Err(m) = strict_integer(v, 0.0, 256.0, "max_subagents_per_session")
    {
        return bad("invalid_scheduling_value", m);
    }
    if let Some(v) = config.get("ws_warm_target").filter(|v| !v.is_null()) {
        if !is_codex {
            return bad(
                "claude_ws_warm_forbidden",
                "Claude 槽不使用 Codex WS 预热目标",
            );
        }
        if let Err(m) = strict_integer(v, 0.0, 128.0, "ws_warm_target") {
            return bad("invalid_scheduling_value", m);
        }
    }
    if let Some(v) = config.get("max_sessions").filter(|v| !v.is_null()) {
        if !is_codex {
            return bad(
                "claude_max_sessions_forbidden",
                "Claude 槽不使用 OpenAI 会话容量上限",
            );
        }
        if let Err(m) = strict_integer(v, 0.0, 256.0, "max_sessions") {
            return bad("invalid_scheduling_value", m);
        }
    }
    if let Some(v) = config.get("weight").filter(|v| !v.is_null())
        && let Err(m) = strict_integer(v, 1.0, 100.0, "weight")
    {
        return bad("invalid_scheduling_value", m);
    }
    if let Some(level) = config.get("schedule_level")
        && let Err(m) = parse_schedule_level(level, is_codex)
    {
        return bad("invalid_schedule_level", m);
    }
    if let Some(q) = config.get("quota_override") {
        let parsed = match parse_quota_override(q) {
            Ok(v) => v,
            Err(m) => return bad("invalid_quota_override", m),
        };
        if let Value::Object(map) = &parsed {
            if is_codex
                && map
                    .keys()
                    .any(|k| k != "limit_5h" && k != "limit_7d" && k != "daily_image_limit")
            {
                return bad(
                    "gpt_quota_override_forbidden",
                    "GPT slots do not use Claude quota tiers",
                );
            }
            if !is_codex && map.contains_key("daily_image_limit") {
                return bad(
                    "claude_image_limit_forbidden",
                    "Claude slots do not use OpenAI daily image limits",
                );
            }
        }
    }
    if let Some(scheme) = config.get("auth_scheme").filter(|v| truthy(Some(v))) {
        let raw = string_or_empty(Some(scheme));
        let norm = normalize_auth_scheme(&raw);
        if norm != "authorization_bearer" && norm != "x_api_key" {
            return bad(
                "invalid_auth_scheme",
                "auth_scheme 仅支持 authorization_bearer 或 x_api_key",
            );
        }
    }
    if let Some(note) = config.get("note")
        && !note.is_null()
        && !note.is_string()
    {
        return bad("invalid_note", "note must be a string or null");
    }
    if let Some(sched) = config.get("schedulable")
        && !sched.is_boolean()
    {
        return bad("invalid_request", "schedulable must be a boolean");
    }
    if let Some(follow) = config.get("timezone_follow_proxy")
        && !follow.is_boolean()
    {
        return bad(
            "invalid_timezone_follow_proxy",
            "timezone_follow_proxy must be a boolean",
        );
    }
    if let Some(pid) = config.get("proxy_id")
        && !pid.is_null()
        && !pid.is_string()
    {
        return bad("invalid_proxy_id", "proxy_id must be a string or null");
    }
    if let Some(models) = config.get("allowed_models")
        && !models.is_null()
    {
        let valid_arr = models.as_array().is_some_and(|arr| {
            arr.iter()
                .all(|item| item.as_str().is_some_and(|s| !s.trim().is_empty()))
        });
        if !valid_arr {
            return bad(
                "invalid_allowed_models",
                "allowed_models must be null or an array of non-empty model strings",
            );
        }
    }
    Ok(())
}
