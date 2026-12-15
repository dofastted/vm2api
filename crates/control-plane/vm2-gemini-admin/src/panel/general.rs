//! Panel-wide endpoints (routes.mjs:4002-4096, :4441-4453): WAF / tool-description previews,
//! daemon status and actions, payload redemption.

use super::GeminiPanel;
use crate::answer::{PanelAnswer, fail, ok};
use crate::error::{FAILURE_MESSAGE, PanelError};
use crate::gemini_host::host_tables::host_error;
use crate::jsv::empty;
use crate::request::PanelRequest;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;
use vm2_catalog::gemini_policy::js;

/// `RELEASE_CODE`.
static RELEASE_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^CGG1-[A-Za-z0-9_-]{43}$").expect("release code regex"));
static KERNEL_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9.-]{1,64}$").expect("kernel version regex"));

fn is_plain_object(v: &Value) -> bool {
    matches!(v, Value::Object(_))
}

/// `{...value}` of a JS value: objects keep their keys, arrays spread their indices, strings
/// their characters; anything else adds nothing.
pub(crate) fn spread_into(out: &mut Map<String, Value>, value: &Value) {
    match value {
        Value::Object(m) => {
            for (k, v) in js::ordered_entries(m) {
                out.insert(k.clone(), v.clone());
            }
        }
        Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                out.insert(i.to_string(), v.clone());
            }
        }
        _ => {}
    }
}

/// `err?.code || fallback`, `err?.message || fallback`.
fn thrown(err: (Option<String>, Option<String>), code: &str, message: &str) -> PanelAnswer {
    let c = err
        .0
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| code.to_owned());
    let m = err
        .1
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| message.to_owned());
    fail(400, &c, &m)
}

impl GeminiPanel {
    /// The panel-wide routes; `Ok(None)` = not one of them.
    pub(super) async fn general(
        self: &std::sync::Arc<Self>,
        req: &PanelRequest,
    ) -> Result<Option<PanelAnswer>, PanelError> {
        let path = req.path.as_str();
        let method = req.method.as_str();
        if method == "POST" && path == "/api/panel/gemini/waf-sanitizer/preview" {
            let body = req.read_body(512 * 1024)?;
            if !is_plain_object(&body) {
                return Ok(Some(fail(400, "invalid_request", "请求体必须是 JSON 对象")));
            }
            let Some(previews) = self.deps.previews.as_ref() else {
                return Ok(None);
            };
            let routing = (self.deps.routing)();
            let routing = if js::truthy(&routing) {
                routing
            } else {
                Value::Object(Map::new())
            };
            return Ok(Some(match previews.waf_preview(&body, &routing) {
                Ok(preview) => ok(preview),
                Err(e) => thrown(e, "invalid_gemini_waf_sanitizer", "预览参数无效"),
            }));
        }
        if method == "POST" && path == "/api/panel/gemini/tool-description-rules/preview" {
            let body = req.read_body(512 * 1024)?;
            if !is_plain_object(&body) {
                return Ok(Some(fail(400, "invalid_request", "请求体必须是 JSON 对象")));
            }
            if let Some(platform) = body.get("platform")
                && js::ascii_lower(js::trim(&js::to_js_string(platform))) != "gemini"
            {
                return Ok(Some(fail(
                    400,
                    "invalid_gemini_tool_description_rules",
                    "工具描述替换规则仅适用于 Gemini 环境",
                )));
            }
            let Some(previews) = self.deps.previews.as_ref() else {
                return Ok(None);
            };
            let routing_config;
            let effective = if let Some(config) = body.get("config") {
                if let Err(e) = previews.validate_tool_rules(config) {
                    return Ok(Some(thrown(
                        e,
                        "invalid_gemini_tool_description_rules",
                        "预览参数无效",
                    )));
                }
                Some(config)
            } else {
                routing_config = (self.deps.routing)();
                js::prop(
                    js::prop(Some(&routing_config), "gemini"),
                    "tool_description_rules",
                )
            };
            let env_id = body.get("environment_id").and_then(Value::as_str);
            return Ok(Some(
                match previews.tool_rules_preview(body.get("tools"), effective, env_id) {
                    Ok(preview) => ok(preview),
                    Err(e) => thrown(e, "invalid_gemini_tool_description_rules", "预览参数无效"),
                },
            ));
        }
        if path == "/api/panel/gemini/config" {
            let prefs = &self.deps.prefs;
            if method == "GET" {
                let config = prefs.get_config();
                return Ok(Some(crate::answer::ok_spread(
                    config.as_object().unwrap_or(&Map::new()),
                    config.clone(),
                )));
            }
            if method == "PATCH" || method == "PUT" {
                let body = req.read_body(4096)?;
                let Some(telemetry) = body
                    .get("telemetry_enabled")
                    .and_then(Value::as_bool)
                    .filter(|_| body.is_object())
                else {
                    return Ok(Some(fail(
                        400,
                        "invalid_request",
                        "telemetry_enabled 必须为布尔值",
                    )));
                };
                let saved = prefs.patch_config(Some(telemetry));
                if let Ok(listed) = self.deps.host.call("list", empty()).await {
                    let updates: Vec<Value> = listed
                        .get("environments")
                        .and_then(Value::as_array)
                        .map(|envs| {
                            envs.iter()
                                .filter_map(|env| env.get("id").and_then(Value::as_str))
                                .filter(|id| crate::panel::valid_id(id))
                                .filter(|id| prefs.get(id)["telemetry_enabled"].is_null())
                                .map(|id| {
                                    crate::answer::obj([
                                        ("id", Value::from(id)),
                                        ("telemetry_enabled", Value::Bool(telemetry)),
                                        ("telemetry_mode", Value::from("inherit")),
                                    ])
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    if !updates.is_empty() {
                        let payload = crate::answer::obj([("updates", Value::Array(updates))]);
                        let _ = self.deps.host.call("telemetry-set", payload).await;
                    }
                }
                self.deps.scheduler.invalidate_catalog_cache();
                return Ok(Some(crate::answer::ok_spread(
                    saved.as_object().unwrap_or(&Map::new()),
                    saved.clone(),
                )));
            }
            return Ok(Some(crate::answer::fail_code(404, "not_found")));
        }
        if method == "POST" && path == "/api/panel/gemini/environments" {
            return self.create_environment(req).await.map(Some);
        }
        if path == "/api/panel/gemini/usage-probe" {
            return self.usage_probe_route(req).await.map(Some);
        }
        if method == "GET" && path == "/api/panel/gemini/daemon-status" {
            return Ok(Some(
                match self.deps.host.call("daemon-status", empty()).await {
                    Ok(data) => {
                        let mut m = Map::new();
                        m.insert("available".into(), Value::Bool(true));
                        if js::truthy(&data) {
                            spread_into(&mut m, &data);
                        }
                        ok(Value::Object(m))
                    }
                    Err(error) => {
                        let code = error.host_code();
                        let mut m = Map::new();
                        m.insert("available".into(), Value::Bool(false));
                        m.insert("host_error".into(), Value::from(code));
                        m.insert(
                            "host_message".into(),
                            Value::from(host_error(code).map_or(FAILURE_MESSAGE, |(_, m)| m)),
                        );
                        m.insert("shards".into(), Value::Array(Vec::new()));
                        ok(Value::Object(m))
                    }
                },
            ));
        }
        if method == "POST" && path == "/api/panel/gemini/daemon-action" {
            let body = req.read_body(4096)?;
            let action = body
                .get("action")
                .and_then(Value::as_str)
                .map(js::trim)
                .unwrap_or("");
            if !matches!(action, "restart_shard" | "rebalance" | "account_lifecycle") {
                return Ok(Some(fail(
                    400,
                    "invalid_request",
                    "不支持的守护进程管理操作",
                )));
            }
            let data = self.deps.host.call("daemon-action", body).await?;
            return Ok(Some(ok(data)));
        }
        if method == "POST" && path == "/api/panel/gemini/payload/redeem" {
            let body = req.read_body(1024)?;
            let code = body
                .get("redemption_code")
                .and_then(Value::as_str)
                .map(js::trim)
                .unwrap_or("");
            if !RELEASE_CODE.is_match(code) {
                return Ok(Some(crate::error::host_fail("gemini_release_code_invalid")));
            }
            let mut payload = Map::new();
            payload.insert("redemption_code".into(), Value::from(code));
            let result = self
                .deps
                .host
                .call("redeem", Value::Object(payload))
                .await?;
            let Some(version) = result
                .get("kernel_version")
                .and_then(Value::as_str)
                .filter(|v| KERNEL_VERSION.is_match(v))
            else {
                return Err(PanelError::protocol());
            };
            self.deps.scheduler.invalidate_catalog_cache();
            let mut m = Map::new();
            m.insert("kernel_version".into(), Value::from(version));
            return Ok(Some(ok(Value::Object(m))));
        }
        Ok(None)
    }
}

impl GeminiPanel {
    /// `GET|POST /api/panel/gemini/usage-probe` (routes.mjs:4097-4150).
    async fn usage_probe_route(
        self: &std::sync::Arc<Self>,
        req: &PanelRequest,
    ) -> Result<PanelAnswer, PanelError> {
        let monitor = self.monitor();
        if req.method == "GET" {
            let mut m = monitor.status();
            let routing = (self.deps.routing)();
            let raw = match routing.get("gemini") {
                Some(g) if js::truthy(g) => g.clone(),
                _ => routing.clone(),
            };
            let normalized = vm2_core::routing::normalize::normalize_gemini_routing(Some(&raw));
            let pool = &normalized["pool"];
            let mut policy = Map::new();
            for k in [
                "usage_probe_interval_secs",
                "usage_probe_concurrency",
                "usage_probe_timeout_ms",
                "usage_probe_account_ids",
            ] {
                policy.insert(k.into(), pool.get(k).cloned().unwrap_or(Value::Null));
            }
            m.insert("policy".into(), Value::Object(policy));
            return Ok(ok(Value::Object(m)));
        }
        if req.method == "POST" {
            let body = req.read_body(16 * 1024).unwrap_or_else(|_| empty());
            let body = if js::truthy(&body) { body } else { empty() };
            if !body.is_object() {
                return Ok(fail(400, "invalid_request", "请求体必须是 JSON 对象"));
            }
            if let Some(id_v) = body.get("id") {
                let target = id_v.as_str().map(js::trim).unwrap_or("");
                if !crate::panel::valid_id(target) {
                    return Ok(fail(400, "invalid_request", "Gemini 环境 ID 无效"));
                }
                return self.manual_usage_probe(target).await;
            }
            let mut account_ids: Option<Vec<String>> = None;
            if let Some(raw) = body.get("account_ids") {
                let Some(list) = raw.as_array().filter(|l| l.len() <= 512) else {
                    return Ok(fail(
                        400,
                        "invalid_request",
                        "account_ids 必须是长度不超过 512 的账号 ID 数组",
                    ));
                };
                let mut ids = Vec::new();
                for item in list {
                    let t = item.as_str().map(js::trim).unwrap_or("");
                    if !crate::panel::valid_id(t) {
                        return Ok(fail(
                            400,
                            "invalid_request",
                            "account_ids 包含无效的 Gemini 环境 ID",
                        ));
                    }
                    if !ids.iter().any(|x: &String| x == t) {
                        ids.push(t.to_owned());
                    }
                }
                account_ids = Some(ids);
            }
            let summary = monitor.run_now("manual_batch", true, account_ids).await;
            return Ok(ok(summary));
        }
        Ok(crate::answer::fail_code(405, "method_not_allowed"))
    }

    /// `probeAccount(id, { force: true, reason: 'manual' })` + `respondUsageProbeFailure` /
    /// `formatUsageProbeSuccess` (routes.mjs:3891-3945).
    pub(crate) async fn manual_usage_probe(
        self: &std::sync::Arc<Self>,
        id: &str,
    ) -> Result<PanelAnswer, PanelError> {
        let outcome = self.monitor().probe_account(id, true, "manual", None).await;
        if !outcome.get("ok").is_some_and(js::truthy) {
            return Ok(crate::error::usage_probe_failure(
                outcome.get("error").and_then(Value::as_str),
                outcome.get("stage").and_then(Value::as_str),
            ));
        }
        let data = outcome.get("data");
        let mut raw_env = data
            .and_then(|d| d.get("environment"))
            .filter(|e| js::truthy(e) && matches!(e, Value::Object(_) | Value::Array(_)))
            .cloned();
        if raw_env.is_none() {
            raw_env = self
                .deps
                .host
                .call("get", crate::answer::obj([("id", Value::from(id))]))
                .await
                .ok();
        }
        let env_view = match raw_env.filter(js::truthy) {
            Some(e) => self.to_env_view(&e, super::envs::ToEnvOpts::default())?,
            None => Value::Null,
        };
        let source = data
            .and_then(|d| d.get("source"))
            .filter(|v| js::truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::from("agy_usage"));
        let probe = data
            .and_then(|d| d.get("probe"))
            .filter(|p| js::truthy(p) && matches!(p, Value::Object(_) | Value::Array(_)));
        let mut summary = Map::new();
        summary.insert("ok".into(), Value::Bool(true));
        summary.insert("id".into(), Value::from(id));
        summary.insert("source".into(), source.clone());
        summary.insert(
            "duration_ms".into(),
            crate::jsv::number(crate::jsv::num_or0(outcome.get("duration_ms"))),
        );
        for k in ["checked_at", "usage_probed_at"] {
            if let Some(t) = crate::view::text(probe.and_then(|p| p.get(k)), 128) {
                summary.insert(k.into(), Value::from(t));
            }
        }
        if let Some(q @ Value::Array(_)) = probe.and_then(|p| p.get("quota_groups")) {
            summary.insert("quota_groups".into(), q.clone());
        }
        let mut payload = Map::new();
        payload.insert("ok".into(), Value::Bool(true));
        payload.insert("id".into(), Value::from(id));
        payload.insert("source".into(), source);
        payload.insert("environment".into(), env_view);
        payload.insert("probe".into(), Value::Object(summary));
        let payload = Value::Object(payload);
        let mut body = payload.as_object().cloned().unwrap_or_default();
        body.insert("data".into(), payload);
        Ok(PanelAnswer::json(200, Value::Object(body)))
    }
}
