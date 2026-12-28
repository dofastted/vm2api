//! Wave 4.1 native Rust control-plane route modules mounted into `vm2-panel` (`panel_app_with`)
//! and `gateway-bin` (`other` group).
//!
//! All handlers share the single `GatewayStore` PG pool (`vm2_store::Store::from_gateway`), the
//! single `Arc<SchedulerEngine>`, `HostCredentialsService`, `ClusterManager`, `VmStore`,
//! `RoutingRuntime`, `PolicyStore`, and `JudgeHealth`.

pub mod api_endpoints;
pub mod artifacts;
mod codex_batch;
pub mod codex_catalog;
pub mod codex_cred_runtime;
mod codex_media;
pub mod codex_siwc;
pub mod codex_skydive;
mod codex_sound;
pub mod codex_transcribe;
pub mod codex_video;
pub mod inference_extra;
pub mod integration_v1;
pub mod jev_ops;
pub mod other_routes;
pub mod vm_codex;

use crate::codex_cooldown_revalidation::CodexCooldownRevalidator;
use crate::codex_supervisor::CodexKernelSupervisor;
use crate::cp_routes::codex_cred_runtime::GptPolicyCache;
use crate::handover::HandoverCoordinator;
use axum::routing::MethodRouter;
use reqwest::Client;
use scheduler_core::SchedulerEngine;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use vm2_catalog::PolicyStore;
use vm2_cluster::manager::ClusterManager;
use vm2_hostports::credentials::HostCredentialsService;
use vm2_panel::routes::spec::Method;
use vm2_panel::routing::RoutingRuntime;
use vm2_panel::state::PanelState;
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::client::JevClient;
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
    pub gpt_policy: Arc<GptPolicyCache>,
    pub credentials: Arc<HostCredentialsService>,
    pub cluster: Arc<ClusterManager>,
    pub engine: Arc<SchedulerEngine>,
    pub jev_builtins: Arc<JevBuiltins>,
    /// `Vm2RiskEngine`'s judge client (the one that reviews traffic).
    pub jev_client: Arc<JevClient>,
    pub resync_wake: Option<Arc<Notify>>,
    pub http_direct: Client,
    pub codex_supervisor: Arc<CodexKernelSupervisor>,
    pub(crate) codex_per_slot_refresher: Arc<crate::wiring::CodexPerSlotRefresher>,
    pub desktop: Option<Arc<vm2_hostports::desktop::SlotDesktop>>,
    pub handover: Arc<HandoverCoordinator>,
    pub cooldown_revalidator: Arc<CodexCooldownRevalidator>,
    pub supplier_tags: Arc<vm2_hostports::stores::SupplierTagStore>,
    pub slots_list_cache: Option<Arc<OnceLock<Arc<vm2_panel::handlers::slots::cache::ListCache>>>>,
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

    /// Wake embedded topology resync and invalidate the caches of the written `tables`
    /// (`vm2_store::cache::topology_prefixes`) through the store's hub, which is bridged to the
    /// data-plane cache (L1 + listeners now, Redis + peers asynchronously).
    pub fn notify_topology_resync(&self, _reason: &str, tables: &[&str]) {
        if tables
            .iter()
            .any(|t| *t == "codex_slot_runtime" || *t == "vms")
        {
            if let Some(cache) = self.slots_list_cache.as_ref().and_then(|slot| slot.get()) {
                cache.invalidate();
            }
        }
        if let Some(ref wake) = self.resync_wake {
            wake.notify_one();
        }
        self.vm2_store
            .cache()
            .invalidate(vm2_store::cache::Invalidation::prefixes(
                vm2_store::cache::topology_prefixes(tables),
            ));
    }

    /// Build a bounded `reqwest::Client` optionally routed through an HTTP/HTTPS/SOCKS5 proxy.
    pub fn build_http_client_with_proxy(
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

    /// Build a bounded `reqwest::Client` optionally routed through an HTTP/HTTPS/SOCKS5 proxy.
    pub fn build_http_client(
        &self,
        proxy_url: Option<&str>,
        timeout: Duration,
    ) -> Result<Client, String> {
        Self::build_http_client_with_proxy(proxy_url, timeout)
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
