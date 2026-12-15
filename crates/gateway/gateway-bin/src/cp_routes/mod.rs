//! Wave 4.1 native Rust control-plane route modules mounted into `vm2-panel` (`panel_app_with`)
//! and `gateway-bin` (`other` group).
//!
//! All handlers share the single `GatewayStore` PG pool (`vm2_store::Store::from_gateway`), the
//! single `Arc<SchedulerEngine>`, `HostCredentialsService`, `ClusterManager`, `VmStore`,
//! `RoutingRuntime`, `PolicyStore`, and `JudgeHealth`.

pub mod api_endpoints;
pub mod artifacts;
pub mod codex_catalog;
pub mod codex_cred_runtime;
pub mod inference_extra;
pub mod integration_v1;
pub mod jev_ops;
pub mod other_routes;
pub mod vm_codex;

use crate::codex_cooldown_revalidation::CodexCooldownRevalidator;
use crate::codex_supervisor::CodexKernelSupervisor;
use crate::handover::HandoverCoordinator;
use axum::routing::MethodRouter;
use reqwest::Client;
use scheduler_core::SchedulerEngine;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use vm2_catalog::PolicyStore;
use vm2_cluster::manager::ClusterManager;
use vm2_hostports::credentials::HostCredentialsService;
use vm2_panel::routes::spec::Method;
use vm2_panel::routing::RoutingRuntime;
use vm2_panel::state::PanelState;
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::health::JudgeHealth;
use vm2_slot::vm_file::VmStore;
use vm2_store::Store as Vm2Store;

/// Shared state injected via `axum::Extension<Arc<CpRoutesState>>` into all Wave 4.1 control-plane
/// handlers mounted inside `vm2-panel`'s gate middleware.
pub struct CpRoutesState {
    pub project_root: PathBuf,
    pub data_dir: PathBuf,
    pub public_base_url: Option<String>,
    pub vm2_store: Vm2Store,
    pub gateway_store: Arc<gateway_store::GatewayStore>,
    pub vm_store: Arc<VmStore>,
    pub routing: Arc<RoutingRuntime>,
    pub policy_store: Arc<PolicyStore>,
    pub credentials: Arc<HostCredentialsService>,
    pub cluster: Arc<ClusterManager>,
    pub engine: Arc<SchedulerEngine>,
    pub jev_builtins: Arc<JevBuiltins>,
    pub jev_health: Arc<JudgeHealth>,
    pub resync_wake: Option<Arc<Notify>>,
    pub http_direct: Client,
    pub codex_supervisor: Arc<CodexKernelSupervisor>,
    pub handover: Arc<HandoverCoordinator>,
    pub cooldown_revalidator: Arc<CodexCooldownRevalidator>,
}

impl CpRoutesState {
    pub fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    pub fn now_iso() -> String {
        vm2_store::jscompat_local::iso_from_ms(Self::now_ms())
    }

    /// Wake embedded topology resync + invalidate local/Redis caches + publish PG invalidation.
    pub fn notify_topology_resync(&self, reason: &str, scopes: &[&str]) {
        if let Some(ref wake) = self.resync_wake {
            wake.notify_one();
        }
        let store = Arc::clone(&self.gateway_store);
        let reason_s = reason.to_owned();
        let prefixes: Vec<String> = if scopes.is_empty() {
            vec![
                "scheduler_pools".to_owned(),
                "routing".to_owned(),
                "vms".to_owned(),
                "api_endpoints".to_owned(),
            ]
        } else {
            scopes.iter().map(|s| (*s).to_owned()).collect()
        };
        tokio::spawn(async move {
            let _ = store
                .cache
                .invalidate_prefixes_async(&prefixes, Some(&reason_s))
                .await;
            store
                .cache
                .publish_invalidation(&prefixes, Some(&store.db))
                .await;
        });
    }

    /// Build a bounded `reqwest::Client` optionally routed through an HTTP/HTTPS/SOCKS5 proxy.
    pub fn build_http_client(
        &self,
        proxy_url: Option<&str>,
        timeout: Duration,
    ) -> Result<Client, String> {
        let px = proxy_url.map(str::trim).filter(|s| !s.is_empty()).map(|s| {
            if let Some(rest) = s.strip_prefix("socks5://") {
                format!("socks5h://{rest}")
            } else if let Some(rest) = s.strip_prefix("SOCKS5://") {
                format!("socks5h://{rest}")
            } else {
                s.to_owned()
            }
        });
        let mut builder = Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none());
        if let Some(proxy_str) = px {
            let proxy =
                reqwest::Proxy::all(&proxy_str).map_err(|e| format!("invalid proxy url: {e}"))?;
            builder = builder.proxy(proxy);
        }
        builder
            .build()
            .map_err(|e| format!("http client build failed: {e}"))
    }
}

/// Every Wave 4.1 handler passed as `extra` into `vm2_panel::app::panel_app_with`.
pub fn all_extra_routes() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    let mut out = Vec::new();
    out.extend(vm_codex::handlers());
    out.extend(artifacts::handlers());
    out.extend(api_endpoints::handlers());
    out.extend(codex_catalog::handlers());
    out.extend(jev_ops::handlers());
    out.extend(other_routes::panel_handlers());
    out
}
