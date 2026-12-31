pub mod spec;

pub mod auth;
pub mod backups;
pub mod billing;
pub mod cluster;
pub mod crag;
pub mod gemini;
pub mod keys;
pub mod logs;
pub mod machines;
pub mod misc;
pub mod notify;
pub mod plugins;
pub mod pools;
pub mod proxies;
pub mod risk;
pub mod settings;
pub mod siwc;
pub mod users;
pub mod vms;

use crate::state::PanelState;
use axum::Router;
use axum::response::Response;
use axum::routing::MethodRouter;
use spec::{Method, RouteSpec};
use std::collections::BTreeMap;

pub const GROUPS: &[(&str, &[RouteSpec])] = &[
    ("auth", auth::ROUTES),
    ("vms", vms::ROUTES),
    ("crag", crag::ROUTES),
    ("gemini", gemini::ROUTES),
    ("cluster", cluster::ROUTES),
    ("machines", machines::ROUTES),
    ("misc", misc::ROUTES),
    ("risk", risk::ROUTES),
    ("proxies", proxies::ROUTES),
    ("pools", pools::ROUTES),
    ("keys", keys::ROUTES),
    ("settings", settings::ROUTES),
    ("siwc", siwc::ROUTES),
    ("logs", logs::ROUTES),
    ("billing", billing::ROUTES),
    ("users", users::ROUTES),
    ("backups", backups::ROUTES),
    ("notify", notify::ROUTES),
    ("plugins", plugins::ROUTES),
];

pub fn all_routes() -> impl Iterator<Item = &'static RouteSpec> {
    GROUPS.iter().flat_map(|(_, routes)| routes.iter())
}

pub fn not_found_for(path: &str) -> Response {
    if path.starts_with("/admin") {
        crate::response::server_not_found(path)
    } else if path.starts_with("/api/panel/cluster/") {
        crate::handlers::cluster::cluster_not_found()
    } else {
        crate::response::panel_route_not_found()
    }
}

async fn fallback(uri: http::Uri) -> Response {
    not_found_for(uri.path())
}

pub fn router(state: PanelState) -> Router {
    router_with(state, Vec::new())
}

/// Extra handlers must exist in the route table and override built-in handlers for the same route.
pub fn router_with(
    state: PanelState,
    extra: Vec<(Method, &'static str, MethodRouter<PanelState>)>,
) -> Router {
    let mut handlers: BTreeMap<(Method, &'static str), MethodRouter<PanelState>> = BTreeMap::new();
    for (method, path, mr) in crate::handlers::registry().into_iter().chain(extra) {
        handlers.insert((method, path), mr);
    }
    let mut by_path: BTreeMap<&'static str, Vec<&'static RouteSpec>> = BTreeMap::new();
    for spec in all_routes() {
        by_path.entry(spec.path).or_default().push(spec);
    }
    let mut router: Router<PanelState> = Router::new();
    for (path, specs) in by_path {
        let mut mr: MethodRouter<PanelState> = MethodRouter::new();
        for spec in specs {
            let handler = handlers.remove(&(spec.method, spec.path));
            mr = match handler {
                Some(h) => mr.merge(h),
                None => {
                    let (m, p) = (spec.method.as_str(), spec.path);
                    mr.on(spec.method.filter(), move || async move {
                        crate::response::not_implemented(m, p)
                    })
                }
            };
        }
        let mr = mr.fallback(fallback);
        router = router.route(&spec::get(path).axum_path(), mr);
    }
    debug_assert!(
        handlers.is_empty(),
        "handlers without a route table entry: {:?}",
        handlers.keys().collect::<Vec<_>>()
    );
    if let Some(ext) = &state.extension {
        let mut additional = BTreeMap::<&str, MethodRouter<PanelState>>::new();
        for (_, path, mr) in ext.routes() {
            let previous = additional.remove(path).unwrap_or_default();
            additional.insert(path, previous.merge(mr));
        }
        for (path, handler) in additional {
            router = router.route(&spec::get(path).axum_path(), handler.fallback(fallback));
        }
    }
    router.fallback(fallback).with_state(state)
}
