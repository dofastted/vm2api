//! SLOTFIX 12-13: the refresh monitor's / in-hop refresh's view of a slot record, kept in one
//! place so the two background writers stay equal to Node.
//!
//! * [`write_whole_record`]: a vm2-oauth record transform (`persistOauthToVm`,
//!   `markVmRefreshError`, `clearUpgradeRequired`) is the next vm.json **as a whole**, like Node's
//!   `atomicWriteJson(vmPath, vm)` after mutating the parsed record (oauth-credentials.mjs:1369-1375).
//!   Merging it into the old record (`Patch::Assign`, set-only) kept every key the transform
//!   deleted: a pending `auto_stop` of a refresh-recovered organization_disabled slot (so the reaper
//!   still stopped it), the top-level `temp_unschedulable_*`, a `no_credential` / `oauth_cleared`
//!   `unschedulable` next to `schedulable: true`. The panel refresh path (credw/refresh.rs) and the
//!   usage probe (usage.rs) already write the whole record.
//!
//!   The read, the transform and the write happen inside one `VmStore::patch` closure on the slot
//!   queue, so the transform sees the record as it is at that moment (a `proxy` written by another
//!   writer just before is read here and written back unchanged — the transforms never touch it).
//! * [`pool_ipv6_enabled`]: `configuredIpv6Enabled()` (proxy-policy.mjs:5-7) =
//!   `proxy_pool_config.ipv6_enabled === true`, read from the exit controller's pool config like the
//!   panel instead of a hard-coded `false`.
//! * [`dead_slot_reap`]: `routingConfig.dead_slot_reap` (server.mjs:1428-1431), normalized.
//! * [`refresh_slot_ref`] / [`refresh_slot_ref_with`] / [`oauth_slot_ref`]: the refresh single
//!   writer's view of a slot's CLI home and bound egress.

use serde_json::Value;
use std::sync::{Arc, Weak};
use vm2_cluster::egress_socks::{NodeEgressSocks, resolve_max_connections};
use vm2_cluster::manager::ClusterManager;
use vm2_panel::handlers::proxies::ProxyService;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::vm_file::Patch;

// The slot plane owns the listener. Background and in-hop refreshes only have a VM record.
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

/// Apply a vm2-oauth transform to the record and replace it with the result (see module docs).
/// A transform that leaves a non-object is ignored (the record stays as it was).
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

/// `proxy_pool_config.ipv6_enabled === true` of the live exit controller (`false` when the pool
/// is gone or cannot be read from this thread).
pub fn pool_ipv6_enabled(svc: Option<&ProxyService>) -> bool {
    let Some(svc) = svc else {
        return false;
    };
    if let Ok(ctl) = svc.ctl.try_lock() {
        return ctl.pool.config.get("ipv6_enabled") == Some(&JsValue::Bool(true));
    }
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| {
                h.block_on(async {
                    svc.ctl.lock().await.pool.config.get("ipv6_enabled")
                        == Some(&JsValue::Bool(true))
                })
            })
        }
        _ => false,
    }
}

/// [`pool_ipv6_enabled`] for a hot path (the in-hop refresh of a request): an uncontended read
/// refreshes the last value; while another task holds the pool, the last value read is used (the
/// first read ever waits like [`pool_ipv6_enabled`]).
pub struct Ipv6Flag {
    svc: std::sync::Weak<ProxyService>,
    /// 0 = never read, 1 = off, 2 = on.
    last: std::sync::atomic::AtomicU8,
}

impl Ipv6Flag {
    pub fn new(svc: &std::sync::Arc<ProxyService>) -> Self {
        Self {
            svc: std::sync::Arc::downgrade(svc),
            last: std::sync::atomic::AtomicU8::new(0),
        }
    }

    pub fn get(&self) -> bool {
        use std::sync::atomic::Ordering;
        let Some(svc) = self.svc.upgrade() else {
            return false;
        };
        let on = match svc.ctl.try_lock() {
            Ok(ctl) => ctl.pool.config.get("ipv6_enabled") == Some(&JsValue::Bool(true)),
            Err(_) => match self.last.load(Ordering::Relaxed) {
                1 => return false,
                2 => return true,
                _ => pool_ipv6_enabled(Some(&svc)),
            },
        };
        self.last.store(if on { 2 } else { 1 }, Ordering::Relaxed);
        on
    }
}

/// `normalizeDeadSlotReapConfig(routingConfig.dead_slot_reap)`.
pub fn dead_slot_reap(routing: &Value) -> vm2_oauth::revocation::DeadSlotReapConfig {
    vm2_oauth::revocation::normalize_dead_slot_reap_config(routing.get("dead_slot_reap"))
}

/// The refresh slot of a record: `<project>/vms/<id>/cli-home` + the egress view of its proxy
/// with IPv6 exits treated as off (the panel's terminal / usage callers through
/// [`oauth_slot_ref`]; the refresh monitor and in-hop refresh use [`refresh_slot_ref_with`]).
pub fn refresh_slot_ref(
    project_root: &std::path::Path,
    id: &str,
    vm: &Value,
) -> vm2_oauth::refresh::SlotRef {
    refresh_slot_ref_with(project_root, id, vm, false)
}

/// [`refresh_slot_ref`] with `proxyBlockedReason(vm.proxy)` reading the configured IPv6 switch
/// (`configuredIpv6Enabled()`, proxy-policy.mjs:5-12).
pub fn refresh_slot_ref_with(
    project_root: &std::path::Path,
    id: &str,
    vm: &Value,
    ipv6_enabled: bool,
) -> vm2_oauth::refresh::SlotRef {
    let proxy = vm.get("proxy");
    let egress = if let Some(r) = vm2_oauth::monitor::proxy_blocked_reason(proxy, ipv6_enabled) {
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

/// The refresh single writer's view of a slot: its home and its exit (`resolvePanelOauthEgress`:
/// blocked, local egress, or the bound SOCKS5; none = fail closed).
pub fn oauth_slot_ref(
    project_root: &std::path::Path,
    vm: &Value,
) -> Option<vm2_oauth::refresh::SlotRef> {
    let id = vm.get("id")?.as_str()?;
    Some(refresh_slot_ref(project_root, id, vm))
}
