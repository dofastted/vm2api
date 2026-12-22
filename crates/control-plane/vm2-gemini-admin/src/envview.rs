//! `environmentView(value, opts)` (routes.mjs:1201-1700) and the proxy resolution it uses
//! (`proxyRecordFor` / `proxyFor` / `inventoryProxyUrl`, :1726-1888).

use crate::collab::{EnvCatalog, ProfileSanitizer, ProxyPoolView, SchedulerView};
use crate::error::PanelError;
use crate::inventory::normalize_owner_id;
use crate::jsv::{self, date_parse, num_or0, number, safe_int, to_js_string, trim, truthy};
use crate::panel::valid_id;
use crate::prefs::{
    normalize_subscription_account_key, resolve_effective_subscription_expiry,
    resolve_effective_telemetry, safe_google_appeal_url, safe_google_validation_url,
    summarize_auto_stop,
};
use crate::view::{
    account_view, confirmed_check_ban_reason, crag_license_view, gemini_email_of, items,
    last_inference_view, model_name, text,
};
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use std::sync::LazyLock;

pub const STATES: &[&str] = &[
    "unverified",
    "authorizing",
    "authorized",
    "reauth_required",
    "disabled",
];
pub const MAX_CONCURRENCY: i64 = 64;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collab::ModelProjection;
    use serde_json::json;

    struct ViewDefaults;

    impl EnvCatalog for ViewDefaults {
        fn project_models(&self, _: &Value) -> ModelProjection {
            ModelProjection::default()
        }

        fn quota_status(&self, _: Option<&Value>, _: &[String], _: i64) -> Value {
            Value::Null
        }
    }

    impl ProfileSanitizer for ViewDefaults {
        fn sanitize(&self, _: &Value) -> Option<Value> {
            None
        }
    }

    #[test]
    fn lifetime_usage_prefers_current_lifecycle_then_archive_then_retained_logs() {
        let env = json!({"id": "env-01", "proxy_id": "proxy-01", "auth_state": "authorized"});
        let archive = [
            (
                "env-01".into(),
                json!({"total_cost": 4, "total_tokens": 40}),
            ),
            (
                "gemini:slot:env-01".into(),
                json!({"total_cost": 8, "total_tokens": 80}),
            ),
            (
                "gemini:credential".into(),
                json!({"total_cost": 16, "total_tokens": 160}),
            ),
        ];
        let retained = json!({"total_cost": 2, "total_tokens": 20, "requests": 7});
        let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, 0);
        opts.lifetime_accounts = Some(&archive);
        opts.usage = retained.clone();
        for (lifecycle, expected) in [
            (
                json!({"credential_key": "gemini:credential", "total_cost": 3, "total_tokens": 30, "requests": 5}),
                json!({"cost": 3, "tokens": 30, "requests": 5}),
            ),
            (
                json!({"credential_key": "gemini:credential"}),
                json!({"cost": 28, "tokens": 280, "requests": 7}),
            ),
            (
                json!({"credential_key": "gemini:slot:env-01"}),
                json!({"cost": 12, "tokens": 120, "requests": 7}),
            ),
            (
                Value::Null,
                json!({"cost": 12, "tokens": 120, "requests": 7}),
            ),
        ] {
            opts.credential_lifecycle = Some(lifecycle);
            assert_eq!(
                environment_view(&env, &opts).unwrap()["lifetime_usage"],
                expected
            );
        }
        opts.lifetime_accounts = None;
        opts.credential_lifecycle = Some(json!({}));
        assert_eq!(
            environment_view(&env, &opts).unwrap()["lifetime_usage"],
            json!({"cost": 2, "tokens": 20, "requests": 7})
        );
        opts.usage = Value::Null;
        assert_eq!(
            environment_view(&env, &opts).unwrap()["lifetime_usage"],
            json!({"cost": 0, "tokens": 0, "requests": 0})
        );
        opts.credential_lifecycle = None;
        assert!(
            environment_view(&env, &opts)
                .unwrap()
                .get("lifetime_usage")
                .is_none()
        );
    }

    #[test]
    fn effective_max_concurrency_uses_live_node_and_feeds_saturation() {
        let oauth_env = json!({
            "id": "gemini-oauth-1",
            "proxy_id": "proxy-01",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models_discovered": true,
            "models": ["gemini-4-neon"]
        });
        let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, 1_000_000);
        opts.inflight = Some(json!(1));
        opts.live_node = json!({
            "effective_max_concurrency": 20,
            "max_concurrency": 20,
            "in_flight": 1,
            "restrict_reasons": [],
            "source": "rust-live"
        });
        let oauth_view = environment_view(&oauth_env, &opts).unwrap();
        assert_eq!(oauth_view["effective_max_concurrency"], json!(20));
        assert!(oauth_view.get("max_concurrency").is_none());
        assert_eq!(oauth_view["inflight"], json!(1));
        assert_eq!(oauth_view["restricted"], json!(false));

        let clamped_env = json!({
            "id": "gemini-oauth-2",
            "proxy_id": "proxy-01",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "max_concurrency": 20,
            "models_discovered": true,
            "models": ["gemini-4-neon"]
        });
        opts.inflight = Some(json!(4));
        opts.live_node = json!({
            "effective_max_concurrency": 4,
            "max_concurrency": 20,
            "in_flight": 4,
            "restrict_reasons": ["seats_full"],
            "source": "rust-live"
        });
        let clamped_view = environment_view(&clamped_env, &opts).unwrap();
        assert_eq!(clamped_view["max_concurrency"], json!(20));
        assert_eq!(clamped_view["effective_max_concurrency"], json!(4));
        assert_eq!(clamped_view["restricted"], json!(true));
        assert_eq!(
            clamped_view["restrict_reasons"],
            json!(["concurrency_full"])
        );

        opts.inflight = None;
        opts.live_node = Value::Null;
        let fallback_view = environment_view(&clamped_env, &opts).unwrap();
        assert_eq!(fallback_view["effective_max_concurrency"], json!(20));

        let bare_view = environment_view(&oauth_env, &opts).unwrap();
        assert!(bare_view.get("effective_max_concurrency").is_none());
    }

    #[test]
    fn live_unschedulable_verification_lock_propagates_url_and_overrides_stale_eligible() {
        let verify_url = "https://accounts.google.com/signin/continue?sarp=1&scc=1&continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini&plt=AKgnsbt7_xyz-123";
        let env = json!({
            "id": "gemini-verify-live",
            "proxy_id": "proxy-01",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models_discovered": true,
            "models": ["gemini-4-neon"],
            "account": {
                "state": "ok",
                "eligibility": "eligible",
                "checked_at": "2026-12-17T01:00:00.000Z"
            },
            "last_inference": {
                "state": "completed",
                "finished_at": "2026-12-17T02:00:00.000Z"
            }
        });
        let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, 1_765_944_000_000);
        opts.live_unschedulable = json!({
            "reason": "verification_required",
            "permanent": false,
            "upstream_reason": "VALIDATION_REQUIRED",
            "validation_url": verify_url,
            "at": 1_765_943_000_000_i64
        });
        let view = environment_view(&env, &opts).unwrap();
        assert_eq!(
            view["google_account_status"],
            json!("verification_required")
        );
        assert_eq!(view["validation_url"], json!(verify_url));
        assert_eq!(view["unschedulable"]["validation_url"], json!(verify_url));
        assert!(view["unschedulable"].get("permanent").is_none());
        assert_eq!(
            view["account"]["eligibility"],
            json!("verification_required")
        );
        assert_eq!(view["account"]["validation_url"], json!(verify_url));
    }

    #[test]
    fn gemini_envview_auto_schedule_level_reads_live_weight_tier_and_falls_back_to_weekly_reset() {
        let now: i64 = 1_800_000_000_000;
        let iso = |delta_ms: f64| -> String { crate::jsv::iso(now as f64 + delta_ms).unwrap() };
        let env = json!({
            "id": "gemini-auto-1",
            "proxy_id": "proxy-01",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models_discovered": true,
            "models": ["gemini-3-flash"],
            "account": {
                "state": "ok",
                "quota_groups": [{
                    "name": "gemini",
                    "windows": [
                        { "id": "gemini-5h", "period": "5h", "remaining_fraction": 0.9, "reset_at": iso(2.0 * 3_600_000.0) },
                        { "id": "gemini-weekly", "period": "weekly", "remaining_fraction": 0.5, "reset_at": iso(3.2 * 86_400_000.0) }
                    ]
                }]
            }
        });
        let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, now);
        opts.slot_pref = Some(json!({ "schedule_level": 5, "schedule_level_mode": "auto" }));
        opts.live_node = json!({
            "weight_tier": 6,
            "session_queue_depth": 2,
            "recent_rpm": 14,
            "active_sessions": 3,
            "model_cooldowns": [{ "model_scope": "model:gemini-3-pro", "reason": "rate_limit_429", "cooldown_until_ms": now + 60_000, "cooldown_left_ms": 60_000 }],
            "source": "rust-live"
        });
        let live_view = environment_view(&env, &opts).unwrap();
        // Fresh weekly reset (3.2d -> P4) takes precedence over stale live_node weight_tier (6).
        assert_eq!(live_view["schedule_level"], json!(4));
        assert_eq!(live_view["schedule_level_mode"], json!("auto"));
        assert_eq!(live_view["queue_depth"], json!(2));
        assert_eq!(live_view["rpm"], json!(14));
        assert_eq!(live_view["active_sessions"], json!(3));
        assert_eq!(live_view["model_cooldowns"].as_array().unwrap().len(), 1);

        // When env lacks quota reset timestamps, fall back to live_node.weight_tier (6).
        let env_no_quota = json!({
            "id": "gemini-auto-noquota",
            "proxy_id": "proxy-01",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models_discovered": true,
            "models": ["gemini-3-flash"],
            "account": { "state": "ok" }
        });
        let live_fallback_view = environment_view(&env_no_quota, &opts).unwrap();
        assert_eq!(live_fallback_view["schedule_level"], json!(6));
        assert_eq!(live_fallback_view["schedule_level_mode"], json!("auto"));

        // Without live_node, fallback computes weekly auto tier: 3.2d -> full_days = 3 -> P4.
        opts.live_node = Value::Null;
        let fallback_view = environment_view(&env, &opts).unwrap();
        assert_eq!(fallback_view["schedule_level"], json!(4));
        assert_eq!(fallback_view["schedule_level_mode"], json!("auto"));

        // Raw manual pref (schedule_level without schedule_level_mode) is respected as manual.
        opts.slot_pref = Some(json!({ "schedule_level": 8 }));
        let raw_manual_view = environment_view(&env, &opts).unwrap();
        assert_eq!(raw_manual_view["schedule_level"], json!(8));
        assert_eq!(raw_manual_view["schedule_level_mode"], json!("manual"));

        // Manual override stays manual regardless of live_node.
        opts.slot_pref = Some(json!({ "schedule_level": 9, "schedule_level_mode": "manual" }));
        opts.live_node = json!({ "weight_tier": 2 });
        let manual_view = environment_view(&env, &opts).unwrap();
        assert_eq!(manual_view["schedule_level"], json!(9));
        assert_eq!(manual_view["schedule_level_mode"], json!("manual"));
    }
}

static CAPABILITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9_]{1,40}$").expect("capability regex"));
static LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$").expect("label regex"));
static SPECIAL_V4: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:127\.|169\.254\.|22[4-9]\.|23[0-9]\.|0\.0\.0\.0$|255\.255\.255\.255$)")
        .expect("v4 regex")
});

/// `parseConcurrency(value)`.
pub fn parse_concurrency(v: Option<&Value>) -> Option<i64> {
    safe_int(v).filter(|n| (1..=MAX_CONCURRENCY).contains(n))
}

/// `resolveEffectiveMaxConcurrency(value, liveNode)` (`routes.mjs:1239-1245`).
pub fn resolve_effective_max_concurrency(value: &Value, live_node: &Value) -> Option<i64> {
    let configured = parse_concurrency(value.get("max_concurrency"));
    let live_max = safe_int(f(live_node, "effective_max_concurrency"))
        .filter(|n| *n > 0)
        .or_else(|| safe_int(f(live_node, "max_concurrency")).filter(|n| *n > 0));
    live_max.or(configured)
}

/// `attributeGeminiSaturation(reasons, { inflight, maxConcurrency })`
/// (`src/lib/pool/saturation.mjs:66-75`, #4167).
///
/// Gemini environments have no seat book: concurrency saturation is reported as
/// `concurrency_full`, replacing any kernel `seats_full` so the two never appear side by side.
/// Post-split snapshots already carry `concurrency_full` from the scheduler, so the
/// append below is skipped to keep the list idempotent (never two identical codes).
pub fn attribute_gemini_saturation(
    reasons: Option<&Value>,
    inflight: Option<i64>,
    max_concurrency: Option<i64>,
) -> Vec<String> {
    let mut list: Vec<String> = reasons
        .and_then(Value::as_array)
        .map(|a| a.iter().map(to_js_string).collect())
        .unwrap_or_default();
    let (Some(now), Some(cap)) = (inflight, max_concurrency) else {
        return list;
    };
    if now < 0 || cap <= 0 || now < cap {
        return list;
    }
    if list.iter().any(|r| r == "concurrency_full") {
        // Already named by the split-aware scheduler; nothing to rewrite or append.
        return list;
    }
    if let Some(pos) = list.iter().position(|r| r == "seats_full") {
        list[pos] = "concurrency_full".to_owned();
    } else {
        list.push("concurrency_full".to_owned());
    }
    list
}

/// `net.isIP(s)`: 4, 6 or 0 (dotted-decimal IPv4 only, like Node).
fn is_ip(s: &str) -> u8 {
    match s.parse::<IpAddr>() {
        Ok(IpAddr::V4(_)) => 4,
        Ok(IpAddr::V6(_)) => 6,
        Err(_) => {
            // Node accepts IPv6 with a zone id (`fe80::1%eth0`).
            match s.split_once('%') {
                Some((a, z)) if !z.is_empty() && a.parse::<std::net::Ipv6Addr>().is_ok() => 6,
                _ => 0,
            }
        }
    }
}

/// `isAllowedProxyHost(hostname)`.
pub fn is_allowed_proxy_host(host: &str) -> bool {
    if host.is_empty() || jsv::len16(host) > 253 {
        return false;
    }
    match is_ip(host) {
        4 => return !SPECIAL_V4.is_match(host),
        6 => return false,
        _ => {}
    }
    let lower = host.to_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".localdomain")
        || lower.ends_with('.')
        || lower.contains("..")
    {
        return false;
    }
    let labels: Vec<&str> = lower.split('.').collect();
    if labels
        .last()
        .is_some_and(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    labels.iter().all(|l| LABEL.is_match(l))
}

/// `proxyRecordFor(proxyPool, proxyId, ownerUserId)`.
pub fn proxy_record_for(
    pool: &dyn ProxyPoolView,
    proxy_id: &str,
    owner: Option<&str>,
) -> Option<Value> {
    if !valid_id(proxy_id) {
        return None;
    }
    let target = normalize_owner_id(owner);
    let mut proxy = pool.proxy_row(target.as_deref(), proxy_id);
    if proxy.is_none() && target.is_some() {
        proxy = pool.proxy_row(None, proxy_id);
    }
    proxy
}

fn owner_of(v: Option<&Value>) -> Option<String> {
    match v {
        Some(x) if truthy(x) => normalize_owner_id(Some(&to_js_string(x))),
        _ => None,
    }
}

/// `geminiLoopbackProxyHost()` (`KIN_GEMINI_LOOPBACK_PROXY_HOST`).
pub fn loopback_proxy_host() -> String {
    let v = std::env::var("KIN_GEMINI_LOOPBACK_PROXY_HOST").unwrap_or_default();
    let v = trim(&v).to_lowercase();
    if !v.is_empty() && is_allowed_proxy_host(&v) && is_ip(&v) == 0 {
        v
    } else {
        String::new()
    }
}

/// `rewriteGeminiLoopbackProxyUrl(rawUrl, relayHost)`.
pub fn rewrite_loopback_proxy_url(raw: &str, relay: &str) -> String {
    if relay.is_empty() {
        return raw.to_owned();
    }
    let Ok(mut u) = url::Url::parse(raw) else {
        return raw.to_owned();
    };
    if !matches!(u.host_str(), Some("127.0.0.1" | "localhost")) {
        return raw.to_owned();
    }
    if u.set_host(Some(relay)).is_err() {
        return raw.to_owned();
    }
    u.to_string()
}

fn proxy_unavailable() -> PanelError {
    PanelError::host("gemini_proxy_unavailable", 409)
}

/// Options of `proxyFor`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProxyForOpts<'a> {
    pub allow_unhealthy: bool,
    pub for_binding: bool,
    pub owner: Option<&'a str>,
}

/// `proxyFor(proxyPool, proxyId, opts)`: the proxy URL handed to the host, or
/// `gemini_proxy_unavailable` (409).
pub fn proxy_for(
    pool: Option<&dyn ProxyPoolView>,
    proxy_id: &str,
    opts: ProxyForOpts<'_>,
) -> Result<String, PanelError> {
    if !valid_id(proxy_id) {
        return Err(proxy_unavailable());
    }
    let Some(pool) = pool else {
        return Err(proxy_unavailable());
    };
    let target = normalize_owner_id(opts.owner);
    let proxy = proxy_record_for(pool, proxy_id, target.as_deref());
    let p_owner = owner_of(proxy.as_ref().and_then(|p| p.get("owner_user_id")));
    let owner_allowed = match &target {
        Some(t) => p_owner.is_none() || p_owner.as_ref() == Some(t),
        None => p_owner.is_none(),
    };
    let Some(proxy) = proxy else {
        return Err(proxy_unavailable());
    };
    let status = proxy.get("status").and_then(Value::as_str);
    if !proxy.get("enabled").is_some_and(truthy)
        || (!opts.allow_unhealthy && status == Some("dead"))
        || (opts.for_binding && status == Some("fail"))
        || !owner_allowed
        || proxy.get("blocked_reason").is_some_and(truthy)
    {
        return Err(proxy_unavailable());
    }
    let raw = pool
        .with_auth(proxy_id)
        .and_then(|w| w.get("url").and_then(Value::as_str).map(str::to_owned))
        .ok_or_else(proxy_unavailable)?;
    let raw = if p_owner.is_some() {
        raw
    } else {
        rewrite_loopback_proxy_url(&raw, &loopback_proxy_host())
    };
    let u = url::Url::parse(&raw).map_err(|_| proxy_unavailable())?;
    let scheme = u.scheme();
    let is_socks = scheme == "socks5" || scheme == "socks5h";
    let is_http = scheme == "http";
    let host = u.host_str().unwrap_or("");
    let port = match u.port() {
        Some(p) => p.to_string(),
        None if is_http => "80".to_owned(),
        None => String::new(),
    };
    let path_ok = matches!(u.path(), "" | "/");
    if (is_socks || is_http)
        && is_allowed_proxy_host(host)
        && !port.is_empty()
        && path_ok
        && u.fragment().is_none_or(str::is_empty)
        && u.query().is_none_or(str::is_empty)
    {
        if is_http {
            let auth = if !u.username().is_empty() || u.password().is_some_and(|p| !p.is_empty()) {
                match u.password().filter(|p| !p.is_empty()) {
                    Some(p) => format!("{}:{p}@", u.username()),
                    None => format!("{}@", u.username()),
                }
            } else {
                String::new()
            };
            return Ok(format!("http://{auth}{host}:{port}"));
        }
        let href = u.to_string();
        return Ok(match href.strip_prefix("socks5:") {
            Some(rest) => format!("socks5h:{rest}"),
            None => href,
        });
    }
    Err(proxy_unavailable())
}

/// `proxyEgressOptionsFor(pool, proxyId, { ownerUserId })` (routes.mjs:1761-1800); the panel and
/// the scheduler's `resolveProxyEgressOptions` share it. `dns_upstream` is
/// `configuredDnsUpstream()`.
pub fn proxy_egress_options_for(
    pool: &dyn ProxyPoolView,
    proxy_id: &str,
    owner: Option<&str>,
    dns_upstream: Option<&str>,
) -> Option<Value> {
    if !valid_id(proxy_id) {
        return None;
    }
    let target = normalize_owner_id(owner);
    let proxy = proxy_record_for(pool, proxy_id, target.as_deref())?;
    let p_owner = owner_of(proxy.get("owner_user_id"));
    let allowed = match &target {
        Some(t) => p_owner.is_none() || p_owner.as_ref() == Some(t),
        None => p_owner.is_none(),
    };
    if !allowed {
        return None;
    }
    let with_auth = pool.with_auth(proxy_id);
    let mut m = Map::new();
    let df =
        |v: Option<&Value>| v.and_then(|x| x.get("domain_forward")) == Some(&Value::Bool(true));
    if df(Some(&proxy)) || df(with_auth.as_ref()) {
        m.insert("domain_forward".into(), Value::Bool(true));
    }
    let dns_src = match &with_auth {
        Some(w) if w.get("dns_disable_svcb_https").is_some() => w,
        _ => &proxy,
    };
    if dns_src.get("dns_disable_svcb_https") == Some(&Value::Bool(true)) {
        m.insert(
            "dns_empty_types".into(),
            Value::Array(vec![Value::from(64), Value::from(65)]),
        );
    }
    if let Some(up) = dns_upstream.filter(|s| !s.is_empty()) {
        m.insert("dns_upstream".into(), Value::from(up));
    }
    if (m.contains_key("dns_empty_types") || m.contains_key("dns_upstream"))
        && m.get("domain_forward") != Some(&Value::Bool(true))
    {
        m.insert("domain_forward".into(), Value::Bool(true));
    }
    (!m.is_empty()).then_some(Value::Object(m))
}

/// `proxyGeoOf(proxy)` (vm/proxy-pool.mjs:293).
pub fn proxy_geo_of(proxy: Option<&Value>) -> Option<Value> {
    let p = proxy?;
    let g = |k: &str| {
        p.get(k)
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(Value::Null)
    };
    if !p.get("geo_checked_at").is_some_and(truthy)
        && !p.get("geo_ip").is_some_and(truthy)
        && !p.get("geo_error").is_some_and(truthy)
    {
        return None;
    }
    let mut m = Map::new();
    for (k, src) in [
        ("ip", "geo_ip"),
        ("country", "geo_country"),
        ("country_code", "geo_country_code"),
        ("region", "geo_region"),
        ("city", "geo_city"),
        ("isp", "geo_isp"),
        ("timezone", "geo_timezone"),
        ("checked_at", "geo_checked_at"),
        ("error", "geo_error"),
    ] {
        m.insert(k.into(), g(src));
    }
    Some(Value::Object(m))
}

/// `geminiProxyIpFor(proxyPool, proxyId, { ownerUserId })` (routes.mjs:546): the proxy's known
/// geo IP (the `/infer` request IP), or `None`.
pub fn proxy_ip_for(
    pool: &dyn ProxyPoolView,
    proxy_id: &str,
    owner: Option<&str>,
) -> Option<String> {
    if !valid_id(proxy_id) {
        return None;
    }
    let proxy = proxy_record_for(pool, proxy_id, owner);
    let raw_auth = pool.with_auth(proxy_id);
    let geo = proxy
        .as_ref()
        .and_then(|p| p.get("geo"))
        .filter(|g| matches!(g, Value::Object(_) | Value::Array(_)))
        .cloned()
        .or_else(|| proxy_geo_of(proxy.as_ref()))
        .or_else(|| proxy_geo_of(raw_auth.as_ref()))?;
    if geo.get("error").is_some_and(truthy) {
        return None;
    }
    let t = trim(geo.get("ip")?.as_str()?);
    if t.is_empty() || jsv::len16(t) > 64 {
        return None;
    }
    let unwrapped = if t.starts_with('[') && t.ends_with(']') && t.len() >= 2 {
        &t[1..t.len() - 1]
    } else {
        t
    };
    unwrapped
        .parse::<IpAddr>()
        .ok()
        .map(|_| unwrapped.to_owned())
}

/// `inventoryProxyUrl(proxyPool, proxyId, ownerUserId)`.
pub fn inventory_proxy_url(
    pool: Option<&dyn ProxyPoolView>,
    proxy_id: &str,
    owner: Option<&str>,
) -> Option<String> {
    proxy_for(
        pool,
        proxy_id,
        ProxyForOpts {
            owner,
            ..ProxyForOpts::default()
        },
    )
    .ok()
}

pub fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// Everything `environmentView` takes besides the host value (`undefined` options are `None`).
pub struct EnvViewInput<'a> {
    pub id: Option<&'a str>,
    pub proxy_id: Option<&'a str>,
    pub proxy_pool: Option<&'a dyn ProxyPoolView>,
    pub with_proxy_ready: bool,
    pub billing_ready: bool,
    pub owner_user_id: Option<String>,
    /// `usage` (`geminiUsageView(...)`, `Value::Null` = none).
    pub usage: Value,
    pub inflight: Option<Value>,
    pub scheduler: Option<&'a dyn SchedulerView>,
    pub reset_priority: Option<bool>,
    pub now_ms: i64,
    pub slot_pref: Option<Value>,
    pub global_config: Option<Value>,
    pub restriction: Value,
    pub circuit: Value,
    pub live_unschedulable: Value,
    pub live_node: Value,
    /// `supplierTag`: `None` = undefined (no store), `Some(Null)` = no tag.
    pub supplier_tag: Option<Value>,
    pub slot_identity: Option<Value>,
    pub credential_lifecycle: Option<Value>,
    pub credential_aggregate: Option<Value>,
    pub credential_history: Option<Value>,
    pub lifetime_accounts: Option<&'a [(String, Value)]>,
    pub catalog: &'a dyn EnvCatalog,
    pub profiles: &'a dyn ProfileSanitizer,
}

impl<'a> EnvViewInput<'a> {
    /// `environmentView(value, {})` defaults.
    pub fn bare(
        catalog: &'a dyn EnvCatalog,
        profiles: &'a dyn ProfileSanitizer,
        now_ms: i64,
    ) -> Self {
        Self {
            id: None,
            proxy_id: None,
            proxy_pool: None,
            with_proxy_ready: false,
            billing_ready: false,
            owner_user_id: None,
            usage: Value::Null,
            inflight: None,
            scheduler: None,
            reset_priority: None,
            now_ms,
            slot_pref: None,
            global_config: None,
            restriction: Value::Null,
            circuit: Value::Null,
            live_unschedulable: Value::Null,
            live_node: Value::Null,
            supplier_tag: None,
            slot_identity: None,
            credential_lifecycle: None,
            credential_aggregate: None,
            credential_history: None,
            lifetime_accounts: None,
            catalog,
            profiles,
        }
    }
}

fn put(m: &mut Map<String, Value>, k: &str, v: impl Into<Value>) {
    m.insert(k.to_owned(), v.into());
}

/// `v?.[k]` on a JSON value that may be null.
fn f<'v>(v: &'v Value, k: &str) -> Option<&'v Value> {
    match v {
        Value::Object(m) => m.get(k),
        _ => None,
    }
}

/// `a || b` (JS truthiness) over optional values.
fn or<'v>(a: Option<&'v Value>, b: Option<&'v Value>) -> Option<&'v Value> {
    match a {
        Some(x) if truthy(x) => Some(x),
        _ => b,
    }
}

/// `a ?? b`.
fn nn<'v>(a: Option<&'v Value>, b: Option<&'v Value>) -> Option<&'v Value> {
    jsv::coalesce(a, b)
}

fn string_of(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(x) => to_js_string(x),
    }
}

/// `environmentView(value, opts)`.
pub fn environment_view(value: &Value, o: &EnvViewInput<'_>) -> Result<Value, PanelError> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| valid_id(s));
    let proxy_id = value
        .get("proxy_id")
        .and_then(Value::as_str)
        .filter(|s| valid_id(s));
    let auth_state = value
        .get("auth_state")
        .and_then(Value::as_str)
        .filter(|s| STATES.contains(s));
    let (Some(id), Some(proxy_id), Some(auth_state)) = (id, proxy_id, auth_state) else {
        return Err(PanelError::protocol());
    };
    if o.id.is_some_and(|want| want != id) || o.proxy_id.is_some_and(|want| want != proxy_id) {
        return Err(PanelError::protocol());
    }
    let owner = normalize_owner_id(o.owner_user_id.as_deref());
    let has_last_inference_key = value.get("last_inference").is_some();
    let last_inference_set = !jsv::nullish(value.get("last_inference"));
    let completion = o.scheduler.filter(|s| s.has_completion_evidence());
    let proxy_url = match o.proxy_pool {
        Some(pool) if o.with_proxy_ready || last_inference_set || completion.is_some() => {
            inventory_proxy_url(Some(pool), proxy_id, owner.as_deref())
        }
        _ => None,
    };
    let matches_proxy = proxy_url.as_deref().is_some_and(|u| {
        last_inference_set
            && value
                .get("last_inference_proxy_sha256")
                .and_then(Value::as_str)
                == Some(sha256_hex(u).as_str())
    });
    let node_inflight = safe_int(o.inflight.as_ref()).filter(|n| *n >= 0);
    let host_active = safe_int(value.get("active_slots")).filter(|n| *n >= 0);
    let rust_inflight = if f(&o.live_node, "source").and_then(Value::as_str) == Some("rust-live") {
        safe_int(f(&o.live_node, "in_flight")).filter(|n| *n >= 0)
    } else {
        None
    };
    let inflight = match rust_inflight {
        Some(r) => Some(r.max(node_inflight.unwrap_or(0))),
        None => node_inflight.or(host_active),
    };
    let models = o.catalog.project_models(value);
    let raw_call_models_len = match value.get("call_models") {
        Some(Value::Array(_)) => Some(
            items(value.get("call_models"), 128, |m| {
                model_name(Some(m)).map(Value::from)
            })
            .len(),
        ),
        _ => None,
    };
    let pref = o.slot_pref.as_ref().unwrap_or(&Value::Null);
    let telemetry_override = f(pref, "telemetry_enabled").and_then(Value::as_bool);
    let effective_telemetry = match f(pref, "effective_telemetry_enabled") {
        Some(Value::Bool(b)) => *b,
        _ => {
            let fallback;
            let global = match &o.global_config {
                Some(g) if !g.is_null() => Some(g),
                _ => match value.get("telemetry_enabled") {
                    Some(Value::Bool(b)) => {
                        let mut m = Map::new();
                        m.insert("telemetry_enabled".into(), Value::Bool(*b));
                        fallback = Value::Object(m);
                        Some(&fallback)
                    }
                    _ => None,
                },
            };
            resolve_effective_telemetry(telemetry_override, global)
        }
    };
    let sanitized_profile = match value.get("computer_profile") {
        Some(p @ (Value::Object(_) | Value::Array(_))) => o.profiles.sanitize(p).map(|raw| {
            let mut m = Map::new();
            crate::panel::spread_into(&mut m, &raw);
            let mut tele = Map::new();
            match raw.get("telemetry").filter(|t| truthy(t)) {
                Some(t) => crate::panel::spread_into(&mut tele, t),
                None => {
                    tele.insert("clearcut_per_device_sampling".into(), Value::Bool(true));
                }
            }
            tele.insert("enabled".into(), Value::Bool(effective_telemetry));
            tele.insert(
                "mode".into(),
                Value::from(match telemetry_override {
                    Some(true) => "enabled",
                    Some(false) => "disabled",
                    None => "inherit",
                }),
            );
            m.insert("telemetry".into(), Value::Object(tele));
            Value::Object(m)
        }),
        _ => None,
    };
    let raw_account = account_view(value.get("account"));
    let raw_account_v = raw_account.clone().unwrap_or(Value::Null);
    let raw_last = if has_last_inference_key && matches_proxy {
        last_inference_view(value.get("last_inference"))
    } else {
        None
    };
    let raw_last_v = raw_last.clone().unwrap_or(Value::Null);
    let superseded = (|| {
        let last = raw_last.as_ref()?;
        if last.get("state").and_then(Value::as_str) != Some("completed") {
            return None;
        }
        let finished = last
            .get("finished_at")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        let checked = raw_account_v
            .get("checked_at")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .and_then(date_parse)?;
        let finished = date_parse(finished)?;
        Some(finished >= checked)
    })()
    .unwrap_or(false);
    let pref_unsched = f(pref, "unschedulable").filter(|v| truthy(v));
    let live_unsched = Some(&o.live_unschedulable).filter(|v| truthy(v));
    let host_blocking = (|| {
        if pref_unsched.is_some() || live_unsched.is_some() || auth_state != "authorized" {
            return None;
        }
        let acc = raw_account.as_ref()?;
        if superseded {
            return None;
        }
        let elig = acc.get("eligibility").and_then(Value::as_str);
        let status = acc
            .get("http_status")
            .cloned()
            .filter(|v| !v.is_null())
            .unwrap_or(Value::from(403));
        if elig == Some("verification_required") {
            let mut m = Map::new();
            put(&mut m, "reason", "verification_required");
            if let Some(d) = acc.get("error_message").filter(|v| truthy(v)) {
                m.insert("detail".into(), d.clone());
            }
            m.insert(
                "error_code".into(),
                or(
                    acc.get("error_code"),
                    Some(&Value::from("gemini_account_verification_required")),
                )
                .cloned()
                .unwrap_or(Value::Null),
            );
            m.insert(
                "upstream_reason".into(),
                or(
                    acc.get("upstream_reason"),
                    Some(&Value::from("VALIDATION_REQUIRED")),
                )
                .cloned()
                .unwrap_or(Value::Null),
            );
            m.insert("upstream_status".into(), status);
            if let Some(u) = acc.get("validation_url").filter(|v| truthy(v)) {
                m.insert("validation_url".into(), u.clone());
            }
            return Some(Value::Object(m));
        }
        if elig == Some("ineligible") {
            let ban = confirmed_check_ban_reason(value.get("account"))?;
            let mut m = Map::new();
            put(&mut m, "reason", ban);
            if let Some(d) = acc.get("error_message").filter(|v| truthy(v)) {
                m.insert("detail".into(), d.clone());
            }
            let default_code = if ban == "account_suspended" {
                "gemini_account_suspended"
            } else {
                "gemini_account_ineligible"
            };
            m.insert(
                "error_code".into(),
                or(acc.get("error_code"), Some(&Value::from(default_code)))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            let default_reason = if ban == "account_tos_disabled" {
                "TOS_VIOLATION"
            } else {
                "ACCOUNT_SUSPENDED"
            };
            m.insert(
                "upstream_reason".into(),
                or(
                    acc.get("upstream_reason"),
                    Some(&Value::from(default_reason)),
                )
                .cloned()
                .unwrap_or(Value::Null),
            );
            m.insert("upstream_status".into(), status);
            if let Some(u) = acc.get("appeal_url").filter(|v| truthy(v)) {
                m.insert("appeal_url".into(), u.clone());
            }
            put(&mut m, "permanent", true);
            return Some(Value::Object(m));
        }
        None
    })();
    let effective_unsched: Option<Value> = if let Some(u) = pref_unsched {
        Some(u.clone())
    } else if let Some(l) = live_unsched {
        let mut m = Map::new();
        m.insert(
            "reason".into(),
            or(
                l.get("reason"),
                Some(&Value::from("permanent_unschedulable")),
            )
            .cloned()
            .unwrap_or(Value::Null),
        );
        if l.get("permanent") == Some(&Value::Bool(true)) {
            put(&mut m, "permanent", true);
        }
        if let Some(u) = safe_google_validation_url(l.get("validation_url")) {
            put(&mut m, "validation_url", u);
        }
        if let Some(u) = safe_google_appeal_url(or(l.get("appeal_url"), l.get("validation_url"))) {
            put(&mut m, "appeal_url", u);
        }
        if let Some(r) = crate::prefs::normalize_google_upstream_reason(l.get("upstream_reason")) {
            put(&mut m, "upstream_reason", r);
        }
        if let Some(d) = l
            .get("detail")
            .and_then(Value::as_str)
            .map(trim)
            .filter(|s| !s.is_empty())
            .map(crate::onboarding::redact)
            .filter(|s| !s.is_empty())
        {
            put(&mut m, "detail", d);
        }
        if let Some(at_ms) = safe_int(l.get("at")).filter(|n| *n > 0) {
            if let Some(at_iso) = crate::jsv::iso(at_ms as f64) {
                put(&mut m, "at", at_iso);
            }
        } else if let Some(at_str) = l.get("at").and_then(Value::as_str).map(trim)
            && !at_str.is_empty()
            && date_parse(at_str).is_some()
        {
            put(&mut m, "at", at_str.to_owned());
        }
        Some(Value::Object(m))
    } else {
        host_blocking
    };
    let live_verdict_action_url = f(&o.live_node, "health_verdict")
        .and_then(|v| v.get("findings"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find_map(|item| item.get("action_url").filter(|v| truthy(v)))
        });
    let mut eu = effective_unsched.clone().unwrap_or(Value::Null);
    let unsched_reason = trim(&string_of(nn(
        f(pref, "unschedulable_reason"),
        f(&eu, "reason"),
    )))
    .to_lowercase();
    let is_verification = unsched_reason == "verification_required"
        || unsched_reason == "account_verification_required";
    let is_banned = f(&eu, "permanent").is_some_and(truthy)
        || matches!(
            unsched_reason.as_str(),
            "account_suspended"
                | "account_tos_disabled"
                | "permanent_ban"
                | "tos_violation"
                | "suspended"
        );
    let sanitized_onboarding = crate::onboarding::sanitized(value.get("onboarding"));
    let (onboarding_validation, onboarding_appeal) = sanitized_onboarding
        .as_ref()
        .filter(|ob| ob.get("status").and_then(Value::as_str) == Some("failed"))
        .and_then(|ob| ob.get("steps"))
        .and_then(Value::as_object)
        .map(|steps| {
            let mut v: Option<Value> = None;
            let mut a: Option<Value> = None;
            for step in steps.values() {
                if step.get("status").and_then(Value::as_str) != Some("failed") {
                    continue;
                }
                let code = step.get("error_code").and_then(Value::as_str);
                if !matches!(
                    code,
                    Some(
                        "gemini_account_verification_required"
                            | "gemini_account_suspended"
                            | "gemini_account_ineligible"
                    )
                ) {
                    continue;
                }
                if v.is_none() {
                    v = step.get("validation_url").filter(|u| truthy(u)).cloned();
                }
                if a.is_none() {
                    a = step.get("appeal_url").filter(|u| truthy(u)).cloned();
                }
            }
            (v, a)
        })
        .unwrap_or((None, None));
    let effective_validation = safe_google_validation_url(or(
        or(
            or(
                f(&eu, "validation_url"),
                f(&o.live_unschedulable, "validation_url"),
            ),
            live_verdict_action_url,
        ),
        or(
            or(
                f(&raw_account_v, "validation_url"),
                f(&raw_last_v, "validation_url"),
            ),
            onboarding_validation.as_ref(),
        ),
    ));
    let effective_appeal = safe_google_appeal_url(or(
        or(
            or(
                or(f(&eu, "appeal_url"), f(&o.live_unschedulable, "appeal_url")),
                or(
                    f(&raw_account_v, "appeal_url"),
                    f(&raw_last_v, "appeal_url"),
                ),
            ),
            onboarding_appeal.as_ref(),
        ),
        or(
            or(
                f(&eu, "validation_url"),
                f(&o.live_unschedulable, "validation_url"),
            ),
            or(
                or(live_verdict_action_url, f(&raw_account_v, "validation_url")),
                onboarding_validation.as_ref(),
            ),
        ),
    ));
    if is_verification
        && let Some(u) = &effective_validation
        && let Value::Object(eu_map) = &mut eu
        && !eu_map.get("validation_url").is_some_and(truthy)
    {
        put(eu_map, "validation_url", u.clone());
    }
    let merged_account = match &raw_account {
        None => Value::Null,
        Some(acc) => {
            let mut m = acc.as_object().cloned().unwrap_or_default();
            let detail = f(&eu, "detail").filter(|v| truthy(v));
            let has_msg = acc.get("error_message").is_some_and(truthy);
            if is_verification {
                let elig_str = acc
                    .get("eligibility")
                    .and_then(Value::as_str)
                    .map(trim)
                    .unwrap_or("");
                if elig_str.is_empty() || elig_str == "eligible" {
                    m.insert("eligibility".into(), Value::from("verification_required"));
                }
                let reason = or(
                    acc.get("upstream_reason"),
                    Some(&Value::from("VALIDATION_REQUIRED")),
                )
                .cloned();
                m.insert("upstream_reason".into(), reason.unwrap_or(Value::Null));
                if let Some(u) = &effective_validation
                    && !acc
                        .get("validation_url")
                        .is_some_and(|v| safe_google_validation_url(Some(v)).is_some())
                {
                    put(&mut m, "validation_url", u.clone());
                }
                if let Some(d) = detail
                    && !has_msg
                {
                    m.insert("error_message".into(), d.clone());
                }
                if pref_unsched.is_some() || live_unsched.is_some() {
                    let at_ms = safe_int(f(&eu, "at")).filter(|n| *n > 0).or_else(|| {
                        f(&eu, "at")
                            .and_then(Value::as_str)
                            .and_then(date_parse)
                            .map(|t| t as i64)
                    });
                    if let Some(at_ms) = at_ms
                        && at_ms > 0
                        && let Some(at_iso) = crate::jsv::iso(at_ms as f64)
                    {
                        let acc_checked_ms = acc
                            .get("checked_at")
                            .and_then(Value::as_str)
                            .and_then(date_parse);
                        if acc_checked_ms.is_none_or(|c| c < at_ms as f64) {
                            put(&mut m, "checked_at", at_iso);
                        }
                    }
                }
            } else if is_banned {
                let inferred = or(
                    or(acc.get("upstream_reason"), f(&eu, "upstream_reason")),
                    None,
                )
                .cloned()
                .unwrap_or_else(|| {
                    Value::from(
                        if unsched_reason == "account_tos_disabled"
                            || unsched_reason == "tos_violation"
                        {
                            "TOS_VIOLATION"
                        } else {
                            "ACCOUNT_SUSPENDED"
                        },
                    )
                });
                let elig_str = acc
                    .get("eligibility")
                    .and_then(Value::as_str)
                    .map(trim)
                    .unwrap_or("");
                if elig_str.is_empty() || elig_str == "eligible" {
                    m.insert("eligibility".into(), Value::from("ineligible"));
                }
                m.insert("upstream_reason".into(), inferred);
                if let Some(u) = &effective_appeal
                    && !acc.get("appeal_url").is_some_and(truthy)
                {
                    put(&mut m, "appeal_url", u.clone());
                }
                if let Some(d) = detail
                    && !has_msg
                {
                    m.insert("error_message".into(), d.clone());
                }
            }
            Value::Object(m)
        }
    };
    let resolved_email = gemini_email_of(value).or_else(|| {
        o.slot_identity
            .as_ref()
            .and_then(|s| s.get("email"))
            .filter(|v| truthy(v))
            .map(to_js_string)
    });
    let ident = o.slot_identity.clone().unwrap_or(Value::Null);
    let slot_code = or(f(&ident, "slot_code"), f(pref, "slot_code"))
        .filter(|v| truthy(v))
        .cloned();
    let slot_seq = jsv::is_integer(f(&ident, "slot_seq"))
        .map(|_| ident["slot_seq"].clone())
        .or_else(|| jsv::is_integer(f(pref, "slot_seq")).map(|_| pref["slot_seq"].clone()));
    let lifecycle = o.credential_lifecycle.clone();
    let lc = lifecycle.clone().unwrap_or(Value::Null);
    let (mut archive_cost, mut archive_tokens) = (0.0, 0.0);
    if let Some(lifetime) = o.lifetime_accounts {
        let mut keys: Vec<String> = Vec::new();
        for k in [
            Some(Value::from(id)),
            f(&lc, "credential_key").cloned(),
            Some(Value::from(format!("gemini:slot:{id}"))),
        ]
        .into_iter()
        .flatten()
        {
            if truthy(&k) {
                let s = to_js_string(&k);
                if !keys.contains(&s) {
                    keys.push(s);
                }
            }
        }
        for key in keys {
            if let Some((_, row)) = lifetime.iter().find(|(k, _)| *k == key)
                && truthy(row)
            {
                archive_cost += num_or0(row.get("total_cost"));
                archive_tokens += num_or0(row.get("total_tokens"));
            }
        }
    }
    let usage_set = truthy(&o.usage);
    let lifecycle_set = lifecycle.as_ref().is_some_and(truthy);
    let has_usage = |row: &Value| {
        ["requests", "total_cost", "total_tokens"]
            .iter()
            .any(|key| num_or0(row.get(key)) > 0.0)
    };
    let usage_totals = |row: &Value| {
        serde_json::json!({
            "cost": number(num_or0(row.get("total_cost"))),
            "tokens": number(num_or0(row.get("total_tokens"))),
            "requests": number(num_or0(row.get("requests"))),
        })
    };
    let archive_has_usage = archive_cost > 0.0 || archive_tokens > 0.0;
    let lifetime_usage =
        if lifecycle_set && (has_usage(&lc) || (!archive_has_usage && !has_usage(&o.usage))) {
            Some(usage_totals(&lc))
        } else if archive_has_usage {
            let mut m = Map::new();
            m.insert("cost".into(), number(archive_cost));
            m.insert("tokens".into(), number(archive_tokens));
            if let Some(requests) = f(&lc, "requests")
                .filter(|requests| !requests.is_null())
                .or_else(|| f(&o.usage, "requests").filter(|requests| !requests.is_null()))
            {
                m.insert("requests".into(), number(num_or0(Some(requests))));
            }
            Some(Value::Object(m))
        } else if usage_set {
            Some(usage_totals(&o.usage))
        } else {
            None
        };
    let current_account =
        normalize_subscription_account_key(gemini_email_of(value).map(Value::from).as_ref())
            .or_else(|| {
                normalize_subscription_account_key(resolved_email.clone().map(Value::from).as_ref())
            });
    let (sub_at, sub_source) = resolve_effective_subscription_expiry(
        f(pref, "subscription_expires_at"),
        f(pref, "subscription_expires_account"),
        current_account.as_deref(),
    );
    let quota = o
        .catalog
        .quota_status(value.get("account"), &models.raw_enabled, o.now_ms);
    let gate = crate::onboarding::gate(value);
    let effective_schedulable = (o.slot_pref.is_none()
        || f(pref, "schedulable") != Some(&Value::Bool(false)))
        && effective_unsched.is_none()
        && gate.is_none();
    let max_conc = parse_concurrency(value.get("max_concurrency"));
    let live_node = &o.live_node;
    let effective_max_conc = resolve_effective_max_concurrency(value, live_node);
    let mut unavailable: Vec<String> = Vec::new();
    let add = |set: &mut Vec<String>, r: &str| {
        if !set.iter().any(|x| x == r) {
            set.push(r.to_owned());
        }
    };
    if let Some(list) = f(live_node, "unavailable_reasons").and_then(Value::as_array) {
        for r in list {
            if truthy(r) {
                add(&mut unavailable, &to_js_string(r));
            }
        }
    }
    let operator_off =
        f(pref, "schedulable") == Some(&Value::Bool(false)) || auth_state == "disabled";
    if operator_off {
        add(&mut unavailable, "disabled");
    }
    if f(&o.live_unschedulable, "permanent").is_some_and(truthy)
        || f(&eu, "permanent").is_some_and(truthy)
    {
        add(&mut unavailable, "permanent_ban");
    }
    if auth_state != "authorized" && auth_state != "disabled" {
        add(&mut unavailable, "auth_dead");
    }
    let oauth_imported = value.get("oauth_imported") == Some(&Value::Bool(true))
        && value.get("auth_method").and_then(Value::as_str) == Some("oauth");
    if oauth_imported {
        add(&mut unavailable, "auth_dead");
    }
    if effective_unsched.is_some() && !f(&eu, "permanent").is_some_and(truthy) {
        let r = string_of(nn(f(pref, "unschedulable_reason"), f(&eu, "reason"))).to_lowercase();
        static PERM: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new("permanent_ban|account_suspended|tos_disabled").expect("re")
        });
        static AUTH: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new("reauth|auth|credential|ineligible|verification|location").expect("re")
        });
        let class = if PERM.is_match(&r) {
            "permanent_ban"
        } else if AUTH.is_match(&r) {
            "auth_dead"
        } else if r.contains("proxy") {
            "proxy_not_ready"
        } else if r.contains("license") {
            "license_invalid"
        } else {
            "hard_fault_cooldown"
        };
        add(&mut unavailable, class);
    }
    if o.with_proxy_ready && o.proxy_pool.is_some() && proxy_url.is_none() {
        add(&mut unavailable, "proxy_not_ready");
    }
    if value
        .get("crag_license")
        .is_some_and(|l| truthy(l) && l.get("valid") == Some(&Value::Bool(false)))
    {
        add(&mut unavailable, "license_invalid");
    }
    if auth_state == "authorized"
        && value.get("models_discovered") != Some(&Value::Bool(true))
        && models.visible.is_empty()
    {
        add(&mut unavailable, "offline");
    }
    if let Some(g) = gate {
        add(&mut unavailable, g);
    }
    let available = !(f(live_node, "availability_state").and_then(Value::as_str)
        == Some("unavailable")
        || !unavailable.is_empty());
    let google_status = if is_verification {
        "verification_required"
    } else if is_banned {
        "banned"
    } else if available {
        "online"
    } else {
        "unavailable"
    };
    let env_status = if is_verification {
        "verification_required"
    } else if is_banned {
        "banned"
    } else if google_status == "online" {
        "ready"
    } else if operator_off {
        "disabled"
    } else if matches!(auth_state, "reauth_required" | "authorizing" | "unverified") {
        auth_state
    } else {
        "unavailable"
    };
    let pref_detail = f(pref, "unschedulable_detail").filter(|v| truthy(v));
    let disabled_reason: Option<Value> = if is_verification {
        Some(Value::from("需验证（403 VALIDATION_REQUIRED）"))
    } else if unsched_reason == "account_tos_disabled" || unsched_reason == "tos_violation" {
        Some(Value::from(
            "Google 因违反服务条款已停用该账号的 Antigravity 服务（403 TOS_VIOLATION），请通过申诉链接提交复核或更换其他健康账号 (gemini_account_ineligible)",
        ))
    } else if is_banned {
        Some(Value::from(
            "Google 已停用或封禁该账号的 Antigravity 服务（403）",
        ))
    } else if effective_unsched.is_some() {
        or(or(pref_detail, f(&eu, "detail")), f(&eu, "reason"))
            .filter(|v| truthy(v))
            .cloned()
    } else {
        None
    };
    let last_error: Option<Value> = (if effective_unsched.is_some() {
        or(pref_detail, f(&eu, "detail"))
    } else {
        None
    })
    .filter(|v| truthy(v))
    .or_else(|| f(&merged_account, "error_message").filter(|v| truthy(v)))
    .or_else(|| f(&raw_last_v, "error_detail").filter(|v| truthy(v)))
    .cloned();
    let restriction = &o.restriction;
    let mut restrict: Vec<String> = Vec::new();
    if available {
        for r in attribute_gemini_saturation(
            f(live_node, "restrict_reasons"),
            inflight,
            effective_max_conc,
        ) {
            if !r.is_empty() {
                add(&mut restrict, &r);
            }
        }
        if quota.get("state").and_then(Value::as_str) == Some("exhausted") {
            add(&mut restrict, "quota_gate_reached");
        }
        if truthy(restriction) && !f(restriction, "permanent").is_some_and(truthy) {
            let r = string_of(f(restriction, "reason").filter(|v| truthy(v))).to_lowercase();
            add(
                &mut restrict,
                if r.contains("quota") {
                    "quota_gate_reached"
                } else {
                    "rate_limited_429"
                },
            );
        }
    }
    let restricted =
        available && (f(live_node, "restricted").is_some_and(truthy) || !restrict.is_empty());
    let schedule_state = if available {
        "on"
    } else if operator_off {
        "off"
    } else {
        "unschedulable"
    };
    let restriction_until: Value = match f(restriction, "until").filter(|v| !v.is_null()) {
        Some(u) => u.clone(),
        None => {
            let live_until = jsv::to_number(f(live_node, "restriction_until_ms"));
            if live_until > o.now_ms as f64 {
                number(live_until)
            } else {
                match quota.get("reset_at").filter(|v| truthy(v)) {
                    Some(r) => match date_parse(&to_js_string(r)) {
                        Some(ms) if ms != 0.0 => number(ms),
                        _ => Value::Null,
                    },
                    None => Value::Null,
                }
            }
        }
    };

    let mut m = Map::new();
    put(&mut m, "id", id);
    put(&mut m, "main_pool", "google");
    if let Some(c) = slot_code {
        m.insert("slot_code".into(), c);
    }
    if let Some(s) = slot_seq {
        m.insert("slot_seq".into(), s);
    }
    if let Some(e) = &resolved_email {
        put(&mut m, "email", e.clone());
    }
    put(&mut m, "proxy_id", proxy_id);
    if let Some(ow) = &owner {
        put(&mut m, "owner_user_id", ow.clone());
    }
    if let Some(tag) = &o.supplier_tag {
        for (k, v) in crate::supplier::supplier_fields(Some(tag), o.now_ms) {
            m.insert(k, v);
        }
    }
    if let Some(at) = sub_at {
        put(&mut m, "subscription_expires_at", at);
        m.insert(
            "subscription_expires_source".into(),
            sub_source.map_or(Value::Null, Value::from),
        );
    }
    if o.with_proxy_ready && o.proxy_pool.is_some() {
        put(&mut m, "proxy_ready", proxy_url.is_some());
    }
    let name = f(pref, "display_name")
        .filter(|v| truthy(v))
        .and_then(|d| text(Some(d), 80))
        .or_else(|| text(value.get("name"), 80))
        .unwrap_or_default();
    put(&mut m, "name", name);
    put(&mut m, "status", env_status);
    put(&mut m, "google_account_status", google_status);
    put(&mut m, "auth_state", auth_state);
    put(
        &mut m,
        "auth_method",
        if value.get("auth_method").and_then(Value::as_str) == Some("api_key") {
            "api_key"
        } else {
            "oauth"
        },
    );
    put(&mut m, "schedulable", effective_schedulable);
    put(
        &mut m,
        "availability_state",
        if available {
            "available"
        } else {
            "unavailable"
        },
    );
    put(&mut m, "restricted", restricted);
    put(
        &mut m,
        "restrict_reasons",
        Value::Array(restrict.iter().map(|s| Value::from(s.as_str())).collect()),
    );
    put(
        &mut m,
        "unavailable_reasons",
        Value::Array(if available {
            Vec::new()
        } else {
            unavailable
                .iter()
                .map(|s| Value::from(s.as_str()))
                .collect()
        }),
    );
    put(&mut m, "schedule_state", schedule_state);
    if let Some(u) = &effective_validation {
        put(&mut m, "validation_url", u.clone());
    }
    if let Some(u) = &effective_appeal {
        put(&mut m, "appeal_url", u.clone());
    }
    if restricted {
        let reason = or(f(restriction, "reason"), None)
            .filter(|v| truthy(v))
            .cloned()
            .or_else(|| restrict.first().map(|s| Value::from(s.as_str())))
            .unwrap_or(Value::Null);
        m.insert("restriction_reason".into(), reason);
        m.insert(
            "restriction_label".into(),
            f(restriction, "text")
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or(Value::Null),
        );
        m.insert("restriction_until".into(), restriction_until);
    }
    let pref_mode = f(pref, "schedule_level_mode").and_then(Value::as_str);
    let pref_manual = if pref_mode == Some("auto") {
        None
    } else {
        safe_int(f(pref, "schedule_level")).filter(|n| (1..=10).contains(n))
    };
    let env_manual = if pref_mode == Some("auto")
        || value.get("schedule_level_mode").and_then(Value::as_str) == Some("auto")
    {
        None
    } else {
        safe_int(value.get("schedule_level")).filter(|n| (1..=10).contains(n))
    };
    let explicit_manual = pref_manual.or(env_manual);
    let is_manual_level = pref_mode == Some("manual") || explicit_manual.is_some();
    let reset_priority = o
        .reset_priority
        .unwrap_or_else(|| o.scheduler.is_none_or(|s| s.reset_priority()));
    let resolved_schedule_level: i64 = if is_manual_level {
        explicit_manual.unwrap_or(5)
    } else if !reset_priority {
        1
    } else {
        let now_f = o.now_ms as f64;
        let reset_ms = vm2_panel::handlers::slots::quota::gemini_auto_reset_ms(value, now_f)
            .or_else(|| {
                f(live_node, "quota_reset_7d_at_ms")
                    .and_then(Value::as_f64)
                    .filter(|ms| ms.is_finite() && *ms > now_f)
            });
        if reset_ms.is_some() {
            vm2_panel::handlers::slots::quota::automatic_schedule_level_from_ms(
                reset_ms,
                reset_priority,
                now_f,
            ) as i64
        } else {
            safe_int(f(live_node, "weight_tier"))
                .filter(|n| (1..=7).contains(n))
                .unwrap_or(1)
        }
    };
    put(&mut m, "schedule_level", resolved_schedule_level);
    put(
        &mut m,
        "schedule_level_mode",
        if is_manual_level { "manual" } else { "auto" },
    );
    put(
        &mut m,
        "weight",
        safe_int(f(pref, "weight")).unwrap_or(crate::prefs::DEFAULT_GEMINI_WEIGHT),
    );
    m.insert(
        "telemetry_enabled".into(),
        telemetry_override.map_or(Value::Null, Value::Bool),
    );
    put(&mut m, "effective_telemetry_enabled", effective_telemetry);
    if let Some(p) = sanitized_profile {
        put(&mut m, "computer_profile", p);
    }
    if effective_unsched.is_some() {
        m.insert("unschedulable".into(), eu.clone());
        let reason = nn(f(pref, "unschedulable_reason"), f(&eu, "reason"))
            .cloned()
            .unwrap_or(Value::Null);
        m.insert("unschedulable_reason".into(), reason.clone());
        m.insert("schedule_disabled_reason".into(), reason);
        if let Some(d) = disabled_reason {
            m.insert("disabled_reason".into(), d);
        }
        if let Some(e) = last_error {
            m.insert("last_error".into(), e);
        }
        if pref_detail.is_some() || f(&eu, "detail").is_some_and(truthy) {
            let d = nn(f(pref, "unschedulable_detail"), f(&eu, "detail"))
                .cloned()
                .unwrap_or(Value::Null);
            m.insert("unschedulable_detail".into(), d);
        }
        if f(pref, "unschedulable_at").is_some_and(truthy) || f(&eu, "at").is_some_and(truthy) {
            let a = nn(f(pref, "unschedulable_at"), f(&eu, "at"))
                .cloned()
                .unwrap_or(Value::Null);
            m.insert("unschedulable_at".into(), a);
        }
    }
    m.insert(
        "auto_stop".into(),
        summarize_auto_stop(f(pref, "auto_stop"), o.now_ms),
    );
    // Post-login onboarding (absent on environments authorized before it existed).
    if let Some(ob) = sanitized_onboarding {
        m.insert("onboarding".into(), ob);
        m.insert(
            "onboarding_gate".into(),
            gate.map_or(Value::Null, Value::from),
        );
    }
    if truthy(restriction) {
        m.insert("restriction".into(), restriction.clone());
    }
    if truthy(&o.circuit) {
        m.insert("circuit".into(), o.circuit.clone());
    }
    if let Some(hv) = f(live_node, "health_verdict").filter(|v| truthy(v)) {
        m.insert("health_verdict".into(), hv.clone());
    }
    if let Some(hm) = f(live_node, "health_mode").filter(|v| truthy(v)) {
        m.insert("health_mode".into(), hm.clone());
    }
    if let Some(Value::Array(cds)) = f(live_node, "model_cooldowns") {
        if !cds.is_empty() {
            m.insert("model_cooldowns".into(), Value::Array(cds.clone()));
        }
    }
    if let Some(q) = safe_int(f(live_node, "session_queue_depth")).filter(|n| *n >= 0) {
        put(&mut m, "queue_depth", q);
    }
    if let Some(rpm) = safe_int(f(live_node, "recent_rpm")).filter(|n| *n >= 0) {
        put(&mut m, "rpm", rpm);
    }
    if let Some(asess) = safe_int(f(live_node, "active_sessions")).filter(|n| *n >= 0) {
        put(&mut m, "active_sessions", asess);
    }
    if oauth_imported {
        put(&mut m, "oauth_imported", true);
    }
    m.insert(
        "kernel_version".into(),
        crate::view::text_v(value.get("kernel_version"), 128),
    );
    put(
        &mut m,
        "runtime_ready",
        value.get("runtime_ready") == Some(&Value::Bool(true)),
    );
    if let Some(c) = max_conc {
        put(&mut m, "max_concurrency", c);
    }
    for key in ["concurrency_override", "max_sessions_override"] {
        if let Some(flag) = value.get(key).and_then(Value::as_bool) {
            put(&mut m, key, flag);
        }
    }
    if let Some(n) = safe_int(value.get("max_sessions")).filter(|n| (1..=256).contains(n)) {
        put(&mut m, "max_sessions", n);
    }
    if let Some(c) = effective_max_conc {
        put(&mut m, "effective_max_concurrency", c);
    }
    if let Some(a) = safe_int(value.get("active_slots")).filter(|n| *n >= 0) {
        put(&mut m, "active_slots", a);
    }
    if let Some(i) = inflight {
        put(&mut m, "inflight", i);
    }
    put(
        &mut m,
        "models",
        Value::Array(
            models
                .visible
                .iter()
                .map(|s| Value::from(s.as_str()))
                .collect(),
        ),
    );
    if let Some(call) = &models.call_visible {
        put(
            &mut m,
            "call_models",
            Value::Array(call.iter().map(|s| Value::from(s.as_str())).collect()),
        );
    }
    if !models.model_efforts.is_empty() {
        put(
            &mut m,
            "model_efforts",
            Value::Object(models.model_efforts.clone()),
        );
    }
    if value.get("models_discovered") == Some(&Value::Bool(true))
        || raw_call_models_len.is_some_and(|n| n > 0)
    {
        put(&mut m, "models_discovered", true);
    }
    if let Some(Value::Array(_)) = value.get("capabilities") {
        let caps = items(value.get("capabilities"), 32, |c| {
            c.as_str()
                .filter(|s| CAPABILITY.is_match(s))
                .map(Value::from)
        });
        put(&mut m, "capabilities", Value::Array(caps));
    }
    m.insert("account".into(), merged_account);
    m.insert("quota_status".into(), quota);
    let evidence = completion.and_then(|s| {
        let mut env = value.as_object().cloned().unwrap_or_default();
        env.insert(
            "owner_user_id".into(),
            owner.clone().map_or(Value::Null, Value::from),
        );
        s.completion_evidence(&Value::Object(env), proxy_url.as_deref())
    });
    m.insert(
        "last_business_success".into(),
        evidence.filter(truthy).unwrap_or(Value::Null),
    );
    if has_last_inference_key {
        m.insert("last_inference".into(), raw_last_v.clone());
    }
    if value.get("crag_license").is_some_and(truthy) {
        m.insert(
            "crag_license".into(),
            crag_license_view(value.get("crag_license")),
        );
    }
    if usage_set {
        m.insert("usage".into(), o.usage.clone());
    }
    if lifetime_usage.is_some() || lifecycle.is_some() {
        m.insert(
            "lifetime_usage".into(),
            lifetime_usage.unwrap_or(Value::Null),
        );
    }
    if let Some(v) = &o.credential_lifecycle {
        m.insert("credential_lifecycle".into(), v.clone());
    }
    if let Some(v) = &o.credential_aggregate {
        m.insert("credential_aggregate".into(), v.clone());
    }
    if let Some(v) = &o.credential_history {
        m.insert("credential_history".into(), v.clone());
    }
    m.insert(
        "created_at".into(),
        crate::view::text_v(value.get("created_at"), 128),
    );
    m.insert(
        "updated_at".into(),
        crate::view::text_v(value.get("updated_at"), 128),
    );
    put(&mut m, "billing_ready", o.billing_ready);
    Ok(Value::Object(m))
}
