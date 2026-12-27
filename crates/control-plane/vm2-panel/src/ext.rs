//! Host-supplied panel capabilities. Registration is local to a panel instance.
use crate::{
    acl::{AclDecision, PanelRole},
    auth::AuthContext,
    handlers::{RequestMeta, keyscope::KeyError},
    routes::spec::Method,
    state::PanelState,
};
use axum::{extract::Request, response::Response, routing::MethodRouter};
use serde_json::Value;
use std::sync::Arc;
use vm2_store::repos::api_keys::KeyWriteHook;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RoleSpec {
    pub name: &'static str,
    pub views: &'static [&'static str],
    pub capabilities: &'static [&'static str],
    pub read_only: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RequestScope {
    pub role: Option<&'static RoleSpec>,
    /// `Some([])` denies every key. Only trusted host code can populate this field.
    pub log_keys: Option<Vec<String>>,
    pub extra: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

pub struct KeyWriteContext<'a> {
    pub auth: &'a AuthContext,
    pub existing: Option<&'a Value>,
    pub deleting: bool,
}

/// A single registration keeps role declarations, guards and response policy together.
#[async_trait::async_trait]
pub trait PanelExtension: Send + Sync {
    /// Register background work on the same role-aware runner as the host jobs.
    fn register_jobs(&self, _jobs: &Arc<vm2_jobs::JobRunner>) {}
    /// Token prefix and hash domain for extension-issued panel sessions.
    fn session_token_prefixes(&self) -> &'static [(&'static str, &'static str)] {
        &[]
    }
    fn session_prefix(&self, _role: &str) -> Option<&'static str> {
        None
    }
    /// The outer option distinguishes an unclaimed token from an invalid signed token.
    async fn signed_session(
        &self,
        _token: &str,
        _now: i64,
    ) -> Option<Option<crate::session::SessionEntry>> {
        None
    }
    fn roles(&self) -> &'static [RoleSpec] {
        &[]
    }
    fn authorize(&self, _method: &str, _path: &str, _role: PanelRole) -> Option<AclDecision> {
        None
    }
    fn routes(&self) -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
        Vec::new()
    }
    fn owns_path(&self, _path: &str) -> bool {
        false
    }
    /// Only for extension-owned paths with their own authentication.
    async fn pre_admit(
        &self,
        _state: &PanelState,
        _meta: &RequestMeta,
        _request: &mut Request,
    ) -> Option<Response> {
        None
    }
    async fn pre_handle(
        &self,
        _state: &PanelState,
        _auth: &mut AuthContext,
        _meta: &RequestMeta,
    ) -> Option<Response> {
        None
    }
    fn rewrite_json_for(&self, _auth: &AuthContext, _path: &str) -> bool {
        false
    }
    async fn rewrite_json(
        &self,
        _auth: &AuthContext,
        _path: &str,
        _value: &mut Value,
    ) -> Result<(), Response> {
        Ok(())
    }
    /// Recheck long-lived subscriptions at delivery, including heartbeat frames.
    fn pool_stream_open(&self, _auth: &AuthContext) -> bool {
        true
    }
    fn filter_pool_event(&self, _auth: &AuthContext, _name: &str, _data: &mut Value) -> bool {
        true
    }
    fn prepare_key(
        &self,
        _ctx: KeyWriteContext<'_>,
        _body: &mut Value,
    ) -> Result<Option<Arc<dyn KeyWriteHook>>, KeyError> {
        Ok(None)
    }
    /// Refresh extension-owned key metadata cache after a concurrent-edit conflict before retry.
    async fn refresh_key_meta(&self) {}
    /// Applied to a request-local copy after the shared list cache. Return false to hide a row.
    fn key_view(&self, _auth: &AuthContext, _meta: &RequestMeta) -> Option<KeyView> {
        None
    }
}

pub type KeyView = Box<dyn Fn(&mut Value) -> bool + Send + Sync>;

impl PanelState {
    pub fn resolve_role(&self, name: &str) -> PanelRole {
        let role = crate::acl::normalize_panel_role(Some(name));
        if role != PanelRole::Unknown {
            return role;
        }
        self.extension
            .as_ref()
            .and_then(|ext| {
                ext.roles()
                    .iter()
                    .find(|r| !r.name.is_empty() && r.name.eq_ignore_ascii_case(name.trim()))
            })
            .map(PanelRole::Extension)
            .unwrap_or(PanelRole::Unknown)
    }
    pub fn authorize(&self, method: &str, path: &str, role: PanelRole) -> AclDecision {
        if role == PanelRole::Unknown {
            return AclDecision::deny(role, crate::acl::MSG_FORBIDDEN_DEFAULT);
        }
        if let PanelRole::Extension(spec) = role
            && spec.read_only
            && (!path.starts_with("/api/panel/") || !matches!(method, "GET" | "HEAD"))
        {
            return AclDecision::deny(role, crate::acl::MSG_FORBIDDEN_DEFAULT);
        }
        if let Some(decision) = self
            .extension
            .as_ref()
            .and_then(|e| e.authorize(method, path, role))
        {
            return decision;
        }
        crate::acl::authorize_panel_route(method, path, Some(role.as_str()))
    }
}

#[derive(Clone)]
pub enum BodySanitizer {
    VmCreate,
    VmPatch,
    SupplierPatch,
    GeminiPatch,
    ApiEndpointWrite,
    ApiKeyCreate,
    /// The raw `:id` path segment of the key being patched.
    ApiKeyPatch(String),
}

#[derive(Debug)]
pub struct SanitizeError {
    pub status: http::StatusCode,
    pub code: &'static str,
    pub message: &'static str,
}

pub struct IntegrationRoute {
    pub panel_path: String,
    pub scopes: &'static [&'static str],
    pub sanitizer: Option<BodySanitizer>,
}

pub trait IntegrationExt: Send + Sync {
    fn match_route(&self, _method: &http::Method, _segments: &[&str]) -> Option<IntegrationRoute> {
        None
    }
    fn extra_allowed(&self, _kind: &BodySanitizer) -> &'static [&'static str] {
        &[]
    }
    fn sanitize_key_write(
        &self,
        _input: &Value,
        _out: &mut serde_json::Map<String, Value>,
        _create: bool,
    ) -> Result<(), SanitizeError> {
        Ok(())
    }
}

/// Host services for lifecycle extensions. Keep concrete gateway planes on the host side.
#[async_trait::async_trait]
pub trait SlotHost: Send + Sync {
    fn lifecycle(&self) -> Arc<vm2_slot::lifecycle::SlotLifecycle>;
    fn store(&self) -> vm2_store::Store;
    fn data_dir(&self) -> &std::path::Path;
    fn is_leader(&self) -> bool;
    fn active_vm_id(&self) -> Option<String>;
    fn operations(&self) -> &dyn crate::handlers::slots::ops::SlotOpsRuntime;
    fn live_nodes(&self) -> Vec<Value>;
    fn unrest(&self, request: scheduler_proto::UnrestRequest) -> scheduler_proto::UnrestResponse;
    fn remove_supplier_tag(&self, vm_id: &str);
    async fn proxy_row(&self, id: &str) -> Option<Value>;
    /// Direct host inventory for reconciliation. Failure must not look like an empty inventory.
    async fn gemini_inventory(&self) -> Result<Value, &'static str>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        acl::{capabilities_for_role, views_for_role},
        config::{Env, PanelConfig},
        state::PanelStateBuilder,
        store::{MemorySessions, MemorySettings, MemoryUsers},
    };
    use axum::{body::Body, http::StatusCode, routing::get};
    use serde_json::json;
    use tower::ServiceExt;

    struct Example;
    #[async_trait::async_trait]
    impl PanelExtension for Example {
        fn session_token_prefixes(&self) -> &'static [(&'static str, &'static str)] {
            &[("kin-panel-example-", "example/v1:")]
        }
        fn roles(&self) -> &'static [RoleSpec] {
            &[RoleSpec {
                name: "observer",
                views: &["usage"],
                capabilities: &["inspect"],
                read_only: true,
            }]
        }
        fn authorize(&self, method: &str, path: &str, role: PanelRole) -> Option<AclDecision> {
            (method == "GET" && path == "/api/panel/sample" && role.as_str() == "observer")
                .then(|| AclDecision::allow(role))
        }
        fn routes(&self) -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
            vec![(
                Method::Get,
                "/api/panel/sample",
                get(|| async {
                    crate::response::json(StatusCode::OK, &json!({"visible":true,"private":1}))
                }),
            )]
        }
        fn owns_path(&self, path: &str) -> bool {
            path == "/sample"
        }
        async fn pre_admit(
            &self,
            _: &PanelState,
            _: &RequestMeta,
            _: &mut Request,
        ) -> Option<Response> {
            Some(crate::response::json(StatusCode::OK, &json!({"page":true})))
        }
        async fn pre_handle(
            &self,
            _: &PanelState,
            auth: &mut AuthContext,
            meta: &RequestMeta,
        ) -> Option<Response> {
            Arc::make_mut(auth.scope.get_or_insert_with(Default::default)).log_keys =
                Some(vec!["id-a".into()]);
            (meta.path == "/api/panel/sample" && meta.search == "?busy")
                .then(|| crate::response::json(StatusCode::CONFLICT, &json!({})))
        }
        fn rewrite_json_for(&self, _: &AuthContext, path: &str) -> bool {
            path == "/api/panel/sample"
        }
        async fn rewrite_json(
            &self,
            auth: &AuthContext,
            _: &str,
            value: &mut Value,
        ) -> Result<(), Response> {
            assert!(auth.scope.is_some());
            value.as_object_mut().unwrap().remove("private");
            Ok(())
        }
        /// Recheck long-lived subscriptions at delivery, including heartbeat frames.
        fn pool_stream_open(&self, _auth: &AuthContext) -> bool {
            true
        }
        fn filter_pool_event(&self, _: &AuthContext, name: &str, data: &mut Value) -> bool {
            data.as_object_mut().unwrap().remove("hidden");
            name != "proxy"
        }
    }
    fn panel(stub: bool) -> PanelState {
        let builder = PanelStateBuilder::new(
            PanelConfig::from_env(Env::from_pairs([("KIN_API_KEY", "sk-test-panel")])),
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        );
        if stub {
            builder.extension(Arc::new(Example)).build()
        } else {
            builder.build()
        }
    }
    #[test]
    fn role_registration_is_local_and_unknown_roles_are_denied() {
        let empty = panel(false);
        let active = panel(true);
        let token = "kin-panel-example-session";
        assert_eq!(
            empty.sessions.session_key(token),
            crate::security::hash_key(token)
        );
        assert_eq!(
            active.sessions.session_key(token),
            crate::security::hash_key(&format!("example/v1:{token}"))
        );
        assert_eq!(empty.resolve_role("user"), PanelRole::User);
        assert!(
            empty
                .authorize("GET", "/api/panel/vms", PanelRole::Admin)
                .ok
        );
        for state in [&empty, &active] {
            let role = state.resolve_role("typo");
            assert_eq!(role, PanelRole::Unknown);
            assert!(views_for_role(role).is_empty() && capabilities_for_role(role).is_empty());
            assert!(!state.authorize("GET", "/api/panel/vms", role).ok);
        }
        assert_eq!(empty.resolve_role("observer"), PanelRole::Unknown);
        let role = active.resolve_role(" Observer ");
        assert_eq!(views_for_role(role), ["usage"]);
        assert_eq!(capabilities_for_role(role), ["inspect"]);
        assert_eq!(json!(role), "observer");
        assert!(active.authorize("GET", "/api/panel/sample", role).ok);
        assert!(!active.authorize("POST", "/api/panel/sample", role).ok);
        assert!(!active.authorize("GET", "/api/panel/vms", role).ok);
    }
    #[tokio::test]
    async fn extension_routes_guard_and_json_transform_apply_at_the_gate() {
        async fn call(stub: bool, path: &str) -> (StatusCode, Value) {
            let app = crate::app::panel_app(panel(stub));
            let mut req = Request::builder().uri(path).body(Body::empty()).unwrap();
            if path.starts_with("/api/") {
                req.extensions_mut()
                    .insert(crate::app::IntegrationDelegated);
            }
            let res = app.oneshot(req).await.unwrap();
            let code = res.status();
            let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
                .await
                .unwrap();
            (code, serde_json::from_slice(&bytes).unwrap())
        }
        assert_eq!(
            call(false, "/api/panel/sample").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(true, "/api/panel/sample").await,
            (StatusCode::OK, json!({"visible":true}))
        );
        assert_eq!(
            call(true, "/api/panel/sample?busy").await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(call(true, "/sample").await.1, json!({"page":true}));
    }
    #[test]
    fn log_keys_and_pool_frames_are_restricted_only_for_scoped_requests() {
        use crate::{
            streams::pool::filter_frame,
            usage::{Query, logs_owner, usage_log_filters},
        };
        use vm2_store::usage_logs_view::build_filter_with;
        let mut auth = AuthContext::master();
        let q = Query::parse("");
        assert_eq!(logs_owner(&auth, &q), None);
        assert!(usage_log_filters(&auth, &q)["owner_user_id"].is_null());
        auth.scope = Some(Arc::new(RequestScope {
            log_keys: Some(vec!["k".into()]),
            ..Default::default()
        }));
        let owner = logs_owner(&auth, &q).unwrap();
        assert_eq!(owner, "keys:k");
        for scope in [owner.as_str(), "keys:"] {
            if scope == "keys:" {
                Arc::make_mut(auth.scope.as_mut().unwrap()).log_keys = Some(vec![]);
            }
            let filters = usage_log_filters(&auth, &q);
            assert_eq!(filters["owner_user_id"], scope);
            let built = build_filter_with(&filters, &[], false);
            assert_eq!(
                crate::live_logs::entry_belongs_to_owner(
                    &json!({"api_key_id":"k"}),
                    Some(scope),
                    &Default::default()
                ),
                scope != "keys:"
            );
            assert_eq!(
                built.matches_owner(&json!({"api_key_id":"k"}), false, |_| false),
                scope != "keys:"
            );
            assert!(!built.matches_owner(
                &json!({"api_key_id":"other","user_id":scope}),
                true,
                |_| true
            ));
        }
        struct Noop;
        impl PanelExtension for Noop {}
        let frame = bytes::Bytes::from_static(b"event: seats\ndata: {\"hidden\":true}\n\n");
        assert_eq!(
            filter_frame(&Noop, &auth, frame.clone()),
            Some(frame.clone())
        );
        assert_eq!(
            filter_frame(&Example, &auth, frame).unwrap(),
            "event: seats\ndata: {}\n\n"
        );
        assert!(filter_frame(&Example, &auth, "event: proxy\ndata: {}\n\n".into()).is_none());
    }
}
