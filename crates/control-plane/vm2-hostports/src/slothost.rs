//! The pure parts of `slotHost(vm)` and `resolveActiveCragClaude` the terminal ports read
//! (`src/lib/vm/slot-host.mjs` :260-640, `slot-engine.mjs` :196-329).

use serde_json::Value;
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::jscompat_local::path as jspath;
use vm2_slot::json_bridge::from_serde;
use vm2_slot::kind::ModeOpts;

/// `CRAG_CLAUDE_VERSION` (`CLAUDE_CODE_SPEC_VERSION || '2.1.354'`).
pub const DEFAULT_CRAG_CLAUDE_VERSION: &str = "2.1.354";

fn js(vm: &Value) -> JsValue {
    from_serde(vm)
}

/// `slotHost(vm).execUser(vm)`:
/// * a custom-erofs KVM slot, local or on a node: `slotGuestUidGid(vm)` — the guest user that
///   runs crag-v2 and owns `~/.claude` (`slot-host.mjs` applies this override to node hosts
///   too; a node's `runtime.user` is the runner container's uid, not a guest user);
/// * a node slot: `vm.runtime.user` or the local rule;
/// * otherwise `officialCcUidGid(vm.id)` (`10000+n:987`).
pub fn exec_user(vm: &Value, env: &SlotEnv) -> String {
    let local = || {
        let o = vm2_slot::owner::official_cc_uid_gid(
            vm.get("id").and_then(Value::as_str).unwrap_or(""),
            env,
        );
        format!(
            "{}:{}",
            vm2_slot::jscompat_local::json::js_number_to_string(o.uid),
            vm2_slot::jscompat_local::json::js_number_to_string(o.gid)
        )
    };
    let v = js(vm);
    if vm2_slot::kind::is_kvm_runtime(&v)
        && vm2_slot::kind::is_custom_kvm_mode(&v, &ModeOpts::default(), env)
    {
        let (u, g) = vm2_slot::kind::slot_guest_uid_gid(&v, &ModeOpts::default(), env);
        return format!("{u}:{g}");
    }
    if crate::host::node_id(vm).is_some() {
        return vm
            .get("runtime")
            .and_then(|r| r.get("user"))
            .filter(|u| vm2_gemini_admin::jsv::truthy(u))
            .map(vm2_gemini_admin::jsv::to_js_string)
            .unwrap_or_else(local);
    }
    local()
}

/// Resolved native Claude Code binary metadata (`resolveActiveCragClaude`, `slot-engine.mjs:279`).
#[derive(Clone, Debug)]
pub struct ResolvedCragClaude {
    pub bin: String,
    pub host_bin: String,
    pub version: String,
    pub relative_path: String,
    pub baked_kernel: bool,
    pub custom_os: bool,
}

fn read_shared_store_claude_version(store_root: &str) -> String {
    if store_root.is_empty() {
        return String::new();
    }
    let link = std::path::Path::new(store_root)
        .join("claude")
        .join("current");
    vm2_crag::shared_store::read_shared_store_claude_symlink(&link)
        .and_then(|rel| {
            rel.strip_prefix("versions/")
                .and_then(|rest| rest.strip_suffix("/claude"))
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

fn resolve_host_shared_store_dir(project_root: &str, env: &SlotEnv) -> String {
    let explicit = env.trimmed("KIN_SHARED_STORE_DIR");
    if !explicit.is_empty() {
        return explicit;
    }
    if project_root.is_empty() {
        return String::new();
    }
    jspath::join(&[project_root, "store"])
}

/// `resolveActiveCragClaude(projectRoot, vm, { bakedKernel })`.
pub fn resolve_active_crag_claude(
    project_root: &str,
    vm: &Value,
    baked_kernel: bool,
    crag_claude_version: &str,
    process_arch: &str,
    env: &SlotEnv,
) -> ResolvedCragClaude {
    let v = js(vm);
    let vm_id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    let home_dir = if baked_kernel || project_root.is_empty() || vm_id.is_empty() {
        String::new()
    } else {
        jspath::join(&[project_root, "vms", vm_id, "cli-home"])
    };
    let manifest: Option<JsValue> = v
        .get("kernel_installation")
        .and_then(|k| k.get("manifest"))
        .filter(|m| m.truthy())
        .cloned()
        .or_else(|| {
            (!home_dir.is_empty())
                .then(|| {
                    vm2_slot::kernel_config::read_manifest_json_from_dir(&jspath::join(&[
                        &home_dir, ".kin", "crag-v2",
                    ]))
                })
                .flatten()
                .map(JsValue::Object)
        })
        .or_else(|| {
            if project_root.is_empty() && env.trimmed("KIN_CRAG_V2_ROOT").is_empty() {
                return None;
            }
            let probe = if baked_kernel {
                let mut o = v.as_object().cloned().unwrap_or_default();
                o.set("id", "");
                JsValue::Object(o)
            } else {
                v.clone()
            };
            vm2_slot::kernel_config::active_crag_manifest_for_slot(
                project_root,
                &probe,
                "",
                env,
                process_arch,
            )
            .map(JsValue::Object)
        });
    let from_manifest = vm2_slot::kernel_config::resolve_manifest_claude_path(manifest.as_ref());
    let unbundled = manifest
        .as_ref()
        .and_then(|m| m.get("officialClaude"))
        .and_then(|o| o.get("bundled"))
        == Some(&JsValue::Bool(false));
    // Local custom-OS slots (Docker or KVM), cluster-node custom-OS KVM (EROFS) guests (which
    // have no `/opt/kin-live` inside the guest), and unbundled CRAG slots resolve Claude from
    // the read-only shared store `/opt/kin/store/claude/current`.
    // Cluster-node Docker slots with a bundled CRAG package mount `slot-bin` at `/opt/kin-live`
    // (pushed on every boot by `push_slot_binaries`) and resolve `/opt/kin-live/crag-v2/...`
    // directly without requiring a manually provisioned node `/store/claude/current`.
    // Local bundled Docker slots whose explicit `manifest.capabilities` omit
    // `headless_claude_bridge_v1` (legacy V3 CRAG) do not get `/opt/kin/store` mounted by
    // `spec::is_v4_custom_os_docker_slot`, so keep them on `<slotHome>/.kin/crag-v2/...`.
    let manifest_caps = manifest.as_ref().and_then(|m| m.get("capabilities"));
    let explicit_non_v4_docker = !baked_kernel
        && !vm2_slot::kind::is_kvm_runtime(&v)
        && !unbundled
        && matches!(manifest_caps, Some(JsValue::Array(a)) if !a.is_empty())
        && !vm2_slot::engine::is_headless_bridge_slot(
            Some(&v),
            &vm2_slot::engine::CragOpts::caps(manifest_caps),
        );
    let custom_os = vm2_slot::kind::is_custom_os_slot(&v, &ModeOpts::default(), env)
        && (!baked_kernel || vm2_slot::kind::is_kvm_runtime(&v) || unbundled)
        && !explicit_non_v4_docker;
    let base = resolve_host_shared_store_dir(project_root, env);
    let store_root =
        if vm2_slot::kind::is_kvm_runtime(&v) || v.get("node_id").is_some_and(JsValue::truthy) {
            base
        } else {
            vm2_core::crag_target::store_dir(
                base,
                vm2_slot::kernel_config::slot_crag_arch(&v, env, process_arch),
            )
        };
    let store_version = if custom_os && !baked_kernel {
        read_shared_store_claude_version(&store_root)
    } else {
        String::new()
    };
    let version = from_manifest
        .as_ref()
        .map(|(_, ver)| ver.clone())
        .or_else(|| (!store_version.is_empty()).then_some(store_version.clone()))
        .unwrap_or_else(|| crag_claude_version.to_owned());
    let relative_path = from_manifest
        .as_ref()
        .map(|(p, _)| p.clone())
        .unwrap_or_else(|| format!("claude-code-{version}/claude"));
    let bin = if custom_os {
        format!(
            "{}/claude/current",
            vm2_slot::kernel_config::CUSTOM_OS_STORE_GUEST_DIR
        )
    } else if baked_kernel {
        format!(
            "{}/crag-v2/{relative_path}",
            vm2_slot::kernel_config::REMOTE_LIVE_DIR
        )
    } else {
        format!(
            "{}/.kin/crag-v2/{relative_path}",
            vm2_slot::kind::slot_home(&v, &ModeOpts::default(), env)
        )
    };
    let host_bin = if baked_kernel {
        String::new()
    } else if custom_os {
        if store_root.is_empty() {
            String::new()
        } else {
            let ver = if !store_version.is_empty() {
                store_version.as_str()
            } else {
                version.as_str()
            };
            jspath::join(&[&store_root, "claude", "versions", ver, "claude"])
        }
    } else if !home_dir.is_empty() {
        let mut p = std::path::PathBuf::from(&home_dir)
            .join(".kin")
            .join("crag-v2");
        for seg in relative_path.split('/') {
            if !seg.is_empty() {
                p.push(seg);
            }
        }
        p.to_string_lossy().into_owned()
    } else {
        String::new()
    };
    ResolvedCragClaude {
        bin,
        host_bin,
        version,
        relative_path,
        baked_kernel,
        custom_os,
    }
}

/// `resolveActiveCragClaude(projectRoot, vm, { bakedKernel }).bin` (`terminalClaudeBin`).
pub fn active_crag_claude_bin(
    project_root: &str,
    vm: &Value,
    baked_kernel: bool,
    crag_claude_version: &str,
    process_arch: &str,
    env: &SlotEnv,
) -> String {
    resolve_active_crag_claude(
        project_root,
        vm,
        baked_kernel,
        crag_claude_version,
        process_arch,
        env,
    )
    .bin
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// An isolated, empty `SlotEnv` (no `KIN_OS_RUNTIME_MODE` / `KIN_SHARED_STORE_DIR` /
    /// `KIN_CRAG_V2_ROOT` from the process) and a project root with no slot files.
    fn fixture() -> (SlotEnv, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "vm2-hostports-slothost-{}-{}",
            std::process::id(),
            vm2_slot::slot_agent::new_request_id()
        ));
        (SlotEnv::empty(), root)
    }

    fn resolve(vm: &Value, baked: bool) -> ResolvedCragClaude {
        let (env, root) = fixture();
        resolve_active_crag_claude(
            &root.to_string_lossy(),
            vm,
            baked,
            DEFAULT_CRAG_CLAUDE_VERSION,
            "x64",
            &env,
        )
    }

    fn node_debian13_kvm() -> Value {
        json!({
            "id": "vm-7",
            "node_id": "node-1",
            "kernel": "crag-debian13",
            "runtime_type": "kvm",
            "runtime": { "type": "kvm", "user": "10007:987" },
        })
    }

    #[test]
    fn node_crag_debian13_kvm_uses_shared_store_claude() {
        let r = resolve(&node_debian13_kvm(), true);
        assert_eq!(r.bin, "/opt/kin/store/claude/current");
        assert!(r.custom_os);
        assert!(r.baked_kernel);
        assert_eq!(r.host_bin, "");
    }

    #[test]
    fn node_crag_debian13_kvm_ignores_control_plane_shared_store_version() {
        // The control plane's own <project>/store is not the node's store.
        let (_, root) = fixture();
        let store = root.join("store").join("claude");
        std::fs::create_dir_all(&store).unwrap();
        std::os::unix::fs::symlink("versions/9.9.9/claude", store.join("current")).unwrap();
        let r = resolve_active_crag_claude(
            &root.to_string_lossy(),
            &node_debian13_kvm(),
            true,
            DEFAULT_CRAG_CLAUDE_VERSION,
            "x64",
            &SlotEnv::empty(),
        );
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(r.bin, "/opt/kin/store/claude/current");
        assert_eq!(r.version, DEFAULT_CRAG_CLAUDE_VERSION);
        assert_eq!(r.host_bin, "");
    }

    #[test]
    fn local_crag_debian13_docker_uses_shared_store_under_project_store() {
        let (_, root) = fixture();
        let store_claude = root.join("store").join("claude");
        std::fs::create_dir_all(&store_claude).unwrap();
        std::os::unix::fs::symlink("versions/2.1.321/claude", store_claude.join("current"))
            .unwrap();
        let vm = json!({
            "id": "vm-7",
            "kernel": "crag-debian13",
            "runtime_type": "docker",
            "runtime": { "type": "docker" },
        });
        let r = resolve_active_crag_claude(
            &root.to_string_lossy(),
            &vm,
            false,
            DEFAULT_CRAG_CLAUDE_VERSION,
            "x64",
            &SlotEnv::empty(),
        );
        let expected_host_bin = root
            .join("store")
            .join("claude")
            .join("versions")
            .join("2.1.321")
            .join("claude")
            .to_string_lossy()
            .into_owned();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(r.bin, "/opt/kin/store/claude/current");
        assert_eq!(r.version, "2.1.321");
        assert_eq!(r.host_bin, expected_host_bin);
        assert!(r.custom_os);
        assert!(!r.baked_kernel);
    }

    #[test]
    fn node_crag_debian13_docker_bundled_uses_baked_live_dir() {
        let vm = json!({
            "id": "vm-7",
            "node_id": "node-1",
            "kernel": "crag-debian13",
            "runtime_type": "docker",
            "runtime": { "type": "docker" },
        });
        let r = resolve(&vm, true);
        assert_eq!(
            r.bin,
            format!("/opt/kin-live/crag-v2/claude-code-{DEFAULT_CRAG_CLAUDE_VERSION}/claude")
        );
        assert!(!r.custom_os);
        assert!(r.baked_kernel);
        assert_eq!(r.host_bin, "");
    }

    #[test]
    fn node_crag_debian13_docker_unbundled_uses_shared_store_claude() {
        let vm = json!({
            "id": "vm-7",
            "node_id": "node-1",
            "kernel": "crag-debian13",
            "runtime_type": "docker",
            "runtime": { "type": "docker" },
            "kernel_installation": {
                "manifest": {
                    "officialClaude": {
                        "version": "2.1.321",
                        "bundled": false,
                        "path": "claude-code-2.1.321/claude",
                    }
                }
            }
        });
        let r = resolve(&vm, true);
        assert_eq!(r.bin, "/opt/kin/store/claude/current");
        assert_eq!(r.version, "2.1.321");
        assert!(r.custom_os);
        assert!(r.baked_kernel);
        assert_eq!(r.host_bin, "");
    }

    #[test]
    fn local_crag_debian13_kvm_uses_shared_store_claude() {
        let vm = json!({
            "id": "vm-7",
            "kernel": "crag-debian13",
            "runtime_type": "kvm",
            "runtime": { "type": "kvm" },
        });
        let r = resolve(&vm, false);
        assert_eq!(r.bin, "/opt/kin/store/claude/current");
        assert!(r.custom_os);
        assert!(!r.baked_kernel);
    }

    #[test]
    fn node_docker_slot_keeps_baked_live_dir() {
        let vm = json!({
            "id": "vm-7",
            "node_id": "node-1",
            "kernel": "crag",
            "runtime_type": "docker",
            "runtime": { "type": "docker" },
        });
        let r = resolve(&vm, true);
        assert_eq!(
            r.bin,
            format!("/opt/kin-live/crag-v2/claude-code-{DEFAULT_CRAG_CLAUDE_VERSION}/claude")
        );
        assert!(!r.custom_os);
        assert_eq!(r.host_bin, "");
    }

    #[test]
    fn local_docker_slot_keeps_slot_home_crag_dir() {
        let vm = json!({
            "id": "vm-7",
            "kernel": "crag",
            "runtime_type": "docker",
            "runtime": { "type": "docker" },
        });
        let r = resolve(&vm, false);
        assert_eq!(
            r.bin,
            format!("/home/kincli/.kin/crag-v2/claude-code-{DEFAULT_CRAG_CLAUDE_VERSION}/claude")
        );
        assert!(!r.custom_os);
    }

    #[test]
    fn node_crag_debian13_kvm_execs_as_guest_user_not_runner_user() {
        // runtime.user is the runner container's uid (10000+n:987); kin-guest-exec must drop
        // to the guest slot user that owns /home/<user>/.claude (slotGuestUidGid).
        let (env, _) = fixture();
        assert_eq!(exec_user(&node_debian13_kvm(), &env), "999:987");
    }

    #[test]
    fn node_docker_slot_execs_as_runtime_user() {
        let vm = json!({
            "id": "vm-7",
            "node_id": "node-1",
            "kernel": "crag",
            "runtime": { "type": "docker", "user": "1001:1001" },
        });
        let (env, _) = fixture();
        assert_eq!(exec_user(&vm, &env), "1001:1001");
    }

    #[test]
    fn shared_store_claude_version_rejects_traversal_and_non_semver_symlink() {
        let (_, root) = fixture();
        let store_claude = root.join("store").join("claude");
        std::fs::create_dir_all(&store_claude).unwrap();
        std::os::unix::fs::symlink("versions/../claude", store_claude.join("current")).unwrap();
        let vm = json!({
            "id": "vm-7",
            "kernel": "crag-debian13",
            "runtime_type": "docker",
            "runtime": { "type": "docker" },
        });
        let r = resolve_active_crag_claude(
            &root.to_string_lossy(),
            &vm,
            false,
            DEFAULT_CRAG_CLAUDE_VERSION,
            "x64",
            &SlotEnv::empty(),
        );
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(r.version, DEFAULT_CRAG_CLAUDE_VERSION);
        assert!(
            !r.host_bin.contains("/../"),
            "traversal symlink must never leak into host_bin: {}",
            r.host_bin
        );
    }

    #[test]
    fn local_crag_debian13_docker_with_legacy_caps_without_headless_bridge_uses_slot_home() {
        let vm = json!({
            "id": "vm-7",
            "kernel": "crag-debian13",
            "runtime_type": "docker",
            "runtime": { "type": "docker" },
            "fingerprint": { "username": "fthomas10" },
            "kernel_installation": {
                "manifest": {
                    "capabilities": ["official_full", "zero"],
                    "officialClaude": {
                        "version": "2.1.321",
                        "bundled": true,
                        "path": "claude-code-2.1.321/claude",
                    }
                }
            }
        });
        let r = resolve(&vm, false);
        assert!(!r.custom_os);
        assert_eq!(
            r.bin,
            "/home/fthomas10/.kin/crag-v2/claude-code-2.1.321/claude"
        );
    }
}
