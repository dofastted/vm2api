//! `PATCH /api/panel/gemini/environments/:id` (routes.mjs:5135-5443): one request that may move
//! the proxy, change concurrency / telemetry, owner, supplier tag and prefs, with rollback of
//! every host change and metadata write when a later step fails (and the environment kept off
//! when the rollback itself is uncertain).

use super::GeminiPanel;
use super::envs::ToEnvOpts;
use super::proxy::normalize_explicit_geo;
use crate::answer::{PanelAnswer, fail, fail_code, obj, ok};
use crate::envview::{ProxyForOpts, parse_concurrency, proxy_for};
use crate::error::PanelError;
use crate::jsv::{to_js_string, trim, truthy};
use crate::prefs::{
    normalize_subscription_account_key, parse_display_name, parse_schedule_level,
    parse_subscription_expires_at, parse_telemetry_enabled, parse_weight,
    resolve_effective_telemetry,
};
use crate::reconcile::gemini_slot_id;
use crate::request::PanelRequest;
use serde_json::{Map, Value};
use std::sync::Arc;

fn telemetry_mode(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "inherit",
    }
}

pub(super) fn capacity_patch(id: &str, body: &Value) -> Result<Option<Value>, PanelAnswer> {
    let mut payload = obj([("id", Value::from(id))]);
    let mut changed = false;
    for key in ["max_concurrency", "max_sessions"] {
        let Some(value) = body.get(key) else { continue };
        if !value.is_null() {
            let valid = if key == "max_concurrency" {
                parse_concurrency(Some(value)).is_some()
            } else {
                value
                    .as_f64()
                    .is_some_and(|n| (1.0..=256.0).contains(&n) && n.fract() == 0.)
            };
            if !valid {
                return Err(fail(
                    400,
                    "gemini_invalid_concurrency",
                    "并发须为 1–64 的整数，会话位须为 1–256 的整数",
                ));
            }
        }
        changed = true;
        payload[key] = value.clone();
    }
    Ok(changed.then_some(payload))
}

impl GeminiPanel {
    pub(super) async fn patch_environment(
        self: &Arc<Self>,
        req: &PanelRequest,
        id: &str,
    ) -> Result<PanelAnswer, PanelError> {
        let body = req.read_body(16 * 1024)?;
        let Some(b) = body.as_object() else {
            return Ok(fail(400, "invalid_request", "无效的配置请求"));
        };
        let mut pref_patch = Map::new();
        if b.contains_key("name") {
            match parse_display_name(b.get("name")) {
                Ok(v) => {
                    pref_patch.insert("display_name".into(), v.map_or(Value::Null, Value::from));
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
                    pref_patch.insert("schedule_level".into(), v.map_or(Value::Null, Value::from));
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
                    pref_patch.insert("weight".into(), v.map_or(Value::Null, Value::from));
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
            pref_patch.insert("schedulable".into(), Value::Bool(s));
        }
        let mut telemetry: Option<Option<bool>> = None;
        if b.contains_key("telemetry_enabled") {
            match parse_telemetry_enabled(b.get("telemetry_enabled")) {
                Ok(v) => {
                    telemetry = Some(v);
                    pref_patch.insert(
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
                    pref_patch.insert(
                        "subscription_expires_at".into(),
                        v.map_or(Value::Null, Value::from),
                    );
                }
                Err(msg) => return Ok(fail(400, "invalid_subscription_expires_at", msg)),
            }
        }
        let capacity = match capacity_patch(id, &body) {
            Ok(v) => v,
            Err(err) => return Ok(err),
        };
        let owner_change = match self.body_owner(&body) {
            Ok(o) => o,
            Err(answer) => return Ok(answer),
        };
        let next_owner = match &owner_change {
            Some(o) => o.clone(),
            None => self.env_owner_of(id),
        };
        // Validate the complete request before any host or metadata mutation.
        if let Err(e) = crate::supplier::parse_tag_input(
            &body,
            next_owner.as_deref(),
            self.afo_default_source(),
            self.now(),
        ) {
            return Ok(fail(e.status, e.code, e.message));
        }
        let mut next_proxy: Option<String> = None;
        if let Some(p) = b
            .get("proxy_id")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
        {
            let p = trim(&to_js_string(p)).to_owned();
            if !super::valid_id(&p) {
                return Ok(fail_code(400, "gemini_invalid_proxy_id"));
            }
            next_proxy = Some(p);
        }
        let current = self
            .deps
            .host
            .call("get", obj([("id", Value::from(id))]))
            .await?;
        if has_sub {
            let key = if pref_patch
                .get("subscription_expires_at")
                .is_some_and(truthy)
            {
                normalize_subscription_account_key(
                    crate::view::gemini_email_of(&current)
                        .map(Value::from)
                        .as_ref(),
                )
            } else {
                None
            };
            pref_patch.insert(
                "subscription_expires_account".into(),
                key.map_or(Value::Null, Value::from),
            );
        }
        let previous_owner = self.env_owner_of(id);
        let previous_prefs = self.deps.prefs.get(id);
        let previous_tag = self
            .deps
            .supplier_tags
            .as_ref()
            .and_then(|s| s.get(id))
            .filter(truthy);
        let current_proxy = current
            .get("proxy_id")
            .map(to_js_string)
            .unwrap_or_default();
        let proxy_changed = next_proxy.as_ref().is_some_and(|p| *p != current_proxy);
        let mut proxy_payload: Option<Map<String, Value>> = None;
        let mut synced: Option<(Value, Value, Option<String>, bool)> = None;
        let mut backfilled: Option<Value> = None;
        let mut seat = None;
        let explicit_geo = normalize_explicit_geo(b.get("geo"));
        if proxy_changed {
            let np = next_proxy.clone().unwrap_or_default();
            let url = proxy_for(
                self.deps.proxy_pool.as_deref(),
                &np,
                ProxyForOpts {
                    owner: next_owner.as_deref(),
                    for_binding: true,
                    ..ProxyForOpts::default()
                },
            )?;
            let egress = self.egress_options_for(&np, next_owner.as_deref());
            seat = Some(self.claim_seat(&np, Some(id)).await?);
            let identity = self.deps.identity.clone();
            let existing = current
                .get("computer_profile")
                .filter(|p| truthy(p))
                .cloned()
                .or_else(|| identity.as_ref().and_then(|i| i.read_profile(id)));
            let explicit_ip = b
                .get("egress_ip")
                .filter(|v| !v.is_null())
                .or_else(|| b.get("request_ip_address"));
            if let Some(profile) = existing {
                let (geo, ip) = self
                    .proxy_geo_and_ip(&np, next_owner.as_deref(), explicit_ip)
                    .await;
                let dir = identity.as_ref().is_some_and(|i| i.computer_dir_exists(id));
                let args = obj([
                    ("computerDir", Value::Bool(dir)),
                    ("existingProfile", profile),
                    ("requestIp", ip.clone().map_or(Value::Null, Value::from)),
                    ("proxyGeo", geo.clone()),
                    ("explicitGeo", explicit_geo.clone()),
                    ("fallbackSeed", Value::from(id)),
                    ("persist", Value::Bool(false)),
                ]);
                let net = match identity.as_ref() {
                    Some(i) => i.sync_network(id, &args)?,
                    None => Value::Null,
                };
                synced = Some((net, geo, ip, dir));
            } else if identity.as_ref().is_some_and(|i| i.must_build()) {
                let Some(i) = identity.as_ref().filter(|i| i.can_build()) else {
                    return Err(PanelError::host("gemini_computer_unavailable", 503));
                };
                let (geo, ip) = self
                    .proxy_geo_and_ip(&np, next_owner.as_deref(), explicit_ip)
                    .await;
                let tel = if telemetry.is_some() {
                    telemetry.flatten()
                } else {
                    previous_prefs["telemetry_enabled"].as_bool()
                };
                let eff = resolve_effective_telemetry(tel, Some(&self.deps.prefs.get_config()));
                let args = obj([
                    ("boundIp", ip.clone().map_or(Value::Null, Value::from)),
                    ("requestIp", ip.map_or(Value::Null, Value::from)),
                    ("proxyGeo", geo),
                    ("explicitGeo", explicit_geo.clone()),
                    ("fingerprintRev", Value::from(1)),
                    ("telemetryEnabled", Value::Bool(eff)),
                    ("telemetryMode", Value::from(telemetry_mode(tel))),
                    (
                        "account",
                        current
                            .get("account")
                            .filter(|a| truthy(a))
                            .cloned()
                            .unwrap_or_else(crate::jsv::empty),
                    ),
                ]);
                backfilled = Some(i.create(id, &args)?);
            }
            let identity_sync = synced
                .as_ref()
                .map(|(n, ..)| n.clone())
                .filter(truthy)
                .or_else(|| backfilled.clone());
            let mut p = Map::new();
            p.insert("id".into(), Value::from(id));
            p.insert(
                "previous_proxy_id".into(),
                current.get("proxy_id").cloned().unwrap_or(Value::Null),
            );
            p.insert("proxy_id".into(), Value::from(np.as_str()));
            p.insert("proxy_url".into(), Value::from(url));
            if let Some(e) = egress {
                p.insert("egress_options".into(), e);
            }
            if let Some(sync) = identity_sync {
                p.insert(
                    "computer_profile".into(),
                    sync.get("profile").cloned().unwrap_or(Value::Null),
                );
                p.insert(
                    "system_files".into(),
                    sync.get("systemFiles").cloned().unwrap_or(Value::Null),
                );
            }
            proxy_payload = Some(p);
        }
        let global = self.deps.prefs.get_config();
        let prev_tel = previous_prefs["telemetry_enabled"].as_bool();
        let prev_eff = resolve_effective_telemetry(prev_tel, Some(&global));
        let next_eff = match telemetry {
            Some(t) => resolve_effective_telemetry(t, Some(&global)),
            None => prev_eff,
        };
        let mut host_env = current.clone();
        let (mut proxy_attempted, mut conc_attempted, mut tel_attempted, mut meta_attempted) =
            (false, false, false, false);
        if proxy_changed || capacity.is_some() {
            let _ = self
                .deps
                .prefs
                .patch(id, &single("schedulable", Value::Bool(false)));
        }
        let steps: Result<(), PanelError> = async {
            if let Some(p) = proxy_payload.take() {
                proxy_attempted = true;
                host_env = self.deps.host.call("proxy-bind", Value::Object(p)).await?;
                seat.take();
            }
            if let Some(payload) = &capacity {
                conc_attempted = true;
                host_env = self
                    .deps
                    .host
                    .call("concurrency-set", payload.clone())
                    .await?;
            }
            if let Some(t) = telemetry {
                tel_attempted = true;
                host_env = self
                    .deps
                    .host
                    .call(
                        "telemetry-set",
                        obj([
                            ("id", Value::from(id)),
                            ("telemetry_enabled", Value::Bool(next_eff)),
                            ("telemetry_mode", Value::from(telemetry_mode(t))),
                        ]),
                    )
                    .await?;
            }
            meta_attempted = true;
            if let Some(s) = self.deps.supplier_tags.as_ref() {
                let _ =
                    s.apply_from_body(id, &body, next_owner.as_deref(), self.afo_default_source());
            }
            let mut merged = previous_prefs.as_object().cloned().unwrap_or_default();
            merged.insert(
                "unschedulable".into(),
                self.deps.prefs.get(id)["unschedulable"].clone(),
            );
            if proxy_changed || pref_patch.get("schedulable") == Some(&Value::Bool(true)) {
                merged.insert("unschedulable".into(), Value::Null);
            }
            for (k, v) in &pref_patch {
                merged.insert(k.clone(), v.clone());
            }
            self.deps.prefs.patch(id, &merged).map_err(prefs_err)?;
            if let (Some(o), Some(owners)) = (&owner_change, self.deps.owners.as_ref()) {
                match o {
                    Some(n) => owners.set_owner(id, Some(n)),
                    None => owners.remove(id),
                }
            }
            let next_tag_after = self.deps.supplier_tags.as_ref().and_then(|s| s.get(id));
            crate::supplier::apply_supplier_default_schedule_level(
                &self.deps.prefs,
                id,
                previous_tag.as_ref(),
                previous_owner.as_deref(),
                next_tag_after.as_ref(),
                next_owner.as_deref(),
                Some(&body),
            );
            if let (Some((net, geo, ip, true)), Some(i)) = (&synced, self.deps.identity.as_ref())
                && truthy(net)
            {
                let args = obj([
                    ("computerDir", Value::Bool(true)),
                    (
                        "existingProfile",
                        net.get("profile").cloned().unwrap_or(Value::Null),
                    ),
                    ("requestIp", ip.clone().map_or(Value::Null, Value::from)),
                    ("proxyGeo", geo.clone()),
                    ("explicitGeo", explicit_geo.clone()),
                    ("fallbackSeed", Value::from(id)),
                    ("persist", Value::Bool(true)),
                ]);
                let _ = i.sync_network(id, &args);
            }
            Ok(())
        }
        .await;
        drop(seat);
        if let Err(err) = steps {
            // A transport error may arrive after the host applied a change: restore the old
            // configuration, and keep the account off if that is uncertain.
            let _ = self
                .deps
                .prefs
                .patch(id, &single("schedulable", Value::Bool(false)));
            let mut restored = true;
            if proxy_attempted {
                let back = self.bound_proxy(
                    &current_proxy,
                    ProxyForOpts {
                        owner: previous_owner.as_deref(),
                        for_binding: true,
                        ..ProxyForOpts::default()
                    },
                );
                let res = match back {
                    Ok(target) => {
                        let mut p = Map::new();
                        p.insert("id".into(), Value::from(id));
                        p.insert(
                            "previous_proxy_id".into(),
                            next_proxy.clone().map_or(Value::Null, Value::from),
                        );
                        p.extend(target);
                        self.deps
                            .host
                            .call("proxy-bind", Value::Object(p))
                            .await
                            .map(|_| ())
                    }
                    Err(e) => Err(e),
                };
                if res.is_err() {
                    restored = false;
                }
            }
            if backfilled.is_some() {
                self.deps.computers.remove_computer_dir(id);
            }
            if conc_attempted {
                let mut undo = obj([("id", Value::from(id))]);
                for (field, marker) in [
                    ("max_concurrency", "concurrency_override"),
                    ("max_sessions", "max_sessions_override"),
                ] {
                    if capacity.as_ref().is_some_and(|p| p.get(field).is_some()) {
                        let own = current[marker]
                            .as_bool()
                            .unwrap_or(field == "max_concurrency");
                        undo[field] = if own {
                            current[field].clone()
                        } else {
                            Value::Null
                        };
                    }
                }
                let res = self.deps.host.call("concurrency-set", undo).await;
                if res.is_err() {
                    restored = false;
                }
            }
            if tel_attempted {
                let res = self
                    .deps
                    .host
                    .call(
                        "telemetry-set",
                        obj([
                            ("id", Value::from(id)),
                            ("telemetry_enabled", Value::Bool(prev_eff)),
                            ("telemetry_mode", Value::from(telemetry_mode(prev_tel))),
                        ]),
                    )
                    .await;
                if res.is_err() {
                    restored = false;
                }
            }
            if meta_attempted {
                if let Some(owners) = self.deps.owners.as_ref() {
                    match &previous_owner {
                        Some(o) => owners.set_owner(id, Some(o)),
                        None => owners.remove(id),
                    }
                }
                if let Some(s) = self.deps.supplier_tags.as_ref() {
                    s.set(id, previous_tag.as_ref());
                }
            }
            let mut merged = previous_prefs.as_object().cloned().unwrap_or_default();
            merged.insert(
                "unschedulable".into(),
                self.deps.prefs.get(id)["unschedulable"].clone(),
            );
            if !restored {
                merged.insert("schedulable".into(), Value::Bool(false));
            }
            let _ = self.deps.prefs.patch(id, &merged);
            self.deps.scheduler.invalidate_catalog_cache();
            return Err(err);
        }
        if pref_patch.get("schedulable") == Some(&Value::Bool(true)) {
            self.deps.scheduler.clear_permanent_ban(id).await;
        }
        if pref_patch.contains_key("display_name") {
            let name = pref_patch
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
        if pref_patch.contains_key("schedulable") {
            let now = self.deps.prefs.resolved(id);
            let healthy = now.get("schedulable") != Some(&Value::Bool(false))
                && !now.get("unschedulable").is_some_and(truthy);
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
        self.deps.scheduler.invalidate_catalog_cache();
        self.deps.scheduler.sync_config_now("gemini_patch").await;
        let view = self.to_env_view(
            &host_env,
            ToEnvOpts {
                id: Some(id),
                owner_user_id: Some(next_owner),
                ..ToEnvOpts::default()
            },
        )?;
        Ok(ok(view))
    }
}

fn single(k: &str, v: Value) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(k.to_owned(), v);
    m
}

fn prefs_err(e: crate::prefs::PrefsError) -> PanelError {
    crate::gemini_host::GeminiError::with_message(e.code, 400, &e.message).into()
}
