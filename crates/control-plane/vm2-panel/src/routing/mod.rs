//! routing.json from the panel: `GET /api/panel/routing` (the `buildRouting` view) and
//! `PUT /api/panel/routing` — validate, build the next document on a clone, write it atomically
//! (0600, Node's bytes), publish it, then hot-apply it to every subsystem Node touches.
//!
//! Ports panel-routes.mjs:2642-2718 (`applyValidatedRoutingPatch`), :11123-11197 and
//! routing-runtime.mjs:682-994 (`persistRoutingPatch` / `_persistRoutingPatchImpl`). The
//! subsystems live in other crates; each is a port of [`RoutingHooks`] that vm2d wires
//! (defaults: no-op). [`RoutingRuntime::apply_log`] records every hook call so the hot-apply
//! goldens can compare the observable state per subsystem with Node's.

pub mod config;
pub mod js;
pub mod validate;

use crate::routing::js::*;
use crate::routing::validate::Bad;
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use vm2_core::config::MAX_ACCOUNTS_PER_REQUEST;

/// `{ ok: false, status, body }` of a rejected PUT.
#[derive(Clone, Debug, PartialEq)]
pub struct Rejected {
    pub status: u16,
    pub body: Value,
}

/// What the subsystems answered (`applied` in Node).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Applied {
    pub concurrency: Value,
    pub rpm: Value,
    pub session_slots: Value,
    pub kernel_persona: Value,
    pub kernel_reload: Value,
    pub telemetry_sync: Value,
    pub gemini_sync: Value,
}

/// The telemetry change set `syncTelemetryUploadInterval` receives.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TelemetryChange {
    pub default_enabled: bool,
    pub prev_default_enabled: bool,
    pub disable_nonessential_changed: bool,
    pub audit_retention_changed: bool,
    pub interval_changed: bool,
}

/// Every subsystem `persistRoutingPatch` hot-applies (routing-runtime.mjs:892-975). vm2d wires the
/// real ones (scheduler, kernels, monitors); the defaults do nothing and report Node's
/// "nothing to do" values.
#[async_trait]
pub trait RoutingHooks: Send + Sync {
    async fn capacity_slots(&self, _routing: &Value, _apply: bool) -> Value {
        json!({"updated":0,"skipped":0,"failed":0})
    }
    /// `getHealth()?.setConfig(health_probe)` when the body had `health_probe`.
    fn health_probe(&self, _cfg: &Value) {}
    /// `getUsage()?.setConfig(usage_probe)`.
    fn usage_probe(&self, _cfg: &Value) {}
    /// `getQuotaCooldownRevalidation()?.setConfig(quota_cooldown_revalidation)` (#4190).
    fn quota_cooldown_revalidation(&self, _cfg: &Value) {}
    /// `getWarmup()?.setConfig(warmup)`.
    fn warmup(&self, _cfg: &Value) {}
    /// `getCragZombieGuard()?.setConfig(crag_zombie_guard)`.
    fn crag_zombie_guard(&self, _cfg: &Value) {}
    /// `getDeadSlotReaper()?.setConfig(dead_slot_reap)`.
    fn dead_slot_reap(&self, _cfg: &Value) {}
    /// `configureSlotCapacity(slot_capacity)`.
    fn slot_capacity(&self, _cfg: &Value) {}
    /// `stickyRouter.reloadConfig` + `accountQuota.reloadConfig` + `dailySessionGate.reloadConfig`
    /// + `poolScheduler.reloadConfig(poolSchedulerConfig())` (always, in that order).
    fn scheduler_reload(&self, _routing: &Value, _pool_scheduler_config: &Value) {}
    /// `syncKernelPanelConfig(routing)` → `{ updated, skipped }`.
    fn kernel_persona(&self, _routing: &Value) -> Value {
        json!({ "updated": 0, "skipped": 0 })
    }
    /// `reloadClaudeKernelsWhenIdle(routing, { idleOnly })` → number of kernels queued.
    async fn kernel_reload(&self, _routing: &Value, _idle_only: bool) -> f64 {
        0.0
    }
    /// `syncTelemetryUploadInterval(routing, change)`.
    async fn telemetry_sync(&self, _routing: &Value, _change: &TelemetryChange) -> Value {
        json!({ "updated": 0, "queued": 0, "skipped": 0, "failed": [] })
    }
    /// `getNotify()?.setConfig(notify)` (the stored value; [`crate::notify::NotifyService`]
    /// is updated by the runtime itself).
    fn notify(&self, _cfg: &Value) {}
    /// `requestLog.setConfig({ mode, retainDays, debugRetainDays, maxMb, mutedErrorClasses })`
    /// (P4's `set_mode` / `set_muted` are applied by the runtime itself).
    fn request_log(&self, _cfg: &Value) {}
    /// `failoverRunner.reloadConfig(failover)` when the body had `failover`.
    fn failover(&self, _cfg: &Value) {}
    /// Gemini usage-probe reconfigure + host `apply-policy` (body touched gemini beyond
    /// `waf_sanitizer`) → `Ok((shards_updated, shards_total))` / `Err(code)`.
    async fn gemini_apply(&self, _policy: &Value) -> Result<(f64, f64), String> {
        Err("gemini_host_unavailable".into())
    }
    /// Background async broadcast of `default_system_prompt_mode` (`"zero"` | `"official_full"`)
    /// to online Gemini slots (`PUT /internal/v1/policy` via `gemini-host` `apply-policy`)
    /// when `compatibility.craggemini_persona_preset` changes.
    fn gemini_default_prompt_mode_changed(&self, _mode: &str, _gemini_policy: &Value) {}
    /// `applyRoutingTierRpm(tiers)`.
    fn tier_rpm(&self, _tiers: &Value) -> Value {
        json!({ "default": 0, "pro": 0, "max": 0, "skipped": 0 })
    }
    /// `notifySchedulerTelemetry()` after a successful save.
    fn scheduler_telemetry(&self) {}
    /// `ensureRedaction(draft)` before the write (the kin-redact helper; `Err(code, message)`
    /// rejects the save like Node's throw).
    async fn ensure_redaction(&self, _redaction: &Value) -> Result<(), (String, String)> {
        Ok(())
    }
    /// `redactionStatus()`.
    fn redaction_status(&self) -> Value {
        json!({ "enabled": false, "ready": true, "error": null })
    }
    /// Scheduler sticky stats for `GET /routing` (`readStickyStatsAsync`).
    async fn sticky_stats(&self, routing: &Value) -> Value {
        let st = prop(Some(routing), "sticky");
        json!({
            "enabled": not_false(prop(st, "enabled")),
            "mode": if truthy(prop(st, "mode")) { prop(st, "mode").cloned().unwrap_or(Value::Null) } else { json!("conversation") },
            "source": "fallback_unavailable",
            "active_sessions": 0,
            "active_machines": 0,
            "total_hits": 0,
            "sessions": {},
        })
    }
}

/// No subsystems (tests, a panel without vm2d).
pub struct NoRoutingHooks;
impl RoutingHooks for NoRoutingHooks {}

/// The live routing document + its file (`ctx.routingConfig` / `routingConfigPath`).
pub struct RoutingRuntime {
    pub path: PathBuf,
    doc: parking_lot::RwLock<Arc<Value>>,
    pub hooks: Arc<dyn RoutingHooks>,
    /// `persistQueue`: saves run one at a time.
    queue: tokio::sync::Mutex<()>,
    /// `requestLog.setConfig` / muted classes (P4's live log state).
    pub usage: Option<Arc<crate::usage::UsageDeps>>,
    /// Notify monitor (`getNotify()?.setConfig`).
    pub notify: Option<Arc<crate::notify::NotifyService>>,
    /// `cfg.limits.max_body_bytes` (the PUT body limit and `max_body_bytes` of the GET view).
    pub max_body_bytes: f64,
    /// `KIN_STREAM_IDLE_TIMEOUT` fallback (ms).
    pub stream_idle_fallback_ms: f64,
    /// `FORK_SLOT_CAPACITY_DEFAULT_ENABLED` (slot-capacity.mjs:89): the `slot_capacity.enabled`
    /// the view reports when routing.json has no boolean there. vm2d sets it from
    /// `KIN_SLOT_CAPACITY_DEFAULT_ENABLED` (`vm2_slot::capacity::capacity_default_enabled`).
    pub slot_capacity_default_enabled: bool,
    /// Ordered record of every hot-apply call (goldens).
    log: Mutex<Vec<Value>>,
}

const GEMINI_WAF_ENV_NOTE: &str =
    "若服务端已配置环境变量覆盖项，线上流量会优先使用环境变量；未配置时按面板当前选项生效。";

fn catalogs() -> &'static Value {
    static C: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    C.get_or_init(|| serde_json::from_str(include_str!("catalogs.json")).unwrap_or(Value::Null))
}

impl RoutingRuntime {
    pub fn new(path: PathBuf, doc: Value, hooks: Arc<dyn RoutingHooks>) -> Self {
        Self {
            path,
            doc: parking_lot::RwLock::new(Arc::new(doc)),
            hooks,
            queue: tokio::sync::Mutex::new(()),
            usage: None,
            notify: None,
            max_body_bytes: 32.0 * 1024.0 * 1024.0,
            stream_idle_fallback_ms: 180_000.0,
            slot_capacity_default_enabled: true,
            log: Mutex::new(Vec::new()),
        }
    }

    /// Load and normalize the file (`loadRoutingConfig`).
    pub fn load(path: PathBuf, hooks: Arc<dyn RoutingHooks>) -> Result<Self, String> {
        let doc = vm2_core::routing::load_routing_config(&path).map_err(|e| e.to_string())?;
        Ok(Self::new(path, doc, hooks))
    }

    pub fn current(&self) -> Arc<Value> {
        self.doc.read().clone()
    }

    /// Swap the live document without a save (tests reset to a seed file; vm2d's backup restore
    /// reloads after the file was replaced).
    pub fn replace_for_test(&self, doc: Value) {
        if let Some(n) = &self.notify {
            n.set_config(doc.get("notify").unwrap_or(&Value::Null));
        }
        *self.doc.write() = Arc::new(doc);
    }

    pub fn apply_log(&self) -> Vec<Value> {
        self.log.lock().clone()
    }

    pub fn clear_apply_log(&self) {
        self.log.lock().clear();
    }

    fn record(&self, sub: &str, v: Value) {
        self.log
            .lock()
            .push(json!({ "subsystem": sub, "value": v }));
    }

    /// `GET /api/panel/routing` data (`buildRouting` + `max_body_bytes` / `max_body_mib`).
    pub async fn view(&self) -> Value {
        let doc = self.current();
        let mut rc = spread(Some(&doc));
        let compat = validate::canonical_persona_compat(
            prop(Some(&doc), "compatibility").unwrap_or(&Value::Null),
        );
        set(&mut rc, "compatibility", compat);
        let r = Value::Object(rc);
        let g = |k: &str| prop(Some(&r), k);
        let or_obj = |v: Js<'_>| {
            if truthy(v) {
                v.cloned().unwrap_or(Value::Null)
            } else {
                json!({})
            }
        };
        let mut quota = spread(g("quota").filter(|v| truthy(Some(v))));
        set(
            &mut quota,
            "daily_session_gate",
            vm2_core::routing::normalize::normalize_daily_session_gate(prop(
                g("quota"),
                "daily_session_gate",
            )),
        );
        let wc = catalogs().get("gemini_waf").cloned().unwrap_or(Value::Null);
        let mut waf = spread(Some(&wc));
        let env = std::env::var("ABV_TEXT_DATA_URL_MODE")
            .ok()
            .map(|v| trim(&v).to_owned())
            .filter(|v| !v.is_empty());
        set(
            &mut waf,
            "env_precedence",
            json!({ "text_data_url_mode": GEMINI_WAF_ENV_NOTE, "text_data_url_env_active": env }),
        );
        // `slotCapacityConfig(routing).enabled`: an explicit boolean wins, else the module default
        // `FORK_SLOT_CAPACITY_DEFAULT_ENABLED` (KIN_SLOT_CAPACITY_DEFAULT_ENABLED; the production
        // image sets it to 0, routing.json has no key -> the panel shows `false`).
        let slot_cap_enabled = match prop(g("slot_capacity"), "enabled") {
            Some(Value::Bool(b)) => *b,
            _ => self.slot_capacity_default_enabled,
        };
        let telemetry = json!({
            "audit_retention_days": num(telemetry_audit_retention_days(&r)),
            "upload_interval_seconds": num(telemetry_upload_interval(&r)),
            "default_enabled": is_true(prop(g("telemetry"), "default_enabled")),
            "disable_nonessential_traffic": is_true(prop(g("telemetry"), "disable_nonessential_traffic")),
        });
        let redaction = validate::redaction_strict(g("redaction"))
            .or_else(|_| {
                vm2_core::routing::normalize::normalize_redaction(g("redaction"))
                    .map_err(|e| validate::bad("", e))
            })
            .unwrap_or(Value::Null);
        let sessions = self.hooks.sticky_stats(&r).await;
        let max = self.max_body_bytes;
        let mut data = json!({
            "sticky": or_obj(g("sticky")),
            "quota": quota,
            "concurrency": or_obj(g("concurrency")),
            "tiers": config::normalize_tiers(g("tiers")),
            "logging": config::present_logging(g("logging").unwrap_or(&Value::Null)),
            "debug_body_chars_fallback": gateway_store::resolve_debug_body_chars(None),
            "pool": vm2_core::routing::normalize::normalize_pool_routing(g("pool")),
            "batch_group": vm2_core::routing::normalize::merge_batch_group_config(g("batch_group")),
            "failover": or_obj(g("failover")),
            "compatibility": present_compatibility(g("compatibility")),
            "inference": present_inference(g("inference")),
            "websocket": vm2_core::routing::normalize::normalize_inference_websocket(g("websocket")),
            "gemini": vm2_core::routing::normalize::normalize_gemini_routing(g("gemini")),
            "gemini_waf_catalog": Value::Object(waf),
            "anthropic": vm2_core::routing::normalize::normalize_anthropic_routing(g("anthropic")),
            "anthropic_brand_catalog": catalogs().get("anthropic_brand").cloned().unwrap_or(Value::Null),
            "official_cc": config::normalize_official_cc(g("official_cc")),
            "oauth": { "captcha_solver": config::public_captcha_solver(prop(g("oauth"), "captcha_solver")) },
            "health_probe": config::normalize_health_probe(g("health_probe")),
            "usage_probe": config::normalize_usage_probe(g("usage_probe")),
            "quota_cooldown_revalidation": config::normalize_quota_cooldown_revalidation(g("quota_cooldown_revalidation")),
            "warmup": config::normalize_warmup(g("warmup")),
            "dead_slot_reap": vm2_core::routing::normalize::normalize_dead_slot_reap_config(g("dead_slot_reap")),
            "notify": config::public_notify(g("notify")),
            "vm": vm2_core::routing::normalize::normalize_vm_config(g("vm")),
            "slot_capacity": { "enabled": slot_cap_enabled },
            "telemetry": telemetry,
            "redaction": redaction,
            "redaction_runtime": self.hooks.redaction_status(),
            "sessions": sessions,
        });
        if let Some(o) = data.as_object_mut() {
            let codex = config::normalize_codex_routing(g("codex"));
            let mut ordered = serde_json::Map::new();
            for (k, v) in std::mem::take(o) {
                if k == "gemini" {
                    ordered.insert("codex".into(), codex.clone());
                }
                ordered.insert(k, v);
            }
            *o = ordered;
            o.insert("max_body_bytes".into(), num(max));
            o.insert(
                "max_body_mib".into(),
                num((max / (1024.0 * 1024.0)).floor()),
            );
        }
        let table = vm2_core::routing::capacity::table(&r);
        data["capacity_defaults"] = table.clone();
        data["concurrency"]["default_max_per_account"] =
            table["anthropic_pro"]["max_concurrency"].clone();
        data["concurrency"]["fable_max_per_account"] =
            table["anthropic_max"]["max_concurrency"].clone();
        // Legacy readers still expose a single base plan per provider.
        for (key, plan) in [
            ("default", "anthropic_pro"),
            ("pro", "anthropic_pro"),
            ("max", "anthropic_max"),
        ] {
            data["tiers"][key]["max_concurrency"] = table[plan]["max_concurrency"].clone();
        }
        data["codex"]["quota"]["max_concurrency"] = table["openai_plus"]["max_concurrency"].clone();
        data["gemini"]["pool"]["max_concurrency_per_account"] =
            table["gemini_starter"]["max_concurrency"].clone();
        data["gemini"]["pool"]["max_sessions_per_account"] =
            table["gemini_starter"]["max_sessions"].clone();
        data["inference"]["session_slots"] = table["anthropic_pro"]["session_slots"].clone();
        json!({ "ok": true, "data": data })
    }

    /// `persistRoutingPatch(body)` (routing-runtime.mjs:682): the queued merge + write + hot-apply
    /// without the panel PUT's validation (usage profiles, PANELGAPS P3-07). `Err` = the thrown
    /// message.
    pub async fn persist_patch(&self, body: &Value) -> Result<(), String> {
        self.persist(body).await.map(|_| ()).map_err(|b| b.message)
    }

    async fn persist(&self, body: &Value) -> Result<Applied, Bad> {
        let _turn = self.queue.lock().await;
        self.persist_locked(body, self.current()).await
    }

    /// The save response previews the affected slots. Apply rechecks the table under `queue`.
    async fn capacity_action(&self, cur: &Value, body: &Value) -> Result<Value, Rejected> {
        use vm2_core::routing::capacity::{STANDARD, table, validate};
        let reject = |status, code: &str, message: &str| Rejected {
            status,
            body: json!({"ok":false,"error":{"code":code,"message":message}}),
        };
        let action = body["capacity_action"].as_str();
        let next = match action {
            Some("reset") => &*STANDARD,
            Some("save") => &body["capacity_defaults"],
            Some("apply") => table(cur),
            _ => return Err(reject(400, "invalid_capacity_action", "无效的套餐操作")),
        };
        if body
            .get("expected_defaults")
            .is_some_and(|v| v != table(cur))
        {
            return Err(reject(
                409,
                "capacity_changed",
                "套餐默认值已被修改，请刷新后重试",
            ));
        }
        validate(next).map_err(|msg| reject(400, "invalid_capacity_defaults", &msg))?;
        let apply = action == Some("apply");
        if !apply {
            let mut doc = cur.clone();
            doc["capacity_defaults"] = next.clone();
            vm2_core::routing::persist_routing(&self.path, &doc).map_err(|err| {
                tracing::warn!(error = %err, "capacity defaults write failed");
                reject(503, "routing_persist_failed", "套餐默认值保存失败")
            })?;
            *self.doc.write() = Arc::new(doc);
        }
        let doc = self.current();
        self.hooks
            .scheduler_reload(&doc, &pool_scheduler_config(&doc));
        let stats = self.hooks.capacity_slots(&doc, apply).await;
        self.hooks.scheduler_telemetry();
        Ok(json!({"capacity_defaults":next,"capacity_stats":stats}))
    }

    pub async fn put(&self, mut body: Value) -> Result<Value, Rejected> {
        if let Some(c) = prop(Some(&body), "compatibility")
            .filter(|v| truthy(Some(v)))
            .cloned()
        {
            if let Some(o) = body.as_object_mut() {
                o.insert(
                    "compatibility".into(),
                    validate::canonical_persona_compat(&c),
                );
            }
        }
        let _turn = self.queue.lock().await;
        let cur = self.current();
        if body.get("capacity_action").is_some() {
            return self.capacity_action(&cur, &body).await;
        }
        let reject400 = |b: Bad| Rejected {
            status: 400,
            body: json!({ "ok": false, "error": { "type": "invalid_request_error", "code": b.code, "message": b.message } }),
        };
        let pre: Result<(), Bad> = (|| {
            validate::notify(&body)?;
            validate::pool(&body)?;
            validate::websocket(&body)?;
            validate::gemini(&body)?;
            validate::anthropic(&body)?;
            validate::quota(&body, prop(Some(&cur), "quota"))?;
            validate::logging(&body, prop(Some(&cur), "logging"))?;
            validate::redaction(&body)?;
            Ok(())
        })();
        pre.map_err(reject400)?;
        if plain_object(Some(&body)).is_some_and(|m| m.contains_key("vm")) {
            if let Err(msg) = validate::vm_config(prop(Some(&body), "vm")) {
                return Err(Rejected {
                    status: 400,
                    body: json!({ "ok": false, "error": { "type": "invalid_request_error", "code": "invalid_vm_config", "message": msg } }),
                });
            }
        }
        let mut problems = validate::persona(&body);
        problems.extend(validate::inference(&body));
        problems.extend(validate::telemetry(&body));
        if !problems.is_empty() {
            return Err(Rejected {
                status: 400,
                body: json!({ "ok": false, "error": {
                    "type": "invalid_request_error", "code": "invalid_persona_template",
                    "message": problems.join("；"), "problems": problems,
                } }),
            });
        }
        // `prepareInheritedInferenceEngine`: the engine is always `rust` (no switch to run).
        let applied = match self.persist_locked(&body, cur).await {
            Ok(a) => a,
            Err(b) => {
                let status = if b.code == "routing_persist_failed" {
                    503
                } else {
                    400
                };
                let mut e = serde_json::Map::new();
                if status == 400 {
                    e.insert("type".into(), s("invalid_request_error"));
                }
                e.insert("code".into(), s(&b.code));
                e.insert("message".into(), s(&b.message));
                return Err(Rejected {
                    status,
                    body: json!({ "ok": false, "error": e }),
                });
            }
        };
        self.hooks.scheduler_telemetry();
        let doc = self.current();
        let mut data = config::public_routing_config(&doc)
            .as_object()
            .cloned()
            .unwrap_or_default();
        data.insert("redaction_runtime".into(), self.hooks.redaction_status());
        data.insert("applied_concurrency".into(), applied.concurrency);
        data.insert("applied_rpm".into(), applied.rpm);
        data.insert("applied_session_slots".into(), applied.session_slots);
        data.insert("kernel_persona".into(), applied.kernel_persona);
        data.insert("telemetry_sync".into(), applied.telemetry_sync);
        data.insert("gemini_sync".into(), applied.gemini_sync);
        data.insert(
            "inference_runtime".into(),
            json!({ "ok": true, "changed": false, "items": [] }),
        );
        Ok(Value::Object(data))
    }

    /// `requestLog.setConfig({ mode, retainDays, debugRetainDays, maxMb, mutedErrorClasses })`.
    fn apply_logging(&self, l: &Value) {
        if let Some(u) = &self.usage {
            u.set_mode(&to_js_string_or_empty(l.get("mode")));
            if l.get("muted_error_classes").is_some() {
                u.set_muted(vm2_core::errors::class::resolve_muted_error_classes(
                    l.get("muted_error_classes"),
                ));
            }
        }
        let mut rec = serde_json::Map::new();
        for (k, src) in [
            ("mode", "mode"),
            ("retainDays", "retain_days"),
            ("debugRetainDays", "debug_retain_days"),
            ("maxMb", "max_mb"),
            ("mutedErrorClasses", "muted_error_classes"),
        ] {
            if let Some(v) = l.get(src) {
                rec.insert(k.into(), v.clone());
            }
        }
        self.hooks.request_log(&Value::Object(rec.clone()));
        self.record("request_log", Value::Object(rec));
    }

    /// Both callers hold `queue` from the snapshot through publication and hot-apply.
    async fn persist_locked(&self, body: &Value, cur: Arc<Value>) -> Result<Applied, Bad> {
        let b = Some(body);
        let bm = plain_object(b);
        let c = Some(cur.as_ref());
        let sc = prop(b, "slot_capacity");
        if !is_nullish(sc) {
            let ok = plain_object(sc)
                .is_some_and(|m| !m.contains_key("enabled") || is_bool(m.get("enabled")));
            if !ok {
                return Err(validate::bad(
                    "invalid_slot_capacity",
                    "slot_capacity.enabled 必须是布尔",
                ));
            }
        }
        let fo = prop(b, "failover");
        if plain_object(fo).is_some_and(|m| m.contains_key("max_accounts_per_request")) {
            let cap = prop(fo, "max_accounts_per_request");
            let ok = int_of(cap).is_some_and(|n| (1.0..=MAX_ACCOUNTS_PER_REQUEST).contains(&n));
            if !ok {
                return Err(validate::bad(
                    "invalid_failover_account_cap",
                    format!("单请求账号总数必须为 1–{MAX_ACCOUNTS_PER_REQUEST} 的整数（含首号）"),
                ));
            }
        }
        validate::notify(body)?;
        validate::websocket(body)?;
        validate::gemini(body)?;
        validate::anthropic(body)?;
        validate::quota(body, prop(c, "quota"))?;
        validate::logging(body, prop(c, "logging"))?;
        if let Some(compat) = prop(b, "compatibility").filter(|v| truthy(Some(v))) {
            let p = validate::craggemini_inbound(compat);
            if !p.is_empty() {
                return Err(validate::bad("invalid_persona_template", p.join("; ")));
            }
        }
        let next_redaction =
            if bm.is_some_and(|m| m.contains_key("redaction")) && prop(b, "redaction").is_some() {
                Some(validate::redaction_strict(prop(b, "redaction"))?)
            } else {
                None
            };

        let mut draft = cur.as_object().cloned().unwrap_or_default();
        let dv = |d: &serde_json::Map<String, Value>, k: &str| d.get(k).cloned();
        let prev_official = dv(&draft, "official_cc");
        let prev_health = dv(&draft, "health_probe");
        let prev_usage = dv(&draft, "usage_probe");
        let prev_qcr = dv(&draft, "quota_cooldown_revalidation");
        let prev_warmup = dv(&draft, "warmup");
        let prev_zombie = dv(&draft, "crag_zombie_guard");
        let prev_reap = dv(&draft, "dead_slot_reap");
        let prev_notify = dv(&draft, "notify");
        let prev_tiers = dv(&draft, "tiers");
        let prev_gate = prop(draft.get("quota"), "daily_session_gate").cloned();
        let prev_idle = vm2_core::config::stream_idle_timeout_ms(c, self.stream_idle_fallback_ms);
        let prev_bytes = vm2_core::config::max_request_bytes(c, 32.0 * 1024.0 * 1024.0);
        let prev_interval = telemetry_upload_interval(&cur);
        let prev_audit = telemetry_audit_retention_days(&cur);
        let prev_default_enabled = is_true(prop(prop(c, "telemetry"), "default_enabled"));
        let prev_disable_ne = is_true(prop(prop(c, "telemetry"), "disable_nonessential_traffic"));
        let prev_persona_preset = lower(trim(&to_js_string_or_empty(
            prop(prop(c, "compatibility"), "persona_preset")
                .or_else(|| prop(prop(c, "compatibility"), "crag_persona_preset")),
        )));
        let prev_craggemini_preset = effective_craggemini_preset(prop(c, "compatibility"));
        let prev_craggemini_agent = normalize_craggemini_custom_agent_profile(prop(
            prop(c, "compatibility"),
            "craggemini_custom_agent_profile",
        ));
        let prev_gemini_strategy = effective_gemini_strategy(&cur);

        if let Some(st) = prop(b, "sticky").filter(|v| truthy(Some(v))) {
            let patch = plain_object(Some(st)).cloned().unwrap_or_default();
            let mut ns = merge2(draft.get("sticky").filter(|v| truthy(Some(v))), Some(st));
            if patch.contains_key("session_ttl_seconds") && !patch.contains_key("ttl_seconds") {
                set(&mut ns, "ttl_seconds", patch["session_ttl_seconds"].clone());
            } else if patch.contains_key("ttl_seconds")
                && !patch.contains_key("session_ttl_seconds")
                && ns.contains_key("session_ttl_seconds")
            {
                set(&mut ns, "session_ttl_seconds", patch["ttl_seconds"].clone());
            }
            draft.insert("sticky".into(), Value::Object(ns));
        }
        if let Some(q) = prop(b, "quota").filter(|v| truthy(Some(v))) {
            let gate =
                if plain_object(Some(q)).is_some_and(|m| m.contains_key("daily_session_gate")) {
                    config::merge_daily_session_gate(
                        prev_gate.as_ref(),
                        prop(Some(q), "daily_session_gate"),
                    )
                } else {
                    vm2_core::routing::normalize::normalize_daily_session_gate(prev_gate.as_ref())
                };
            let mut nq = merge2(draft.get("quota").filter(|v| truthy(Some(v))), Some(q));
            set(&mut nq, "daily_session_gate", gate);
            draft.insert("quota".into(), Value::Object(nq));
        }
        if let Some(v) = prop(b, "concurrency").filter(|v| truthy(Some(v))) {
            let m = merge2(
                draft.get("concurrency").filter(|v| truthy(Some(v))),
                Some(v),
            );
            draft.insert("concurrency".into(), Value::Object(m));
        }
        if let Some(v) = prop(b, "pool").filter(|v| truthy(Some(v))) {
            let m = merge2(draft.get("pool").filter(|v| truthy(Some(v))), Some(v));
            draft.insert(
                "pool".into(),
                vm2_core::routing::normalize::normalize_pool_routing(Some(&Value::Object(m))),
            );
        }
        if let Some(v) = prop(b, "batch_group").filter(|v| plain_object(Some(v)).is_some()) {
            let m = merge2(
                draft.get("batch_group").filter(|v| truthy(Some(v))),
                Some(v),
            );
            draft.insert(
                "batch_group".into(),
                vm2_core::routing::normalize::merge_batch_group_config(Some(&Value::Object(m))),
            );
        }
        if let Some(v) = fo.filter(|v| truthy(Some(v))) {
            let m = merge2(draft.get("failover").filter(|v| truthy(Some(v))), Some(v));
            draft.insert("failover".into(), Value::Object(m));
        }
        if let Some(v) = prop(b, "inference").filter(|v| truthy(Some(v))) {
            let m = merge2(draft.get("inference").filter(|v| truthy(Some(v))), Some(v));
            draft.insert(
                "inference".into(),
                config::normalize_inference(Some(&Value::Object(m))),
            );
        }
        if let Some(cp) = prop(b, "compatibility").filter(|v| truthy(Some(v))) {
            let cpm = plain_object(Some(cp)).cloned().unwrap_or_default();
            let prev_c = draft
                .get("compatibility")
                .filter(|v| truthy(Some(v)))
                .cloned();
            let mut nc = merge2(prev_c.as_ref(), Some(cp));
            for key in ["blocked_clients", "craggemini_usage_passthrough_presets"] {
                if let Some(patch) = cpm.get(key).filter(|v| v.is_object()) {
                    let base = prop(prev_c.as_ref(), key).filter(|v| v.is_object());
                    set(&mut nc, key, Value::Object(merge2(base, Some(patch))));
                }
            }
            nc.shift_remove("persona_rules");
            nc.shift_remove("persona_leak_append");
            if cpm.contains_key("persona_preset") && !cpm.contains_key("crag_persona_preset") {
                nc.shift_remove("crag_persona_preset");
            } else if !cpm.contains_key("persona_preset")
                && cpm.contains_key("crag_persona_preset")
                && !trim(&to_js_string_or_empty(cpm.get("crag_persona_preset"))).is_empty()
            {
                let v = cpm["crag_persona_preset"].clone();
                set(&mut nc, "persona_preset", v);
                nc.shift_remove("crag_persona_preset");
            }
            // Global zero linkage: transitioning global `persona_preset` into `zero` also turns
            // `craggemini_persona_preset` to `zero` unless the patch explicitly sets it.
            let next_persona_preset = lower(trim(&to_js_string_or_empty(nc.get("persona_preset"))));
            if next_persona_preset == "zero"
                && prev_persona_preset != "zero"
                && !cpm.contains_key("craggemini_persona_preset")
            {
                set(&mut nc, "craggemini_persona_preset", s("zero"));
            }
            if cpm.contains_key("cch_enabled") || is_nullish(nc.get("cch_enabled")) {
                let v = not_false(nc.get("cch_enabled"));
                set(&mut nc, "cch_enabled", Value::Bool(v));
            }
            if cpm.contains_key("preserve_pruned_tool_results") {
                let v = is_true(nc.get("preserve_pruned_tool_results"));
                set(&mut nc, "preserve_pruned_tool_results", Value::Bool(v));
            }
            if cpm.contains_key("materialize_remote_images")
                || is_nullish(nc.get("materialize_remote_images"))
            {
                let v = not_false(nc.get("materialize_remote_images"));
                set(&mut nc, "materialize_remote_images", Value::Bool(v));
            }
            if cpm.contains_key("tool_result_prune_cache_mib") {
                let v = config::normalize_prune_cache_mib(nc.get("tool_result_prune_cache_mib"));
                set(&mut nc, "tool_result_prune_cache_mib", v);
            }
            let pl = nc.get("craggemini_system_placement");
            if cpm.contains_key("craggemini_system_placement")
                || is_nullish(pl)
                || trim(&to_js_string(pl)).is_empty()
            {
                let v = vm2_core::routing::normalize::normalize_craggemini_system_placement(
                    nc.get("craggemini_system_placement"),
                );
                set(&mut nc, "craggemini_system_placement", s(v));
            }
            let ca = nc.get("craggemini_custom_agent_profile");
            if cpm.contains_key("craggemini_custom_agent_profile")
                || is_nullish(ca)
                || trim(&to_js_string(ca)).is_empty()
            {
                let v = normalize_craggemini_custom_agent_profile(ca);
                set(&mut nc, "craggemini_custom_agent_profile", s(&v));
            }
            if cpm.contains_key("count_tokens_mode") || nc.contains_key("count_tokens_mode") {
                set(&mut nc, "count_tokens_mode", s("local"));
            }
            draft.insert("compatibility".into(), Value::Object(nc));
        }
        if let Some(v) = prop(b, "websocket").filter(|v| truthy(Some(v))) {
            let m = merge2(draft.get("websocket").filter(|v| truthy(Some(v))), Some(v));
            draft.insert(
                "websocket".into(),
                vm2_core::routing::normalize::normalize_inference_websocket(Some(&Value::Object(
                    m,
                ))),
            );
        }
        if let Some(v) = prop(b, "codex").filter(|v| truthy(Some(v))) {
            let m = config::merge_codex_routing(draft.get("codex"), Some(v));
            draft.insert("codex".into(), m);
        }
        if let Some(v) = prop(b, "gemini").filter(|v| truthy(Some(v))) {
            let m = config::merge_gemini_routing(draft.get("gemini"), Some(v));
            draft.insert("gemini".into(), m);
        }
        if let Some(v) = prop(b, "anthropic").filter(|v| truthy(Some(v))) {
            let m = config::merge_anthropic_routing(draft.get("anthropic"), Some(v));
            draft.insert("anthropic".into(), m);
        }
        if let Some(v) = prop(b, "vm").filter(|v| truthy(Some(v))) {
            let prevv = draft.get("vm").filter(|v| is_objlike(Some(v))).cloned();
            let mut next = merge2(prevv.as_ref(), Some(v));
            if let Some(sm) =
                prop(Some(v), "smbios").filter(|x| truthy(Some(x)) && is_objlike(Some(x)))
            {
                let base = prop(prevv.as_ref(), "smbios").filter(|x| truthy(Some(x)));
                set(&mut next, "smbios", Value::Object(merge2(base, Some(sm))));
            }
            draft.insert(
                "vm".into(),
                vm2_core::routing::normalize::normalize_vm_config(Some(&Value::Object(next))),
            );
        }
        if let Some(oa) = prop(b, "oauth")
            .filter(|v| plain_object(Some(v)).is_some_and(|m| m.contains_key("captcha_solver")))
        {
            let solver = config::merge_captcha_solver(
                prop(draft.get("oauth"), "captcha_solver"),
                prop(Some(oa), "captcha_solver"),
            )?;
            let mut o = spread(draft.get("oauth").filter(|v| truthy(Some(v))));
            set(&mut o, "captcha_solver", solver);
            draft.insert("oauth".into(), Value::Object(o));
        }
        if let Some(t) = prop(b, "telemetry").filter(|v| plain_object(Some(v)).is_some()) {
            let tm = plain_object(Some(t)).cloned().unwrap_or_default();
            let mut nt = spread(draft.get("telemetry").filter(|v| truthy(Some(v))));
            let wrap = json!({ "telemetry": t });
            if tm.contains_key("audit_retention_days") {
                set(
                    &mut nt,
                    "audit_retention_days",
                    num(telemetry_audit_retention_days(&wrap)),
                );
            }
            if tm.contains_key("upload_interval_seconds") {
                set(
                    &mut nt,
                    "upload_interval_seconds",
                    num(telemetry_upload_interval(&wrap)),
                );
            }
            if tm.contains_key("default_enabled") {
                set(
                    &mut nt,
                    "default_enabled",
                    Value::Bool(is_true(tm.get("default_enabled"))),
                );
            }
            if tm.contains_key("disable_nonessential_traffic") {
                set(
                    &mut nt,
                    "disable_nonessential_traffic",
                    Value::Bool(is_true(tm.get("disable_nonessential_traffic"))),
                );
            }
            draft.insert("telemetry".into(), Value::Object(nt));
        }
        let objlike_body = is_objlike(b);
        if objlike_body && !is_nullish(prop(b, "official_cc")) {
            let m = merge2(prev_official.as_ref(), prop(b, "official_cc"));
            draft.insert(
                "official_cc".into(),
                config::normalize_official_cc(Some(&Value::Object(m))),
            );
        }
        if objlike_body && !is_nullish(prop(b, "health_probe")) {
            let m = config::merge_health_probe(
                prop(b, "health_probe").unwrap_or(&Value::Null),
                prev_health.as_ref(),
            );
            draft.insert("health_probe".into(), m);
        }
        let shallow = |prev: &Option<Value>, k: &str| -> Option<Value> {
            if !objlike_body || is_nullish(prop(b, k)) {
                return None;
            }
            let p = prev.as_ref().filter(|v| is_objlike(Some(v)));
            let n = prop(b, k).filter(|v| is_objlike(Some(v)));
            Some(Value::Object(merge2(p, n)))
        };
        if let Some(m) = shallow(&prev_usage, "usage_probe") {
            draft.insert(
                "usage_probe".into(),
                config::normalize_usage_probe(Some(&m)),
            );
        }
        if let Some(m) = shallow(&prev_qcr, "quota_cooldown_revalidation") {
            draft.insert(
                "quota_cooldown_revalidation".into(),
                config::normalize_quota_cooldown_revalidation(Some(&m)),
            );
        }
        if let Some(m) = shallow(&prev_warmup, "warmup") {
            draft.insert("warmup".into(), config::normalize_warmup(Some(&m)));
        }
        if let Some(m) = shallow(&prev_zombie, "crag_zombie_guard") {
            draft.insert(
                "crag_zombie_guard".into(),
                config::normalize_crag_zombie_guard(Some(&m)),
            );
        }
        if let Some(m) = shallow(&prev_reap, "dead_slot_reap") {
            draft.insert(
                "dead_slot_reap".into(),
                vm2_core::routing::normalize::normalize_dead_slot_reap_config(Some(&m)),
            );
        }
        if objlike_body && !is_nullish(prop(b, "notify")) {
            draft.insert(
                "notify".into(),
                config::merge_notify(prev_notify.as_ref(), prop(b, "notify")),
            );
        }
        let tiers_src = match prop(b, "tiers").filter(|v| truthy(Some(v))) {
            Some(t) => config::merge_tier_maps(prev_tiers.as_ref(), Some(t)),
            None => prev_tiers.clone().unwrap_or(Value::Null),
        };
        draft.insert("tiers".into(), config::normalize_tiers(Some(&tiers_src)));
        config::sync_tier_defaults(&mut draft);
        if let Some(l) = prop(b, "logging").filter(|v| truthy(Some(v))) {
            let m = merge2(draft.get("logging").filter(|v| truthy(Some(v))), Some(l));
            draft.insert(
                "logging".into(),
                Value::Object(config::normalize_logging_config(&Value::Object(m))),
            );
        }
        let touches_redaction = next_redaction.is_some();
        if let Some(r) = next_redaction {
            draft.insert("redaction".into(), r);
        }
        if let Some(scv) = sc.filter(|v| truthy(Some(v))) {
            if plain_object(Some(scv)).is_some_and(|m| m.contains_key("enabled")) {
                let mut m = spread(draft.get("slot_capacity").filter(|v| truthy(Some(v))));
                set(
                    &mut m,
                    "enabled",
                    prop(Some(scv), "enabled").cloned().unwrap_or(Value::Null),
                );
                draft.insert("slot_capacity".into(), Value::Object(m));
            }
        }

        let next = Value::Object(draft);
        // Atomic write (tmp + rename, 0600, `JSON.stringify(draft, null, 2)`), then publish.
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| validate::bad("routing_persist_failed", e.to_string()))?;
        }
        // Only the redaction helper can change before commit. Replaying other hooks on
        // rejection would advance the routing version and override the startup log mode.
        let write = async {
            if touches_redaction {
                self.hooks
                    .ensure_redaction(&next["redaction"])
                    .await
                    .map_err(|(code, msg)| validate::bad(&code, msg))?;
            }
            let text = vm2_core::routing::serialize_routing(&next);
            vm2_core::routing::atomic_write(&self.path, text.as_bytes(), 0o600)
                .map_err(|e| validate::bad("routing_persist_failed", e.to_string()))
        };
        if let Err(err) = write.await {
            if touches_redaction
                && self
                    .hooks
                    .ensure_redaction(&cur["redaction"])
                    .await
                    .is_err()
            {
                tracing::warn!("failed to restore redaction after rejected routing save");
            }
            return Err(err);
        }
        *self.doc.write() = Arc::new(next.clone());
        Ok(self
            .hot_apply(
                body,
                &next,
                prev_idle,
                prev_bytes,
                prev_interval,
                prev_audit,
                prev_default_enabled,
                prev_disable_ne,
                prev_craggemini_preset,
                &prev_craggemini_agent,
                prev_gemini_strategy,
            )
            .await)
    }

    #[allow(clippy::too_many_arguments)]
    async fn hot_apply(
        &self,
        body: &Value,
        r: &Value,
        prev_idle: f64,
        prev_bytes: f64,
        prev_interval: f64,
        prev_audit: f64,
        prev_default_enabled: bool,
        prev_disable_ne: bool,
        prev_craggemini_preset: &str,
        prev_craggemini_agent: &str,
        prev_gemini_strategy: &str,
    ) -> Applied {
        let b = Some(body);
        let rv = Some(r);
        let present = |k: &str| !is_nullish(prop(b, k));
        let h = &self.hooks;
        if present("health_probe") {
            h.health_probe(&r["health_probe"]);
            self.record("health_probe", r["health_probe"].clone());
        }
        if present("usage_probe") {
            h.usage_probe(&r["usage_probe"]);
            self.record("usage_probe", r["usage_probe"].clone());
        }
        if present("quota_cooldown_revalidation") {
            h.quota_cooldown_revalidation(&r["quota_cooldown_revalidation"]);
            self.record(
                "quota_cooldown_revalidation",
                r["quota_cooldown_revalidation"].clone(),
            );
        }
        if present("warmup") {
            h.warmup(&r["warmup"]);
            self.record("warmup", r["warmup"].clone());
        }
        if present("crag_zombie_guard") {
            h.crag_zombie_guard(&r["crag_zombie_guard"]);
            self.record("crag_zombie_guard", r["crag_zombie_guard"].clone());
        }
        if present("dead_slot_reap") {
            h.dead_slot_reap(&r["dead_slot_reap"]);
            self.record("dead_slot_reap", r["dead_slot_reap"].clone());
        }
        if present("notify") {
            if let Some(n) = &self.notify {
                n.set_config(&r["notify"]);
            }
            h.notify(&r["notify"]);
            self.record("notify", r["notify"].clone());
        }
        if truthy(prop(b, "logging")) {
            self.apply_logging(&r["logging"]);
        }
        if plain_object(prop(b, "slot_capacity")).is_some_and(|m| m.contains_key("enabled")) {
            h.slot_capacity(&r["slot_capacity"]);
            self.record("slot_capacity", r["slot_capacity"].clone());
        }
        let pool_cfg = pool_scheduler_config(r);
        h.scheduler_reload(r, &pool_cfg);
        self.record("scheduler_reload", pool_cfg);
        let session_slots = json!({"updated":0,"skipped":0});
        let idle_changed =
            vm2_core::config::stream_idle_timeout_ms(rv, self.stream_idle_fallback_ms) != prev_idle;
        let bytes_changed =
            vm2_core::config::max_request_bytes(rv, 32.0 * 1024.0 * 1024.0) != prev_bytes;
        let audit_changed = telemetry_audit_retention_days(r) != prev_audit;
        let interval_changed = telemetry_upload_interval(r) != prev_interval;
        let compat_touches = plain_object(prop(b, "compatibility")).is_some_and(|m| {
            [
                "cache_ttl",
                "persona_preset",
                "crag_persona_preset",
                "cch_enabled",
                "cc_entrypoint",
            ]
            .iter()
            .any(|k| m.contains_key(*k))
        });
        let inf_touches = plain_object(prop(b, "inference")).is_some_and(|m| {
            [
                "session_idle_ttl_seconds",
                "session_slots",
                "prewarm_enabled",
                "mode_b_builder_profile",
                "mode_b_max_builders",
            ]
            .iter()
            .any(|k| m.contains_key(*k))
        });
        let kernel_persona =
            if compat_touches || inf_touches || idle_changed || bytes_changed || audit_changed {
                let v = h.kernel_persona(r);
                self.record("kernel_persona", v.clone());
                v
            } else {
                Value::Null
            };
        // Request-byte changes reload every Claude kernel when idle; idle-timeout-only changes
        // reload only the kernels without native policy support (`idleOnly`). Node queues the
        // full reload at once but the idle-only one after a health probe, i.e. after the
        // failover reload below; the order of the side effects is kept.
        let reload_needed = idle_changed || bytes_changed;
        let idle_only = !bytes_changed;
        let mut kernel_reload = num(0.0);
        if reload_needed && !idle_only {
            let n = h.kernel_reload(r, false).await;
            self.record("kernel_reload", json!({ "idle_only": false }));
            kernel_reload = num(n);
        }
        let default_enabled = is_true(prop(prop(rv, "telemetry"), "default_enabled"));
        let disable_ne = is_true(prop(prop(rv, "telemetry"), "disable_nonessential_traffic"));
        let ne_changed = disable_ne != prev_disable_ne;
        let telemetry_sync = if interval_changed
            || default_enabled != prev_default_enabled
            || audit_changed
            || ne_changed
        {
            let change = TelemetryChange {
                default_enabled,
                prev_default_enabled,
                disable_nonessential_changed: ne_changed,
                audit_retention_changed: audit_changed,
                interval_changed,
            };
            h.telemetry_sync(r, &change).await
        } else {
            Value::Null
        };
        if truthy(prop(b, "failover")) {
            let f = r
                .get("failover")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!({}));
            h.failover(&f);
            self.record("failover", f);
        }
        if reload_needed && idle_only {
            let n = h.kernel_reload(r, true).await;
            self.record("kernel_reload", json!({ "idle_only": true }));
            kernel_reload = num(n);
        }
        let next_craggemini_preset = effective_craggemini_preset(prop(rv, "compatibility"));
        let next_craggemini_agent = normalize_craggemini_custom_agent_profile(prop(
            prop(rv, "compatibility"),
            "craggemini_custom_agent_profile",
        ));
        let next_gemini_strategy = effective_gemini_strategy(r);
        let craggemini_preset_changed = next_craggemini_preset != prev_craggemini_preset
            || next_craggemini_agent != prev_craggemini_agent;
        let gemini_strategy_inherited_changed = next_gemini_strategy != prev_gemini_strategy;
        let gemini_policy_with_mode = gemini_policy_with_effective_strategy(
            r,
            next_craggemini_preset,
            &next_craggemini_agent,
        );
        let gem = prop(b, "gemini");
        let gem_touches = truthy(gem)
            && is_objlike(gem)
            && plain_object(gem).is_some_and(|m| m.keys().any(|k| k != "waf_sanitizer"));
        let gemini_sync = if gem_touches {
            let res = h.gemini_apply(&gemini_policy_with_mode).await;
            let v = match res {
                Ok((u, t)) => {
                    json!({ "ok": true, "shards_updated": num(u), "shards_total": num(t) })
                }
                Err(code) => json!({ "ok": false, "code": code }),
            };
            self.record("gemini_apply", r["gemini"].clone());
            v
        } else {
            if craggemini_preset_changed || gemini_strategy_inherited_changed {
                h.gemini_default_prompt_mode_changed(
                    next_craggemini_preset,
                    &gemini_policy_with_mode,
                );
                if craggemini_preset_changed {
                    self.record(
                        "gemini_prompt_mode_broadcast",
                        json!({
                            "default_system_prompt_mode": next_craggemini_preset,
                            "default_custom_agent_profile": next_craggemini_agent,
                        }),
                    );
                } else {
                    self.record(
                        "gemini_strategy_broadcast",
                        json!({ "strategy": next_gemini_strategy }),
                    );
                }
            }
            Value::Null
        };
        // Materializing inherited capacity is an explicit, separately confirmed action.
        let concurrency = json!({"updated":0,"skipped":0});
        let rpm = h.tier_rpm(&r["tiers"]);
        self.record("tier_rpm", r["tiers"].clone());
        Applied {
            concurrency,
            rpm,
            session_slots,
            kernel_persona,
            kernel_reload,
            telemetry_sync,
            gemini_sync,
        }
    }
}

/// Resolve effective Gemini scheduling strategy (`gemini.pool.strategy` -> global `pool.strategy` -> `"balanced"`).
fn effective_gemini_strategy(r: &Value) -> &'static str {
    use vm2_core::routing::normalize::canonical_strategy_token;
    canonical_strategy_token(r.pointer("/gemini/pool/strategy"))
        .or_else(|| canonical_strategy_token(r.pointer("/pool/strategy")))
        .unwrap_or("balanced")
}

/// Build the `gemini-host` `apply-policy` payload with inherited `pool.strategy` resolved.
fn gemini_policy_with_effective_strategy(r: &Value, preset: &str, agent: &str) -> Value {
    let mut m = spread(r.get("gemini").filter(|v| is_objlike(Some(v))));
    let mut pool = spread(m.get("pool").filter(|v| is_objlike(Some(v))));
    set(&mut pool, "strategy", s(effective_gemini_strategy(r)));
    set(&mut m, "pool", Value::Object(pool));
    set(&mut m, "default_system_prompt_mode", s(preset));
    set(&mut m, "default_custom_agent_profile", s(agent));
    Value::Object(m)
}

fn effective_craggemini_preset(compat: Js<'_>) -> &'static str {
    normalize_craggemini_persona_preset(
        prop(compat, "craggemini_persona_preset")
            .or_else(|| prop(compat, "persona_preset"))
            .or_else(|| prop(compat, "preset")),
    )
}

/// Normalize `compatibility.craggemini_persona_preset` to `"zero"` or `"official_full"`.
pub fn normalize_craggemini_persona_preset(v: Js<'_>) -> &'static str {
    let raw = lower(trim(&to_js_string_or_empty(v))).replace('_', "-");
    if matches!(
        raw.as_str(),
        "zero" | "0" | "replace" | "zero-inject" | "0-inject" | "0inject"
    ) {
        "zero"
    } else {
        "official_full"
    }
}

/// inbound-system-policy.mjs `normalizeCragGeminiCustomAgentProfile` (non-strings fall back too).
pub fn normalize_craggemini_custom_agent_profile(v: Js<'_>) -> String {
    gateway_sanitize::gemini_waf::normalize_custom_agent_profile(
        v.and_then(Value::as_str).unwrap_or(""),
    )
}

/// routing-runtime.mjs:1147 `poolSchedulerConfig()`.
pub fn pool_scheduler_config(r: &Value) -> Value {
    let rv = Some(r);
    let mut out = spread(prop(rv, "pool").filter(|v| truthy(Some(v))));
    let table = vm2_core::routing::capacity::table(r);
    set(
        &mut out,
        "fable_max_per_account",
        table["anthropic_max"]["max_concurrency"].clone(),
    );
    set(
        &mut out,
        "default_session_slots",
        table["anthropic_pro"]["session_slots"].clone(),
    );
    set(
        &mut out,
        "default_max_per_account",
        table["anthropic_pro"]["max_concurrency"].clone(),
    );
    Value::Object(out)
}

/// native-telemetry.mjs:23 `telemetryUploadInterval(routing)`.
pub fn telemetry_upload_interval(r: &Value) -> f64 {
    match int_of(prop(prop(Some(r), "telemetry"), "upload_interval_seconds")) {
        Some(n) if n % 60.0 == 0.0 && (60.0..=86_400.0).contains(&n) => n,
        _ => 600.0,
    }
}

/// native-telemetry.mjs:17 `telemetryAuditRetentionDays(routing)`.
pub fn telemetry_audit_retention_days(r: &Value) -> f64 {
    match prop(prop(Some(r), "telemetry"), "audit_retention_days") {
        Some(Value::Number(n)) if n.as_f64().is_some_and(|x| [1.0, 7.0, 30.0].contains(&x)) => {
            n.as_f64().unwrap_or(7.0)
        }
        _ => 7.0,
    }
}

/// panel-api.mjs:2246 `presentCompatibility`.
fn present_compatibility(compat: Js<'_>) -> Value {
    let mut out = plain_object(compat).cloned().unwrap_or_default();
    let cch = not_false(out.get("cch_enabled"));
    set(&mut out, "cch_enabled", Value::Bool(cch));
    let d = lower(trim(&str_or(out.get("thinking_display"), "")));
    set(
        &mut out,
        "thinking_display",
        s(if d == "passthrough" {
            "passthrough"
        } else {
            "summarized"
        }),
    );
    let w = to_number(out.get("auto_compact_window"));
    let wv = if w.is_finite() && w.trunc() == w && (100_000.0..=1_000_000.0).contains(&w) {
        num(w)
    } else {
        Value::Null
    };
    set(&mut out, "auto_compact_window", wv);
    let p = is_true(out.get("preserve_pruned_tool_results"));
    set(&mut out, "preserve_pruned_tool_results", Value::Bool(p));
    let mib = config::normalize_prune_cache_mib(out.get("tool_result_prune_cache_mib"));
    set(&mut out, "tool_result_prune_cache_mib", mib);
    let pl = vm2_core::routing::normalize::normalize_craggemini_system_placement(
        out.get("craggemini_system_placement"),
    );
    set(&mut out, "craggemini_system_placement", s(pl));
    let ca = normalize_craggemini_custom_agent_profile(out.get("craggemini_custom_agent_profile"));
    set(&mut out, "craggemini_custom_agent_profile", s(&ca));
    set(&mut out, "count_tokens_mode", s("local"));
    Value::Object(out)
}

/// panel-api.mjs:2262 `presentInference`.
fn present_inference(inf: Js<'_>) -> Value {
    let mut out = plain_object(inf).cloned().unwrap_or_default();
    let t = config::normalize_session_idle_ttl(out.get("session_idle_ttl_seconds"));
    set(&mut out, "session_idle_ttl_seconds", num(t));
    let p = config::normalize_mode_b_builder_profile(out.get("mode_b_builder_profile"));
    set(&mut out, "mode_b_builder_profile", s(&p));
    let m = config::normalize_mode_b_max_builders(out.get("mode_b_max_builders"));
    set(&mut out, "mode_b_max_builders", m);
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[tokio::test]
    async fn capacity_defaults_survive_reload_and_reject_stale_apply() {
        let path = std::env::temp_dir().join(format!("vm2-capacity-{}.json", std::process::id()));
        let rt = RoutingRuntime::new(path.clone(), json!({}), Arc::new(NoRoutingHooks));
        let initial = rt.view().await["data"]["capacity_defaults"].clone();
        let mut custom = initial.clone();
        custom["openai_pro"]["max_concurrency"] = json!(37);
        rt.put(json!({"capacity_action":"save", "capacity_defaults":custom}))
            .await
            .unwrap();
        let rt = RoutingRuntime::load(path.clone(), Arc::new(NoRoutingHooks)).unwrap();
        assert_eq!(rt.view().await["data"]["capacity_defaults"], custom);
        let stale = rt
            .put(json!({"capacity_action":"apply", "expected_defaults":initial}))
            .await
            .unwrap_err();
        assert_eq!(stale.status, 409);
        rt.put(json!({"capacity_action":"apply", "expected_defaults":custom}))
            .await
            .unwrap();
        custom["gemini_pro"]["max_concurrency"] = json!(65);
        assert_eq!(
            rt.put(json!({"capacity_action":"save", "capacity_defaults":custom}))
                .await
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(
            rt.put(json!({"capacity_action":"reset"})).await.unwrap()["capacity_defaults"],
            initial
        );
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn rejected_put_never_refreshes_logging_or_reverts_a_queued_commit() {
        let path = std::env::temp_dir().join(format!("vm2-log-queue-{}.json", std::process::id()));
        let seed = json!({"logging":{"mode":"debug","debug_body_chars":50000}});
        std::fs::write(&path, seed.to_string()).unwrap();
        let rt = RoutingRuntime::load(path.clone(), Arc::new(NoRoutingHooks)).unwrap();
        let invalid = json!({"slot_capacity":{"enabled":1}});
        assert_eq!(rt.put(invalid.clone()).await.unwrap_err().status, 400);
        // A request_log or scheduler_reload hook can override KIN_REQUEST_LOG_MODE=off.
        assert!(rt.apply_log().is_empty());

        // Poll both PUTs into the FIFO before releasing the lock.
        let turn = rt.queue.lock().await;
        let (saved, rejected, ()) = tokio::join!(biased;
            rt.put(json!({"logging":{"debug_body_chars":null}})),
            rt.put(invalid),
            async { drop(turn) },
        );
        saved.unwrap();
        assert_eq!(rejected.unwrap_err().status, 400);
        assert_eq!(
            rt.current()["logging"].get("debug_body_chars"),
            Some(&Value::Null)
        );
        rt.put(json!({"slot_capacity":{"enabled":true}}))
            .await
            .unwrap();
        let stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            stored["logging"].get("debug_body_chars"),
            Some(&Value::Null)
        );
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn debug_body_chars_round_trips_independently_of_retention() {
        let path =
            std::env::temp_dir().join(format!("vm2-debug-chars-{}.json", std::process::id()));
        let rt = RoutingRuntime::new(
            path.clone(),
            json!({"logging":{"max_mb":128}}),
            Arc::new(NoRoutingHooks),
        );
        rt.put(json!({"logging":{"debug_body_chars":500_000}}))
            .await
            .unwrap();
        let stored = std::fs::read(&path).unwrap();
        for invalid in [json!(999), json!(500_001), json!(1234.5), json!("50000")] {
            let err = rt
                .put(json!({"logging":{"debug_body_chars":invalid}}))
                .await
                .unwrap_err();
            assert_eq!(err.status, 400);
            assert_eq!(err.body["error"]["code"], "invalid_logging_config");
            assert_eq!(std::fs::read(&path).unwrap(), stored);
        }
        let reloaded = RoutingRuntime::load(path.clone(), Arc::new(NoRoutingHooks)).unwrap();
        let logging = &reloaded.view().await["data"]["logging"];
        assert_eq!(logging["debug_body_chars"], 500_000);
        assert_eq!(logging["max_mb"].as_f64(), Some(128.0));
        reloaded
            .put(json!({"logging":{"debug_body_chars":null}}))
            .await
            .unwrap();
        assert!(reloaded.view().await["data"]["logging"]["debug_body_chars"].is_null());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn settings_capacity_and_disabled_gemini_queue_round_trip() {
        let path = std::env::temp_dir().join(format!("vm2-queue-{}.json", std::process::id()));
        let rt = RoutingRuntime::new(path.clone(), json!({}), Arc::new(NoRoutingHooks));
        let mut defaults = rt.view().await["data"]["capacity_defaults"].clone();
        defaults["anthropic_pro"]["session_slots"] = json!(5);
        defaults["gemini_starter"]["max_concurrency"] = json!(3);
        rt.put(json!({"capacity_action":"save", "capacity_defaults":defaults}))
            .await
            .unwrap();
        rt.put(json!({
            "pool": {"queue_max": 23, "fallback_wait_timeout_ms": 17000},
            "gemini": {"pool": {"max_queue": 0, "queue_timeout_ms": 6000}}
        }))
        .await
        .unwrap();
        let reloaded = RoutingRuntime::load(path.clone(), Arc::new(NoRoutingHooks)).unwrap();
        let view = reloaded.view().await;
        for (key, value) in [
            ("/capacity_defaults/anthropic_pro/session_slots", 5),
            ("/capacity_defaults/gemini_starter/max_concurrency", 3),
            ("/pool/queue_max", 23),
            ("/pool/fallback_wait_timeout_ms", 17000),
            ("/inference/session_slots", 5),
            ("/gemini/pool/max_concurrency_per_account", 3),
            ("/gemini/pool/max_queue", 0),
            ("/gemini/pool/queue_timeout_ms", 6000),
        ] {
            assert_eq!(
                view["data"].pointer(key).and_then(Value::as_f64),
                Some(f64::from(value)),
                "{key}"
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn account_cap_round_trips_and_invalid_updates_leave_routing_untouched() {
        let path =
            std::env::temp_dir().join(format!("vm2-account-cap-{}.json", std::process::id()));
        let seed = json!({"failover":{"max_accounts_per_request":3,"max_account_switches":2}});
        let rt = RoutingRuntime::new(path.clone(), seed, Arc::new(NoRoutingHooks));
        for cap in [1, 3, 4, 5, 16] {
            rt.put(json!({"failover":{"max_accounts_per_request":cap}}))
                .await
                .unwrap();
            let reloaded = RoutingRuntime::load(path.clone(), Arc::new(NoRoutingHooks)).unwrap();
            let response = reloaded.view().await;
            let failover = &response["data"]["failover"];
            assert_eq!(
                failover["max_accounts_per_request"].as_f64(),
                Some(f64::from(cap))
            );
            assert_eq!(failover["max_account_switches"].as_f64(), Some(2.0));
        }

        let stored = std::fs::read(&path).unwrap();
        for cap in [json!(0), json!(17), json!(3.5), json!("4"), json!(null)] {
            let err = rt
                .put(json!({"failover":{"max_accounts_per_request":cap}}))
                .await
                .unwrap_err();
            assert_eq!(err.status, 400);
            assert_eq!(err.body["error"]["code"], "invalid_failover_account_cap");
            assert_eq!(std::fs::read(&path).unwrap(), stored);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn vm_default_computer_os_round_trips_and_rejects_unknown_systems() {
        let path =
            std::env::temp_dir().join(format!("vm2-vm-computer-os-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let rt = RoutingRuntime::new(path.clone(), json!({}), Arc::new(NoRoutingHooks));
        assert_eq!(
            rt.view().await["data"]["vm"]["default_computer_os"],
            "macos"
        );
        for (sent, stored) in [
            ("linux", "linux"),
            ("win32", "windows"),
            ("auto", "auto"),
            ("darwin", "macos"),
        ] {
            rt.put(json!({"vm":{"default_computer_os":sent}}))
                .await
                .unwrap();
            let reloaded = RoutingRuntime::load(path.clone(), Arc::new(NoRoutingHooks)).unwrap();
            assert_eq!(
                reloaded.view().await["data"]["vm"]["default_computer_os"],
                stored
            );
        }
        let before = std::fs::read(&path).unwrap();
        for bad in [json!("freebsd"), json!(""), json!(1)] {
            let err = rt
                .put(json!({"vm":{"default_computer_os":bad}}))
                .await
                .unwrap_err();
            assert_eq!(err.status, 400);
            assert_eq!(err.body["error"]["code"], "invalid_vm_config");
            assert!(
                err.body["error"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("必须是 macos、linux、windows 或 auto"))
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        std::fs::remove_file(path).unwrap();
    }

    struct RecordingHooks {
        broadcasts: StdMutex<Vec<(String, Value)>>,
    }

    impl RoutingHooks for RecordingHooks {
        fn gemini_default_prompt_mode_changed(&self, mode: &str, gemini_policy: &Value) {
            self.broadcasts
                .lock()
                .unwrap()
                .push((mode.to_owned(), gemini_policy.clone()));
        }
    }

    #[tokio::test]
    async fn global_zero_links_craggemini_and_broadcasts_default_prompt_mode() {
        let dir = std::env::temp_dir().join(format!(
            "vm2-panel-routing-zero-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("routing.json");
        let hooks = Arc::new(RecordingHooks {
            broadcasts: StdMutex::new(Vec::new()),
        });
        let seed = json!({
            "compatibility": {
                "persona_preset": "official_full",
                "craggemini_persona_preset": "official_full"
            },
            "gemini": {}
        });
        let rt = RoutingRuntime::new(path, seed, hooks.clone());

        // 1. Transitioning global persona_preset -> zero automatically sets craggemini_persona_preset = zero
        //    and triggers background broadcast with default_system_prompt_mode = "zero".
        rt.persist_patch(&json!({
            "compatibility": {
                "persona_preset": "zero"
            }
        }))
        .await
        .unwrap();
        assert_eq!(
            rt.current()["compatibility"]["craggemini_persona_preset"],
            json!("zero")
        );
        {
            let b = hooks.broadcasts.lock().unwrap();
            assert_eq!(b.len(), 1);
            assert_eq!(b[0].0, "zero");
            assert_eq!(b[0].1["default_system_prompt_mode"], json!("zero"));
        }

        // 2. Switching Google tab explicitly back to official_full is preserved and broadcasts "official_full".
        rt.persist_patch(&json!({
            "compatibility": {
                "persona_preset": "zero",
                "craggemini_persona_preset": "official_full"
            }
        }))
        .await
        .unwrap();
        assert_eq!(
            rt.current()["compatibility"]["craggemini_persona_preset"],
            json!("official_full")
        );
        {
            let b = hooks.broadcasts.lock().unwrap();
            assert_eq!(b.len(), 2);
            assert_eq!(b[1].0, "official_full");
            assert_eq!(b[1].1["default_system_prompt_mode"], json!("official_full"));
        }

        // 3. Subsequent save while persona_preset stays "zero" does NOT overwrite Google's official_full.
        rt.persist_patch(&json!({
            "compatibility": {
                "persona_preset": "zero",
                "cache_ttl": "1h"
            }
        }))
        .await
        .unwrap();
        assert_eq!(
            rt.current()["compatibility"]["craggemini_persona_preset"],
            json!("official_full")
        );
        assert_eq!(hooks.broadcasts.lock().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn google_mask_patch_is_independent_and_does_not_broadcast() {
        assert_eq!(
            effective_craggemini_preset(Some(&json!({"persona_preset":"zero"}))),
            "zero"
        );
        assert_eq!(
            effective_craggemini_preset(Some(
                &json!({"persona_preset":"zero","craggemini_persona_preset":"official_full"})
            )),
            "official_full"
        );
        let dir =
            std::env::temp_dir().join(format!("vm2-panel-google-mask-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hooks = Arc::new(RecordingHooks {
            broadcasts: StdMutex::new(Vec::new()),
        });
        let seed = json!({"compatibility":{"usage_passthrough_presets":{"zero":true}},"gemini":{}});
        let rt = RoutingRuntime::new(dir.join("routing.json"), seed, hooks.clone());
        let field = "craggemini_usage_passthrough_presets";
        for bad in [
            json!(null),
            json!([]),
            json!({"official":true}),
            json!({"zero":null}),
            json!({"official_full":"true"}),
        ] {
            let patch = json!({"compatibility":{(field): bad}});
            assert_eq!(
                rt.put(patch.clone()).await.unwrap_err().status,
                400,
                "{bad}"
            );
            assert!(rt.persist_patch(&patch).await.is_err(), "{bad}");
        }
        for (preset, enabled) in [("official_full", true), ("zero", false)] {
            let saved = rt
                .put(json!({"compatibility":{(field):{(preset):enabled}}}))
                .await
                .unwrap();
            assert_eq!(saved["compatibility"][field][preset], enabled);
            assert!(saved["kernel_persona"].is_null());
        }
        let doc = rt.view().await;
        let compat = &doc["data"]["compatibility"];
        assert_eq!(compat[field], json!({"official_full":true,"zero":false}));
        assert_eq!(compat["usage_passthrough_presets"], json!({"zero":true}));
        assert!(hooks.broadcasts.lock().unwrap().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn craggemini_custom_agent_profile_validates_normalizes_presents_and_broadcasts() {
        let dir = std::env::temp_dir().join(format!(
            "vm2-panel-routing-agent-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hooks = Arc::new(RecordingHooks {
            broadcasts: StdMutex::new(Vec::new()),
        });
        let seed = json!({
            "compatibility": { "craggemini_persona_preset": "zero" },
            "gemini": {}
        });
        let rt = RoutingRuntime::new(dir.join("routing.json"), seed, hooks.clone());

        // Unset name presents as the backward-compatible default.
        assert_eq!(
            present_compatibility(Some(&json!({})))["craggemini_custom_agent_profile"],
            json!("coding-agent")
        );

        // Name-only change is persisted and broadcast to the Gemini host for rolling prewarm.
        rt.persist_patch(&json!({
            "compatibility": { "craggemini_custom_agent_profile": " team-helper " }
        }))
        .await
        .unwrap();
        assert_eq!(
            rt.current()["compatibility"]["craggemini_custom_agent_profile"],
            json!("team-helper")
        );
        {
            let b = hooks.broadcasts.lock().unwrap();
            assert_eq!(b.len(), 1);
            assert_eq!(b[0].1["default_system_prompt_mode"], json!("zero"));
            assert_eq!(b[0].1["default_custom_agent_profile"], json!("team-helper"));
        }

        // Unrelated save does not re-broadcast; blank restores the default and broadcasts it.
        rt.persist_patch(&json!({ "compatibility": { "cache_ttl": "1h" } }))
            .await
            .unwrap();
        assert_eq!(hooks.broadcasts.lock().unwrap().len(), 1);
        rt.persist_patch(&json!({
            "compatibility": { "craggemini_custom_agent_profile": "" }
        }))
        .await
        .unwrap();
        assert_eq!(
            rt.current()["compatibility"]["craggemini_custom_agent_profile"],
            json!("coding-agent")
        );
        {
            let b = hooks.broadcasts.lock().unwrap();
            assert_eq!(b.len(), 2);
            assert_eq!(
                b[1].1["default_custom_agent_profile"],
                json!("coding-agent")
            );
        }

        // Save path rejects each invalid rule with 400 and leaves the stored name untouched.
        for bad in ["My-Helper", "general", "coordinator-2", "claude-helper"] {
            let err = rt
                .persist(&json!({
                    "compatibility": { "craggemini_custom_agent_profile": bad }
                }))
                .await
                .unwrap_err();
            assert_eq!(err.code, "invalid_persona_template", "{bad}");
            assert!(
                err.message.contains("craggemini_custom_agent_profile"),
                "{bad}"
            );
        }
        assert!(
            rt.persist_patch(&json!({
                "compatibility": { "craggemini_custom_agent_profile": 7 }
            }))
            .await
            .is_err()
        );
        assert_eq!(
            rt.current()["compatibility"]["craggemini_custom_agent_profile"],
            json!("coding-agent")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn count_tokens_mode_accepts_legacy_values_and_normalizes_to_local() {
        let dir = std::env::temp_dir().join(format!("vm2-ct-mode-norm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("routing.json");
        let seed = json!({
            "compatibility": {
                "count_tokens": true,
                "count_tokens_mode": "calibrated"
            }
        });
        let rt = RoutingRuntime::new(path.clone(), seed, Arc::new(NoRoutingHooks));

        // GET view always presents count_tokens_mode as "local" even when seed had "calibrated".
        let initial = rt.view().await;
        assert_eq!(
            initial["data"]["compatibility"]["count_tokens_mode"],
            json!("local")
        );

        // Legacy values ("calibrated", "passthrough", unknown string) never block saves and persist as "local".
        for legacy in ["calibrated", "passthrough", "local", "legacy_upstream"] {
            let _res = rt
                .put(json!({
                    "compatibility": {
                        "count_tokens_mode": legacy,
                        "cache_ttl": "1h"
                    }
                }))
                .await
                .expect("legacy count_tokens_mode must not block routing save");
            assert_eq!(
                rt.current()["compatibility"]["count_tokens_mode"],
                json!("local")
            );
            let view = rt.view().await;
            assert_eq!(
                view["data"]["compatibility"]["count_tokens_mode"],
                json!("local")
            );
        }

        // Persisted routing.json on disk is normalized to "local".
        let saved_disk: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            saved_disk["compatibility"]["count_tokens_mode"],
            json!("local")
        );

        // Non-string count_tokens_mode is rejected cleanly.
        let bad = rt
            .put(json!({ "compatibility": { "count_tokens_mode": 123 } }))
            .await;
        assert!(bad.is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn foreign_session_policy_roundtrips_and_rejects_invalid_values() {
        let dir = std::env::temp_dir().join(format!("vm2-foreign-session-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("routing.json");
        let rt = RoutingRuntime::new(path.clone(), json!({}), Arc::new(NoRoutingHooks));
        for mode in ["observe", "enforce", "off"] {
            rt.put(
                json!({"pool":{"reject_foreign_session":mode,"foreign_session_retention_days":30}}),
            )
            .await
            .unwrap();
            rt.put(json!({"pool":{"queue_max": 20}})).await.unwrap();
            let view = rt.view().await;
            assert_eq!(view["data"]["pool"]["reject_foreign_session"], mode);
            assert_eq!(view["data"]["pool"]["foreign_session_retention_days"], 30);
        }
        for pool in [
            json!({"reject_foreign_session": "typo"}),
            json!({"foreign_session_retention_days":1}),
        ] {
            assert_eq!(rt.put(json!({"pool":pool})).await.unwrap_err().status, 400);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn global_pool_and_gemini_strategy_validation_override_and_reset_to_null() {
        let dir = std::env::temp_dir().join(format!("vm2-pool-strat-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("routing.json");
        let rt = RoutingRuntime::new(path.clone(), json!({}), Arc::new(NoRoutingHooks));

        // Initial defaults: global pool.strategy is "balanced", gemini.pool.strategy is null (inherit).
        let init_view = rt.view().await;
        assert_eq!(init_view["data"]["pool"]["strategy"], json!("balanced"));
        assert_eq!(init_view["data"]["gemini"]["pool"]["strategy"], Value::Null);

        // Reject malformed routing.pool and unknown routing.pool.strategy with 400 invalid_pool.
        for bad_body in [
            json!({ "pool": "not-an-object" }),
            json!({ "pool": null }),
            json!({ "pool": { "strategy": "turbo" } }),
            json!({ "pool": { "strategy": "inherit" } }),
            json!({ "pool": { "strategy": 42 } }),
            json!({ "pool": { "strategy": "   " } }),
        ] {
            let err = rt.put(bad_body.clone()).await.unwrap_err();
            assert_eq!(err.status, 400, "body={bad_body}");
            assert_eq!(err.body["error"]["code"], "invalid_pool", "body={bad_body}");
        }
        assert_eq!(rt.current().get("pool"), None);

        // Accept valid global strategies (including case-insensitive + aliases + null/empty reset).
        for (sent, expected) in [
            (json!("CACHE_FIRST"), json!("cache_first")),
            (json!("fill"), json!("fill")),
            (json!("round_robin"), json!("balanced")),
            (json!("least_inflight_swrr"), json!("balanced")),
            (json!(null), json!("balanced")),
            (json!(""), json!("balanced")),
        ] {
            let res = rt
                .put(json!({ "pool": { "strategy": sent } }))
                .await
                .expect("valid pool.strategy must save");
            assert_eq!(res["pool"]["strategy"], expected, "sent={sent}");
            assert_eq!(rt.current()["pool"]["strategy"], expected, "sent={sent}");
        }

        // Reject invalid gemini.pool.strategy with 400 invalid_gemini_pool without clobbering disk.
        rt.put(json!({ "gemini": { "pool": { "strategy": "FILL" } } }))
            .await
            .expect("gemini FILL must succeed");
        assert_eq!(rt.current()["gemini"]["pool"]["strategy"], json!("fill"));
        let before = std::fs::read(&path).unwrap();
        for bad_gem in [json!("bogus"), json!("inherit"), json!(123), json!("   ")] {
            let err = rt
                .put(json!({ "gemini": { "pool": { "strategy": bad_gem } } }))
                .await
                .unwrap_err();
            assert_eq!(err.status, 400, "bad_gem={bad_gem}");
            assert_eq!(
                err.body["error"]["code"], "invalid_gemini_pool",
                "bad_gem={bad_gem}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }

        // Clear gemini.pool.strategy back to null (inherit global).
        let cleared = rt
            .put(json!({ "gemini": { "pool": { "strategy": null } } }))
            .await
            .expect("clearing gemini.pool.strategy to null must succeed");
        assert_eq!(cleared["gemini"]["pool"]["strategy"], Value::Null);
        assert_eq!(rt.current()["gemini"]["pool"]["strategy"], Value::Null);
        let view_after = rt.view().await;
        assert_eq!(
            view_after["data"]["gemini"]["pool"]["strategy"],
            Value::Null
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct GeminiPolicyCaptureHooks {
        applies: StdMutex<Vec<Value>>,
        broadcasts: StdMutex<Vec<Value>>,
    }

    #[async_trait::async_trait]
    impl RoutingHooks for GeminiPolicyCaptureHooks {
        async fn gemini_apply(&self, policy: &Value) -> Result<(f64, f64), String> {
            self.applies.lock().unwrap().push(policy.clone());
            Ok((1.0, 1.0))
        }

        fn gemini_default_prompt_mode_changed(&self, _mode: &str, gemini_policy: &Value) {
            self.broadcasts.lock().unwrap().push(gemini_policy.clone());
        }
    }

    #[tokio::test]
    async fn gemini_apply_and_global_inherit_resolve_effective_strategy_without_null() {
        let dir = std::env::temp_dir().join(format!(
            "vm2-panel-gemini-apply-strat-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("routing.json");
        let hooks = Arc::new(GeminiPolicyCaptureHooks {
            applies: StdMutex::new(Vec::new()),
            broadcasts: StdMutex::new(Vec::new()),
        });
        let rt = RoutingRuntime::new(
            path,
            json!({
                "pool": { "strategy": "balanced" },
                "gemini": { "pool": { "strategy": null } }
            }),
            hooks.clone(),
        );

        // 1. Explicit Gemini override sends "fill".
        rt.put(json!({ "gemini": { "pool": { "strategy": "fill" } } }))
            .await
            .unwrap();
        assert_eq!(
            hooks.applies.lock().unwrap().last().unwrap()["pool"]["strategy"],
            json!("fill")
        );

        // 2. Reverting gemini.pool.strategy to null resolves global "balanced" (never null) for gemini-host.
        rt.put(json!({ "gemini": { "pool": { "strategy": null } } }))
            .await
            .unwrap();
        assert_eq!(rt.current()["gemini"]["pool"]["strategy"], Value::Null);
        assert_eq!(
            hooks.applies.lock().unwrap().last().unwrap()["pool"]["strategy"],
            json!("balanced")
        );

        // 3. Updating global pool.strategy while gemini.pool.strategy is null broadcasts "cache_first".
        rt.put(json!({ "pool": { "strategy": "cache_first" } }))
            .await
            .unwrap();
        assert_eq!(
            hooks.broadcasts.lock().unwrap().last().unwrap()["pool"]["strategy"],
            json!("cache_first")
        );

        // 4. Reverting gemini.pool.strategy to null while global is "cache_first" resolves "cache_first".
        rt.put(json!({ "gemini": { "pool": { "strategy": "balanced" } } }))
            .await
            .unwrap();
        rt.put(json!({ "gemini": { "pool": { "strategy": null } } }))
            .await
            .unwrap();
        assert_eq!(
            hooks.applies.lock().unwrap().last().unwrap()["pool"]["strategy"],
            json!("cache_first")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
