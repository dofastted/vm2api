//! `geminiScheduler.listEnvironments()` (gemini/scheduler.mjs:4732) over the host's `list` view:
//! `updateCachedEnvironments` (:4065) builds the cached environment objects the scheduler runtime
//! reads in `buildConfigSnapshot` / `buildTelemetryBatch`, and `listEnvironments` overlays the slot
//! prefs. Only the fields those two readers (and the drift check) use are produced, in Node's
//! order, plus the identity fields; a slot-registry identity is not consulted (no registry in
//! vm2d's Gemini path yet, see DIFFERENCES.md TOPO-05). `turn_egress_digest` (:4059, sha256 of the
//! bound egress IP) is not produced: no scheduler-runtime reader.

use crate::js::{Js, coalesce, is_nullish, or, prop, to_js_string, truthy};
use serde_json::{Map, Value, json};
use std::sync::LazyLock;
use vm2_core::jscompat_local::string::js_trim;

static ID: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$").unwrap_or_else(|e| panic!("id re: {e}"))
});
static MODEL: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^[a-z0-9][a-z0-9._-]{0,99}$").unwrap_or_else(|e| panic!("model re: {e}"))
});

/// `MAX_CONCURRENCY` (:158).
const MAX_CONCURRENCY: f64 = 64.0;
/// `DEFAULT_GEMINI_WEIGHT` (gemini/slot-prefs.mjs:19).
const DEFAULT_GEMINI_WEIGHT: i64 = 10;
/// `GEMINI_HARD_DOWN_STATUSES` (:3916).
const HARD_DOWN: &[&str] = &["stopped", "dead", "error", "disabled"];

fn normalize_concurrency(v: Js<'_>, fallback: Option<f64>, max: f64) -> f64 {
    let ok = |x: f64| x.fract() == 0.0 && (1.0..=max).contains(&x) && x.abs() < 9.0e15;
    if let Some(x) = v.and_then(Value::as_f64).filter(|x| ok(*x)) {
        return x;
    }
    match fallback {
        Some(f) if ok(f) => f,
        _ => vm2_core::routing::capacity::STANDARD["gemini_starter"]["max_concurrency"]
            .as_f64()
            .expect("standard concurrency"),
    }
}

fn list(v: Js<'_>) -> Vec<Value> {
    match v {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    }
}

/// `{ a, b }` destructuring copy: absent keys stay absent.
fn pick(src: &Value, keys: &[(&str, &str)]) -> Value {
    let mut m = Map::new();
    for (out, inp) in keys {
        if let Some(v) = src.get(*inp) {
            m.insert((*out).to_owned(), v.clone());
        }
    }
    Value::Object(m)
}

/// `projectGeminiQuotaAccount(account)` (gemini/quota-admission.mjs:219). The `catalogIndex`
/// Map source of `model_catalog` has no JSON form (an array `model_catalog` only).
pub fn project_gemini_quota_account(account: Js<'_>) -> Value {
    let mut head = Map::new();
    if let Some(reset) = prop(account, "reset_7d") {
        head.insert("reset_7d".into(), reset.clone());
    }
    if let Some(reset) = prop(prop(account, "quota"), "reset_at") {
        head.insert("quota".into(), json!({"reset_at":reset}));
    }
    for k in ["state", "eligibility", "plan", "plan_id"] {
        if let Some(s @ Value::String(v)) = prop(account, k)
            && !v.is_empty()
        {
            head.insert(k.into(), s.clone());
        }
    }
    if let Some(b @ Value::Bool(_)) = prop(account, "ineligible") {
        head.insert("ineligible".into(), b.clone());
    }
    if let Some(s @ Value::String(v)) = prop(account, "checked_at")
        && !v.is_empty()
    {
        head.insert("checked_at".into(), s.clone());
    }
    let quotas: Vec<Value> = list(prop(account, "quotas"))
        .iter()
        .filter(|q| truthy(Some(q)))
        .map(|q| {
            pick(
                q,
                &[
                    ("model", "model"),
                    ("remaining_fraction", "remaining_fraction"),
                    ("reset_at", "reset_at"),
                ],
            )
        })
        .collect();
    let groups: Vec<Value> = list(prop(account, "quota_groups"))
        .iter()
        .filter(|g| truthy(Some(g)))
        .map(|g| {
            let win = |w: &Value, id: &str, period_a: &str, period_b: &str| {
                let mut m = Map::new();
                if let Some(v) = w.get(id) {
                    m.insert("id".into(), v.clone());
                }
                let p = or(w.get(period_a), w.get(period_b));
                if let Some(v) = p {
                    m.insert("period".into(), v.clone());
                }
                for k in ["remaining_fraction", "reset_at"] {
                    if let Some(v) = w.get(k) {
                        m.insert(k.into(), v.clone());
                    }
                }
                Value::Object(m)
            };
            // A dedicated bucket can have a generic id. Keep the group discriminator
            // when normalizing the host's flat buckets into nested windows.
            let (mut group, windows) = if let Some(Value::Array(ws)) = g.get("windows") {
                (
                    pick(g, &[("name", "name")]),
                    ws.iter()
                        .filter(|w| truthy(Some(w)))
                        .map(|w| win(w, "id", "period", "window"))
                        .collect(),
                )
            } else {
                (
                    pick(g, &[("name", "group")]),
                    vec![win(g, "id", "period", "window")],
                )
            };
            group["windows"] = Value::Array(windows);
            group
        })
        .collect();
    let catalog: Vec<Value> = list(prop(account, "model_catalog"))
        .iter()
        .filter(|c| truthy(Some(c)))
        .map(|c| {
            pick(
                c,
                &[
                    ("id", "id"),
                    ("provider", "provider"),
                    ("quota_group", "quota_group"),
                ],
            )
        })
        .collect();
    head.insert("quotas".into(), Value::Array(quotas));
    head.insert("quota_groups".into(), Value::Array(groups));
    head.insert("model_catalog".into(), Value::Array(catalog));
    Value::Object(head)
}

fn nullish_or(chain: &[Js<'_>], fallback: Value) -> Value {
    chain
        .iter()
        .find(|v| !is_nullish(**v))
        .and_then(|v| v.cloned())
        .unwrap_or(fallback)
}

/// `resolveProxy(proxy_id, owner)` succeeds.
pub type ProxyCheck<'a> = dyn Fn(&str, Option<&str>) -> bool + 'a;

/// `cragSubscription.checkAdmission(environment, { payloadMode }).ok` (gemini/subscription.mjs:1926):
/// the environment (with `auth_method` already normalized) and the payload mode
/// (`crag_subscription` / `legacy_release`).
pub type AdmissionCheck<'a> = dyn Fn(&Value, &str) -> bool + 'a;

/// Inputs of one projection.
pub struct ProjectCtx<'a> {
    /// `slotPrefs.resolved(id)` per environment id (`None` = no prefs store).
    pub prefs: Option<&'a dyn Fn(&str) -> Value>,
    /// `envOwnerOf(id)`.
    pub owner_of: &'a dyn Fn(&str) -> Option<String>,
    /// `resolveProxy(proxy_id, owner)` succeeds (`None` = no resolver: id shape only).
    pub proxy_ok: Option<&'a ProxyCheck<'a>>,
    /// The host view's `payload_mode` / `oauth_runtime_issue`.
    pub payload_mode_subscription: bool,
    pub oauth_runtime_issue: bool,
    /// `normalizeGeminiRouting(routing.gemini).pool`.
    pub pool_policy: &'a Value,
    /// The Gemini CRAG subscription's `checkAdmission` (`None` = Node without `cragSubscription`).
    pub crag_admission: Option<&'a AdmissionCheck<'a>>,
}

/// `checkEnvironmentLicense(environment, payloadMode).ok` (:4502): the subscription's
/// `checkAdmission` when one is wired, else the scheduler's own fallback.
fn license_ok(
    env: &Value,
    subscription_mode: bool,
    admission: Option<&AdmissionCheck<'_>>,
) -> bool {
    if env.get("auth_method").and_then(Value::as_str) == Some("api_key") {
        return true;
    }
    if let Some(check) = admission {
        let mode = if subscription_mode {
            "crag_subscription"
        } else {
            "legacy_release"
        };
        return check(env, mode);
    }
    let lic = env.get("crag_license");
    if !subscription_mode && !truthy(lic) {
        return true;
    }
    prop(lic, "valid") == Some(&Value::Bool(true))
}

/// `updateCachedEnvironments(rawEnvs, payloadMode, { oauthRuntimeIssue })` then the
/// `listEnvironments()` pref overlay.
pub fn list_environments(raw_envs: &[Value], ctx: &ProjectCtx<'_>) -> Vec<Value> {
    let pool = Some(ctx.pool_policy);
    let default_conc = prop(pool, "max_concurrency_per_account").and_then(Value::as_f64);
    let default_sessions = coalesce(&[
        prop(pool, "max_sessions_per_account"),
        prop(pool, "max_concurrency_per_account"),
    ])
    .and_then(Value::as_f64);
    let mut out = Vec::new();
    for env in raw_envs {
        let Some(id) = env
            .get("id")
            .and_then(Value::as_str)
            .filter(|i| ID.is_match(i))
        else {
            continue;
        };
        let owner = (ctx.owner_of)(id);
        // `slotPrefs?.resolved?.(id) ?? null`, read through `!pref` / `pref?.x`: falsy = no pref.
        let pref = ctx.prefs.map(|f| f(id)).filter(|p| truthy(Some(p)));
        let pref_ref = pref.as_ref();
        let auth_method = if env.get("auth_method").and_then(Value::as_str) == Some("api_key") {
            "api_key"
        } else {
            "oauth"
        };
        let mut with_method = env.clone();
        with_method["auth_method"] = json!(auth_method);
        let lic = license_ok(
            &with_method,
            ctx.payload_mode_subscription,
            ctx.crag_admission,
        );
        let proxy_id = env
            .get("proxy_id")
            .and_then(Value::as_str)
            .filter(|p| ID.is_match(p));
        let proxy_ready = match (proxy_id, ctx.proxy_ok) {
            (Some(p), Some(check)) => check(p, owner.as_deref()),
            (Some(_), None) => true,
            (None, _) => false,
        };
        // API key environments have no inference path any more: they are projected as disabled
        // and without models, so they cannot be picked, pinned or narrow other environments.
        let retired = auth_method == "api_key";
        let models: Vec<Value> = list(env.get("models"))
            .into_iter()
            .filter(|_| !retired)
            .filter(|m| m.as_str().is_some_and(|s| MODEL.is_match(s)))
            .collect();
        let status = env
            .get("status")
            .and_then(Value::as_str)
            .map(|s| js_trim(s).to_lowercase())
            .unwrap_or_default();
        let disabled = retired || !crate::gemini::env_enabled(env);
        // Only operator and host prerequisites belong here. An empty model list
        // would otherwise be a wildcard. The engine applies credential health.
        let auth_state = env.get("auth_state");
        let reason = if retired {
            json!("api_key_retired")
        } else if disabled {
            json!("disabled")
        } else if HARD_DOWN.contains(&status.as_str()) {
            json!(format!("env_{status}"))
        } else if env.get("oauth_imported") == Some(&Value::Bool(true)) {
            json!("oauth_imported")
        } else if truthy(auth_state) && auth_state.and_then(Value::as_str) != Some("authorized") {
            json!(format!("auth_{}", to_js_string(auth_state)))
        } else if let Some(rem) = prop(pref_ref, "remediation_reason")
            .and_then(Value::as_str)
            .map(js_trim)
            .filter(|s| !s.is_empty())
        {
            json!(rem)
        } else if prop(pref_ref, "schedulable") == Some(&Value::Bool(false)) {
            json!("manual_off")
        } else if auth_method == "oauth" && ctx.oauth_runtime_issue {
            json!("oauth_runtime_issue")
        } else if !truthy(auth_state)
            || env.get("models_discovered") != Some(&Value::Bool(true))
            || models.is_empty()
        {
            json!("env_not_ready")
        } else {
            Value::Null
        };
        let first = |a: &[Js<'_>]| -> Value {
            a.iter()
                .find(|v| truthy(**v))
                .and_then(|v| v.cloned())
                .unwrap_or(Value::Null)
        };
        let email = first(&[
            env.get("email"),
            prop(env.get("account"), "email"),
            prop(env.get("account"), "principal_email"),
            crate::js::path(
                Some(env),
                &["computer_profile", "account", "principal_email"],
            ),
        ]);
        let name = first(&[
            prop(pref_ref, "display_name"),
            env.get("display_name"),
            env.get("name"),
        ]);
        let mut m = Map::new();
        m.insert("id".into(), json!(id));
        for key in ["reset_7d", "quota_reset_at", "reset_at"] {
            if let Some(reset) = env.get(key) {
                m.insert(key.into(), reset.clone());
            }
        }
        if let Some(generation) = env.get("credential_generation") {
            m.insert("credential_generation".into(), generation.clone());
        }
        if let Some(p) = env.get("proxy_id") {
            m.insert("proxy_id".into(), p.clone());
        }
        m.insert("name".into(), name);
        m.insert("email".into(), email);
        m.insert("slot_code".into(), first(&[env.get("slot_code")]));
        m.insert(
            "owner_user_id".into(),
            owner.map(Value::String).unwrap_or(Value::Null),
        );
        m.insert("auth_method".into(), json!(auth_method));
        m.insert("auth_state".into(), first(&[auth_state]));
        m.insert(
            "status".into(),
            if status.is_empty() {
                Value::Null
            } else {
                json!(status)
            },
        );
        m.insert("disabled".into(), json!(disabled));
        m.insert(
            "oauth_imported".into(),
            json!(env.get("oauth_imported") == Some(&Value::Bool(true))),
        );
        m.insert("plan".into(), first(&[prop(env.get("account"), "plan")]));
        m.insert(
            "plan_id".into(),
            first(&[prop(env.get("account"), "plan_id")]),
        );
        let pref_mode = prop(pref_ref, "schedule_level_mode").and_then(Value::as_str);
        let pref_level = if pref_mode == Some("auto") {
            None
        } else {
            prop(pref_ref, "schedule_level").filter(|v| !is_nullish(Some(*v)))
        };
        let env_mode = env.get("schedule_level_mode").and_then(Value::as_str);
        let env_level = if env_mode == Some("auto") {
            None
        } else {
            env.get("schedule_level").filter(|v| !is_nullish(Some(*v)))
        };
        let manual_level = if pref_mode == Some("auto") {
            None
        } else {
            pref_level.or(env_level)
        };
        m.insert(
            "schedule_level".into(),
            manual_level.cloned().unwrap_or(Value::Null),
        );
        m.insert(
            "schedule_level_mode".into(),
            json!(if manual_level.is_some() {
                "manual"
            } else {
                "auto"
            }),
        );
        m.insert(
            "weight".into(),
            nullish_or(
                &[prop(pref_ref, "weight"), env.get("weight")],
                json!(DEFAULT_GEMINI_WEIGHT),
            ),
        );
        m.insert(
            "max_concurrency".into(),
            crate::js::n(normalize_concurrency(
                env.get("max_concurrency"),
                default_conc,
                MAX_CONCURRENCY,
            )),
        );
        m.insert(
            "max_sessions".into(),
            crate::js::n(normalize_concurrency(
                env.get("max_sessions"),
                default_sessions,
                256.0,
            )),
        );
        // Old hosts always projected the global session value; only concurrency was editable.
        m.insert(
            "concurrency_override".into(),
            env.get("concurrency_override")
                .cloned()
                .unwrap_or_else(|| json!(env["max_concurrency"].is_number())),
        );
        m.insert(
            "max_sessions_override".into(),
            json!(env["max_sessions_override"] == true),
        );
        m.insert("models".into(), Value::Array(models));
        m.insert(
            "account".into(),
            project_gemini_quota_account(env.get("account")),
        );
        m.insert("enabled".into(), json!(!disabled));
        m.insert("schedulable".into(), json!(reason.is_null()));
        m.insert("unschedulable_reason".into(), reason);
        m.insert("proxy_ready".into(), json!(proxy_ready));
        m.insert("license_ok".into(), json!(lic));
        for k in ["kernel_busy", "memory_pressure", "circuit_open"] {
            if let Some(b @ Value::Bool(_)) = env.get(k) {
                m.insert(k.into(), b.clone());
            }
        }
        for k in ["active_turns", "queued_turns", "runtime_max_concurrency"] {
            let x = crate::js::to_number(env.get(k));
            if x.is_finite() {
                m.insert(k.into(), crate::js::n(x));
            }
        }
        if let Some(w) = prop(pref_ref, "weight").filter(|w| !w.is_null()) {
            m.insert("weight".into(), w.clone());
        }
        out.push(Value::Object(m));
    }
    out
}

#[cfg(test)]
mod gemini_env_tests {
    use super::*;

    fn project(envs: &[Value]) -> Vec<Value> {
        let owner_of = |_: &str| -> Option<String> { None };
        let pool = json!({});
        let ctx = ProjectCtx {
            prefs: None,
            owner_of: &owner_of,
            proxy_ok: None,
            payload_mode_subscription: false,
            oauth_runtime_issue: false,
            pool_policy: &pool,
            crag_admission: None,
        };
        list_environments(envs, &ctx)
    }

    fn env(id: &str, onboarding: Option<Value>) -> Value {
        let mut e = json!({
            "id": id,
            "proxy_id": "px-1",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models": ["gemini-3-flash"],
            "models_discovered": true,
            "account": {"state": "ok"},
        });
        if let Some(o) = onboarding {
            e["onboarding"] = o;
        }
        e
    }

    #[test]
    fn projection_preserves_shared_weekly_priority_over_dedicated_and_short_windows() {
        let now = 1_800_000_000_000u64;
        let weekly = now + 84 * 3_600_000;
        let mut raw = env("grouped", None);
        raw["account"]["quota_groups"] = json!([
            {"name":"Claude", "windows":[{"id":"other-weekly", "reset_at":now+3_600_000}]},
            {"group":"Gemini", "id":"shared-weekly", "reset_at":weekly}
        ]);
        let mut direct = env("explicit", None);
        direct["account"]["reset_7d"] = json!(weekly);
        direct["account"]["quotas"] = json!([{"model":"gemini-3-flash", "reset_at":now+3_600_000}]);
        let levels = project(&[raw, direct])
            .iter()
            .map(|e| crate::tier::gemini_schedule_level_at(Some(e), None, None, now as f64, true).0)
            .collect::<Vec<_>>();
        assert_eq!(levels, [4.0, 4.0]);
    }

    #[test]
    fn authorized_environment_without_proxy_fails_proxy_admission() {
        let mut unbound = env("gemini-unbound", None);
        unbound["proxy_id"] = Value::Null;
        let projected = project(&[unbound]);
        assert_eq!(projected[0]["enabled"], true);
        let telemetry = crate::telemetry::gemini_update(&projected[0], None).unwrap();
        assert_eq!(telemetry["proxy_ready"], false);
    }

    #[test]
    fn legacy_authorized_environment_without_onboarding_stays_schedulable() {
        let mut unverified = env("gemini-unverified", None);
        unverified["auth_state"] = json!("unverified");
        let out = project(&[env("gemini-legacy", None), unverified]);
        assert!(out[0].get("healthy").is_none());
        assert_eq!(out[0]["schedulable"], json!(true));
        let telemetry = crate::telemetry::gemini_update(&out[1], None).unwrap();
        assert_eq!(telemetry["schedulable"], false);
        assert_eq!(telemetry["unschedulable_reason"], "auth_unverified");
    }

    #[test]
    fn api_key_environment_is_disabled_and_does_not_narrow_oauth_models() {
        let oauth = env("g-oauth", None);
        let mut key = env("g-key", None);
        key["auth_method"] = json!("api_key");
        key["models"] = json!(["gemini-3-flash", "gemini-only-on-key"]);
        let out = project(&[oauth, key]);
        assert_eq!(out[1]["schedulable"], false);
        assert_eq!(out[1]["unschedulable_reason"], "api_key_retired");
        let snapshot = crate::build_config_snapshot(&crate::TopologyInput {
            gemini_envs: out,
            ..Default::default()
        })
        .snapshot;
        let node = |key: &str| {
            snapshot["nodes"]
                .as_array()
                .expect("nodes")
                .iter()
                .find(|n| n["node_key"] == key)
                .expect("node")
        };
        assert_eq!(node("gemini_env:g-key")["enabled"], false);
        assert_eq!(node("gemini_env:g-oauth")["enabled"], true);
        assert!(node("gemini_env:g-oauth").get("model_allowlist").is_none());
    }

    #[test]
    fn onboarding_and_account_metadata_are_not_admission_verdicts() {
        let mut env = env("g1", Some(json!({"status":"failed"})));
        env["account"] = json!({"state":"reauth_required","eligibility":"ineligible"});
        let mut projected = project(&[env]);
        assert_eq!(projected[0]["schedulable"], true);
        projected[0]["healthy"] = json!(false);
        projected[0]["health_reason"] = json!("account_ineligible");
        let telemetry = crate::telemetry::gemini_update(&projected[0], None).unwrap();
        assert_eq!(telemetry["schedulable"], true);
        assert!(telemetry["unschedulable_reason"].is_null());
    }

    #[test]
    fn gemini_auto_weight_preserves_auto_mode_prefers_weekly_reset_and_emits_telemetry() {
        let now = 1_800_000_000_000.0;
        let iso = |delta_ms: f64| -> String {
            vm2_core::jscompat_local::time::iso_millis(now + delta_ms).unwrap()
        };
        let raw_auto_3d = json!({
            "id": "gem-auto-3d",
            "proxy_id": "px-1",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models": ["gemini-3-flash"],
            "models_discovered": true,
            "account": {
                "state": "ok",
                "quota_groups": [{
                    "name": "gemini",
                    "windows": [
                        { "id": "gemini-5h", "period": "5h", "remaining_fraction": 0.8, "reset_at": iso(2.0 * 3_600_000.0) },
                        { "id": "gemini-weekly", "period": "weekly", "remaining_fraction": 0.6, "reset_at": iso(3.5 * 86_400_000.0) }
                    ]
                }]
            }
        });
        let raw_auto_soon = json!({
            "id": "gem-auto-soon",
            "proxy_id": "px-1",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models": ["gemini-3-flash"],
            "models_discovered": true,
            "account": {
                "state": "ok",
                "quota_groups": [{
                    "name": "gemini",
                    "windows": [
                        { "id": "gemini-weekly", "period": "weekly", "remaining_fraction": 0.4, "reset_at": iso(12.0 * 3_600_000.0) }
                    ]
                }]
            }
        });
        let raw_manual = json!({
            "id": "gem-manual",
            "proxy_id": "px-1",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models": ["gemini-3-flash"],
            "models_discovered": true,
            "account": { "state": "ok" }
        });
        let prefs_fn = |id: &str| -> Value {
            match id {
                "gem-auto-3d" => json!({ "schedule_level": 5, "schedule_level_mode": "auto" }),
                "gem-manual" => json!({ "schedule_level": 9, "schedule_level_mode": "manual" }),
                _ => Value::Null,
            }
        };
        let owner_of = |_: &str| -> Option<String> { None };
        let pool = json!({});
        let pctx = ProjectCtx {
            prefs: Some(&prefs_fn),
            owner_of: &owner_of,
            proxy_ok: None,
            payload_mode_subscription: false,
            oauth_runtime_issue: false,
            pool_policy: &pool,
            crag_admission: None,
        };
        let projected = list_environments(&[raw_auto_3d, raw_auto_soon, raw_manual], &pctx);
        assert_eq!(projected[0]["schedule_level_mode"], json!("auto"));
        assert_eq!(projected[0]["schedule_level"], Value::Null);
        assert_eq!(projected[1]["schedule_level_mode"], json!("auto"));
        assert_eq!(projected[1]["schedule_level"], Value::Null);
        assert_eq!(projected[2]["schedule_level_mode"], json!("manual"));
        assert_eq!(projected[2]["schedule_level"], json!(9));

        let mut gemini_prefs = Map::new();
        gemini_prefs.insert(
            "gem-auto-3d".into(),
            json!({ "schedule_level": 5, "schedule_level_mode": "auto" }),
        );
        gemini_prefs.insert("gem-manual".into(), json!({ "schedule_level": 9 }));

        let input = crate::TopologyInput {
            gemini_envs: projected.clone(),
            gemini_prefs: gemini_prefs.clone(),
            routing: json!({ "pool": { "reset_priority": true } }),
            config_version: 1,
            now_ms: now,
            ..Default::default()
        };
        let out = crate::build_config_snapshot(&input);
        let nodes = out.snapshot["nodes"].as_array().expect("nodes");
        let find = |k: &str| {
            nodes
                .iter()
                .find(|n| n["node_key"].as_str() == Some(k))
                .expect(k)
        };
        // 3.5d weekly reset -> full_days = 3 -> tier = 7 - 3 = 4 (NOT 7 from 5h, NOT manual 5!).
        let n3d = find("gemini_env:gem-auto-3d");
        assert_eq!(n3d["weight_tier_mode"], json!("auto7d_reset"));
        assert_eq!(n3d["weight_tier"], json!(4));
        assert_eq!(n3d["auto_weight_tier"], json!(4));
        // 12h weekly reset -> full_days = 0 -> tier = 7.
        let nsoon = find("gemini_env:gem-auto-soon");
        assert_eq!(nsoon["weight_tier_mode"], json!("auto7d_reset"));
        assert_eq!(nsoon["weight_tier"], json!(7));
        assert_eq!(nsoon["auto_weight_tier"], json!(7));
        // Manual override 9 stays manual.
        let nman = find("gemini_env:gem-manual");
        assert_eq!(nman["weight_tier_mode"], json!("manual"));
        assert_eq!(nman["weight_tier"], json!(9));
        assert_eq!(nman["auto_weight_tier"], Value::Null);

        // With reset_priority = false, auto nodes flatten to manual tier 1.
        let mut off_input = input.clone();
        off_input.routing = json!({ "pool": { "reset_priority": false } });
        let off_out = crate::build_config_snapshot(&off_input);
        let off_n3d = off_out.snapshot["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["node_key"] == json!("gemini_env:gem-auto-3d"))
            .unwrap();
        assert_eq!(off_n3d["weight_tier_mode"], json!("manual"));
        assert_eq!(off_n3d["weight_tier"], json!(1));
        assert_eq!(off_n3d["auto_weight_tier"], Value::Null);

        // Telemetry emits quota_reset_7d_at_ms matching the weekly reset.
        let live_ctx = crate::telemetry::LiveCtx::default();
        let slot_live = |_: &Value| crate::telemetry::SlotLive::default();
        let gem_ext = |_: &str, _: &str| 0.0;
        let batch = crate::telemetry::build_telemetry_batch(
            &input,
            &crate::telemetry::BatchLive {
                ipv6_enabled: false,
                proxy_pool: None,
                ctx: &live_ctx,
                omit_codex_dynamic: true,
                slot_live: &slot_live,
                gemini_external: &gem_ext,
            },
        );
        let t3d = batch
            .iter()
            .find(|u| u["node_key"] == json!("gemini_env:gem-auto-3d"))
            .expect("gemini telemetry update");
        assert_eq!(
            t3d["quota_reset_7d_at_ms"].as_f64(),
            Some((now + 3.5 * 86_400_000.0).floor())
        );

        // Non-"weekly" long-horizon quota_groups ("7d" or omitted period) must NOT collapse to 5h (P7).
        let env_7d_label = json!({
            "id": "gem-7d",
            "account": {
                "quota_groups": [{
                    "name": "gemini",
                    "windows": [
                        { "id": "gemini-5h", "period": "5h", "reset_at": iso(2.0 * 3_600_000.0) },
                        { "id": "gemini-7d", "period": "7d", "reset_at": iso(4.5 * 86_400_000.0) }
                    ]
                }]
            }
        });
        assert_eq!(
            crate::tier::resolve_gemini_auto_reset_at_ms(Some(&env_7d_label), now),
            Some((now + 4.5 * 86_400_000.0).floor())
        );
        let env_unlabeled_long = json!({
            "id": "gem-unlabeled",
            "account": {
                "quota_groups": [{
                    "name": "gemini",
                    "windows": [
                        { "id": "gemini-5h", "period": "5h", "reset_at": iso(2.0 * 3_600_000.0) },
                        { "id": "gemini", "reset_at": iso(4.5 * 86_400_000.0) }
                    ]
                }]
            }
        });
        assert_eq!(
            crate::tier::resolve_gemini_auto_reset_at_ms(Some(&env_unlabeled_long), now),
            Some((now + 4.5 * 86_400_000.0).floor())
        );
        let (lvl, auto) =
            crate::tier::gemini_schedule_level_at(Some(&env_unlabeled_long), None, None, now, true);
        assert!(auto);
        assert_eq!(lvl, 3.0);
    }
}
