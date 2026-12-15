//! vm2-kernelops' [`ReadinessDocker`] (the Docker steps of `subscriptionTargetChecks`,
//! vm-runtime.mjs:449-519) on the slot's own host:
//!
//! * `running` — `docker inspect --format INSPECT_FORMAT <slot>` → `Some(running)` when found;
//!   missing (Engine 404 naming it) **and** daemon errors are `None` (Node: `found.status !==
//!   'found'` refuses the target either way);
//! * `mounts` — `docker inspect --format '{{json .Mounts}}' <slot>` → `{ ok, stdout }`;
//! * `exec` — `docker <slotExecArgv(vm, argv, { user })>` with its timeout → `{ ok, stdout }`
//!   (stdout trimmed like `sh`).

use crate::BoxFut;
use crate::host::DockerHosts;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use vm2_kernelops::subhost::{ReadinessDocker, Step};
use vm2_slot::slot_exec::{SlotExecOpts, SlotRun, slot_exec_container};

pub struct HostReadiness {
    pub docker: Arc<dyn DockerHosts>,
}

fn container(vm: &Value) -> String {
    // `containerName(vm.id)` (the subscription checks name the slot by id, not runtime.container).
    vm2_slot::naming::container_name(vm.get("id").and_then(Value::as_str).unwrap_or(""))
}

impl ReadinessDocker for HostReadiness {
    fn running<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Option<bool>> {
        Box::pin(async move {
            let docker = self.docker.docker_for(vm).await.ok()?;
            let name = container(vm);
            let inspect = docker.inspect_container(&name);
            let doc = tokio::time::timeout(Duration::from_secs(3), inspect)
                .await
                .ok()?
                .ok()??;
            Some(
                doc.get("State")
                    .and_then(|s| s.get("Running"))
                    .is_some_and(vm2_gemini_admin::jsv::truthy),
            )
        })
    }

    fn mounts<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Step> {
        Box::pin(async move {
            let Ok(docker) = self.docker.docker_for(vm).await else {
                return Step::default();
            };
            let name = container(vm);
            let inspect = docker.inspect_container(&name);
            match tokio::time::timeout(Duration::from_secs(3), inspect).await {
                Ok(Ok(Some(doc))) => Step {
                    ok: true,
                    // `{{json .Mounts}}`: compact JSON of the array (`null` when absent).
                    stdout: serde_json::to_string(doc.get("Mounts").unwrap_or(&Value::Null))
                        .unwrap_or_default(),
                },
                _ => Step::default(),
            }
        })
    }

    fn exec<'a>(
        &'a self,
        vm: &'a Value,
        argv: Vec<String>,
        user: Option<&'a str>,
        timeout_ms: u64,
    ) -> BoxFut<'a, Step> {
        Box::pin(async move {
            let Ok(docker) = self.docker.docker_for(vm).await else {
                return Step::default();
            };
            if slot_exec_container(&vm2_slot::json_bridge::from_serde(vm)).is_empty() {
                return Step::default();
            }
            let run = SlotRun {
                argv,
                opts: SlotExecOpts {
                    user: user.map(str::to_owned),
                    ..SlotExecOpts::default()
                },
                stdin: None,
                timeout: Duration::from_millis(timeout_ms),
                max_output: 1 << 20,
            };
            match docker.run_in_slot(vm, &run).await {
                Ok(c) => Step {
                    ok: c.exit_code == 0,
                    stdout: vm2_slot::jscompat_local::json::js_trim(&c.stdout_text()).to_owned(),
                },
                Err(_) => Step::default(),
            }
        })
    }
}
