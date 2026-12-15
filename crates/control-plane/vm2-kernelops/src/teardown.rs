//! The destroy callback `HostSubscription::teardown(vm, destroy)` runs (admin/panel-routes.mjs:948
//! `teardownSlot` → `destroySlot(vm, { requireConfirmation })`): vm2-slot's
//! [`vm2_slot::teardown::destroy_slot`] mapped to vm2-crag's `TeardownResult`.
//!
//! `teardown_confirmed` is set only when vm2-slot confirmed the container is gone (an Engine 404
//! that names the container, X13 / D12); an unreachable daemon, a failed `rm -f`, a container
//! still present after removal or an unexpected id all answer `ok: false` without confirmation,
//! so the H2 seat is never released for them (vm2-crag C-01 / H2).

use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_crag::CragResult;
use vm2_crag::subscription::BoxFut;
use vm2_crag::subscription::roster::TeardownResult;
use vm2_slot::docker_api::DockerApi;
use vm2_slot::interfaces::Destroyed;
use vm2_slot::teardown::{TeardownError, destroy_slot};

/// `destroySlot(vm, { requireConfirmation })` over a Docker API.
pub async fn destroy_confirmed<D: DockerApi>(api: &D, vm: &Value) -> TeardownResult {
    let js = vm2_slot::json_bridge::from_serde(vm);
    match destroy_slot(api, &js).await {
        Ok(d) => {
            let mut extra = Map::new();
            extra.insert(
                "action".into(),
                json!(match d {
                    Destroyed::Removed => "removed",
                    Destroyed::Absent => "absent",
                }),
            );
            TeardownResult {
                ok: true,
                teardown_confirmed: true,
                reclaim_pending: false,
                extra,
            }
        }
        Err(e) => {
            let mut extra = Map::new();
            extra.insert("code".into(), json!("vm_teardown_unconfirmed"));
            extra.insert(
                "error".into(),
                json!(match &e {
                    TeardownError::VmIdRequired => "vm id required".to_string(),
                    other => other.to_string(),
                }),
            );
            TeardownResult {
                ok: false,
                teardown_confirmed: false,
                reclaim_pending: false,
                extra,
            }
        }
    }
}

/// The `destroy` closure for `HostSubscription::teardown`: `require_confirmation` is what the
/// subscription asks for a seat-holding slot; vm2-slot's destroy always confirms, so it is only
/// recorded. The closure owns its inputs (`'static`).
pub fn destroy_callback<D>(
    api: Arc<D>,
    vm: Value,
) -> impl FnOnce(bool) -> BoxFut<'static, CragResult<TeardownResult>> + Send
where
    D: DockerApi + Send + Sync + 'static,
{
    move |_require_confirmation| {
        Box::pin(async move { Ok(destroy_confirmed(api.as_ref(), &vm).await) })
    }
}

/// Convenience: the slot record as the teardown sees it.
pub fn teardown_view(vm: &Value) -> Value {
    vm.clone()
}
