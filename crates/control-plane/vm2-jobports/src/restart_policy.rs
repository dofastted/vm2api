//! Metadata update only: never start, stop, restart, or recreate containers.

use std::sync::Arc;

use vm2_slot::docker_api::{DockerApi, DockerError, UpdateRequest};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::naming::container_name;
use vm2_slotjobs::misc::RestartPolicyPort;
use vm2_slotjobs::world::BoxFut;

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
