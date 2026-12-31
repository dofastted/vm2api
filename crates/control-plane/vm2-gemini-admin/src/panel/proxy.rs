//! Proxy binding: Gemini seats per proxy row (`claimGeminiSeat`, routes.mjs:3477-3503),
//! `resolveProxyGeoAndIp` (:1949-1970), `normalizeExplicitIp` / `normalizeExplicitGeo`, and
//! `PUT /environments/:id/proxy` (:6169-6271).

use super::GeminiPanel;
use super::envs::ToEnvOpts;
use crate::answer::{fail_code, obj, ok};
use crate::collab::ProxyPoolView;
use crate::envview::{ProxyForOpts, environment_view, proxy_for, proxy_record_for};
use crate::error::PanelError;
use crate::jsv::{to_js_string, trim, truthy};
use crate::request::PanelRequest;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

/// `normalizeExplicitIp(raw)`.
pub fn normalize_explicit_ip(raw: Option<&Value>) -> Option<String> {
    let t = trim(raw?.as_str()?);
    if t.is_empty() || crate::jsv::len16(t) > 64 {
        return None;
    }
    let unwrapped = if t.starts_with('[') && t.ends_with(']') && t.len() >= 2 {
        &t[1..t.len() - 1]
    } else {
        t
    };
    unwrapped
        .parse::<IpAddr>()
        .ok()
        .map(|_| unwrapped.to_owned())
}

/// `normalizeExplicitGeo(raw)`.
pub fn normalize_explicit_geo(raw: Option<&Value>) -> Value {
    match raw {
        Some(v @ Value::Object(_)) => v.clone(),
        _ => Value::Null,
    }
}

pub(super) use crate::envview::proxy_geo_of;

/// Extract IPv4 `/24` prefix (e.g. `167.253.154.12` -> `167.253.154.0/24`).
/// Returns `None` for hostnames, IPv6, or unparseable values.
pub fn ipv4_slash24(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    let ip: Ipv4Addr = t.parse().ok()?;
    let [a, b, c, _] = ip.octets();
    Some(format!("{a}.{b}.{c}.0/24"))
}

/// Extract effective exit `/24` from a proxy JSON row (`geo.ip` -> `geo_ip` -> `host`).
pub fn proxy_slash24(proxy: &Value) -> Option<String> {
    let candidates = [
        proxy
            .get("geo")
            .and_then(|g| g.get("ip"))
            .and_then(Value::as_str),
        proxy.get("geo_ip").and_then(Value::as_str),
        proxy.get("host").and_then(Value::as_str),
    ];
    for c in candidates.into_iter().flatten() {
        if let Some(s24) = ipv4_slash24(c) {
            return Some(s24);
        }
    }
    None
}

/// Collect environment IDs actively holding a proxy in the same IPv4 `/24` subnet,
/// excluding `disabled` environments and optionally `exclude_env_id`.
pub fn active_slash24_holders(
    environments: &[Value],
    pool: &dyn ProxyPoolView,
    target_proxy_id: &str,
    exclude_env_id: Option<&str>,
) -> Vec<String> {
    let mut by_id: HashMap<String, String> = HashMap::new();
    for p in pool.proxies(None) {
        if let Some(pid) = p.get("id").and_then(Value::as_str)
            && let Some(s24) = proxy_slash24(&p)
        {
            by_id.insert(pid.to_owned(), s24);
        }
    }
    let resolve = |pid: &str, map: &mut HashMap<String, String>| -> Option<String> {
        if let Some(s) = map.get(pid) {
            return Some(s.clone());
        }
        let s = pool.with_auth(pid).as_ref().and_then(proxy_slash24)?;
        map.insert(pid.to_owned(), s.clone());
        Some(s)
    };
    let Some(target_s24) = resolve(target_proxy_id, &mut by_id) else {
        return Vec::new();
    };
    environments
        .iter()
        .filter_map(|e| {
            if e.get("auth_state").and_then(Value::as_str).map(trim) == Some("disabled") {
                return None;
            }
            let eid = e.get("id").map(to_js_string)?;
            if exclude_env_id.is_some_and(|ex| ex == eid) {
                return None;
            }
            let pid = e.get("proxy_id").and_then(Value::as_str).map(trim)?;
            if pid.is_empty() {
                return None;
            }
            let s24 = resolve(pid, &mut by_id)?;
            (s24 == target_s24).then_some(eid)
        })
        .collect()
}

/// Collect environment IDs actively holding a seat on `proxy_id`, excluding `disabled` envs.
pub fn active_proxy_seat_holders(environments: &[Value], proxy_id: &str) -> Vec<String> {
    environments
        .iter()
        .filter(|e| {
            e.get("auth_state").and_then(Value::as_str).map(trim) != Some("disabled")
                && e.get("proxy_id").and_then(Value::as_str).map(trim) == Some(proxy_id)
        })
        .map(|e| {
            e.get("id")
                .map(to_js_string)
                .unwrap_or_else(|| "undefined".into())
        })
        .collect()
}

impl GeminiPanel {
    /// Release the proxy seat for a disabled Gemini environment by disabling it and clearing
    /// `proxy_id` on the Gemini host.
    pub async fn release_proxy_seat_for_env(&self, id: &str) -> Result<Value, PanelError> {
        let res = self
            .deps
            .host
            .call(
                "disable",
                obj([
                    ("id", Value::from(id)),
                    ("clear_proxy_id", Value::Bool(true)),
                ]),
            )
            .await?;
        self.deps.scheduler.invalidate_catalog_cache();
        Ok(res)
    }

    /// `claimGeminiSeat(proxyId, envId)`: holds one seat on the row; the returned guard
    /// releases it. No limit configured -> no host call, nothing held.
    pub(crate) async fn claim_seat(
        self: &Arc<Self>,
        proxy_id: &str,
        env_id: Option<&str>,
    ) -> Result<SeatHold, PanelError> {
        let Some(pool) = self.deps.proxy_pool.as_deref() else {
            return Ok(SeatHold::none());
        };
        let Some(limit) = pool.bind_limit_gemini() else {
            return Ok(SeatHold::none());
        };
        let listed = self.deps.host.call("list", crate::jsv::empty()).await?;
        let envs = listed
            .get("environments")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let holders = active_proxy_seat_holders(envs, proxy_id);
        // Enforce /24 subnet exclusivity whenever per-proxy seat limit is 1, preventing
        // multiple active Gemini accounts from landing in the same /24 (cascade verification bans).
        if limit <= 1.0 {
            let s24_holders = active_slash24_holders(envs, pool, proxy_id, env_id);
            if !s24_holders.is_empty() {
                return Err(PanelError::host("gemini_proxy_slash24_conflict", 409));
            }
        }
        if let Some(id) = env_id
            && holders.iter().any(|h| h == id)
        {
            return Ok(SeatHold::none());
        }
        let auto = self.auto_reservations.lock();
        let mut pending = self.pending_seats.lock();
        let in_flight = pending.get(proxy_id).copied().unwrap_or(0)
            + auto.0.iter().filter(|id| *id == proxy_id).count();
        if (holders.len() + in_flight) as f64 >= limit {
            return Err(PanelError::host("gemini_proxy_seat_taken", 409));
        }
        *pending.entry(proxy_id.to_owned()).or_insert(0) += 1;
        Ok(SeatHold {
            panel: Some(self.clone()),
            proxy_id: proxy_id.to_owned(),
        })
    }

    /// `resolveProxyGeoAndIp(pool, proxyId, { ownerUserId, explicitIp, autoDetect: true })`.
    pub(crate) async fn proxy_geo_and_ip(
        &self,
        proxy_id: &str,
        owner: Option<&str>,
        explicit_ip: Option<&Value>,
    ) -> (Value, Option<String>) {
        let pool = self.deps.proxy_pool.as_deref();
        let proxy = pool.and_then(|p| proxy_record_for(p, proxy_id, owner));
        let raw_auth = pool.and_then(|p| p.with_auth(proxy_id));
        let mut geo = proxy
            .as_ref()
            .and_then(|p| p.get("geo"))
            .filter(|g| matches!(g, Value::Object(_) | Value::Array(_)))
            .cloned()
            .or_else(|| proxy_geo_of(proxy.as_ref()))
            .or_else(|| proxy_geo_of(raw_auth.as_ref()));
        let incomplete = |g: &Option<Value>| match g {
            None => true,
            Some(g) => {
                !g.get("ip").is_some_and(truthy)
                    || (!g.get("timezone").is_some_and(truthy)
                        && !g.get("country").is_some_and(truthy)
                        && !g.get("country_code").is_some_and(truthy))
                    || g.get("error").is_some_and(truthy)
            }
        };
        if incomplete(&geo)
            && let Some(d) = self.deps.geo.as_ref()
            && let Some(detected) = d.detect_geo(proxy_id).await
            && matches!(detected, Value::Object(_) | Value::Array(_))
        {
            geo = Some(detected);
        }
        let usable = geo.filter(|g| !g.get("error").is_some_and(truthy));
        let ip = normalize_explicit_ip(explicit_ip)
            .or_else(|| normalize_explicit_ip(usable.as_ref().and_then(|g| g.get("ip"))));
        (usable.unwrap_or(Value::Null), ip)
    }

    /// `PUT /environments/:id/proxy` (routes.mjs:6169-6271).
    pub(super) async fn proxy_route(
        self: &Arc<Self>,
        req: &PanelRequest,
        id: &str,
    ) -> Result<crate::answer::PanelAnswer, PanelError> {
        let body = req.read_body(4096)?;
        let Some(proxy_id) = body
            .get("proxy_id")
            .and_then(Value::as_str)
            .filter(|p| super::valid_id(p))
        else {
            return Ok(fail_code(400, "gemini_invalid_proxy_id"));
        };
        let proxy_id = proxy_id.to_owned();
        let raw = self
            .deps
            .host
            .call("get", obj([("id", Value::from(id))]))
            .await?;
        let bare = crate::envview::EnvViewInput {
            id: Some(id),
            with_proxy_ready: true,
            ..crate::envview::EnvViewInput::bare(
                self.deps.catalog.as_ref(),
                self.deps.profiles.as_ref(),
                self.now(),
            )
        };
        let environment = environment_view(&raw, &bare)?;
        let owner = self.env_owner_of(id);
        let url = proxy_for(
            self.deps.proxy_pool.as_deref(),
            &proxy_id,
            ProxyForOpts {
                owner: owner.as_deref(),
                for_binding: true,
                ..ProxyForOpts::default()
            },
        )?;
        let egress = self.egress_options_for(&proxy_id, owner.as_deref());
        let seat = self.claim_seat(&proxy_id, Some(id)).await?;
        let identity = self.deps.identity.clone();
        let existing_profile = raw
            .get("computer_profile")
            .filter(|p| truthy(p))
            .cloned()
            .or_else(|| identity.as_ref().and_then(|i| i.read_profile(id)));
        let explicit_ip = body
            .get("egress_ip")
            .filter(|v| !v.is_null())
            .or_else(|| body.get("request_ip_address"));
        let explicit_geo = normalize_explicit_geo(body.get("geo"));
        let mut synced: Option<(Value, Value, Option<String>, bool)> = None;
        let mut backfilled: Option<Value> = None;
        let attempt: Result<Value, PanelError> = async {
            if let Some(profile) = &existing_profile {
                let (geo, ip) = self
                    .proxy_geo_and_ip(&proxy_id, owner.as_deref(), explicit_ip)
                    .await;
                let dir_exists = identity.as_ref().is_some_and(|i| i.computer_dir_exists(id));
                let args = obj([
                    ("computerDir", Value::Bool(dir_exists)),
                    ("existingProfile", profile.clone()),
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
                synced = Some((net, geo, ip, dir_exists));
            } else if identity.as_ref().is_some_and(|i| i.must_build()) {
                let Some(i) = identity.as_ref().filter(|i| i.can_build()) else {
                    return Err(PanelError::host("gemini_computer_unavailable", 503));
                };
                let (geo, ip) = self
                    .proxy_geo_and_ip(&proxy_id, owner.as_deref(), explicit_ip)
                    .await;
                let pref = self.deps.prefs.resolved(id);
                let args = obj([
                    ("boundIp", ip.clone().map_or(Value::Null, Value::from)),
                    ("requestIp", ip.clone().map_or(Value::Null, Value::from)),
                    ("proxyGeo", geo),
                    ("explicitGeo", explicit_geo.clone()),
                    ("fingerprintRev", Value::from(1)),
                    (
                        "telemetryEnabled",
                        pref["effective_telemetry_enabled"].clone(),
                    ),
                    // routes.mjs:6227 telemetryModeOf(pref.telemetry_enabled)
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
            let identity_sync = synced
                .as_ref()
                .map(|(n, ..)| n.clone())
                .filter(truthy)
                .or_else(|| backfilled.clone());
            let mut payload = Map::new();
            payload.insert("id".into(), Value::from(id));
            payload.insert("previous_proxy_id".into(), environment["proxy_id"].clone());
            payload.insert("proxy_id".into(), Value::from(proxy_id.as_str()));
            payload.insert("proxy_url".into(), Value::from(url.as_str()));
            if let Some(e) = &egress {
                payload.insert("egress_options".into(), e.clone());
            }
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
            self.deps
                .host
                .call("proxy-bind", Value::Object(payload))
                .await
        }
        .await;
        drop(seat);
        let result = match attempt {
            Ok(r) => r,
            Err(e) => {
                if backfilled.is_some() {
                    self.deps.computers.remove_computer_dir(id);
                }
                return Err(e);
            }
        };
        if let (Some((net, geo, ip, true)), Some(i)) = (&synced, identity.as_ref())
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
                ("explicitGeo", explicit_geo),
                ("fallbackSeed", Value::from(id)),
                ("persist", Value::Bool(true)),
            ]);
            let _ = i.sync_network(id, &args);
        }
        self.test_runs.invalidate(id);
        self.deps.scheduler.credential_replaced(id).await;
        self.post_proxy_bind_recovery(id, &result, &proxy_id, &url, egress.clone());
        self.deps.scheduler.invalidate_catalog_cache();
        self.deps.scheduler.sync_config_now("gemini_proxy").await;
        let view = self.to_env_view(
            &result,
            ToEnvOpts {
                id: Some(id),
                proxy_id: Some(proxy_id.as_str()),
                owner_user_id: Some(owner),
                ..ToEnvOpts::default()
            },
        )?;
        Ok(ok(view))
    }

    /// Clear stale proxy fault verdicts and enqueue non-blocking async model discovery when a
    /// newly proxy-bound authorized environment has not discovered models yet.
    pub(crate) fn post_proxy_bind_recovery(
        self: &Arc<Self>,
        id: &str,
        result: &Value,
        proxy_id: &str,
        proxy_url: &str,
        egress: Option<Value>,
    ) {
        self.deps.scheduler.model_result(
            id,
            "",
            &serde_json::json!({
                "error_code": "gemini_proxy_restored",
                "credential_generation": result["credential_generation"],
            }),
        );
        self.invalidate_inventory_cache(Some(id));

        let needs_discovery = result.get("models_discovered") != Some(&Value::Bool(true))
            && result
                .get("call_models")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
            && result.get("auth_state").and_then(Value::as_str) == Some("authorized")
            && result.get("auth_method").and_then(Value::as_str) != Some("api_key")
            && result.get("oauth_imported") != Some(&Value::Bool(true));
        if !needs_discovery {
            return;
        }
        {
            let mut inflight = self.proxy_discovery_inflight.lock();
            if !inflight.insert(id.to_owned()) {
                return;
            }
        }
        let panel = self.clone();
        let env_id = id.to_owned();
        let pid = proxy_id.to_owned();
        let purl = proxy_url.to_owned();
        tokio::spawn(async move {
            struct DiscoveryGuard {
                panel: Arc<GeminiPanel>,
                env_id: String,
            }
            impl Drop for DiscoveryGuard {
                fn drop(&mut self) {
                    self.panel
                        .proxy_discovery_inflight
                        .lock()
                        .remove(&self.env_id);
                }
            }
            let _guard = DiscoveryGuard {
                panel: panel.clone(),
                env_id: env_id.clone(),
            };
            let mut payload = Map::new();
            payload.insert("id".into(), Value::from(env_id.as_str()));
            payload.insert("proxy_id".into(), Value::from(pid.as_str()));
            payload.insert("proxy_url".into(), Value::from(purl.as_str()));
            if let Some(e) = egress {
                payload.insert("egress_options".into(), e);
            }
            match panel.deps.host.call("models", Value::Object(payload)).await {
                Ok(discovered) => {
                    panel.deps.catalog_sync.sync_discovered_models(&discovered);
                    panel.deps.scheduler.invalidate_catalog_cache();
                    panel.invalidate_inventory_cache(Some(&env_id));
                    panel
                        .deps
                        .scheduler
                        .sync_config_now("gemini_proxy_models_discovered")
                        .await;
                }
                Err(err) => {
                    tracing::warn!(
                        env = %env_id,
                        code = %err.code(),
                        "async model discovery after proxy-bind failed"
                    );
                }
            }
        });
    }
}

impl GeminiPanel {
    /// `POST /environments/:id/fingerprint/reset` (routes.mjs:6122-6168).
    pub(super) async fn fingerprint_reset(
        &self,
        req: &PanelRequest,
        id: &str,
    ) -> Result<crate::answer::PanelAnswer, PanelError> {
        let body = match req.read_body(4096) {
            Ok(v @ Value::Object(_)) => v,
            _ => crate::jsv::empty(),
        };
        let Some(identity) = self.deps.identity.clone().filter(|i| i.can_build()) else {
            return Ok(crate::error::host_fail("gemini_computer_unavailable"));
        };
        let current = self
            .deps
            .host
            .call("get", obj([("id", Value::from(id))]))
            .await?;
        let owner = self.env_owner_of(id);
        let proxy_id = current
            .get("proxy_id")
            .map(to_js_string)
            .unwrap_or_default();
        let explicit_ip = body
            .get("egress_ip")
            .filter(|v| !v.is_null())
            .or_else(|| body.get("request_ip_address"));
        let (geo, egress_ip) = self
            .proxy_geo_and_ip(&proxy_id, owner.as_deref(), explicit_ip)
            .await;
        let prev = current
            .get("computer_profile")
            .filter(|p| truthy(p))
            .cloned()
            .or_else(|| identity.read_profile(id));
        let prev_rev = crate::jsv::to_number(prev.as_ref().and_then(|p| p.get("fingerprint_rev")));
        let next_rev = if prev_rev.is_finite() && prev_rev.fract() == 0.0 && prev_rev >= 1.0 {
            prev_rev + 1.0
        } else {
            2.0
        };
        let bound = egress_ip.clone().or_else(|| {
            prev.as_ref()
                .and_then(|p| p.get("egress"))
                .and_then(|e| e.get("bound_ip"))
                .filter(|v| truthy(v))
                .map(to_js_string)
        });
        let pref = self.deps.prefs.resolved(id);
        let account = prev
            .as_ref()
            .and_then(|p| p.get("account"))
            .filter(|a| truthy(a))
            .or_else(|| current.get("account").filter(|a| truthy(a)))
            .cloned()
            .unwrap_or_else(crate::jsv::empty);
        let args = obj([
            ("boundIp", bound.clone().map_or(Value::Null, Value::from)),
            (
                "requestIp",
                egress_ip.or(bound).map_or(Value::Null, Value::from),
            ),
            ("proxyGeo", geo),
            ("explicitGeo", normalize_explicit_geo(body.get("geo"))),
            ("fingerprintRev", crate::jsv::number(next_rev)),
            (
                "telemetryEnabled",
                pref["effective_telemetry_enabled"].clone(),
            ),
            (
                "telemetryMode",
                Value::from(match pref["telemetry_enabled"].as_bool() {
                    Some(true) => "enabled",
                    Some(false) => "disabled",
                    None => "inherit",
                }),
            ),
            ("account", account),
            ("force", Value::Bool(true)),
        ]);
        let created = identity.create(id, &args)?;
        let updated = self
            .deps
            .host
            .call(
                "fingerprint-reset",
                obj([
                    ("id", Value::from(id)),
                    (
                        "computer_profile",
                        created.get("profile").cloned().unwrap_or(Value::Null),
                    ),
                    (
                        "system_files",
                        created.get("systemFiles").cloned().unwrap_or(Value::Null),
                    ),
                    (
                        "telemetry_enabled",
                        pref["effective_telemetry_enabled"].clone(),
                    ),
                ]),
            )
            .await?;
        self.deps.scheduler.invalidate_catalog_cache();
        let view = self.to_env_view(
            &updated,
            ToEnvOpts {
                id: Some(id),
                owner_user_id: Some(owner),
                ..ToEnvOpts::default()
            },
        )?;
        Ok(ok(view))
    }
}

/// One held Gemini seat (`release()` on drop).
pub struct SeatHold {
    panel: Option<Arc<GeminiPanel>>,
    proxy_id: String,
}

impl SeatHold {
    fn none() -> Self {
        Self {
            panel: None,
            proxy_id: String::new(),
        }
    }
}

impl Drop for SeatHold {
    fn drop(&mut self) {
        let Some(p) = self.panel.take() else { return };
        let mut pending = p.pending_seats.lock();
        let left = pending
            .get(&self.proxy_id)
            .copied()
            .unwrap_or(1)
            .saturating_sub(1);
        if left > 0 {
            pending.insert(self.proxy_id.clone(), left);
        } else {
            pending.remove(&self.proxy_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn active_proxy_seat_holders_excludes_disabled_envs() {
        let envs = vec![
            json!({"id": "env-active", "proxy_id": "px-1", "auth_state": "authorized"}),
            json!({"id": "env-disabled", "proxy_id": "px-1", "auth_state": "disabled"}),
            json!({"id": "env-reauth", "proxy_id": "px-1", "auth_state": "reauth_required"}),
            json!({"id": "env-other", "proxy_id": "px-2", "auth_state": "authorized"}),
        ];
        let holders = active_proxy_seat_holders(&envs, "px-1");
        assert_eq!(holders, vec!["env-active", "env-reauth"]);
    }

    use crate::collab::{CatalogSync, ProxyPoolView, SchedulerView};
    use crate::host_api::HostApi;
    use crate::panel::{GeminiPanelDeps, MaintenanceApi};
    use async_trait::async_trait;
    use parking_lot::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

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

    struct ProxyBindHost {
        models_discovered: bool,
        models_gate: Arc<Notify>,
        models_called: Arc<AtomicBool>,
    }

    #[async_trait]
    impl HostApi for ProxyBindHost {
        async fn call(&self, op: &str, body: Value) -> Result<Value, PanelError> {
            match op {
                "get" => Ok(json!({
                    "id": body["id"],
                    "proxy_id": "px-old",
                    "auth_state": "authorized",
                    "auth_method": "oauth",
                    "models_discovered": self.models_discovered,
                    "credential_generation": "gen-1"
                })),
                "proxy-bind" => Ok(json!({
                    "id": body["id"],
                    "proxy_id": body["proxy_id"],
                    "auth_state": "authorized",
                    "auth_method": "oauth",
                    "models_discovered": self.models_discovered,
                    "credential_generation": "gen-1"
                })),
                "models" => {
                    self.models_called.store(true, Ordering::SeqCst);
                    self.models_gate.notified().await;
                    Ok(json!({
                        "id": body["id"],
                        "proxy_id": body["proxy_id"],
                        "auth_state": "authorized",
                        "auth_method": "oauth",
                        "models_discovered": true,
                        "models": ["gemini-4-neon"]
                    }))
                }
                _ => Ok(json!({})),
            }
        }
    }

    struct MockProxyPool;
    impl ProxyPoolView for MockProxyPool {
        fn proxies(&self, _owner: Option<&str>) -> Vec<Value> {
            vec![json!({
                "id": "px-new",
                "enabled": true,
                "status": "ok",
                "url": "http://203.0.113.20:8080"
            })]
        }
        fn with_auth(&self, id: &str) -> Option<Value> {
            (id == "px-new").then(|| {
                json!({
                    "id": "px-new",
                    "enabled": true,
                    "status": "ok",
                    "url": "http://203.0.113.20:8080"
                })
            })
        }
    }

    struct RecordingScheduler {
        model_results: Arc<Mutex<Vec<(String, Value)>>>,
        sync_reasons: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl SchedulerView for RecordingScheduler {
        fn model_result(&self, id: &str, _model: &str, result: &Value) {
            self.model_results
                .lock()
                .push((id.to_owned(), result.clone()));
        }
        async fn sync_config_now(&self, reason: &str) {
            self.sync_reasons.lock().push(reason.to_owned());
        }
    }

    struct RecordingCatalogSync {
        synced: Arc<AtomicBool>,
    }
    impl CatalogSync for RecordingCatalogSync {
        fn sync_discovered_models(&self, _env: &Value) {
            self.synced.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn proxy_bind_clears_proxy_fault_and_spawns_async_model_discovery() {
        let gate = Arc::new(Notify::new());
        let models_called = Arc::new(AtomicBool::new(false));
        let model_results = Arc::new(Mutex::new(Vec::new()));
        let sync_reasons = Arc::new(Mutex::new(Vec::new()));
        let catalog_synced = Arc::new(AtomicBool::new(false));

        let mut deps = GeminiPanelDeps::new(
            Arc::new(ProxyBindHost {
                models_discovered: false,
                models_gate: gate.clone(),
                models_called: models_called.clone(),
            }),
            Arc::new(DummyMaint),
        );
        deps.proxy_pool = Some(Arc::new(MockProxyPool));
        deps.scheduler = Arc::new(RecordingScheduler {
            model_results: model_results.clone(),
            sync_reasons: sync_reasons.clone(),
        });
        deps.catalog_sync = Arc::new(RecordingCatalogSync {
            synced: catalog_synced.clone(),
        });
        let panel = Arc::new(GeminiPanel::new(deps));

        let req = PanelRequest::new("PUT", "/api/panel/gemini/environments/env-bind-1/proxy")
            .with_body(r#"{"proxy_id":"px-new"}"#);
        // proxy_route must return immediately without blocking on the gated `models` host call.
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            panel.proxy_route(&req, "env-bind-1"),
        )
        .await
        .expect("proxy_route must not block on async model discovery")
        .expect("proxy_route ok");
        assert_eq!(answer.status, 200);

        // Stale proxy fault is cleared via gemini_proxy_restored.
        assert!(
            model_results.lock().iter().any(|(id, v)| {
                id == "env-bind-1" && v["error_code"] == "gemini_proxy_restored"
            })
        );

        // Wait briefly for the spawned discovery task to reach the host `models` call, then release gate.
        tokio::task::yield_now().await;
        for _ in 0..20 {
            if models_called.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(models_called.load(Ordering::SeqCst));
        gate.notify_waiters();

        for _ in 0..20 {
            if catalog_synced.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(catalog_synced.load(Ordering::SeqCst));
        assert!(
            sync_reasons
                .lock()
                .iter()
                .any(|r| r == "gemini_proxy_models_discovered")
        );
    }

    struct StubPool {
        rows: Vec<Value>,
    }

    impl ProxyPoolView for StubPool {
        fn proxies(&self, _owner: Option<&str>) -> Vec<Value> {
            self.rows.clone()
        }
        fn with_auth(&self, id: &str) -> Option<Value> {
            self.rows
                .iter()
                .find(|r| r.get("id").and_then(Value::as_str) == Some(id))
                .cloned()
        }
    }

    #[test]
    fn auto_proxy_reuses_an_occupied_exit_until_the_configured_limit() {
        let pool = StubPool {
            rows: vec![json!({"id":"px-1", "enabled":true, "status":"ok", "geo_ip":"192.0.2.1"})],
        };
        let pick = |used, limit| {
            super::super::create::pick_auto_proxy(
                &pool,
                None,
                false,
                &[("px-1".into(), used)],
                &["192.0.2.1".into()],
                limit,
            )
        };
        assert_eq!(pick(0, 1), None);
        assert_eq!(pick(4, 5).as_deref(), Some("px-1"));
        assert_eq!(pick(5, 5), None);
    }

    #[test]
    fn active_slash24_holders_blocks_same_subnet_and_excludes_self_or_disabled() {
        let pool = StubPool {
            rows: vec![
                json!({"id": "px-a1", "host": "167.253.154.10"}),
                json!({"id": "px-a2", "host": "167.253.154.99"}),
                json!({"id": "px-b1", "host": "23.133.104.5", "geo": {"ip": "23.133.104.5"}}),
                json!({"id": "px-dom", "host": "proxy.example.com"}),
            ],
        };
        let envs = vec![
            json!({"id": "env-1", "proxy_id": "px-a1", "auth_state": "authorized"}),
            json!({"id": "env-dis", "proxy_id": "px-a2", "auth_state": "disabled"}),
            json!({"id": "env-2", "proxy_id": "px-b1", "auth_state": "authorized"}),
        ];
        // Different proxy in same /24 conflicts with env-1 (env-dis is ignored)
        assert_eq!(
            active_slash24_holders(&envs, &pool, "px-a2", None),
            vec!["env-1"]
        );
        // Rebinding env-1 itself to another proxy in its own /24 is allowed
        assert!(active_slash24_holders(&envs, &pool, "px-a2", Some("env-1")).is_empty());
        // Different /24 has no conflict with env-1, only with env-2
        assert_eq!(
            active_slash24_holders(&envs, &pool, "px-b1", Some("env-1")),
            vec!["env-2"]
        );
        // Hostname-only proxy without resolved IP does not false-positive
        assert!(active_slash24_holders(&envs, &pool, "px-dom", None).is_empty());
    }
}
