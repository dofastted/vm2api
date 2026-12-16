//! The pure parts of `slotHost(vm)` and `resolveActiveCragClaude` the terminal ports read
//! (`src/lib/vm/slot-host.mjs` :260-640, `slot-engine.mjs` :196-329).

use serde_json::Value;
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::jscompat_local::path as jspath;
use vm2_slot::json_bridge::from_serde;
use vm2_slot::kind::ModeOpts;

/// `CRAG_CLAUDE_VERSION` (`CLAUDE_CODE_SPEC_VERSION || '2.1.337'`).
pub const DEFAULT_CRAG_CLAUDE_VERSION: &str = "2.1.337";

fn js(vm: &Value) -> JsValue {
    from_serde(vm)
}

/// `slotHost(vm).execUser(vm)`:
/// * a node slot: `vm.runtime.user` or the local rule;
/// * a local custom-erofs KVM slot: `slotGuestUidGid(vm)`;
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
    if crate::host::node_id(vm).is_some() {
        return vm
            .get("runtime")
            .and_then(|r| r.get("user"))
            .filter(|u| vm2_gemini_admin::jsv::truthy(u))
            .map(vm2_gemini_admin::jsv::to_js_string)
            .unwrap_or_else(local);
    }
    let v = js(vm);
    if vm2_slot::kind::is_kvm_runtime(&v)
        && vm2_slot::kind::is_custom_kvm_mode(&v, &ModeOpts::default(), env)
    {
        let (u, g) = vm2_slot::kind::slot_guest_uid_gid(&v, &ModeOpts::default(), env);
        return format!("{u}:{g}");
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

fn read_shared_store_claude_version(project_root: &str, env: &SlotEnv) -> String {
    let explicit = env.trimmed("KIN_SHARED_STORE_DIR");
    let store_root = if !explicit.is_empty() {
        explicit
    } else if !project_root.is_empty() {
        jspath::join(&[project_root, "share", "os", "shared-store"])
    } else {
        return String::new();
    };
    let link = std::path::Path::new(&store_root)
        .join("claude")
        .join("current");
    let Ok(target) = std::fs::read_link(link) else {
        return String::new();
    };
    let raw = target.to_string_lossy().replace('\\', "/");
    let Some(rest) = raw.strip_prefix("versions/") else {
        return String::new();
    };
    let Some(ver) = rest.strip_suffix("/claude") else {
        return String::new();
    };
    if !ver.is_empty()
        && ver
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        ver.to_owned()
    } else {
        String::new()
    }
}

fn resolve_host_shared_store_dir(project_root: &str, env: &SlotEnv) -> String {
    let explicit = env.trimmed("KIN_SHARED_STORE_DIR");
    if !explicit.is_empty() {
        return explicit;
    }
    if project_root.is_empty() {
        return String::new();
    }
    jspath::join(&[project_root, "share", "os", "shared-store"])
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
    let custom_os =
        !baked_kernel && vm2_slot::kind::is_custom_os_slot(&v, &ModeOpts::default(), env);
    let store_version = if custom_os {
        read_shared_store_claude_version(project_root, env)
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
    let bin = if baked_kernel {
        format!(
            "{}/crag-v2/{relative_path}",
            vm2_slot::kernel_config::REMOTE_LIVE_DIR
        )
    } else if custom_os {
        format!(
            "{}/claude/current",
            vm2_slot::kernel_config::CUSTOM_OS_STORE_GUEST_DIR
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
        let store_root = resolve_host_shared_store_dir(project_root, env);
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
