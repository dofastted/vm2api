//! OAuth re-authorization of an environment (routes.mjs:7405-7578): `PUT .../authorization`
//! with a refresh token over the same or a new proxy. Legacy `POST .../authorization` and OAuth
//! authorization-code exchange were removed in v179 in favour of agy terminal login.

use super::GeminiPanel;
use super::envs::ToEnvOpts;
use super::proxy::{normalize_explicit_geo, normalize_explicit_ip};
use crate::answer::{fail, fail_code, obj, ok};
use crate::envview::{EnvViewInput, ProxyForOpts, environment_view, proxy_for, sha256_hex};
use crate::error::PanelError;
use crate::jsv::{to_js_string, trim, truthy};
use crate::oauth_import as oi;
use crate::request::PanelRequest;
use serde_json::{Map, Value};
use std::sync::Arc;

impl GeminiPanel {
    fn bare_view(&self, raw: &Value, id: &str) -> Result<Value, PanelError> {
        let input = EnvViewInput {
            id: Some(id),
            ..EnvViewInput::bare(
                self.deps.catalog.as_ref(),
                self.deps.profiles.as_ref(),
                self.now(),
            )
        };
        environment_view(raw, &input)
    }

    fn put_target(
        m: &mut Map<String, Value>,
        url: &str,
        egress: &Option<Value>,
        bound_ip: &Option<String>,
    ) {
        m.insert("proxy_url".into(), Value::from(url));
        m.insert("proxy_sha256".into(), Value::from(sha256_hex(url)));
        if let Some(e) = egress {
            m.insert("egress_options".into(), e.clone());
        }
        if let Some(ip) = bound_ip {
            m.insert("request_ip_address".into(), Value::from(ip.as_str()));
        }
    }

    /// `boundIp = egressIp || computer_profile.egress.request_ip_address || null`.
    fn bound_ip(raw: &Value, egress_ip: Option<String>) -> Option<String> {
        egress_ip.or_else(|| {
            raw.get("computer_profile")
                .and_then(|p| p.get("egress"))
                .and_then(|e| e.get("request_ip_address"))
                .filter(|v| truthy(v))
                .map(to_js_string)
        })
    }

    /// `PUT /environments/:id/authorization` (RT re-authorization only; v179 removed legacy
    /// `POST /environments/:id/authorization` and OAuth code exchange in favour of agy terminal
    /// login, returning HTTP 404 for `POST` and 400 for non-RT `PUT` payloads).
    pub(super) async fn authorization_route(
        self: &Arc<Self>,
        req: &PanelRequest,
        id: &str,
    ) -> Result<crate::answer::PanelAnswer, PanelError> {
        if req.method != "PUT" {
            return Ok(fail_code(404, "not_found"));
        }
        let body = req.read_body(64 * 1024)?;
        if oi::requests_api_key(&body, true) {
            return Ok(crate::error::host_fail("gemini_api_key_retired"));
        }
        if oi::has_import_input(&body) {
            return self.reauthorize_rt(req, id, &body).await;
        }
        Ok(fail(
            400,
            "gemini_oauth_import_invalid",
            "请提供有效的 Refresh Token (1//...) 或包含 Refresh Token 的原始凭据 JSON",
        ))
    }

    /// The common tail of a successful (re)authorization.
    async fn finish_authorization(
        self: &Arc<Self>,
        req: &PanelRequest,
        id: &str,
        mut completed: Value,
        owner: Option<String>,
        load_source: &str,
        import: Option<&Value>,
    ) -> Result<crate::answer::PanelAnswer, PanelError> {
        if let Some(sub) = self.deps.subscription.as_ref()
            && sub.ensure_environment_seat(id, &completed).await
        {
            completed = self
                .deps
                .host
                .call("get", obj([("id", Value::from(id))]))
                .await?;
        }
        let actor = req.identity.actor();
        let import_email = import
            .and_then(|i| i.get("principal_email"))
            .filter(|v| truthy(v))
            .map(to_js_string);
        let email = crate::view::gemini_email_of(&completed).or_else(|| import_email.clone());
        crate::reconcile::cancel_pending_auto_stop(
            &self.reconcile_ctx(),
            id,
            &actor,
            "reauthorized",
            email.as_deref(),
            owner.clone(),
            true,
        );
        let mut opts = Map::new();
        opts.insert("loaded".into(), Value::Bool(true));
        opts.insert(
            "ownerUserId".into(),
            owner.clone().map_or(Value::Null, Value::from),
        );
        opts.insert("loadSource".into(), Value::from(load_source));
        opts.insert("actor".into(), Value::from(actor.as_str()));
        if let Some(e) = import_email {
            opts.insert("fallbackEmail".into(), Value::from(e));
        }
        self.deps
            .slot_sync
            .sync_slot_and_lifecycle(&completed, &Value::Object(opts));
        self.deps.catalog_sync.sync_discovered_models(&completed);
        self.test_runs.invalidate(id);
        self.deps.scheduler.credential_replaced(id).await;
        self.deps.scheduler.invalidate_catalog_cache();
        self.deps
            .scheduler
            .sync_config_now("gemini_reauthorize")
            .await;
        if completed["onboarding"]["status"] == "pending" {
            self.start_onboarding(id);
        }
        let view = if import.is_some() {
            self.to_env_view(
                &completed,
                ToEnvOpts {
                    id: Some(id),
                    owner_user_id: Some(owner),
                    ..ToEnvOpts::default()
                },
            )?
        } else {
            self.to_env_view(&completed, ToEnvOpts::default())?
        };
        Ok(ok(view))
    }

    /// RT re-authorization (`PUT .../authorization` with an import payload).
    async fn reauthorize_rt(
        self: &Arc<Self>,
        req: &PanelRequest,
        id: &str,
        body: &Value,
    ) -> Result<crate::answer::PanelAnswer, PanelError> {
        let candidate = oi::extract_import_candidate(body, true).unwrap_or(Value::Null);
        let index = oi::account_index_of(body.get("oauth_account_index"));
        let normalized = oi::normalize_import(&candidate, index);
        let Some(normalized) = normalized.filter(|n| n.get("refresh_token").is_some_and(truthy))
        else {
            return Ok(fail(
                400,
                "gemini_oauth_import_invalid",
                "请提供有效的 Refresh Token (1//...) 或包含 Refresh Token 的原始凭据 JSON",
            ));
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
        let env = self.bare_view(&raw, id)?;
        if env.get("auth_method").and_then(Value::as_str) != Some("oauth") {
            return Ok(fail(
                409,
                "gemini_terminal_requires_oauth",
                "仅 OAuth 类型的 Gemini 环境支持 RT 重新授权",
            ));
        }
        let owner = self.env_owner_of(id);
        let current = env["proxy_id"].as_str().unwrap_or("").to_owned();
        let target = requested
            .and_then(Value::as_str)
            .map(|s| trim(s).to_owned())
            .unwrap_or_else(|| current.clone());
        let changed = target != current;
        let url = proxy_for(
            self.deps.proxy_pool.as_deref(),
            &target,
            ProxyForOpts {
                owner: owner.as_deref(),
                for_binding: changed,
                ..ProxyForOpts::default()
            },
        )?;
        let egress = self.egress_options_for(&target, owner.as_deref());
        let explicit_ip = body
            .get("egress_ip")
            .filter(|v| !v.is_null())
            .or_else(|| body.get("request_ip_address"));
        let explicit_geo = normalize_explicit_geo(body.get("geo"));
        let identity = self.deps.identity.clone();
        let mut synced: Option<(Value, Value, Option<String>, bool)> = None;
        let mut backfilled: Option<Value> = None;
        let seat = if changed {
            Some(self.claim_seat(&target, Some(id)).await?)
        } else {
            None
        };
        let attempt: Result<Value, PanelError> = async {
            let (geo, egress_ip) = if changed {
                self.proxy_geo_and_ip(&target, owner.as_deref(), explicit_ip)
                    .await
            } else {
                self.proxy_geo_and_ip_static(&target, owner.as_deref(), explicit_ip)
            };
            let bound = if changed {
                egress_ip
            } else {
                Self::bound_ip(&raw, egress_ip)
            };
            if changed {
                let existing = raw
                    .get("computer_profile")
                    .filter(|p| truthy(p))
                    .cloned()
                    .or_else(|| identity.as_ref().and_then(|i| i.read_profile(id)));
                if let Some(profile) = existing {
                    let dir = identity.as_ref().is_some_and(|i| i.computer_dir_exists(id));
                    let args = obj([
                        ("computerDir", Value::Bool(dir)),
                        ("existingProfile", profile),
                        ("requestIp", bound.clone().map_or(Value::Null, Value::from)),
                        ("proxyGeo", geo.clone()),
                        ("explicitGeo", explicit_geo.clone()),
                        ("fallbackSeed", Value::from(id)),
                        ("persist", Value::Bool(false)),
                    ]);
                    let net = match identity.as_ref() {
                        Some(i) => i.sync_network(id, &args)?,
                        None => Value::Null,
                    };
                    synced = Some((net, geo.clone(), bound.clone(), dir));
                } else if identity.as_ref().is_some_and(|i| i.must_build()) {
                    let Some(i) = identity.as_ref().filter(|i| i.can_build()) else {
                        return Err(PanelError::host("gemini_computer_unavailable", 503));
                    };
                    let pref = self.deps.prefs.resolved(id);
                    let args = obj([
                        ("boundIp", bound.clone().map_or(Value::Null, Value::from)),
                        ("requestIp", bound.clone().map_or(Value::Null, Value::from)),
                        ("proxyGeo", geo.clone()),
                        ("explicitGeo", explicit_geo.clone()),
                        ("fingerprintRev", Value::from(1)),
                        (
                            "telemetryEnabled",
                            pref["effective_telemetry_enabled"].clone(),
                        ),
                        // routes.mjs:6775 telemetryModeOf(pref.telemetry_enabled)
                        (
                            "telemetryMode",
                            Value::from(match pref["telemetry_enabled"].as_bool() {
                                Some(true) => "enabled",
                                Some(false) => "disabled",
                                None => "inherit",
                            }),
                        ),
                        (
                            "account",
                            raw.get("account")
                                .filter(|a| truthy(a))
                                .cloned()
                                .unwrap_or_else(crate::jsv::empty),
                        ),
                    ]);
                    backfilled = Some(i.create(id, &args)?);
                }
            }
            let identity_sync = synced
                .as_ref()
                .map(|(n, ..)| n.clone())
                .filter(truthy)
                .or_else(|| backfilled.clone());
            let mut payload = Map::new();
            payload.insert("id".into(), Value::from(id));
            if changed {
                payload.insert("previous_proxy_id".into(), Value::from(current.as_str()));
            }
            payload.insert("proxy_id".into(), Value::from(target.as_str()));
            Self::put_target(&mut payload, &url, &egress, &bound);
            if let Some(sync) = identity_sync {
                payload.insert(
                    "computer_profile".into(),
                    sync.get("profile").cloned().unwrap_or(Value::Null),
                );
                payload.insert(
                    "system_files".into(),
                    sync.get("systemFiles").cloned().unwrap_or(Value::Null),
                );
            }
            payload.insert("oauth_account".into(), oi::format_for_host(&normalized));
            self.deps
                .host
                .call("authorize-rt", Value::Object(payload))
                .await
        }
        .await;
        drop(seat);
        let completed = match attempt {
            Ok(c) => c,
            Err(e) => {
                if backfilled.is_some() {
                    self.deps.computers.remove_computer_dir(id);
                }
                return Err(e);
            }
        };
        if let (Some((net, geo, bound, true)), Some(i)) = (&synced, identity.as_ref())
            && truthy(net)
        {
            let args = obj([
                ("computerDir", Value::Bool(true)),
                (
                    "existingProfile",
                    net.get("profile").cloned().unwrap_or(Value::Null),
                ),
                ("requestIp", bound.clone().map_or(Value::Null, Value::from)),
                ("proxyGeo", geo.clone()),
                ("explicitGeo", explicit_geo),
                ("fallbackSeed", Value::from(id)),
                ("persist", Value::Bool(true)),
            ]);
            let _ = i.sync_network(id, &args);
        }
        self.finish_authorization(
            req,
            id,
            completed,
            owner,
            "gemini_oauth_rt_reauthorize",
            Some(&normalized),
        )
        .await
    }

    /// `resolveProxyGeoAndIp(..., { autoDetect: false })` (no detection, no await).
    pub(crate) fn proxy_geo_and_ip_static(
        &self,
        proxy_id: &str,
        owner: Option<&str>,
        explicit_ip: Option<&Value>,
    ) -> (Value, Option<String>) {
        let pool = self.deps.proxy_pool.as_deref();
        let proxy = pool.and_then(|p| crate::envview::proxy_record_for(p, proxy_id, owner));
        let raw_auth = pool.and_then(|p| p.with_auth(proxy_id));
        let geo = proxy
            .as_ref()
            .and_then(|p| p.get("geo"))
            .filter(|g| matches!(g, Value::Object(_) | Value::Array(_)))
            .cloned()
            .or_else(|| super::proxy::proxy_geo_of(proxy.as_ref()))
            .or_else(|| super::proxy::proxy_geo_of(raw_auth.as_ref()));
        let usable = geo.filter(|g| !g.get("error").is_some_and(truthy));
        let ip = normalize_explicit_ip(explicit_ip)
            .or_else(|| normalize_explicit_ip(usable.as_ref().and_then(|g| g.get("ip"))));
        (usable.unwrap_or(Value::Null), ip)
    }
}
