use serde_json::Value;
use std::sync::{Arc, Weak};
use vm2_cluster::egress_socks::{NodeEgressSocks, resolve_max_connections};
use vm2_cluster::manager::ClusterManager;
use vm2_panel::handlers::proxies::ProxyService;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::vm_file::Patch;

static NODE_EGRESS: parking_lot::RwLock<Weak<NodeEgress>> = parking_lot::RwLock::new(Weak::new());

pub(crate) struct NodeEgress {
    cluster: Arc<ClusterManager>,
    socks: NodeEgressSocks,
}

impl NodeEgress {
    pub(crate) async fn start(
        cluster: &Arc<ClusterManager>,
        limit: Option<&str>,
    ) -> std::io::Result<Arc<Self>> {
        let manager = cluster.clone();
        let socks = NodeEgressSocks::start(
            Arc::new(move |node, host, port| {
                let conn = manager.conn(&node);
                Box::pin(async move {
                    vm2_cluster::ssh::bridge::forward_out(&*conn?.session, &host, port).await
                })
            }),
            resolve_max_connections(limit),
        )
        .await?;
        let egress = Arc::new(Self {
            cluster: cluster.clone(),
            socks,
        });
        *NODE_EGRESS.write() = Arc::downgrade(&egress);
        Ok(egress)
    }
}

pub(crate) fn local_egress_url(vm: &Value) -> Result<String, &'static str> {
    let Some(node) = vm2_hostports::host::node_id(vm) else {
        return Ok(String::new());
    };
    let egress = NODE_EGRESS
        .read()
        .upgrade()
        .ok_or("node_egress_unavailable")?;
    // Fail before invoking a credential worker. CONNECT checks the current link again.
    egress
        .cluster
        .conn(&node)
        .map_err(|_| "node_egress_unavailable")?;
    Ok(egress.socks.url(&node))
}

/// Replace the whole record rather than merging so transform-deleted keys (e.g. `auto_stop`) do not linger.
pub fn write_whole_record(vm: &mut JsObject, f: impl FnOnce(&mut Value)) -> Patch {
    let mut v = vm2_slot::json_bridge::to_serde(&JsValue::Object(vm.clone()));
    f(&mut v);
    match vm2_slot::json_bridge::from_serde(&v) {
        JsValue::Object(o) => {
            *vm = o;
            Patch::Mutated
        }
        _ => Patch::Skip,
    }
}

pub fn pool_ipv6_enabled(svc: Option<&ProxyService>) -> bool {
    let Some(svc) = svc else {
        return false;
    };
    let Some(ctl) = crate::cp_wire::gemini::exit_ctl(svc) else {
        tracing::warn!(
            "[proxy] the proxy pool is busy: the IPv6 switch could not be read and counts as off for this call, whatever it is set to"
        );
        return false;
    };
    crate::cp_wire::egress::ipv6_enabled(Some(&ctl.pool.config))
}

pub fn dead_slot_reap(routing: &Value) -> vm2_oauth::revocation::DeadSlotReapConfig {
    vm2_oauth::revocation::normalize_dead_slot_reap_config(routing.get("dead_slot_reap"))
}

/// Only query the pool lock for IPv6 config when the exit would otherwise be blocked by IPv6 policy.
pub fn refresh_slot_ref(
    project_root: &std::path::Path,
    id: &str,
    vm: &Value,
    ipv6_enabled: impl FnOnce() -> bool,
) -> vm2_oauth::refresh::SlotRef {
    let proxy = vm.get("proxy");
    let blocked =
        vm2_oauth::monitor::proxy_blocked_reason(proxy, false).filter(|_| !ipv6_enabled());
    let egress = if let Some(r) = blocked {
        vm2_oauth::worker::EgressView::Blocked(r.into())
    } else if vm2_oauth::monitor::is_local_egress_proxy(proxy) {
        vm2_oauth::worker::EgressView::Local(local_egress_url(vm).map_err(str::to_owned))
    } else {
        let js = proxy.map(vm2_slot::json_bridge::from_serde);
        match vm2_slot::socks::socks_proxy_url(js.as_ref(), "socks5h") {
            Ok(u) if !u.is_empty() => vm2_oauth::worker::EgressView::Bound(u),
            _ => vm2_oauth::worker::EgressView::Unbound,
        }
    };
    vm2_oauth::refresh::SlotRef {
        home_dir: project_root.join("vms").join(id).join("cli-home"),
        vm_id: id.to_owned(),
        egress,
    }
}

pub fn oauth_slot_ref(
    project_root: &std::path::Path,
    vm: &Value,
    proxies: &ProxyService,
) -> Option<vm2_oauth::refresh::SlotRef> {
    let id = vm.get("id")?.as_str()?;
    Some(refresh_slot_ref(project_root, id, vm, || {
        pool_ipv6_enabled(Some(proxies))
    }))
}
