//! Per-environment actions (routes.mjs:5763-6110, :6111-6121, :6272-6298, :6374-6570,
//! :6627-6664): auto-stop cancel, schedulable, prefs, recover, owner, health, stats, test-chat
//! run reads, concurrency, proxy probe, models, terminal ticket, delete, disable, enable,
//! refresh, credential JSON.

use super::GeminiPanel;
use super::envs::ToEnvOpts;
use crate::answer::{PanelAnswer, fail, fail_code, obj, ok};
use crate::envview::{ProxyForOpts, proxy_for};
use crate::error::PanelError;
use crate::inventory::normalize_owner_id;
use crate::jsv::{self, to_js_string, truthy};
use crate::prefs::{
    normalize_subscription_account_key, parse_display_name, parse_schedule_level,
    parse_subscription_expires_at, parse_telemetry_enabled, parse_weight,
    resolve_effective_telemetry, summarize_auto_stop,
};
use crate::reconcile::{ReconcileCtx, cancel_pending_auto_stop, gemini_slot_id};
use crate::request::PanelRequest;
use crate::view::{gemini_email_of, probe_view};
use serde_json::{Map, Value};

fn id_payload(id: &str) -> Value {
    obj([("id", Value::from(id))])
}

fn telemetry_mode(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "inherit",
    }
}

fn period_view(row: Option<&Value>) -> Value {
    let Some(r) = row.filter(|r| matches!(r, Value::Object(_) | Value::Array(_))) else {
        return Value::Null;
    };
    let mut m = Map::new();
    for k in [
        "requests",
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_creation_tokens",
        "total_cost",
    ] {
        m.insert(k.into(), jsv::number(jsv::num_or0(r.get(k))));
    }
    Value::Object(m)
}

impl GeminiPanel {
    pub(crate) fn reconcile_ctx(&self) -> ReconcileCtx<'_> {
        ReconcileCtx {
            prefs: &self.deps.prefs,
            scheduler: self.deps.scheduler.as_ref(),
            slot_sync: self.deps.slot_sync.as_ref(),
            reaper: self.deps.reaper.as_deref(),
            routing: (self.deps.routing)(),
            now_ms: self.now(),
        }
    }

    /// `proxyEgressOptionsFor(pool, proxyId, { ownerUserId })` (routes.mjs:1761-1800).
    pub(crate) fn egress_options_for(&self, proxy_id: &str, owner: Option<&str>) -> Option<Value> {
        let pool = self.deps.proxy_pool.as_deref()?;
        crate::envview::proxy_egress_options_for(
            pool,
            proxy_id,
            owner,
            self.deps.dns_upstream.as_deref(),
        )
    }

    /// `boundProxy(proxyPool, environment, options)` -> `{ proxy_id, proxy_url, egress_options? }`.
    pub(crate) fn bound_proxy(
        &self,
        proxy_id: &str,
        opts: ProxyForOpts<'_>,
    ) -> Result<Map<String, Value>, PanelError> {
        let egress = self.egress_options_for(proxy_id, opts.owner);
        let url = proxy_for(self.deps.proxy_pool.as_deref(), proxy_id, opts)?;
        let mut m = Map::new();
        m.insert("proxy_id".into(), Value::from(proxy_id));
        m.insert("proxy_url".into(), Value::from(url));
        if let Some(e) = egress {
            m.insert("egress_options".into(), e);
        }
        Ok(m)
    }

    pub(crate) fn model_test_proxy(
        &self,
        id: &str,
        raw: &Value,
    ) -> Result<Map<String, Value>, PanelError> {
        let owner = normalize_owner_id(self.env_owner_of(id).as_deref());
        self.bound_proxy(
            raw["proxy_id"].as_str().unwrap_or(""),
            ProxyForOpts {
                owner: owner.as_deref(),
                ..ProxyForOpts::default()
            },
        )
        .inspect_err(|error| {
            if error.code() == "gemini_proxy_unavailable"
                && self.test_runs.is_leader()
                && raw["auth_state"] == "authorized"
                && raw["oauth_imported"] != true
                && self.deps.prefs.resolved(id)["schedulable"] != false
            {
                // No HTTP request or model result exists yet. Preserve the last real test.
                self.deps.scheduler.model_result(
                    id,
                    "",
                    &serde_json::json!({
                        "error_code": error.code(),
                        "credential_generation": raw["credential_generation"],
                    }),
                );
            }
        })
    }

    /// `readEnvironment(callHost, id)` = `environmentView(await callHost('get', { id }), { id })`
    /// (bare options: only validation matters to the callers).
    async fn read_environment(&self, id: &str) -> Result<Value, PanelError> {
        let raw = self.deps.host.call("get", id_payload(id)).await?;
        let bare = crate::envview::EnvViewInput {
            id: Some(id),
            with_proxy_ready: true,
            ..crate::envview::EnvViewInput::bare(
                self.deps.catalog.as_ref(),
                self.deps.profiles.as_ref(),
                self.now(),
            )
        };
        crate::envview::environment_view(&raw, &bare)
    }

    fn cancel_auto_stop(
        &self,
        id: &str,
        actor: &str,
        reason: &str,
        email: Option<&str>,
        owner: Option<Option<String>>,
        clear: bool,
    ) -> (bool, Value) {
        let owner = match owner {
            Some(o) => o,
            None => self.env_owner_of(id),
        };
        cancel_pending_auto_stop(
            &self.reconcile_ctx(),
            id,
            actor,
            reason,
            email,
            owner,
            clear,
        )
    }

    fn lifecycle_state_change(&self, id: &str, healthy: bool) {
        self.deps.slot_sync.lifecycle_event(obj([
            ("fn", Value::from("onCredentialStateChange")),
            ("slotId", Value::from(gemini_slot_id(id))),
            ("provider", Value::from("gemini")),
            ("isHealthy", Value::Bool(healthy)),
            (
                "state",
                Value::from(if healthy { "authorized" } else { "disabled" }),
            ),
        ]));
    }

    fn sync_slot(
        &self,
        env: &Value,
        loaded: bool,
        owner: Option<Option<String>>,
        source: Option<&str>,
        actor: Option<&str>,
    ) {
        let mut m = Map::new();
        m.insert("loaded".into(), Value::Bool(loaded));
        if let Some(o) = owner {
            m.insert("ownerUserId".into(), o.map_or(Value::Null, Value::from));
        }
        if let Some(s) = source {
            m.insert("loadSource".into(), Value::from(s));
        }
        if let Some(a) = actor {
            m.insert("actor".into(), Value::from(a));
        }
        self.deps
            .slot_sync
            .sync_slot_and_lifecycle(env, &Value::Object(m));
    }

    /// The `/environments/:id/<action>` routes ported here; `Ok(None)` = not one of them.
    pub(super) async fn env_action(
        self: &std::sync::Arc<Self>,
        req: &PanelRequest,
        id: &str,
        action: Option<&str>,
        run_id: Option<&str>,
    ) -> Result<Option<PanelAnswer>, PanelError> {
        let method = req.method.as_str();
        let actor = req.identity.actor();
        let sched = self.deps.scheduler.clone();
        match action {
            Some("auto-stop/cancel") => {
                if run_id.is_some() || method != "POST" {
                    return Ok(Some(fail_code(404, "not_found")));
                }
                let env_owner = normalize_owner_id(self.env_owner_of(id).as_deref());
                if req.identity.role == "user" {
                    let req_owner = normalize_owner_id(req.identity.user_id.as_deref());
                    if req_owner.is_none() || env_owner != req_owner {
                        return Ok(Some(fail(
                            404,
                            "gemini_environment_not_found",
                            "Gemini 环境不存在",
                        )));
                    }
                }
                let mut email = None;
                match self.deps.host.call("get", id_payload(id)).await {
                    Ok(env) => email = gemini_email_of(&env),
                    Err(e)
                        if e.code() == "gemini_environment_not_found"
                            || e.status() == Some(404) =>
                    {
                        return Ok(Some(fail(
                            404,
                            "gemini_environment_not_found",
                            "Gemini 环境不存在",
                        )));
                    }
                    Err(_) => {}
                }
                let (cancelled, auto_stop) = self.cancel_auto_stop(
                    id,
                    &actor,
                    "operator_cancel",
                    email.as_deref(),
                    Some(env_owner),
                    false,
                );
                return Ok(Some(ok(obj([
                    ("cancelled", Value::Bool(cancelled)),
                    (
                        "auto_stop",
                        summarize_auto_stop(Some(&auto_stop), self.now()),
                    ),
                ]))));
            }
            Some("schedulable") => {
                if run_id.is_some() || method != "POST" {
                    return Ok(Some(fail_code(404, "not_found")));
                }
                let body = req.read_body(1024)?;
                let Some(schedulable) = body.get("schedulable").and_then(Value::as_bool) else {
                    return Ok(Some(fail(
                        400,
                        "invalid_request",
                        "schedulable 必须为布尔值",
                    )));
                };
                if schedulable {
                    self.retest_for_enable(id).await?;
                    self.cancel_auto_stop(id, &actor, "schedule_reopened", None, None, true);
                }
                let mut patch = Map::new();
                patch.insert("schedulable".into(), Value::Bool(schedulable));
                let saved = self
                    .deps
                    .prefs
                    .patch(id, &patch)
                    .unwrap_or_else(|_| self.deps.prefs.resolved(id));
                self.lifecycle_state_change(id, schedulable && self.model_available(id));
                sched.invalidate_catalog_cache();
                sched.sync_config_now("gemini_schedulable").await;
                let mut m = Map::new();
                m.insert("id".into(), Value::from(id));
                crate::panel::spread_into(&mut m, &saved);
                return Ok(Some(ok(Value::Object(m))));
            }
            Some("import") => {
                if run_id.is_some() || method != "POST" {
                    return Ok(Some(fail_code(404, "not_found")));
                }
                return self.import_environment(req, id).await.map(Some);
            }
            Some("supplier") => {
                if run_id.is_some() || !matches!(method, "PATCH" | "PUT") {
                    return Ok(Some(fail_code(404, "not_found")));
                }
                return self.supplier_route(req, id).await.map(Some);
            }
            Some("prefs") => {
                if run_id.is_some() || method != "PATCH" {
                    return Ok(Some(fail_code(404, "not_found")));
                }
                return self.prefs_route(req, id, &actor).await.map(Some);
            }
            Some("recover") => {
                if run_id.is_some() || method != "POST" {
                    return Ok(Some(fail_code(404, "not_found")));
                }
                let run = self.retest(id, None, None).await?;
                return Ok(Some(ok(
                    serde_json::json!({"id":id,"run_id":run.id,"result":run.result(),"cleared":self.model_available(id)}),
                )));
            }
            Some("owner") => {
                if run_id.is_some() || method != "PATCH" {
                    return Ok(Some(fail_code(404, "not_found")));
                }
                let body = req.read_body(4096)?;
                let raw = match body.get("user_id") {
                    Some(v) if body.is_object() => Some(v.clone()),
                    _ => body.get("owner_user_id").cloned(),
                };
                let next = match &raw {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) if s.is_empty() => None,
                    Some(v) => normalize_owner_id(Some(&owner_string(v))),
                };
                let raw_given = !matches!(&raw, None | Some(Value::Null))
                    && raw.as_ref().and_then(Value::as_str) != Some("");
                if raw_given && next.is_none() {
                    return Ok(Some(fail(400, "invalid_request", "无效的租户用户 ID")));
                }
                if let (Some(n), Some(users)) = (&next, self.deps.panel_users.as_ref())
                    && !self
                        .deps
                        .supplier_tags
                        .as_ref()
                        .is_some_and(|s| s.allow_external_owner_ids())
                    && !users.exists(n)
                {
                    return Ok(Some(fail(404, "user_not_found", "user not found")));
                }
                if let Some(o) = self.deps.owners.as_ref() {
                    o.change_owner(id, next.as_deref());
                }
                sched.sync_config_now("gemini_owner").await;
                return Ok(Some(ok(obj([
                    ("id", Value::from(id)),
                    ("owner_user_id", next.map_or(Value::Null, Value::from)),
                ]))));
            }
            Some("health") => {
                if run_id.is_some() || method != "GET" {
                    return Ok(Some(fail_code(404, "not_found")));
                }
                let Some(log) = self
                    .deps
                    .billing
                    .as_ref()
                    .filter(|l| l.has_health_buckets())
                else {
                    return Ok(Some(fail(
                        503,
                        "request_log_unavailable",
                        "request log unavailable",
                    )));
                };
                let range = if req.query("range").as_deref() == Some("7d") {
                    "7d"
                } else {
                    "24h"
                };
                let (slots, slot_min) = if range == "7d" { (84, 120) } else { (48, 30) };
                let vm_id = format!("gemini:{id}");
                let now = self.now();
                let start = jsv::iso((now - slots * slot_min * 60_000) as f64).unwrap_or_default();
                let buckets = log
                    .health_buckets(&vm_id, now, slots, slot_min)
                    .unwrap_or(Value::Null);
                let top = log
                    .top_errors(&vm_id, &start)
                    .unwrap_or_else(|| Value::Array(Vec::new()));
                return Ok(Some(ok(obj([
                    ("range", Value::from(range)),
                    ("slot_min", Value::from(slot_min)),
                    ("start", Value::from(start)),
                    ("buckets", buckets),
                    ("top_errors", top),
                ]))));
            }
            Some("stats") => {
                if run_id.is_some() || method != "GET" {
                    return Ok(Some(fail_code(404, "not_found")));
                }
                let Some(log) = self.deps.billing.as_ref() else {
                    return Ok(Some(fail(
                        503,
                        "request_log_unavailable",
                        "request log unavailable",
                    )));
                };
                let vm_id = format!("gemini:{id}");
                let index = self.billing_index(false, &[id.to_owned()]).await;
                let cost = index.get(id);
                // `try { byModel = requestLog.costByModel?.({ vmId }) || [] } catch {}` /
                // `try { usageStats = requestLog.vmUsageStats?.({ vmId, days: 30 }) || null } catch {}`
                // (gemini/routes.mjs:6036-6043).
                let by_model = log
                    .cost_by_model(&vm_id)
                    .await
                    .unwrap_or_else(|| Value::Array(Vec::new()));
                let usage_stats = log.vm_usage_stats(&vm_id, 30).await.unwrap_or(Value::Null);
                let billing = obj([
                    ("by_model", by_model),
                    ("usage_stats", usage_stats),
                    (
                        "window_5h",
                        period_view(cost.and_then(|c| c.get("window_5h"))),
                    ),
                    (
                        "window_7d",
                        period_view(cost.and_then(|c| c.get("window_7d"))),
                    ),
                    ("prev_window_5h", Value::Null),
                    ("prev_window_7d", Value::Null),
                    ("window_5h_projection", Value::Null),
                ]);
                return Ok(Some(ok(obj([("billing", billing)]))));
            }
            _ => {}
        }
        if let Some(a) = action.filter(|a| a.starts_with("crag-license")) {
            return self.crag_license_route(req, id, a, run_id).await.map(Some);
        }
        match (method, action, run_id) {
            ("GET", Some("onboarding"), None) => {
                return self.onboarding_status(id).await.map(Some);
            }
            ("POST", Some("onboarding/retry"), None) => {
                return self.onboarding_retry(req, id).await.map(Some);
            }
            (_, Some("onboarding" | "onboarding/retry"), _) => {
                return Ok(Some(fail_code(404, "not_found")));
            }
            _ => {}
        }
        if let Some(run) = run_id {
            if action != Some("test-chat") || !matches!(method, "GET" | "DELETE") {
                return Ok(Some(fail_code(404, "not_found")));
            }
            if !super::valid_run_id(run) {
                return Ok(Some(fail_code(400, "gemini_invalid_run_id")));
            }
            if method == "GET" {
                if let Some(r) = self.test_runs.get(id, run) {
                    return Ok(Some(ok(crate::view::run_view(&r.result())?)));
                }
            } else if self.test_runs.cancel(id, run) {
                return Ok(Some(ok(obj([("cancelled", Value::Bool(true))]))));
            }
            return Err(PanelError::host("gemini_run_not_found", 404));
        }
        match (method, action) {
            ("PUT", Some("concurrency")) => {
                let body = req.read_body(1024)?;
                let payload = match super::patch::capacity_patch(id, &body) {
                    Ok(Some(v)) => v,
                    Ok(None) => {
                        return Ok(Some(crate::error::host_fail("gemini_invalid_concurrency")));
                    }
                    Err(err) => return Ok(Some(err)),
                };
                let result = self.deps.host.call("concurrency-set", payload).await?;
                sched.invalidate_catalog_cache();
                sched.sync_config_now("gemini_concurrency").await;
                let view = self.to_env_view(
                    &result,
                    ToEnvOpts {
                        id: Some(id),
                        ..ToEnvOpts::default()
                    },
                )?;
                Ok(Some(ok(view)))
            }
            ("POST", Some("proxy/probe")) => {
                let env = self.read_environment(id).await?;
                let owner = self.env_owner_of(id);
                let target = self.bound_proxy(
                    env["proxy_id"].as_str().unwrap_or(""),
                    ProxyForOpts {
                        allow_unhealthy: true,
                        owner: owner.as_deref(),
                        ..ProxyForOpts::default()
                    },
                )?;
                let mut payload = Map::new();
                payload.insert("id".into(), Value::from(id));
                payload.extend(target);
                let result = self
                    .deps
                    .host
                    .call("proxy-probe", Value::Object(payload))
                    .await?;
                Ok(Some(ok(probe_view(&result)?)))
            }
            ("POST", Some("models")) => {
                let env = self.read_environment(id).await?;
                let owner = self.env_owner_of(id);
                let proxy_id = env["proxy_id"].as_str().unwrap_or("").to_owned();
                let target = self.bound_proxy(
                    &proxy_id,
                    ProxyForOpts {
                        owner: owner.as_deref(),
                        ..ProxyForOpts::default()
                    },
                )?;
                let mut payload = Map::new();
                payload.insert("id".into(), Value::from(id));
                payload.extend(target);
                let mut result = self
                    .deps
                    .host
                    .call("models", Value::Object(payload))
                    .await?;
                if result["token_refreshed"] == true {
                    self.retest(id, None, None).await?;
                }
                if env.get("auth_method").and_then(Value::as_str) == Some("oauth")
                    && let Some(sub) = self.deps.subscription.as_ref()
                    && sub.ensure_environment_seat(id, &result).await
                {
                    result = self.deps.host.call("get", id_payload(id)).await?;
                }
                self.sync_slot(&result, false, None, None, None);
                self.deps.catalog_sync.sync_discovered_models(&result);
                let view = self.to_env_view(
                    &result,
                    ToEnvOpts {
                        id: Some(id),
                        proxy_id: Some(proxy_id.as_str()),
                        ..ToEnvOpts::default()
                    },
                )?;
                sched.invalidate_catalog_cache();
                sched.sync_config_now("gemini_models").await;
                if view
                    .get("models")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
                {
                    return Err(PanelError::host("gemini_models_empty", 503));
                }
                Ok(Some(ok(view)))
            }
            ("POST", Some("terminal-ticket")) => {
                let Some(t) = self.deps.terminal.as_ref() else {
                    return Err(PanelError::host("gemini_terminal_unavailable", 503));
                };
                let login = crate::terminal::login_requested(req);
                Ok(Some(ok(t.issue_ticket(id, login).await?)))
            }
            ("DELETE", None) => {
                self.cancel_auto_stop(id, &actor, "env_deleted", None, None, true);
                let mut seat_release: Option<Value> = None;
                if let Some(sub) = self.deps.subscription.as_ref() {
                    seat_release = Some(sub.release_environment(id, true, true).await?);
                }
                self.deps.host.call("delete", id_payload(id)).await?;
                // Invalidate the old inventory before removing PG ownership can wake a rebuild.
                sched.invalidate_catalog_cache();
                self.deps.computers.remove_computer_dir(id);
                if let Some(o) = self.deps.owners.as_ref() {
                    o.remove(id);
                }
                self.deps.prefs.remove(id);
                if let Some(s) = self.deps.supplier_tags.as_ref() {
                    s.set(id, None);
                }
                if let Some(p) = self.deps.pools.as_ref() {
                    p.remove_vm(id);
                }
                self.deps.slot_sync.lifecycle_event(obj([
                    ("fn", Value::from("onCredentialEnded")),
                    ("slotId", Value::from(gemini_slot_id(id))),
                    ("provider", Value::from("gemini")),
                    ("status", Value::from("deleted")),
                    ("reason", Value::from("env_deleted")),
                    ("actor", Value::from(actor.as_str())),
                ]));
                self.deps.slot_sync.lifecycle_event(obj([
                    ("fn", Value::from("markSlotInactive")),
                    ("rawId", Value::from(id)),
                    ("provider", Value::from("gemini")),
                ]));
                self.test_runs.invalidate(id);
                sched.credential_replaced(id).await;
                sched.sync_config_now("gemini_delete").await;
                let mut m = Map::new();
                m.insert("deleted".into(), Value::Bool(true));
                if let Some(r) = seat_release.filter(truthy) {
                    m.insert(
                        "seat_released".into(),
                        Value::Bool(r.get("released") == Some(&Value::Bool(true))),
                    );
                    if r.get("reclaim_pending").is_some_and(truthy) {
                        m.insert("reclaim_pending".into(), Value::Bool(true));
                    }
                }
                Ok(Some(ok(Value::Object(m))))
            }
            ("POST", Some("disable")) => {
                let mut seat_release: Option<Value> = None;
                if let Some(sub) = self.deps.subscription.as_ref() {
                    seat_release = sub.release_environment(id, true, false).await.ok();
                }
                self.deps.host.call("disable", id_payload(id)).await?;
                self.deps
                    .prefs
                    .patch(
                        id,
                        &Map::from_iter([("schedulable".to_owned(), Value::Bool(false))]),
                    )
                    .map_err(prefs_error)?;
                self.cancel_auto_stop(id, &actor, "manual_disable", None, None, true);
                self.deps.slot_sync.lifecycle_event(obj([
                    ("fn", Value::from("onCredentialEnded")),
                    ("slotId", Value::from(gemini_slot_id(id))),
                    ("provider", Value::from("gemini")),
                    ("status", Value::from("disabled")),
                    ("reason", Value::from("env_disabled")),
                    ("actor", Value::from(actor.as_str())),
                ]));
                sched.invalidate_catalog_cache();
                sched.sync_config_now("gemini_disable").await;
                let mut m = Map::new();
                m.insert("disabled".into(), Value::Bool(true));
                if let Some(r) = seat_release.filter(truthy) {
                    m.insert(
                        "seat_released".into(),
                        Value::Bool(r.get("released") == Some(&Value::Bool(true))),
                    );
                }
                Ok(Some(ok(Value::Object(m))))
            }
            ("POST", Some("enable")) => self.enable(id, &actor).await.map(Some),
            ("PUT", Some("proxy")) => self.proxy_route(req, id).await.map(Some),
            ("POST", Some("fingerprint/reset")) => self.fingerprint_reset(req, id).await.map(Some),
            (_, Some("authorization")) => self.authorization_route(req, id).await.map(Some),
            ("POST", Some("usage")) => self.manual_usage_probe(id).await.map(Some),
            ("POST", Some("refresh")) => self.refresh(id, &actor).await.map(Some),
            (_, Some("credential-json")) => {
                if method != "GET" {
                    return Ok(Some(fail_code(405, "method_not_allowed")));
                }
                if req.identity.role != "admin" {
                    return Ok(Some(fail(
                        403,
                        "forbidden",
                        "只有管理员可以下载 Gemini 原始凭据 JSON",
                    )));
                }
                // Node sets these headers before the host call, so error answers carry them too.
                let mut answer = match self.credential_json(id).await {
                    Ok(a) => a,
                    Err(e) => crate::error::catch_answer(&e),
                };
                answer.set_header("Pragma", "no-cache".into());
                answer.set_header("X-Content-Type-Options", "nosniff".into());
                Ok(Some(answer))
            }
            // Node's in-route method checks and the final 404.
            (_, Some("package")) => {
                if run_id.is_some() || method != "GET" {
                    return Ok(Some(fail_code(405, "method_not_allowed")));
                }
                if req.identity.role != "admin" {
                    return Ok(Some(fail(
                        403,
                        "forbidden",
                        "只有管理员可以导出 Gemini 完整环境包",
                    )));
                }
                // Node sets these headers before the host calls, so error answers carry them too.
                let mut answer = match self.export_package(id).await {
                    Ok(a) => a,
                    Err(e) => crate::error::catch_answer(&e),
                };
                answer.set_header("Pragma", "no-cache".into());
                answer.set_header("X-Content-Type-Options", "nosniff".into());
                Ok(Some(answer))
            }
            ("POST", Some("test-chat")) => self.test_chat(req, id).await.map(Some),
            ("POST", Some("import")) => self.import_environment(req, id).await.map(Some),
            ("PATCH", None) => self.patch_environment(req, id).await.map(Some),
            (_, Some("usage")) => Ok(Some(fail_code(405, "method_not_allowed"))),
            _ => Ok(Some(fail_code(404, "not_found"))),
        }
    }

    async fn credential_json(&self, id: &str) -> Result<PanelAnswer, PanelError> {
        let exported = self
            .deps
            .host
            .call("credential-json", id_payload(id))
            .await?;
        if !exported
            .get("credential")
            .is_some_and(|c| truthy(c) && matches!(c, Value::Object(_) | Value::Array(_)))
        {
            return Err(PanelError::protocol());
        }
        let pref = self.deps.prefs.get(id);
        let slot_code = pref
            .get("slot_code")
            .filter(|v| truthy(v))
            .cloned()
            .or_else(|| {
                self.deps
                    .slot_sync
                    .slot_identity(id)
                    .and_then(|i| i.get("slot_code").filter(|v| truthy(v)).cloned())
            })
            .unwrap_or(Value::Null);
        let or_default = |k: &str, d: &str| {
            exported
                .get(k)
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or_else(|| Value::from(d))
        };
        Ok(ok(obj([
            ("id", Value::from(id)),
            ("slot_code", slot_code),
            ("auth_method", or_default("auth_method", "oauth")),
            ("format", or_default("format", "antigravity_oauth_token")),
            (
                "has_refresh_token",
                Value::Bool(exported.get("has_refresh_token") == Some(&Value::Bool(true))),
            ),
            ("credential", exported["credential"].clone()),
        ])))
    }

    /// The owner a body asks for (`user_id` / `owner_user_id`): `Ok(None)` = not given,
    /// `Ok(Some(owner))` = given (owner may be cleared), `Err(answer)` = invalid / unknown user.
    pub(crate) fn body_owner(&self, body: &Value) -> Result<Option<Option<String>>, PanelAnswer> {
        let Some(b) = body.as_object() else {
            return Ok(None);
        };
        if !b.contains_key("user_id") && !b.contains_key("owner_user_id") {
            return Ok(None);
        }
        let raw = if b.contains_key("user_id") {
            b.get("user_id")
        } else {
            b.get("owner_user_id")
        };
        let next = match raw {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.is_empty() => None,
            Some(v) => normalize_owner_id(Some(&owner_string(v))),
        };
        let given =
            !matches!(raw, None | Some(Value::Null)) && raw.and_then(Value::as_str) != Some("");
        if given && next.is_none() {
            return Err(fail(400, "invalid_request", "无效的租户用户 ID"));
        }
        if let (Some(n), Some(users)) = (&next, self.deps.panel_users.as_ref())
            && !self
                .deps
                .supplier_tags
                .as_ref()
                .is_some_and(|s| s.allow_external_owner_ids())
            && !users.exists(n)
        {
            return Err(fail(404, "user_not_found", "user not found"));
        }
        Ok(Some(next))
    }

    /// `PATCH|PUT /environments/:id/supplier` (routes.mjs:5444-5486).
    async fn supplier_route(
        &self,
        req: &PanelRequest,
        id: &str,
    ) -> Result<PanelAnswer, PanelError> {
        let body = req.read_body(16 * 1024)?;
        if !body.is_object() {
            return Ok(fail(
                400,
                "invalid_json",
                "Request body must be a JSON object",
            ));
        }
        // Node projects the answer from `readEnvironment`'s view (a projection of a projection).
        let existing = self.read_environment(id).await?;
        let owner_change = match self.body_owner(&body) {
            Ok(o) => o,
            Err(answer) => return Ok(answer),
        };
        let next_owner = match &owner_change {
            Some(o) => o.clone(),
            None => self.env_owner_of(id),
        };
        let mut saved: Option<Value> = None;
        if let Some(store) = self.deps.supplier_tags.as_ref() {
            match store.apply_from_body(id, &body, next_owner.as_deref(), "manual") {
                Ok(t) => saved = t,
                Err(e) => return Ok(fail(e.status, e.code, e.message)),
            }
        }
        if let (Some(o), Some(owners)) = (&owner_change, self.deps.owners.as_ref()) {
            owners.change_owner(id, o.as_deref());
        }
        let view = self.to_env_view(
            &existing,
            ToEnvOpts {
                id: Some(id),
                owner_user_id: Some(next_owner.clone()),
                supplier_tag: Some(saved.clone()),
                ..ToEnvOpts::default()
            },
        )?;
        let mut m = Map::new();
        m.insert("id".into(), Value::from(id));
        for (k, v) in crate::supplier::supplier_fields(saved.as_ref(), self.now()) {
            m.insert(k, v);
        }
        m.insert(
            "owner_user_id".into(),
            next_owner.map_or(Value::Null, Value::from),
        );
        m.insert("environment".into(), view);
        Ok(ok(Value::Object(m)))
    }

    /// `POST /environments/:id/test-chat` (routes.mjs:6299-6373).
    async fn test_chat(&self, req: &PanelRequest, id: &str) -> Result<PanelAnswer, PanelError> {
        let body = req.read_body(32 * 1024)?;
        let Some(model) = crate::view::model_name(body.get("model")) else {
            return Ok(fail_code(400, "gemini_invalid_model"));
        };
        if !crate::testchat::valid_prompt(body.get("prompt")) {
            return Ok(fail_code(400, "gemini_invalid_prompt"));
        }
        let prompt = body["prompt"].as_str().unwrap_or("").to_owned();
        let run_id = self.start_model_test(id, &model, &prompt, &body).await?;
        Ok(ok(obj([("run_id", Value::from(run_id))])))
    }

    pub(crate) fn model_available(&self, id: &str) -> bool {
        self.deps.scheduler.environment_restriction(id)["liveNode"]["health_verdict"]["gemini"]["status"]
            == "available"
    }

    pub(crate) fn next_probe_model(
        &self,
        env: &Value,
        after: Option<&str>,
        groups: &[Value],
        now: i64,
    ) -> Option<String> {
        self.test_model(env, None, after, |model| {
            self.deps.scheduler.quota_group(model).is_some_and(|group| {
                !groups.iter().any(|g| {
                    g["scope"]["id"] == group
                        && g["recovery"]["next_probe_at_ms"]
                            .as_i64()
                            .is_none_or(|at| at > now)
                })
            })
        })
    }

    pub(crate) fn test_model_candidates(
        &self,
        env: &Value,
        requested: Option<&str>,
        after: Option<&str>,
        allowed: impl Fn(&str) -> bool,
    ) -> Vec<String> {
        let models = self.deps.catalog.project_models(env).testable;
        let mut candidates: Vec<&String> = models
            .iter()
            .filter(|model| {
                !model.starts_with("tab_")
                    && ![
                        "-disabled",
                        "-tiered",
                        "-sonar",
                        "image",
                        "-tts",
                        "embedding",
                    ]
                    .iter()
                    .any(|tag| model.contains(tag))
            })
            .filter(|model| allowed(model))
            .collect();
        candidates.sort_by_key(|model| {
            (
                requested != Some(model.as_str()),
                !model.starts_with("gemini-4-neon"),
                !model.starts_with("gemini-helium"),
                !model.starts_with("gemini-"),
                !model.contains("flash"),
            )
        });
        // Last attempted model is the cursor. A removed model starts a new pass.
        if let Some(pos) = after.and_then(|last| candidates.iter().position(|m| m.as_str() == last))
        {
            let mut rotated = Vec::with_capacity(candidates.len());
            rotated.extend(candidates[pos + 1..].iter().copied().cloned());
            rotated.extend(candidates[..=pos].iter().copied().cloned());
            return rotated;
        }
        candidates.into_iter().cloned().collect()
    }

    pub(crate) fn test_model(
        &self,
        env: &Value,
        requested: Option<&str>,
        after: Option<&str>,
        allowed: impl Fn(&str) -> bool,
    ) -> Option<String> {
        self.test_model_candidates(env, requested, after, allowed)
            .into_iter()
            .next()
    }

    pub async fn retest(
        &self,
        id: &str,
        requested: Option<&str>,
        group: Option<&str>,
    ) -> Result<crate::testchat::Run, PanelError> {
        let env = self.deps.host.call("get", id_payload(id)).await?;
        let mut candidates = self.test_model_candidates(&env, requested, None, |model| {
            group.is_none_or(|g| self.deps.scheduler.quota_group(model).as_deref() == Some(g))
        });
        // If a quota-group probe matches no visible model on this tier (e.g. Starter without
        // gemini-4-neon), fall back to the environment's visible models instead of getting stuck
        // with HTTP 409 gemini_model_unavailable.
        if candidates.is_empty() && group.is_some() {
            candidates = self.test_model_candidates(&env, requested, None, |_| true);
        }
        if candidates.is_empty() {
            return Err(PanelError::host("gemini_model_unavailable", 409));
        }
        let mut last_err: Option<PanelError> = None;
        let mut started_run_id: Option<String> = None;
        for model in candidates {
            match self
                .start_model_test(id, &model, "Reply OK", &Value::Null)
                .await
            {
                Ok(run_id) => {
                    started_run_id = Some(run_id);
                    break;
                }
                Err(err) if err.code() == "gemini_model_unavailable" => {
                    last_err = Some(err);
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        let run_id = match started_run_id {
            Some(run_id) => run_id,
            None => {
                return Err(
                    last_err.unwrap_or_else(|| PanelError::host("gemini_model_unavailable", 409))
                );
            }
        };
        let run = self.test_runs.wait(id, &run_id).await?;
        self.invalidate_inventory_cache(Some(id));
        Ok(run)
    }

    /// The model test of a manual enable. An earlier ban is lifted first, because a passing test
    /// cannot replace it; what the test itself reports does not stop the environment again.
    pub(crate) async fn retest_for_enable(&self, id: &str) -> Result<(), PanelError> {
        self.deps.slot_sync.manual_enabled(id).await;
        let run = self.retest(id, None, None).await;
        self.deps.slot_sync.manual_enabled(id).await;
        run.map(drop)
    }

    async fn start_model_test(
        &self,
        id: &str,
        model: &str,
        prompt: &str,
        body: &Value,
    ) -> Result<String, PanelError> {
        let (raw_effort, thinking_disabled) = crate::testchat::effort_of(body);
        let models = self.deps.test_chat_models.clone();
        let requested = if thinking_disabled || raw_effort == "auto" {
            None
        } else {
            models
                .as_ref()
                .and_then(|m| m.normalize_effort(&raw_effort))
        };
        let raw = self.deps.host.call("get", id_payload(id)).await?;
        if raw.get("auth_method").and_then(Value::as_str) == Some("api_key") {
            return Err(PanelError::host("gemini_api_key_retired", 400));
        }
        let bare = crate::envview::EnvViewInput {
            id: Some(id),
            ..crate::envview::EnvViewInput::bare(
                self.deps.catalog.as_ref(),
                self.deps.profiles.as_ref(),
                self.now(),
            )
        };
        let env = crate::envview::environment_view(&raw, &bare)?;
        let mut refresh = self.model_test_proxy(id, &raw)?;
        let resolved = models
            .as_ref()
            .and_then(|m| m.resolve(model, requested.as_deref(), thinking_disabled, &raw, &env));
        let (Some(target), Some(post)) =
            (self.deps.loopback.clone(), self.deps.loopback_post.clone())
        else {
            return Err(PanelError::host("gemini_loopback_unavailable", 503));
        };
        if env.get("auth_state").and_then(Value::as_str) != Some("authorized")
            || env.get("oauth_imported") == Some(&Value::Bool(true))
        {
            return Err(PanelError::host("gemini_environment_not_ready", 409));
        }
        let (Some((public_id, effort)), Some(models)) = (resolved, models) else {
            return Err(PanelError::host("gemini_model_unavailable", 409));
        };
        let payload = models.payload(&public_id, prompt, effort.as_deref(), thinking_disabled);
        refresh.insert("id".into(), Value::from(id));
        refresh.insert("force".into(), Value::Bool(true));
        self.test_runs.start(
            id,
            &public_id,
            payload,
            &target,
            (self.deps.run_id_gen)(),
            crate::testchat::ModelTest {
                credential_generation: raw["credential_generation"].as_str().map(str::to_owned),
                post,
                host: self.deps.host.clone(),
                scheduler: self.deps.scheduler.clone(),
                automatic: body.is_null(),
                refresh: (env["auth_method"] == "oauth").then_some(Value::Object(refresh)),
            },
        )
    }

    /// `PATCH /environments/:id/prefs` (routes.mjs:5840-5955).
    async fn prefs_route(
        &self,
        req: &PanelRequest,
        id: &str,
        actor: &str,
    ) -> Result<PanelAnswer, PanelError> {
        let body = req.read_body(4096)?;
        let Some(b) = body.as_object() else {
            return Ok(fail(400, "invalid_request", "无效的配置请求"));
        };
        let mut patch = Map::new();
        if b.contains_key("name") {
            match parse_display_name(b.get("name")) {
                Ok(v) => {
                    patch.insert("display_name".into(), v.map_or(Value::Null, Value::from));
                }
                Err(_) => {
                    return Ok(fail(
                        400,
                        "gemini_invalid_name",
                        "环境名称长度不能超过 80 个字符",
                    ));
                }
            }
        }
        if b.contains_key("schedule_level") {
            match parse_schedule_level(b.get("schedule_level")) {
                Ok(v) => {
                    patch.insert("schedule_level".into(), v.map_or(Value::Null, Value::from));
                }
                Err(_) => {
                    return Ok(fail(
                        400,
                        "gemini_invalid_schedule_level",
                        "调度优先级必须为 1–10 的整数或自动",
                    ));
                }
            }
        }
        if b.contains_key("weight") {
            match parse_weight(b.get("weight")) {
                Ok(v) => {
                    patch.insert("weight".into(), v.map_or(Value::Null, Value::from));
                }
                Err(_) => {
                    return Ok(fail(
                        400,
                        "gemini_invalid_weight",
                        "权重必须为 1–100 的整数或 null",
                    ));
                }
            }
        }
        if b.contains_key("schedulable") {
            let Some(s) = b.get("schedulable").and_then(Value::as_bool) else {
                return Ok(fail(400, "invalid_request", "schedulable 必须为布尔值"));
            };
            patch.insert("schedulable".into(), Value::Bool(s));
        }
        let mut telemetry: Option<Option<bool>> = None;
        if b.contains_key("telemetry_enabled") {
            match parse_telemetry_enabled(b.get("telemetry_enabled")) {
                Ok(v) => {
                    telemetry = Some(v);
                    patch.insert(
                        "telemetry_enabled".into(),
                        v.map_or(Value::Null, Value::Bool),
                    );
                }
                Err(_) => {
                    return Ok(fail(
                        400,
                        "invalid_request",
                        "telemetry_enabled 必须为布尔值或 null",
                    ));
                }
            }
        }
        let has_sub = b.contains_key("subscription_expires_at");
        if has_sub {
            match parse_subscription_expires_at(b.get("subscription_expires_at")) {
                Ok(v) => {
                    patch.insert(
                        "subscription_expires_at".into(),
                        v.map_or(Value::Null, Value::from),
                    );
                }
                Err(msg) => return Ok(fail(400, "invalid_subscription_expires_at", msg)),
            }
        }
        let mut host_env = match super::patch::capacity_patch(id, &body) {
            Ok(Some(payload)) => Some(self.deps.host.call("concurrency-set", payload).await?),
            Ok(None) => None,
            Err(err) => return Ok(err),
        };
        if let Some(t) = telemetry {
            let eff = resolve_effective_telemetry(t, Some(&self.deps.prefs.get_config()));
            host_env = Some(
                self.deps
                    .host
                    .call(
                        "telemetry-set",
                        obj([
                            ("id", Value::from(id)),
                            ("telemetry_enabled", Value::Bool(eff)),
                            ("telemetry_mode", Value::from(telemetry_mode(t))),
                        ]),
                    )
                    .await?,
            );
        }
        let host_env = match host_env.filter(truthy) {
            Some(e) => e,
            None => self.deps.host.call("get", id_payload(id)).await?,
        };
        if has_sub {
            let key = if patch.get("subscription_expires_at").is_some_and(truthy) {
                normalize_subscription_account_key(
                    gemini_email_of(&host_env).map(Value::from).as_ref(),
                )
            } else {
                None
            };
            patch.insert(
                "subscription_expires_account".into(),
                key.map_or(Value::Null, Value::from),
            );
        }
        let sched = self.deps.scheduler.clone();
        if !patch.is_empty() {
            let reopened = patch.get("schedulable") == Some(&Value::Bool(true));
            if reopened {
                self.retest_for_enable(id).await?;
                self.cancel_auto_stop(id, actor, "schedule_reopened", None, None, true);
            }
            if let Err(e) = self.deps.prefs.patch(id, &patch) {
                return Err(prefs_error(e));
            }
            if patch.contains_key("display_name") {
                let name = patch
                    .get("display_name")
                    .filter(|v| truthy(v))
                    .cloned()
                    .or_else(|| host_env.get("name").filter(|v| truthy(v)).cloned())
                    .unwrap_or(Value::Null);
                self.deps.slot_sync.lifecycle_event(obj([
                    ("fn", Value::from("syncSlotMetadata")),
                    ("rawId", Value::from(id)),
                    ("provider", Value::from("gemini")),
                    ("displayName", name),
                ]));
            }
            if patch.contains_key("schedulable") {
                let now = self.deps.prefs.resolved(id);
                let healthy =
                    now.get("schedulable") != Some(&Value::Bool(false)) && self.model_available(id);
                self.lifecycle_state_change(id, healthy);
            }
        }
        sched.invalidate_catalog_cache();
        sched.sync_config_now("gemini_prefs").await;
        Ok(ok(self.to_env_view(
            &host_env,
            ToEnvOpts {
                id: Some(id),
                ..ToEnvOpts::default()
            },
        )?))
    }

    /// `POST /environments/:id/enable` (routes.mjs:6446-6524).
    async fn enable(
        self: &std::sync::Arc<Self>,
        id: &str,
        actor: &str,
    ) -> Result<PanelAnswer, PanelError> {
        let owner = self.env_owner_of(id);
        let current = self.read_environment(id).await?;
        let proxy_id = current["proxy_id"].as_str();
        let enable = || self.deps.host.call("enable", id_payload(id));
        let result = if current["auth_state"] == "disabled"
            && let Some(proxy_id) = proxy_id
        {
            self.with_mutation_lock(&format!("proxy:{proxy_id}"), async {
                let _seat = self.claim_seat(proxy_id, Some(id)).await?;
                proxy_for(
                    self.deps.proxy_pool.as_deref(),
                    proxy_id,
                    ProxyForOpts {
                        owner: owner.as_deref(),
                        for_binding: true,
                        ..Default::default()
                    },
                )?;
                enable().await
            })
            .await
        } else {
            enable().await
        };
        let enable_res = match result {
            Err(error) if error.code() == "gemini_proxy_seat_taken" => {
                return Ok(fail(
                    409,
                    error.code(),
                    "这条代理的 Gemini 名额已满，请更换代理或腾出名额后再启用",
                ));
            }
            Err(error) if error.code() == "gemini_proxy_slash24_conflict" => {
                return Ok(fail(
                    409,
                    error.code(),
                    "这条代理所在的 /24 网段已被 Gemini 账号占用，请更换不同网段的代理或腾出名额后再启用",
                ));
            }
            other => other?,
        };
        let mut env = match enable_res.get("environment") {
            Some(e @ (Value::Object(_) | Value::Array(_))) => e.clone(),
            _ => self.deps.host.call("get", id_payload(id)).await?,
        };
        let email = gemini_email_of(&env);
        self.cancel_auto_stop(
            id,
            actor,
            "manual_enable",
            email.as_deref(),
            Some(owner.clone()),
            true,
        );
        if let Some(sub) = self.deps.subscription.as_ref()
            && sub.ensure_environment_seat(id, &env).await
        {
            env = self.deps.host.call("get", id_payload(id)).await?;
        }
        self.deps.catalog_sync.sync_discovered_models(&env);
        self.deps.scheduler.invalidate_catalog_cache();
        self.deps.scheduler.sync_config_now("gemini_enable").await;
        if proxy_id.is_some() {
            self.retest_for_enable(id).await?;
        }
        self.deps
            .prefs
            .patch(
                id,
                &Map::from_iter([("schedulable".to_owned(), Value::Bool(true))]),
            )
            .map_err(prefs_error)?;
        self.deps
            .scheduler
            .sync_config_now("gemini_schedulable")
            .await;
        self.sync_slot(
            &env,
            proxy_id.is_some() && self.model_available(id),
            Some(owner.clone()),
            Some("manual_enable"),
            Some(actor),
        );
        let view = self.to_env_view(
            &env,
            ToEnvOpts {
                id: Some(id),
                with_proxy_ready: proxy_id.is_none(),
                owner_user_id: Some(owner),
                ..ToEnvOpts::default()
            },
        )?;
        Ok(ok(obj([
            ("enabled", Value::Bool(true)),
            (
                "already_enabled",
                Value::Bool(enable_res.get("already_enabled") == Some(&Value::Bool(true))),
            ),
            ("environment", view),
        ])))
    }

    /// `POST /environments/:id/refresh` (routes.mjs:6525-6569).
    async fn refresh(&self, id: &str, actor: &str) -> Result<PanelAnswer, PanelError> {
        let raw = self.deps.host.call("get", id_payload(id)).await?;
        let environment = crate::envview::environment_view(
            &raw,
            &crate::envview::EnvViewInput::bare(
                self.deps.catalog.as_ref(),
                self.deps.profiles.as_ref(),
                self.now(),
            ),
        )?;
        let owner = self.env_owner_of(id);
        let proxy_id = environment["proxy_id"].as_str().unwrap_or("").to_owned();
        let target = self.bound_proxy(
            &proxy_id,
            ProxyForOpts {
                owner: owner.as_deref(),
                ..ProxyForOpts::default()
            },
        )?;
        let mut payload = Map::new();
        payload.insert("id".into(), Value::from(id));
        payload.extend(target);
        let mut refreshed = self
            .deps
            .host
            .call("refresh", Value::Object(payload))
            .await?;
        if environment.get("auth_method").and_then(Value::as_str) == Some("oauth")
            && let Some(sub) = self.deps.subscription.as_ref()
            && sub.ensure_environment_seat(id, &refreshed).await
        {
            refreshed = self.deps.host.call("get", id_payload(id)).await?;
        }
        self.retest(id, None, None).await?;
        let refresh_ok = self.model_available(id);
        self.deps.slot_sync.lifecycle_event(obj([
            ("fn", Value::from("onCredentialRefresh")),
            ("slotId", Value::from(gemini_slot_id(id))),
            ("provider", Value::from("gemini")),
            ("ok", Value::Bool(refresh_ok)),
        ]));
        self.sync_slot(&refreshed, refresh_ok, Some(owner), None, Some(actor));
        self.deps.catalog_sync.sync_discovered_models(&refreshed);
        let sched = self.deps.scheduler.clone();
        sched.invalidate_catalog_cache();
        sched.sync_config_now("gemini_refresh").await;
        Ok(ok(self.to_env_view(&refreshed, ToEnvOpts::default())?))
    }
}

/// `normalizeOwnerId(raw)` input: `String(raw || '')`.
pub(crate) fn owner_string(v: &Value) -> String {
    if truthy(v) {
        to_js_string(v)
    } else {
        String::new()
    }
}

fn prefs_error(e: crate::prefs::PrefsError) -> PanelError {
    crate::gemini_host::GeminiError::with_message(e.code, 400, &e.message).into()
}
