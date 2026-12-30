//! The leader-only Gemini background tasks of server.mjs:3444-3663, on vm2-jobs:
//!
//! | Node | job | cadence |
//! |---|---|---|
//! | `maintainGeminiSub` (subscription recover + expired-quota refresh) | `gemini_subscription_maintain` | 15 s, first run at activation |
//! | `warmGemini` (`warmGeminiEnvironments` + scheduler reconcile) | `gemini_prewarm` | 30 s, first run at activation |
//! | `runStartupGeminiWarm` (bounded retries 5/10/20 s until the host lists environments) | inside `gemini_prewarm` | once per activation |
//! | `checkGemini` (`checkGeminiAccounts`) | `gemini_account_check` | 60 s, first run one period after activation |
//! | `geminiUsageProbeMonitor.start({ immediate: false })` | `gemini_usage_probe` | 1 s driver of the monitor's own timer |
//!
//! All four are single-flight (Node's `warmingGemini` / `checkingGeminiAccounts` /
//! `maintainingGeminiSub` flags) and stop with leadership (`onLeaderStop`). Node skips the warm
//! and the checks under `KIN_CRS_MOCK=1`; so does [`register`].
//!
//! Ported functions: `warmGeminiEnvironments` (routes.mjs:2036-2103), `checkGeminiAccounts`
//! (:2431-2645), `createGeminiPanelUsageProbeMonitor` (:2650-2740).

use crate::collab::{ProxyPoolView, SchedulerView, SlotSync};
use crate::envview::{ProxyForOpts, proxy_for, sha256_hex};
use crate::error::PanelError;
use crate::host_api::HostApi;
use crate::inventory::normalize_owner_id;
use crate::jsv::{self, empty, to_js_string, truthy};
use crate::panel::{GeminiPanel, valid_id};
use crate::prefs::{SlotPrefs, merge_slot_prefs_into_envs};
use crate::reconcile::gemini_slot_id;
use crate::usage_probe::{ProbeBackend, ProbeError, ProbePolicy, UsageProbeMonitor};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::sync::Arc;
use std::time::Duration;
use vm2_jobs::{JobCtx, JobFuture, JobOutcome, JobRunner, JobSpec};

pub const SUBSCRIPTION_EVERY: Duration = Duration::from_secs(15);
pub const PREWARM_EVERY: Duration = Duration::from_secs(30);
pub const ACCOUNT_CHECK_EVERY: Duration = Duration::from_secs(60);
pub const USAGE_PROBE_TICK: Duration = Duration::from_secs(1);
pub const STARTUP_RETRY_DELAYS_MS: [u64; 3] = [5_000, 10_000, 20_000];

/// Jobs Node runs once right at leader activation (`maintainGeminiSub()` after `setInterval`):
/// integration calls `JobRunner::trigger` for these from its activation hook. Prewarm and the
/// usage-probe driver tick every second and detect activation themselves.
pub const ACTIVATION_JOBS: &[&str] = &["gemini_subscription_maintain"];

fn obj(entries: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in entries {
        m.insert(k.to_owned(), v);
    }
    Value::Object(m)
}

/// Whether an action Google asks for can lift the rejection without a new login. Such accounts
/// are tested again every hour, so they never count as quarantined here.
fn is_retested_action(action: &Value) -> bool {
    matches!(
        action.as_str(),
        Some("verify_account" | "change_location" | "change_client" | "check_eligibility")
    )
}

/// Whether a live node's `health_verdict` indicates a state no background test can lift
/// (`AccountBanned` / `CredentialRevoked` / `BanSuspected` / `reauth_required`).
pub fn is_quarantined_health_verdict(verdict: &Value) -> bool {
    if !verdict.is_object() {
        return false;
    }
    if is_retested_action(&verdict["credential"]["action"]) {
        return false;
    }
    if verdict.get("quarantined") == Some(&Value::Bool(true)) {
        return true;
    }
    if verdict
        .get("gemini")
        .and_then(|g| g.get("status"))
        .and_then(Value::as_str)
        .is_some_and(|s| matches!(s, "reauth_required" | "account_banned"))
    {
        return true;
    }
    if let Some(cred) = verdict.get("credential") {
        if let Some(s) = cred.as_str() {
            if matches!(
                s,
                "banned"
                    | "revoked"
                    | "needs_user_action"
                    | "AccountBanned"
                    | "CredentialRevoked"
                    | "NeedsUserAction"
            ) {
                return true;
            }
        } else if let Some(obj) = cred.as_object() {
            if ["needs_user_action", "NeedsUserAction"]
                .iter()
                .filter_map(|key| obj.get(*key))
                .any(|inner| !is_retested_action(&inner["action"]))
            {
                return true;
            }
        }
    }
    if let Some(findings) = verdict.get("findings").and_then(Value::as_array) {
        for f in findings {
            if let Some(code) = f.get("code").and_then(Value::as_str) {
                if matches!(
                    code,
                    "account_banned"
                        | "credential_revoked"
                        | "reauth"
                        | "AccountBanned"
                        | "CredentialRevoked"
                ) {
                    return true;
                }
            }
        }
    }
    false
}

/// The pieces of the panel world the background tasks share with the panel.
#[derive(Clone)]
pub struct Background {
    pub panel: Arc<GeminiPanel>,
}

impl Background {
    fn host(&self) -> &dyn HostApi {
        self.panel.deps.host.as_ref()
    }

    fn pool(&self) -> Option<&dyn ProxyPoolView> {
        self.panel.deps.proxy_pool.as_deref()
    }

    fn prefs(&self) -> &SlotPrefs {
        &self.panel.deps.prefs
    }

    fn scheduler(&self) -> &dyn SchedulerView {
        self.panel.deps.scheduler.as_ref()
    }

    fn slot_sync(&self) -> &dyn SlotSync {
        self.panel.deps.slot_sync.as_ref()
    }

    fn owner_of(&self, id: &str) -> Option<String> {
        normalize_owner_id(self.panel.env_owner_of(id).as_deref())
    }

    /// `{ proxy_id, proxy_url, egress_options? }` for an environment's bound proxy.
    fn target(
        &self,
        env: &Value,
        owner: Option<&str>,
    ) -> Result<(String, Option<Value>), PanelError> {
        let proxy_id = env.get("proxy_id").map(to_js_string).unwrap_or_default();
        let url = proxy_for(
            self.pool(),
            &proxy_id,
            ProxyForOpts {
                owner,
                ..ProxyForOpts::default()
            },
        )?;
        Ok((url, self.panel.egress_options_for(&proxy_id, owner)))
    }

    /// `warmGeminiEnvironments({ callHost, proxyPool, geminiOwnersRepo })` -> report.
    pub async fn warm_environments(&self) -> Value {
        let mut warmed = 0;
        let mut warming = 0;
        let mut skipped = 0;
        let report = |w: i64, wi: i64, s: i64| {
            obj(vec![
                ("warmed", w.into()),
                ("warming", wi.into()),
                ("skipped", s.into()),
            ])
        };
        let Ok(view) = self.host().call("list", empty()).await else {
            return report(0, 0, 0);
        };
        let Some(envs) = view.get("environments").and_then(Value::as_array) else {
            return report(0, 0, 0);
        };
        if view.get("payload_state").and_then(Value::as_str) != Some("installed")
            || view.get("oauth_runtime_issue").is_some_and(truthy)
        {
            return report(0, 0, 0);
        }
        let crag_mode =
            view.get("payload_mode").and_then(Value::as_str) == Some("crag_subscription");
        if self.pool().is_none() {
            return report(0, 0, 0);
        }
        let ids: Vec<_> = envs
            .iter()
            .filter_map(|e| e.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let runtime = self.scheduler().environment_restrictions(&ids);
        let prefs = self.prefs().snapshot();
        for env in envs {
            let id = env
                .get("id")
                .and_then(Value::as_str)
                .filter(|i| valid_id(i));
            let Some(id) = id else {
                skipped += 1;
                continue;
            };
            let verdict = runtime
                .get(id)
                .map_or(&Value::Null, |v| &v["liveNode"]["health_verdict"]);
            if prefs.resolved(id)["schedulable"] == false
                || env.get("auth_state").and_then(Value::as_str) == Some("disabled")
                || is_quarantined_health_verdict(verdict)
            {
                skipped += 1;
                continue;
            }
            if env.get("auth_method").and_then(Value::as_str) == Some("api_key")
                || env.get("oauth_imported") == Some(&Value::Bool(true))
                || env.get("auth_state").and_then(Value::as_str) != Some("authorized")
                || (crag_mode
                    && env.get("crag_license").and_then(|l| l.get("valid"))
                        != Some(&Value::Bool(true)))
            {
                skipped += 1;
                continue;
            }
            if env.get("runtime_ready") == Some(&Value::Bool(true))
                && env.get("models_discovered") == Some(&Value::Bool(true))
            {
                warmed += 1;
                continue;
            }
            let owner = self.owner_of(id);
            let Ok((url, egress)) = self.target(env, owner.as_deref()) else {
                skipped += 1;
                continue;
            };
            let mut payload = Map::new();
            payload.insert("id".into(), Value::from(id));
            payload.insert(
                "proxy_id".into(),
                env.get("proxy_id").cloned().unwrap_or(Value::Null),
            );
            payload.insert("proxy_url".into(), Value::from(url.as_str()));
            payload.insert("proxy_sha256".into(), Value::from(sha256_hex(&url)));
            if let Some(e) = egress {
                payload.insert("egress_options".into(), e);
            }
            match self.host().call("warm", Value::Object(payload)).await {
                Ok(res)
                    if res.get("runtime_ready") == Some(&Value::Bool(true))
                        || res.get("warmed") == Some(&Value::Bool(true)) =>
                {
                    warmed += 1
                }
                Ok(res) if res.get("warming") == Some(&Value::Bool(true)) => warming += 1,
                _ => skipped += 1,
            }
        }
        report(warmed, warming, skipped)
    }

    /// `syncGeminiEnvsToScheduler(view, reason, { forceConfigSync })` -> environment count.
    async fn sync_envs_to_scheduler(
        &self,
        view: &Value,
        reason: &str,
        force_config_sync: bool,
    ) -> usize {
        let Some(envs) = view.get("environments").and_then(Value::as_array) else {
            return 0;
        };
        let enriched = merge_slot_prefs_into_envs(envs, self.prefs());
        self.slot_sync().sync_for_read(&enriched, true);
        if force_config_sync {
            self.scheduler().sync_config_now(reason).await;
        }
        enriched.len()
    }

    /// One `warmGemini` pass; returns the number of environments the scheduler now knows.
    pub async fn prewarm_once(&self, prev_count: usize) -> Result<usize, PanelError> {
        self.warm_environments().await;
        let view = self.host().call("list", empty()).await?;
        let has_envs = view
            .get("environments")
            .and_then(Value::as_array)
            .is_some_and(|l| !l.is_empty());
        Ok(self
            .sync_envs_to_scheduler(
                &view,
                "gemini_periodic_warm_recovered",
                prev_count == 0 && has_envs,
            )
            .await)
    }

    /// `runStartupGeminiWarm` once; `Ok(count)`.
    pub async fn startup_warm_once(&self) -> Result<usize, PanelError> {
        let view = self.host().call("list", empty()).await?;
        Ok(self
            .sync_envs_to_scheduler(&view, "gemini_startup_warm", true)
            .await)
    }

    /// `checkGeminiAccounts({ ..., force: false })` -> report.
    pub async fn check_accounts(&self, token_refresh_stagger: Duration) -> Value {
        let mut checked = 0;
        let mut ok_n = 0;
        let mut errors = 0;
        let mut skipped = 0;
        let mut token_refreshed = 0;
        let mut token_refresh_errors = 0;
        let report = |c: i64, o: i64, e: i64, s: i64, tr: i64, te: i64| {
            obj(vec![
                ("checked", c.into()),
                ("ok", o.into()),
                ("errors", e.into()),
                ("skipped", s.into()),
                ("token_refreshed", tr.into()),
                ("token_refresh_errors", te.into()),
            ])
        };
        let routing = (self.panel.deps.routing)();
        let interval_secs = routing
            .get("gemini")
            .and_then(|g| g.get("pool"))
            .and_then(|p| jsv::is_integer(p.get("account_check_interval_secs")))
            .unwrap_or(300.0);
        if interval_secs == 0.0 {
            return report(0, 0, 0, 0, 0, 0);
        }
        let interval_ms = interval_secs.max(60.0) * 1000.0;
        let skew_secs: i64 = 600;
        let skew_ms = skew_secs as f64 * 1000.0;
        let Ok(view) = self.host().call("list", empty()).await else {
            return report(0, 0, 0, 0, 0, 0);
        };
        let Some(envs) = view.get("environments").and_then(Value::as_array).cloned() else {
            return report(0, 0, 0, 0, 0, 0);
        };
        if view.get("payload_state").and_then(Value::as_str) != Some("installed") {
            return report(0, 0, 0, 0, 0, 0);
        }
        let merged = merge_slot_prefs_into_envs(&envs, self.prefs());
        self.slot_sync().sync_for_read(&merged, true);
        if self.pool().is_none() {
            return report(0, 0, 0, 0, 0, 0);
        }
        let ts = self.panel.now() as f64;
        let ids: Vec<_> = envs
            .iter()
            .filter_map(|e| e["id"].as_str().map(str::to_owned))
            .collect();
        let runtime = self.scheduler().environment_restrictions(&ids);
        let mut token_attempted = 0;
        for env in &envs {
            let id = env
                .get("id")
                .and_then(Value::as_str)
                .filter(|i| valid_id(i));
            let auth = env.get("auth_state").and_then(Value::as_str);
            let refresh_only = env["credential_state"]["state"] == "refreshable"
                && env["credential_state"]["has_access"] == false
                && env["credential_state"]["has_refresh"] == true
                && env["onboarding"]["current_step"] != "token_exchange";
            let verdict = id
                .and_then(|id| runtime.get(id))
                .map_or(&Value::Null, |v| &v["liveNode"]["health_verdict"]);
            let Some(id) = id.filter(|_| {
                env["auth_method"] != "api_key"
                    && auth != Some("disabled")
                    && (auth == Some("authorized")
                        || (auth == Some("reauth_required") && refresh_only))
                    && !is_quarantined_health_verdict(verdict)
            }) else {
                skipped += 1;
                continue;
            };
            let checked_at = env
                .get("account")
                .and_then(|a| a.get("checked_at"))
                .filter(|v| truthy(v))
                .and_then(Value::as_str)
                .and_then(jsv::date_parse);
            let needs_full = checked_at.is_none_or(|c| ts - c >= interval_ms);
            let owner = self.owner_of(id);
            if !needs_full || refresh_only {
                let cred = env
                    .get("credential_state")
                    .filter(|c| matches!(c, Value::Object(_) | Value::Array(_)));
                let pref = self.prefs().resolved(id);
                let blocked = pref.get("schedulable") == Some(&Value::Bool(false));
                let method = match env.get("auth_method") {
                    Some(m) if truthy(m) => to_js_string(m),
                    _ => "oauth".to_owned(),
                };
                let cf = |k: &str| cred.and_then(|c| c.get(k));
                let expires = jsv::finite(cf("expires_at"));
                let needs_refresh = !blocked
                    && method == "oauth"
                    && env.get("oauth_imported") != Some(&Value::Bool(true))
                    && cf("has_refresh") == Some(&Value::Bool(true))
                    && (cf("state").and_then(Value::as_str).is_some_and(|s| {
                        matches!(s, "refresh_window" | "expired_refreshable" | "refreshable")
                    }) || expires.is_some_and(|e| e <= ts + skew_ms));
                if !needs_refresh {
                    skipped += 1;
                    continue;
                }
                let Ok((url, egress)) = self.target(env, owner.as_deref()) else {
                    skipped += 1;
                    continue;
                };
                if token_attempted > 0 && !token_refresh_stagger.is_zero() {
                    tokio::time::sleep(token_refresh_stagger).await;
                }
                token_attempted += 1;
                let mut payload = Map::new();
                payload.insert("id".into(), Value::from(id));
                payload.insert(
                    "proxy_id".into(),
                    env.get("proxy_id").cloned().unwrap_or(Value::Null),
                );
                payload.insert("proxy_url".into(), Value::from(url));
                payload.insert("periodic".into(), Value::Bool(true));
                payload.insert("skew_seconds".into(), Value::from(skew_secs));
                if let Some(e) = egress {
                    payload.insert("egress_options".into(), e);
                }
                match self
                    .host()
                    .call("token-refresh", Value::Object(payload))
                    .await
                {
                    Ok(mut res) => {
                        let ok_refresh = res.get("ok") == Some(&Value::Bool(true));
                        self.refresh_event(id, ok_refresh);
                        if ok_refresh && res.get("refreshed") == Some(&Value::Bool(true)) {
                            token_refreshed += 1;
                            self.test_after_refresh(id, env, &res["environment"], refresh_only)
                                .await;
                        } else if res["error_code"] == "invalid_grant" {
                            res["credential_generation"] = env["credential_generation"].clone();
                            self.scheduler().model_result(id, "", &res);
                            token_refresh_errors += 1;
                        } else if !ok_refresh {
                            token_refresh_errors += 1;
                            if res["error_code"] == "gemini_account_ineligible" {
                                self.test_after_refresh(id, env, &res, false).await;
                            }
                        }
                    }
                    Err(_) => {
                        self.refresh_event(id, false);
                        token_refresh_errors += 1;
                    }
                }
                continue;
            }
            let pref = self.prefs().resolved(id);
            let blocked = pref.get("schedulable") == Some(&Value::Bool(false));
            if blocked || is_quarantined_health_verdict(verdict) {
                skipped += 1;
                continue;
            }
            let Ok((url, egress)) = self.target(env, owner.as_deref()) else {
                skipped += 1;
                continue;
            };
            let mut payload = Map::new();
            payload.insert("id".into(), Value::from(id));
            payload.insert(
                "proxy_id".into(),
                env.get("proxy_id").cloned().unwrap_or(Value::Null),
            );
            payload.insert("proxy_url".into(), Value::from(url));
            payload.insert("periodic".into(), Value::Bool(true));
            if let Some(e) = egress {
                payload.insert("egress_options".into(), e);
            }
            match self.host().call("refresh", Value::Object(payload)).await {
                Ok(mut refreshed) => {
                    checked += 1;
                    if refreshed["error_code"] == "gemini_account_ineligible"
                        || refreshed["token_refreshed"] == true
                    {
                        self.test_after_refresh(id, env, &refreshed, false).await;
                    } else if refreshed["error_code"] == "invalid_grant"
                        || refreshed["account"]["error_code"] == "invalid_grant"
                    {
                        refreshed["credential_generation"] = env["credential_generation"].clone();
                        refreshed["error_code"] = Value::from("invalid_grant");
                        self.scheduler().model_result(id, "", &refreshed);
                    }
                    let ok_r = refreshed
                        .get("account")
                        .and_then(|a| a.get("state"))
                        .and_then(Value::as_str)
                        == Some("ok")
                        && refreshed["token_refresh_failed"] != true
                        && refreshed.get("auth_state").and_then(Value::as_str)
                            == Some("authorized");
                    self.refresh_event(id, ok_r);
                    if ok_r {
                        ok_n += 1;
                    } else {
                        errors += 1;
                    }
                }
                Err(_) => {
                    self.refresh_event(id, false);
                    errors += 1;
                }
            }
        }
        report(
            checked,
            ok_n,
            errors,
            skipped,
            token_refreshed,
            token_refresh_errors,
        )
    }

    async fn test_after_refresh(
        &self,
        id: &str,
        before: &Value,
        after: &Value,
        refresh_only: bool,
    ) {
        if before["auth_state"] == "disabled" || after["auth_state"] == "disabled" {
            return;
        }
        let runtime = self.scheduler().environment_restriction(id);
        let verdict = &runtime["liveNode"]["health_verdict"];
        let health = &verdict["gemini"];
        // A revoked credential reports the same status and only differs in its reason.
        let needs_login =
            health["status"] == "reauth_required" && health["reason"] != "oauth_revoked";
        if is_quarantined_health_verdict(verdict) && !needs_login {
            return;
        }
        let changed = after["credential_generation"].is_string()
            && after["credential_generation"] != before["credential_generation"];
        if changed || refresh_only {
            self.scheduler()
                .sync_config_now("gemini_token_recovered")
                .await;
        }
        // A slot an operator stopped is not tested in the background.
        if self.prefs().resolved(id)["schedulable"] == false {
            return;
        }
        if crate::onboarding::resumable(&after["onboarding"]) {
            return;
        }
        // check_models owns deadlines and group selection. Refreshing an access
        // token alone does not invalidate the current credential's verdict.
        let recovered =
            before["auth_state"] == "reauth_required" && after["auth_state"] == "authorized";
        if !changed && !recovered {
            // A successful usage probe can renew an authorized host despite a
            // stale reauth verdict. Only the ensuing model test can admit it.
            if needs_login {
                if after["auth_state"] != "authorized"
                    || after["error_code"] == "gemini_account_ineligible"
                {
                    return;
                }
            } else if !health["next_probe_at_ms"].is_null() {
                return;
            }
        }
        self.run_model_test(id, None, None).await;
    }

    async fn run_model_test(&self, id: &str, model: Option<&str>, group: Option<&str>) {
        if let Err(error) = self.panel.retest(id, model, group).await {
            tracing::warn!(
                env = id,
                code = error.code(),
                "Gemini model test could not start"
            );
        }
    }

    pub async fn check_models(&self) -> Result<(), PanelError> {
        use futures_util::{StreamExt, stream};
        enum Job {
            Resume(Value),
            Test {
                model: Option<String>,
                group: Option<String>,
            },
        }
        let view = self.host().call("list", empty()).await?;
        let Some(envs) = view["environments"].as_array() else {
            return Ok(());
        };
        let prefs = self.prefs().snapshot();
        let ids: Vec<_> = envs
            .iter()
            .filter_map(|e| e["id"].as_str().map(str::to_owned))
            .collect();
        let runtime = self.scheduler().environment_restrictions(&ids);
        let now = self.panel.now();
        let mut jobs = Vec::new();
        for env in envs {
            let Some(id) = env["id"].as_str().filter(|id| valid_id(id)) else {
                continue;
            };
            if env["auth_method"] == "api_key"
                || env["auth_state"] == "disabled"
                || env["oauth_imported"] == true
                || self.panel.onboarding.is_running(id)
                || prefs.resolved(id)["schedulable"] == false
            {
                continue;
            }
            let verdict = runtime
                .get(id)
                .map_or(&Value::Null, |v| &v["liveNode"]["health_verdict"]);
            if is_quarantined_health_verdict(verdict)
                && verdict["gemini"]["status"] != "ban_suspected"
            {
                continue;
            }
            let health = &verdict["gemini"];
            if env["auth_state"] != "authorized" {
                // A markerless refresh-only profile still has an agy recovery path.
                // Only a bound host has a Gemini verdict to reconcile.
                if env["auth_state"] == "reauth_required"
                    && health.is_object()
                    && env["credential_state"]["state"] != "refreshable"
                {
                    self.scheduler().model_result(
                        id,
                        "",
                        &serde_json::json!({
                            "error_code":"host_reauth_required",
                            "credential_generation":env["credential_generation"],
                        }),
                    );
                }
                continue;
            }
            let ob = &env["onboarding"];
            let mut proxy_restored_sent = false;
            if health["runtime_fault"] == "gemini_proxy_unavailable"
                && self.panel.test_runs.is_leader()
                && self.panel.has_usable_proxy(id, env)
            {
                self.scheduler().model_result(
                    id,
                    "",
                    &serde_json::json!({
                        "error_code": "gemini_proxy_restored",
                        "credential_generation": env["credential_generation"],
                    }),
                );
                proxy_restored_sent = true;
            }
            if crate::onboarding::resumable(ob) {
                if !proxy_restored_sent
                    && health["runtime_fault"] == "gemini_proxy_unavailable"
                    && health["next_probe_at_ms"]
                        .as_i64()
                        .is_some_and(|at| at > now)
                {
                    continue;
                }
                if !self.panel.onboarding.retry_due(id, ob, now) {
                    continue;
                }
                let since = ob["updated_at"]
                    .as_str()
                    .and_then(jsv::date_parse)
                    .map_or(now, |t| t as i64);
                jobs.push((since, id.to_owned(), Job::Resume(ob.clone())));
                continue;
            }
            if !health.is_object()
                || env["models_discovered"] != true
                || matches!(ob["status"].as_str(), Some("pending" | "running"))
            {
                continue;
            }
            let initial_limit = health["initial_group_limit"] == true;
            let groups = health["groups"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            let group_due = groups.iter().any(|g| {
                g["recovery"]["next_probe_at_ms"]
                    .as_i64()
                    .is_some_and(|at| at <= now)
            });
            let due = health["next_probe_at_ms"]
                .as_i64()
                .is_some_and(|at| at <= now)
                || group_due;
            let quota_or_rate_limited = health["reason"].as_str().is_some_and(|r| {
                let lower = r.to_ascii_lowercase();
                lower.contains("quota_exhausted")
                    || lower.contains("rate_limit")
                    || lower == "resource_exhausted"
            }) || !groups.is_empty();
            let missing = due && health["last_test"]["http_status"] == 404;
            let proxy_retry =
                due && health["runtime_fault"] == "gemini_proxy_unavailable" && !groups.is_empty();
            let requested = if missing || (initial_limit && !due) || proxy_retry {
                let after = health["last_test"]["model"].as_str().filter(|_| missing);
                let Some(model) = self.panel.next_probe_model(env, after, groups, now) else {
                    // All visible groups may still be waiting. Check the binding
                    // locally without using a quota-limited model as a probe.
                    if proxy_retry
                        && !proxy_restored_sent
                        && self.panel.test_runs.is_leader()
                        && self.panel.has_usable_proxy(id, env)
                    {
                        self.scheduler().model_result(
                            id,
                            "",
                            &serde_json::json!({
                                "error_code":"gemini_proxy_restored",
                                "credential_generation":env["credential_generation"],
                            }),
                        );
                    }
                    continue;
                };
                Some(model)
            } else if initial_limit {
                None
            } else {
                // Only keep a scheduler-suggested recheck model if this account can actually see it;
                // otherwise let `retest` pick from the environment's visible models (neon > helium > gemini-*).
                self.scheduler().recheck_model(id).and_then(|suggested| {
                    self.panel
                        .test_model(env, Some(&suggested), None, |m| m == suggested)
                })
            };
            if !due
                && requested.is_none()
                && !(health["status"] == "initializing" && health["next_probe_at_ms"].is_null())
            {
                continue;
            }
            let account_probe = (health["status"] == "restricted" && !initial_limit)
                || health["status"] == "ban_suspected"
                || (!health["runtime_fault"].is_null() && !proxy_restored_sent);
            if account_probe && !due {
                continue;
            }
            let mut group = requested
                .as_deref()
                .filter(|_| initial_limit)
                .and_then(|model| self.scheduler().quota_group(model));
            if due && !account_probe && requested.is_none() {
                group = groups
                    .iter()
                    .filter_map(|g| {
                        let at = g["recovery"]["next_probe_at_ms"].as_i64()?;
                        let scope = g["scope"]["id"].as_str()?;
                        (at <= now
                            && self
                                .panel
                                .test_model(env, None, None, |model| {
                                    self.scheduler().quota_group(model).as_deref() == Some(scope)
                                })
                                .is_some())
                        .then_some((at, scope))
                    })
                    .min_by_key(|(at, _)| *at)
                    .map(|(_, scope)| scope.to_owned());
                if group.is_none()
                    && health["status"] != "initializing"
                    && !(quota_or_rate_limited
                        && self.panel.test_model(env, None, None, |_| true).is_some())
                {
                    continue;
                }
            }
            jobs.push((
                health["next_probe_at_ms"].as_i64().unwrap_or(now).min(now),
                id.to_owned(),
                if crate::onboarding::waits_for_quota(ob) {
                    Job::Resume(ob.clone())
                } else {
                    Job::Test {
                        model: requested,
                        group,
                    }
                },
            ));
        }
        jobs.sort_by_key(|(due, _, _)| *due);
        stream::iter(jobs)
            .for_each_concurrent(4, |(_, id, job)| {
                let me = self.clone();
                async move {
                    // Its own task: proxy and store lookups block the task they run on, and a
                    // blocked sibling lets the host drop a request it has not received yet.
                    // Dropping the set still cancels the job.
                    let mut task = tokio::task::JoinSet::new();
                    task.spawn(async move {
                        match job {
                            Job::Resume(ob) => me.panel.resume_onboarding(&id, ob).await,
                            Job::Test { model, group } => {
                                me.run_model_test(&id, model.as_deref(), group.as_deref())
                                    .await
                            }
                        }
                    });
                    if let Some(Err(error)) = task.join_next().await {
                        tracing::error!(%error, "[gemini] account check task failed");
                    }
                }
            })
            .await;
        Ok(())
    }

    fn refresh_event(&self, id: &str, ok: bool) {
        self.slot_sync().lifecycle_event(obj(vec![
            ("fn", Value::from("onCredentialRefresh")),
            ("slotId", Value::from(gemini_slot_id(id))),
            ("provider", Value::from("gemini")),
            ("ok", Value::Bool(ok)),
        ]));
    }
}

/// `createGeminiPanelUsageProbeMonitor`: the monitor backend over the panel's host client.
pub struct PanelProbeBackend {
    pub bg: Background,
}

#[async_trait]
impl ProbeBackend for PanelProbeBackend {
    fn publish_usage(&self) {
        self.bg.scheduler().invalidate_catalog_cache();
        // Probe results are part of the raw row fingerprint.
        self.bg.panel.invalidate_inventory(true);
    }

    fn policy(&self) -> ProbePolicy {
        ProbePolicy::from_routing(&(self.bg.panel.deps.routing)())
    }

    async fn list_environments(&self) -> Result<Vec<Value>, ProbeError> {
        let listed = self
            .bg
            .host()
            .call("list", empty())
            .await
            .map_err(probe_err)?;
        let envs = listed
            .get("environments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(merge_slot_prefs_into_envs(&envs, self.bg.prefs()))
    }

    async fn get_environment(&self, id: &str) -> Result<Option<Value>, ProbeError> {
        let v = self
            .bg
            .host()
            .call("get", obj(vec![("id", Value::from(id))]))
            .await
            .map_err(probe_err)?;
        Ok(Some(v))
    }

    async fn probe_one(
        &self,
        env: &Value,
        timeout_ms: i64,
        _manual: bool,
    ) -> Result<Value, ProbeError> {
        let id = env.get("id").map(to_js_string).unwrap_or_default();
        let owner = self.bg.panel.env_owner_of(&id);
        let (url, egress) = self.bg.target(env, owner.as_deref()).map_err(probe_err)?;
        let args = crate::gemini_host::host::EnvCallArgs {
            proxy_url: Some(url),
            egress_options: egress,
            timeout_ms: Some(timeout_ms as f64),
        };
        let (payload, opts) = crate::gemini_host::host::env_call_usage_probe(&id, &args, None)
            .map_err(|e| ProbeError {
                code: e.code.clone(),
                stage: e.stage.clone(),
            })?;
        let response = self
            .bg
            .host()
            .call_with_timeout("usage-probe", payload, opts.timeout_ms)
            .await
            .map_err(probe_err)?;
        if response["token_refreshed"] == true {
            self.bg
                .test_after_refresh(&id, env, &response["environment"], false)
                .await;
        }
        if response.get("ok") == Some(&Value::Bool(false)) {
            let code = response
                .get("code")
                .filter(|v| truthy(v))
                .or_else(|| {
                    response
                        .get("error")
                        .and_then(|e| e.get("code"))
                        .filter(|v| truthy(v))
                })
                .map(to_js_string)
                .unwrap_or_else(|| "gemini_usage_probe_failed".to_owned());
            let mut m = Map::new();
            m.insert("ok".into(), Value::Bool(false));
            m.insert("error".into(), Value::from(code));
            if let Some(stage) = response
                .get("stage")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                m.insert("stage".into(), Value::from(stage));
            }
            m.insert("probe".into(), response);
            return Ok(Value::Object(m));
        }
        let mut latest = match response.get("environment") {
            Some(e @ (Value::Object(_) | Value::Array(_))) => Some(e.clone()),
            _ => None,
        };
        if latest.is_none() {
            latest = self
                .bg
                .host()
                .call("get", obj(vec![("id", Value::from(id.as_str()))]))
                .await
                .ok();
        }
        let source = response
            .get("source")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::from("agy_usage"));
        let mut m = Map::new();
        m.insert("ok".into(), Value::Bool(true));
        m.insert("id".into(), Value::from(id));
        m.insert("source".into(), source);
        m.insert("environment".into(), latest.unwrap_or(Value::Null));
        m.insert("probe".into(), response);
        Ok(Value::Object(m))
    }
}

fn probe_err(e: PanelError) -> ProbeError {
    ProbeError {
        code: e.inner.code.clone(),
        stage: e.inner.stage.clone(),
    }
}

/// The Gemini CRAG subscription as the maintenance job drives it.
#[async_trait]
pub trait SubscriptionMaintenance: Send + Sync {
    fn has_sync_pending(&self) -> bool;
    fn has_deferred_releases(&self) -> bool;
    async fn recover(&self) -> Result<(), PanelError>;
    async fn refresh_expired_entitlement(&self) -> Result<(), PanelError>;
    /// Seats for the bound Google OAuth environments that lack one.
    async fn reconcile_seats(&self) -> Result<(), PanelError>;
}

/// `sync-pending` blocks every seat of this host, so a failed recovery is retried within the pass.
/// An Authority call may take 10s: the attempts stay inside the job's 120s timeout.
const RECOVER_ATTEMPTS: usize = 5;

async fn recover_subscription(sub: &dyn SubscriptionMaintenance) {
    for attempt in 1..=RECOVER_ATTEMPTS {
        if !sub.has_sync_pending() && !sub.has_deferred_releases() {
            return;
        }
        let Err(e) = sub.recover().await else {
            return;
        };
        let pending = sub.has_sync_pending();
        tracing::warn!(
            target: "crag-gemini-subscription",
            code = e.code(), attempt, pending,
            "background sync-pending recovery deferred"
        );
        if !pending || attempt == RECOVER_ATTEMPTS {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Prewarm's startup retry state (`runStartupGeminiWarm`'s bounded retries).
#[derive(Default)]
struct StartupWarm {
    next_warm_at: Option<i64>,
    done: bool,
    retry_idx: usize,
    next_at: Option<i64>,
    last_seen: Option<i64>,
}

/// Registers the Gemini jobs. `crs_mock` = `KIN_CRS_MOCK=1` (no warm / checks / probe).
pub fn register(
    runner: &Arc<JobRunner>,
    bg: Background,
    subscription: Option<Arc<dyn SubscriptionMaintenance>>,
    monitor: Arc<UsageProbeMonitor>,
    crs_mock: bool,
) {
    if let Some(sub) = subscription {
        runner.register(
            JobSpec::leader("gemini_subscription_maintain", SUBSCRIPTION_EVERY)
                .initial_delay(Duration::ZERO)
                .timeout(Duration::from_secs(120)),
            move |_ctx: JobCtx| -> JobFuture {
                let sub = sub.clone();
                Box::pin(async move {
                    recover_subscription(sub.as_ref()).await;
                    if sub.refresh_expired_entitlement().await.is_err() {
                        tracing::warn!(target: "crag-gemini-subscription", "expired quota refresh deferred");
                    }
                    if let Err(e) = sub.reconcile_seats().await {
                        tracing::warn!(target: "crag-gemini-subscription", code = e.code(), "environment seats not reconciled");
                    }
                    Ok(JobOutcome::Done)
                })
            },
        );
    }
    if crs_mock {
        return;
    }
    {
        let bg = bg.clone();
        runner.register(
            // Each request has a deadline. A sweep-wide timeout repeatedly drops the tail.
            JobSpec::leader("gemini_model_test", Duration::from_secs(10))
                .initial_delay(Duration::ZERO),
            move |_ctx: JobCtx| -> JobFuture {
                let bg = bg.clone();
                Box::pin(async move {
                    if let Err(error) = bg.check_models().await {
                        tracing::warn!(
                            code = error.code(),
                            "Gemini host inventory unavailable for model tests"
                        );
                    }
                    Ok(JobOutcome::Done)
                })
            },
        );
    }
    {
        let sync = Arc::clone(&bg.panel.host_sync);
        runner.register(
            JobSpec::leader("gemini_host_sync", Duration::from_secs(60))
                .initial_delay(Duration::from_secs(15))
                .timeout(Duration::from_secs(30)),
            move |_ctx: JobCtx| -> JobFuture {
                let sync = Arc::clone(&sync);
                Box::pin(async move {
                    sync.tick().await;
                    Ok(JobOutcome::Done)
                })
            },
        );
    }
    let startup = Arc::new(Mutex::new(StartupWarm::default()));
    {
        let startup = startup.clone();
        let prewarm_bg = bg.clone();
        runner.register(
            JobSpec::leader("gemini_prewarm", Duration::from_secs(1))
                .initial_delay(Duration::ZERO)
                .timeout(Duration::from_secs(600)),
            move |_ctx: JobCtx| -> JobFuture {
                let bg = prewarm_bg.clone();
                let startup = startup.clone();
                Box::pin(async move {
                    prewarm_tick(&bg, &startup).await;
                    Ok(JobOutcome::Done)
                })
            },
        );
    }
    {
        let bg = bg.clone();
        runner.register(
            JobSpec::leader("gemini_account_check", ACCOUNT_CHECK_EVERY)
                .initial_delay(ACCOUNT_CHECK_EVERY)
                .timeout(Duration::from_secs(600)),
            move |_ctx: JobCtx| -> JobFuture {
                let bg = bg.clone();
                Box::pin(async move {
                    bg.check_accounts(Duration::from_millis(250)).await;
                    Ok(JobOutcome::Done)
                })
            },
        );
    }
    runner.register(
        JobSpec::leader("gemini_usage_probe", USAGE_PROBE_TICK).initial_delay(Duration::ZERO),
        move |_ctx: JobCtx| -> JobFuture {
            let monitor = monitor.clone();
            Box::pin(async move {
                monitor.tick().await;
                Ok(JobOutcome::Done)
            })
        },
    );
}

/// The prewarm job runs every second and keeps Node's timeline per leadership term:
/// `warmGemini` at activation and every 30 s after, plus `runStartupGeminiWarm` at activation
/// with retries after 5, 10 and 20 s while the host lists no environment.
async fn prewarm_tick(bg: &Background, startup: &Mutex<StartupWarm>) {
    let now = bg.panel.now();
    let (run_startup, run_warm) = {
        let mut s = startup.lock();
        let resumed = s.last_seen.is_none_or(|t| now - t > 3_000);
        s.last_seen = Some(now);
        if resumed {
            *s = StartupWarm {
                next_warm_at: Some(now),
                last_seen: Some(now),
                ..StartupWarm::default()
            };
        }
        let every = PREWARM_EVERY.as_millis() as i64;
        let warm_due = s.next_warm_at.is_some_and(|t| now >= t);
        if warm_due {
            // setInterval keeps its phase; a tick missed while a pass ran is skipped.
            let mut next = s.next_warm_at.unwrap_or(now) + every;
            while next <= now {
                next += every;
            }
            s.next_warm_at = Some(next);
        }
        let startup_due = !s.done && s.next_at.is_none_or(|t| now >= t);
        (startup_due, warm_due)
    };
    if run_warm {
        let prev = bg.scheduler_env_count();
        if let Ok(count) = bg.prewarm_once(prev).await
            && count > 0
        {
            startup.lock().done = true;
        }
    }
    if run_startup {
        let ok = matches!(bg.startup_warm_once().await, Ok(n) if n > 0);
        let mut s = startup.lock();
        if ok || s.retry_idx >= STARTUP_RETRY_DELAYS_MS.len() {
            s.done = true;
        } else {
            s.next_at = Some(bg.panel.now() + STARTUP_RETRY_DELAYS_MS[s.retry_idx] as i64);
            s.retry_idx += 1;
        }
    }
}

impl Background {
    /// `geminiScheduler.listEnvironments().length` (0 when the scheduler knows none).
    fn scheduler_env_count(&self) -> usize {
        self.scheduler().known_environment_count()
    }
}

#[cfg(test)]
mod quarantine_tests {
    use super::is_quarantined_health_verdict;
    use serde_json::json;

    #[test]
    fn detects_quarantined_verdicts() {
        assert!(!is_quarantined_health_verdict(&json!(null)));
        assert!(!is_quarantined_health_verdict(&json!({
            "quarantined": false,
            "credential": "valid",
            "gemini": { "status": "ok" }
        })));
        assert!(is_quarantined_health_verdict(
            &json!({ "quarantined": true })
        ));
        assert!(is_quarantined_health_verdict(
            &json!({ "credential": "banned" })
        ));
        assert!(is_quarantined_health_verdict(
            &json!({ "credential": "revoked" })
        ));
        assert!(is_quarantined_health_verdict(
            &json!({ "credential": "needs_user_action" })
        ));
        assert!(is_quarantined_health_verdict(&json!({
            "credential": { "needs_user_action": { "action": "reauth" } }
        })));
        assert!(is_quarantined_health_verdict(&json!({
            "quarantined": true,
            "credential": { "kind": "needs_user_action", "action": "reauth" }
        })));
        for action in [
            "verify_account",
            "change_location",
            "change_client",
            "check_eligibility",
        ] {
            assert!(
                !is_quarantined_health_verdict(&json!({
                    "quarantined": true,
                    "credential": { "kind": "needs_user_action", "action": action }
                })),
                "{action}"
            );
        }
        assert!(is_quarantined_health_verdict(&json!({
            "findings": [{ "code": "account_banned" }]
        })));
        assert!(is_quarantined_health_verdict(&json!({
            "gemini": { "status": "reauth_required" }
        })));
    }

    use super::Background;
    use crate::collab::{ProxyPoolView, SchedulerView};
    use crate::error::PanelError;
    use crate::host_api::HostApi;
    use crate::panel::{GeminiPanel, GeminiPanelDeps, MaintenanceApi};
    use crate::testchat::{LoopbackPost, LoopbackResponse, LoopbackTarget, TestChatModels};
    use async_trait::async_trait;
    use parking_lot::Mutex;
    use serde_json::Value;
    use std::collections::HashMap;
    use std::sync::Arc;

    struct DummyMaint;
    #[async_trait]
    impl MaintenanceApi for DummyMaint {
        async fn call(
            &self,
            _op: crate::gemini_host::maintenance::MaintenanceOp,
            _body: Value,
        ) -> Result<Value, crate::gemini_host::GeminiError> {
            Ok(json!({}))
        }
    }

    struct MockHost {
        envs: Value,
    }
    #[async_trait]
    impl HostApi for MockHost {
        async fn call(&self, op: &str, body: Value) -> Result<Value, PanelError> {
            match op {
                "list" => Ok(json!({ "environments": self.envs })),
                "get" => {
                    let id = body["id"].as_str().unwrap_or("");
                    let found = self
                        .envs
                        .as_array()
                        .and_then(|arr| arr.iter().find(|e| e["id"] == id))
                        .cloned()
                        .ok_or_else(|| PanelError::host("gemini_environment_not_found", 404))?;
                    Ok(found)
                }
                _ => Ok(json!({})),
            }
        }
    }

    struct MockProxyPool;
    impl ProxyPoolView for MockProxyPool {
        fn proxies(&self, _owner: Option<&str>) -> Vec<Value> {
            vec![json!({
                "id": "px-1",
                "enabled": true,
                "status": "ok",
                "url": "http://203.0.113.10:8080"
            })]
        }
        fn with_auth(&self, id: &str) -> Option<Value> {
            (id == "px-1").then(|| {
                json!({
                    "id": "px-1",
                    "enabled": true,
                    "status": "ok",
                    "url": "http://203.0.113.10:8080"
                })
            })
        }
    }

    struct QuotaScheduler {
        restrictions: HashMap<String, Value>,
        recheck_suggestion: Option<String>,
        results: Mutex<Vec<(String, String, Value)>>,
    }
    #[async_trait]
    impl SchedulerView for QuotaScheduler {
        fn environment_restriction(&self, env_id: &str) -> Value {
            self.restrictions
                .get(env_id)
                .cloned()
                .unwrap_or_else(|| json!({ "restriction": null, "circuit": null }))
        }
        fn recheck_model(&self, _id: &str) -> Option<String> {
            self.recheck_suggestion.clone()
        }
        fn quota_group(&self, model: &str) -> Option<String> {
            if model.starts_with("gemini-4-neon") {
                Some("neon".into())
            } else if model.starts_with("gemini-helium") {
                Some("helium".into())
            } else {
                Some("flash".into())
            }
        }
        fn model_result(&self, id: &str, model: &str, result: &Value) {
            self.results
                .lock()
                .push((id.to_owned(), model.to_owned(), result.clone()));
        }
    }

    struct SelectiveModels {
        rejected: Vec<String>,
    }
    impl TestChatModels for SelectiveModels {
        fn resolve(
            &self,
            model: &str,
            _requested_effort: Option<&str>,
            _thinking_disabled: bool,
            _raw_env: &Value,
            _env_view: &Value,
        ) -> Option<(String, Option<String>)> {
            if self.rejected.iter().any(|r| r == model) {
                return None;
            }
            Some((model.to_owned(), None))
        }
        fn normalize_effort(&self, _raw: &str) -> Option<String> {
            None
        }
        fn payload(
            &self,
            model: &str,
            prompt: &str,
            _effort: Option<&str>,
            _thinking_disabled: bool,
        ) -> Value {
            json!({ "model": model, "prompt": prompt })
        }
    }

    struct OkLoopback {
        tested_models: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl LoopbackPost for OkLoopback {
        async fn post(
            &self,
            url: &str,
            _headers: Vec<(String, String)>,
            body: String,
        ) -> Result<LoopbackResponse, String> {
            let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let model = parsed["model"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| url.to_owned());
            self.tested_models.lock().push(model);
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            let _ = tx
                .send(Ok(
                    b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"OK\"}]},\"finishReason\":\"STOP\"}]}\n\n"
                        .to_vec(),
                ))
                .await;
            Ok(LoopbackResponse {
                evidence: None,
                status: 200,
                content_type: "text/event-stream".into(),
                chunks: rx,
            })
        }
    }

    #[tokio::test]
    async fn quota_exhausted_starter_account_retests_with_visible_fallback_model() {
        let now_ms: i64 = 1_800_000_000_000;
        let envs = json!([{
            "id": "starter-env-1",
            "proxy_id": "px-1",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models_discovered": true,
            "models": ["gemini-helium", "gemini-2.5-flash"],
            "call_models": []
        }]);
        let mut restrictions = HashMap::new();
        restrictions.insert(
            "starter-env-1".to_owned(),
            json!({
                "liveNode": {
                    "health_verdict": {
                        "gemini": {
                            "status": "restricted",
                            "reason": "QUOTA_EXHAUSTED",
                            "next_probe_at_ms": now_ms - 1_000,
                            "groups": [{
                                "scope": { "id": "neon" },
                                "recovery": { "next_probe_at_ms": now_ms - 1_000 }
                            }]
                        }
                    }
                }
            }),
        );
        let tested = Arc::new(Mutex::new(Vec::new()));
        let sched = Arc::new(QuotaScheduler {
            restrictions,
            // Even if scheduler suggests gemini-4-neon (unavailable on Starter), fallback must pick visible model.
            recheck_suggestion: Some("gemini-4-neon".into()),
            results: Mutex::new(Vec::new()),
        });
        let mut deps = GeminiPanelDeps::new(Arc::new(MockHost { envs }), Arc::new(DummyMaint));
        deps.proxy_pool = Some(Arc::new(MockProxyPool));
        deps.scheduler = sched;
        deps.loopback = Some(LoopbackTarget {
            base_url: "http://127.0.0.1:9999".into(),
            api_key: "test-key".into(),
        });
        deps.loopback_post = Some(Arc::new(OkLoopback {
            tested_models: tested.clone(),
        }));
        deps.test_chat_models = Some(Arc::new(SelectiveModels { rejected: vec![] }));
        deps.clock = Arc::new(move || now_ms);

        let panel = Arc::new(GeminiPanel::new(deps));
        let bg = Background {
            panel: panel.clone(),
        };
        bg.check_models().await.expect("check_models succeeds");
        assert_eq!(*tested.lock(), vec!["gemini-helium".to_owned()]);

        // If gemini-helium itself is rejected with 409 by model resolver, retest falls back to gemini-2.5-flash.
        tested.lock().clear();
        let envs2 = json!([{
            "id": "starter-env-2",
            "proxy_id": "px-1",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models_discovered": true,
            "models": ["gemini-helium", "gemini-2.5-flash"]
        }]);
        let mut deps2 =
            GeminiPanelDeps::new(Arc::new(MockHost { envs: envs2 }), Arc::new(DummyMaint));
        deps2.proxy_pool = Some(Arc::new(MockProxyPool));
        deps2.scheduler = Arc::new(QuotaScheduler {
            restrictions: HashMap::new(),
            recheck_suggestion: None,
            results: Mutex::new(Vec::new()),
        });
        deps2.loopback = Some(LoopbackTarget {
            base_url: "http://127.0.0.1:9999".into(),
            api_key: "test-key".into(),
        });
        deps2.loopback_post = Some(Arc::new(OkLoopback {
            tested_models: tested.clone(),
        }));
        deps2.test_chat_models = Some(Arc::new(SelectiveModels {
            rejected: vec!["gemini-helium".into()],
        }));
        deps2.clock = Arc::new(move || now_ms);
        let panel2 = Arc::new(GeminiPanel::new(deps2));
        let run = panel2
            .retest("starter-env-2", Some("gemini-4-neon"), Some("neon"))
            .await
            .expect("retest falls back to first visible gemini model without 409 deadlock");
        assert_eq!(run.state, "completed");
        assert_eq!(*tested.lock(), vec!["gemini-2.5-flash".to_owned()]);
    }
}
