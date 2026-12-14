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

/// `resolveActiveCragClaude(projectRoot, vm, { bakedKernel }).bin` (`terminalClaudeBin`).
pub fn active_crag_claude_bin(
    project_root: &str,
    vm: &Value,
    baked_kernel: bool,
    crag_claude_version: &str,
    process_arch: &str,
    env: &SlotEnv,
) -> String {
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
    let rel = from_manifest
        .as_ref()
        .map(|(p, _)| p.clone())
        .unwrap_or_else(|| format!("claude-code-{crag_claude_version}/claude"));
    if baked_kernel {
        return format!("{}/crag-v2/{rel}", vm2_slot::kernel_config::REMOTE_LIVE_DIR);
    }
    if custom_os {
        return format!(
            "{}/claude/current",
            vm2_slot::kernel_config::CUSTOM_OS_STORE_GUEST_DIR
        );
    }
    format!(
        "{}/.kin/crag-v2/{rel}",
        vm2_slot::kind::slot_home(&v, &ModeOpts::default(), env)
    )
}
