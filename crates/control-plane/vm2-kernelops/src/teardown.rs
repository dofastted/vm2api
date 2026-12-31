//! Set `teardown_confirmed` only when Docker confirms the container is gone so seats are never released on errors.

use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_crag::CragResult;
use vm2_crag::subscription::BoxFut;
use vm2_crag::subscription::roster::TeardownResult;
use vm2_slot::docker_api::DockerApi;
use vm2_slot::interfaces::Destroyed;
use vm2_slot::teardown::{TeardownError, destroy_slot};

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
