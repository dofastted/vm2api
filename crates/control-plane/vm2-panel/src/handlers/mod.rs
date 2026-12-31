//! Implemented endpoint handlers. Each group adds its `(method, path) -> MethodRouter` pairs to
//! [`registry`]; anything listed in the route table without an entry here answers 501.

pub mod analytics;
pub mod auth;
pub mod backups;
pub mod cluster;
pub mod cluster_manager;
pub mod computer_specs;
pub mod crag;
pub mod dbmetrics;
pub mod integration;
pub mod jsval;
pub mod kernels;
pub mod keys;
pub mod keyscope;
pub mod logs;
pub mod machines;
pub mod onboarding;
pub mod p7util;
pub mod plugins;
pub mod pricing;
pub mod proxies;
pub mod proxy_view;
pub mod release;
pub mod remediation;
pub mod request_logs;
pub mod risk;
pub mod scheduler_pools;
pub mod settings;
pub mod siwc_terms;
pub mod slots;
pub mod statistics;
pub mod streams;
pub mod tickets;
pub mod usage_logs;
pub mod users;
pub mod vm_pools;
pub mod ws;

use crate::node_headers::NodeHeaders;
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::routing::MethodRouter;

/// Per-request facts captured by the gate before routing (request extension).
#[derive(Clone, Debug)]
pub struct RequestMeta {
    pub method: String,
    /// Request target exactly as received (`req.url`).
    pub raw_url: String,
    /// WHATWG-normalized pathname (`url.pathname`), what routing and the ACL see.
    pub path: String,
    /// `url.search` (`?...` or empty).
    pub search: String,
    pub headers: NodeHeaders,
    pub remote_addr: Option<String>,
    /// TLS terminated in this process (`req.socket.encrypted`).
    pub encrypted: bool,
}

impl RequestMeta {
    /// `clientIp(req)`.
    pub fn client_ip(&self) -> String {
        crate::origin::client_ip(&self.headers, self.remote_addr.as_deref())
    }

    /// `sameOriginPost(req, cfg.base_url)`.
    pub fn same_origin_post(&self, base_url: Option<&str>) -> bool {
        crate::origin::same_origin_post(&self.headers, self.encrypted, base_url)
    }
}

/// Handlers keyed by `(method, path pattern)` exactly as written in the route table.
pub fn registry() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    let mut out = Vec::new();
    out.extend(auth::handlers());
    out.extend(logs::handlers());
    out.extend(usage_logs::handlers());
    out.extend(request_logs::handlers());
    out.extend(statistics::handlers());
    out.extend(pricing::handlers());
    out.extend(dbmetrics::handlers());
    out.extend(release::handlers());
    out.extend(streams::handlers());
    out.extend(tickets::handlers());
    out.extend(users::handlers());
    out.extend(keys::handlers());
    out.extend(integration::handlers());
    out.extend(onboarding::handlers());
    out.extend(ws::handlers());
    out.extend(crag::handlers());
    out.extend(kernels::handlers());
    out.extend(risk::handlers());
    out.extend(backups::handlers());
    out.extend(settings::handlers());
    out.extend(siwc_terms::handlers());
    out.extend(vm_pools::handlers());
    out.extend(proxies::handlers());
    out.extend(cluster::handlers());
    out.extend(machines::handlers());
    out.extend(scheduler_pools::handlers());
    out.extend(crate::p10::handlers());
    out.extend(slots::handlers());
    out.extend(computer_specs::handlers());
    out.extend(plugins::handlers());
    out.extend(remediation::handlers());
    out.extend(analytics::handlers());
    out
}
