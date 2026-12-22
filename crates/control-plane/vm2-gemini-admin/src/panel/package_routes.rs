//! `GET /environments/:id/package` (routes.mjs:6570-6625, export) and `POST
//! /api/panel/gemini/package` (:4455-4851, import of a `vm2api-vm-package` Gemini package).

use super::GeminiPanel;
use super::envs::ToEnvOpts;
use super::proxy::normalize_explicit_geo;
use crate::answer::{PanelAnswer, fail, fail_code, obj, ok};
use crate::envview::{ProxyForOpts, is_allowed_proxy_host, parse_concurrency, proxy_for};
use crate::error::PanelError;
use crate::inventory::normalize_owner_id;
use crate::jsv::{to_js_string, trim, truthy};
use crate::oauth_import as oi;
use crate::package::{self as pkg, GeminiPackageInput};
use crate::prefs::{
    normalize_subscription_account_key, parse_subscription_expires_at, parse_telemetry_enabled,
    resolve_effective_telemetry,
};
use crate::request::PanelRequest;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::{Arc, LazyLock};

static API_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{20,256}$").expect("re"));

fn telemetry_mode(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "inherit",
    }
}

fn id_payload(id: &str) -> Value {
    obj([("id", Value::from(id))])
}

impl GeminiPanel {
    /// `GET /environments/:id/package`.
    pub(super) async fn export_package(&self, id: &str) -> Result<PanelAnswer, PanelError> {
        let host_env = self.deps.host.call("get", id_payload(id)).await?;
        let exported = match self
            .deps
            .host
            .call(
                "credential-json",
                obj([
                    ("id", Value::from(id)),
                    ("include_api_key", Value::Bool(true)),
                    ("include_system_files", Value::Bool(true)),
                    ("allow_missing_credential", Value::Bool(true)),
                ]),
            )
            .await
        {
            Ok(v) => Some(v),
            Err(e) if e.code() == "gemini_credential_not_found" => None,
            Err(e) => return Err(e),
        };
        let computer_profile = self
            .deps
            .identity
            .as_ref()
            .and_then(|i| i.read_profile(id))
            .filter(truthy)
            .or_else(|| {
                host_env
                    .get("computer_profile")
                    .filter(|p| truthy(p))
                    .cloned()
            });
        let system_files = exported
            .as_ref()
            .and_then(|e| e.get("system_files"))
            .filter(|s| matches!(s, Value::Object(_) | Value::Array(_)))
            .cloned()
            .or_else(|| self.deps.computers.collect_system_files(id));
        let identity_json = self.deps.computers.identity_json(id);
        let pool = self.deps.proxy_pool.as_deref();
        let proxy_id = host_env
            .get("proxy_id")
            .filter(|v| truthy(v))
            .map(to_js_string);
        let proxy = match (&proxy_id, pool) {
            (Some(pid), Some(p)) => p.with_auth(pid),
            _ => None,
        };
        let proxy_label = match (&proxy_id, pool) {
            (Some(pid), Some(p)) => match p.label_of(pid) {
                Some(l) => l,
                None => proxy
                    .as_ref()
                    .and_then(|p| p.get("label"))
                    .filter(|v| truthy(v))
                    .map(to_js_string),
            },
            _ => None,
        };
        let pref = self.deps.prefs.get(id);
        let exported_v = exported.clone().unwrap_or(Value::Null);
        let is_api_key = host_env.get("auth_method").and_then(Value::as_str) == Some("api_key")
            || exported_v.get("auth_method").and_then(Value::as_str) == Some("api_key");
        let api_key = if is_api_key {
            exported_v
                .get("api_key")
                .filter(|v| truthy(v))
                .or_else(|| {
                    exported_v
                        .get("credential")
                        .and_then(|c| c.get("api_key"))
                        .filter(|v| truthy(v))
                })
                .cloned()
        } else {
            None
        };
        let oauth_cred = if is_api_key {
            None
        } else {
            exported_v
                .get("credential")
                .filter(|c| truthy(c) && (c.is_object() || c.is_array()))
                .cloned()
        };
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
        let mut env = match &host_env {
            Value::Object(m) => m.clone(),
            _ => Map::new(),
        };
        env.insert("slot_code".into(), slot_code);
        let env = Value::Object(env);
        let format = exported_v.get("format").filter(|v| truthy(v)).cloned();
        let doc = pkg::build_gemini_package(&GeminiPackageInput {
            env: &env,
            prefs: &pref,
            proxy: proxy.as_ref(),
            proxy_label,
            credential: oauth_cred.as_ref(),
            credential_format: format.as_ref(),
            api_key: api_key.as_ref(),
            computer_profile: computer_profile.as_ref(),
            system_files: system_files.as_ref(),
            identity_json: identity_json.as_ref(),
            now_ms: self.now(),
        });
        Ok(ok(doc))
    }

    /// `POST /api/panel/gemini/package`.
    pub(super) async fn import_package(
        self: &Arc<Self>,
        req: &PanelRequest,
    ) -> Result<PanelAnswer, PanelError> {
        if req.identity.role != "admin" {
            return Ok(fail(
                403,
                "forbidden",
                "只有管理员可以导入 Gemini 完整环境包",
            ));
        }
        let raw_body = match req.read_body(2 * 1024 * 1024) {
            Ok(v) => v,
            Err(e) if e.status() == Some(413) => {
                return Ok(fail(413, e.code(), "JSON 包超过 2 MiB 上限"));
            }
            Err(_) => Value::Null,
        };
        let (doc, options) = pkg::unwrap_package_envelope(&raw_body);
        let opts = Value::Object(options.clone());
        let mut proxy_id = options
            .get("proxy_id")
            .and_then(Value::as_str)
            .map(|s| trim(s).to_owned())
            .unwrap_or_default();
        let want_explicit_auto =
            proxy_id.is_empty() && options.get("auto_allocate_proxy") == Some(&Value::Bool(true));
        let spec = match pkg::parse_gemini_package(&doc, !proxy_id.is_empty() || want_explicit_auto)
        {
            Ok(Some(s)) => s,
            Ok(None) => {
                return Ok(fail(
                    409,
                    "credential_kind_mismatch",
                    "该 JSON 包不是 Gemini 环境包",
                ));
            }
            Err(e) => {
                let status = if e.code == "credential_kind_mismatch" {
                    409
                } else {
                    400
                };
                return Ok(fail(status, e.code, &e.message));
            }
        };
        let raw_owner = if options.contains_key("user_id") {
            options.get("user_id")
        } else {
            options.get("owner_user_id")
        };
        let owner = match raw_owner {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.is_empty() => None,
            Some(v) => normalize_owner_id(Some(&super::actions::owner_string(v))),
        };
        let raw_given = !matches!(raw_owner, None | Some(Value::Null))
            && raw_owner.and_then(Value::as_str) != Some("");
        if raw_given && owner.is_none() {
            return Ok(fail(400, "invalid_request", "无效的租户用户 ID"));
        }
        if let (Some(o), Some(users)) = (&owner, self.deps.panel_users.as_ref())
            && !self.allow_external_owner_ids()
            && !users.exists(o)
        {
            return Ok(fail(404, "user_not_found", "user not found"));
        }
        if self.deps.supplier_tags.is_some()
            && let Err(e) = crate::supplier::parse_tag_input(
                &opts,
                owner.as_deref(),
                self.afo_default_source(),
                self.now(),
            )
        {
            return Ok(fail(e.status, e.code, e.message));
        }
        let mut telemetry = spec.vm.get("telemetry_enabled").and_then(Value::as_bool);
        if options.contains_key("telemetry_enabled") {
            match parse_telemetry_enabled(options.get("telemetry_enabled")) {
                Ok(v) => telemetry = v,
                Err(_) => {
                    return Ok(fail(
                        400,
                        "invalid_request",
                        "telemetry_enabled 必须为布尔值或 null",
                    ));
                }
            }
        }
        let raw_sub = if options.contains_key("subscription_expires_at") {
            options.get("subscription_expires_at").cloned()
        } else {
            spec.account
                .as_ref()
                .and_then(|a| a.get("subscription_expires_at"))
                .cloned()
        };
        let mut sub_expires: Option<Option<String>> = None;
        if let Some(r) = raw_sub
            .as_ref()
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
        {
            match parse_subscription_expires_at(Some(r)) {
                Ok(v) => sub_expires = Some(v),
                Err(msg) => return Ok(fail(400, "invalid_subscription_expires_at", msg)),
            }
        }
        let override_name = options
            .get("name")
            .and_then(Value::as_str)
            .map(|s| trim(s).to_owned())
            .unwrap_or_default();
        if pkg::name_len(&override_name) > 80 {
            return Ok(fail(
                400,
                "gemini_invalid_name",
                "环境名称长度不能超过 80 个字符",
            ));
        }
        let spec_name = spec.vm["name"].as_str().unwrap_or("").to_owned();
        let custom_name = if override_name.is_empty() {
            spec_name
        } else {
            override_name
        };
        let method = spec.vm["auth_method"]
            .as_str()
            .unwrap_or("oauth")
            .to_owned();
        let api_key = if method == "api_key" {
            spec.credential
                .as_ref()
                .and_then(|c| c.get("api_key"))
                .filter(|v| truthy(v))
                .map(to_js_string)
                .unwrap_or_default()
        } else {
            String::new()
        };
        let normalized = if method == "oauth" {
            spec.credential
                .as_ref()
                .and_then(|c| c.get("oauth"))
                .filter(|v| truthy(v))
                .cloned()
        } else {
            None
        };
        if method == "api_key" && (api_key.is_empty() || !API_KEY.is_match(&api_key)) {
            return Ok(fail(
                400,
                "gemini_invalid_api_key",
                "请提供有效格式的 Gemini API Key",
            ));
        }
        let max_conc = match spec.vm.get("max_concurrency").filter(|v| !v.is_null()) {
            None => None,
            Some(v) => match parse_concurrency(Some(v)) {
                Some(n) => Some(n),
                None => return Ok(crate::error::host_fail("gemini_invalid_concurrency")),
            },
        };
        if !proxy_id.is_empty() && !super::valid_id(&proxy_id) {
            return Ok(fail_code(400, "gemini_invalid_proxy_id"));
        }
        let candidate = (self.deps.id_gen)();
        let mut state = ImportState::default();
        let result = self
            .import_package_inner(
                req,
                &opts,
                &spec,
                &candidate,
                &mut proxy_id,
                want_explicit_auto,
                owner.clone(),
                telemetry,
                &custom_name,
                &method,
                &api_key,
                normalized.as_ref(),
                max_conc,
                &mut state,
            )
            .await;
        self.release_auto_proxy(state.reserved_auto.as_deref(), state.reserved_ip.as_deref());
        let created = match result {
            Ok(Ok(c)) => c,
            Ok(Err(answer)) => {
                if state.materialized {
                    self.deps.computers.remove_computer_dir(&candidate);
                }
                self.cleanup_created_proxy(&mut state);
                return Ok(answer);
            }
            Err(e) => {
                if state.materialized {
                    self.deps.computers.remove_computer_dir(&candidate);
                }
                self.cleanup_created_proxy(&mut state);
                return Err(e);
            }
        };
        self.finish_package_import(
            req,
            &opts,
            &spec,
            created,
            owner,
            telemetry,
            sub_expires,
            &custom_name,
            &method,
            &api_key,
            normalized.as_ref(),
            state,
        )
        .await
    }

    fn cleanup_created_proxy(&self, state: &mut ImportState) {
        if let (Some(id), Some(pool)) = (state.created_proxy.take(), self.deps.proxy_pool.as_ref())
        {
            pool.remove(&id);
        }
    }

    /// The `try` block of the import route: proxy resolution, identity, host `create`.
    /// `Ok(Err(answer))` = an early `return fail(...)` inside the `try` (its `catch` does not
    /// run, but Node's `finally` does; the caller also runs the created-proxy cleanup the
    /// route does before its explicit `invalid_proxy` answer).
    #[allow(clippy::too_many_arguments)]
    async fn import_package_inner(
        self: &Arc<Self>,
        req: &PanelRequest,
        options: &Value,
        spec: &pkg::GeminiPackageSpec,
        candidate: &str,
        proxy_id: &mut String,
        want_explicit_auto: bool,
        owner: Option<String>,
        telemetry: Option<bool>,
        custom_name: &str,
        method: &str,
        api_key: &str,
        normalized: Option<&Value>,
        max_conc: Option<i64>,
        state: &mut ImportState,
    ) -> Result<Result<Value, PanelAnswer>, PanelError> {
        let _ = req;
        let pool = self.deps.proxy_pool.clone();
        let global_fallback = self.allow_platform_proxy_fallback();
        if want_explicit_auto || (proxy_id.is_empty() && spec.proxy.is_none() && global_fallback) {
            let allow_fallback = global_fallback || want_explicit_auto;
            let Some((picked, ip)) = self
                .reserve_auto_proxy(owner.as_deref(), allow_fallback)
                .await
            else {
                return Ok(Err(fail(
                    409,
                    "gemini_no_unique_proxy",
                    "没有可用的独立出口代理（每个 Gemini 账号需独占不同出口 IP）",
                )));
            };
            *proxy_id = picked.clone();
            state.reserved_auto = Some(picked);
            state.reserved_ip = ip;
        } else if proxy_id.is_empty()
            && let Some(sp) = spec.proxy.as_ref()
        {
            if sp.get("kind").and_then(Value::as_str) == Some("local") {
                return Ok(Err(fail(
                    400,
                    "invalid_proxy",
                    "Gemini 不支持本机直连出口，请提供 SOCKS5 或 HTTP 代理",
                )));
            }
            if !is_allowed_proxy_host(sp.get("host").and_then(Value::as_str).unwrap_or("")) {
                return Ok(Err(fail(
                    400,
                    "invalid_proxy",
                    "Gemini 代理主机不允许 IPv6、回环或保留地址",
                )));
            }
            if let Some(found) = pool.as_ref().and_then(|p| p.find_socks(sp)) {
                let found_owner = normalize_owner_id(
                    found
                        .get("owner_user_id")
                        .filter(|v| truthy(v))
                        .map(to_js_string)
                        .as_deref(),
                );
                let allowed = match &owner {
                    Some(o) => found_owner.as_ref().is_none_or(|f| f == o),
                    None => found_owner.is_none(),
                };
                if !allowed {
                    return Ok(Err(fail(403, "proxy_forbidden", "无权绑定这个出口")));
                }
            }
            let label = sp.get("label").filter(|v| !v.is_null()).map(to_js_string);
            let ensured = pool
                .as_ref()
                .and_then(|p| p.ensure_socks(sp, owner.as_deref(), label.as_deref()))
                .unwrap_or(Value::Null);
            let ensured_id = ensured
                .get("proxy")
                .and_then(|p| p.get("id"))
                .filter(|v| truthy(v))
                .map(to_js_string);
            let Some(eid) = ensured_id.filter(|_| ensured.get("ok").is_some_and(truthy)) else {
                let code = ensured
                    .get("error")
                    .filter(|v| truthy(v))
                    .map(to_js_string)
                    .unwrap_or_else(|| "invalid_proxy".into());
                return Ok(Err(fail(400, &code, "代理写入失败")));
            };
            *proxy_id = eid.clone();
            let created_flag = ensured.get("created").is_some_and(truthy);
            if created_flag {
                state.created_proxy = Some(eid.clone());
            }
            let df = sp.get("domain_forward").filter(|v| v.is_boolean());
            let svcb = sp.get("dns_disable_svcb_https").filter(|v| v.is_boolean());
            let bound_count = ensured
                .get("proxy")
                .and_then(|p| p.get("bound_vm_ids"))
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            if (df.is_some() || svcb.is_some())
                && (created_flag || bound_count == 0)
                && let Some(p) = pool.as_ref()
            {
                let mut patch = Map::new();
                if let Some(v) = df {
                    patch.insert("domain_forward".into(), v.clone());
                }
                if let Some(v) = svcb {
                    patch.insert("dns_disable_svcb_https".into(), v.clone());
                }
                p.update(&eid, &Value::Object(patch));
            }
        }
        if proxy_id.is_empty() || !super::valid_id(proxy_id) {
            self.cleanup_created_proxy(state);
            return Ok(Err(fail(
                400,
                "invalid_proxy",
                "Gemini 导入包需要提供 proxy、proxy_id 或 auto_allocate_proxy",
            )));
        }
        let proxy_url = proxy_for(
            pool.as_deref(),
            proxy_id,
            ProxyForOpts {
                owner: owner.as_deref(),
                for_binding: true,
                ..ProxyForOpts::default()
            },
        )?;
        let egress = self.egress_options_for(proxy_id, owner.as_deref());
        let seat = if state.reserved_auto.is_none() {
            Some(self.claim_seat(proxy_id, None).await?)
        } else {
            None
        };
        let explicit_ip = options
            .get("egress_ip")
            .filter(|v| !v.is_null())
            .or_else(|| options.get("request_ip_address"));
        let effective = resolve_effective_telemetry(telemetry, Some(&self.deps.prefs.get_config()));
        let (geo, egress_ip) = self
            .proxy_geo_and_ip(proxy_id, owner.as_deref(), explicit_ip)
            .await;
        if state.reserved_auto.is_some()
            && state.reserved_ip.is_none()
            && let Some(ip) = &egress_ip
        {
            state.reserved_ip = Some(ip.clone());
            self.auto_reservations.lock().1.push(ip.clone());
        }
        let account_payload = account_payload(normalized, spec.account.as_ref());
        let proxy_geo = if truthy(&geo) {
            geo
        } else {
            spec.proxy
                .as_ref()
                .and_then(|p| p.get("geo"))
                .cloned()
                .unwrap_or(Value::Null)
        };
        let ip_v = egress_ip.clone().map_or(Value::Null, Value::from);
        let env_spec = spec.environment.as_ref();
        let identity = if let Some(profile) = env_spec
            .and_then(|e| e.get("computer_profile"))
            .filter(|p| truthy(p))
        {
            let args = obj([
                ("computerProfile", profile.clone()),
                (
                    "systemFiles",
                    env_spec
                        .and_then(|e| e.get("system_files"))
                        .filter(|v| truthy(v))
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
                (
                    "identityJson",
                    env_spec
                        .and_then(|e| e.get("identity_json"))
                        .filter(|v| truthy(v))
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
                ("requestIp", ip_v.clone()),
                ("proxyGeo", proxy_geo.clone()),
                ("telemetryEnabled", Value::Bool(effective)),
                ("telemetryMode", Value::from(telemetry_mode(telemetry))),
                ("account", account_payload.clone()),
            ]);
            let Some(port) = self.deps.identity.as_ref() else {
                drop(seat);
                return Err(PanelError::host("gemini_computer_unavailable", 503));
            };
            let out = match port.materialize(candidate, &args) {
                Ok(v) => v,
                Err(e) => {
                    drop(seat);
                    return Err(e);
                }
            };
            state.materialized = true;
            state.fingerprint_preserved = true;
            Some(out)
        } else {
            let args = obj([
                ("boundIp", ip_v.clone()),
                ("requestIp", ip_v),
                ("proxyGeo", proxy_geo),
                ("explicitGeo", normalize_explicit_geo(options.get("geo"))),
                ("fingerprintRev", Value::from(1)),
                ("telemetryEnabled", Value::Bool(effective)),
                ("telemetryMode", Value::from(telemetry_mode(telemetry))),
                ("account", account_payload),
            ]);
            let built = match self.native_identity_for(candidate, args) {
                Ok(b) => b,
                Err(e) => {
                    drop(seat);
                    return Err(e);
                }
            };
            if built.is_some() {
                state.materialized = true;
            }
            built
        };
        let mut payload = Map::new();
        if identity.is_some() {
            payload.insert("id".into(), Value::from(candidate));
        }
        payload.insert(
            "name".into(),
            Value::from(if custom_name.is_empty() {
                candidate
            } else {
                custom_name
            }),
        );
        payload.insert("proxy_id".into(), Value::from(proxy_id.as_str()));
        payload.insert("proxy_url".into(), Value::from(proxy_url));
        if let Some(e) = egress {
            payload.insert("egress_options".into(), e);
        }
        if let Some(sessions) = spec.vm.get("max_sessions") {
            payload.insert("max_sessions".into(), sessions.clone());
        }
        if let Some(mc) = max_conc {
            payload.insert("max_concurrency".into(), Value::from(mc));
        }
        if method == "api_key" {
            payload.insert("auth_method".into(), Value::from("api_key"));
            if !api_key.is_empty() {
                payload.insert("api_key".into(), Value::from(api_key));
            }
        }
        if let Some(n) = normalized {
            let formatted = oi::format_for_host(n);
            if !formatted.is_null() {
                payload.insert("oauth_account".into(), formatted);
            }
        }
        if let Some(i) = &identity {
            payload.insert(
                "computer_profile".into(),
                i.get("profile").cloned().unwrap_or(Value::Null),
            );
            payload.insert(
                "system_files".into(),
                i.get("systemFiles").cloned().unwrap_or(Value::Null),
            );
        }
        if identity.is_some() || telemetry.is_some() || !effective {
            payload.insert("telemetry_enabled".into(), Value::Bool(effective));
        }
        let created = self.deps.host.call("create", Value::Object(payload)).await;
        drop(seat);
        let created = created?;
        if identity.is_some()
            && self.deps.identity.as_ref().is_some_and(|i| i.must_build())
            && !created
                .get("computer_profile")
                .is_some_and(|p| matches!(p, Value::Object(_) | Value::Array(_)))
        {
            if let Some(cid) = created.get("id").filter(|v| truthy(v)) {
                let _ = self
                    .deps
                    .host
                    .call("delete", obj([("id", cid.clone())]))
                    .await;
            }
            return Err(PanelError::protocol());
        }
        Ok(Ok(created))
    }

    /// `buildNativeIdentity(params)` for the package import (no materialized identity).
    fn native_identity_for(
        &self,
        candidate: &str,
        args: Value,
    ) -> Result<Option<Value>, PanelError> {
        let Some(i) = self.deps.identity.as_ref() else {
            return Ok(None);
        };
        if !i.can_build() {
            if i.must_build() {
                return Err(PanelError::host("gemini_computer_unavailable", 503));
            }
            return Ok(None);
        }
        i.create(candidate, &args).map(Some)
    }

    /// After a successful `create`: prefs, owner, supplier tag, seat, slot sync, answer 201.
    #[allow(clippy::too_many_arguments)]
    async fn finish_package_import(
        &self,
        req: &PanelRequest,
        options: &Value,
        spec: &pkg::GeminiPackageSpec,
        mut created: Value,
        owner: Option<String>,
        telemetry: Option<bool>,
        sub_expires: Option<Option<String>>,
        custom_name: &str,
        method: &str,
        api_key: &str,
        normalized: Option<&Value>,
        state: ImportState,
    ) -> Result<PanelAnswer, PanelError> {
        let created_id = created.get("id").map(to_js_string).unwrap_or_default();
        let mut patch = Map::new();
        if !custom_name.is_empty() {
            patch.insert("display_name".into(), Value::from(custom_name));
        }
        if let Some(t) = telemetry {
            patch.insert("telemetry_enabled".into(), Value::Bool(t));
        }
        if spec.vm.get("schedulable") == Some(&Value::Bool(false)) {
            patch.insert("schedulable".into(), Value::Bool(false));
        }
        for k in ["weight", "schedule_level"] {
            if let Some(v) = spec.vm["policy"].get(k).filter(|v| !v.is_null()) {
                patch.insert(k.into(), v.clone());
            }
        }
        if let Some(expires) = &sub_expires {
            patch.insert(
                "subscription_expires_at".into(),
                expires.clone().map_or(Value::Null, Value::from),
            );
            let account = if expires.is_some() {
                normalize_subscription_account_key(
                    crate::view::gemini_email_of(&created)
                        .map(Value::from)
                        .as_ref(),
                )
                .or_else(|| {
                    normalize_subscription_account_key(
                        spec.account.as_ref().and_then(|a| a.get("email")),
                    )
                })
            } else {
                None
            };
            patch.insert(
                "subscription_expires_account".into(),
                account.map_or(Value::Null, Value::from),
            );
        }
        if !patch.is_empty() {
            let _ = self.deps.prefs.patch(&created_id, &patch);
        }
        if let (Some(o), Some(owners)) = (&owner, self.deps.owners.as_ref()) {
            owners.set_owner(&created_id, Some(o));
        }
        let mut saved_supplier = None;
        if let Some(s) = self.deps.supplier_tags.as_ref() {
            saved_supplier = s
                .apply_from_body(
                    &created_id,
                    options,
                    owner.as_deref(),
                    self.afo_default_source(),
                )
                .ok()
                .flatten();
        }
        crate::supplier::apply_supplier_default_schedule_level(
            &self.deps.prefs,
            &created_id,
            None,
            None,
            saved_supplier.as_ref(),
            owner.as_deref(),
            Some(options),
        );
        if method == "oauth"
            && normalized.is_some()
            && let Some(sub) = self.deps.subscription.as_ref()
            && sub.ensure_environment_seat(&created_id, &created).await
        {
            created = self.deps.host.call("get", id_payload(&created_id)).await?;
        }
        let fallback_email = normalized
            .and_then(|n| n.get("principal_email"))
            .filter(|v| truthy(v))
            .or_else(|| {
                spec.account
                    .as_ref()
                    .and_then(|a| a.get("email"))
                    .filter(|v| truthy(v))
            })
            .cloned()
            .unwrap_or(Value::Null);
        let secret = if method == "api_key" {
            Value::from(api_key)
        } else {
            normalized
                .and_then(|n| {
                    n.get("refresh_token")
                        .filter(|v| truthy(v))
                        .or_else(|| n.get("access_token").filter(|v| truthy(v)))
                })
                .cloned()
                .unwrap_or(Value::Null)
        };
        let mut sync_opts = Map::new();
        sync_opts.insert(
            "loaded".into(),
            Value::Bool((method == "api_key" && !api_key.is_empty()) || normalized.is_some()),
        );
        sync_opts.insert("fallbackEmail".into(), fallback_email);
        sync_opts.insert("secretMaterial".into(), secret);
        sync_opts.insert(
            "ownerUserId".into(),
            owner.clone().map_or(Value::Null, Value::from),
        );
        sync_opts.insert("loadSource".into(), Value::from("gemini_package_import"));
        sync_opts.insert("actor".into(), Value::from(req.identity.actor()));
        self.deps
            .slot_sync
            .sync_slot_and_lifecycle(&created, &Value::Object(sync_opts));
        if custom_name.is_empty() {
            let assigned = self
                .deps
                .prefs
                .get(&created_id)
                .get("slot_code")
                .filter(|v| truthy(v))
                .cloned()
                .or_else(|| {
                    self.deps
                        .slot_sync
                        .slot_identity(&created_id)
                        .and_then(|i| i.get("slot_code").filter(|v| truthy(v)).cloned())
                });
            if let Some(code) = assigned {
                let mut m = Map::new();
                m.insert("display_name".into(), code.clone());
                let _ = self.deps.prefs.patch(&created_id, &m);
                self.deps.slot_sync.lifecycle_event(obj([
                    ("fn", Value::from("syncSlotMetadata")),
                    ("rawId", Value::from(created_id.as_str())),
                    ("provider", Value::from("gemini")),
                    ("displayName", code),
                ]));
            }
        }
        self.deps.scheduler.invalidate_catalog_cache();
        self.deps
            .scheduler
            .sync_config_now("gemini_package_import")
            .await;
        let view = self.to_env_view(
            &created,
            ToEnvOpts {
                owner_user_id: Some(owner),
                supplier_tag: self.deps.supplier_tags.as_ref().map(|_| saved_supplier),
                ..ToEnvOpts::default()
            },
        )?;
        let mut data = Map::new();
        data.insert("platform".into(), Value::from("gemini"));
        data.insert("environment".into(), view);
        data.insert(
            "fingerprint_preserved".into(),
            Value::Bool(state.fingerprint_preserved),
        );
        data.insert(
            "proxy_created".into(),
            Value::Bool(state.created_proxy.is_some()),
        );
        let mut body = Map::new();
        body.insert("ok".into(), Value::Bool(true));
        body.insert("data".into(), Value::Object(data));
        Ok(PanelAnswer::json(201, Value::Object(body)))
    }
}

/// Mutable state of one package import (the route's `let` bindings shared by `try` / `catch` /
/// `finally`).
#[derive(Default)]
struct ImportState {
    reserved_auto: Option<String>,
    reserved_ip: Option<String>,
    created_proxy: Option<String>,
    materialized: bool,
    fingerprint_preserved: bool,
}

/// The `accountPayload` of the import route (routes.mjs:4672-4699).
fn account_payload(normalized: Option<&Value>, account: Option<&Value>) -> Value {
    let pick = |v: Option<&Value>| v.filter(|v| truthy(v)).cloned();
    let bool_of = |v: Option<&Value>| v.filter(|v| v.is_boolean()).cloned();
    let acc = |k: &str| account.and_then(|a| a.get(k));
    if let Some(n) = normalized {
        return obj([
            (
                "principal_email",
                pick(n.get("principal_email"))
                    .or_else(|| pick(acc("principal_email")))
                    .or_else(|| pick(acc("email")))
                    .unwrap_or(Value::Null),
            ),
            (
                "oauth_client_id",
                pick(n.get("oauth_client_id"))
                    .or_else(|| pick(acc("oauth_client_id")))
                    .unwrap_or(Value::Null),
            ),
            (
                "tos_accepted",
                bool_of(n.get("tos_accepted"))
                    .or_else(|| bool_of(acc("tos_accepted")))
                    .unwrap_or(Value::Null),
            ),
            (
                "is_gcp_tos",
                bool_of(n.get("is_gcp_tos"))
                    .or_else(|| bool_of(acc("is_gcp_tos")))
                    .unwrap_or(Value::Null),
            ),
            (
                "has_firebase_id_token",
                Value::Bool(n.get("firebase_id_token").is_some_and(truthy)),
            ),
        ]);
    }
    if account.is_some_and(truthy) {
        return obj([
            (
                "principal_email",
                pick(acc("principal_email"))
                    .or_else(|| pick(acc("email")))
                    .unwrap_or(Value::Null),
            ),
            (
                "oauth_client_id",
                pick(acc("oauth_client_id")).unwrap_or(Value::Null),
            ),
            (
                "tos_accepted",
                bool_of(acc("tos_accepted")).unwrap_or(Value::Null),
            ),
            (
                "is_gcp_tos",
                bool_of(acc("is_gcp_tos")).unwrap_or(Value::Null),
            ),
        ]);
    }
    Value::Object(Map::new())
}
