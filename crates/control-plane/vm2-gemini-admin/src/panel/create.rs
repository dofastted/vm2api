//! `POST /api/panel/gemini/environments` (routes.mjs:4852-5096) and `POST
//! /environments/:id/import` (:5487-5762): create an environment (OAuth start, imported OAuth
//! credentials or an API key) and re-import credentials into a replacement environment.

use super::GeminiPanel;
use super::envs::ToEnvOpts;
use super::proxy::{normalize_explicit_geo, normalize_explicit_ip};
use crate::answer::{PanelAnswer, fail, fail_code, obj, ok};
use crate::envview::{EnvViewInput, ProxyForOpts, environment_view, parse_concurrency, proxy_for};
use crate::error::PanelError;
use crate::inventory::normalize_owner_id;
use crate::jsv::{to_js_string, trim, truthy};
use crate::oauth_import as oi;
use crate::prefs::{parse_telemetry_enabled, resolve_effective_telemetry};
use crate::request::PanelRequest;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::HashMap;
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

/// `normalizeExplicitPlatform(raw)`.
fn explicit_platform(v: Option<&Value>) -> Option<&'static str> {
    match trim(v?.as_str()?).to_lowercase().as_str() {
        "windows" | "win" | "win32" => Some("windows"),
        "linux" => Some("linux"),
        _ => None,
    }
}

/// afo/gemini-mock.mjs `pickAutoGeminiProxyId(proxyPool, { ownerUserId, allowPlatformFallback,
/// usedProxyCounts, usedEgressIps, requireUnique: true })`.
pub fn pick_auto_proxy(
    pool: &dyn crate::collab::ProxyPoolView,
    owner: Option<&str>,
    allow_platform_fallback: bool,
    used_counts: &[(String, usize)],
    used_ips: &[String],
) -> Option<String> {
    let owner = normalize_owner_id(owner);
    let mut counts: HashMap<String, usize> = HashMap::new();
    for (pid, n) in used_counts {
        let k = trim(pid).to_owned();
        if !k.is_empty() && *n > 0 {
            *counts.entry(k).or_insert(0) += n;
        }
    }
    let norm_ip = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .map(|s| trim(s).to_lowercase())
            .unwrap_or_default()
    };
    let mut ips: std::collections::HashSet<String> = used_ips
        .iter()
        .map(|s| trim(s).to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let list_for = |target: Option<&str>| -> Vec<Value> {
        pool.proxies(target)
            .into_iter()
            .filter(|p| {
                let id = p.get("id").map(to_js_string).unwrap_or_default();
                if id.is_empty() || !p.get("enabled").is_some_and(truthy) {
                    return false;
                }
                if p.get("kind").and_then(Value::as_str) == Some("local")
                    || id.starts_with("px-local")
                {
                    return false;
                }
                let status = p.get("status").and_then(Value::as_str);
                if matches!(status, Some("dead" | "fail"))
                    || p.get("blocked_reason").is_some_and(truthy)
                {
                    return false;
                }
                let p_owner = p
                    .get("owner_user_id")
                    .filter(|v| truthy(v))
                    .and_then(|v| normalize_owner_id(Some(&to_js_string(v))));
                p_owner.as_deref() == target
            })
            .collect()
    };
    let ip_of = |p: &Value| match p.get("geo_ip").filter(|v| truthy(v)) {
        Some(v) => norm_ip(Some(v)),
        None => norm_ip(p.get("geo").and_then(|g| g.get("ip"))),
    };
    let id_of = |p: &Value| p.get("id").map(to_js_string).unwrap_or_default();
    let select = |list: Vec<Value>, ips: &mut std::collections::HashSet<String>| -> Vec<Value> {
        for p in &list {
            if counts.get(&id_of(p)).copied().unwrap_or(0) > 0 {
                let ip = ip_of(p);
                if !ip.is_empty() {
                    ips.insert(ip);
                }
            }
        }
        let gc = |p: &Value| counts.get(&id_of(p)).copied().unwrap_or(0);
        let ip_used = |p: &Value| {
            let ip = ip_of(p);
            !ip.is_empty() && ips.contains(&ip)
        };
        let is_reserved_or_retired = |p: &Value| {
            let label = p.get("label").and_then(Value::as_str).unwrap_or("");
            if label.starts_with("供应商占用") {
                return true;
            }
            match p.get("retired_for") {
                Some(Value::Array(a)) if !a.is_empty() => true,
                Some(Value::Object(_)) => true,
                Some(Value::String(s)) if !s.trim().is_empty() && s.trim() != "null" => true,
                _ => false,
            }
        };
        let mut filtered: Vec<Value> = list
            .into_iter()
            .filter(|p| gc(p) == 0 && !ip_used(p) && !is_reserved_or_retired(p))
            .collect();
        let score = |p: &Value| match p.get("status").and_then(Value::as_str) {
            Some("ok") => 0,
            Some("unknown") => 1,
            _ => 2,
        };
        let vm_count = |p: &Value| match p.get("bound_vm_ids") {
            Some(Value::Array(a)) => a.len() as f64,
            _ => crate::jsv::num_or0(p.get("bound_count")),
        };
        filtered.sort_by(|a, b| {
            score(a)
                .cmp(&score(b))
                .then_with(|| {
                    (gc(a) as f64 + vm_count(a))
                        .partial_cmp(&(gc(b) as f64 + vm_count(b)))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| id_of(a).cmp(&id_of(b)))
        });
        filtered
    };
    if let Some(o) = owner.as_deref() {
        let owned = select(list_for(Some(o)), &mut ips);
        if let Some(p) = owned.first() {
            return Some(id_of(p));
        }
        if !allow_platform_fallback {
            return None;
        }
    }
    select(list_for(None), &mut ips).first().map(id_of)
}

/// `account` for a native identity built from an import.
fn identity_account(n: Option<&Value>) -> Value {
    let Some(n) = n else {
        return crate::jsv::empty();
    };
    let s = |k: &str| {
        n.get(k)
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let b = |k: &str| {
        n.get(k)
            .filter(|v| v.is_boolean())
            .cloned()
            .unwrap_or(Value::Null)
    };
    obj([
        ("principal_email", s("principal_email")),
        ("oauth_client_id", s("oauth_client_id")),
        ("tos_accepted", b("tos_accepted")),
        ("is_gcp_tos", b("is_gcp_tos")),
        (
            "has_firebase_id_token",
            Value::Bool(n.get("firebase_id_token").is_some_and(truthy)),
        ),
    ])
}

impl GeminiPanel {
    /// `buildNativeIdentity` for a new environment id; `Ok(None)` when no identity is built.
    fn native_identity(&self, candidate: &str, args: Value) -> Result<Option<Value>, PanelError> {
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

    /// The automatic proxy pick of the create / package-import routes (routes.mjs:4568-4616 /
    /// :4903-4941): count the host's environments per proxy (or the scheduler's when the host
    /// list fails), the in-flight reservations and pending seats, pick a unique proxy, and
    /// reserve it (and its known egress IP). `None` = no unique proxy.
    pub(super) async fn reserve_auto_proxy(
        &self,
        owner: Option<&str>,
        allow_fallback: bool,
    ) -> Option<(String, Option<String>)> {
        let mut counts: Vec<(String, usize)> = Vec::new();
        let mut ips: Vec<String> = Vec::new();
        let add = |counts: &mut Vec<(String, usize)>, pid: &str, n: usize| match counts
            .iter_mut()
            .find(|(k, _)| k == pid)
        {
            Some(slot) => slot.1 += n,
            None => counts.push((pid.to_owned(), n)),
        };
        match self.deps.host.call("list", crate::jsv::empty()).await {
            Ok(existing) => {
                for env in existing
                    .get("environments")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                {
                    let pid = env
                        .get("proxy_id")
                        .and_then(Value::as_str)
                        .map(trim)
                        .unwrap_or("");
                    if !pid.is_empty() {
                        add(&mut counts, pid, 1);
                    }
                    let egress = env.get("computer_profile").and_then(|p| p.get("egress"));
                    let ip =
                        normalize_explicit_ip(egress.and_then(|e| e.get("request_ip_address")))
                            .or_else(|| {
                                normalize_explicit_ip(egress.and_then(|e| e.get("bound_ip")))
                            });
                    if let Some(ip) = ip {
                        ips.push(ip);
                    }
                }
            }
            Err(_) => {
                // Host list failed: count the scheduler's known environments instead.
                for env in self.deps.scheduler.list_environments() {
                    let pid = env
                        .get("proxy_id")
                        .and_then(Value::as_str)
                        .map(trim)
                        .unwrap_or("");
                    if !pid.is_empty() {
                        add(&mut counts, pid, 1);
                    }
                }
            }
        }
        {
            let auto = self.auto_reservations.lock();
            for rid in &auto.0 {
                add(&mut counts, rid, 1);
            }
            ips.extend(auto.1.iter().cloned());
        }
        for (pid, n) in self.pending_seats.lock().iter() {
            add(&mut counts, pid, *n);
        }
        let picked = self
            .deps
            .proxy_pool
            .as_deref()
            .and_then(|p| pick_auto_proxy(p, owner, allow_fallback, &counts, &ips))?;
        self.auto_reservations.lock().0.push(picked.clone());
        let mut reserved_ip = None;
        if let Some(pool) = self.deps.proxy_pool.as_deref() {
            let find = |list: Vec<Value>| {
                list.into_iter()
                    .find(|p| p.get("id").and_then(Value::as_str) == Some(picked.as_str()))
            };
            let matched = owner
                .and_then(|o| find(pool.proxies(Some(o))))
                .or_else(|| find(pool.proxies(None)));
            let ip = matched.as_ref().and_then(|m| {
                let v = m
                    .get("geo_ip")
                    .filter(|v| truthy(v))
                    .or_else(|| m.get("geo").and_then(|g| g.get("ip")));
                normalize_explicit_ip(v)
            });
            if let Some(ip) = ip {
                reserved_ip = Some(ip.clone());
                self.auto_reservations.lock().1.push(ip);
            }
        }
        Some((picked, reserved_ip))
    }

    /// Drops an automatic proxy reservation (`finally` of the create / import routes).
    pub(super) fn release_auto_proxy(&self, id: Option<&str>, ip: Option<&str>) {
        let mut auto = self.auto_reservations.lock();
        if let Some(r) = id
            && let Some(i) = auto.0.iter().position(|x| x == r)
        {
            auto.0.remove(i);
        }
        if let Some(r) = ip
            && let Some(i) = auto.1.iter().position(|x| x == r)
        {
            auto.1.remove(i);
        }
    }

    /// `POST /api/panel/gemini/environments`.
    pub(super) async fn create_environment(
        self: &Arc<Self>,
        req: &PanelRequest,
    ) -> Result<PanelAnswer, PanelError> {
        let body = req.read_body(64 * 1024)?;
        let b = body.as_object();
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .map(trim)
            .unwrap_or("")
            .to_owned();
        let method = match body.get("auth_method") {
            None | Some(Value::Null) => "oauth".to_owned(),
            Some(v) => to_js_string(v),
        };
        let owner = body
            .get("owner_user_id")
            .filter(|v| truthy(v))
            .and_then(|v| normalize_owner_id(Some(&to_js_string(v))));
        let explicit_proxy = b
            .and_then(|m| m.get("proxy_id"))
            .filter(|v| !v.is_null() && !trim(&to_js_string(v)).is_empty());
        if let Some(p) = explicit_proxy
            && !p.as_str().is_some_and(|s| super::valid_id(trim(s)))
        {
            return Ok(fail_code(400, "gemini_invalid_proxy_id"));
        }
        let mut proxy_id = body
            .get("proxy_id")
            .and_then(Value::as_str)
            .map(trim)
            .unwrap_or("")
            .to_owned();
        let mut reserved_auto: Option<String> = None;
        let mut reserved_ip: Option<String> = None;
        let explicit_auto = body.get("auto_allocate_proxy") == Some(&Value::Bool(true));
        let global_fallback = self.allow_platform_proxy_fallback();
        if proxy_id.is_empty() && (explicit_auto || global_fallback) {
            let allow_fallback = global_fallback || explicit_auto;
            let Some((picked, ip)) = self
                .reserve_auto_proxy(owner.as_deref(), allow_fallback)
                .await
            else {
                return Ok(fail(
                    409,
                    "gemini_no_unique_proxy",
                    "没有可用的独立出口代理（每个 Gemini 账号需独占不同出口 IP）",
                ));
            };
            proxy_id = picked.clone();
            reserved_auto = Some(picked);
            reserved_ip = ip;
        }
        let result = self
            .create_inner(
                req,
                &body,
                &name,
                &method,
                owner.clone(),
                &proxy_id,
                reserved_auto.is_some(),
                &mut reserved_ip,
            )
            .await;
        self.release_auto_proxy(reserved_auto.as_deref(), reserved_ip.as_deref());
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_inner(
        self: &Arc<Self>,
        req: &PanelRequest,
        body: &Value,
        name: &str,
        method: &str,
        owner: Option<String>,
        proxy_id: &str,
        auto_reserved: bool,
        reserved_ip: &mut Option<String>,
    ) -> Result<PanelAnswer, PanelError> {
        if name.is_empty()
            || crate::jsv::len16(name) > 80
            || !super::valid_id(proxy_id)
            || !matches!(method, "oauth" | "api_key")
        {
            return Ok(fail_code(400, "gemini_invalid_environment"));
        }
        let api_key = body
            .get("api_key")
            .and_then(Value::as_str)
            .map(trim)
            .unwrap_or("")
            .to_owned();
        if (method == "api_key" && !API_KEY.is_match(&api_key))
            || (method == "oauth" && !crate::jsv::nullish(body.get("api_key")))
        {
            return Ok(fail(
                400,
                "gemini_invalid_api_key",
                "请提供有效格式的 Gemini API Key",
            ));
        }
        let max_conc = match body.get("max_concurrency") {
            None | Some(Value::Null) => None,
            Some(v) => match parse_concurrency(Some(v)) {
                Some(n) => Some(n),
                None => return Ok(crate::error::host_fail("gemini_invalid_concurrency")),
            },
        };
        let has_import = oi::has_import_input(body);
        let imported = if has_import {
            oi::extract_import_candidate(body, false)
        } else {
            None
        };
        let normalized = imported.as_ref().and_then(|i| {
            oi::normalize_import(i, oi::account_index_of(body.get("oauth_account_index")))
        });
        if has_import && (method != "oauth" || normalized.is_none()) {
            return Ok(crate::error::host_fail("gemini_oauth_import_invalid"));
        }
        let mut telemetry: Option<bool> = None;
        if body
            .as_object()
            .is_some_and(|m| m.contains_key("telemetry_enabled"))
        {
            match parse_telemetry_enabled(body.get("telemetry_enabled")) {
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
        if self.deps.supplier_tags.is_some()
            && let Err(e) = crate::supplier::parse_tag_input(
                body,
                owner.as_deref(),
                self.afo_default_source(),
                self.now(),
            )
        {
            return Ok(fail(e.status, e.code, e.message));
        }
        let url = proxy_for(
            self.deps.proxy_pool.as_deref(),
            proxy_id,
            ProxyForOpts {
                owner: owner.as_deref(),
                for_binding: true,
                ..ProxyForOpts::default()
            },
        )?;
        let egress = self.egress_options_for(proxy_id, owner.as_deref());
        let seat = if auto_reserved {
            None
        } else {
            Some(self.claim_seat(proxy_id, None).await?)
        };
        let explicit_ip = body
            .get("egress_ip")
            .filter(|v| !v.is_null())
            .or_else(|| body.get("request_ip_address"));
        let explicit_geo = normalize_explicit_geo(body.get("geo"));
        let effective = resolve_effective_telemetry(telemetry, Some(&self.deps.prefs.get_config()));
        let (geo, egress_ip) = self
            .proxy_geo_and_ip(proxy_id, owner.as_deref(), explicit_ip)
            .await;
        if auto_reserved
            && reserved_ip.is_none()
            && let Some(ip) = &egress_ip
        {
            *reserved_ip = Some(ip.clone());
            self.auto_reservations.lock().1.push(ip.clone());
        }
        let candidate = (self.deps.id_gen)();
        let mut args = Map::new();
        if let Some(p) = explicit_platform(body.get("platform")) {
            args.insert("platform".into(), Value::from(p));
        }
        for (k, v) in [
            (
                "boundIp",
                egress_ip.clone().map_or(Value::Null, Value::from),
            ),
            (
                "requestIp",
                egress_ip.clone().map_or(Value::Null, Value::from),
            ),
            ("proxyGeo", geo),
            ("explicitGeo", explicit_geo),
            ("fingerprintRev", Value::from(1)),
            ("telemetryEnabled", Value::Bool(effective)),
            ("telemetryMode", Value::from(telemetry_mode(telemetry))),
            ("account", identity_account(normalized.as_ref())),
        ] {
            args.insert(k.into(), v);
        }
        let identity = self.native_identity(&candidate, Value::Object(args))?;
        let mut payload = Map::new();
        if identity.is_some() {
            payload.insert("id".into(), Value::from(candidate.as_str()));
        }
        payload.insert("name".into(), Value::from(name));
        payload.insert("proxy_id".into(), Value::from(proxy_id));
        payload.insert("proxy_url".into(), Value::from(url));
        if let Some(e) = egress {
            payload.insert("egress_options".into(), e);
        }
        if let Some(sessions) = body.get("max_sessions").filter(|v| !v.is_null()) {
            if !sessions
                .as_f64()
                .is_some_and(|v| v.fract() == 0. && (1.0..=256.0).contains(&v))
            {
                return Ok(fail(
                    400,
                    "gemini_invalid_sessions",
                    "会话位须为 1–256 的整数",
                ));
            }
            payload.insert("max_sessions".into(), sessions.clone());
        }
        if let Some(mc) = max_conc {
            payload.insert("max_concurrency".into(), Value::from(mc));
        }
        if method == "api_key" {
            payload.insert("auth_method".into(), Value::from("api_key"));
            payload.insert("api_key".into(), Value::from(api_key.as_str()));
        }
        if let Some(n) = &normalized {
            payload.insert("oauth_account".into(), oi::format_for_host(n));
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
        let mut created = match created {
            Ok(c) => {
                if identity.is_some()
                    && self.deps.identity.as_ref().is_some_and(|i| i.must_build())
                    && !c
                        .get("computer_profile")
                        .is_some_and(|p| matches!(p, Value::Object(_) | Value::Array(_)))
                {
                    if let Some(cid) = c.get("id").filter(|v| truthy(v)) {
                        let _ = self
                            .deps
                            .host
                            .call("delete", obj([("id", cid.clone())]))
                            .await;
                    }
                    self.deps.computers.remove_computer_dir(&candidate);
                    return Err(PanelError::protocol());
                }
                c
            }
            Err(e) => {
                if identity.is_some() {
                    self.deps.computers.remove_computer_dir(&candidate);
                }
                return Err(e);
            }
        };
        let created_id = created.get("id").map(to_js_string).unwrap_or_default();
        if let Some(t) = telemetry {
            let mut m = Map::new();
            m.insert("telemetry_enabled".into(), Value::Bool(t));
            let _ = self.deps.prefs.patch(&created_id, &m);
        }
        if let (Some(o), Some(owners)) = (&owner, self.deps.owners.as_ref()) {
            owners.set_owner(&created_id, Some(o));
        }
        let mut saved_supplier = None;
        if let Some(s) = self.deps.supplier_tags.as_ref() {
            saved_supplier = s
                .apply_from_body(
                    &created_id,
                    body,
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
            Some(body),
        );
        if method == "oauth"
            && let Some(sub) = self.deps.subscription.as_ref()
            && sub.ensure_environment_seat(&created_id, &created).await
        {
            created = self
                .deps
                .host
                .call("get", obj([("id", Value::from(created_id.as_str()))]))
                .await?;
        }
        let source = if method == "api_key" {
            "gemini_api_key"
        } else if normalized.is_some() {
            "gemini_oauth_import"
        } else {
            "gemini_create"
        };
        let mut opts = Map::new();
        opts.insert("loaded".into(), Value::Bool(true));
        opts.insert(
            "ownerUserId".into(),
            owner.clone().map_or(Value::Null, Value::from),
        );
        opts.insert("loadSource".into(), Value::from(source));
        opts.insert("actor".into(), Value::from(req.identity.actor()));
        self.deps
            .slot_sync
            .sync_slot_and_lifecycle(&created, &Value::Object(opts));
        self.deps.scheduler.invalidate_catalog_cache();
        self.deps.scheduler.sync_config_now("gemini_create").await;
        let view = self.to_env_view(
            &created,
            ToEnvOpts {
                owner_user_id: Some(owner),
                supplier_tag: self.deps.supplier_tags.as_ref().map(|_| saved_supplier),
                ..ToEnvOpts::default()
            },
        )?;
        Ok(ok(view))
    }

    /// `POST /environments/:id/import`.
    pub(super) async fn import_environment(
        self: &Arc<Self>,
        req: &PanelRequest,
        id: &str,
    ) -> Result<PanelAnswer, PanelError> {
        let body = req.read_body(64 * 1024)?;
        if !body.is_object() {
            return Ok(fail(
                400,
                "invalid_json",
                "Request body must be a JSON object",
            ));
        }
        let method = match body.get("auth_method") {
            Some(v) if !v.is_null() => to_js_string(v),
            _ if body.get("api_key").is_some_and(truthy) => "api_key".to_owned(),
            _ => "oauth".to_owned(),
        };
        if !matches!(method.as_str(), "oauth" | "api_key") {
            return Ok(fail_code(400, "gemini_invalid_environment"));
        }
        let api_key = body
            .get("api_key")
            .and_then(Value::as_str)
            .map(trim)
            .unwrap_or("")
            .to_owned();
        if (method == "api_key" && !API_KEY.is_match(&api_key))
            || (method == "oauth" && !crate::jsv::nullish(body.get("api_key")))
        {
            return Ok(fail(
                400,
                "gemini_invalid_api_key",
                "请提供有效格式的 Gemini API Key",
            ));
        }
        let normalized = if method == "oauth" {
            let imported = oi::extract_import_candidate(&body, true).unwrap_or(Value::Null);
            match oi::normalize_import(
                &imported,
                oi::account_index_of(body.get("oauth_account_index")),
            ) {
                Some(n) => Some(n),
                None => return Ok(crate::error::host_fail("gemini_oauth_import_invalid")),
            }
        } else {
            None
        };
        let requested = body
            .get("proxy_id")
            .filter(|v| !v.is_null() && !trim(&to_js_string(v)).is_empty());
        if let Some(r) = requested
            && !r.as_str().is_some_and(|s| super::valid_id(trim(s)))
        {
            return Ok(fail_code(400, "gemini_invalid_proxy_id"));
        }
        let raw = self
            .deps
            .host
            .call("get", obj([("id", Value::from(id))]))
            .await?;
        let existing = environment_view(
            &raw,
            &EnvViewInput {
                id: Some(id),
                ..EnvViewInput::bare(
                    self.deps.catalog.as_ref(),
                    self.deps.profiles.as_ref(),
                    self.now(),
                )
            },
        )?;
        let prev_owner = self.env_owner_of(id);
        let prev_pref = self.deps.prefs.get(id);
        let prev_tag = self
            .deps
            .supplier_tags
            .as_ref()
            .and_then(|s| s.get(id))
            .filter(truthy);
        let current_proxy = existing["proxy_id"].as_str().unwrap_or("").to_owned();
        let target = requested
            .and_then(Value::as_str)
            .map(|s| trim(s).to_owned())
            .unwrap_or_else(|| current_proxy.clone());
        let changed = target != current_proxy;
        let url = proxy_for(
            self.deps.proxy_pool.as_deref(),
            &target,
            ProxyForOpts {
                owner: prev_owner.as_deref(),
                for_binding: changed,
                ..ProxyForOpts::default()
            },
        )?;
        let egress = self.egress_options_for(&target, prev_owner.as_deref());
        let mut tel_override = prev_pref["telemetry_enabled"].as_bool();
        if body
            .as_object()
            .is_some_and(|m| m.contains_key("telemetry_enabled"))
        {
            match parse_telemetry_enabled(body.get("telemetry_enabled")) {
                Ok(v) => tel_override = v,
                Err(_) => {
                    return Ok(fail(
                        400,
                        "invalid_request",
                        "telemetry_enabled 必须为布尔值或 null",
                    ));
                }
            }
        }
        let effective =
            resolve_effective_telemetry(tel_override, Some(&self.deps.prefs.get_config()));
        let seat = if changed {
            Some(self.claim_seat(&target, Some(id)).await?)
        } else {
            None
        };
        let ex_egress = existing
            .get("computer_profile")
            .and_then(|p| p.get("egress"));
        let existing_ip = if changed {
            None
        } else {
            normalize_explicit_ip(ex_egress.and_then(|e| e.get("request_ip_address")))
                .or_else(|| normalize_explicit_ip(ex_egress.and_then(|e| e.get("bound_ip"))))
        };
        let existing_geo = if changed {
            Value::Null
        } else {
            normalize_explicit_geo(ex_egress.and_then(|e| e.get("geo")))
        };
        let platform = explicit_platform(body.get("platform")).or_else(|| {
            explicit_platform(
                existing
                    .get("computer_profile")
                    .and_then(|p| p.get("platform")),
            )
        });
        let attempt: Result<Value, PanelError> = async {
            let explicit = normalize_explicit_ip(
                body.get("egress_ip")
                    .filter(|v| !v.is_null())
                    .or_else(|| body.get("request_ip_address")),
            )
            .or(existing_ip)
            .map(Value::from);
            let (geo, egress_ip) = self
                .proxy_geo_and_ip(&target, prev_owner.as_deref(), explicit.as_ref())
                .await;
            let candidate = (self.deps.id_gen)();
            let mut args = Map::new();
            if let Some(p) = platform {
                args.insert("platform".into(), Value::from(p));
            }
            let geo_arg = match normalize_explicit_geo(body.get("geo")) {
                Value::Null => existing_geo.clone(),
                g => g,
            };
            for (k, v) in [
                (
                    "boundIp",
                    egress_ip.clone().map_or(Value::Null, Value::from),
                ),
                (
                    "requestIp",
                    egress_ip.clone().map_or(Value::Null, Value::from),
                ),
                ("proxyGeo", geo),
                ("explicitGeo", geo_arg),
                ("fingerprintRev", Value::from(1)),
                ("telemetryEnabled", Value::Bool(effective)),
                ("telemetryMode", Value::from(telemetry_mode(tel_override))),
                ("account", identity_account(normalized.as_ref())),
            ] {
                args.insert(k.into(), v);
            }
            let identity = self.native_identity(&candidate, Value::Object(args))?;
            let name = body
                .get("name")
                .and_then(Value::as_str)
                .map(|n| crate::jsv::slice16(trim(n), 80))
                .filter(|n| !n.is_empty())
                .map(Value::from)
                .or_else(|| existing.get("name").filter(|v| truthy(v)).cloned())
                .or_else(|| prev_pref.get("display_name").filter(|v| truthy(v)).cloned())
                .unwrap_or_else(|| Value::from(id));
            let mut payload = Map::new();
            if identity.is_some() {
                payload.insert("id".into(), Value::from(candidate.as_str()));
            }
            payload.insert("name".into(), name);
            payload.insert("proxy_id".into(), Value::from(target.as_str()));
            payload.insert("proxy_url".into(), Value::from(url.as_str()));
            if let Some(e) = &egress {
                payload.insert("egress_options".into(), e.clone());
            }
            if existing["max_sessions_override"] == true {
                payload.insert("max_sessions".into(), existing["max_sessions"].clone());
            }
            if existing["concurrency_override"] != false
                && parse_concurrency(existing.get("max_concurrency")).is_some()
            {
                payload.insert(
                    "max_concurrency".into(),
                    existing["max_concurrency"].clone(),
                );
            }
            if method == "api_key" {
                payload.insert("auth_method".into(), Value::from("api_key"));
                payload.insert("api_key".into(), Value::from(api_key.as_str()));
            }
            if let Some(n) = &normalized {
                payload.insert("oauth_account".into(), oi::format_for_host(n));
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
            if identity.is_some() || tel_override.is_some() || !effective {
                payload.insert("telemetry_enabled".into(), Value::Bool(effective));
            }
            match self.deps.host.call("create", Value::Object(payload)).await {
                Ok(c) => Ok(c),
                Err(e) => {
                    if identity.is_some() {
                        self.deps.computers.remove_computer_dir(&candidate);
                    }
                    Err(e)
                }
            }
        }
        .await;
        drop(seat);
        let mut created = attempt?;
        let created_id = created.get("id").map(to_js_string).unwrap_or_default();
        let ident = self.deps.slot_sync.slot_identity(id);
        let pick = |k: &str| {
            prev_pref
                .get(k)
                .filter(|v| !v.is_null())
                .cloned()
                .or_else(|| {
                    ident
                        .as_ref()
                        .and_then(|i| i.get(k))
                        .filter(|v| !v.is_null())
                        .cloned()
                })
                .unwrap_or(Value::Null)
        };
        let mut carry = Map::new();
        carry.insert(
            "schedulable".into(),
            Value::Bool(prev_pref.get("schedulable") != Some(&Value::Bool(false))),
        );
        carry.insert("schedule_level".into(), prev_pref["schedule_level"].clone());
        carry.insert("display_name".into(), prev_pref["display_name"].clone());
        carry.insert("slot_code".into(), pick("slot_code"));
        carry.insert("slot_seq".into(), pick("slot_seq"));
        carry.insert(
            "telemetry_enabled".into(),
            tel_override.map_or(Value::Null, Value::Bool),
        );
        carry.insert("subscription_expires_at".into(), Value::Null);
        let imported_email = crate::view::gemini_email_of(&created).or_else(|| {
            normalized
                .as_ref()
                .and_then(|n| n.get("principal_email"))
                .filter(|v| truthy(v))
                .map(to_js_string)
        });
        let actor = req.identity.actor();
        crate::reconcile::cancel_pending_auto_stop(
            &self.reconcile_ctx(),
            id,
            &actor,
            "credential_reimport",
            imported_email.as_deref(),
            prev_owner.clone(),
            true,
        );
        if created_id != id {
            let mut release_attempted = false;
            let swap: Result<(), PanelError> = async {
                let mut off = carry.clone();
                off.insert("schedulable".into(), Value::Bool(false));
                let _ = self.deps.prefs.patch(&created_id, &off);
                if let (Some(o), Some(owners)) = (&prev_owner, self.deps.owners.as_ref()) {
                    owners.set_owner(&created_id, Some(o));
                }
                if let (Some(t), Some(s)) = (&prev_tag, self.deps.supplier_tags.as_ref()) {
                    s.set(&created_id, Some(t));
                }
                if existing.get("auth_method").and_then(Value::as_str) != Some("api_key")
                    && let Some(sub) = self.deps.subscription.as_ref()
                {
                    release_attempted = true;
                    sub.release_environment(id, true, false).await?;
                }
                self.deps
                    .host
                    .call("delete", obj([("id", Value::from(id))]))
                    .await?;
                Ok(())
            }
            .await;
            if let Err(err) = swap {
                let mut replacement_deleted = false;
                if let Ok(remaining) = self
                    .deps
                    .host
                    .call("get", obj([("id", Value::from(id))]))
                    .await
                    && remaining.get("id").and_then(Value::as_str) == Some(id)
                    && self
                        .deps
                        .host
                        .call("delete", obj([("id", Value::from(created_id.as_str()))]))
                        .await
                        .is_ok()
                {
                    replacement_deleted = true;
                }
                if replacement_deleted {
                    self.deps.computers.remove_computer_dir(&created_id);
                    if let Some(o) = self.deps.owners.as_ref() {
                        o.remove(&created_id);
                    }
                    self.deps.prefs.remove(&created_id);
                    if let Some(s) = self.deps.supplier_tags.as_ref() {
                        s.set(&created_id, None);
                    }
                    self.deps.scheduler.clear_restriction(&created_id).await;
                }
                if release_attempted && let Some(sub) = self.deps.subscription.as_ref() {
                    let _ = sub.ensure_environment_seat(id, &Value::Null).await;
                }
                self.deps.scheduler.invalidate_catalog_cache();
                return Err(err);
            }
            self.deps.computers.remove_computer_dir(id);
            if let Some(o) = self.deps.owners.as_ref() {
                o.remove(id);
            }
            self.deps.prefs.remove(id);
            if let Some(s) = self.deps.supplier_tags.as_ref() {
                s.set(id, None);
            }
            self.deps.scheduler.clear_restriction(id).await;
        }
        let _ = self.deps.prefs.patch(&created_id, &carry);
        if method == "oauth"
            && let Some(sub) = self.deps.subscription.as_ref()
            && sub.ensure_environment_seat(&created_id, &created).await
        {
            created = self
                .deps
                .host
                .call("get", obj([("id", Value::from(created_id.as_str()))]))
                .await?;
        }
        if created_id != id {
            self.deps.slot_sync.lifecycle_event(obj([
                ("fn", Value::from("migrateGeminiSlot")),
                ("oldRawId", Value::from(id)),
                ("newRawId", Value::from(created_id.as_str())),
                (
                    "email",
                    imported_email.clone().map_or(Value::Null, Value::from),
                ),
            ]));
        } else {
            self.deps.scheduler.credential_replaced(id).await;
            let mut opts = Map::new();
            opts.insert("loaded".into(), Value::Bool(true));
            opts.insert(
                "ownerUserId".into(),
                prev_owner.clone().map_or(Value::Null, Value::from),
            );
            opts.insert(
                "loadSource".into(),
                Value::from(if method == "api_key" {
                    "gemini_api_key_reimport"
                } else {
                    "gemini_oauth_reimport"
                }),
            );
            opts.insert("actor".into(), Value::from(actor.as_str()));
            self.deps
                .slot_sync
                .sync_slot_and_lifecycle(&created, &Value::Object(opts));
        }
        self.deps.scheduler.invalidate_catalog_cache();
        self.deps.scheduler.sync_config_now("gemini_import").await;
        let view = self.to_env_view(
            &created,
            ToEnvOpts {
                owner_user_id: Some(prev_owner),
                ..ToEnvOpts::default()
            },
        )?;
        let mut m = view.as_object().cloned().unwrap_or_default();
        m.insert("replaced_id".into(), Value::from(id));
        Ok(ok(Value::Object(m)))
    }
}
