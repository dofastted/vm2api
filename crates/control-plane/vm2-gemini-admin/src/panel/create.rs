use super::GeminiPanel;
use super::envs::ToEnvOpts;
use super::proxy::{normalize_explicit_geo, normalize_explicit_ip, proxy_slash24};
use crate::answer::{PanelAnswer, fail, fail_code, obj, ok};
use crate::envview::{EnvViewInput, ProxyForOpts, environment_view, parse_concurrency, proxy_for};
use crate::error::PanelError;
use crate::inventory::normalize_owner_id;
use crate::jsv::{to_js_string, trim, truthy};
use crate::oauth_import as oi;
use crate::prefs::{parse_telemetry_enabled, resolve_effective_telemetry};
use crate::request::PanelRequest;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

fn telemetry_mode(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "inherit",
    }
}

fn explicit_platform(v: Option<&Value>) -> Option<&'static str> {
    match trim(v?.as_str()?).to_lowercase().as_str() {
        "windows" | "win" | "win32" => Some("windows"),
        "linux" => Some("linux"),
        _ => None,
    }
}

pub(super) fn pick_auto_proxy(
    pool: &dyn crate::collab::ProxyPoolView,
    owner: Option<&str>,
    allow_platform_fallback: bool,
    counts: &HashMap<String, usize>,
    ips: &mut HashSet<String>,
    subnets: &HashSet<String>,
    limit: usize,
) -> Option<String> {
    use vm2_slot::exit::{ProxySeats, ProxyState, public_vm_seats};
    let owner = normalize_owner_id(owner);
    let dedicated = pool.degraded_pool_ids()?;
    let mut pick = |target: Option<&str>| {
        let rows = pool.proxies(target);
        let allowed_host = |host: &str| {
            crate::envview::is_allowed_proxy_host(host)
                || (target.is_none()
                    && matches!(host, "127.0.0.1" | "localhost")
                    && !crate::envview::loopback_proxy_host().is_empty())
        };
        let used = |id: &str| counts.get(id).copied().unwrap_or(0);
        if limit <= 1 {
            for row in &rows {
                if used(row["id"].as_str().unwrap_or_default()) > 0
                    && let Some(ip) = row_ip(row)
                {
                    ips.insert(ip);
                }
            }
        }
        rows.iter()
            .filter_map(|row| {
                let id = row["id"].as_str()?;
                let seats = ProxySeats::new(used(id), limit as f64);
                if !super::valid_id(id)
                    || normalize_owner_id(row["owner_user_id"].as_str()).as_deref() != target
                    || row["host"].as_str().is_some_and(|host| !allowed_host(host))
                    || row["scheme"]
                        .as_str()
                        .is_some_and(|s| !matches!(s, "socks5" | "socks5h" | "http"))
                    || (seats.limit == 1
                        && (row_ip(row).is_some_and(|ip| ips.contains(&ip))
                            || proxy_slash24(row).is_some_and(|net| subnets.contains(&net))))
                {
                    return None;
                }
                let rank = ProxyState::from_public(row).auto_rank(
                    seats,
                    dedicated.iter().any(|d| d == id),
                    0,
                    public_vm_seats(row).used,
                )?;
                Some((rank, id))
            })
            .min()
            .map(|(_, id)| id.to_owned())
    };
    if let Some(o) = owner.as_deref() {
        let own = pick(Some(o));
        if own.is_some() || !allow_platform_fallback {
            return own;
        }
    }
    pick(None)
}

pub(super) fn canonical_ip(ip: &str) -> String {
    let s = trim(ip).trim_matches(['[', ']']);
    s.parse::<std::net::IpAddr>()
        .map_or_else(|_| s.to_lowercase(), |addr| addr.to_string())
}

pub(super) fn row_ip(row: &Value) -> Option<String> {
    [row.get("geo_ip"), row.pointer("/geo/ip")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(canonical_ip)
        .find(|ip| !ip.is_empty())
}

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
        if oi::requests_api_key(&body, false) {
            return Ok(crate::error::host_fail("gemini_api_key_retired"));
        }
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
        let mut auto = None;
        if proxy_id.is_empty() && body.get("auto_allocate_proxy") == Some(&Value::Bool(true)) {
            let hold = self.reserve_auto_proxy(owner.as_deref()).await?;
            proxy_id.clone_from(&hold.proxy_id);
            auto = Some(hold);
        }
        self.create_inner(req, &body, &name, &method, owner, &proxy_id, auto)
            .await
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
        auto: Option<super::proxy::SeatHold>,
    ) -> Result<PanelAnswer, PanelError> {
        if name.is_empty()
            || crate::jsv::len16(name) > 80
            || !super::valid_id(proxy_id)
            || method != "oauth"
        {
            return Ok(fail_code(400, "gemini_invalid_environment"));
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
        if has_import && normalized.is_none() {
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
            && let Err(e) =
                crate::supplier::parse_tag_input(body, owner.as_deref(), "manual", self.now())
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
        let seat = match auto {
            Some(hold) => hold,
            None => self.claim_seat(proxy_id, None).await?,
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
        seat.record_ip(egress_ip.as_deref())?;
        self.check_binding(proxy_id, owner.as_deref(), &url)?;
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
                .apply_from_body(&created_id, body, owner.as_deref(), "manual")
                .ok()
                .flatten();
            if body.get("schedule_level").is_none()
                && let Some(level) = saved_supplier
                    .as_ref()
                    .and_then(|tag| s.default_schedule_level_for(tag))
            {
                let mut patch = Map::new();
                patch.insert("schedule_level".into(), Value::from(level));
                self.deps
                    .prefs
                    .patch(&created_id, &patch)
                    .map_err(super::patch::prefs_err)?;
            }
        }
        if let Some(sub) = self.deps.subscription.as_ref()
            && sub.ensure_environment_seat(&created_id, &created).await
        {
            created = self
                .deps
                .host
                .call("get", obj([("id", Value::from(created_id.as_str()))]))
                .await?;
        }
        let source = if normalized.is_some() {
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
        if created["onboarding"]["status"] == "pending" {
            self.start_onboarding(&created_id);
        }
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
        if oi::requests_api_key(&body, true) {
            return Ok(crate::error::host_fail("gemini_api_key_retired"));
        }
        if body
            .get("auth_method")
            .is_some_and(|v| !v.is_null() && to_js_string(v) != "oauth")
        {
            return Ok(fail_code(400, "gemini_invalid_environment"));
        }
        let imported = oi::extract_import_candidate(&body, true).unwrap_or(Value::Null);
        let normalized = match oi::normalize_import(
            &imported,
            oi::account_index_of(body.get("oauth_account_index")),
        ) {
            Some(n) => Some(n),
            None => return Ok(crate::error::host_fail("gemini_oauth_import_invalid")),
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
        let needs_seat = changed || existing["auth_state"] == "disabled";
        let url = proxy_for(
            self.deps.proxy_pool.as_deref(),
            &target,
            ProxyForOpts {
                owner: prev_owner.as_deref(),
                for_binding: needs_seat,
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
        let seat = if needs_seat {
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
            if needs_seat {
                self.check_binding(&target, prev_owner.as_deref(), &url)?;
            }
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
                    self.deps.scheduler.credential_replaced(&created_id).await;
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
            self.test_runs.invalidate(id);
            self.deps.scheduler.credential_replaced(id).await;
        }
        let _ = self.deps.prefs.patch(&created_id, &carry);
        if let Some(sub) = self.deps.subscription.as_ref()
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
            self.test_runs.invalidate(id);
            self.deps.scheduler.credential_replaced(id).await;
            let mut opts = Map::new();
            opts.insert("loaded".into(), Value::Bool(true));
            opts.insert(
                "ownerUserId".into(),
                prev_owner.clone().map_or(Value::Null, Value::from),
            );
            opts.insert("loadSource".into(), Value::from("gemini_oauth_reimport"));
            opts.insert("actor".into(), Value::from(actor.as_str()));
            self.deps
                .slot_sync
                .sync_slot_and_lifecycle(&created, &Value::Object(opts));
        }
        self.deps.scheduler.invalidate_catalog_cache();
        self.deps.scheduler.sync_config_now("gemini_import").await;
        if created["onboarding"]["status"] == "pending" {
            self.start_onboarding(&created_id);
        }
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
