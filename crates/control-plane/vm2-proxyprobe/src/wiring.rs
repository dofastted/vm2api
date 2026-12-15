//! Production adapters: the panel's `ProxyNet` (probe / probe-all / anthropic / geo routes) and the
//! S9 `ProxyProbePort` (proxy-pool-probe job), both over one [`ProbeLoop`].
//!
//! The panel's `ProxyService` is built before the loop (the loop needs the service), so the
//! service holds a [`LateNet`] that forwards to the loop once it is attached; until then the
//! routes answer `proxy_probe_unwired` (same as before this package).

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde_json::{Value, json};
use vm2_panel::handlers::proxies::{ProxyNet, ProxyService};
use vm2_slot::jscompat_local::json::JsValue;

use crate::probe::ProbeLoop;

/// The panel's network port, attached late.
#[derive(Default)]
pub struct LateNet {
    pub inner: OnceLock<Arc<ProbeLoop>>,
}

fn unwired() -> Value {
    json!({ "ok": false, "error": "proxy_probe_unwired" })
}

/// The public view of one row (`this.publicProxy(current || p)`), built like the panel does.
async fn public_row(
    svc: &ProxyService,
    lp: &ProbeLoop,
    id: &str,
    fallback: Option<Value>,
) -> Value {
    let ctl = svc.ctl.lock().await;
    match ctl.pool.pool.row(id) {
        Some(row) => {
            let anthropic = lp.anthropic_result_of(row);
            let mut v = vm2_panel::handlers::proxy_view::public_proxy(
                row,
                &ctl.pool.config,
                &vm2_panel::handlers::proxy_view::SlotFacts {
                    vms: &[],
                    nodes: &[],
                },
                anthropic.as_ref(),
            );
            v["node_latency"] = lp.node_latency_of(id);
            v
        }
        None => fallback.unwrap_or(Value::Null),
    }
}

#[async_trait]
impl ProxyNet for LateNet {
    /// `probeById(id)` → `{ ok, proxy, probe }`.
    async fn probe(&self, svc: &ProxyService, id: &str) -> Value {
        let Some(lp) = self.inner.get() else {
            return unwired();
        };
        let r = lp.probe_by_id(id).await;
        if r.get("ok") != Some(&Value::Bool(true)) {
            return r;
        }
        json!({ "ok": true, "proxy": public_row(svc, lp, id, None).await, "probe": r["probe"] })
    }

    /// `probeAll({ onlyEnabled: true })`.
    async fn probe_all(&self, _svc: &ProxyService) -> Value {
        match self.inner.get() {
            Some(lp) => lp.probe_all(true).await,
            None => unwired(),
        }
    }

    /// `probeAnthropicById(id)` → `{ ok, proxy, anthropic }`.
    async fn anthropic(&self, svc: &ProxyService, id: &str) -> Value {
        let Some(lp) = self.inner.get() else {
            return unwired();
        };
        let r = lp.probe_anthropic_by_id(id).await;
        if r.get("ok") != Some(&Value::Bool(true)) {
            return r;
        }
        json!({ "ok": true, "proxy": public_row(svc, lp, id, None).await, "anthropic": r["anthropic"] })
    }

    /// `detectGeo(id, { force })` → `{ ok, cached?, proxy, geo, geo_v6 }` / `{ ok: false, error, proxy? }`.
    async fn geo(&self, svc: &ProxyService, id: &str, force: bool) -> Value {
        let Some(lp) = self.inner.get() else {
            return unwired();
        };
        let (mut r, _) = lp.detect_geo(id, force, true).await;
        let with_proxy = r
            .as_object_mut()
            .and_then(|m| m.remove("with_proxy"))
            .is_some_and(|v| v == Value::Bool(true));
        if with_proxy {
            let p = public_row(svc, lp, id, None).await;
            // `{ ok, cached, proxy, geo, geo_v6 }` / `{ ok:false, error, proxy, geo, geo_v6 }` order.
            let mut out = serde_json::Map::new();
            for k in ["ok", "error", "cached"] {
                if let Some(v) = r.get(k) {
                    out.insert(k.into(), v.clone());
                }
            }
            out.insert("proxy".into(), p);
            for k in ["geo", "geo_v6"] {
                if let Some(v) = r.get(k) {
                    out.insert(k.into(), v.clone());
                }
            }
            return Value::Object(out);
        }
        r
    }

    async fn geo_all(&self, _svc: &ProxyService, only_enabled: bool, force: bool) -> Value {
        match self.inner.get() {
            Some(lp) => lp.detect_geo_all(only_enabled, force).await,
            None => unwired(),
        }
    }
}

/// The proxy-pool-probe job port.
pub struct ProbeJob(pub Arc<ProbeLoop>);

impl vm2_slotjobs::misc::ProxyProbePort for ProbeJob {
    /// `startScheduler`: off when `config.enabled` is false; `probe_interval_min || 10` minutes.
    fn interval_ms(&self) -> Option<i64> {
        let ctl = self.0.svc.ctl.try_lock().ok()?;
        ctl.pool.probe_interval_ms()
    }
    fn probe_all<'a>(&'a self) -> vm2_slotjobs::world::BoxFut<'a, ()> {
        Box::pin(async move { self.0.tick().await })
    }
}

/// `fillVmTimezoneFromExit(projectRoot, proxyPool, vmId)` → the zone to write (`None` = keep).
/// Only a slot with a bound exit and no valid zone gets one; the zone comes from the bound row's
/// stored geo, detecting it through the exit when unknown (`syncVmTimezoneFromProxy` with
/// `force: true`). Node-local exits of node slots without a row are not resolved here (Rust
/// keeps them unset; see DIFFERENCES PROBE-03).
pub async fn timezone_from_exit(
    lp: &ProbeLoop,
    vm: &vm2_slot::jscompat_local::json::JsObject,
) -> Option<String> {
    let bound = vm
        .get("proxy")
        .and_then(|p| p.get("id"))
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)?;
    let current = vm
        .get("timezone")
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    if !vm2_core::routing::tz::valid_timezone_str(&current).is_empty() {
        return None;
    }
    let node = vm
        .get("node_id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string);
    let local = vm2_slot::naming::is_local_egress_id(&bound);
    // The row whose geo describes this slot's exit.
    let row_id = match (&node, local) {
        (Some(n), true) => {
            let r = vm2_slot::naming::local_egress_id_for_node(n);
            let has = lp.svc.ctl.lock().await.pool.pool.row(&r).is_some();
            if !has {
                return None;
            }
            r
        }
        _ => bound,
    };
    let zone = {
        let ctl = lp.svc.ctl.lock().await;
        ctl.pool
            .pool
            .row(&row_id)
            .and_then(|r| r.get("geo_timezone"))
            .map(JsValue::to_js_string)
            .map(|z| vm2_core::routing::tz::valid_timezone_str(&z))
            .unwrap_or_default()
    };
    if !zone.is_empty() {
        return Some(zone);
    }
    let (r, _) = lp.detect_geo(&row_id, false, true).await;
    if r.get("ok") != Some(&Value::Bool(true)) {
        return None;
    }
    let z = vm2_core::routing::tz::valid_timezone(r.pointer("/geo/timezone"));
    (!z.is_empty()).then_some(z)
}
