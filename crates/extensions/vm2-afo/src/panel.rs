use crate::{
    GEMINI, POOL, Plugin, VIEWERS, gemini_viewer as gv, pool_share as share, pool_viewer as pv,
    security::*,
    slot_lifecycle_routes as lc,
    state::{PanelState, State},
};
use axum::{
    Extension,
    body::Body,
    extract::Request,
    response::Response,
    routing::{MethodRouter, get, post},
};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc};
use vm2_panel::{
    PanelState as Core,
    acl::{AclDecision, MSG_FORBIDDEN_DEFAULT, PanelRole},
    auth::AuthContext,
    ext::{KeyView, KeyWriteContext, PanelExtension, RoleSpec},
    handlers::{RequestMeta, keyscope::KeyError},
    routes::spec::Method,
    session::SessionEntry,
};

pub fn authorize(method: &str, path: &str, role: PanelRole) -> Option<AclDecision> {
    let allowed = if gv::is_gemini_viewer_path(path) {
        gv::gemini_viewer_route_allowed(method, path, role)
    } else if role == GEMINI {
        gv::viewer_panel_route_allowed(method, path)
    } else if role == POOL {
        pv::pool_viewer_route_allowed(method, path)
    } else if path.starts_with("/api/panel/lifecycle/")
        || path == "/api/panel/afo/usage"
        || path.ends_with("/retire")
        || path.ends_with("/retire/cancel")
    {
        role == PanelRole::Admin
    } else {
        return None;
    };
    Some(if allowed {
        AclDecision::allow(role)
    } else {
        AclDecision::deny(role, MSG_FORBIDDEN_DEFAULT)
    })
}

impl Plugin {
    fn state(&self, core: &Core) -> PanelState {
        let state = PanelState {
            core: core.clone(),
            plugin: self.context.clone(),
        };
        self.listen
            .call_once(|| share::wire_pool_share_cache_listener(&state));
        state
    }
    async fn verify_signed(&self, token: &str, now: i64) -> Option<SessionEntry> {
        let settings = &self.context.settings;
        let secret = settings.get(share::POOL_SHARE_SECRET_KEY).await.ok()??;
        let secret = secret.as_str().filter(|s| s.len() >= 32)?;
        let cutoff = match settings.get(share::POOL_SHARE_NOT_BEFORE_KEY).await.ok()? {
            None | Some(Value::Null) => 0,
            Some(Value::String(v)) => v.trim().parse().ok()?,
            Some(v) => v.as_i64()?,
        };
        let share = &self.context.pool_share;
        share.advance_not_before_ms(cutoff);
        pv::verify_pool_viewer_token(
            token,
            &pv::derive_pool_viewer_key(secret),
            now,
            share.current_not_before_ms(),
        )
    }
}

#[async_trait::async_trait]
impl PanelExtension for Plugin {
    fn roles(&self) -> &'static [RoleSpec] {
        VIEWERS
    }
    fn session_token_prefixes(&self) -> &'static [(&'static str, &'static str)] {
        &[(READ_ONLY_PANEL_TOKEN_PREFIX, READ_ONLY_SESSION_HASH_DOMAIN)]
    }
    fn session_prefix(&self, role: &str) -> Option<&'static str> {
        is_read_only_panel_role(&role.trim().to_ascii_lowercase())
            .then_some(READ_ONLY_PANEL_TOKEN_PREFIX)
    }
    async fn signed_session(&self, token: &str, now: i64) -> Option<Option<SessionEntry>> {
        if !token.starts_with(STATELESS_PANEL_TOKEN_PREFIX) {
            return None;
        }
        Some(self.verify_signed(token, now).await)
    }
    fn authorize(&self, m: &str, path: &str, role: PanelRole) -> Option<AclDecision> {
        authorize(m, path, role)
    }
    fn register_jobs(&self, runner: &Arc<vm2_jobs::JobRunner>) {
        if let Some(bundle) = &self.context.slot_lifecycle {
            (self.register)(runner, bundle.clone());
        }
    }
    fn owns_path(&self, path: &str) -> bool {
        share::is_pool_share_path(path)
    }
    fn routes(&self) -> Vec<(Method, &'static str, MethodRouter<Core>)> {
        routes(self.context.clone())
    }
    async fn pre_admit(
        &self,
        core: &Core,
        meta: &RequestMeta,
        req: &mut Request,
    ) -> Option<Response> {
        if !share::is_pool_share_path(&meta.path) {
            return None;
        }
        let delegated = req
            .extensions()
            .get::<vm2_panel::IntegrationDelegated>()
            .is_some();
        Some(
            share::handle_pool_share(
                &self.state(core),
                meta,
                delegated,
                std::mem::replace(req.body_mut(), Body::empty()),
            )
            .await,
        )
    }
    async fn pre_handle(
        &self,
        core: &Core,
        auth: &mut AuthContext,
        meta: &RequestMeta,
    ) -> Option<Response> {
        let path = meta.path.as_str();
        let role = auth.identity().role;
        if path == "/api/panel/lifecycle/reconcile" && meta.method == "GET" {
            return Some(
                lc::lifecycle_reconcile_get(State(self.state(core)), Extension(meta.clone())).await,
            );
        }
        if !matches!(meta.method.as_str(), "GET" | "HEAD")
            && let Some(rest) = path.strip_prefix("/api/panel/vms/")
        {
            let id = rest.split('/').next()?;
            let exempt = (meta.method == "DELETE" && rest == id)
                || (meta.method == "POST"
                    && (rest == format!("{id}/retire") || rest == format!("{id}/retire/cancel")));
            if !exempt
                && vm2_panel::app::is_valid_vm_id(id)
                && let Some(lc) = core.slots.as_ref().and_then(|s| s.lifecycle.as_ref())
                && let Ok(Some(vm)) = lc.deps.store.read(id)
                && vm2_slot::schedule_state::is_retiring(&vm)
            {
                return Some(vm2_panel::response::json(
                    http::StatusCode::CONFLICT,
                    &vm2_panel::response::fail_body("slot_retiring", "槽位正在退役中，暂不能修改"),
                ));
            }
        }
        if path == "/api/panel/vms"
            && meta.method == "GET"
            && matches!(role, PanelRole::Admin | PanelRole::Super)
            && crate::list::query_param(&meta.search, "include").as_deref() == Some("archived")
        {
            return Some(
                crate::list::with_archived(
                    State(self.state(core)),
                    Extension(meta.clone()),
                    Extension(auth.clone()),
                )
                .await,
            );
        }
        if role != POOL && role != GEMINI {
            return None;
        }
        let state = self.state(core);
        let mut scope = auth.scope.as_deref().cloned().unwrap_or_default();
        let mut pool_platforms: Option<HashSet<String>> = None;
        if role == POOL {
            let restrictions = if !auth.token.is_empty() {
                pv::parse_pool_viewer_restrictions(&auth.token)
            } else {
                pv::extract_pool_viewer_restrictions(&meta.headers).map(|(platforms, hide_logs)| {
                    pv::PoolViewerRestrictions {
                        platforms,
                        hide_logs,
                    }
                })
            };
            let Ok(pv::PoolViewerRestrictions {
                platforms,
                hide_logs,
            }) = restrictions
            else {
                return Some(vm2_panel::response::json(
                    http::StatusCode::FORBIDDEN,
                    &vm2_panel::response::fail_body("forbidden", "无效的分享令牌"),
                ));
            };
            if hide_logs
                && (path == "/api/panel/usage-logs"
                    || path.starts_with("/api/panel/usage-logs/")
                    || path == "/api/panel/request-logs"
                    || path.starts_with("/api/panel/request-logs/"))
            {
                return Some(vm2_panel::response::json(
                    http::StatusCode::FORBIDDEN,
                    &vm2_panel::response::fail_body("forbidden", "当前分享链接仅允许查看号池状态"),
                ));
            }
            pool_platforms = platforms;
            let view = share::pool_viewer_scope(&state).await;
            scope.log_keys = Some(view.keys);
            if path == "/api/panel/pool/stream" {
                scope.extra = Some(Arc::new(state.clone()));
            } else {
                scope.extra = Some(Arc::new(view.vm_ids));
            }
        } else {
            scope.log_keys = Some(gv::bound_key_ids(
                &gv::load_bindings(&state).await,
                auth.user.as_deref(),
            ));
            if path == "/api/panel/vms" {
                scope.extra = Some(Arc::new(
                    gv::viewer_usage(&state, auth.user.as_deref()).await,
                ));
            }
        }
        auth.scope = Some(Arc::new(scope));
        if path == "/api/panel/vms" || path == "/api/panel/gemini" {
            let mut data = if path == "/api/panel/vms" {
                let Some(slots) = &state.slots else {
                    return Some(crate::list::unavailable());
                };
                let mut items = crate::load_admin_vms_snapshot(slots).await;
                if let Some(ref allowed) = pool_platforms {
                    items.retain(|vm| {
                        let plat = vm.get("platform").and_then(Value::as_str).unwrap_or("");
                        match plat {
                            "" | "anthropic" => allowed.contains("claude"),
                            "openai" => allowed.contains("openai"),
                            other => allowed.contains(other),
                        }
                    });
                }
                json!({"ok":true,"data":{"items":items,"total":items.len()}})
            } else {
                if let Some(ref allowed) = pool_platforms
                    && !allowed.contains("gemini")
                {
                    json!({"ok":true,"data":{"environments":[]}})
                } else {
                    let Some(loader) = &state.plugin.gemini_panel_envs else {
                        return Some(crate::list::unavailable());
                    };
                    json!({"ok":true,"data":{"environments":loader.load_environments().await}})
                }
            };
            if path == "/api/panel/gemini" {
                let proxies = gemini_proxies(&state).await;
                data = if role == POOL {
                    let ids = auth
                        .scope
                        .as_ref()
                        .and_then(|s| s.extra.as_ref())
                        .and_then(|e| e.downcast_ref::<HashSet<String>>());
                    pv::sanitize_pool_viewer_payload(path, data, ids, Some(&proxies))
                } else {
                    gv::sanitize_viewer_payload(path, data, None, Some(&proxies), false)
                };
            } else if let Err(e) = self.rewrite_json(auth, path, &mut data).await {
                return Some(e);
            }
            let mut res = vm2_panel::response::json(http::StatusCode::OK, &data);
            res.headers_mut().insert(
                http::header::CACHE_CONTROL,
                http::HeaderValue::from_static("private, no-store"),
            );
            return Some(res);
        }
        None
    }
    fn rewrite_json_for(&self, auth: &AuthContext, path: &str) -> bool {
        let role = auth.identity().role;
        ((role == GEMINI || role == POOL) && !gv::is_gemini_viewer_path(path))
            || (role == PanelRole::Admin
                && (path == "/api/panel/api-keys" || path.starts_with("/api/panel/api-keys/")))
    }
    async fn rewrite_json(
        &self,
        auth: &AuthContext,
        path: &str,
        value: &mut Value,
    ) -> Result<(), Response> {
        let extra = auth.scope.as_ref().and_then(|s| s.extra.as_deref());
        let role = auth.identity().role;
        if role == POOL {
            *value = pv::sanitize_pool_viewer_payload(
                path,
                value.take(),
                extra.and_then(|x| x.downcast_ref::<HashSet<String>>()),
                None,
            );
        } else if role == GEMINI {
            *value = gv::sanitize_viewer_payload(
                path,
                value.take(),
                extra.and_then(|x| x.downcast_ref::<Value>()).cloned(),
                None,
                false,
            );
        } else if let Some(item) = value.get_mut("item")
            && item["id"].is_string()
        {
            self.keys.attach(item);
        }
        Ok(())
    }
    fn pool_stream_open(&self, auth: &AuthContext) -> bool {
        if auth.identity().role != POOL {
            return true;
        }
        if pv::parse_pool_viewer_restrictions(&auth.token).is_err() {
            return false;
        }
        stream_state(auth)
            .is_some_and(|state| !revoked(state, share::parse_stateless_pv_claims_ms(&auth.token)))
    }
    fn filter_pool_event(&self, auth: &AuthContext, name: &str, data: &mut Value) -> bool {
        let role = auth.identity().role;
        if role == GEMINI {
            return filter_event(name, data, &HashSet::new());
        }
        if role != POOL {
            return true;
        }
        let Ok(restrictions) = pv::parse_pool_viewer_restrictions(&auth.token) else {
            return false;
        };
        let Some(state) = stream_state(auth) else {
            return false;
        };
        let Some(allowed) = live_scope(state, share::parse_stateless_pv_claims_ms(&auth.token))
        else {
            return false;
        };
        let vm_platforms = restrictions
            .platforms
            .as_ref()
            .map(|_| state.plugin.pool_share.current_live_viewer_vm_platforms());
        filter_event_with_platforms(
            name,
            data,
            &allowed,
            restrictions.platforms.as_ref(),
            vm_platforms.as_deref(),
        )
    }
    fn prepare_key(
        &self,
        ctx: KeyWriteContext<'_>,
        body: &mut Value,
    ) -> Result<Option<Arc<dyn vm2_store::repos::api_keys::KeyWriteHook>>, KeyError> {
        self.keys.prepare(ctx, body)
    }
    async fn refresh_key_meta(&self) {
        self.keys.refresh().await;
    }
    fn key_view(&self, auth: &AuthContext, meta: &RequestMeta) -> Option<KeyView> {
        if auth.identity().role != PanelRole::Admin {
            return None;
        }
        let user = crate::list::query_param(&meta.search, "afo_user_id").filter(|v| !v.is_empty());
        let role = crate::list::query_param(&meta.search, "afo_key_role").filter(|v| !v.is_empty());
        let keys = self.keys.clone();
        Some(Box::new(move |row| {
            keys.attach(row);
            user.as_ref()
                .is_none_or(|v| row["afo_user_id"] == v.as_str())
                && role
                    .as_ref()
                    .is_none_or(|v| row["afo_key_role"] == v.as_str())
        }))
    }
}

pub fn routes(
    context: Arc<crate::state::Context>,
) -> Vec<(Method, &'static str, MethodRouter<Core>)> {
    let mut routes = gv::handlers();
    routes.extend([
        (
            Method::Get,
            "/api/panel/afo/usage",
            get(crate::afo_usage::afo_usage),
        ),
        (
            Method::Get,
            "/api/panel/lifecycle/slots",
            get(lc::lifecycle_slots),
        ),
        (
            Method::Get,
            "/api/panel/lifecycle/slots/:id",
            get(lc::lifecycle_slot_detail),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/slots/:id/quarantine",
            post(lc::lifecycle_slot_quarantine),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/slots/:id/restore",
            post(lc::lifecycle_slot_restore),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/slots/:id/retire",
            post(lc::lifecycle_slot_retire),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/retire",
            post(lc::lifecycle_retire_batch),
        ),
        (
            Method::Get,
            "/api/panel/lifecycle/archived",
            get(lc::lifecycle_archived),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/breaker/reset",
            post(lc::lifecycle_breaker_reset),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/reconcile/fix",
            post(lc::lifecycle_reconcile_fix),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/judge/run",
            post(lc::lifecycle_judge_run),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/retire",
            post(lc::vm_retire),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/retire/cancel",
            post(lc::vm_retire_cancel),
        ),
    ]);
    routes
        .into_iter()
        .map(|(method, path, r)| (method, path, r.layer(Extension(context.clone()))))
        .collect()
}

fn stream_state(auth: &AuthContext) -> Option<&PanelState> {
    auth.scope.as_ref()?.extra.as_ref()?.downcast_ref()
}

pub fn revoked(state: &PanelState, claims: Option<(i64, i64)>) -> bool {
    let share = &state.plugin.pool_share;
    let cutoff = share.current_not_before_ms();
    claims.is_some_and(|(iat, exp)| (cutoff > 0 && iat <= cutoff) || state.now() >= exp)
}

/// Re-evaluate the current scope at dequeue, even for frames buffered before a revoke.
pub fn live_scope(state: &PanelState, claims: Option<(i64, i64)>) -> Option<Arc<HashSet<String>>> {
    let share = &state.plugin.pool_share;
    if revoked(state, claims) {
        return None;
    }
    if claims.is_some() && share.is_cutoff_dirty() {
        share::spawn_cutoff_retry(state.clone());
        return None;
    }
    if share.is_scope_dirty() || share.is_scope_expired(state.now()) {
        share::schedule_viewer_scope_refresh(state);
        return None;
    }
    Some(share.current_live_viewer_vm_ids())
}

pub fn filter_event(name: &str, data: &mut Value, allowed: &HashSet<String>) -> bool {
    filter_event_with_platforms(name, data, allowed, None, None)
}

pub fn filter_event_with_platforms(
    name: &str,
    data: &mut Value,
    allowed: &HashSet<String>,
    allowed_platforms: Option<&HashSet<String>>,
    vm_platforms: Option<&std::collections::HashMap<String, String>>,
) -> bool {
    let Some(map) = data.as_object_mut() else {
        return false;
    };
    match name {
        "quota" => map.retain(|key, _| {
            if !allowed.contains(key) {
                return false;
            }
            if let Some(plat_set) = allowed_platforms {
                // Fail closed when platform restriction is active: only emit quotas for VMs whose
                // canonical platform is known and permitted.
                vm_platforms
                    .and_then(|m| m.get(key))
                    .is_some_and(|p| plat_set.contains(p.as_str()))
            } else {
                true
            }
        }),
        "proxy" => {
            map.retain(|key, _| key == "ts");
            map.insert("proxies".into(), json!({}));
        }
        "seats" => {
            map.retain(|k, _| {
                matches!(
                    k.as_str(),
                    "seats" | "codex_seats" | "ts" | "queue_max" | "global_queue_depth"
                )
            });
            for (k, plat_key) in [("seats", "claude"), ("codex_seats", "openai")] {
                if let Some(rows) = map.get_mut(k).and_then(Value::as_object_mut) {
                    if let Some(plat_set) = allowed_platforms
                        && !plat_set.contains(plat_key)
                    {
                        rows.clear();
                    } else {
                        rows.retain(|id, _| allowed.contains(id));
                    }
                }
            }
        }
        _ => return false,
    }
    !map.is_empty()
}

async fn gemini_proxies(state: &PanelState) -> std::collections::HashMap<String, Value> {
    use vm2_slot::{jscompat_local::json::JsValue, json_bridge::to_serde};
    let Some(service) = state.p7.as_ref().and_then(|p| p.proxies.as_ref()) else {
        return Default::default();
    };
    let copy = service
        .pool_copy(vm2_panel::handlers::proxies::POOL_READ_WAIT)
        .await;
    copy.rows
        .iter()
        .filter_map(|row| {
            let id = row.get("id")?.as_str()?.to_owned();
            let projected = gv::project_proxy(Some(&to_serde(&JsValue::Object(row.clone()))));
            Some((id, projected))
        })
        .collect()
}
