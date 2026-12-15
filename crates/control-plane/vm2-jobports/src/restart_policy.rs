//! `restart-policy-sync` (server.mjs:3408 → vm/vm-runtime.mjs:727 `syncLocalSlotRestartPolicies`): at
//! activation, every local, non-host slot whose policy should be `no` (CRAG, or an exit that is not the
//! local egress) and whose container's policy is something else gets `docker update --restart no`.
//!
//! The decision (`slotRestartPolicy`, the target filter, throw-on-first-error) is vm2-slotjobs'
//! `sync_restart_policies`; this is the Docker half on the local Engine:
//! * `inspectContainerOutcome(containerName(vm.id))`: found → its `HostConfig.RestartPolicy.Name`;
//!   **missing only on an Engine 404 that names the container** (vm2-slot `DockerError::NotFound`);
//!   anything else is an error (Node throws `slot restart policy <id>: <error>` and stops the pass);
//! * `docker update --restart no <name>`: `POST /containers/{id}/update` with
//!   `{"RestartPolicy":{"Name":"no","MaximumRetryCount":0}}` (what the CLI sends).
//!
//! A metadata update only: never starts, stops, restarts or recreates a container (Node's comment:
//! "Migrate existing local slots in place, including paused ones; never start or recreate them").

use std::sync::Arc;

use vm2_slot::docker_api::{DockerApi, DockerError, UpdateRequest};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::naming::container_name;
use vm2_slotjobs::misc::RestartPolicyPort;
use vm2_slotjobs::world::BoxFut;

/// The local daemon (node slots are skipped by the sync itself).
pub struct EngineRestartPolicy<D> {
    pub docker: Arc<D>,
}

fn id_of(vm: &JsObject) -> String {
    vm.get("id").map(JsValue::to_js_string).unwrap_or_default()
}

fn describe(e: &DockerError) -> String {
    match e {
        DockerError::NotFound => "not found".into(),
        DockerError::Unreachable(m) => m.clone(),
        DockerError::Api { message, .. } => message.clone(),
    }
}

impl<D: DockerApi + 'static> RestartPolicyPort for EngineRestartPolicy<D> {
    fn current_policy<'a>(
        &'a self,
        vm: &'a JsObject,
    ) -> BoxFut<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            match self.docker.inspect(&container_name(&id_of(vm))).await {
                // An empty policy (`''`) is not `no`: Node updates it.
                Ok(found) => Ok(Some(
                    found
                        .inspected
                        .info
                        .restart_policy
                        .clone()
                        .unwrap_or_default(),
                )),
                Err(DockerError::NotFound) => Ok(None),
                Err(e) => Err(describe(&e)),
            }
        })
    }

    fn update<'a>(&'a self, vm: &'a JsObject, policy: &'a str) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let req = UpdateRequest {
                restart_policy: Some(policy.to_string()),
                ..UpdateRequest::default()
            };
            self.docker
                .update(&container_name(&id_of(vm)), &req)
                .await
                .map_err(|e| describe(&e))
        })
    }
}
