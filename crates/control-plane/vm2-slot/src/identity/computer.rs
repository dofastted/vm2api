use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use crate::env::SlotEnv;
use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::jscompat_local::path as jspath;
use crate::kind::{is_kvm_runtime, is_valid_slot_username};
use crate::machine_profile::valid_timezone;
use crate::machine_spec::MachineRandom;

use super::profile;
#[cfg(test)]
use super::{custom_spec, native, rotated_machine_profile, source};

mod files;
mod profile_sync;
mod smbios;
mod tool;

pub use files::{
    Computer, container_computer, fingerprint_dir, linux_computer, normalize_fingerprint_modes,
    normalize_untrusted_fingerprint_modes, read_computer_identity_json,
    read_hardware_manifest_json, read_slot_machine_profile_json, scrub_retired_persona_files,
};
pub use profile_sync::{
    RememberPatch, SlotComputerOpts, apply_computer_smbios_to_machine, assign_computer_fingerprint,
    is_computer_identity_aligned, remember_computer, remember_computer_in_project,
    slot_computer_arch, slot_computer_os,
};
pub use smbios::{
    coerce_rfc4122_uuid, is_rfc4122_uuid, patch_qemu_smbios_args_uuid, repair_kvm_fingerprint_uuid,
};
pub use tool::{
    ComputerTool, KinComputer, filter_computer_create_argv, parse_help_flags,
    probe_kin_computer_capabilities,
};

pub const SERVICE_MISSING_MESSAGE: &str =
    "计算机服务未安装。放好 kin-computer 后可再次创建，已完成的身份不会重抽。";
const INCOMPLETE_MESSAGE: &str = "计算机身份不完整，目录已清掉，可再次创建。";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputerError {
    pub code: Option<String>,
    pub message: String,
}

impl ComputerError {
    fn new(code: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            code: code.map(str::to_string),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ComputerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ComputerError {}

fn js_str(v: Option<&JsValue>) -> String {
    v.filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default()
}

pub fn ensure_container_computer_source_file(dir: &str, os: &str) -> std::io::Result<()> {
    let comp = jspath::join(&[dir, "system", "etc", "kin-computer"]);
    if let Ok(st) = fs::symlink_metadata(&comp) {
        if st.is_file() && st.len() > 0 {
            return Ok(());
        }
        let _ = if st.is_dir() {
            fs::remove_dir_all(&comp)
        } else {
            fs::remove_file(&comp)
        };
    }
    let label = match js_trim(os).to_lowercase().as_str() {
        "windows" => "windows-pc",
        "macos" => "macos-pc",
        _ => "linux-pc",
    };
    let parent = jspath::dirname(&comp);
    super::mkdir_p_755(&parent)?;
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o644);
    std::io::Write::write_all(&mut o.open(&comp)?, format!("source={label}\n").as_bytes())
}

pub fn detect_host_cpu_vendor(env: &SlotEnv, cpuinfo_path: &str) -> &'static str {
    let o = env
        .get("KIN_KVM_HOST_CPU_VENDOR")
        .or_else(|| env.get("KIN_HOST_CPU_VENDOR"));
    match js_trim(o.unwrap_or("")).to_lowercase().as_str() {
        "amd" | "authenticamd" => return "amd",
        "intel" | "genuineintel" => return "intel",
        "any" => return "any",
        _ => {}
    }
    if let Ok(text) = fs::read_to_string(cpuinfo_path) {
        for line in text.lines() {
            let l = line.trim_start_matches(jsjson::is_js_whitespace);
            if let Some(rest) = l.strip_prefix("vendor_id") {
                let rest = rest.trim_start_matches(jsjson::is_js_whitespace);
                if let Some(v) = rest.strip_prefix(':') {
                    let v: String = v
                        .trim_start_matches(jsjson::is_js_whitespace)
                        .chars()
                        .take_while(|c| !jsjson::is_js_whitespace(*c))
                        .collect();
                    return match v.as_str() {
                        "AuthenticAMD" => "amd",
                        "GenuineIntel" => "intel",
                        _ => "any",
                    };
                }
            }
        }
    }
    "any"
}

#[derive(Clone, Debug, Default)]
pub struct ComputerDirOpts {
    pub seed_id: String,
    pub out_dir: String,
    pub runtime: String,
    pub os: String,
    pub arch: Option<String>,
    pub algorithm: Option<String>,
    pub os_family: Option<String>,
    pub tz: String,
    pub locale: String,
    pub theme: String,
    pub cpu_vendor: Option<String>,
    pub username: String,
    pub taken_usernames: Option<Vec<String>>,
    pub telemetry: bool,
    pub force: bool,
    pub custom_input: Option<super::custom_spec::ComputerInput>,
    /// Unusable pinned copy for a non-builtin source: reuse existing dir, never silently fall back to builtin.
    pub custom_input_error: Option<ComputerError>,
}

pub const CUSTOM_CORPUS_UNSUPPORTED_MESSAGE: &str = "当前 kin-computer 不支持自定义规格 / 共享真机数据库（缺少参数：{flags}）。请升级 bin/kin-computer 后再创建，或改用算法生成的虚拟机环境。";

fn rm_rf(dir: &str) {
    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_file(dir);
}

pub struct ComputerEnv<'a> {
    pub tool: &'a dyn ComputerTool,
    pub random: &'a dyn MachineRandom,
    pub env: &'a SlotEnv,
    pub cpuinfo_path: &'a str,
}

fn resolve_custom_flag<'a>(flag: &'a str, flags: Option<&BTreeSet<String>>) -> Option<&'a str> {
    let set = flags?;
    if set.contains(flag) {
        return Some(flag);
    }
    if flag == "--linux-corpus" && set.contains("--pc-corpus") {
        return Some("--pc-corpus");
    }
    None
}

/// Whether `tool` has a bundled real-machine backup database usable for `os`.
/// Falls back to `KIN_COMPUTER_BUNDLE_BACKUP` when the tool does not implement `capabilities`.
pub fn tool_builtin_supports_os(tool: &dyn ComputerTool, env: &SlotEnv, os: &str) -> bool {
    match tool.capabilities() {
        Some(caps) => {
            if !caps
                .get("builtin_backup_enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                return false;
            }
            let Some(counts) = caps
                .get("builtin_counts")
                .and_then(serde_json::Value::as_object)
            else {
                return true;
            };
            let key = match js_trim(os).to_ascii_lowercase().as_str() {
                "macos" | "darwin" => "macos",
                "windows" | "win32" => "windows",
                _ => "linux",
            };
            counts
                .get(key)
                .and_then(serde_json::Value::as_u64)
                .is_some_and(|n| n > 0)
        }
        None => {
            let raw = env.trimmed("KIN_COMPUTER_BUNDLE_BACKUP");
            !matches!(
                raw.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        }
    }
}

pub fn ensure_computer_dir(
    o: &ComputerDirOpts,
    ce: &ComputerEnv<'_>,
) -> Result<(Computer, Vec<String>), ComputerError> {
    let seed = js_trim(&o.seed_id).to_string();
    let dir = js_trim(&o.out_dir).to_string();
    if seed.is_empty() || dir.is_empty() {
        return Err(ComputerError::new(None, "seedId and outDir required"));
    }
    let runtime = {
        let r = js_trim(if o.runtime.is_empty() {
            "docker"
        } else {
            &o.runtime
        })
        .to_lowercase();
        if r != "docker" && r != "kvm" {
            return Err(ComputerError::new(
                None,
                format!("invalid computer runtime: {}", o.runtime),
            ));
        }
        r
    };
    let os = {
        let s = js_trim(if o.os.is_empty() { "linux" } else { &o.os }).to_lowercase();
        if !["linux", "windows", "macos"].contains(&s.as_str()) {
            return Err(ComputerError::new(
                None,
                format!("invalid computer os: {}", o.os),
            ));
        }
        s
    };
    let kvm = runtime == "kvm";
    if !o.force {
        let ready = if kvm {
            linux_computer(&dir)
        } else {
            container_computer(&dir)
        };
        if let Some(mut c) = ready {
            if !kvm {
                let _ = ensure_container_computer_source_file(&dir, &os);
            }
            normalize_fingerprint_modes(&dir);
            c.created = false;
            return Ok((c, Vec::new()));
        }
        if kvm && Path::new(&dir).exists() {
            repair_kvm_fingerprint_uuid(&dir, ce.random);
            if let Some(mut c) = linux_computer(&dir) {
                normalize_fingerprint_modes(&dir);
                c.created = false;
                return Ok((c, Vec::new()));
            }
        }
    }
    if let Some(e) = &o.custom_input_error {
        return Err(e.clone());
    }
    if !ce.tool.exists() {
        return Err(ComputerError::new(
            Some("computer_service_missing"),
            SERVICE_MISSING_MESSAGE,
        ));
    }
    let flags = ce.tool.create_flags();
    let explicit_alg = o
        .algorithm
        .as_deref()
        .map(|s| js_trim(s).to_lowercase())
        .filter(|a| matches!(a.as_str(), "auto" | "real_db" | "synthetic"));
    if let Some(alg) = explicit_alg
        .as_deref()
        .filter(|a| matches!(*a, "real_db" | "synthetic"))
    {
        if !flags
            .as_ref()
            .is_some_and(|set| set.contains("--algorithm"))
        {
            return Err(ComputerError::new(
                Some("kin_computer_algorithm_unsupported"),
                format!(
                    "kin-computer binary does not support --algorithm {alg}; refusing to silently fall back"
                ),
            ));
        }
    }
    let effective_alg = match explicit_alg.as_deref() {
        Some("real_db") => Some("real_db"),
        Some("synthetic") => Some("synthetic"),
        _ if o.custom_input.is_none()
            && !tool_builtin_supports_os(ce.tool, ce.env, &os)
            && (flags
                .as_ref()
                .is_some_and(|set| set.contains("--algorithm"))
                || (flags.is_none() && ce.tool.capabilities().is_some())) =>
        {
            Some("synthetic")
        }
        _ => None,
    };
    if let Some(input) = &o.custom_input {
        // Require explicit flag support (None is not proof); filter_computer_create_argv would otherwise drop them silently.
        let mut missing: Vec<&str> = Vec::new();
        if resolve_custom_flag(input.flag, flags.as_ref()).is_none() {
            missing.push(input.flag);
        }
        if input.corpus_mode.is_some()
            && !flags
                .as_ref()
                .is_some_and(|set| set.contains("--corpus-mode"))
        {
            missing.push("--corpus-mode");
        }
        if !missing.is_empty() {
            return Err(ComputerError::new(
                Some("kin_computer_custom_corpus_unsupported"),
                CUSTOM_CORPUS_UNSUPPORTED_MESSAGE.replace("{flags}", &missing.join(" ")),
            ));
        }
        if !Path::new(&input.path).is_file() {
            return Err(ComputerError::new(
                Some("computer_spec_snapshot_missing"),
                "槽位的自定义规格 / 真机库固定副本缺失，无法按原来源创建计算机",
            ));
        }
    }
    let timeout = if kvm { 120_000 } else { 180_000 };
    let argv = run_computer_create(
        o,
        &seed,
        &dir,
        &runtime,
        &os,
        effective_alg,
        flags.as_ref(),
        ce,
    )?;
    let ran = ce.tool.run(&argv, timeout);
    if let Err(detail) = ran {
        rm_rf(&dir);
        let head: String = {
            let units: Vec<u16> = detail.encode_utf16().take(240).collect();
            String::from_utf16_lossy(&units)
        };
        return Err(ComputerError::new(
            Some("computer_create_failed"),
            format!("计算机身份创建失败，目录已清掉，可再次创建：{head}"),
        ));
    }
    if kvm {
        repair_kvm_fingerprint_uuid(&dir, ce.random);
    }
    let written = if kvm {
        linux_computer(&dir)
    } else {
        container_computer(&dir)
    };
    let Some(mut c) = written else {
        rm_rf(&dir);
        return Err(ComputerError::new(
            Some("computer_create_failed"),
            INCOMPLETE_MESSAGE,
        ));
    };
    if !kvm {
        let _ = ensure_container_computer_source_file(&dir, &os);
    }
    normalize_fingerprint_modes(&dir);
    c.created = true;
    Ok((c, argv))
}

/// Builds and sanitizes the `kin-computer create` argv for `ensure_computer_dir`.
#[allow(clippy::too_many_arguments)]
fn run_computer_create(
    o: &ComputerDirOpts,
    seed: &str,
    dir: &str,
    runtime: &str,
    os: &str,
    effective_alg: Option<&str>,
    flags: Option<&BTreeSet<String>>,
    ce: &ComputerEnv<'_>,
) -> Result<Vec<String>, ComputerError> {
    let kvm = runtime == "kvm";
    if Path::new(dir).exists() {
        rm_rf(dir);
    }
    fs::create_dir_all(dir).map_err(|e| ComputerError::new(None, e.to_string()))?;
    let mut argv: Vec<String> = vec![
        ce.tool.bin(),
        "create".into(),
        "--runtime".into(),
        runtime.to_string(),
        format!("--vm-id={seed}"),
        "--out".into(),
        dir.to_string(),
    ];
    if os != "linux" {
        argv.push("--os".into());
        argv.push(os.to_string());
    }
    if os == "macos" {
        if let Some(arch) = o
            .arch
            .as_deref()
            .map(|s| js_trim(s).to_lowercase())
            .filter(|a| matches!(a.as_str(), "any" | "arm64" | "x64"))
        {
            if arch != "any" || flags.is_some_and(|set| set.contains("--arch")) {
                argv.push("--arch".into());
                argv.push(arch);
            }
        }
    }
    if let Some(alg) = effective_alg.filter(|a| *a != "auto") {
        argv.push("--algorithm".into());
        argv.push(alg.to_string());
    }
    let vendor = match &o.cpu_vendor {
        Some(v) if !v.is_empty() => js_trim(v).to_lowercase(),
        _ if kvm => detect_host_cpu_vendor(ce.env, ce.cpuinfo_path).to_string(),
        _ => "any".into(),
    };
    if ["amd", "intel", "any"].contains(&vendor.as_str()) {
        argv.push("--cpu-vendor".into());
        argv.push(vendor);
    }
    let family = match &o.os_family {
        Some(f) if os == "linux" => js_trim(f).to_lowercase(),
        _ if os == "linux" => "debian".into(),
        _ => String::new(),
    };
    if family == "debian" || family == "any" {
        argv.push("--os-family".into());
        argv.push(family);
    }
    let tz = valid_timezone(&o.tz);
    if !tz.is_empty() {
        argv.push("--tz".into());
        argv.push(tz);
    }
    let locale = js_trim(&o.locale).to_string();
    if !locale.is_empty() {
        argv.push("--locale".into());
        argv.push(locale);
    }
    let theme = js_trim(&o.theme).to_string();
    if !theme.is_empty() {
        argv.push("--theme".into());
        argv.push(theme);
    }
    if o.telemetry {
        argv.push("--telemetry".into());
        argv.push("on".into());
    }
    let user = js_trim(&o.username).to_string();
    if is_valid_slot_username(&JsValue::from(user.as_str())) {
        argv.push("--username".into());
        argv.push(user);
    }
    if let Some(taken) = &o.taken_usernames {
        let list: Vec<String> = taken
            .iter()
            .map(|u| js_trim(u).to_lowercase())
            .filter(|u| !u.is_empty())
            .collect();
        if !list.is_empty() {
            argv.push("--exclude-usernames".into());
            argv.push(list.join(","));
        }
    }
    if let Some(input) = &o.custom_input {
        let effective_flag = resolve_custom_flag(input.flag, flags).unwrap_or(input.flag);
        argv.push(effective_flag.into());
        argv.push(input.path.clone());
        if let Some(mode) = input.corpus_mode {
            argv.push("--corpus-mode".into());
            argv.push(mode.into());
        }
    }
    let (argv, dropped) = filter_computer_create_argv(&argv, flags);
    if !dropped.is_empty() {
        tracing_warn(seed, &dropped);
    }
    Ok(argv)
}

fn tracing_warn(vm: &str, dropped: &[String]) {
    let mut o = JsObject::new();
    o.set("event", "kin_computer_flags_unsupported");
    o.set("vm", vm);
    o.set(
        "dropped",
        JsValue::Array(dropped.iter().map(|d| JsValue::from(d.as_str())).collect()),
    );
    eprintln!("{}", jsjson::stringify(&JsValue::Object(o)));
}

pub fn ensure_slot_computer(
    project_root: &str,
    vm: &JsValue,
    opts: &SlotComputerOpts<'_>,
    ce: &ComputerEnv<'_>,
) -> Result<(Computer, Vec<String>), ComputerError> {
    let id = js_str(vm.get("id"));
    if project_root.is_empty() || id.is_empty() {
        return Err(ComputerError::new(None, "projectRoot and vm id required"));
    }
    let kvm = is_kvm_runtime(vm);
    let fp = vm.get("fingerprint");
    let nn = super::profile::nullish;
    let tz = nn(&[
        opts.timezone,
        vm.get("timezone"),
        fp.and_then(|f| f.get("timezone")),
    ]);
    let empty = JsValue::String(String::new());
    let locale = nn(&[
        opts.locale,
        vm.get("locale"),
        fp.and_then(|f| f.get("locale")),
        Some(&empty),
    ]);
    let username = nn(&[opts.username, fp.and_then(|f| f.get("username"))]);
    let telemetry = vm
        .get("seed_policy")
        .filter(|v| v.truthy())
        .and_then(|p| p.get("telemetry_disabled"))
        == Some(&JsValue::Bool(false));
    let os = slot_computer_os(vm, opts.os.as_deref());
    let arch = (os == "macos").then(|| slot_computer_arch(vm).unwrap_or_else(|| "any".into()));
    let source = super::custom_spec::record_computer_source(vm);
    let algorithm = match source {
        super::custom_spec::ComputerSource::Synthetic => Some("synthetic".to_string()),
        super::custom_spec::ComputerSource::Builtin => Some("auto".to_string()),
        _ => None,
    };
    let theme = vm
        .get("seed_policy")
        .and_then(|p| p.get("theme"))
        .and_then(JsValue::as_str)
        .map(|t| js_trim(t).to_string())
        .unwrap_or_default();
    let (custom_input, custom_input_error) =
        match super::custom_spec::slot_computer_input(project_root, ce.env, vm) {
            Ok(c) => (c, None),
            Err(e) => (None, Some(ComputerError::new(Some(e.code), e.message))),
        };
    let (computer, argv) = ensure_computer_dir(
        &ComputerDirOpts {
            seed_id: id.clone(),
            out_dir: fingerprint_dir(project_root, &id),
            runtime: if kvm { "kvm" } else { "docker" }.into(),
            os: os.into(),
            arch,
            algorithm,
            os_family: (os == "linux").then(|| "debian".into()),
            tz: js_str(tz),
            locale: js_trim(&super::profile::string_nullish(locale)).to_string(),
            theme,
            cpu_vendor: opts.cpu_vendor.clone(),
            username: super::profile::string_nullish(username),
            taken_usernames: opts.taken.map(|t| t.username.iter().cloned().collect()),
            telemetry,
            force: opts.fresh,
            custom_input,
            custom_input_error,
        },
        ce,
    )?;
    Ok((computer, argv))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::{Arc, Mutex};

    use super::super::workstation::TakenKeys;
    use super::*;
    use crate::machine_spec::SystemRandom;

    mod creation;
    mod recovery;
    mod reuse;

    pub(crate) fn tests_flags() -> &'static [&'static str] {
        OLD_FLAGS
    }

    const OLD_FLAGS: &[&str] = &[
        "--runtime",
        "--vm-id",
        "--out",
        "--os",
        "--tz",
        "--locale",
        "--theme",
        "--telemetry",
        "--cpu-vendor",
        "--os-family",
        "--username",
        "--exclude-usernames",
    ];

    struct FakeTool {
        flags: Option<BTreeSet<String>>,
        runs: Mutex<Vec<Vec<String>>>,
    }

    impl FakeTool {
        fn new(extra: &[&str], _unused: bool) -> Self {
            let flags = OLD_FLAGS
                .iter()
                .chain(extra)
                .map(|f| f.to_string())
                .collect();
            Self {
                flags: Some(flags),
                runs: Mutex::new(Vec::new()),
            }
        }
        fn runs(&self) -> Vec<Vec<String>> {
            self.runs.lock().unwrap().clone()
        }
    }

    fn arg<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
        let i = argv.iter().position(|a| a == flag)?;
        argv.get(i + 1).map(String::as_str)
    }

    fn write(path: &str, body: &str, mode: u32) {
        fs::create_dir_all(jspath::dirname(path)).unwrap();
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    impl ComputerTool for FakeTool {
        fn bin(&self) -> String {
            "/opt/kin/bin/kin-computer".into()
        }
        fn exists(&self) -> bool {
            true
        }
        fn create_flags(&self) -> Option<BTreeSet<String>> {
            self.flags.clone()
        }
        fn run(&self, argv: &[String], _timeout_ms: u64) -> Result<(), String> {
            self.runs.lock().unwrap().push(argv.to_vec());
            let out = arg(argv, "--out").unwrap().to_string();
            let p = |rel: &[&str]| {
                let mut parts = vec![out.as_str()];
                parts.extend_from_slice(rel);
                jspath::join(&parts)
            };
            if arg(argv, "--runtime") == Some("kvm") {
                write(
                    &p(&["identity.json"]),
                    r#"{"hostname":"pc-a1","machine_id":"0123456789abcdef0123456789abcdef","uuid":"12345678-1234-4234-8234-123456789abc"}"#,
                    0o600,
                );
                write(
                    &p(&["qemu-smbios.args"]),
                    "-uuid\n12345678-1234-4234-8234-123456789abc\n",
                    0o644,
                );
                return Ok(());
            }
            write(&p(&["system", "etc", "hostname"]), "pc-a1\n", 0o644);
            write(
                &p(&["system", "etc", "machine-id"]),
                "0123456789abcdef0123456789abcdef\n",
                0o644,
            );
            write(
                &p(&["system", "hardware", "mac"]),
                "aa:bb:cc:dd:ee:01\n",
                0o644,
            );
            fs::create_dir_all(p(&["system", "dmi", "id"])).unwrap();
            Ok(())
        }
    }

    fn scratch(tag: &str) -> String {
        std::env::temp_dir()
            .join(format!(
                "vm2-computer-{tag}-{}-{}",
                std::process::id(),
                crate::util::random_hex(4).unwrap()
            ))
            .to_string_lossy()
            .into_owned()
    }

    fn create(root: &str, vm: JsObject, tool: &FakeTool) -> Computer {
        let env = SlotEnv::empty().with("KIN_KVM_HOST_CPU_VENDOR", "amd");
        let ce = ComputerEnv {
            tool,
            random: &SystemRandom,
            env: &env,
            cpuinfo_path: "/nonexistent/cpuinfo",
        };
        let (c, argv) = ensure_slot_computer(
            root,
            &JsValue::Object(vm),
            &SlotComputerOpts::default(),
            &ce,
        )
        .unwrap();
        assert!(!argv.is_empty());
        c
    }

    fn kvm_vm(extra: &[(&str, &str)]) -> JsObject {
        let mut vm = JsObject::new()
            .with("id", "vm-07")
            .with("runtime", JsObject::new().with("type", "kvm"));
        for (k, v) in extra {
            vm.set(*k, *v);
        }
        vm
    }

    fn mode(path: &str) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    const CUSTOM_FLAGS: &[&str] = &[
        "--spec-file",
        "--macos-corpus",
        "--pc-corpus",
        "--corpus-mode",
    ];

    struct ToggleHost {
        kernels_ok: std::sync::atomic::AtomicBool,
        ensured: Mutex<Vec<String>>,
        released: Mutex<Vec<(String, String)>>,
    }
    impl ToggleHost {
        fn new(kernels_ok: bool) -> Self {
            Self {
                kernels_ok: std::sync::atomic::AtomicBool::new(kernels_ok),
                ensured: Mutex::new(Vec::new()),
                released: Mutex::new(Vec::new()),
            }
        }
    }
    impl crate::lifecycle::create::CreateEnv for ToggleHost {
        fn probe_kvm<'a>(&'a self) -> crate::lifecycle::BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn local_crag_supported(&self) -> bool {
            true
        }
        fn preflight_kernels(&self, _vm: &JsObject) -> Result<(), String> {
            if self.kernels_ok.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(())
            } else {
                Err("kernel_package_missing".into())
            }
        }
        fn computer_pack(
            &self,
            _: &JsObject,
            _: &[JsObject],
        ) -> Result<JsObject, (String, String)> {
            unreachable!("the identity half builds the computer")
        }
        fn ensure_slot(&self, id: &str, _: Option<&str>, _: &str) -> Option<(String, f64)> {
            self.ensured.lock().unwrap().push(id.to_string());
            None
        }
        fn release_slot(&self, id: &str, provider: &str) {
            self.released
                .lock()
                .unwrap()
                .push((id.to_string(), provider.to_string()));
        }
        fn picked_proxy_state(&self, _: &str, _: Option<&str>, _: &str) -> Option<bool> {
            Some(true)
        }
        fn random(&self) -> &dyn MachineRandom {
            &SystemRandom
        }
    }

    fn create_env(
        root: &str,
        tool: Arc<FakeTool>,
        kernels_ok: bool,
    ) -> super::super::source::IdentityCreateEnv {
        create_env_on(root, tool, Arc::new(ToggleHost::new(kernels_ok)))
    }

    fn create_env_on(
        root: &str,
        tool: Arc<FakeTool>,
        host: Arc<ToggleHost>,
    ) -> super::super::source::IdentityCreateEnv {
        use crate::util::FixedClock;
        super::super::source::IdentityCreateEnv {
            identity: Arc::new(super::super::source::SlotIdentity::new(
                root.to_string(),
                tool,
                Arc::new(SystemRandom),
                SlotEnv::empty().with("KIN_KVM_HOST_CPU_VENDOR", "amd"),
                Arc::new(super::super::source::FixedPepper("pepper".into())),
                Arc::new(FixedClock(1_700_000_000_000)),
            )),
            host,
        }
    }

    async fn build_slot(
        env: &dyn crate::lifecycle::create::CreateEnv,
        body: JsObject,
    ) -> Result<crate::lifecycle::create::BuiltRecord, crate::lifecycle::StepError> {
        use crate::lifecycle::create::{BodyFactory, Caller, CreateDefaults, RecordFactory};
        let f = BodyFactory {
            body,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        f.build("vm-a-07", 7, &[]).await
    }

    fn real_lifecycle(
        root: &str,
        tool: Arc<FakeTool>,
    ) -> (
        Arc<crate::lifecycle::SlotLifecycle>,
        Arc<crate::lifecycle::create::codex_lifecycle_tests::StubRuntime>,
    ) {
        real_lifecycle_mirrored(
            root,
            tool,
            Arc::new(crate::lifecycle::create::codex_lifecycle_tests::NoopMirror),
        )
    }

    #[derive(Default)]
    struct RecordingMirror(Mutex<BTreeSet<String>>);
    impl crate::lifecycle::VmPgMirror for RecordingMirror {
        fn upsert<'a>(
            &'a self,
            vm: &'a JsObject,
        ) -> crate::lifecycle::BoxFut<'a, Result<(), String>> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            self.0.lock().unwrap().insert(id);
            Box::pin(async { Ok(()) })
        }
        fn delete<'a>(
            &'a self,
            vm_id: &'a str,
        ) -> crate::lifecycle::BoxFut<'a, Result<(), String>> {
            self.0.lock().unwrap().remove(vm_id);
            Box::pin(async { Ok(()) })
        }
    }

    fn real_lifecycle_mirrored(
        root: &str,
        tool: Arc<FakeTool>,
        mirror: Arc<dyn crate::lifecycle::VmPgMirror>,
    ) -> (
        Arc<crate::lifecycle::SlotLifecycle>,
        Arc<crate::lifecycle::create::codex_lifecycle_tests::StubRuntime>,
    ) {
        use crate::lifecycle::create::codex_lifecycle_tests as t;
        use crate::util::FixedClock;
        let clock: Arc<dyn crate::util::Clock> = Arc::new(crate::util::SystemClock);
        let store = Arc::new(crate::vm_file::VmStore::new(
            root.to_string(),
            clock.clone(),
        ));
        let env = SlotEnv::empty().with("KIN_KVM_HOST_CPU_VENDOR", "amd");
        let trash = Arc::new(
            crate::trash::SlotTrash::new(root.to_string(), clock.clone())
                .with_pinned_specs(super::super::custom_spec::computer_specs_root(root, &env)),
        );
        let runtime = Arc::new(t::StubRuntime::new());
        let identity = Arc::new(super::super::source::SlotIdentity::new(
            root.to_string(),
            tool,
            Arc::new(SystemRandom),
            env.clone(),
            Arc::new(super::super::source::FixedPepper("pepper".into())),
            Arc::new(FixedClock(1_700_000_000_000)),
        ));
        let lc = crate::lifecycle::SlotLifecycle::new(crate::lifecycle::Deps {
            project_root: root.to_string(),
            store: store.clone(),
            trash,
            runtime: runtime.clone(),
            exit: Arc::new(t::StubExit { store }),
            mirror,
            events: Arc::new(t::NoopEvents),
            scheduler: Arc::new(t::RecordingScheduler {
                sticky_deleted: Mutex::new(Vec::new()),
                inactive: Mutex::new(Vec::new()),
            }),
            watchdog: Arc::new(t::NoopWatchdog),
            credentials: Arc::new(t::StubCreds),
            panel: Arc::new(t::NoopPanel),
            identity,
            clock,
            env,
            recover_settle_ms: 0,
            cluster: None,
        });
        (lc, runtime)
    }

    async fn create_slot(
        lc: &Arc<crate::lifecycle::SlotLifecycle>,
        env: &dyn crate::lifecycle::create::CreateEnv,
        id: &str,
        body: JsObject,
    ) -> Result<JsObject, crate::lifecycle::StepError> {
        create_slot_with(lc, env, id, body, JsObject::new()).await
    }

    async fn create_slot_with(
        lc: &Arc<crate::lifecycle::SlotLifecycle>,
        env: &dyn crate::lifecycle::create::CreateEnv,
        id: &str,
        body: JsObject,
        routing: JsObject,
    ) -> Result<JsObject, crate::lifecycle::StepError> {
        use crate::lifecycle::create::{BodyFactory, Caller, CreateDefaults, CreateSpec};
        let f = BodyFactory {
            body: body.with("id", id).with("start", false),
            routing: JsValue::Object(routing),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let spec = CreateSpec {
            requested_id: Some(id.to_string()),
            ..Default::default()
        };
        lc.create(spec, &f).await.map(|d| d.vm.unwrap())
    }

    fn spec_body(id: &serde_json::Value) -> JsObject {
        JsObject::new()
            .with("runtime_type", "docker")
            .with("computer_source", "custom_spec")
            .with("computer_spec_id", id.as_str().unwrap())
    }

    fn mac_spec_doc(name: &str, model: &str, chip: &str) -> serde_json::Value {
        serde_json::json!({ "name": name, "os": "linux", "hardware": {
            "manufacturer": "Dell Inc.", "product_name": model,
            "cpu_model": chip, "ram_gb": 16 } })
    }

    fn pinned(root: &str, id: &str) -> String {
        format!("{root}/data/computer-specs/slots/{id}/spec.json")
    }
}
