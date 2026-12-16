//! `activeCragManifestForSlot` (the cold-start capability fallback of `collectVmHealthCapabilities`)
//! lifted from vm2-slot `kernel_config.rs`. The original read the filesystem directly; here every
//! read goes through [`ManifestFs`] so this crate stays 0-IO and the caller (kin-gateway) injects a
//! `std::fs` implementation. Path construction, size limits, pointer validation and candidate order
//! are unchanged.

use crate::slot::engine::str_nullish;
use crate::slot::env::SlotEnv;
use crate::slot::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::slot::jscompat_local::path as jspath;

/// What a path is, as `fs.lstatSync` reports it (`None` from [`ManifestFs::lstat`] = missing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManifestStat {
    pub is_file: bool,
    pub is_symlink: bool,
    pub len: u64,
}

/// The two filesystem reads the manifest lookup performs (`lstatSync` + `readFileSync`).
pub trait ManifestFs {
    fn lstat(&self, path: &str) -> Option<ManifestStat>;
    fn read_to_string(&self, path: &str) -> Option<String>;
}

/// A reader that sees nothing (no manifests on disk).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoManifestFs;

impl ManifestFs for NoManifestFs {
    fn lstat(&self, _path: &str) -> Option<ManifestStat> {
        None
    }
    fn read_to_string(&self, _path: &str) -> Option<String> {
        None
    }
}

fn get<'a>(v: Option<&'a JsValue>, key: &str) -> Option<&'a JsValue> {
    v.and_then(|v| v.get(key))
}

/// `a || b || …` over JSON values: the first truthy one.
fn first_truthy<'a>(vals: impl IntoIterator<Item = Option<&'a JsValue>>) -> Option<&'a JsValue> {
    vals.into_iter().flatten().find(|v| v.truthy())
}

fn plain_object(v: Option<&JsValue>) -> Option<&JsObject> {
    match v {
        Some(JsValue::Object(o)) => Some(o),
        _ => None,
    }
}

fn is_crag_semver(v: &str) -> bool {
    // ^\d+\.\d+\.\d+(?:-[A-Za-z0-9.]+)?$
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

/// `CRAG_CLAUDE_PATH_RE.exec(rel)` → version.
fn crag_claude_path_version(rel: &str) -> Option<&str> {
    let v = rel.strip_prefix("claude-code-")?.strip_suffix("/claude")?;
    is_crag_semver(v).then_some(v)
}

/// `resolveManifestClaudePath(manifest)` → `(path, version)`.
pub fn resolve_manifest_claude_path(manifest: Option<&JsValue>) -> Option<(String, String)> {
    let m = plain_object(manifest)?;
    if let Some(official) = m.get("officialClaude").filter(|v| !v.is_null()) {
        let o = plain_object(Some(official))?;
        let path = o.get("path")?.as_str()?;
        let version = crag_claude_path_version(path)?;
        if let Some(v) = o.get("version").filter(|v| !v.is_null())
            && v.as_str() != Some(version)
        {
            return None;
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

/// `readManifestJsonFromDir(dir)`: regular file ≤ 64 KiB, a JSON object.
pub fn read_manifest_json_from_dir(fs: &dyn ManifestFs, dir: &str) -> Option<JsObject> {
    if dir.is_empty() {
        return None;
    }
    let file = jspath::join(&[dir, "manifest.json"]);
    let st = fs.lstat(&file)?;
    if st.is_symlink || !st.is_file || st.len > 64 * 1024 {
        return None;
    }
    match jsjson::parse(&fs.read_to_string(&file)?).ok()? {
        JsValue::Object(o) => Some(o),
        _ => None,
    }
}

fn is_package_pointer(value: &str, arch: &str) -> bool {
    // ^packages/<arch>-[a-f0-9-]{36}$
    let Some(rest) = value.strip_prefix(&format!("packages/{arch}-")) else {
        return false;
    };
    rest.len() == 36
        && rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
}

/// `activeCragManifestForSlot(projectRoot, vm, homeDir)`. `process_arch` is
/// Node's `process.arch` of the control plane (`arm64` / `x64`).
pub fn active_crag_manifest_for_slot(
    fs: &dyn ManifestFs,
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
        let arch_raw = first_truthy([
            get(vm.get("runtime"), "arch"),
            vm.get("node_arch"),
            vm.get("arch"),
        ])
        .map(|v| js_trim(&v.to_js_string()).to_lowercase())
        .unwrap_or_default();
        let arch = match arch_raw.as_str() {
            "arm64" | "aarch64" => "arm64",
            "x64" | "x86_64" | "amd64" => "amd64",
            _ if process_arch == "arm64" => "arm64",
            _ => "amd64",
        };
        let base = jspath::join(&[project_root, "share", "crag", "kernels", "v2"]);
        let candidates: &[&str] = if arch == "amd64" {
            &["amd64"]
        } else {
            &["arm64", "amd64"]
        };
        for cand in candidates {
            let ptr = jspath::join(&[&base, &format!("current-{cand}.json")]);
            if let Some(st) = fs.lstat(&ptr)
                && st.is_file
                && !st.is_symlink
                && st.len <= 4096
                && let Some(pkg) = fs
                    .read_to_string(&ptr)
                    .and_then(|t| jsjson::parse(&t).ok())
                    .and_then(|v| {
                        v.get("package")
                            .and_then(JsValue::as_str)
                            .map(str::to_string)
                    })
                && is_package_pointer(&pkg, cand)
            {
                dirs.push(jspath::join(&[&base, &pkg]));
            }
            dirs.push(jspath::join(&[&base, cand]));
        }
    }
    for dir in dirs {
        if let Some(m) = read_manifest_json_from_dir(fs, &dir)
            && resolve_manifest_claude_path(Some(&JsValue::Object(m.clone()))).is_some()
        {
            return Some(m);
        }
    }
    None
}
