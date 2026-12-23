//! Daemon and guest access of slot maintenance ([`vm2_slot::lifecycle::ports::MaintainPort`]).

use std::time::Duration;

use serde_json::{Value, json};
use vm2_slot::docker_api::{DockerApi as _, DockerError};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::ports::{BoxFut, MaintainPort};
use vm2_slot::maintain::ContainerFacts;
use vm2_slot::slot_exec::{SlotExecOpts, SlotRun, run_in_slot};

use crate::cp_wire::boot::{KVM_ENTRY_PATH, image_file};
use crate::cp_wire::slotexec::EngineSlotRuntime;

const DF_TIMEOUT: Duration = Duration::from_secs(8);
const DF_MAX_OUTPUT: usize = 64 * 1024;
/// `qemu-img resize` only rewrites metadata.
const RESIZE_TIMEOUT: Duration = Duration::from_secs(120);

impl EngineSlotRuntime {
    async fn run_overlay_resize(
        &self,
        id: &str,
        image: &str,
        target_gb: u64,
    ) -> Result<(), String> {
        let local = self
            .local
            .get()
            .ok_or("slot execution layer is not attached")?;
        let host = local.resolve_host_facts().await.map_err(|r| {
            r["error"]
                .as_str()
                .unwrap_or("host facts unavailable")
                .to_owned()
        })?;
        let kvm_dir = vm2_slot::naming::kvm_dir(&self.project_root.to_string_lossy(), id);
        let name = format!("kin-maintain-resize-{id}");
        // A leftover of an interrupted run would refuse the create.
        let _ = self.engine.remove_container(&name, true, false).await;
        let body = json!({
            "Image": image,
            "Entrypoint": ["qemu-img"],
            "Cmd": ["resize", "/slot/kvm/disk.qcow2", format!("{target_gb}G")],
            "User": "0",
            "HostConfig": {
                "NetworkMode": "none",
                "Binds": [format!("{}:/slot/kvm", host.host_of(&kvm_dir))],
            },
        });
        self.engine
            .create_container(&name, &from_serde(&body))
            .await
            .map_err(|e| e.message)?;
        let out = self.run_to_exit(&name).await;
        let _ = self.engine.remove_container(&name, true, false).await;
        out
    }

    async fn run_to_exit(&self, name: &str) -> Result<(), String> {
        self.engine
            .container_action(name, "start", None)
            .await
            .map_err(|e| e.message)?;
        let res = self
            .engine
            .request(
                "POST",
                &format!("/containers/{name}/wait"),
                None,
                RESIZE_TIMEOUT,
            )
            .await
            .map_err(|e| e.message)?;
        let code = res
            .json()
            .and_then(|v| v.get("StatusCode").and_then(JsValue::as_f64));
        match code {
            Some(c) if res.status == 200 && c == 0.0 => Ok(()),
            _ => Err(format!(
                "qemu-img resize failed (exit={})",
                code.map_or_else(|| "unknown".into(), |c| c.to_string())
            )),
        }
    }
}

/// `ensure_state_ext4` of an entry script that expands an existing state disk runs `resize2fs`.
fn entry_expands_state_disk(entry: &[u8]) -> bool {
    String::from_utf8_lossy(entry).contains("resize2fs")
}

impl MaintainPort for EngineSlotRuntime {
    fn routing(&self) -> JsValue {
        from_serde(&self.host.get().map_or(Value::Null, |h| (h.routing)()))
    }

    fn container<'a>(
        &'a self,
        vm: &'a JsObject,
    ) -> BoxFut<'a, Result<Option<ContainerFacts>, String>> {
        Box::pin(async move {
            let value = JsValue::Object(vm.clone());
            let id = vm2_slot::kind::str_or_empty(vm.get("id"));
            let inspected = match self
                .engine
                .inspect(&vm2_slot::naming::container_name(&id))
                .await
            {
                Ok(d) => d.inspected,
                Err(DockerError::NotFound) => return Ok(None),
                Err(e) => return Err(e.to_string()),
            };
            let image = vm2_slot::spec::start_image(&value, &self.env).image;
            let target_image_id = self.engine.image_id_or_null(&image).await.ok().flatten();
            Ok(Some(ContainerFacts {
                inspected,
                target_image_id,
            }))
        })
    }

    fn guest_df<'a>(&'a self, vm: &'a JsObject, path: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async move {
            let value = JsValue::Object(vm.clone());
            let kvm = vm2_slot::kind::is_kvm_runtime(&value);
            let run = SlotRun {
                argv: vec!["df".into(), "-kP".into(), path.into()],
                opts: SlotExecOpts {
                    user: kvm.then(|| "0".into()),
                    ..SlotExecOpts::default()
                },
                stdin: None,
                timeout: DF_TIMEOUT,
                max_output: DF_MAX_OUTPUT,
            };
            let out = run_in_slot(&self.engine, &value, &run).await.ok()?;
            (out.exit_code == 0).then(|| out.stdout_text().to_string())
        })
    }

    fn runner_without_boot_expand<'a>(
        &'a self,
        vm: &'a JsObject,
    ) -> BoxFut<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let value = JsValue::Object(vm.clone());
            let id = vm2_slot::kind::str_or_empty(vm.get("id"));
            let old = match self
                .engine
                .inspect(&vm2_slot::naming::container_name(&id))
                .await
            {
                Ok(d) => Some(d.inspected.info),
                Err(DockerError::NotFound) => None,
                Err(e) => return Err(e.to_string()),
            };
            // The image the boot would pick, not the catalog tag: an unpinned runner keeps its own.
            let image =
                vm2_slot::recreate::replacement_image(&value, &self.env, old.as_ref(), None).image;
            let entry = image_file(&self.engine, &image, KVM_ENTRY_PATH)
                .await
                .map_err(|e| e.to_string())?;
            let expands = entry.is_some_and(|b| entry_expands_state_disk(&b));
            Ok((!expands).then_some(image))
        })
    }

    fn resize_overlay<'a>(
        &'a self,
        vm: &'a JsObject,
        target_gb: u64,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let value = JsValue::Object(vm.clone());
            let id = vm2_slot::kind::str_or_empty(vm.get("id"));
            // The image of the stopped runner, else the one a new container would use.
            let image = match self
                .engine
                .inspect(&vm2_slot::naming::container_name(&id))
                .await
            {
                Ok(d) => d.inspected.info.image_id.or(d.inspected.info.image),
                Err(DockerError::NotFound) => None,
                Err(e) => return Err(e.to_string()),
            }
            .unwrap_or_else(|| vm2_slot::spec::start_image(&value, &self.env).image);
            self.run_overlay_resize(&id, &image, target_gb).await
        })
    }

    fn wrap_cli_missing(&self, vm: &JsObject) -> bool {
        let Some(host) = self.host.get() else {
            return false;
        };
        let v = to_serde(&JsValue::Object(vm.clone()));
        let dataplane = vm2_slot::engine::resolve_kernel_dataplane(
            &from_serde(&v),
            &from_serde(&(host.routing)()),
        );
        let id = vm2_slot::kind::str_or_empty(vm.get("id"));
        let dir = vm2_hostports::materialize::wrap_cli_home_dir(&self.project_root, &id);
        let signed_in = v["has_token"] == true || v["claude"]["has_access"] == true;
        dataplane == Some("wrap")
            && (signed_in || dir.exists())
            && vm2_kernelops::wrap::inspect_wrap_cli_dir(&dir.to_string_lossy())["ok"] != true
    }

    fn materialize_wrap_cli(&self, vm: &JsObject) -> Result<(), String> {
        let host = self.host.get().ok_or("host plane is not attached")?;
        let value = JsValue::Object(vm.clone());
        let owner = vm2_slot::owner::slot_runtime_owner(&value, &self.env);
        let whole = |x: f64| (x.fract() == 0.0 && x >= 0.0).then_some(x as u32);
        let out = host.exec_deps_layout(
            &to_serde(&value),
            "wrap",
            whole(owner.uid),
            whole(owner.gid),
        );
        if out["ok"] == true {
            Ok(())
        } else {
            Err(out["error"]
                .as_str()
                .or_else(|| out["code"].as_str())
                .unwrap_or("wrap_cli_materialize_failed")
                .to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_shipped_entry_script_expands_the_state_disk() {
        let entry = include_bytes!("../../../../../docker/kin-kvm/kin-kvm-entry");
        assert!(super::entry_expands_state_disk(entry));
        assert!(!super::entry_expands_state_disk(
            b"ensure_state_ext4() {\n  if [ -f \"$state_img\" ]; then\n    return 0\n  fi\n}\n"
        ));
    }
}
