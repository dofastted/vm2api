//! `PUT /api/panel/routing` validation, in Node's order (panel-routes.mjs:2642-2718 +
//! routing-runtime.mjs:692-725). Each check names its Node source; messages and codes are Node's.

use super::js::*;
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

/// A thrown `TypeError` / `RangeError` / `{status:400}` error: `{ code, message }`.
#[derive(Clone, Debug, PartialEq)]
pub struct Bad {
    pub code: String,
    pub message: String,
}

pub type VResult = Result<(), Bad>;

pub fn bad(code: &str, message: impl Into<String>) -> Bad {
    Bad {
        code: code.to_owned(),
        message: message.into(),
    }
}

fn re(p: &str) -> Regex {
    Regex::new(p).expect("static regex")
}

static FEISHU: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^https://(?:open\.feishu\.cn|open\.larksuite\.com)/open-apis/bot/v2/hook/[A-Za-z0-9_-]{8,128}$",
    )
});
static DINGTALK: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^https://oapi\.dingtalk\.com/robot/send\?access_token=[A-Za-z0-9_-]{8,128}$")
});
static RULE_ID: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$"));
static SAFE_BODY_KEY: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9_.-]{1,64}$"));
static SAFE_MIME: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[a-z0-9][a-z0-9!#$&^_.+-]{0,63}/[a-z0-9][a-z0-9!#$&^_.+-]{0,127}$"));

/// notify.mjs:199 `isSecretKeep`.
pub fn is_secret_keep(v: Js<'_>) -> bool {
    let s = if is_nullish(v) {
        String::new()
    } else {
        to_js_string(v)
    };
    let s = trim(&s);
    s.is_empty() || s == "__KEEP__" || s == "••••" || s.chars().all(|c| c == '•')
}

/// notify.mjs:204 `validateNotifyRoutingPatch`.
pub fn notify(body: &Value) -> VResult {
    let n = prop(Some(body), "notify");
    let f = prop(prop(n, "feishu"), "webhook");
    if !is_secret_keep(f) && !matches!(f, Some(Value::String(s)) if FEISHU.is_match(trim(s))) {
        return Err(bad(
            "invalid_feishu_webhook",
            "请填写飞书或 Lark 群自定义机器人的 HTTPS Webhook 地址",
        ));
    }
    let d = prop(prop(n, "dingtalk"), "webhook");
    if !is_secret_keep(d) && !matches!(d, Some(Value::String(s)) if DINGTALK.is_match(trim(s))) {
        return Err(bad(
            "invalid_dingtalk_webhook",
            "请填写钉钉群自定义机器人的 HTTPS Webhook 地址",
        ));
    }
    Ok(())
}

fn validate_enabled_toggle(raw: Option<&Value>, path: &str, code: &str) -> VResult {
    let Some(obj) = plain_object(raw) else {
        return Err(bad(code, format!("{path} 必须是对象")));
    };
    if obj.contains_key("enabled") && !is_bool(obj.get("enabled")) {
        return Err(bad(code, format!("{path}.enabled 必须是布尔")));
    }
    Ok(())
}

fn is_codex_semver3(raw: &str) -> bool {
    let stripped = raw
        .strip_prefix('v')
        .or_else(|| raw.strip_prefix('V'))
        .unwrap_or(raw);
    let parts: Vec<&str> = stripped.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Validate optional `{pool}.strategy`: absent, `null`, and `""` inherit/default; otherwise a
/// case-insensitive `balanced | fill | cache_first | least_inflight_swrr | round_robin` string.
fn optional_pool_strategy(pool: &serde_json::Map<String, Value>, code: &str, msg: &str) -> VResult {
    let Some(strat) = pool
        .get("strategy")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
    else {
        return Ok(());
    };
    let s = strat.as_str().map(|x| lower(trim(x))).unwrap_or_default();
    if !matches!(
        s.as_str(),
        "balanced" | "fill" | "cache_first" | "least_inflight_swrr" | "round_robin"
    ) {
        return Err(bad(code, msg));
    }
    Ok(())
}

#[test]
fn pool_session_limits_reject_invalid_values_and_allow_clear() {
    for (key, min, max) in [
        ("max_primary_sessions", 1, 20),
        ("max_subagents_per_session", 0, 20),
        ("unbound_idle_first_window_seconds", 0, 86400),
    ] {
        for bad in [
            serde_json::json!(min - 1),
            serde_json::json!(max + 1),
            serde_json::json!(1.5),
            serde_json::json!(true),
        ] {
            assert!(
                pool(&serde_json::json!({"pool":{(key):bad}})).is_err(),
                "{key} {bad}"
            );
        }
        for ok in [Value::Null, Value::from(min), Value::from(max)] {
            assert!(pool(&serde_json::json!({"pool":{(key):ok}})).is_ok());
        }
    }
}

/// Validate global `routing.pool` patch (`pool` plain object and optional `pool.strategy`).
pub fn pool(body: &Value) -> VResult {
    let Some(b) = plain_object(Some(body)) else {
        return Ok(());
    };
    if !b.contains_key("pool") {
        return Ok(());
    }
    let Some(pool) = plain_object(b.get("pool")) else {
        return Err(bad("invalid_pool", "pool 必须是对象"));
    };
    if let Some(v) = pool.get("reject_foreign_session")
        && !matches!(v.as_str(), Some("off" | "observe" | "enforce"))
    {
        return Err(bad(
            "invalid_pool",
            "pool.reject_foreign_session 必须是 off、observe 或 enforce",
        ));
    }
    if let Some(v) = pool.get("foreign_session_retention_days")
        && !matches!(v.as_u64(), Some(0 | 7 | 30 | 90 | 180))
    {
        return Err(bad(
            "invalid_pool",
            "会话记录保留天数必须是 0、7、30、90 或 180",
        ));
    }
    for (key, min, max) in [
        ("max_primary_sessions", 1.0, 20.0),
        ("max_subagents_per_session", 0.0, 20.0),
        ("unbound_idle_first_window_seconds", 0.0, 86_400.0),
    ] {
        if let Some(value) = pool.get(key).filter(|v| !v.is_null()) {
            if !value.is_number() {
                return Err(bad("invalid_pool", format!("pool.{key} 必须是整数")));
            }
            v_int(pool, key, min, max, "pool", "invalid_pool")?;
        }
    }
    optional_pool_strategy(
        pool,
        "invalid_pool",
        "pool.strategy 必须是 balanced、fill 或 cache_first",
    )
}

/// codex-route.mjs:124 `validateInferenceWebsocketPatch` (both `websocket` and `codex` sections).
pub fn websocket(body: &Value) -> VResult {
    let Some(b) = plain_object(Some(body)) else {
        return Ok(());
    };
    if b.contains_key("websocket") {
        validate_enabled_toggle(b.get("websocket"), "websocket", "invalid_websocket")?;
    }
    if !b.contains_key("codex") {
        return Ok(());
    }
    let Some(codex) = plain_object(b.get("codex")) else {
        return Err(bad("invalid_codex_websocket", "codex 必须是对象"));
    };
    if codex.contains_key("skip_session_gate") && !is_bool(codex.get("skip_session_gate")) {
        return Err(bad(
            "invalid_codex_skip_session_gate",
            "codex.skip_session_gate 必须是布尔",
        ));
    }
    if codex.contains_key("session_isolation_by_key")
        && !is_bool(codex.get("session_isolation_by_key"))
    {
        return Err(bad(
            "invalid_codex_session_isolation_by_key",
            "codex.session_isolation_by_key 必须是布尔",
        ));
    }
    if codex.contains_key("websocket") {
        validate_enabled_toggle(
            codex.get("websocket"),
            "codex.websocket",
            "invalid_codex_websocket",
        )?;
    }
    if let Some(tr) = codex.get("upstream_transport") {
        if !matches!(tr, Value::String(s) if matches!(s.as_str(), "prefer_websocket" | "http")) {
            return Err(bad(
                "invalid_upstream_transport",
                "codex.upstream_transport 必须是 prefer_websocket 或 http",
            ));
        }
    }
    if let Some(ver) = codex.get("catalog_client_version") {
        let Some(s) = ver.as_str() else {
            return Err(bad(
                "invalid_catalog_client_version",
                "codex.catalog_client_version 必须是字符串",
            ));
        };
        let t = trim(s);
        if t.is_empty() || (!t.eq_ignore_ascii_case("auto") && !is_codex_semver3(t)) {
            return Err(bad(
                "invalid_catalog_client_version",
                "codex.catalog_client_version 必须是 auto 或语义版本号（例如 0.180.0 / v0.180.0）",
            ));
        }
    }
    if let Some(ua_val) = codex.get("user_agent") {
        let Some(s) = ua_val.as_str() else {
            return Err(bad(
                "invalid_user_agent",
                "codex.user_agent 必须是非空字符串",
            ));
        };
        let ua = trim(s);
        if ua.is_empty() {
            return Err(bad(
                "invalid_user_agent",
                "codex.user_agent 必须是非空字符串",
            ));
        }
        let bad_ctrl = ua
            .bytes()
            .any(|b| b <= 0x08 || (0x0a..=0x1f).contains(&b) || b == 0x7f);
        if ua.len() > 512 || bad_ctrl {
            return Err(bad(
                "invalid_user_agent",
                "codex.user_agent 包含非法字符或超过 512 字节",
            ));
        }
    }
    if codex.contains_key("client_features") {
        validate_enabled_toggle(
            codex.get("client_features"),
            "codex.client_features",
            "invalid_client_features",
        )?;
    }
    if codex.contains_key("analytics") {
        validate_enabled_toggle(
            codex.get("analytics"),
            "codex.analytics",
            "invalid_codex_analytics",
        )?;
    }
    if codex.contains_key("media") {
        let code = "invalid_codex_media";
        let Some(media) = plain_object(codex.get("media")) else {
            return Err(bad(code, "codex.media 必须是对象"));
        };
        for key in media.keys() {
            if !vm2_core::routing::CodexMedia::KEYS.contains(&key.as_str()) {
                return Err(bad(code, format!("codex.media.{key} 不受支持")));
            }
            v_bool(media, key, "codex.media", code)?;
        }
    }
    if codex.contains_key("workspace_privacy") {
        validate_enabled_toggle(
            codex.get("workspace_privacy"),
            "codex.workspace_privacy",
            "invalid_codex_workspace_privacy",
        )?;
    }
    if codex.contains_key("media_prices") {
        use vm2_core::routing::CodexMediaPrices;
        let code = "invalid_codex_media_prices";
        let Some(prices) = plain_object(codex.get("media_prices")) else {
            return Err(bad(code, "codex.media_prices 必须是对象"));
        };
        for (key, value) in prices {
            if !CodexMediaPrices::KEYS.contains(&key.as_str()) {
                return Err(bad(code, format!("codex.media_prices.{key} 不受支持")));
            }
            if CodexMediaPrices::parse_price(value).is_none() {
                return Err(bad(
                    code,
                    format!("codex.media_prices.{key} 必须是不小于 0 的数字"),
                ));
            }
        }
    }
    if let Some(p) = codex.get("pool") {
        let Some(pool) = plain_object(Some(p)) else {
            return Err(bad("invalid_codex_pool", "codex.pool 必须是对象"));
        };
        optional_pool_strategy(
            pool,
            "invalid_codex_pool",
            "codex.pool.strategy 必须是 balanced、fill 或 cache_first",
        )?;
    }
    if let Some(q) = codex.get("quota") {
        let Some(qm) = plain_object(Some(q)) else {
            return Err(bad("invalid_codex_quota", "codex.quota must be an object"));
        };
        for (k, v) in qm {
            match k.as_str() {
                "new_session_ratio" => {
                    if !v
                        .as_f64()
                        .as_ref()
                        .is_some_and(|v| *v == 0.0 || (0.3..=1.0).contains(v))
                    {
                        return Err(bad(
                            "invalid_codex_quota",
                            "codex.quota.new_session_ratio is invalid",
                        ));
                    }
                }
                "daily_session_limit" => {
                    if !v.as_f64().as_ref().is_some_and(|v| {
                        *v == 0.0 || (v.fract() == 0.0 && (1.0..=100000.0).contains(v))
                    }) {
                        return Err(bad(
                            "invalid_codex_quota",
                            "codex.quota.daily_session_limit is invalid",
                        ));
                    }
                }
                "daily_image_limit" => {
                    if !v.as_f64().as_ref().is_some_and(|v| {
                        *v == 0.0 || (v.fract() == 0.0 && (1.0..=100000.0).contains(v))
                    }) {
                        return Err(bad(
                            "invalid_codex_quota",
                            "codex.quota.daily_image_limit is invalid",
                        ));
                    }
                }
                "limit_5h" | "limit_7d" => {
                    let ok = matches!(v, Value::Number(n) if n.as_f64().is_some_and(|f| f.is_finite() && (0.3..=1.0).contains(&f)));
                    if !ok {
                        return Err(bad(
                            "invalid_codex_quota",
                            format!("codex.quota.{k} must be between 0.3 and 1"),
                        ));
                    }
                }
                "max_rpm" => {
                    let ok = matches!(int_of(Some(v)), Some(n) if (0.0..=1_000_000.0).contains(&n));
                    if !ok {
                        return Err(bad(
                            "invalid_codex_quota",
                            "codex.quota.max_rpm must be between 0 and 1000000",
                        ));
                    }
                }
                "max_sessions" => {
                    let ok = matches!(int_of(Some(v)), Some(n) if (0.0..=256.0).contains(&n));
                    if !ok {
                        return Err(bad(
                            "invalid_codex_quota",
                            "codex.quota.max_sessions must be between 0 and 256",
                        ));
                    }
                }
                "prefill_guard" => {
                    let Some(pg) = plain_object(Some(v)) else {
                        return Err(bad(
                            "invalid_codex_quota",
                            "codex.quota.prefill_guard must be an object",
                        ));
                    };
                    if let Some(m) = pg.get("mode") {
                        let ok = m
                            .as_str()
                            .is_some_and(|s| matches!(s, "off" | "observe" | "enforce" | "rct"));
                        if !ok {
                            return Err(bad(
                                "invalid_codex_quota",
                                "codex.quota.prefill_guard.mode must be off, observe, enforce, or rct",
                            ));
                        }
                    }
                    for (pk, pv) in pg {
                        if pk == "mode" {
                            continue;
                        }
                        if matches!(
                            pk.as_str(),
                            "eta_drain"
                                | "eta_hard"
                                | "tau_short_sec"
                                | "tau_mid_sec"
                                | "tau_long_sec"
                                | "alpha2"
                                | "u0_tokens"
                                | "alpha_c"
                                | "alpha_y"
                                | "beta_short"
                                | "beta_mid"
                                | "beta_long"
                                | "scale_short"
                                | "scale_mid"
                                | "scale_long"
                                | "headroom_gamma"
                                | "ramp_rho0"
                                | "ramp_tau_sec"
                                | "ramp_min_u_tokens"
                                | "rct_e1_uncached_cap_tokens"
                        ) {
                            let ok = pv.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0);
                            if !ok {
                                return Err(bad(
                                    "invalid_codex_quota",
                                    format!(
                                        "codex.quota.prefill_guard.{pk} must be a non-negative number"
                                    ),
                                ));
                            }
                        } else {
                            return Err(bad(
                                "invalid_codex_quota",
                                format!("codex.quota.prefill_guard.{pk} is not supported"),
                            ));
                        }
                    }
                }
                _ => {
                    return Err(bad(
                        "invalid_codex_quota",
                        format!("codex.quota.{k} is not supported"),
                    ));
                }
            }
        }
    }
    if let Some(mm) = codex.get("model_mappings") {
        if plain_object(Some(mm)).is_none() {
            return Err(bad(
                "invalid_codex_model_mappings",
                "codex.model_mappings 必须是对象",
            ));
        }
    }
    let validate_limits = |field: &str, code: &str, allowed: &[&str]| -> VResult {
        let Some(raw) = codex.get(field) else {
            return Ok(());
        };
        let Some(obj) = plain_object(Some(raw)) else {
            return Err(bad(code, format!("codex.{field} 必须是对象")));
        };
        for (k, v) in obj {
            if !allowed.contains(&k.as_str()) {
                return Err(bad(code, format!("codex.{field}.{k} 不受支持")));
            }
            if k == "warm_target" && v.as_u64() != Some(0) {
                return Err(bad(
                    code,
                    "全局 WS 预热已停用，请在 OpenAI 套餐或单账号中设置",
                ));
            }
            if !v.is_u64() {
                return Err(bad(code, format!("codex.{field}.{k} 必须是非负整数")));
            }
        }
        Ok(())
    };
    validate_limits(
        "ws_limits",
        "invalid_codex_ws_limits",
        &[
            "warm_target",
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
    )?;
    validate_limits(
        "ingress_limits",
        "invalid_codex_ingress_limits",
        &["requests", "body_mib", "images"],
    )?;
    v_int(
        codex,
        "preamble_commit_grace_ms",
        0.0,
        10_000.0,
        "codex",
        "invalid_codex_preamble_commit_grace_ms",
    )?;
    v_int(
        codex,
        "transport_header_timeout_ms",
        0.0,
        120_000.0,
        "codex",
        "invalid_codex_transport_header_timeout_ms",
    )?;
    if let Some(n) = codex
        .get("transport_header_timeout_ms")
        .and_then(Value::as_u64)
        && n > 0
        && n < 1_000
    {
        return Err(bad(
            "invalid_codex_transport_header_timeout_ms",
            "codex.transport_header_timeout_ms 必须是 0 或 1000 到 120000 之间的整数",
        ));
    }
    Ok(())
}

fn v_bool(o: &Obj, key: &str, path: &str, code: &str) -> VResult {
    match o.get(key) {
        None => Ok(()),
        Some(Value::Bool(_)) => Ok(()),
        Some(_) => Err(bad(code, format!("{path}.{key} 必须是布尔值"))),
    }
}

fn v_int(o: &Obj, key: &str, min: f64, max: f64, path: &str, code: &str) -> VResult {
    let Some(v) = o.get(key) else { return Ok(()) };
    match int_of(Some(v)) {
        Some(n) if n >= min && n <= max => Ok(()),
        _ => Err(bad(
            code,
            format!(
                "{path}.{key} 必须是 {} 到 {} 之间的整数",
                to_js_string(Some(&num(min))),
                to_js_string(Some(&num(max)))
            ),
        )),
    }
}

/// `0` or an integer in `[lo, hi]`.
fn zero_or(v: &Value, lo: f64, hi: f64) -> bool {
    matches!(int_of(Some(v)), Some(n) if n == 0.0 || (n >= lo && n <= hi))
}

pub const GEMINI_PROTOCOL_KEYS: [&str; 5] = [
    "google.gemini",
    "anthropic.messages",
    "openai.chat",
    "openai.responses",
    "google.gemini.session",
];

/// gemini/routing-config.mjs:155 `validateGeminiRoutingPatch`.
pub fn gemini(body: &Value) -> VResult {
    let Some(b) = plain_object(Some(body)) else {
        return Ok(());
    };
    let Some(g) = b.get("gemini") else {
        return Ok(());
    };
    let Some(gem) = plain_object(Some(g)) else {
        return Err(bad("invalid_gemini_routing", "gemini 必须是对象"));
    };
    let code = "invalid_gemini_routing";
    v_bool(gem, "enabled", "gemini", code)?;
    v_bool(gem, "default_google_search", "gemini", code)?;
    v_bool(gem, "official_passthrough", "gemini", code)?;
    if let Some(p) = gem.get("protocols") {
        let code = "invalid_gemini_protocols";
        let Some(protocols) = plain_object(Some(p)) else {
            return Err(bad(code, "gemini.protocols 必须是对象"));
        };
        for key in keys(protocols) {
            if !GEMINI_PROTOCOL_KEYS.contains(&key.as_str()) {
                return Err(bad(code, format!("gemini.protocols.{key} 不受支持")));
            }
            let Some(entry) = plain_object(protocols.get(&key)) else {
                return Err(bad(code, format!("gemini.protocols.{key} 必须是对象")));
            };
            v_bool(entry, "enabled", &format!("gemini.protocols.{key}"), code)?;
            if let Some(m) = entry.get("mode") {
                if !matches!(m, Value::String(s) if ["native", "convert", "reject"].contains(&s.as_str()))
                {
                    return Err(bad(
                        code,
                        format!("gemini.protocols.{key}.mode 必须是 native、convert 或 reject"),
                    ));
                }
            }
        }
    }
    if let Some(p) = gem.get("pool") {
        let code = "invalid_gemini_pool";
        let path = "gemini.pool";
        let Some(pool) = plain_object(Some(p)) else {
            return Err(bad(code, "gemini.pool 必须是对象"));
        };
        optional_pool_strategy(
            pool,
            code,
            "gemini.pool.strategy 必须是 balanced、fill 或 cache_first",
        )?;
        v_int(pool, "accounts_per_daemon", 1.0, 256.0, path, code)?;
        v_bool(pool, "daemon_fault_isolation", path, code)?;
        v_int(pool, "max_concurrency_per_account", 1.0, 64.0, path, code)?;
        v_int(pool, "max_sessions_per_account", 1.0, 256.0, path, code)?;
        v_int(pool, "min_warm_slots", 0.0, 16.0, path, code)?;
        if let (Some(a), Some(b)) = (
            pool.get("min_warm_slots"),
            pool.get("max_concurrency_per_account"),
        ) {
            if to_number(Some(a)) > to_number(Some(b)) {
                return Err(bad(
                    code,
                    "gemini.pool.min_warm_slots 不能大于 max_concurrency_per_account",
                ));
            }
        }
        for (k, lo, hi, msg) in [
            (
                "session_idle_ttl_secs",
                10.0,
                86_400.0,
                "gemini.pool.session_idle_ttl_secs 必须是 0 或 10 到 86400 之间的整数",
            ),
            (
                "account_check_interval_secs",
                60.0,
                3_600.0,
                "gemini.pool.account_check_interval_secs 必须是 0 或 60 到 3600 之间的整数",
            ),
            (
                "usage_probe_interval_secs",
                15.0,
                3_600.0,
                "gemini.pool.usage_probe_interval_secs 必须是 0 或 15 到 3600 之间的整数",
            ),
        ] {
            if let Some(v) = pool.get(k) {
                if !zero_or(v, lo, hi) {
                    return Err(bad(code, msg));
                }
            }
        }
        v_int(pool, "usage_probe_concurrency", 1.0, 8.0, path, code)?;
        v_int(
            pool,
            "usage_probe_timeout_ms",
            5_000.0,
            60_000.0,
            path,
            code,
        )?;
        if let Some(ids) = pool.get("usage_probe_account_ids") {
            let Some(list) = ids.as_array().filter(|a| a.len() <= 512) else {
                return Err(bad(
                    code,
                    "gemini.pool.usage_probe_account_ids 必须是长度不超过 512 的字符串数组",
                ));
            };
            for it in list {
                let ok = matches!(it, Value::String(s) if !trim(s).is_empty() && utf16_len(trim(s)) <= 128);
                if !ok {
                    return Err(bad(
                        code,
                        "gemini.pool.usage_probe_account_ids 仅允许非空字符串账号 ID",
                    ));
                }
            }
        }
        v_int(pool, "max_queue", 0.0, 64.0, path, code)?;
        v_int(pool, "queue_timeout_ms", 100.0, 3_600_000.0, path, code)?;
        if let Some(t) = pool.get("timeout_ms") {
            if !zero_or(t, 100.0, 3_600_000.0) {
                return Err(bad(
                    code,
                    "gemini.pool.timeout_ms 必须是 0 或 100 到 3600000 之间的整数",
                ));
            }
        }
        v_int(
            pool,
            "first_byte_timeout_ms",
            100.0,
            3_600_000.0,
            path,
            code,
        )?;
        v_int(pool, "idle_timeout_ms", 100.0, 3_600_000.0, path, code)?;
        v_int(pool, "mcp_tool_timeout_ms", 100.0, 3_600_000.0, path, code)?;
        v_int(pool, "circuit_failure_threshold", 0.0, 20.0, path, code)?;
        v_int(pool, "circuit_open_ms", 1_000.0, 600_000.0, path, code)?;
    }
    if let Some(s) = gem.get("sticky") {
        let code = "invalid_gemini_sticky";
        let Some(sticky) = plain_object(Some(s)) else {
            return Err(bad(code, "gemini.sticky 必须是对象"));
        };
        v_bool(sticky, "enabled", "gemini.sticky", code)?;
        v_int(sticky, "ttl_seconds", 0.0, 604_800.0, "gemini.sticky", code)?;
    }
    if let Some(f) = gem.get("failover") {
        let code = "invalid_gemini_failover";
        let Some(fo) = plain_object(Some(f)) else {
            return Err(bad(code, "gemini.failover 必须是对象"));
        };
        v_int(
            fo,
            "max_account_switches",
            0.0,
            20.0,
            "gemini.failover",
            code,
        )?;
    }
    if let Some(s) = gem.get("shm") {
        let code = "invalid_gemini_shm";
        let Some(shm) = plain_object(Some(s)) else {
            return Err(bad(code, "gemini.shm 必须是对象"));
        };
        v_bool(shm, "require_shm", "gemini.shm", code)?;
        v_int(shm, "request_mb", 1.0, 64.0, "gemini.shm", code)?;
        v_int(shm, "response_mb", 1.0, 64.0, "gemini.shm", code)?;
    }
    if let Some(r) = gem.get("tool_description_rules") {
        tool_description_rules(r, "gemini.tool_description_rules")?;
    }
    if let Some(a) = gem.get("acp_overrides") {
        acp_overrides(a, "gemini.acp_overrides")?;
    }
    if let Some(w) = gem.get("waf_sanitizer") {
        waf_sanitizer(w, "gemini.waf_sanitizer")?;
    }
    Ok(())
}

/// The message `assertSafeToolDescriptionRegex` throws for a rejected pattern.
fn regex_message(path: &str, pattern: &str, max: usize, flags: &str) -> Option<String> {
    let reason =
        vm2_core::routing::assert_safe_tool_description_regex(pattern, flags, max).err()?;
    Some(match reason.as_str() {
        "pattern must be a non-empty string" => format!("{path} 必须是非空字符串"),
        "pattern too long" => format!("{path} 长度不能超过 {max} 字符"),
        "backreference" => {
            let d = Regex::new(r"\\([1-9])")
                .ok()
                .and_then(|r| r.captures(pattern).map(|c| c[1].to_owned()))
                .unwrap_or_default();
            format!("{path} 不允许反向引用 \\{d}（ReDoS 防护）")
        }
        "named backreference" => format!("{path} 不允许命名反向引用 \\k<...>（ReDoS 防护）"),
        "possessive" => format!("{path} 不支持占有量词"),
        "lookaround" => format!("{path} 不允许环视/原子组语法（ReDoS 防护）"),
        "lookbehind" => format!("{path} 不允许后行断言语法（ReDoS 防护）"),
        "unmatched )" => format!("{path} 存在未匹配的右括号"),
        "nested quantifier" => format!("{path} 存在嵌套量词，可能触发 ReDoS"),
        "quantified alternation" => format!("{path} 存在带重复量词的分支分组，可能触发 ReDoS"),
        "repeated wildcards" => {
            format!("{path} 包含多个重复通配符 .* / .+，可能触发二次方回溯")
        }
        // V8's syntax error text is not reproduced (DIFFERENCES.md P5-R3).
        other => format!("{path} 不是合法的正则表达式: {other}"),
    })
}

/// tool-description-rules.mjs:289 `validateGeminiToolDescriptionRulesPatch`.
fn tool_description_rules(raw: &Value, p: &str) -> VResult {
    let code = "invalid_gemini_tool_description_rules";
    let Some(cfg) = plain_object(Some(raw)) else {
        return Err(bad(code, format!("{p} 必须是对象")));
    };
    if cfg.contains_key("enabled") && !is_bool(cfg.get("enabled")) {
        return Err(bad(code, format!("{p}.enabled 必须是布尔值")));
    }
    let Some(rules) = cfg.get("rules") else {
        return Ok(());
    };
    let Some(rules) = rules.as_array() else {
        return Err(bad(code, format!("{p}.rules 必须是数组")));
    };
    if rules.len() > 32 {
        return Err(bad(code, format!("{p}.rules 最多允许 32 条规则")));
    }
    let mut seen: Vec<String> = Vec::new();
    for (i, r) in rules.iter().enumerate() {
        let rp = format!("{p}.rules[{i}]");
        let Some(rule) = plain_object(Some(r)) else {
            return Err(bad(code, format!("{rp} 必须是对象")));
        };
        let id = match rule.get("id") {
            Some(Value::String(s)) => trim(s).to_owned(),
            _ => String::new(),
        };
        if id.is_empty() || !RULE_ID.is_match(&id) {
            return Err(bad(
                code,
                format!("{rp}.id 必须是 1-64 位字母数字及 ._- 标识"),
            ));
        }
        if seen.contains(&id) {
            return Err(bad(code, format!("{rp}.id \"{id}\" 重复")));
        }
        seen.push(id);
        if rule.contains_key("enabled") && !is_bool(rule.get("enabled")) {
            return Err(bad(code, format!("{rp}.enabled 必须是布尔值")));
        }
        let mode = match rule.get("mode") {
            None => Some("literal"),
            Some(Value::String(s)) if s == "literal" || s == "regex" => Some(s.as_str()),
            _ => None,
        };
        let Some(mode) = mode else {
            return Err(bad(code, format!("{rp}.mode 必须是 literal 或 regex")));
        };
        let pattern = match rule.get("pattern") {
            Some(Value::String(s)) if !s.is_empty() => s.as_str(),
            _ => return Err(bad(code, format!("{rp}.pattern 必须是非空字符串"))),
        };
        if utf16_len(pattern) > 256 {
            return Err(bad(code, format!("{rp}.pattern 长度不能超过 256 字符")));
        }
        let flags = match rule.get("flags") {
            None => {
                if mode == "regex" {
                    "g".to_owned()
                } else {
                    String::new()
                }
            }
            Some(Value::String(f)) => {
                let allowed: &[char] = if mode == "regex" {
                    &['g', 'i', 'm', 'u']
                } else {
                    &['i']
                };
                let mut seen_f: Vec<char> = Vec::new();
                for ch in f.chars() {
                    if !allowed.contains(&ch) || seen_f.contains(&ch) {
                        return Err(bad(
                            code,
                            if mode == "regex" {
                                format!("{rp}.flags 仅允许不重复的 g/i/m/u 标志")
                            } else {
                                format!("{rp}.flags 在 literal 模式下仅允许空字符串或 i")
                            },
                        ));
                    }
                    seen_f.push(ch);
                }
                f.clone()
            }
            Some(_) => return Err(bad(code, format!("{rp}.flags 必须是字符串"))),
        };
        if mode == "regex" {
            let norm = if flags.contains('g') {
                flags.clone()
            } else {
                format!("g{flags}")
            };
            if let Some(m) = regex_message(&format!("{rp}.pattern"), pattern, 256, &norm) {
                return Err(bad(code, m));
            }
        }
        let repl = match rule.get("replacement") {
            Some(Value::String(s)) => s,
            _ => return Err(bad(code, format!("{rp}.replacement 必须是字符串"))),
        };
        if utf16_len(repl) > 1024 {
            return Err(bad(
                code,
                format!("{rp}.replacement 长度不能超过 1024 字符"),
            ));
        }
        if let Some(sc) = rule.get("scope") {
            let Some(scope) = plain_object(Some(sc)) else {
                return Err(bad(code, format!("{rp}.scope 必须是对象")));
            };
            for k in ["env_ids", "tool_names"] {
                let path = format!("{rp}.scope.{k}");
                let Some(v) = scope.get(k) else { continue };
                let Some(list) = v.as_array() else {
                    return Err(bad(code, format!("{path} 必须是字符串数组")));
                };
                if list.len() > 64 {
                    return Err(bad(code, format!("{path} 最多允许 64 项")));
                }
                for (j, it) in list.iter().enumerate() {
                    let ok = matches!(it, Value::String(s) if !trim(s).is_empty());
                    if !ok {
                        return Err(bad(code, format!("{path}[{j}] 必须是非空字符串")));
                    }
                    if let Value::String(s) = it {
                        if utf16_len(trim(s)) > 128 {
                            return Err(bad(code, format!("{path}[{j}] 长度不能超过 128 字符")));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// agy-acp-spec.mjs:177 `validateGeminiAcpOverridesPatch`.
fn acp_overrides(raw: &Value, p: &str) -> VResult {
    let code = "invalid_gemini_acp_overrides";
    if raw.is_null() {
        return Ok(());
    }
    let Some(obj) = plain_object(Some(raw)) else {
        return Err(bad(code, format!("{p} 必须是对象")));
    };
    if let Some(v) = obj.get("extra_allowed_body_keys") {
        let Some(list) = v.as_array() else {
            return Err(bad(
                code,
                format!("{p}.extra_allowed_body_keys 必须是字符串数组"),
            ));
        };
        if list.len() > 64 {
            return Err(bad(
                code,
                format!("{p}.extra_allowed_body_keys 最多允许 64 项"),
            ));
        }
        for k in list {
            if !matches!(k, Value::String(s) if SAFE_BODY_KEY.is_match(trim(s))) {
                return Err(bad(
                    code,
                    format!("{p}.extra_allowed_body_keys 包含无效字段名"),
                ));
            }
        }
    }
    if let Some(v) = obj
        .get("max_acp_prompt_text_bytes")
        .filter(|v| !v.is_null())
    {
        let ok = matches!(int_of(Some(v)), Some(n) if (16_384.0..=4_194_304.0).contains(&n));
        if !ok {
            return Err(bad(
                code,
                format!("{p}.max_acp_prompt_text_bytes 必须是 16384 到 4194304 之间的整数或 null"),
            ));
        }
    }
    if let Some(v) = obj.get("prompt_overflow_policy").filter(|v| !v.is_null()) {
        if !matches!(v, Value::String(s) if s == "truncate" || s == "reject") {
            return Err(bad(
                code,
                format!("{p}.prompt_overflow_policy 必须是 truncate、reject 或 null"),
            ));
        }
    }
    if let Some(v) = obj.get("extra_decodable_text_mimes") {
        let Some(list) = v.as_array() else {
            return Err(bad(
                code,
                format!("{p}.extra_decodable_text_mimes 必须是字符串数组"),
            ));
        };
        if list.len() > 64 {
            return Err(bad(
                code,
                format!("{p}.extra_decodable_text_mimes 最多允许 64 项"),
            ));
        }
        for m in list {
            let mime = match m {
                Value::String(s) => {
                    let n = lower(trim(s));
                    let n = trim(n.split(';').next().unwrap_or("")).to_owned();
                    if n == "image/jpg" {
                        "image/jpeg".to_owned()
                    } else {
                        n
                    }
                }
                _ => String::new(),
            };
            if mime.is_empty()
                || !SAFE_MIME.is_match(&mime)
                || mime == "image/svg+xml"
                || mime.starts_with("image/")
            {
                return Err(bad(
                    code,
                    format!("{p}.extra_decodable_text_mimes 包含无效或禁止的 MIME 类型"),
                ));
            }
        }
    }
    Ok(())
}

/// `parseLineGlobPattern(pattern).isEmptyMatch` for a non-empty pattern: only `*`s.
fn glob_empty_match(pattern: &str) -> bool {
    pattern.chars().all(|c| c == '*')
}

/// The custom-rule list shared by the WAF and brand sanitizers.
fn custom_rules(raw: &Obj, p: &str, code: &str) -> VResult {
    let Some(v) = raw.get("custom_rules") else {
        return Ok(());
    };
    let Some(list) = v.as_array() else {
        return Err(bad(code, format!("{p}.custom_rules 必须是数组")));
    };
    if list.len() > 64 {
        return Err(bad(code, format!("{p}.custom_rules 最多允许 64 条规则")));
    }
    let mut seen: Vec<String> = Vec::new();
    for (i, r) in list.iter().enumerate() {
        let rp = format!("{p}.custom_rules[{i}]");
        let Some(rule) = plain_object(Some(r)) else {
            return Err(bad(code, format!("{rp} 必须是对象")));
        };
        if let Some(id) = rule.get("id") {
            let Value::String(id) = id else {
                return Err(bad(code, format!("{rp}.id 必须是字符串")));
            };
            let t = trim(id).to_owned();
            if !t.is_empty() {
                if utf16_len(&t) > 64 || !RULE_ID.is_match(&t) {
                    return Err(bad(
                        code,
                        format!("{rp}.id 必须是 1-64 位字母数字及 ._- 标识"),
                    ));
                }
                if seen.contains(&t) {
                    return Err(bad(code, format!("{rp}.id \"{t}\" 重复")));
                }
                seen.push(t);
            }
        }
        if let Some(l) = rule.get("label") {
            let Value::String(l) = l else {
                return Err(bad(code, format!("{rp}.label 必须是字符串")));
            };
            if utf16_len(l) > 128 {
                return Err(bad(code, format!("{rp}.label 长度不能超过 128 字符")));
            }
        }
        if rule.contains_key("enabled") && !is_bool(rule.get("enabled")) {
            return Err(bad(code, format!("{rp}.enabled 必须是布尔值")));
        }
        if let Some(sc) = rule.get("scope") {
            if !matches!(sc, Value::String(s) if ["all", "prompt", "tools"].contains(&s.as_str())) {
                return Err(bad(
                    code,
                    format!(
                        "{rp}.scope 必须是 all / prompt / tools，收到 {}",
                        tpl(Some(sc))
                    ),
                ));
            }
        }
        let pattern = match rule.get("pattern") {
            Some(Value::String(s)) if !s.is_empty() => s.as_str(),
            _ => return Err(bad(code, format!("{rp}.pattern 必须是非空字符串"))),
        };
        if utf16_len(pattern) > 8192 {
            return Err(bad(code, format!("{rp}.pattern 长度不能超过 8192 字符")));
        }
        if glob_empty_match(pattern) {
            return Err(bad(
                code,
                format!("{rp}.pattern 不能仅由通配符 * 组成（会匹配空串）"),
            ));
        }
        if let Some(rv) = rule.get("replacement") {
            let Value::String(rv) = rv else {
                return Err(bad(code, format!("{rp}.replacement 必须是字符串")));
            };
            if utf16_len(rv) > 16384 {
                return Err(bad(
                    code,
                    format!("{rp}.replacement 长度不能超过 16384 字符"),
                ));
            }
        }
    }
    Ok(())
}

/// waf-prompt-sanitizer.mjs:3457 `validateGeminiWafSanitizerPatch`.
fn waf_sanitizer(raw: &Value, p: &str) -> VResult {
    let code = "invalid_gemini_waf_sanitizer";
    let Some(o) = plain_object(Some(raw)) else {
        return Err(bad(code, format!("{p} 必须是对象")));
    };
    for k in [
        "enabled",
        "strip_billing_headers",
        "rewrite_agent_guidelines",
        "rewrite_codemode",
        "sanitize_tools_description",
    ] {
        if o.contains_key(k) && !is_bool(o.get(k)) {
            return Err(bad(code, format!("{p}.{k} 必须是布尔值")));
        }
    }
    if let Some(v) = o.get("strip_ctf_policy") {
        if !matches!(v, Value::String(s) if ["auto", "harness_only", "all", "off"].contains(&s.as_str()))
        {
            return Err(bad(
                code,
                format!(
                    "{p}.strip_ctf_policy 必须是 auto / harness_only / all / off，收到 {}",
                    tpl(Some(v))
                ),
            ));
        }
    }
    if let Some(v) = o.get("text_data_url_mode") {
        if !matches!(v, Value::String(s) if ["attach", "omit", "keep"].contains(&s.as_str())) {
            return Err(bad(
                code,
                format!(
                    "{p}.text_data_url_mode 必须是 attach / omit / keep，收到 {}",
                    tpl(Some(v))
                ),
            ));
        }
    }
    custom_rules(o, p, code)
}

/// anthropic-brand-sanitizer.mjs:327 `validateAnthropicRoutingPatch` (+ :236 brand sanitizer).
pub fn anthropic(body: &Value) -> VResult {
    let code = "invalid_anthropic_brand_sanitizer";
    let Some(b) = plain_object(Some(body)) else {
        return Ok(());
    };
    let Some(a) = b.get("anthropic") else {
        return Ok(());
    };
    let Some(an) = plain_object(Some(a)) else {
        return Err(bad(code, "anthropic 必须是对象"));
    };
    if let Some(raw) = an.get("brand_sanitizer") {
        brand_sanitizer_patch(raw, "anthropic.brand_sanitizer")?;
    }
    if let Some(raw) = an.get("thinking_signature_pool") {
        thinking_signature_pool_patch(raw, "anthropic.thinking_signature_pool")?;
    }
    if an.contains_key("third_party_system_prompt_scrub")
        && !is_bool(an.get("third_party_system_prompt_scrub"))
    {
        return Err(bad(
            code,
            "anthropic.third_party_system_prompt_scrub 必须是布尔值",
        ));
    }
    if let Some(raw) = an.get("max_context_tokens") {
        let max_tokens = vm2_core::routing::normalize::MAX_ANTHROPIC_MAX_CONTEXT_TOKENS;
        let valid = raw.as_f64().is_some_and(|n| {
            n.is_finite() && n.fract() == 0.0 && (0.0..=max_tokens as f64).contains(&n)
        });
        if !valid {
            return Err(bad(
                "invalid_anthropic_max_context_tokens",
                format!("anthropic.max_context_tokens 必须是 0 到 {max_tokens} 之间的整数"),
            ));
        }
    }
    Ok(())
}

pub fn thinking_signature_pool_patch(raw: &Value, p: &str) -> VResult {
    use vm2_core::routing::normalize::{
        MAX_ANTHROPIC_THINKING_SIGNATURE_ACCOUNT_ID_CHARS,
        MAX_ANTHROPIC_THINKING_SIGNATURE_ACCOUNT_IDS, MAX_ANTHROPIC_THINKING_SIGNATURE_CHARS,
        MAX_ANTHROPIC_THINKING_SIGNATURES,
    };
    let code = "invalid_anthropic_thinking_signature_pool";
    let Some(o) = plain_object(Some(raw)) else {
        return Err(bad(code, format!("{p} 必须是对象")));
    };
    for k in keys(o) {
        if !matches!(
            k.as_str(),
            "enabled" | "mode" | "zero_inject_only" | "signatures" | "account_ids"
        ) {
            return Err(bad(code, format!("{p}.{k} 不受支持")));
        }
    }
    if o.contains_key("enabled") && !is_bool(o.get("enabled")) {
        return Err(bad(code, format!("{p}.enabled 必须是布尔值")));
    }
    if let Some(mode_val) = o.get("mode") {
        let Some(mode_str) = mode_val.as_str() else {
            return Err(bad(
                code,
                format!("{p}.mode 必须是 \"always\" 或 \"compat\""),
            ));
        };
        let normalized_mode = mode_str.trim().to_ascii_lowercase();
        if !matches!(normalized_mode.as_str(), "always" | "compat") {
            return Err(bad(
                code,
                format!("{p}.mode 必须是 \"always\" 或 \"compat\""),
            ));
        }
    }
    if o.contains_key("zero_inject_only") && !is_bool(o.get("zero_inject_only")) {
        return Err(bad(code, format!("{p}.zero_inject_only 必须是布尔值")));
    }
    if let Some(sigs_val) = o.get("signatures") {
        let Some(items) = sigs_val.as_array() else {
            return Err(bad(code, format!("{p}.signatures 必须是字符串数组")));
        };
        if items.len() > MAX_ANTHROPIC_THINKING_SIGNATURES {
            return Err(bad(
                code,
                format!("{p}.signatures 最多允许 {MAX_ANTHROPIC_THINKING_SIGNATURES} 条"),
            ));
        }
        for (i, item) in items.iter().enumerate() {
            let Some(s) = item.as_str() else {
                return Err(bad(code, format!("{p}.signatures[{i}] 必须是字符串")));
            };
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(bad(code, format!("{p}.signatures[{i}] 不能为空")));
            }
            if trimmed.chars().count() > MAX_ANTHROPIC_THINKING_SIGNATURE_CHARS {
                return Err(bad(
                    code,
                    format!(
                        "{p}.signatures[{i}] 长度不能超过 {MAX_ANTHROPIC_THINKING_SIGNATURE_CHARS} 字符"
                    ),
                ));
            }
            if trimmed.bytes().any(|b| b <= 0x1f || b == 0x7f)
                || trimmed.chars().any(char::is_whitespace)
            {
                return Err(bad(
                    code,
                    format!("{p}.signatures[{i}] 不能包含空白或控制字符"),
                ));
            }
        }
    }
    if let Some(ids_val) = o.get("account_ids") {
        let Some(items) = ids_val.as_array() else {
            return Err(bad(code, format!("{p}.account_ids 必须是字符串数组")));
        };
        if items.len() > MAX_ANTHROPIC_THINKING_SIGNATURE_ACCOUNT_IDS {
            return Err(bad(
                code,
                format!(
                    "{p}.account_ids 最多允许 {MAX_ANTHROPIC_THINKING_SIGNATURE_ACCOUNT_IDS} 个"
                ),
            ));
        }
        for (i, item) in items.iter().enumerate() {
            let Some(s) = item.as_str() else {
                return Err(bad(code, format!("{p}.account_ids[{i}] 必须是字符串")));
            };
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(bad(code, format!("{p}.account_ids[{i}] 不能为空")));
            }
            if trimmed.chars().count() > MAX_ANTHROPIC_THINKING_SIGNATURE_ACCOUNT_ID_CHARS {
                return Err(bad(
                    code,
                    format!(
                        "{p}.account_ids[{i}] 长度不能超过 {MAX_ANTHROPIC_THINKING_SIGNATURE_ACCOUNT_ID_CHARS} 字符"
                    ),
                ));
            }
            if trimmed.bytes().any(|b| b <= 0x1f || b == 0x7f)
                || trimmed.chars().any(char::is_whitespace)
            {
                return Err(bad(
                    code,
                    format!("{p}.account_ids[{i}] 不能包含空白或控制字符"),
                ));
            }
        }
    }
    Ok(())
}

/// anthropic-brand-sanitizer.mjs:236 `validateAnthropicBrandSanitizerPatch(raw, pathPrefix)`
/// (also the brand preview's `config`, P10).
pub fn brand_sanitizer_patch(raw: &Value, p: &str) -> VResult {
    let code = "invalid_anthropic_brand_sanitizer";
    let Some(o) = plain_object(Some(raw)) else {
        return Err(bad(code, format!("{p} 必须是对象")));
    };
    for k in [
        "enabled",
        "scrub_third_party_agent_headers",
        "clean_competitor_brands",
        "clean_open_source_models",
        "sanitize_tools_description",
    ] {
        if o.contains_key(k) && !is_bool(o.get(k)) {
            return Err(bad(code, format!("{p}.{k} 必须是布尔值")));
        }
    }
    if let Some(v) = o.get("replacement_mode") {
        if !matches!(v, Value::String(s) if s == "claude" || s == "blank") {
            return Err(bad(
                code,
                format!(
                    "{p}.replacement_mode 必须是 claude / blank，收到 {}",
                    tpl(Some(v))
                ),
            ));
        }
    }
    custom_rules(o, p, code)
}

pub const DAILY_TIERS: [&str; 6] = ["default", "pro", "max_5x", "max_20x", "team", "enterprise"];

/// pool-scheduler.mjs:174 `validateQuotaRoutingPatch` (+ daily-session-gate.mjs:137).
pub fn quota(body: &Value, current_quota: Js<'_>) -> VResult {
    let code = "invalid_quota_config";
    let Some(b) = plain_object(Some(body)) else {
        return Ok(());
    };
    if !b.contains_key("quota") {
        return Ok(());
    }
    let Some(q) = plain_object(b.get("quota")) else {
        return Err(bad(code, "quota 必须是对象"));
    };
    if q.contains_key("daily_session_gate") {
        let Some(g) = plain_object(q.get("daily_session_gate")) else {
            return Err(bad(code, "quota.daily_session_gate 必须是对象"));
        };
        for k in keys(g) {
            if ![
                "enabled",
                "reset_timezone",
                "tier_limits",
                "hourly_tier_limits",
            ]
            .contains(&k.as_str())
            {
                return Err(bad(code, format!("quota.daily_session_gate.{k} 不受支持")));
            }
        }
        if g.contains_key("enabled") && !is_bool(g.get("enabled")) {
            return Err(bad(code, "quota.daily_session_gate.enabled 必须是布尔值"));
        }
        if g.contains_key("reset_timezone") {
            let ok = matches!(g.get("reset_timezone"), Some(Value::String(s)) if !vm2_core::routing::tz::valid_timezone_str(s).is_empty());
            if !ok {
                return Err(bad(
                    code,
                    "quota.daily_session_gate.reset_timezone 必须是有效的 IANA 时区",
                ));
            }
        }
        for field in ["tier_limits", "hourly_tier_limits"] {
            if !g.contains_key(field) {
                continue;
            }
            let Some(t) = plain_object(g.get(field)) else {
                return Err(bad(
                    code,
                    format!("quota.daily_session_gate.{field} 必须是对象"),
                ));
            };
            for k in keys(t) {
                if !DAILY_TIERS.contains(&k.as_str()) {
                    return Err(bad(
                        code,
                        format!("quota.daily_session_gate.{field}.{k} 不是有效的等级"),
                    ));
                }
                if !matches!(int_of(t.get(&k)), Some(n) if (0.0..=100_000.0).contains(&n)) {
                    return Err(bad(
                        code,
                        format!(
                            "quota.daily_session_gate.{field}.{k} 必须是 0 到 100000 之间的整数"
                        ),
                    ));
                }
            }
        }
    }
    let has_new = q.contains_key("exhaustion_guard_new_session");
    let has_stop = q.contains_key("exhaustion_guard_stop");
    if !has_new && !has_stop {
        return Ok(());
    }
    let parse = |raw: Js<'_>, field: &str| -> Result<f64, Bad> {
        match raw {
            Some(Value::Number(n)) => match n.as_f64() {
                Some(x) if x.is_finite() && x > 0.0 && x <= 1.0 => Ok(x),
                _ => Err(bad(code, format!("{field} 必须是 (0, 1] 之间的数字"))),
            },
            _ => Err(bad(code, format!("{field} 必须是 (0, 1] 之间的数字"))),
        }
    };
    let fallback = |raw: Js<'_>, fb: f64| {
        let n = to_number(raw);
        if n.is_finite() && n > 0.0 && n <= 1.0 {
            n
        } else {
            fb
        }
    };
    let new_session = if has_new {
        parse(
            q.get("exhaustion_guard_new_session"),
            "quota.exhaustion_guard_new_session",
        )?
    } else {
        fallback(prop(current_quota, "exhaustion_guard_new_session"), 0.85)
    };
    let stop = if has_stop {
        parse(
            q.get("exhaustion_guard_stop"),
            "quota.exhaustion_guard_stop",
        )?
    } else {
        fallback(prop(current_quota, "exhaustion_guard_stop"), 0.95)
    };
    if new_session > stop {
        return Err(bad(
            code,
            "quota.exhaustion_guard_new_session 不能大于 quota.exhaustion_guard_stop",
        ));
    }
    Ok(())
}

/// The `routing.evidence` keys the panel may write, with the ranges of
/// `EvidenceStore::normalize_evidence_config`.
pub const EVIDENCE_RETENTION: [(&str, f64, f64); 3] = [
    ("refusal_retain_days", 1.0, 365.0),
    ("snapshot_retain_days", 1.0, 30.0),
    ("max_total_mb", 64.0, 1_048_576.0),
];

/// Rejects instead of clamping: cleanup skips the whole run on a value it would have to change.
pub fn evidence(body: &Value) -> VResult {
    let code = "invalid_evidence_config";
    let Some(patch) = plain_object(Some(body)).and_then(|b| b.get("evidence")) else {
        return Ok(());
    };
    let Some(e) = plain_object(Some(patch)) else {
        return Err(bad(code, "evidence 必须是对象"));
    };
    for (key, min, max) in EVIDENCE_RETENTION {
        if e.contains_key(key) && !matches!(int_of(e.get(key)), Some(n) if n >= min && n <= max) {
            return Err(bad(
                code,
                format!("evidence.{key} 必须是 {min}–{max} 的整数"),
            ));
        }
    }
    Ok(())
}

/// request-log.mjs:150 `validateLoggingRoutingPatch`.
pub fn logging(body: &Value, current_logging: Js<'_>) -> VResult {
    let code = "invalid_logging_config";
    let Some(b) = plain_object(Some(body)) else {
        return Ok(());
    };
    if !b.contains_key("logging") {
        return Ok(());
    }
    let Some(l) = plain_object(b.get("logging")) else {
        return Err(bad(code, "logging 必须是对象"));
    };
    if l.contains_key("mode") {
        let ok = matches!(l.get("mode"), Some(Value::String(s)) if ["off", "normal", "debug"].contains(&lower(trim(s)).as_str()));
        if !ok {
            return Err(bad(code, "logging.mode 必须是 off / normal / debug"));
        }
    }
    let strict = |v: Js<'_>, min: f64, max: f64, field: &str| -> Result<f64, Bad> {
        match int_of(v) {
            Some(n) if n >= min && n <= max => Ok(n),
            _ => Err(bad(
                code,
                format!(
                    "{field} 必须是 {}–{} 的整数",
                    to_js_string(Some(&num(min))),
                    to_js_string(Some(&num(max)))
                ),
            )),
        }
    };
    let has_r = l.contains_key("retain_days");
    let has_d = l.contains_key("debug_retain_days");
    let current = super::config::normalize_logging_config(current_logging.unwrap_or(&Value::Null));
    let r = if has_r {
        strict(l.get("retain_days"), 1.0, 90.0, "logging.retain_days")?
    } else {
        to_number(current.get("retain_days"))
    };
    let d = if has_d {
        strict(
            l.get("debug_retain_days"),
            1.0,
            90.0,
            "logging.debug_retain_days",
        )?
    } else {
        to_number(current.get("debug_retain_days"))
    };
    if (has_r || has_d) && d > r {
        return Err(bad(
            code,
            "logging.debug_retain_days 不能大于 logging.retain_days",
        ));
    }
    if l.contains_key("max_mb") {
        strict(l.get("max_mb"), 0.0, 102_400.0, "logging.max_mb")?;
    }
    if l.get("debug_body_chars")
        .is_some_and(|v| !v.is_null() && gateway_store::debug_body_chars_override(v).is_none())
    {
        return Err(bad(
            code,
            format!(
                "logging.debug_body_chars 必须是 {}–{} 的整数或 null（自动）",
                gateway_store::MIN_DEBUG_BODY_CHARS,
                gateway_store::MAX_DEBUG_BODY_CHARS
            ),
        ));
    }
    Ok(())
}

/// redaction/policy.mjs:102 `normalizeRedaction(value, { strict: true })` (API writes).
pub fn redaction_strict(value: Js<'_>) -> Result<Value, Bad> {
    let fail = |m: String| bad("invalid_redaction_config", m);
    if is_nullish(value) {
        return vm2_core::routing::normalize::normalize_redaction(None).map_err(fail);
    }
    let Some(v) = plain_object(value) else {
        return Err(fail("redaction must be an object".into()));
    };
    for k in keys(v) {
        if ![
            "enabled",
            "secrets",
            "personal",
            "words",
            "wordsAnyCase",
            "rules",
            "kinds",
            "allow",
        ]
        .contains(&k.as_str())
        {
            return Err(fail(format!("unknown redaction field {k}")));
        }
    }
    for k in ["enabled", "secrets", "personal"] {
        if !is_bool(v.get(k)) {
            return Err(fail(format!("redaction.{k} must be boolean")));
        }
    }
    if !is_nullish(v.get("wordsAnyCase")) && !is_bool(v.get("wordsAnyCase")) {
        return Err(fail("redaction.wordsAnyCase must be boolean".into()));
    }
    let words_or = |k: &str| -> Value {
        match v.get(k) {
            Some(x) if truthy(Some(x)) => x.clone(),
            _ => Value::Array(Vec::new()),
        }
    };
    let clean_words = |list: &Value, field: &str| -> Result<(), Bad> {
        let Some(items) = list.as_array() else {
            return Err(fail(format!("redaction.{field} must be a list")));
        };
        let mut seen: Vec<String> = Vec::new();
        let mut total = 0usize;
        for raw in items {
            let Value::String(s) = raw else {
                return Err(fail(format!("redaction.{field} entries must be strings")));
            };
            let w = trim(s).to_owned();
            if w.is_empty() || seen.contains(&w) {
                continue;
            }
            if w.len() > 1024 {
                return Err(fail(format!("redaction.{field} entry exceeds 1 KiB")));
            }
            total += w.len();
            if total > 64 * 1024 || seen.len() >= 256 {
                return Err(fail(format!("redaction.{field} exceeds its limit")));
            }
            seen.push(w);
        }
        Ok(())
    };
    clean_words(&words_or("words"), "words")?;
    let rules = words_or("rules");
    let Some(items) = rules.as_array() else {
        return Err(fail("redaction.rules must be a list".into()));
    };
    if items.len() > 32 {
        return Err(fail("redaction.rules exceeds 32".into()));
    }
    for (i, r) in items.iter().enumerate() {
        let Some(rule) = plain_object(Some(r)) else {
            return Err(fail("redaction.rules entry is invalid".into()));
        };
        let field = |k: &str| match rule.get(k) {
            None | Some(Value::Null) => String::new(),
            x => trim(&to_js_string(x)).to_owned(),
        };
        let (prefix, regex) = (field("prefix"), field("regex"));
        if !prefix.is_empty() && !regex.is_empty() {
            return Err(fail(
                "a redaction rule has a prefix or a regex, not both".into(),
            ));
        }
        if prefix.is_empty() && regex.is_empty() {
            return Err(fail(format!(
                "redaction.rules[{i}] requires a non-empty prefix or regex"
            )));
        }
        if !prefix.is_empty() && !(3..=64).contains(&prefix.len()) {
            return Err(fail(format!(
                "redaction.rules[{i}].prefix must be 3-64 bytes"
            )));
        }
        if !regex.is_empty() && regex.len() > 300 {
            return Err(fail(format!(
                "redaction.rules[{i}].regex exceeds 300 bytes"
            )));
        }
        gateway_sanitize::redactor::compile_panel_rule(&prefix, &regex)
            .map_err(|reason| fail(format!("redaction.rules[{i}].regex: {reason}")))?;
    }
    // The remaining checks (kinds, allow, enabled-requires) and the normalized value are the
    // lenient normalizer's (identical once the strict rule checks passed).
    vm2_core::routing::normalize::normalize_redaction(value).map_err(fail)
}

/// redaction/policy.mjs:133 `validateRedactionPatch`.
pub fn redaction(body: &Value) -> VResult {
    let Some(b) = plain_object(Some(body)) else {
        return Ok(());
    };
    if !b.contains_key("redaction") {
        return Ok(());
    }
    redaction_strict(b.get("redaction")).map(|_| ())
}

/// machine-spec.mjs:262 `validateVmConfigPatch` → `Err(message)`.
pub fn vm_config(patch: Js<'_>) -> Result<(), String> {
    if is_nullish(patch) {
        return Ok(());
    }
    let Some(p) = plain_object(patch) else {
        return Err("vm 必须是对象".into());
    };
    let inv = |f: &str, m: &str| Err(format!("{f} {m}"));
    let s_in = |v: Js<'_>, list: &[&str]| matches!(v, Some(Value::String(s)) if list.contains(&s.as_str()));
    let kernel_norm = |v: Js<'_>| match v {
        Some(Value::String(s)) => {
            let t = trim(s);
            if t == "debian-13" {
                "crag-debian13".to_owned()
            } else {
                t.to_owned()
            }
        }
        _ => String::new(),
    };
    const KERNELS: [&str; 5] = [
        "ubuntu-24.04",
        "debian-12",
        "archlinux",
        "fedora-41",
        "crag-debian13",
    ];
    const REGIONS: [&str; 7] = [
        "auto",
        "us-west",
        "us-central",
        "us-east",
        "eu-west",
        "ap-east",
        "ap-southeast",
    ];
    const LOCALES: [&str; 4] = ["en_US.UTF-8", "zh_CN.UTF-8", "ja_JP.UTF-8", "C.UTF-8"];
    const MEMS: [&str; 9] = ["256m", "512m", "1g", "1536m", "2g", "3g", "4g", "8g", "16g"];
    const CPUS: [&str; 6] = [
        "host",
        "qemu64",
        "Skylake-Client-v4",
        "Cascadelake-Server-v5",
        "EPYC-v4",
        "Haswell-noTSX-IBRS",
    ];
    if p.contains_key("default_platform")
        && !s_in(p.get("default_platform"), &["anthropic", "openai"])
    {
        return inv("default_platform", "必须是 anthropic、openai");
    }
    if p.contains_key("default_dataplane") && !s_in(p.get("default_dataplane"), &["wrap", "crag"]) {
        return inv("default_dataplane", "必须是 wrap、crag");
    }
    if p.contains_key("default_kernel")
        && !KERNELS.contains(&kernel_norm(p.get("default_kernel")).as_str())
    {
        return inv("default_kernel", &format!("必须是 {}", KERNELS.join("、")));
    }
    let trimmed_in =
        |v: Js<'_>, list: &[&str]| matches!(v, Some(Value::String(s)) if list.contains(&trim(s)));
    if p.contains_key("default_region") && !trimmed_in(p.get("default_region"), &REGIONS) {
        return inv("default_region", &format!("必须是 {}", REGIONS.join("、")));
    }
    if p.contains_key("default_locale") && !trimmed_in(p.get("default_locale"), &LOCALES) {
        return inv("default_locale", &format!("必须是 {}", LOCALES.join("、")));
    }
    let plat_openai = matches!(p.get("default_platform"), Some(Value::String(s)) if s == "openai");
    if plat_openai && matches!(p.get("default_dataplane"), Some(Value::String(s)) if s == "crag") {
        return inv("default_dataplane", "GPT 平台不支持 CRAG 推理内核");
    }
    if plat_openai && kernel_norm(p.get("default_kernel")) == "crag-debian13" {
        return inv("default_kernel", "CRAG Debian 13 仅支持 Claude / CRAG 槽位");
    }
    if p.contains_key("memory")
        && !MEMS.contains(&lower(trim(&to_js_string_or_empty(p.get("memory")))).as_str())
    {
        return inv("memory", &format!("必须是 {}", MEMS.join("、")));
    }
    let int_in = |v: Js<'_>, lo: f64, hi: f64| matches!(int_of(v), Some(n) if n >= lo && n <= hi);
    if p.contains_key("vcpus") && !int_in(p.get("vcpus"), 1.0, 16.0) {
        return inv("vcpus", "必须是 1 到 16 的整数");
    }
    if p.contains_key("disk_gb") && !int_in(p.get("disk_gb"), 1.0, 200.0) {
        return inv("disk_gb", "必须是 1 到 200 的整数");
    }
    if p.contains_key("cpu_model") && !s_in(p.get("cpu_model"), &CPUS) {
        return inv("cpu_model", &format!("必须是 {}", CPUS.join("、")));
    }
    if p.contains_key("mac_oui") {
        let raw = trim(&to_js_string_or_empty(p.get("mac_oui"))).to_owned();
        let ok = Regex::new(r"^(?i)[0-9a-f]{2}:[0-9a-f]{2}:[0-9a-f]{2}$")
            .ok()
            .is_some_and(|r| r.is_match(&raw))
            && u8::from_str_radix(&raw[..2], 16).is_ok_and(|b| b & 1 == 0);
        if !ok {
            return inv("mac_oui", "必须是 xx:xx:xx 十六进制且组播位为 0");
        }
    }
    if p.contains_key("default_runtime") && !s_in(p.get("default_runtime"), &["docker", "kvm"]) {
        return inv("default_runtime", "必须是 docker 或 kvm");
    }
    if p.contains_key("default_computer_os")
        && vm2_core::routing::normalize::normalize_computer_os(
            p.get("default_computer_os").and_then(Value::as_str),
        )
        .is_none()
    {
        return inv("default_computer_os", "仅支持 linux");
    }
    if p.contains_key("allow_tcg") && !is_bool(p.get("allow_tcg")) {
        return inv("allow_tcg", "必须是布尔值");
    }
    if p.contains_key("smbios") {
        let Some(sm) = plain_object(p.get("smbios")) else {
            return inv("smbios", "必须是对象");
        };
        for k in ["manufacturer", "product", "version", "family"] {
            if !sm.contains_key(k) {
                continue;
            }
            let ok = matches!(sm.get(k), Some(Value::String(s)) if utf16_len(s) <= 64 && !s.contains(',') && s.chars().all(|c| (' '..='~').contains(&c)));
            if !ok {
                return inv(
                    &format!("smbios.{k}"),
                    "不能超过 64 个可打印字符，且不能包含逗号",
                );
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------------------------ persona

pub const PERSONA_PRESETS: [&str; 4] = ["official", "official_full", "zero", "custom"];
const OVERLAY_PRESETS: [&str; 4] = ["off", "official", "minimal", "custom"];
pub const PRESET_FLAG_FIELDS: [&str; 10] = [
    "agent_standing_presets",
    "agent_standing_hide_presets",
    "persona_env_presets",
    "persona_hide_presets",
    "model_env_extra_presets",
    "persona_env_instructions_presets",
    "persona_timezone_presets",
    "persona_locale_presets",
    "persona_guidance_presets",
    "usage_passthrough_presets",
];
const PERSONA_VARS: [&str; 29] = [
    "billing",
    "billing_semi",
    "identity",
    "identity_cli",
    "identity_compact",
    "reporting",
    "dynamic_boundary",
    "agent_expansion",
    "agent_official",
    "agent_standing",
    "env",
    "caller_agent",
    "caller_system",
    "env_timezone_only",
    "env_official",
    "timezone",
    "locale",
    "model",
    "cwd",
    "cli_version",
    "session_id",
    "main_prompt_303",
    "harness_303",
    "guidance_303",
    "env_303",
    "env_instructions_303",
    "env_timezone",
    "env_locale",
    "model_sentence",
];
const OVERLAY_VARS: [&str; 2] = ["overlay_body", "standing"];
const BLOCKABLE_CLIENTS: [&str; 2] = ["openclaw", "t3_code"];
const RESERVED_BILLING_KEYS: [&str; 14] = [
    "cc_version",
    "cc_entrypoint",
    "cch",
    "cc_prompt_id",
    "cc_turn_origin",
    "cc_prompt_index",
    "cc_turn_index",
    "cc_is_subagent",
    "cc_prev_req",
    "cc_prev_msg",
    "cc_prev_prompt_index",
    "cc_prev_turn_index",
    "cc_dispatch_entrypoint",
    "cc_workload",
];

/// persona-template.mjs:483 `canonicalPersonaCompat(compat)`.
pub fn canonical_persona_compat(compat: &Value) -> Value {
    let Some(c) = plain_object(Some(compat)) else {
        return compat.clone();
    };
    let mut next = c.clone();
    if matches!(c.get("persona_preset"), Some(Value::String(s)) if ["official_303", "303", "official-303"].contains(&s.as_str()))
    {
        next.insert("persona_preset".into(), s("official_full"));
    }
    let mut fields: Vec<&str> = vec!["persona_templates", "persona_block_presets"];
    fields.extend(PRESET_FLAG_FIELDS);
    for f in fields {
        let Some(map) = plain_object(c.get(f)) else {
            continue;
        };
        if !map.contains_key("official_303") {
            continue;
        }
        let mut m = map.clone();
        if !map.contains_key("official_full") {
            m.insert("official_full".into(), map["official_303"].clone());
        }
        m.shift_remove("official_303");
        next.insert(f.to_owned(), Value::Object(m));
    }
    Value::Object(next)
}

fn template_vars(text: &str) -> Vec<String> {
    static VAR: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\{\{\s*([a-z0-9_]+)\s*\}\}"));
    VAR.captures_iter(text)
        .map(|c| c[1].to_lowercase())
        .collect()
}

/// persona-template.mjs:939 `validatePersonaTemplate(blocks, { overlay })`.
fn persona_template(blocks: &Value, overlay: bool) -> Vec<String> {
    let mut errors = Vec::new();
    if blocks.is_null() {
        return errors;
    }
    let Some(list) = blocks.as_array() else {
        errors.push("模板必须是数组".into());
        return errors;
    };
    if list.len() > 24 {
        errors.push(format!("模板最多 24 块，收到 {}", list.len()));
        return errors;
    }
    let mut allowed: Vec<&str> = Vec::new();
    if overlay {
        allowed.extend(OVERLAY_VARS);
    }
    allowed.extend(PERSONA_VARS);
    let mut total = 0usize;
    let mut wrappers = 0;
    for (i, block) in list.iter().enumerate() {
        let at = format!("第 {} 块", i + 1);
        let Some(b) = plain_object(Some(block)) else {
            errors.push(format!("{at} 必须是 JSON 对象"));
            continue;
        };
        let Some(Value::String(text)) = b.get("text") else {
            errors.push(format!("{at} 缺少字符串 text"));
            continue;
        };
        let len = utf16_len(text);
        if len > 40_000 {
            errors.push(format!("{at} text 超过 40000 字符"));
        }
        total += len;
        let ty = b.get("type");
        let vars = template_vars(text);
        if overlay {
            let is_wrapper = matches!(ty, Some(Value::String(t)) if t == "wrapper");
            let is_body = matches!(ty, Some(Value::String(t)) if t == "body");
            if !is_wrapper && !is_body {
                errors.push(format!("{at} type 必须是 wrapper 或 body"));
            }
            if is_wrapper {
                wrappers += 1;
                if !vars.iter().any(|v| v == "overlay_body") {
                    errors.push(format!(
                        "{at} 是 wrapper，text 必须包含 {{{{overlay_body}}}}"
                    ));
                }
            } else if vars.iter().any(|v| v == "overlay_body") {
                errors.push(format!("{at} 是 body，不能使用 {{{{overlay_body}}}}"));
            }
        } else if !is_nullish(ty) && !matches!(ty, Some(Value::String(t)) if t == "text") {
            errors.push(format!("{at} type 只能是 text"));
        }
        let role = b.get("role");
        if !is_nullish(role)
            && (overlay || !matches!(role, Some(Value::String(r)) if r == "system"))
        {
            errors.push(format!("{at} role 只能是 system（环境注入）"));
        }
        for name in vars {
            if !allowed.contains(&name.as_str()) {
                errors.push(format!("{at} 使用了未登记的占位符 {{{{{name}}}}}"));
            }
        }
        let cc = b.get("cache_control");
        if !is_nullish(cc) && !is_objlike(cc) {
            errors.push(format!("{at} cache_control 必须是对象"));
        }
    }
    if total > 200_000 {
        errors.push("模板总长超过 200000 字符".into());
    }
    if overlay && !list.is_empty() && wrappers != 1 {
        errors.push(format!(
            "overlay 模板必须恰好有一个 wrapper 块，收到 {wrappers} 个"
        ));
    }
    errors
}

/// `String(v).trim() !== ''` of a non-nullish value.
fn present(v: Js<'_>) -> Option<String> {
    if is_nullish(v) {
        return None;
    }
    let t = trim(&to_js_string(v)).to_owned();
    (!t.is_empty()).then_some(t)
}

/// inbound-system-policy.mjs:174 `validateCragGeminiInboundSystemConfig`.
pub fn craggemini_inbound(compat: &Value) -> Vec<String> {
    let Some(c) = plain_object(Some(compat)) else {
        return Vec::new();
    };
    let mut problems = craggemini_usage_passthrough(c);
    if let Some(raw) = present(c.get("craggemini_inbound_system_mode")) {
        if !["default", "strict_pure", "keyword_replace"].contains(&raw.as_str()) {
            problems.push(format!(
                "craggemini_inbound_system_mode 必须是 default / strict_pure / keyword_replace，收到 {raw}"
            ));
        }
    }
    let pl = c.get("craggemini_system_placement");
    if !is_nullish(pl) {
        match pl {
            Some(Value::String(s)) => {
                let t = trim(s);
                if !t.is_empty() && t != "contents" && t != "system_prompt_append" {
                    problems.push(format!(
                        "craggemini_system_placement 必须是 contents / system_prompt_append，收到 {t}"
                    ));
                }
            }
            other => problems.push(format!(
                "craggemini_system_placement 必须是 contents / system_prompt_append，收到 {}",
                tpl(other)
            )),
        }
    }
    let ca = c.get("craggemini_custom_agent_profile");
    if !is_nullish(ca) {
        match ca {
            Some(Value::String(raw)) => {
                let t = trim(raw);
                match gateway_sanitize::gemini_waf::custom_agent_profile_problem(t) {
                    _ if t.is_empty() => {}
                    Some("format") => problems.push(format!(
                        "craggemini_custom_agent_profile 必须匹配 ^[a-z0-9][a-z0-9_-]{{0,63}}$（小写字母或数字开头，仅含小写字母/数字/下划线/连字符，最长 64 字符），收到 {t}"
                    )),
                    Some("reserved") => problems.push(format!(
                        "craggemini_custom_agent_profile 不能使用保留名称，收到 {t}"
                    )),
                    Some(_) => problems.push(format!(
                        "craggemini_custom_agent_profile 不能包含第三方品牌名，收到 {t}"
                    )),
                    None => {}
                }
            }
            other => problems.push(format!(
                "craggemini_custom_agent_profile 必须是字符串，收到 {}",
                tpl(other)
            )),
        }
    }
    let rules = c.get("craggemini_system_prompt_rules");
    if !is_nullish(rules) {
        match rules {
            Some(Value::Array(list)) if list.len() > 64 => {
                problems.push("craggemini_system_prompt_rules 最多允许 64 条规则".into())
            }
            Some(Value::Array(list)) => {
                for (i, r) in list.iter().enumerate() {
                    let prefix = format!("craggemini_system_prompt_rules[{i}]");
                    let Some(rule) = plain_object(Some(r)) else {
                        problems.push(format!("{prefix} 必须是对象"));
                        continue;
                    };
                    match rule.get("id") {
                        Some(Value::String(id)) if !trim(id).is_empty() => {
                            if utf16_len(trim(id)) > 64 {
                                problems.push(format!("{prefix}.id 长度不能超过 64 字符"));
                            }
                        }
                        _ => problems.push(format!("{prefix}.id 必须是非空字符串")),
                    }
                    if rule.contains_key("enabled") && !is_bool(rule.get("enabled")) {
                        problems.push(format!("{prefix}.enabled 必须是布尔值"));
                    }
                    let mt = rule.get("match_type");
                    let match_type = match mt {
                        None => "literal".to_owned(),
                        Some(v) => tpl(Some(v)),
                    };
                    let mt_ok = match mt {
                        None => true,
                        Some(Value::String(s)) => s == "literal" || s == "regex",
                        _ => false,
                    };
                    if !mt_ok {
                        problems.push(format!(
                            "{prefix}.match_type 必须是 literal / regex，收到 {match_type}"
                        ));
                    }
                    let act = rule.get("action");
                    let act_ok = match act {
                        None => true,
                        Some(Value::String(s)) => s == "remove" || s == "replace",
                        _ => false,
                    };
                    if !act_ok {
                        problems.push(format!(
                            "{prefix}.action 必须是 remove / replace，收到 {}",
                            tpl(act)
                        ));
                    }
                    if rule.contains_key("case_sensitive") && !is_bool(rule.get("case_sensitive")) {
                        problems.push(format!("{prefix}.case_sensitive 必须是布尔值"));
                    }
                    if let Some(rv) = rule.get("replacement") {
                        match rv {
                            Value::String(s) if utf16_len(s) > 2048 => problems
                                .push(format!("{prefix}.replacement 长度不能超过 2048 字符")),
                            Value::String(_) => {}
                            _ => problems.push(format!("{prefix}.replacement 必须是字符串")),
                        }
                    }
                    match rule.get("pattern") {
                        Some(Value::String(p)) if !p.is_empty() => {
                            if utf16_len(p) > 512 {
                                problems.push(format!("{prefix}.pattern 长度不能超过 512 字符"));
                            } else if mt_ok && match_type == "regex" {
                                let flags = if is_true(rule.get("case_sensitive")) {
                                    "g"
                                } else {
                                    "gi"
                                };
                                if let Some(m) =
                                    regex_message(&format!("{prefix}.pattern"), p, 512, flags)
                                {
                                    problems.push(m);
                                }
                            }
                        }
                        _ => problems.push(format!("{prefix}.pattern 必须是非空字符串")),
                    }
                }
            }
            _ => problems.push("craggemini_system_prompt_rules 必须是数组".into()),
        }
    }
    problems
}

/// Google 两档 `compatibility.craggemini_usage_passthrough_presets`（独立于 Anthropic
/// `usage_passthrough_presets`）：只允许 `official_full` / `zero` 键，值为布尔或缺省。
pub const CRAGGEMINI_USAGE_PASSTHROUGH_PRESETS: [&str; 2] = ["official_full", "zero"];

fn craggemini_usage_passthrough(c: &Obj) -> Vec<String> {
    const FIELD: &str = "craggemini_usage_passthrough_presets";
    let m = c.get(FIELD);
    if m.is_none() {
        return Vec::new();
    }
    let Some(map) = plain_object(m) else {
        return vec![format!("{FIELD} 必须是对象")];
    };
    let mut p = Vec::new();
    for k in keys(map) {
        if !CRAGGEMINI_USAGE_PASSTHROUGH_PRESETS.contains(&k.as_str()) {
            p.push(format!(
                "{FIELD}.{k} 不是已知方案（{}）",
                CRAGGEMINI_USAGE_PASSTHROUGH_PRESETS.join(" / ")
            ));
        } else if !is_bool(map.get(&k)) {
            p.push(format!("{FIELD}.{k} 必须是布尔"));
        }
    }
    p
}

/// panel-api.mjs:568 `validatePersonaRoutingPatch(body)`.
pub fn persona(body: &Value) -> Vec<String> {
    let compat =
        canonical_persona_compat(prop(Some(body), "compatibility").unwrap_or(&Value::Null));
    let Some(c) = plain_object(Some(&compat)) else {
        return Vec::new();
    };
    let mut p: Vec<String> = Vec::new();
    for (k, list) in [
        ("persona_preset", &PERSONA_PRESETS[..]),
        ("crag_persona_preset", &PERSONA_PRESETS[..]),
    ] {
        if let Some(raw) = present(c.get(k)) {
            if !list.contains(&raw.as_str()) {
                p.push(format!("{k} 必须是 {}，收到 {raw}", list.join(" / ")));
            }
        }
    }
    if let Some(raw) = present(c.get("craggemini_persona_preset")) {
        if raw != "official_full" && raw != "zero" {
            p.push(format!(
                "craggemini_persona_preset 必须是 official_full / zero，收到 {raw}"
            ));
        }
    }
    let sp = c.get("craggemini_system_prompt");
    if !is_nullish(sp) {
        match sp {
            Some(Value::String(s)) if utf16_len(s) > 32_768 => {
                p.push("craggemini_system_prompt 超过 32768 字符".into())
            }
            Some(Value::String(_)) => {}
            _ => p.push("craggemini_system_prompt 必须是字符串".into()),
        }
    }
    if let Some(raw) = present(c.get("craggemini_prompt_normalization")) {
        if !["auto", "strict", "off"].contains(&raw.as_str()) {
            p.push(format!(
                "craggemini_prompt_normalization 必须是 auto / strict / off，收到 {raw}"
            ));
        }
    }
    p.extend(craggemini_inbound(&compat));
    if let Some(raw) = present(c.get("overlay_preset")) {
        if !OVERLAY_PRESETS.contains(&raw.as_str()) {
            p.push(format!(
                "overlay_preset 必须是 {}，收到 {raw}",
                OVERLAY_PRESETS.join(" / ")
            ));
        }
    }
    let hides = c.get("persona_hides");
    if !is_nullish(hides)
        && !matches!(hides, Some(Value::String(s)) if s.is_empty())
        && !is_bool(hides)
    {
        let raw = lower(trim(&to_js_string(hides)));
        if !["true", "1", "on", "false", "0", "off"].contains(&raw.as_str()) {
            p.push("persona_hides 必须是布尔".into());
        }
    }
    if !is_nullish(c.get("persona_standing"))
        && utf16_len(&to_js_string(c.get("persona_standing"))) > 800
    {
        p.push("persona_standing 超过 800 字符".into());
    }
    let ag = c.get("agent_standing");
    if !is_nullish(ag) {
        match ag {
            Some(Value::String(s)) if utf16_len(s) > 2000 => {
                p.push("agent_standing 超过 2000 字符".into())
            }
            Some(Value::String(_)) => {}
            _ => p.push("agent_standing 必须是字符串".into()),
        }
    }
    for field in PRESET_FLAG_FIELDS {
        let m = c.get(field);
        if is_nullish(m) {
            continue;
        }
        let Some(map) = plain_object(m) else {
            p.push(format!("{field} 必须是对象"));
            continue;
        };
        for k in keys(map) {
            if !PERSONA_PRESETS.contains(&k.as_str()) {
                p.push(format!(
                    "{field}.{k} 不是已知方案（{}）",
                    PERSONA_PRESETS.join(" / ")
                ));
            } else if !is_bool(map.get(&k)) {
                p.push(format!("{field}.{k} 必须是布尔"));
            }
        }
    }
    let bm = c.get("persona_block_presets");
    if !is_nullish(bm) {
        match plain_object(bm) {
            None => p.push("persona_block_presets 必须是对象".into()),
            Some(map) => {
                for preset in keys(map) {
                    if !PERSONA_PRESETS.contains(&preset.as_str()) {
                        p.push(format!("persona_block_presets.{preset} 不是已知方案"));
                        continue;
                    }
                    let Some(sel) = plain_object(map.get(&preset)) else {
                        p.push(format!("persona_block_presets.{preset} 必须是对象"));
                        continue;
                    };
                    for id in keys(sel) {
                        if trim(&id).is_empty() || utf16_len(&id) > 64 {
                            p.push(format!("persona_block_presets.{preset}.{id} id 非法"));
                        } else if !is_bool(sel.get(&id)) {
                            p.push(format!("persona_block_presets.{preset}.{id} 必须是布尔"));
                        }
                    }
                }
            }
        }
    }
    let ex = c.get("model_env_extra");
    if !is_nullish(ex) {
        match plain_object(ex) {
            None => p.push("model_env_extra 必须是对象".into()),
            Some(map) if map.len() > 64 => p.push("model_env_extra 最多 64 个模型".into()),
            Some(map) => {
                static ID: LazyLock<Regex> =
                    LazyLock::new(|| re(r"^(?i)[a-z0-9][a-z0-9._-]{0,127}$"));
                for id in keys(map) {
                    if !ID.is_match(&id) {
                        p.push(format!("model_env_extra.{id} 模型 id 非法"));
                    } else {
                        match map.get(&id) {
                            Some(Value::String(t)) if utf16_len(t) > 4000 => {
                                p.push(format!("model_env_extra.{id} 超过 4000 字符"))
                            }
                            Some(Value::String(_)) => {}
                            _ => p.push(format!("model_env_extra.{id} 必须是字符串")),
                        }
                    }
                }
            }
        }
    }
    let ct = c.get("cache_ttl");
    if !is_nullish(ct) && !["5m", "1h"].contains(&trim(&to_js_string(ct))) {
        p.push(format!("cache_ttl 必须是 5m / 1h，收到 {}", tpl(ct)));
    }
    let ce = c.get("cc_entrypoint");
    if !is_nullish(ce)
        && !matches!(ce, Some(Value::String(s)) if s.is_empty())
        && !["sdk-cli", "cli"].contains(&trim(&to_js_string(ce)))
    {
        p.push(format!(
            "cc_entrypoint 必须是 sdk-cli / cli，收到 {}",
            tpl(ce)
        ));
    }
    let bool_field = |p: &mut Vec<String>, k: &str| {
        let v = c.get(k);
        if !is_nullish(v) && !is_bool(v) {
            p.push(format!("{k} 必须是布尔"));
        }
    };
    bool_field(&mut p, "claude_code_only");
    let pol = c.get("claude_client_policy");
    if !is_nullish(pol)
        && !matches!(pol, Some(Value::String(s)) if ["off", "claude_code", "claude_code_or_omp"].contains(&s.as_str()))
    {
        p.push("claude_client_policy 必须是 off / claude_code / claude_code_or_omp".into());
    }
    bool_field(&mut p, "claude_require_trusted_relay");
    bool_field(&mut p, "count_tokens");
    let ct_mode = c.get("count_tokens_mode");
    if !is_nullish(ct_mode) && !matches!(ct_mode, Some(Value::String(_))) {
        p.push("count_tokens_mode 必须是字符串".into());
    }
    let bc = c.get("blocked_clients");
    if !is_nullish(bc) {
        match plain_object(bc) {
            None => p.push("blocked_clients 必须是对象".into()),
            Some(map) => {
                for id in keys(map) {
                    if BLOCKABLE_CLIENTS.contains(&id.as_str()) && !is_bool(map.get(&id)) {
                        p.push(format!("blocked_clients.{id} 必须是布尔"));
                    }
                }
            }
        }
    }
    let cvg = c.get("client_version_gate");
    if !is_nullish(cvg) {
        p.extend(vm2_admission::validate_client_version_gate_config(cvg));
    }
    bool_field(&mut p, "official_cc_passthrough");
    bool_field(&mut p, "crag_strict_passthrough");
    bool_field(&mut p, "preserve_pruned_tool_results");
    bool_field(&mut p, "home_path_unify");
    if c.contains_key("preserve_thinking_signatures")
        && !is_bool(c.get("preserve_thinking_signatures"))
    {
        p.push("preserve_thinking_signatures 必须是布尔".into());
    }
    if c.contains_key("preserve_thinking_signatures_on_switch")
        && !is_bool(c.get("preserve_thinking_signatures_on_switch"))
    {
        p.push("preserve_thinking_signatures_on_switch 必须是布尔".into());
    }
    if c.contains_key("tool_result_prune_cache_mib")
        && !is_nullish(c.get("tool_result_prune_cache_mib"))
    {
        let v = c.get("tool_result_prune_cache_mib");
        let ok = matches!(v, Some(Value::Number(n)) if n.as_f64().is_some_and(|x| [16.0, 32.0, 64.0, 128.0].contains(&x)));
        if !ok {
            p.push(format!(
                "tool_result_prune_cache_mib 必须是 16 / 32 / 64 / 128，收到 {}",
                tpl(v)
            ));
        }
    }
    bool_field(&mut p, "cli_node_preserve_zero_role_system");
    if c.contains_key("cch_enabled") && !is_bool(c.get("cch_enabled")) {
        p.push("cch_enabled 必须是布尔".into());
    }
    if c.contains_key("auto_compact_window") && !is_nullish(c.get("auto_compact_window")) {
        let n = to_number(c.get("auto_compact_window"));
        if !(n.is_finite() && n.trunc() == n && (100_000.0..=1_000_000.0).contains(&n)) {
            p.push("auto_compact_window 必须是 100000–1000000 的整数".into());
        }
    }
    let td = c.get("thinking_display");
    if !is_nullish(td)
        && !matches!(td, Some(Value::String(s)) if s.is_empty())
        && !["summarized", "passthrough"].contains(&lower(trim(&to_js_string(td))).as_str())
    {
        p.push(format!(
            "thinking_display 必须是 summarized / passthrough，收到 {}",
            tpl(td)
        ));
    }
    let bp = c.get("cache_breakpoints");
    if !is_nullish(bp) {
        match plain_object(bp) {
            None => p.push("cache_breakpoints 必须是对象".into()),
            Some(b) => {
                for flag in ["enabled", "preserve_client", "system_tail", "tools_tail"] {
                    let v = b.get(flag);
                    if !is_nullish(v) && !is_bool(v) {
                        p.push(format!("cache_breakpoints.{flag} 必须是布尔"));
                    }
                }
                let m = b.get("messages");
                if !is_nullish(m)
                    && !["off", "fill", "rewrite", "tail", "cli-hop"]
                        .contains(&trim(&to_js_string(m)))
                {
                    p.push(format!(
                        "cache_breakpoints.messages 必须是 off / fill / rewrite / tail / cli-hop，收到 {}",
                        tpl(m)
                    ));
                }
            }
        }
    }
    if let Some(k) = present(c.get("zero_billing_key")) {
        let raw = to_js_string(c.get("zero_billing_key"));
        let t = trim(&raw);
        let ok = Regex::new(r"^[A-Za-z0-9_-]{1,64}$")
            .ok()
            .is_some_and(|r| r.is_match(t))
            && !RESERVED_BILLING_KEYS.contains(&t.to_ascii_lowercase().as_str());
        let _ = k;
        if !ok {
            p.push(
                "zero_billing_key 必须是 1-64 位字母/数字/下划线/连字符且不能覆盖官方计费保留字段"
                    .into(),
            );
        }
    }
    if present(c.get("zero_billing_format")).is_some() {
        let f = lower(trim(&to_js_string(c.get("zero_billing_format"))));
        if f != "angle" && f != "bare" {
            p.push(format!(
                "zero_billing_format 必须是 angle / bare，收到 {}",
                tpl(c.get("zero_billing_format"))
            ));
        }
    }
    if present(c.get("zero_billing_value")).is_some() {
        match c.get("zero_billing_value") {
            Some(Value::String(v)) => {
                let cleaned: String = v
                    .chars()
                    .filter(|ch| !((*ch as u32) < 0x20 || *ch == '\u{7f}' || *ch == ';'))
                    .collect();
                let cleaned = trim(&cleaned).to_owned();
                let unwrapped = if utf16_len(&cleaned) >= 2
                    && cleaned.starts_with('<')
                    && cleaned.ends_with('>')
                {
                    trim(&cleaned[1..cleaned.len() - 1]).to_owned()
                } else {
                    cleaned
                };
                if unwrapped.is_empty() || utf16_len(&unwrapped) > 512 {
                    p.push("zero_billing_value 非法或超过 512 字符".into());
                }
            }
            _ => p.push("zero_billing_value 必须是字符串".into()),
        }
    }
    for (field, overlay) in [("persona_templates", false), ("overlay_templates", true)] {
        let t = c.get(field);
        if is_nullish(t) {
            continue;
        }
        let Some(map) = plain_object(t) else {
            p.push(format!("{field} 必须是对象"));
            continue;
        };
        let presets: &[&str] = if overlay {
            &OVERLAY_PRESETS
        } else {
            &PERSONA_PRESETS
        };
        for key in keys(map) {
            if !presets.contains(&key.as_str()) {
                p.push(format!(
                    "{field}.{key} 不是已知方案（{}）",
                    presets.join(" / ")
                ));
                continue;
            }
            for problem in persona_template(map.get(&key).unwrap_or(&Value::Null), overlay) {
                p.push(format!("{field}.{key}：{problem}"));
            }
        }
    }
    p
}

/// slot-engine.mjs:871 `validateInferenceRoutingPatch`.
pub fn inference(body: &Value) -> Vec<String> {
    let inf = prop(Some(body), "inference");
    if is_nullish(inf) || !is_objlike(Some(body)) {
        return Vec::new();
    }
    let Some(i) = plain_object(inf) else {
        return vec!["inference 必须是对象".into()];
    };
    let mut e = Vec::new();
    let lower_trim = |v: Js<'_>| lower(trim(&to_js_string(v)));
    if i.contains_key("engine") {
        let v = i.get("engine");
        if !is_nullish(v) {
            let raw = lower_trim(v);
            let ok = [
                "",
                "inherit",
                "global",
                "default",
                "rust",
                "kernel",
                "kin-kernel",
            ]
            .contains(&raw.as_str());
            if !ok {
                e.push("inference_engine must be rust or empty".into());
            } else if ["", "inherit", "global", "default"].contains(&raw.as_str()) {
                e.push("inference.engine 必须是 rust".into());
            }
        } else {
            e.push("inference.engine 必须是 rust".into());
        }
    }
    for k in ["strict", "eager_start", "tcp_nodelay"] {
        if i.contains_key(k) && !is_bool(i.get(k)) {
            e.push(format!("inference.{k} 必须是布尔值"));
        }
    }
    if i.contains_key("session_slots") {
        let n = to_number(i.get("session_slots"));
        if !(n.is_finite() && n.trunc() == n && (1.0..=20.0).contains(&n)) {
            e.push("inference.session_slots 必须是 1–20 的整数".into());
        }
    }
    if i.contains_key("prewarm_enabled") && !is_bool(i.get("prewarm_enabled")) {
        e.push("inference.prewarm_enabled 必须是布尔值".into());
    }
    if i.contains_key("session_idle_ttl_seconds")
        && !matches!(int_of(i.get("session_idle_ttl_seconds")), Some(n) if (1.0..=86_400.0).contains(&n))
    {
        e.push("inference.session_idle_ttl_seconds 必须是 1–86400 的整数".into());
    }
    if i.contains_key("health_ttl_ms") {
        let n = to_number(i.get("health_ttl_ms"));
        if !n.is_finite() || n < 0.0 {
            e.push("inference.health_ttl_ms 必须是 >= 0 的数字".into());
        }
    }
    let empty = |v: Js<'_>| is_nullish(v) || matches!(v, Some(Value::String(s)) if s.is_empty());
    // `parse*Patch` returns `{ ok: true, value: '' }` for null / '' / the inherit words, and the
    // validator then rejects the empty value too.
    let str_of = |v: Js<'_>| {
        if is_nullish(v) {
            String::new()
        } else {
            lower_trim(v)
        }
    };
    if i.contains_key("dataplane") {
        let raw = str_of(i.get("dataplane")).replace('_', "-");
        let known = [
            "wrap",
            "cli-node",
            "native-messages",
            "nativemessages",
            "cc",
            "cc-node",
            "crag",
            "official-cli",
            "official-cc",
            "claude-code",
        ];
        if !known.contains(&raw.as_str()) {
            e.push("inference.dataplane 必须是 wrap、cc 或 crag".into());
        }
    }
    if i.contains_key("crag_kernel_version") {
        let raw = str_of(i.get("crag_kernel_version")).replace('_', "-");
        let blank = ["", "inherit", "global", "default", "auto"].contains(&raw.as_str());
        let known = ["v2", "crag-v2"].contains(&raw.as_str());
        if blank {
            e.push("inference.crag_kernel_version 必须是 v2".into());
        } else if !known {
            e.push("crag_kernel_version must be v2".into());
        }
    }
    if i.contains_key("shm_profile") {
        let raw = str_of(i.get("shm_profile")).replace('-', "_");
        let blank = ["", "inherit", "global", "default", "auto"].contains(&raw.as_str());
        let known = [
            "co_located_256m",
            "co_located",
            "native_multisession",
            "multisession",
        ]
        .contains(&raw.as_str());
        if blank {
            e.push("inference.shm_profile 必须是 co_located_256m 或 native_multisession".into());
        } else if !known {
            e.push("shm_profile must be co_located_256m or native_multisession".into());
        }
    }
    if i.contains_key("mode_b_builder_profile") {
        let v = i.get("mode_b_builder_profile");
        if !empty(v) {
            let ok = matches!(v, Some(Value::String(s)) if {
                let r = lower(trim(s));
                r.is_empty() || ["auto", "eco", "balanced", "performance"].contains(&r.as_str())
            });
            if !ok {
                e.push(
                    "inference.mode_b_builder_profile 必须是 auto、eco、balanced 或 performance"
                        .into(),
                );
            }
        }
    }
    if i.contains_key("mode_b_max_builders") {
        let v = i.get("mode_b_max_builders");
        if !empty(v) && !matches!(int_of(v), Some(n) if (1.0..=20.0).contains(&n)) {
            e.push("inference.mode_b_max_builders 必须是 null 或 1–20 的整数".into());
        }
    }
    e
}

/// native-telemetry.mjs:41 `validateTelemetryRoutingPatch`.
pub fn telemetry(body: &Value) -> Vec<String> {
    let t = prop(Some(body), "telemetry");
    if is_nullish(t) || !is_objlike(Some(body)) {
        return Vec::new();
    }
    let Some(o) = plain_object(t) else {
        return vec!["telemetry 必须是对象".into()];
    };
    let mut p = Vec::new();
    if o.contains_key("audit_retention_days")
        && !matches!(o.get("audit_retention_days"), Some(Value::Number(n)) if n.as_f64().is_some_and(|x| [1.0, 7.0, 30.0].contains(&x)))
    {
        p.push("telemetry.audit_retention_days 必须是 1、7 或 30".into());
    }
    if o.contains_key("default_enabled") && !is_bool(o.get("default_enabled")) {
        p.push("telemetry.default_enabled 必须是布尔值".into());
    }
    if o.contains_key("disable_nonessential_traffic")
        && !is_bool(o.get("disable_nonessential_traffic"))
    {
        p.push("telemetry.disable_nonessential_traffic 必须是布尔值".into());
    }
    if o.contains_key("upload_interval_seconds") {
        let ok = matches!(int_of(o.get("upload_interval_seconds")), Some(n) if n % 60.0 == 0.0 && (60.0..=86_400.0).contains(&n));
        if !ok {
            p.push("telemetry.upload_interval_seconds 必须是 60–86400 之间、60 的整数倍".into());
        }
    }
    p
}
