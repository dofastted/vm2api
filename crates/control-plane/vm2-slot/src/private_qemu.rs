//! Opt-in launcher for an emulated local CRAG Docker slot on Linux ARM64.

use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::engine::{CragOpts, is_crag_v2, is_native_multisession_slot};
use crate::jscompat_local::json::JsValue;
use crate::kind::{RuntimeKind, is_codex_vm, runtime_kind};
use crate::recreate::InspectedContainer;
use crate::spec::{HostFacts, RunArg, SeccompProfile, is_v4_custom_os_docker_slot};

const ENTRYPOINT: &str = "/opt/private-start";
const QEMU: &str = "/opt/qemu";
const GUEST_BASE: &str = "0x800000000000";
const ARTIFACTS: [(&str, &str, &str); 2] = [
    (
        "private-start",
        ENTRYPOINT,
        "34e56b7045df78db233b071c78326d1a3d5e585f019ae4e897c8ce86a46aaf48",
    ),
    (
        "qemu-base",
        QEMU,
        "225785393ca534aed2bdb39ba2cee64e9f0c0474cecbedc3bace12c16cba2798",
    ),
];

#[derive(Clone, Debug)]
pub struct PrivateQemu {
    dir: PathBuf,
}

impl PrivateQemu {
    pub fn load(
        project_root: &Path,
        vm: &JsValue,
        routing: &JsValue,
        env: &crate::env::SlotEnv,
    ) -> io::Result<Option<Self>> {
        if !cfg!(all(target_os = "linux", target_arch = "aarch64"))
            || runtime_kind(vm) != RuntimeKind::Docker
            || is_codex_vm(vm)
            || vm.get("node_id").is_some_and(JsValue::truthy)
            || !is_crag_v2(vm, routing)
            || (is_v4_custom_os_docker_slot(vm, routing, None, env)
                && !is_native_multisession_slot(vm, routing, &CragOpts::caps(None)))
        {
            return Ok(None);
        }

        let dir = project_root.join("config/arm64-private-qemu");
        let selected = match read_config(&dir.join("slot")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        if vm.get("id").and_then(JsValue::as_str) != Some(selected.trim())
            || selected.trim().is_empty()
        {
            return Ok(None);
        }

        let profile = read_config(&dir.join("seccomp.json"))?;
        let expected = SeccompProfile::CragV2Private.text();
        if serde_json::from_str::<serde_json::Value>(&profile)?
            != serde_json::from_str::<serde_json::Value>(expected)?
        {
            return Err(invalid(
                "Private QEMU seccomp profile does not match this release",
            ));
        }
        for (name, _, digest) in ARTIFACTS {
            let file = regular_file(&dir.join(name))?;
            let mut hash = Sha256::new();
            io::copy(&mut BufReader::new(file), &mut hash)?;
            if format!("{:x}", hash.finalize()) != digest {
                return Err(invalid(format!("Unexpected private QEMU artifact: {name}")));
            }
        }
        Ok(Some(Self { dir }))
    }

    pub fn seccomp_path(&self) -> String {
        self.dir.join("seccomp.json").to_string_lossy().into_owned()
    }

    pub(crate) fn run_args(&self, host: &HostFacts) -> Vec<RunArg> {
        let mut args = vec![
            RunArg::Entrypoint(ENTRYPOINT.into()),
            RunArg::DisableCoreDumps,
            RunArg::Env(format!("QEMU_GUEST_BASE={GUEST_BASE}")),
        ];
        args.extend(ARTIFACTS.map(|(name, target, _)| RunArg::BindMount {
            source: host.host_of(&self.dir.join(name).to_string_lossy()),
            target: target.into(),
            readonly: true,
        }));
        args
    }

    pub(crate) fn matches_container(
        &self,
        container: &InspectedContainer,
        host: &HostFacts,
    ) -> bool {
        let Some(JsValue::Array(mounts)) = &container.mounts else {
            return false;
        };
        container.env_value("QEMU_GUEST_BASE") == Some(GUEST_BASE)
            && ARTIFACTS.iter().all(|(name, target, _)| {
                let source = host.host_of(&self.dir.join(name).to_string_lossy());
                mounts.iter().any(|mount| {
                    mount.get("Source").and_then(JsValue::as_str) == Some(source.as_str())
                        && mount.get("Destination").and_then(JsValue::as_str) == Some(*target)
                        && mount.get("Type").and_then(JsValue::as_str) == Some("bind")
                        && mount.get("RW") == Some(&JsValue::Bool(false))
                })
            })
    }

    pub(crate) fn has_launcher_mount(container: &InspectedContainer) -> bool {
        matches!(&container.mounts, Some(JsValue::Array(mounts)) if mounts.iter().any(|mount|
            mount.get("Destination").and_then(JsValue::as_str) == Some(ENTRYPOINT)
        ))
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn regular_file(path: &Path) -> io::Result<File> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid(format!(
            "Expected a regular file: {}",
            path.display()
        )));
    }
    File::open(path)
}

fn read_config(path: &Path) -> io::Result<String> {
    use std::io::Read;
    let mut contents = String::new();
    regular_file(path)?
        .take(1024 * 1024)
        .read_to_string(&mut contents)?;
    Ok(contents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_create::create_body;
    use crate::json_bridge::to_serde;
    use crate::spec::{ContainerSpec, ImageChoice, ImageSource, SecurityOpt, SpecKind};

    #[test]
    fn engine_api_preserves_the_private_launcher_and_sandbox() {
        let qemu = PrivateQemu {
            dir: "/config/arm64-private-qemu".into(),
        };
        let host = HostFacts {
            project_root: "/opt/vm2api".into(),
            cwd: "/".into(),
            host_map: Vec::new(),
            running_as_root: true,
            gid: 0,
            seccomp_dir: "/config".into(),
            linux: true,
            apparmor_enabled: true,
            userns_restricted: true,
            vhost_vsock_usable: false,
            vsock_device: false,
            lxcfs_files: false,
            worker_bin: false,
            kernel_bin: false,
            oauth_helper: false,
        };
        let mut args = vec![
            RunArg::Name("kin-crag-test".into()),
            RunArg::ReadOnly,
            RunArg::Init,
            RunArg::CapDrop("ALL".into()),
            RunArg::SecurityOpt(SecurityOpt::NoNewPrivileges),
            RunArg::SecurityOpt(SecurityOpt::AppArmor("vm2api-crag-docker".into())),
            RunArg::SecurityOpt(SecurityOpt::Seccomp {
                profile: SeccompProfile::CragV2Private,
                path: qemu.seccomp_path(),
            }),
        ];
        args.extend(qemu.run_args(&host));
        let spec = ContainerSpec {
            kind: SpecKind::DockerSlot,
            args,
            image: ImageChoice {
                image: "local-crag-fixture".into(),
                source: ImageSource::Catalog,
            },
            cmd: vec!["/entrypoint-fixture".into()],
        };
        let body = to_serde(&create_body(&spec).unwrap());
        assert_eq!(
            body["Entrypoint"],
            serde_json::json!(["/opt/private-start"])
        );
        assert_eq!(body["Cmd"], serde_json::json!(["/entrypoint-fixture"]));
        let hc = &body["HostConfig"];
        assert_eq!(hc["ReadonlyRootfs"], true);
        assert_eq!(hc["Init"], true);
        assert_eq!(hc["CapDrop"], serde_json::json!(["ALL"]));
        assert_eq!(
            hc["Ulimits"],
            serde_json::json!([{"Name": "core", "Soft": 0, "Hard": 0}])
        );
        assert_eq!(hc["SecurityOpt"][0], "no-new-privileges");
        assert_eq!(hc["SecurityOpt"][1], "apparmor=vm2api-crag-docker");
        let body = hc["SecurityOpt"][2]
            .as_str()
            .unwrap()
            .strip_prefix("seccomp=")
            .unwrap();
        let mut profile: serde_json::Value = serde_json::from_str(body).unwrap();
        let added = profile["syscalls"].as_array_mut().unwrap().pop().unwrap();
        assert_eq!(
            added,
            serde_json::json!({
                "names": ["mount"], "action": "SCMP_ACT_ALLOW", "args": [
                    {"index": 3, "value": 14, "op": "SCMP_CMP_EQ"}
                ]
            })
        );
        assert_eq!(
            profile,
            serde_json::from_str::<serde_json::Value>(SeccompProfile::CragV2.text()).unwrap()
        );
        assert_eq!(hc["Mounts"].as_array().unwrap().len(), 2);
        assert_eq!(hc["Mounts"][0]["Target"], ENTRYPOINT);
        assert_eq!(hc["Mounts"][0]["ReadOnly"], true);
        assert_eq!(hc["Mounts"][1]["Target"], QEMU);
        assert_eq!(hc["Mounts"][1]["ReadOnly"], true);
    }
}
