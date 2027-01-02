use super::*;

fn caps_include(caps: Option<&JsValue>, want: &str) -> bool {
    matches!(caps, Some(JsValue::Array(a)) if a.iter().any(|c| c.as_str() == Some(want)))
}

fn caps_of<'a>(
    manifest: Option<&'a JsObject>,
    capabilities: Option<&'a JsValue>,
) -> Option<&'a JsValue> {
    match capabilities {
        Some(c @ JsValue::Array(_)) => Some(c),
        _ => match manifest.and_then(|m| m.get("capabilities")) {
            Some(c @ JsValue::Array(_)) => Some(c),
            _ => None,
        },
    }
}

pub const CAP_CRAG_NATIVE_TUI_TELEMETRY_V1: &str = "crag_native_tui_telemetry_v1";

pub const CAP_CRAG_SHM_INMEM_TELEMETRY_V1: &str = "crag_shm_inmem_telemetry_v1";

fn caps_support_native_telemetry(caps: Option<&JsValue>) -> bool {
    caps_include(caps, CAP_CRAG_NATIVE_TUI_TELEMETRY_V1)
        || caps_include(caps, CAP_CRAG_SHM_INMEM_TELEMETRY_V1)
}

pub fn supports_mode_b_adaptive_builders_kernel(
    manifest: Option<&JsObject>,
    capabilities: Option<&JsValue>,
) -> bool {
    caps_include(
        caps_of(manifest, capabilities),
        "mode_b_adaptive_builders_v1",
    )
}

pub fn supports_crag_native_tui_telemetry_kernel(
    manifest: Option<&JsObject>,
    capabilities: Option<&JsValue>,
) -> bool {
    caps_support_native_telemetry(caps_of(manifest, capabilities))
}

fn non_empty_caps_array(v: Option<&JsValue>) -> Option<&JsValue> {
    match v {
        Some(c @ JsValue::Array(arr)) if !arr.is_empty() => Some(c),
        _ => None,
    }
}

/// Explicit `caps_arg` or installed `manifest.capabilities` is authoritative and must not
/// be overridden by stale persisted capabilities on `target`.
pub fn resolve_crag_native_tui_telemetry_capability(
    manifest: Option<&JsObject>,
    caps_arg: Option<&JsValue>,
    target: &JsValue,
) -> bool {
    if let Some(explicit) = non_empty_caps_array(caps_arg) {
        return caps_support_native_telemetry(Some(explicit));
    }
    if let Some(manifest_caps @ JsValue::Array(_)) = manifest.and_then(|m| m.get("capabilities")) {
        return caps_support_native_telemetry(Some(manifest_caps));
    }
    let fallback = [
        target.get("capabilities"),
        get(target.get("worker_status"), "capabilities"),
        get(target.get("workerStatus"), "capabilities"),
        get(target.get("runtime"), "capabilities"),
        get(target.get("kernel_installation"), "capabilities"),
    ]
    .into_iter()
    .find_map(non_empty_caps_array);
    caps_support_native_telemetry(fallback)
}

fn parse_semver_tuple(raw: &str) -> Option<(f64, f64, f64)> {
    let s = js_trim(raw);
    let s = s.strip_prefix('v').unwrap_or(s);
    let mut parts = [0f64; 3];
    let mut rest = s;
    for (i, part) in parts.iter_mut().enumerate() {
        let end = rest
            .bytes()
            .position(|b| !b.is_ascii_digit())
            .unwrap_or(rest.len());
        if end == 0 {
            return None;
        }
        *part = rest[..end].parse().ok()?;
        rest = &rest[end..];
        if i < 2 {
            rest = rest.strip_prefix('.')?;
        }
    }
    Some((parts[0], parts[1], parts[2]))
}

pub fn supports_slot_machine_profile_kernel(
    manifest: Option<&JsObject>,
    capabilities: Option<&JsValue>,
    version: Option<&JsValue>,
) -> bool {
    if caps_include(caps_of(manifest, capabilities), "slot_machine_profile_v1") {
        return true;
    }
    fn nn(v: Option<&JsValue>) -> Option<&JsValue> {
        v.filter(|v| !v.is_null())
    }
    let raw = nn(version)
        .or_else(|| {
            [
                "software_version",
                "version",
                "crag_version",
                "kernel_version",
                "release_version",
            ]
            .iter()
            .find_map(|k| nn(manifest.and_then(|m| m.get(k))))
        })
        .map(|v| v.to_js_string())
        .unwrap_or_default();
    match parse_semver_tuple(&raw) {
        Some((maj, min, pat)) => maj > 5.0 || (maj == 5.0 && (min > 0.0 || pat >= 2.0)),
        None => false,
    }
}

pub(super) fn is_crag_semver(v: &str) -> bool {
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let nums: Vec<&str> = core.split('.').collect();
    nums.len() == 3
        && nums
            .iter()
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        && pre.is_none_or(|p| {
            !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
        })
}

fn crag_claude_path_version(rel: &str) -> Option<&str> {
    let v = rel.strip_prefix("claude-code-")?.strip_suffix("/claude")?;
    is_crag_semver(v).then_some(v)
}

pub fn resolve_manifest_claude_path(manifest: Option<&JsValue>) -> Option<(String, String)> {
    let m = plain_object(manifest)?;
    if let Some(official) = m.get("officialClaude").filter(|v| !v.is_null()) {
        let o = plain_object(Some(official))?;
        let path = o.get("path")?.as_str()?;
        let version = crag_claude_path_version(path)?;
        if let Some(v) = o.get("version").filter(|v| !v.is_null()) {
            if v.as_str() != Some(version) {
                return None;
            }
        }
        return Some((path.to_string(), version.to_string()));
    }
    let sha = plain_object(m.get("sha256"))?;
    let hits: Vec<(String, String)> = sha
        .keys()
        .filter_map(|rel| crag_claude_path_version(rel).map(|v| (rel.to_string(), v.to_string())))
        .collect();
    (hits.len() == 1).then(|| hits.into_iter().next())?
}

pub fn read_manifest_json_from_dir(dir: &str) -> Option<JsObject> {
    if dir.is_empty() {
        return None;
    }
    let file = jspath::join(&[dir, "manifest.json"]);
    let st = fs::symlink_metadata(&file).ok()?;
    if st.file_type().is_symlink() || !st.is_file() || st.len() > 64 * 1024 {
        return None;
    }
    match jsjson::parse(&fs::read_to_string(&file).ok()?).ok()? {
        JsValue::Object(o) => Some(o),
        _ => None,
    }
}

fn is_package_pointer(value: &str, arch: &str) -> bool {
    let Some(rest) = value.strip_prefix(&format!("packages/{arch}-")) else {
        return false;
    };
    rest.len() == 36
        && rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
}

pub fn slot_crag_arch(vm: &JsValue, env: &SlotEnv, process_arch: &str) -> &'static str {
    let arch_raw = first_truthy([
        get(vm.get("runtime"), "arch"),
        vm.get("node_arch"),
        vm.get("arch"),
    ])
    .map(|v| js_trim(&v.to_js_string()).to_lowercase())
    .unwrap_or_default();
    let remote = vm.get("node_id").is_some_and(JsValue::truthy) || crate::kind::is_kvm_runtime(vm);
    vm2_core::crag_target::slot_arch(
        process_arch,
        env.get_or_empty("DOCKER_DEFAULT_PLATFORM"),
        &arch_raw,
        remote,
    )
}

pub fn active_crag_manifest_for_slot(
    project_root: &str,
    vm: &JsValue,
    home_dir: &str,
    env: &SlotEnv,
    process_arch: &str,
) -> Option<JsObject> {
    let mut dirs: Vec<String> = Vec::new();
    let vm_id = str_nullish(vm.get("id"));
    if !home_dir.is_empty() {
        dirs.push(jspath::join(&[home_dir, ".kin", "crag-v2"]));
    } else if !project_root.is_empty() && vm.get("id").is_some_and(JsValue::truthy) {
        dirs.push(jspath::join(&[
            project_root,
            "vms",
            &vm_id,
            "cli-home",
            ".kin",
            "crag-v2",
        ]));
    }
    let env_root = env.trimmed("KIN_CRAG_V2_ROOT");
    if !env_root.is_empty() {
        dirs.push(env_root);
    }
    if !project_root.is_empty() {
        let arch = slot_crag_arch(vm, env, process_arch);
        let base = jspath::join(&[project_root, "share", "crag", "kernels", "v2"]);
        let ptr = jspath::join(&[&base, &format!("current-{arch}.json")]);
        if let Ok(st) = fs::symlink_metadata(&ptr) {
            if st.is_file() && st.len() <= 4096 {
                if let Some(pkg) = fs::read_to_string(&ptr)
                    .ok()
                    .and_then(|t| jsjson::parse(&t).ok())
                    .and_then(|v| {
                        v.get("package")
                            .and_then(JsValue::as_str)
                            .map(str::to_string)
                    })
                {
                    if is_package_pointer(&pkg, arch) {
                        dirs.push(jspath::join(&[&base, &pkg]));
                    }
                }
            }
        }
        dirs.push(jspath::join(&[&base, arch]));
    }
    for dir in dirs {
        if let Some(m) = read_manifest_json_from_dir(&dir) {
            if resolve_manifest_claude_path(Some(&JsValue::Object(m.clone()))).is_some() {
                return Some(m);
            }
        }
    }
    None
}
