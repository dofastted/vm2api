use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::env::SlotEnv;
use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::jscompat_local::path as jspath;
use crate::kind::{ModeOpts, is_custom_kvm_mode, is_kvm_runtime, is_valid_slot_username};
use crate::machine_profile::valid_timezone;
use crate::machine_spec::MachineRandom;
use crate::vm_file::write_atomic_text;

use super::workstation::{TakenKeys, generate_workstation_fingerprint, is_hostname, is_machine_id};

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

pub trait ComputerTool: Send + Sync {
    fn bin(&self) -> String;
    fn exists(&self) -> bool {
        Path::new(&self.bin()).exists()
    }
    fn create_flags(&self) -> Option<BTreeSet<String>>;
    fn capabilities(&self) -> Option<serde_json::Value> {
        None
    }
    fn run(&self, argv: &[String], timeout_ms: u64) -> Result<(), String>;
}

pub fn parse_help_flags(text: &str) -> BTreeSet<String> {
    let b = text.as_bytes();
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i + 2 < b.len() {
        if b[i] == b'-' && b[i + 1] == b'-' && b[i + 2].is_ascii_lowercase() {
            let mut j = i + 3;
            while j < b.len()
                && (b[j].is_ascii_lowercase() || b[j].is_ascii_digit() || b[j] == b'-')
            {
                j += 1;
            }
            out.insert(text[i..j].to_string());
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

pub struct KinComputer {
    bin: String,
    backup_override: Option<String>,
    cache: Mutex<HashMap<String, BTreeSet<String>>>,
    caps_cache: Mutex<HashMap<String, serde_json::Value>>,
}

impl KinComputer {
    pub fn new(bin: impl Into<String>) -> Self {
        Self {
            bin: bin.into(),
            backup_override: None,
            cache: Mutex::new(HashMap::new()),
            caps_cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn from_env(env: &SlotEnv, repo_root: &str) -> Self {
        let from_env = env.trimmed("KIN_COMPUTER_BIN");
        let mut tool = Self::new(if from_env.is_empty() {
            jspath::join(&[repo_root, "bin", "kin-computer"])
        } else {
            from_env
        });
        let backup = env.trimmed("KIN_COMPUTER_BUNDLE_BACKUP");
        if !backup.is_empty() {
            tool.backup_override = Some(backup);
        }
        tool
    }

    fn effective_backup_env(&self) -> String {
        self.backup_override
            .clone()
            .or_else(|| std::env::var("KIN_COMPUTER_BUNDLE_BACKUP").ok())
            .unwrap_or_default()
    }
}

/// Cached probe of `kin-computer capabilities` keyed by `(binary_path, size, mtime, backup_env)`.
pub fn probe_kin_computer_capabilities(
    env: &SlotEnv,
    repo_root: &str,
) -> Option<serde_json::Value> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<String, serde_json::Value>>> =
        std::sync::OnceLock::new();
    let tool = KinComputer::from_env(env, repo_root);
    let md = fs::metadata(&tool.bin).ok()?;
    let backup_env = tool.effective_backup_env();
    let key = format!(
        "{}\0{}\0{}.{}\0{backup_env}",
        tool.bin,
        md.len(),
        md.mtime(),
        md.mtime_nsec()
    );
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(hit) = cache.lock().ok()?.get(&key) {
        return Some(hit.clone());
    }
    let caps = tool.capabilities()?;
    if let Ok(mut c) = cache.lock() {
        c.insert(key, caps.clone());
    }
    Some(caps)
}

fn run_with_timeout(
    argv: &[String],
    timeout_ms: u64,
    backup_override: Option<&str>,
) -> Result<(bool, String, String), String> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(val) = backup_override {
        cmd.env("KIN_COMPUTER_BUNDLE_BACKUP", val);
    }
    let mut child = cmd.spawn().map_err(|e| {
        let code = match e.kind() {
            std::io::ErrorKind::NotFound => "ENOENT",
            std::io::ErrorKind::PermissionDenied => "EACCES",
            _ => "EIO",
        };
        format!("spawnSync {} {code}", argv[0])
    })?;
    let mut so = child.stdout.take().expect("piped stdout");
    let mut se = child.stderr.take().expect("piped stderr");
    let t_out = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = so.read_to_end(&mut s);
        s
    });
    let t_err = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = se.read_to_end(&mut s);
        s
    });
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() >= deadline => {
                timed_out = true;
                // SAFETY: plain kill(2) on our own child's pid.
                unsafe {
                    libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
                }
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break None,
        }
    };
    let stdout = String::from_utf8_lossy(&t_out.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&t_err.join().unwrap_or_default()).into_owned();
    if timed_out {
        return Err(first_text(
            &stderr,
            &stdout,
            &format!("spawnSync {} ETIMEDOUT", argv[0]),
        ));
    }
    Ok((status.is_some_and(|s| s.success()), stdout, stderr))
}

fn first_text(stderr: &str, stdout: &str, message: &str) -> String {
    let pick = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        message
    };
    js_trim(pick).to_string()
}

impl ComputerTool for KinComputer {
    fn bin(&self) -> String {
        self.bin.clone()
    }

    fn create_flags(&self) -> Option<BTreeSet<String>> {
        let md = fs::metadata(&self.bin).ok()?;
        let key = format!(
            "{}\0{}\0{}.{}",
            self.bin,
            md.len(),
            md.mtime(),
            md.mtime_nsec()
        );
        if let Some(hit) = self.cache.lock().ok()?.get(&key) {
            return Some(hit.clone());
        }
        let argv = [self.bin.clone(), "create".into(), "--help".into()];
        let (ok, stdout, _) =
            run_with_timeout(&argv, 15_000, self.backup_override.as_deref()).ok()?;
        if !ok {
            return None;
        }
        let found = parse_help_flags(&stdout);
        if !(found.contains("--runtime") && found.contains("--vm-id") && found.contains("--out")) {
            return None;
        }
        if let Ok(mut c) = self.cache.lock() {
            c.insert(key, found.clone());
        }
        Some(found)
    }

    fn capabilities(&self) -> Option<serde_json::Value> {
        let md = fs::metadata(&self.bin).ok()?;
        let backup_env = self.effective_backup_env();
        let key = format!(
            "{}\0{}\0{}.{}\0{}",
            self.bin,
            md.len(),
            md.mtime(),
            md.mtime_nsec(),
            backup_env
        );
        if let Some(hit) = self.caps_cache.lock().ok()?.get(&key) {
            return Some(hit.clone());
        }
        let argv = [self.bin.clone(), "capabilities".into()];
        let (ok, stdout, _) =
            run_with_timeout(&argv, 15_000, self.backup_override.as_deref()).ok()?;
        if !ok {
            return None;
        }
        let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
        if !parsed.is_object() {
            return None;
        }
        if let Ok(mut c) = self.caps_cache.lock() {
            c.insert(key, parsed.clone());
        }
        Some(parsed)
    }

    fn run(&self, argv: &[String], timeout_ms: u64) -> Result<(), String> {
        let (ok, stdout, stderr) =
            run_with_timeout(argv, timeout_ms, self.backup_override.as_deref())?;
        if ok {
            return Ok(());
        }
        let detail = first_text(
            &stderr,
            &stdout,
            &format!("Command failed: {}", argv.join(" ")),
        );
        Err(if detail.is_empty() {
            "vm-os computer identity failed".into()
        } else {
            detail
        })
    }
}

pub fn filter_computer_create_argv(
    argv: &[String],
    supported: Option<&BTreeSet<String>>,
) -> (Vec<String>, Vec<String>) {
    let Some(sup) = supported else {
        return (argv.to_vec(), Vec::new());
    };
    let mut out: Vec<String> = argv.iter().take(2).cloned().collect();
    let mut dropped = Vec::new();
    let mut i = 2;
    while i < argv.len() {
        let token = &argv[i];
        let eq = if token.starts_with("--") {
            token.find('=')
        } else {
            None
        };
        if let Some(eq) = eq.filter(|e| *e > 2) {
            if sup.contains(&token[..eq]) {
                out.push(token.clone());
            } else {
                dropped.push(token[..eq].to_string());
            }
            i += 1;
            continue;
        }
        if sup.contains(token) {
            out.push(token.clone());
            if let Some(v) = argv.get(i + 1) {
                out.push(v.clone());
            }
        } else {
            dropped.push(token.clone());
        }
        i += 2;
    }
    (out, dropped)
}

pub fn fingerprint_dir(project_root: &str, vm_id: &str) -> String {
    jspath::join(&[project_root, "vms", vm_id, "kvm", "fingerprint"])
}

pub fn is_rfc4122_uuid(value: &str) -> bool {
    let s = js_trim(value);
    if s.is_empty() || s == "-" {
        return false;
    }
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

pub fn coerce_rfc4122_uuid(value: &str, r: &dyn MachineRandom) -> String {
    let s = js_trim(value);
    if is_rfc4122_uuid(s) {
        s.to_lowercase()
    } else {
        r.uuid()
    }
}

fn read_json_object(file: &str) -> Option<JsObject> {
    let text = fs::read_to_string(file).ok()?;
    match jsjson::parse(&text).ok()? {
        JsValue::Object(o) => Some(o),
        _ => None,
    }
}

pub fn read_computer_identity_json(dir: &str) -> Option<JsObject> {
    for name in ["identity.json", "pc_identity.json"] {
        let file = jspath::join(&[dir, name]);
        if !Path::new(&file).exists() {
            continue;
        }
        if let Some(o) = read_json_object(&file) {
            return Some(o);
        }
    }
    None
}

pub fn read_slot_machine_profile_json(dir: &str) -> Option<JsObject> {
    let file = jspath::join(&[dir, "slot-machine-profile.json"]);
    if !Path::new(&file).exists() {
        return None;
    }
    read_json_object(&file)
}

pub fn read_hardware_manifest_json(dir: &str) -> Option<JsObject> {
    let file = jspath::join(&[dir, "slot-hardware-manifest.json"]);
    if !Path::new(&file).exists() {
        return None;
    }
    read_json_object(&file)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Computer {
    pub hostname: String,
    pub guest_machine_id: String,
    pub mac: String,
    pub dir: String,
    pub kvm: bool,
    pub username: String,
    pub os_release: Option<JsValue>,
    pub kernel_profile: Option<JsValue>,
    pub cpuid_vendor: String,
    pub cpu_model_id: String,
    pub acpi: Option<JsValue>,
    pub target_guest_os: String,
    pub arch: String,
    pub home_dir: String,
    pub slot_machine_profile: Option<JsObject>,
    pub manifest: Option<JsObject>,
    pub created: bool,
}

impl Computer {
    pub fn to_js(&self) -> JsObject {
        let opt = |v: &Option<JsValue>| v.clone().unwrap_or(JsValue::Null);
        let mut o = JsObject::new();
        o.set("hostname", self.hostname.as_str());
        o.set("guest_machine_id", self.guest_machine_id.as_str());
        o.set("mac", self.mac.as_str());
        o.set("dir", self.dir.as_str());
        o.set("kvm", self.kvm);
        o.set("username", self.username.as_str());
        o.set("os_release", opt(&self.os_release));
        o.set("kernel_profile", opt(&self.kernel_profile));
        o.set("cpuid_vendor", self.cpuid_vendor.as_str());
        o.set("cpu_model_id", self.cpu_model_id.as_str());
        o.set("acpi", opt(&self.acpi));
        if !self.target_guest_os.is_empty() {
            o.set("target_guest_os", self.target_guest_os.as_str());
        }
        if !self.arch.is_empty() {
            o.set("arch", self.arch.as_str());
        }
        if !self.home_dir.is_empty() {
            o.set("home_dir", self.home_dir.as_str());
        }
        o.set("created", self.created);
        o
    }
}

fn js_str(v: Option<&JsValue>) -> String {
    v.filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default()
}

fn apply_extras(c: &mut Computer, data: Option<&JsObject>) {
    let Some(d) = data else {
        return;
    };
    let user = js_trim(&js_str(d.get("username"))).to_string();
    if is_valid_slot_username(&JsValue::from(user.as_str())) {
        c.username = user;
    }
    let obj = |k: &str| {
        d.get(k)
            .filter(|v| matches!(v, JsValue::Object(_) | JsValue::Array(_)))
            .cloned()
    };
    c.os_release = obj("os_release");
    c.kernel_profile = obj("kernel_profile");
    c.cpuid_vendor = js_trim(&js_str(d.get("cpuid_vendor"))).to_string();
    c.cpu_model_id = js_trim(&js_str(d.get("cpu_model_id"))).to_string();
    c.acpi = obj("acpi");
    let guest = js_trim(&js_str(d.get("target_guest_os"))).to_lowercase();
    if matches!(guest.as_str(), "linux" | "windows" | "macos") {
        c.target_guest_os = guest;
    }
    let arch = js_trim(&js_str(d.get("arch"))).to_string();
    if matches!(arch.as_str(), "x64" | "arm64") {
        c.arch = arch;
    }
    let home = js_trim(&js_str(d.get("home_dir"))).to_string();
    let win_home =
        home.len() >= 10 && home.as_bytes()[0].is_ascii_alphabetic() && home.as_bytes()[1] == b':';
    if (home.starts_with('/') || win_home) && !home.contains("..") {
        c.home_dir = home;
    }
}

pub fn linux_computer(dir: &str) -> Option<Computer> {
    let ident = jspath::join(&[dir, "identity.json"]);
    let smbios = jspath::join(&[dir, "qemu-smbios.args"]);
    if !Path::new(&ident).exists() || !Path::new(&smbios).exists() {
        return None;
    }
    let data = read_json_object(&ident)?;
    let hostname = js_trim(&js_str(data.get("hostname"))).to_string();
    let mid = js_trim(&js_str(data.get("machine_id"))).to_lowercase();
    let uuid = js_trim(&js_str(data.get("uuid"))).to_string();
    if !is_hostname(&hostname) || !is_machine_id(&mid) || !is_rfc4122_uuid(&uuid) {
        return None;
    }
    if fs::metadata(&smbios).map(|m| m.len()).unwrap_or(0) == 0 {
        return None;
    }
    let mut c = Computer {
        hostname,
        guest_machine_id: mid,
        dir: dir.to_string(),
        kvm: true,
        slot_machine_profile: read_slot_machine_profile_json(dir),
        manifest: read_hardware_manifest_json(dir),
        ..Computer::default()
    };
    apply_extras(&mut c, Some(&data));
    Some(c)
}

fn read_squeezed(file: &str) -> Option<String> {
    let t = fs::read_to_string(file).ok()?;
    Some(
        t.chars()
            .filter(|c| !jsjson::is_js_whitespace(*c))
            .collect(),
    )
}

fn is_mac(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 17
        && b.iter().enumerate().all(|(i, c)| {
            if i % 3 == 2 {
                *c == b':'
            } else {
                c.is_ascii_digit() || (b'a'..=b'f').contains(c)
            }
        })
}

pub fn container_computer(dir: &str) -> Option<Computer> {
    let host = jspath::join(&[dir, "system", "etc", "hostname"]);
    let mid = jspath::join(&[dir, "system", "etc", "machine-id"]);
    let mac = jspath::join(&[dir, "system", "hardware", "mac"]);
    let dmi = jspath::join(&[dir, "system", "dmi", "id"]);
    for f in [&host, &mid, &mac] {
        if !fs::metadata(f).is_ok_and(|m| m.is_file()) {
            return None;
        }
    }
    if !fs::metadata(&dmi).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let hostname = read_squeezed(&host)?;
    let gmid = read_squeezed(&mid)?.to_lowercase();
    let mac = read_squeezed(&mac)?.to_lowercase();
    if !is_hostname(&hostname) || !is_machine_id(&gmid) || !is_mac(&mac) {
        return None;
    }
    let mut c = Computer {
        hostname,
        guest_machine_id: gmid,
        mac,
        dir: dir.to_string(),
        kvm: false,
        slot_machine_profile: read_slot_machine_profile_json(dir),
        manifest: read_hardware_manifest_json(dir),
        ..Computer::default()
    };
    apply_extras(&mut c, read_computer_identity_json(dir).as_ref());
    Some(c)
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

/// Removes retired macOS persona leftovers from Claude/Codex slots; never call on Gemini `data/computers/`.
pub fn scrub_retired_persona_files(fp_dir: &Path) -> bool {
    let mut removed = false;
    for name in ["macos_persona.json", "SystemVersion.plist", "persona"] {
        let target = fp_dir.join(name);
        let Ok(md) = fs::symlink_metadata(&target) else {
            continue;
        };
        let res = if md.file_type().is_dir() {
            fs::remove_dir_all(&target)
        } else {
            fs::remove_file(&target)
        };
        if res.is_ok() {
            removed = true;
        }
    }
    removed
}

/// Preserves existing exec bits on local persona `bin/`/`sbin/` tools; never grants +x to 0644 files.
pub fn normalize_fingerprint_modes(path: &str) {
    normalize_modes_in(path, false, false);
}

/// Strips all exec bits so untrusted archive imports cannot place executables on slot PATH.
pub fn normalize_untrusted_fingerprint_modes(path: &str) {
    normalize_modes_in(path, false, false);
    strip_exec_bits(path);
}

fn strip_exec_bits(path: &str) {
    let Ok(st) = fs::symlink_metadata(path) else {
        return;
    };
    if st.is_dir() && !st.file_type().is_symlink() {
        if let Ok(rd) = fs::read_dir(path) {
            for e in rd.flatten() {
                strip_exec_bits(&jspath::join(&[path, &e.file_name().to_string_lossy()]));
            }
        }
    } else if st.is_file() {
        let cur = st.permissions().mode() & 0o777;
        let next = cur & !0o111;
        if next != cur {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(next));
        }
    }
}

const DMI_SECRET_FILES: [&str; 4] = [
    "product_uuid",
    "product_serial",
    "board_serial",
    "chassis_serial",
];

fn normalize_modes_in(path: &str, in_persona: bool, in_exec_dir: bool) {
    let Ok(st) = fs::symlink_metadata(path) else {
        return;
    };
    if st.file_type().is_symlink() {
        return;
    }
    if st.is_dir() {
        if st.permissions().mode() & 0o777 != 0o755 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
        }
        let base = jspath::basename(path);
        let is_exec_dir = in_persona && (base == "bin" || base == "sbin");
        if let Ok(rd) = fs::read_dir(path) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                normalize_modes_in(
                    &jspath::join(&[path, &name]),
                    in_persona || name == "persona",
                    is_exec_dir,
                );
            }
        }
        return;
    }
    let base = jspath::basename(path);
    let in_dmi_id = path.ends_with(&format!("/dmi/id/{base}"));
    let trusted_tool = in_exec_dir && st.permissions().mode() & 0o111 != 0;
    let want = if trusted_tool {
        0o755
    } else if in_dmi_id && DMI_SECRET_FILES.contains(&base.as_str()) {
        0o400
    } else {
        0o644
    };
    if st.is_file() && st.permissions().mode() & 0o777 != want {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(want));
    }
}

fn split_smbios(body: &str) -> Vec<String> {
    let chars: Vec<char> = body.chars().collect();
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == ',' && chars.get(i + 1) == Some(&',') {
            cur.push(',');
            i += 2;
            continue;
        }
        if chars[i] == ',' {
            parts.push(std::mem::take(&mut cur));
            i += 1;
            continue;
        }
        cur.push(chars[i]);
        i += 1;
    }
    parts.push(cur);
    parts
}

fn coalesce_broken_comma_parts(parts: Vec<String>) -> Vec<String> {
    let mut merged: Vec<String> = Vec::new();
    for p in parts {
        if !p.contains('=') && !merged.is_empty() {
            let last = merged.last_mut().expect("non-empty");
            last.push(',');
            last.push_str(&p);
        } else {
            merged.push(p);
        }
    }
    merged
}

fn join_smbios(parts: &[String]) -> String {
    parts
        .iter()
        .map(|p| p.replace(',', ",,"))
        .collect::<Vec<_>>()
        .join(",")
}

fn t(s: &str) -> &str {
    js_trim(s)
}

fn split_lines(text: &str) -> Vec<&str> {
    text.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

fn uuid_from_qemu_smbios_args(text: &str) -> String {
    let lines: Vec<&str> = split_lines(text)
        .into_iter()
        .map(t)
        .filter(|l| !l.is_empty())
        .collect();
    let mut uuid = String::new();
    let mut type1 = String::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i] == "-uuid" && lines.get(i + 1).is_some_and(|n| !n.starts_with('-')) {
            i += 1;
            uuid = lines[i].to_string();
        } else if lines[i] == "-smbios"
            && lines.get(i + 1).is_some_and(|n| n.starts_with("type=1,"))
        {
            i += 1;
            type1 = lines[i].to_string();
        }
        i += 1;
    }
    let mut field_uuid: Option<String> = None;
    for part in split_smbios(&type1) {
        if let Some(eq) = part.find('=').filter(|e| *e > 0) {
            if &part[..eq] == "uuid" {
                field_uuid = Some(part[eq + 1..].to_string());
            }
        }
    }
    let pick = field_uuid.filter(|s| !s.is_empty()).unwrap_or(uuid);
    t(&pick).to_string()
}

fn set_type1_uuid(type1: &str, uuid: &str) -> String {
    let body = type1.strip_prefix("type=1,").unwrap_or(type1);
    let parts = if body.is_empty() {
        Vec::new()
    } else {
        coalesce_broken_comma_parts(split_smbios(body))
    };
    let mut found = false;
    let mut next: Vec<String> = parts
        .into_iter()
        .map(|p| match p.find('=') {
            Some(eq) if eq > 0 && &p[..eq] == "uuid" => {
                found = true;
                format!("uuid={uuid}")
            }
            _ => p,
        })
        .collect();
    if !found {
        next.push(format!("uuid={uuid}"));
    }
    format!("type=1,{}", join_smbios(&next))
}

pub fn patch_qemu_smbios_args_uuid(text: &str, uuid: &str) -> String {
    let lines = split_lines(text);
    let mut out: Vec<String> = Vec::new();
    let mut has_uuid_flag = false;
    let mut type1_patched = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = t(line);
        if trimmed == "-uuid" {
            has_uuid_flag = true;
            out.push(line.to_string());
            if lines.get(i + 1).is_some_and(|n| !t(n).starts_with('-')) {
                i += 1;
            }
            out.push(uuid.to_string());
            i += 1;
            continue;
        }
        if trimmed == "-smbios" {
            out.push(line.to_string());
            if let Some(n) = lines.get(i + 1).filter(|n| t(n).starts_with("type=1,")) {
                out.push(set_type1_uuid(t(n), uuid));
                type1_patched = true;
                i += 1;
            }
            i += 1;
            continue;
        }
        out.push(line.to_string());
        i += 1;
    }
    let mut joined = out.join("\n");
    if !has_uuid_flag {
        let body = joined
            .trim_end_matches(jsjson::is_js_whitespace)
            .to_string();
        joined = if body.is_empty() {
            format!("-uuid\n{uuid}\n")
        } else {
            format!("-uuid\n{uuid}\n{body}\n")
        };
    } else if !type1_patched {
        let body = joined
            .trim_end_matches(jsjson::is_js_whitespace)
            .to_string();
        joined = format!("{body}\n-smbios\n{}\n", set_type1_uuid("type=1,", uuid));
    }
    if !joined.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

pub fn repair_kvm_fingerprint_uuid(dir: &str, r: &dyn MachineRandom) -> bool {
    let ident = jspath::join(&[dir, "identity.json"]);
    let smbios = jspath::join(&[dir, "qemu-smbios.args"]);
    if !Path::new(&ident).exists() || !Path::new(&smbios).exists() {
        return false;
    }
    let Some(mut data) = fs::read_to_string(&ident)
        .ok()
        .and_then(|t| jsjson::parse(&t).ok())
        .and_then(|v| match v {
            JsValue::Object(o) => Some(o),
            _ => None,
        })
    else {
        return false;
    };
    let Ok(args) = fs::read_to_string(&smbios) else {
        return false;
    };
    let from_args = uuid_from_qemu_smbios_args(&args);
    let cur = js_str(data.get("uuid"));
    let src = if !cur.is_empty() {
        cur.clone()
    } else {
        from_args
    };
    let uuid = coerce_rfc4122_uuid(&src, r);
    let mut changed = false;
    if !is_rfc4122_uuid(js_trim(&cur)) {
        data.set("uuid", uuid.as_str());
        if let Some(JsValue::Object(hw)) = data.get_mut("hardware") {
            if !is_rfc4122_uuid(js_trim(&js_str(hw.get("hardware_uuid")))) {
                hw.set("hardware_uuid", uuid.as_str());
            }
        }
        let _ = write_atomic_text(
            &ident,
            &jsjson::stringify_pretty(&JsValue::Object(data)),
            Some(0o600),
        );
        changed = true;
    }
    let args = fs::read_to_string(&smbios).unwrap_or(args);
    let patched = patch_qemu_smbios_args_uuid(&args, &uuid);
    if patched != args && fs::write(&smbios, patched).is_ok() {
        changed = true;
    }
    changed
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

#[derive(Clone, Debug, Default)]
pub struct SlotComputerOpts<'a> {
    pub timezone: Option<&'a JsValue>,
    pub locale: Option<&'a JsValue>,
    pub cpu_vendor: Option<String>,
    pub username: Option<&'a JsValue>,
    pub taken: Option<&'a TakenKeys>,
    pub os: Option<String>,
    /// New slot: never reuse an orphan directory left by a failed create.
    pub fresh: bool,
}

pub fn slot_computer_os(vm: &JsValue, explicit: Option<&str>) -> &'static str {
    let pick = |raw: Option<&str>| crate::machine_spec::normalize_computer_os(raw);
    if let Some(os) = pick(explicit) {
        return os;
    }
    if let Some(os) = pick(vm.get("target_computer_os").and_then(JsValue::as_str)) {
        return os;
    }
    if let Some(os) = pick(vm.get("computer_os").and_then(JsValue::as_str)) {
        return os;
    }
    if let Some(fam) = vm
        .get("machine_profile")
        .and_then(|p| p.get("os_family"))
        .and_then(JsValue::as_str)
    {
        if !js_trim(fam).is_empty() {
            return crate::machine_spec::computer_os_of_family(fam);
        }
    }
    "linux"
}

pub fn slot_computer_arch(vm: &JsValue) -> Option<String> {
    let raw = vm
        .get("computer_arch")
        .or_else(|| vm.get("target_computer_arch"))
        .and_then(JsValue::as_str)
        .map(|s| js_trim(s).to_lowercase())?;
    matches!(raw.as_str(), "any" | "arm64" | "x64").then_some(raw)
}

/// Returns `false` when an existing computer directory is misaligned with the slot's OS or
/// identity (missing SSOT `slot-machine-profile.json`, split-brain between `slot-machine-profile.json`
/// / `computer` and `vm.machine_profile` / `vm.machine`, wrong OS or explicit macOS arch, pre-fix
/// non-integer `dmi/id/chassis_type`, wrong `product_uuid` mode, or missing KVM `smbios-type3.bin`),
/// signalling `prepare_start` to rebuild the computer directory while preserving credentials.
pub fn is_computer_identity_aligned(vm: &JsObject, computer: &Computer) -> bool {
    let vm_v = JsValue::Object(vm.clone());
    let want_os = slot_computer_os(&vm_v, None);
    let want_family = crate::machine_spec::computer_os_family(want_os);
    if !computer.target_guest_os.is_empty() && computer.target_guest_os != want_os {
        return false;
    }
    if want_os == "macos" {
        let persona_json = jspath::join(&[&computer.dir, "macos_persona.json"]);
        if !Path::new(&persona_json).is_file() {
            return false;
        }
    }
    if computer.kvm {
        let type3_bin = jspath::join(&[&computer.dir, "smbios-type3.bin"]);
        if !Path::new(&type3_bin).is_file() {
            return false;
        }
    }
    for chassis_path in [
        jspath::join(&[&computer.dir, "system", "dmi", "id", "chassis_type"]),
        jspath::join(&[&computer.dir, "dmi", "id", "chassis_type"]),
    ] {
        if let Ok(raw) = fs::read_to_string(&chassis_path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
        }
    }
    for uuid_path in [
        jspath::join(&[&computer.dir, "system", "dmi", "id", "product_uuid"]),
        jspath::join(&[&computer.dir, "dmi", "id", "product_uuid"]),
    ] {
        if let Ok(meta) = fs::symlink_metadata(&uuid_path) {
            if meta.is_file() && meta.permissions().mode() & 0o777 != 0o400 {
                return false;
            }
        }
    }
    let Some(smp) = &computer.slot_machine_profile else {
        // Pre-SSOT legacy computer directory has no `slot-machine-profile.json`: rebuild so all
        // hardware, DMI, proc, and telemetry traits converge on a single source of truth.
        return false;
    };
    let smp_family = smp
        .get("os_family")
        .and_then(JsValue::as_str)
        .map(crate::machine_profile::normalize_os_family)
        .unwrap_or("");
    if !smp_family.is_empty() && smp_family != want_family {
        return false;
    }
    if want_os == "macos" {
        if let Some(want_arch) = slot_computer_arch(&vm_v).filter(|a| a == "arm64" || a == "x64") {
            let smp_arch = smp
                .get("arch")
                .and_then(JsValue::as_str)
                .map(js_trim)
                .unwrap_or("");
            if !smp_arch.is_empty() && smp_arch != want_arch {
                return false;
            }
        }
    }
    if let Some(JsValue::Object(mp)) = vm.get("machine_profile") {
        let mp_family = mp
            .get("os_family")
            .and_then(JsValue::as_str)
            .map(crate::machine_profile::normalize_os_family)
            .unwrap_or("");
        if !mp_family.is_empty() && mp_family != want_family {
            return false;
        }
        let mp_user = mp
            .get("username")
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        if !mp_user.is_empty() && !computer.username.is_empty() && computer.username != mp_user {
            return false;
        }
        let smp_user = smp
            .get("username")
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        if !mp_user.is_empty() && !smp_user.is_empty() && smp_user != mp_user {
            return false;
        }
        let mp_host = mp
            .get("hostname")
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        let smp_host = smp
            .get("hostname")
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        let display_host = smp
            .get("display_hostname")
            .or_else(|| mp.get("display_hostname"))
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        let computer_host_matches = |comp_host: &str| {
            comp_host == mp_host
                || (!display_host.is_empty() && comp_host.eq_ignore_ascii_case(display_host))
                || (want_os == "macos"
                    && mp_host
                        .strip_suffix(".local")
                        .or_else(|| mp_host.strip_suffix(".LOCAL"))
                        .is_some_and(|base| comp_host.eq_ignore_ascii_case(base)))
        };
        if !mp_host.is_empty()
            && !computer.hostname.is_empty()
            && !computer_host_matches(&computer.hostname)
        {
            return false;
        }
        if !mp_host.is_empty() && !smp_host.is_empty() && smp_host != mp_host {
            return false;
        }
        let mp_home = mp
            .get("machine_home")
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        let smp_home = smp
            .get("machine_home")
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        if !mp_home.is_empty() && !smp_home.is_empty() && smp_home != mp_home {
            return false;
        }
    }
    if let (Some(manifest), Some(JsValue::Object(machine))) =
        (&computer.manifest, vm.get("machine"))
    {
        if let (Some(JsValue::Object(t1)), Some(JsValue::Object(m_smbios))) = (
            manifest.get("smbios").and_then(|s| s.get("type1")),
            machine.get("smbios"),
        ) {
            let man_prod = t1
                .get("product")
                .and_then(JsValue::as_str)
                .map(js_trim)
                .unwrap_or("");
            let vm_prod = m_smbios
                .get("product")
                .and_then(JsValue::as_str)
                .map(js_trim)
                .unwrap_or("");
            if !man_prod.is_empty() && !vm_prod.is_empty() && man_prod != vm_prod {
                return false;
            }
        }
    }
    true
}

pub fn apply_computer_smbios_to_machine(vm: &mut JsObject, computer: &Computer) -> bool {
    let Some(manifest) = &computer.manifest else {
        return false;
    };
    let Some(JsValue::Object(smbios_src)) = manifest.get("smbios") else {
        return false;
    };
    let Some(JsValue::Object(t1)) = smbios_src.get("type1") else {
        return false;
    };
    let mut machine = match vm.get("machine") {
        Some(JsValue::Object(m)) => m.clone(),
        _ => JsObject::new(),
    };
    let mut smbios = match machine.get("smbios") {
        Some(JsValue::Object(s)) => s.clone(),
        _ => JsObject::new(),
    };
    let mut changed = false;
    for k in [
        "manufacturer",
        "product",
        "version",
        "family",
        "serial",
        "uuid",
    ] {
        if let Some(v) = t1.get(k).filter(|v| v.truthy()) {
            if smbios.get(k) != Some(v) {
                smbios.set(k, v.clone());
                changed = true;
            }
        }
    }
    if !computer.mac.is_empty()
        && machine.get("mac").and_then(JsValue::as_str) != Some(&computer.mac)
    {
        machine.set("mac", computer.mac.as_str());
        changed = true;
    }
    if changed {
        machine.set("smbios", smbios);
        vm.set("machine", machine);
    }
    changed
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

pub fn assign_computer_fingerprint(
    project_root: &str,
    vm: &JsValue,
    taken: &TakenKeys,
    now_iso: &str,
    cpu_vendor: Option<String>,
    fresh: bool,
    ce: &ComputerEnv<'_>,
) -> Result<(JsObject, Computer, Vec<String>), ComputerError> {
    let (computer, argv) = ensure_slot_computer(
        project_root,
        vm,
        &SlotComputerOpts {
            cpu_vendor,
            taken: Some(taken),
            fresh,
            ..SlotComputerOpts::default()
        },
        ce,
    )?;
    if taken.hostname.contains(&computer.hostname)
        || taken.guest_machine_id.contains(&computer.guest_machine_id)
        || (!computer.username.is_empty() && taken.username.contains(&computer.username))
    {
        return Err(ComputerError::new(
            None,
            "workstation fingerprint collision",
        ));
    }
    let mut out = generate_workstation_fingerprint(vm, taken, now_iso, ce.random)
        .map_err(|m| ComputerError::new(None, m))?;
    out.set("hostname", computer.hostname.as_str());
    out.set("guest_machine_id", computer.guest_machine_id.as_str());
    if !computer.target_guest_os.is_empty() {
        out.set(
            "os_family",
            crate::machine_spec::computer_os_family(&computer.target_guest_os),
        );
    }
    if let Some(smp) = &computer.slot_machine_profile {
        out = super::profile::project_profile_to_vm_fingerprint(
            &JsValue::Object(smp.clone()),
            Some(&JsValue::Object(out)),
        );
    } else if let Some(rel) = computer
        .kernel_profile
        .as_ref()
        .and_then(|k| k.get("release"))
        .filter(|v| v.truthy())
    {
        if computer.target_guest_os.is_empty() || computer.target_guest_os == "linux" {
            out.set("linux_kernel", js_trim(&rel.to_js_string()));
        }
    }
    if is_valid_slot_username(&JsValue::from(computer.username.as_str())) {
        out.set("username", computer.username.as_str());
        if is_kvm_runtime(vm) {
            out.set("kvm_custom_user", true);
            if is_custom_kvm_mode(vm, &ModeOpts::default(), ce.env) {
                out.set("guest_uid", 1000.0);
                out.set("guest_gid", 1000.0);
            }
        }
    }
    Ok((out, computer, argv))
}

pub fn remember_computer(
    vm: &mut JsObject,
    computer: &Computer,
    env: &SlotEnv,
) -> Option<RememberPatch> {
    if computer.hostname.is_empty() || !vm.get("id").is_some_and(JsValue::truthy) {
        return None;
    }
    let mut ssot_changed = false;
    if let Some(smp) = &computer.slot_machine_profile {
        if let Some(JsValue::Object(mut cur_mp)) = vm.get("machine_profile").cloned() {
            let before = jsjson::stringify(&JsValue::Object(cur_mp.clone()));
            crate::machine_profile::merge_computer_ssot_into_profile(&mut cur_mp, smp);
            let after = jsjson::stringify(&JsValue::Object(cur_mp.clone()));
            if before != after {
                vm.set("machine_profile", cur_mp.clone());
                let fp_base = if smp
                    .get("hardware")
                    .is_some_and(|v| matches!(v, JsValue::Object(_)))
                {
                    vm.get("fingerprint").cloned().map(|mut v| {
                        if let JsValue::Object(ref mut o) = v {
                            o.remove("hardware");
                        }
                        v
                    })
                } else {
                    vm.get("fingerprint").cloned()
                };
                let fp = super::profile::project_profile_to_vm_fingerprint(
                    &JsValue::Object(cur_mp),
                    fp_base.as_ref(),
                );
                vm.set("fingerprint", fp);
                ssot_changed = true;
            }
        }
    }
    if apply_computer_smbios_to_machine(vm, computer) {
        ssot_changed = true;
    }
    let fp = match vm.get("fingerprint") {
        Some(JsValue::Object(o)) => o.clone(),
        _ => JsObject::new(),
    };
    let has_profile = matches!(
        vm.get("machine_profile"),
        Some(JsValue::Object(_) | JsValue::Array(_))
    );
    let truthy = |k: &str| fp.get(k).is_some_and(JsValue::truthy);
    let next_user = (!truthy("username")
        && !truthy("hostname")
        && !truthy("device_id")
        && is_valid_slot_username(&JsValue::from(computer.username.as_str())))
    .then(|| computer.username.clone());
    let vm_v = JsValue::Object(vm.clone());
    let guest_ids = next_user.is_some()
        && is_kvm_runtime(&vm_v)
        && is_custom_kvm_mode(&vm_v, &ModeOpts::default(), env)
        && !truthy("guest_uid")
        && !truthy("guest_gid");
    let host_matches = if has_profile {
        fp.get("computer_hostname").and_then(JsValue::as_str) == Some(computer.hostname.as_str())
    } else {
        fp.get("hostname").and_then(JsValue::as_str) == Some(computer.hostname.as_str())
    };
    let same = host_matches
        && js_trim(&js_str(fp.get("guest_machine_id"))).to_lowercase() == computer.guest_machine_id
        && next_user.is_none()
        && !ssot_changed;
    if same {
        return None;
    }
    let patch = RememberPatch {
        hostname: computer.hostname.clone(),
        guest_machine_id: computer.guest_machine_id.clone(),
        username: next_user,
        guest_ids,
        machine_profile: if ssot_changed {
            vm.get("machine_profile")
                .and_then(JsValue::as_object)
                .cloned()
        } else {
            None
        },
        machine: if ssot_changed {
            vm.get("machine").and_then(JsValue::as_object).cloned()
        } else {
            None
        },
    };
    let mut next = fp;
    patch.apply(&mut next, has_profile);
    vm.set("fingerprint", next);
    Some(patch)
}

pub fn remember_computer_in_project(
    project_root: &str,
    vm: &mut JsObject,
    computer: &Computer,
    env: &SlotEnv,
    now_iso: &str,
) -> std::io::Result<bool> {
    let had_profile = matches!(
        vm.get("machine_profile"),
        Some(JsValue::Object(_) | JsValue::Array(_))
    );
    let Some(patch) = remember_computer(vm, computer, env) else {
        return Ok(false);
    };
    let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
    let path = jspath::join(&[project_root, "vms", &format!("{id}.json")]);
    crate::vm_file::with_record_lock(&path, || {
        if !Path::new(&path).exists() {
            return Ok(true);
        }
        let text = fs::read_to_string(&path)?;
        let mut disk = match jsjson::parse(&text) {
            Ok(JsValue::Object(o)) => o,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "vm record is not a JSON object",
                ));
            }
        };
        patch.apply_to_disk(&mut disk, had_profile, now_iso);
        crate::vm_file::write_record_keep_exit(&path, &disk, Some(0o600))?;
        Ok(true)
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct RememberPatch {
    pub hostname: String,
    pub guest_machine_id: String,
    pub username: Option<String>,
    pub guest_ids: bool,
    pub machine_profile: Option<JsObject>,
    pub machine: Option<JsObject>,
}

impl RememberPatch {
    pub fn apply(&self, fp: &mut JsObject, profile_present: bool) {
        if profile_present {
            fp.set("computer_hostname", self.hostname.as_str());
        } else {
            fp.set("hostname", self.hostname.as_str());
        }
        fp.set("guest_machine_id", self.guest_machine_id.as_str());
        if let Some(u) = &self.username {
            fp.set("username", u.as_str());
        }
        if self.guest_ids {
            fp.set("guest_uid", 1000.0);
            fp.set("guest_gid", 1000.0);
        }
    }

    pub fn apply_to_disk(&self, disk: &mut JsObject, mem_has_profile: bool, now_iso: &str) {
        if let Some(mp) = &self.machine_profile {
            disk.set("machine_profile", mp.clone());
        }
        if let Some(m) = &self.machine {
            disk.set("machine", m.clone());
        }
        let disk_has_profile = mem_has_profile
            || matches!(
                disk.get("machine_profile"),
                Some(JsValue::Object(_) | JsValue::Array(_))
            );
        let mut fp = match disk.get("fingerprint") {
            Some(JsValue::Object(o)) => o.clone(),
            _ => JsObject::new(),
        };
        if let Some(mp) = &self.machine_profile {
            if mp
                .get("hardware")
                .is_some_and(|v| matches!(v, JsValue::Object(_)))
            {
                fp.remove("hardware");
            }
            fp = super::profile::project_profile_to_vm_fingerprint(
                &JsValue::Object(mp.clone()),
                Some(&JsValue::Object(fp)),
            );
        }
        self.apply(&mut fp, disk_has_profile);
        disk.set("fingerprint", fp);
        disk.set("updated_at", now_iso);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::machine_spec::SystemRandom;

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

    #[test]
    fn slot_computer_os_resolves_all_three_os_families() {
        let vm = |pairs: &[(&str, &str)]| {
            let mut o = JsObject::new().with(
                "machine_profile",
                JsObject::new().with("os_family", "darwin"),
            );
            for (k, v) in pairs {
                o.set(*k, *v);
            }
            JsValue::Object(o)
        };
        assert_eq!(slot_computer_os(&vm(&[]), None), "macos");
        assert_eq!(
            slot_computer_os(&vm(&[("computer_os", "auto")]), None),
            "macos"
        );
        assert_eq!(
            slot_computer_os(&vm(&[("computer_os", "darwin")]), None),
            "macos"
        );
        assert_eq!(
            slot_computer_os(
                &vm(&[("computer_os", "auto"), ("target_computer_os", "win32")]),
                None
            ),
            "windows"
        );
        assert_eq!(
            slot_computer_os(&vm(&[("target_computer_os", "linux")]), Some("macos")),
            "macos"
        );
        assert_eq!(
            slot_computer_os(
                &JsValue::Object(JsObject::new().with("target_computer_os", "bogus")),
                None
            ),
            "linux"
        );
    }

    #[test]
    fn legacy_slot_still_builds_a_debian_linux_computer() {
        let root = scratch("legacy");
        let tool = FakeTool::new(&[], false);
        let c = create(&root, JsObject::new().with("id", "vm-07"), &tool);
        let runs = tool.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(arg(&runs[0], "--os"), None);
        assert_eq!(arg(&runs[0], "--os-family"), Some("debian"));
        assert_eq!(c.target_guest_os, "");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn macos_record_builds_a_macos_computer_without_debian_family() {
        let root = scratch("docker-macos");
        let tool = FakeTool::new(&[], false);
        let vm = JsObject::new()
            .with("id", "vm-07")
            .with("computer_os", "auto")
            .with("target_computer_os", "macos")
            .with("seed_policy", JsObject::new().with("theme", "light"));
        let _c = create(&root, vm, &tool);
        let runs = tool.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(arg(&runs[0], "--os"), Some("macos"));
        assert_eq!(arg(&runs[0], "--os-family"), None);
        assert_eq!(arg(&runs[0], "--theme"), Some("light"));
        let dir = fingerprint_dir(&root, "vm-07");
        assert_eq!(mode(&jspath::join(&[&dir, "system/etc/hostname"])), 0o644);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn kvm_macos_record_passes_macos_os_and_host_vendor() {
        let root = scratch("kvm-macos");
        let tool = FakeTool::new(&["--arch"], false);
        let c = create(&root, kvm_vm(&[("target_computer_os", "macos")]), &tool);
        let runs = tool.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(arg(&runs[0], "--os"), Some("macos"));
        assert_eq!(arg(&runs[0], "--cpu-vendor"), Some("amd"));
        assert!(c.kvm);
        let _ = fs::remove_dir_all(&root);
    }

    fn ensure_profile(vm: &mut JsObject) -> JsObject {
        super::super::profile::ensure_vm_slot_machine_profile(
            vm,
            &JsValue::Object(JsObject::new()),
            &JsValue::Object(JsObject::new()),
            "pepper",
            &SlotEnv::empty(),
        )
        .profile
        .unwrap()
    }

    #[test]
    fn machine_profile_coerces_legacy_os_to_linux() {
        let root = scratch("profile");
        let tool = FakeTool::new(&[], false);
        let env = SlotEnv::empty();
        let ce = ComputerEnv {
            tool: &tool,
            random: &SystemRandom,
            env: &env,
            cpuinfo_path: "/nonexistent/cpuinfo",
        };
        let vm = JsObject::new()
            .with("id", "vm-07")
            .with("computer_os", "macos")
            .with("target_computer_os", "macos")
            .with("machine_profile_opt_in", true);
        let (pack, _, _) = assign_computer_fingerprint(
            &root,
            &JsValue::Object(vm.clone()),
            &TakenKeys::default(),
            "2026-12-18T00:00:00.000Z",
            None,
            false,
            &ce,
        )
        .unwrap();
        let mut vm = vm.with(
            "fingerprint",
            crate::lifecycle::remove::apply_generated_fingerprint(&JsObject::new(), &pack),
        );
        let p = ensure_profile(&mut vm);
        let s = |o: &JsObject, k: &str| o.get(k).and_then(JsValue::as_str).map(str::to_owned);
        assert_eq!(s(&p, "os_family").as_deref(), Some("darwin"));
        assert_eq!(s(&vm, "computer_os").as_deref(), Some("macos"));
        assert_eq!(s(&vm, "target_computer_os").as_deref(), Some("macos"));
        let user = s(&p, "username").unwrap();
        assert_eq!(s(&p, "machine_home"), Some(format!("/Users/{user}")));

        // Post-login account update must NOT swap the machine's OS/hostname/username/home!
        let before_host = s(&p, "hostname");
        let after_login = super::super::profile::ensure_vm_slot_machine_profile(
            &mut vm,
            &JsValue::Object(JsObject::new().with("accountUuid", "acct-post-login-999")),
            &JsValue::Object(JsObject::new()),
            "pepper",
            &SlotEnv::empty(),
        )
        .profile
        .unwrap();
        assert_eq!(s(&after_login, "os_family").as_deref(), Some("darwin"));
        assert_eq!(s(&after_login, "hostname"), before_host);
        assert_eq!(s(&after_login, "username").as_deref(), Some(user.as_str()));
        assert_eq!(
            s(&after_login, "machine_home"),
            Some(format!("/Users/{user}"))
        );
        assert_eq!(after_login.get("ephemeral"), Some(&JsValue::Bool(false)));

        let rotated = super::super::rotated_machine_profile(
            &vm,
            "gen-1-abc",
            &JsValue::from("UTC"),
            None,
            "pepper",
            &SlotEnv::empty(),
        );
        assert_eq!(s(&rotated, "os_family").as_deref(), Some("darwin"));
        let _ = fs::remove_dir_all(&root);
    }

    fn first_kernel_json(vm: &JsObject) -> JsObject {
        let env = SlotEnv::default();
        let ctx = crate::kernel_config::KernelCtx {
            project_root: "/nonexistent-vm2-first-boot",
            env: &env,
            routing_file: None,
            model_policy_models: None,
            process_arch: "x64",
            dev_kvm: false,
            vhost_vsock_usable: false,
            crag_claude_version: "",
            host: crate::kernel_config::HostShape::default(),
            privilege: crate::runfiles::Privilege {
                root: false,
                gid: 0,
            },
        };
        let opts = crate::kernel_config::KernelOpts {
            routing: Some(JsValue::Object(JsObject::new())),
            ..Default::default()
        };
        let v = JsValue::Object(vm.clone());
        crate::kernel_config::plan_kernel_config(&ctx, &v, &v, &JsObject::new(), "tok", &opts)
            .config
    }

    #[tokio::test]
    async fn new_slot_first_kernel_json_carries_the_linux_profile() {
        use crate::lifecycle::create::{BodyFactory, Caller, CreateDefaults, RecordFactory};
        use crate::util::FixedClock;
        use std::sync::Arc;

        struct NoHost;
        impl crate::lifecycle::create::CreateEnv for NoHost {
            fn probe_kvm<'a>(&'a self) -> crate::lifecycle::BoxFut<'a, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
            fn local_crag_supported(&self) -> bool {
                false
            }
            fn preflight_kernels(&self, _vm: &JsObject) -> Result<(), String> {
                Ok(())
            }
            fn computer_pack(
                &self,
                _probe: &JsObject,
                _live: &[JsObject],
            ) -> Result<JsObject, (String, String)> {
                unreachable!("the identity half builds the computer")
            }
            fn ensure_slot(&self, _: &str, _: Option<&str>, _: &str) -> Option<(String, f64)> {
                None
            }
            fn picked_proxy_state(&self, _: &str, _: Option<&str>, _: &str) -> Option<bool> {
                Some(true)
            }
            fn random(&self) -> &dyn MachineRandom {
                &SystemRandom
            }
        }

        let root = scratch("first-boot");
        let identity = Arc::new(super::super::source::SlotIdentity::new(
            root.clone(),
            Arc::new(FakeTool::new(&[], false)),
            Arc::new(SystemRandom),
            SlotEnv::empty().with("KIN_KVM_HOST_CPU_VENDOR", "amd"),
            Arc::new(super::super::source::FixedPepper("pepper".into())),
            Arc::new(FixedClock(1_700_000_000_000)),
        ));
        let env = super::super::source::IdentityCreateEnv {
            identity,
            host: Arc::new(NoHost),
        };
        let s = |o: &JsObject, k: &str| o.get(k).and_then(JsValue::as_str).map(str::to_owned);
        let telemetry_platform = |c: &JsObject| {
            c.get("telemetry")
                .and_then(|t| t.get("identity"))
                .and_then(|i| i.get("platform_raw"))
                .and_then(JsValue::as_str)
                .map(str::to_owned)
        };
        let mut idx = 0;
        let mut try_build = |body: JsObject| {
            idx += 1;
            let id = format!("vm-a-{idx:02}");
            let f = BodyFactory {
                body,
                routing: JsValue::Object(JsObject::new()),
                caller: Caller {
                    role: "admin".into(),
                    ..Default::default()
                },
                env: &env,
                now_ms: 1_700_000_000_000,
                defaults: CreateDefaults::default(),
            };
            async move { f.build(&id, idx as u64, &[]).await }
        };

        for (body_os, want_os, want_family) in [
            (None, "linux", "linux"),
            (Some("linux"), "linux", "linux"),
            (Some("macos"), "macos", "darwin"),
            (Some("windows"), "windows", "win32"),
        ] {
            let mut body = JsObject::new().with("runtime_type", "docker");
            if let Some(os) = body_os {
                body.set("computer_os", os);
            }
            let rec = try_build(body).await.unwrap().record;
            let mp = rec
                .get("machine_profile")
                .and_then(JsValue::as_object)
                .unwrap_or_else(|| panic!("{body_os:?}: create left no machine_profile"));
            assert_eq!(
                s(mp, "os_family").as_deref(),
                Some(want_family),
                "{body_os:?}"
            );
            assert_eq!(s(&rec, "computer_os").as_deref(), Some(want_os));
            assert_eq!(s(&rec, "target_computer_os").as_deref(), Some(want_os));
            assert_eq!(s(&rec, "machine_profile_mode").as_deref(), Some("3os"));
            assert_eq!(
                rec.get("machine_profile_opt_in"),
                Some(&JsValue::Bool(true))
            );
            assert!(
                !super::super::profile::is_legacy_slot_without_machine_profile(&JsValue::Object(
                    rec.clone()
                ))
            );
            let cfg = first_kernel_json(&rec);
            let kmp = cfg
                .get("machine_profile")
                .unwrap_or_else(|| panic!("{body_os:?}: first kernel.json has no profile"));
            assert_eq!(
                kmp.get("os_family").and_then(JsValue::as_str),
                Some(want_family)
            );
            assert_eq!(telemetry_platform(&cfg).as_deref(), Some(want_family));
        }

        for rejected_os in ["solaris", "beos"] {
            let err = try_build(
                JsObject::new()
                    .with("runtime_type", "docker")
                    .with("computer_os", rejected_os),
            )
            .await
            .unwrap_err();
            assert_eq!(
                (err.status, err.code.as_str()),
                (400, "invalid_computer_os"),
                "{rejected_os}"
            );
        }

        let mut legacy = JsObject::new()
            .with("id", "vm-a-99")
            .with("machine_profile_mode", "linux")
            .with(
                "fingerprint",
                JsObject::new()
                    .with("hostname", "pc-a1")
                    .with("device_id", "d".repeat(64)),
            );
        assert!(
            super::super::profile::is_legacy_slot_without_machine_profile(&JsValue::Object(
                legacy.clone()
            ))
        );
        assert!(
            super::super::profile::ensure_new_slot_machine_profile(
                &mut legacy,
                "pepper",
                &SlotEnv::empty()
            )
            .is_none()
        );
        let ensured = super::super::profile::ensure_vm_slot_machine_profile(
            &mut legacy,
            &JsValue::Object(JsObject::new()),
            &JsValue::Object(JsObject::new()),
            "pepper",
            &SlotEnv::empty(),
        );
        assert!(ensured.legacy_preserved);
        assert!(legacy.get("machine_profile").is_none());
        assert!(first_kernel_json(&legacy).get("machine_profile").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    const CUSTOM_FLAGS: &[&str] = &[
        "--spec-file",
        "--macos-corpus",
        "--pc-corpus",
        "--corpus-mode",
    ];

    fn pinned_vm(root: &str, source: &str, os: &str) -> JsObject {
        use super::super::custom_spec::{ComputerSource, ComputerSpecStore, computer_specs_root};
        let store = ComputerSpecStore::new(computer_specs_root(root, &SlotEnv::empty()));
        let src = ComputerSource::parse(source).unwrap();
        let doc = if src == ComputerSource::CustomSpec {
            if os == "macos" {
                serde_json::json!({ "id": "cs_0123456789abcdef", "name": "Air", "os": "macos",
                    "hardware": { "model_identifier": "Mac14,2", "arch": "arm64" }, "preset": {} })
            } else {
                serde_json::json!({ "id": "cs_0123456789abcdef", "name": "OptiPlex", "os": os,
                    "hardware": { "manufacturer": "Dell Inc.", "product_name": "OptiPlex 7010",
                        "cpu_model": "Intel Core i5-13500", "ram_gb": 16 }, "preset": {} })
            }
        } else {
            serde_json::json!({ "id": "shared", "name": "共享真机数据库",
                "macos": { "entries": [{ "id": "ce_0123456789abcdef", "profile": { "model_identifier": "Mac14,2" } }] },
                "pc": { "entries": [{ "id": "ce_1123456789abcdef", "profile": { "system": { "Manufacturer": "Dell Inc." } } }] } })
        };
        let snap = store
            .pin_for_slot("vm-07", src, &doc, os, "2026-01-01T00:00:00.000Z")
            .unwrap();
        JsObject::new()
            .with("id", "vm-07")
            .with("computer_os", os)
            .with("target_computer_os", os)
            .with("computer_source", source)
            .with(
                "computer_spec_snapshot",
                crate::json_bridge::from_serde(&snap),
            )
    }

    fn try_create(
        root: &str,
        vm: JsObject,
        tool: &FakeTool,
    ) -> Result<(Computer, Vec<String>), ComputerError> {
        let env = SlotEnv::empty().with("KIN_KVM_HOST_CPU_VENDOR", "amd");
        let ce = ComputerEnv {
            tool,
            random: &SystemRandom,
            env: &env,
            cpuinfo_path: "/nonexistent/cpuinfo",
        };
        ensure_slot_computer(
            root,
            &JsValue::Object(vm),
            &SlotComputerOpts::default(),
            &ce,
        )
    }

    #[test]
    fn user_sources_pass_their_pinned_file_and_corpus_mode() {
        let cases = [
            ("custom_spec", "linux", "--spec-file", "spec.json", None),
            (
                "user_db",
                "linux",
                "--pc-corpus",
                "linux-corpus.json",
                Some("replace"),
            ),
            (
                "merged_prefer_user",
                "linux",
                "--pc-corpus",
                "linux-corpus.json",
                Some("merge_prefer_custom"),
            ),
            ("custom_spec", "macos", "--spec-file", "spec.json", None),
            (
                "user_db",
                "macos",
                "--macos-corpus",
                "macos-corpus.json",
                Some("replace"),
            ),
        ];
        for (source, os, flag, file, mode) in cases {
            let root = scratch("custom-argv");
            let tool = FakeTool::new(CUSTOM_FLAGS, false);
            let (_, argv) = try_create(&root, pinned_vm(&root, source, os), &tool).unwrap();
            let path = arg(&argv, flag)
                .unwrap_or_else(|| panic!("{source}/{os}: {flag} missing in {argv:?}"));
            assert!(
                path.ends_with(&format!("computer-specs/slots/vm-07/{file}")),
                "{path}"
            );
            assert_eq!(arg(&argv, "--corpus-mode"), mode, "{source}");
            assert_eq!(arg(&argv, "--os"), (os != "linux").then_some(os));
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn an_old_kin_computer_refuses_user_sources_instead_of_dropping_them() {
        for (source, os, missing) in [
            ("custom_spec", "linux", "--spec-file"),
            ("user_db", "linux", "--linux-corpus --corpus-mode"),
            (
                "merged_prefer_user",
                "linux",
                "--linux-corpus --corpus-mode",
            ),
        ] {
            let root = scratch("custom-old");
            let tool = FakeTool::new(&[], false);
            let e = try_create(&root, pinned_vm(&root, source, os), &tool).unwrap_err();
            assert_eq!(
                e.code.as_deref(),
                Some("kin_computer_custom_corpus_unsupported"),
                "{source}"
            );
            assert!(e.message.contains(missing), "{}", e.message);
            assert!(tool.runs().is_empty(), "the binary must not run");
            let partial = FakeTool::new(&["--pc-corpus"], false);
            if source != "custom_spec" {
                let e = try_create(&root, pinned_vm(&root, source, os), &partial).unwrap_err();
                assert_eq!(
                    e.code.as_deref(),
                    Some("kin_computer_custom_corpus_unsupported")
                );
            }
            let unknown = FakeTool {
                flags: None,
                runs: Mutex::new(Vec::new()),
            };
            let e = try_create(&root, pinned_vm(&root, source, os), &unknown).unwrap_err();
            assert_eq!(
                e.code.as_deref(),
                Some("kin_computer_custom_corpus_unsupported")
            );
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn builtin_slots_build_exactly_as_before_on_an_upgraded_binary() {
        let root = scratch("custom-builtin");
        let tool = FakeTool::new(CUSTOM_FLAGS, false);
        let old = FakeTool::new(&[], false);
        let vm = JsObject::new()
            .with("id", "vm-07")
            .with("target_computer_os", "linux");
        let (_, argv) = try_create(&root, vm.clone(), &tool).unwrap();
        let _ = fs::remove_dir_all(&root);
        let (_, argv_old) = try_create(&root, vm, &old).unwrap();
        for f in CUSTOM_FLAGS {
            assert!(!argv.contains(&f.to_string()), "{f} on a builtin slot");
        }
        assert_eq!(argv, argv_old);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_pinned_copy_never_falls_back_to_builtin() {
        let root = scratch("custom-missing");
        let tool = FakeTool::new(CUSTOM_FLAGS, false);
        let vm = pinned_vm(&root, "user_db", "linux");
        fs::write(
            format!("{root}/data/computer-specs/slots/vm-07/linux-corpus.json"),
            "{}",
        )
        .unwrap();
        let e = try_create(&root, vm.clone(), &tool).unwrap_err();
        assert_eq!(e.code.as_deref(), Some("computer_spec_snapshot_missing"));
        assert!(tool.runs().is_empty());
        let built = FakeTool::new(&[], false);
        try_create(&root, JsObject::new().with("id", "vm-07"), &built).unwrap();
        let (c, argv) = try_create(&root, vm, &tool).unwrap();
        assert!(argv.is_empty() && !c.created);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_kvm_linux_user_spec_passes_spec_file_without_non_linux_os() {
        let root = scratch("custom-kvm-linux");
        let tool = FakeTool::new(CUSTOM_FLAGS, false);
        let mut vm = pinned_vm(&root, "custom_spec", "linux");
        vm.set("runtime", JsObject::new().with("type", "kvm"));
        let (c, argv) = try_create(&root, vm, &tool).unwrap();
        assert!(c.kvm);
        assert_eq!(arg(&argv, "--os"), None);
        assert!(arg(&argv, "--spec-file").is_some());
        let _ = fs::remove_dir_all(&root);
    }

    use std::sync::Arc;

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

    #[tokio::test]
    async fn a_failed_create_leaves_no_computer_and_a_retry_builds_its_own() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        let root = scratch("create-rollback");
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let spec = |name: &str, cpu: &str, model: &str| {
            serde_json::json!({ "name": name, "os": "linux", "hardware": {
                "manufacturer": "Dell Inc.", "product_name": model,
                "cpu_model": cpu, "ram_gb": 16 } })
        };
        let (a, _) = store
            .create_spec(
                Some("u"),
                &spec("A", "Intel Core i5-13500", "OptiPlex 7010"),
                now,
            )
            .unwrap();
        let (b, _) = store
            .create_spec(
                Some("u"),
                &spec("B", "Intel Core i7-13700", "Precision 3660"),
                now,
            )
            .unwrap();
        let body = |id: &serde_json::Value| {
            JsObject::new()
                .with("runtime_type", "docker")
                .with("computer_source", "custom_spec")
                .with("computer_spec_id", id.as_str().unwrap())
        };
        let fp = fingerprint_dir(&root, "vm-a-07");
        let slot = jspath::join(&[&root, "vms", "vm-a-07"]);

        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let env = create_env(&root, tool.clone(), false);
        let e = build_slot(&env, body(&a["id"])).await.unwrap_err();
        assert_eq!((e.status, e.code.as_str()), (409, "kernel_package_missing"));
        assert!(
            tool.runs().is_empty(),
            "kin-computer ran before the kernel check"
        );
        assert!(!Path::new(&slot).exists(), "{slot} left behind");

        let env = create_env(&root, tool.clone(), true);
        let live = JsObject::new()
            .with("id", "vm-x")
            .with("fingerprint", JsObject::new().with("hostname", "pc-a1"));
        let f = crate::lifecycle::create::BodyFactory {
            body: body(&a["id"]),
            routing: JsValue::Object(JsObject::new()),
            caller: crate::lifecycle::create::Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: crate::lifecycle::create::CreateDefaults::default(),
        };
        let e = crate::lifecycle::create::RecordFactory::build(&f, "vm-a-07", 7, &[live])
            .await
            .unwrap_err();
        assert_eq!(e.status, 400, "{e:?}");
        assert_eq!(tool.runs().len(), 1);
        assert!(
            !Path::new(&slot).exists(),
            "orphan {slot} left by a failed create"
        );

        let builtin = FakeTool::new(&[], false);
        create(&root, JsObject::new().with("id", "vm-a-07"), &builtin);
        assert!(container_computer(&fp).is_some());
        let old = Arc::new(FakeTool::new(&[], false));
        let e = build_slot(&create_env(&root, old.clone(), true), body(&b["id"]))
            .await
            .unwrap_err();
        assert_eq!(e.code, "kin_computer_custom_corpus_unsupported");
        assert!(old.runs().is_empty());
        let new = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let built = build_slot(&create_env(&root, new.clone(), true), body(&b["id"]))
            .await
            .unwrap();
        let runs = new.runs();
        assert_eq!(runs.len(), 1, "the orphan was reused instead of rebuilt");
        let spec_file = arg(&runs[0], "--spec-file").unwrap();
        let pinned: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(spec_file).unwrap()).unwrap();
        assert_eq!(
            pinned["system"]["Product Name"], "Precision 3660",
            "built from spec B"
        );
        assert_eq!(
            built
                .record
                .get("computer_spec_id")
                .and_then(JsValue::as_str),
            b["id"].as_str()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_failed_machine_id_write_rolls_the_create_back() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        use crate::lifecycle::create::{
            BodyFactory, BuiltRecord, Caller, CreateDefaults, CreateSpec, RecordFactory,
        };
        struct FailingMid<'a>(BodyFactory<'a>);
        impl RecordFactory for FailingMid<'_> {
            fn build<'a>(
                &'a self,
                id: &'a str,
                index: u64,
                live: &'a [JsObject],
            ) -> crate::lifecycle::BoxFut<'a, Result<BuiltRecord, crate::lifecycle::StepError>>
            {
                self.0.build(id, index, live)
            }
            fn discard(&self, id: &str, built: &BuiltRecord) {
                self.0.discard(id, built)
            }
            fn write_machine_id(&self, _path: &str, _mid: &str) -> std::io::Result<()> {
                Err(std::io::Error::other("disk full"))
            }
        }
        let root = scratch("mid-rollback");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let (a, _) = store
            .create_spec(
                Some("u"),
                &mac_spec_doc("A", "Mac14,2", "Apple M2"),
                "2026-01-01T00:00:00.000Z",
            )
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let (lc, _) = real_lifecycle(&root, tool.clone());
        let env = create_env(&root, tool.clone(), true);
        let id = "vm-m1";
        let factory = |env| BodyFactory {
            body: spec_body(&a["id"]).with("id", id).with("start", false),
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let spec = || CreateSpec {
            requested_id: Some(id.to_string()),
            ..Default::default()
        };
        let e = lc
            .create(spec(), &FailingMid(factory(&env)))
            .await
            .unwrap_err();
        assert_eq!(e.code, "machine_id_write_failed");
        assert!(lc.deps.store.read(id).unwrap().is_none(), "record left");
        assert!(
            !Path::new(&format!("{root}/vms/{id}")).exists(),
            "slot dir left"
        );
        assert!(!Path::new(&pinned(&root, id)).exists(), "pinned copy left");
        lc.create(spec(), &factory(&env)).await.unwrap();
        assert!(Path::new(&pinned(&root, id)).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn every_bin_entry_carries_its_pinned_copy() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        use crate::lifecycle::{ResetMode, SlotCmd};
        use sha2::Digest as _;
        let root = scratch("bin-self");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let (a, _) = store
            .create_spec(
                Some("u"),
                &mac_spec_doc("A", "Mac14,2", "Apple M2"),
                "2026-01-01T00:00:00.000Z",
            )
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let (lc, _) = real_lifecycle(&root, tool.clone());
        let env = create_env(&root, tool.clone(), true);
        let id = "vm-b1";
        let cmd = |lc: Arc<crate::lifecycle::SlotLifecycle>, c: SlotCmd| async move {
            lc.execute(id, c).await.unwrap()
        };
        let delete = || SlotCmd::Delete {
            force: false,
            actor: "admin".into(),
        };
        let entry_of = |d: &crate::lifecycle::Done| {
            d.extra
                .get("trash_entry")
                .and_then(JsValue::as_str)
                .unwrap()
                .to_string()
        };
        let digest = |p: &str| hex::encode(sha2::Sha256::digest(fs::read(p).unwrap()));

        let vm = create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        let sha = vm
            .get("computer_spec_snapshot")
            .and_then(|s| s.get("sha256"))
            .and_then(JsValue::as_str)
            .unwrap()
            .to_string();
        let entry = entry_of(&cmd(lc.clone(), delete()).await);
        fs::remove_dir_all(format!("{root}/vms/.slot-trash/{entry}/computer-spec")).unwrap();
        assert!(lc.deps.trash.restore(&entry).is_err());
        assert!(
            lc.deps.store.read(id).unwrap().is_none(),
            "restored without its copy"
        );
        assert!(
            Path::new(&format!("{root}/vms/.slot-trash/{entry}")).exists(),
            "the entry was dropped"
        );
        lc.deps.trash.purge(&entry).unwrap();

        create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        let sha2 = lc
            .deps
            .store
            .read(id)
            .unwrap()
            .unwrap()
            .get("computer_spec_snapshot")
            .and_then(|s| s.get("sha256"))
            .and_then(JsValue::as_str)
            .unwrap()
            .to_string();
        assert_eq!(sha2, sha);
        cmd(
            lc.clone(),
            SlotCmd::Reset {
                mode: ResetMode::Traits,
                actor: "admin".into(),
            },
        )
        .await;
        let reset_entry = lc
            .deps
            .trash
            .list()
            .unwrap()
            .into_iter()
            .find(|(_, m)| m.as_ref().is_some_and(|m| m.reason == "reset"))
            .map(|(n, _)| n)
            .expect("a reset entry");
        assert!(
            Path::new(&format!(
                "{root}/vms/.slot-trash/{reset_entry}/computer-spec/spec.json"
            ))
            .exists(),
            "the reset entry has no copy of its pin"
        );
        assert!(
            Path::new(&pinned(&root, id)).exists(),
            "reset moved the live pin"
        );
        let live_entry = entry_of(&cmd(lc.clone(), delete()).await);
        lc.deps.trash.purge(&live_entry).unwrap();
        assert!(!Path::new(&pinned(&root, id)).exists());
        lc.deps.trash.restore(&reset_entry).unwrap();
        assert_eq!(digest(&pinned(&root, id)), sha);
        let restored = lc.deps.store.read(id).unwrap().unwrap();
        assert!(
            super::super::custom_spec::slot_computer_input(
                &root,
                &SlotEnv::empty(),
                &JsValue::Object(restored)
            )
            .unwrap()
            .is_some()
        );
        let _ = fs::remove_dir_all(&root);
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

    #[tokio::test]
    async fn r3_a_create_refused_by_the_slot_queue_leaves_nothing_behind() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        let root = scratch("r3-create-busy");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let (a, _) = store
            .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let mirror = Arc::new(RecordingMirror::default());
        let (lc, _) = real_lifecycle_mirrored(&root, tool.clone(), mirror.clone());
        let host = Arc::new(ToggleHost::new(true));
        let env = create_env_on(&root, tool.clone(), host.clone());
        let id = "vm-busy";

        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let exec = lc.exec.clone();
        let holder = tokio::spawn(async move {
            exec.run_exclusive(id, move || async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
            })
            .await
        });
        started_rx.await.unwrap();

        let e = create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap_err();
        assert_eq!(e.code, "slot_job_failed", "{e:?}");
        assert!(
            !Path::new(&format!("{root}/vms/{id}.json")).exists(),
            "record left behind"
        );
        assert!(
            !mirror.0.lock().unwrap().contains(id),
            "PG mirror row left behind"
        );
        assert!(
            !Path::new(&format!("{root}/vms/{id}")).exists(),
            "slot directory left behind"
        );
        assert!(
            !Path::new(&format!("{root}/data/computer-specs/slots/{id}")).exists(),
            "pinned copy left behind"
        );
        assert!(
            host.ensured.lock().unwrap().is_empty(),
            "slot registry row written by a refused create"
        );
        assert!(tool.runs().is_empty(), "computer built by a refused create");

        release_tx.send(()).unwrap();
        holder.await.unwrap().unwrap();
        let vm = create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        assert_eq!(vm.get("id").and_then(JsValue::as_str), Some(id));
        assert!(Path::new(&pinned(&root, id)).exists());
        assert!(mirror.0.lock().unwrap().contains(id));
        assert_eq!(*host.ensured.lock().unwrap(), vec![id.to_string()]);
        assert!(host.released.lock().unwrap().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    struct ParkingMirror {
        rows: Mutex<BTreeSet<String>>,
        park: std::sync::atomic::AtomicBool,
        parked: tokio::sync::Notify,
    }
    impl crate::lifecycle::VmPgMirror for ParkingMirror {
        fn upsert<'a>(
            &'a self,
            vm: &'a JsObject,
        ) -> crate::lifecycle::BoxFut<'a, Result<(), String>> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            self.rows.lock().unwrap().insert(id);
            let park = self.park.swap(false, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if park {
                    self.parked.notify_one();
                    std::future::pending::<()>().await;
                }
                Ok(())
            })
        }
        fn delete<'a>(
            &'a self,
            vm_id: &'a str,
        ) -> crate::lifecycle::BoxFut<'a, Result<(), String>> {
            self.rows.lock().unwrap().remove(vm_id);
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn r4_a_create_cancelled_inside_its_write_leaves_nothing_behind() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        let root = scratch("r4-create-cancel");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let (a, _) = store
            .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let mirror = Arc::new(ParkingMirror {
            rows: Mutex::new(BTreeSet::new()),
            park: std::sync::atomic::AtomicBool::new(true),
            parked: tokio::sync::Notify::new(),
        });
        let (lc, _) = real_lifecycle_mirrored(&root, tool.clone(), mirror.clone());
        let host = Arc::new(ToggleHost::new(true));
        let env = create_env_on(&root, tool.clone(), host.clone());
        let id = "vm-cancel";

        {
            let fut = create_slot(&lc, &env, id, spec_body(&a["id"]));
            tokio::pin!(fut);
            tokio::select! {
                r = &mut fut => panic!("the create finished: {r:?}"),
                () = mirror.parked.notified() => {}
            }
            assert!(Path::new(&format!("{root}/vms/{id}.json")).exists());
            assert!(Path::new(&pinned(&root, id)).exists());
            assert!(Path::new(&format!("{root}/vms/{id}")).exists());
            assert_eq!(*host.ensured.lock().unwrap(), vec![id.to_string()]);
        } // ← the create future is dropped (the caller went away)
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(
            !Path::new(&format!("{root}/vms/{id}.json")).exists(),
            "record left behind"
        );
        assert!(
            !Path::new(&format!("{root}/data/computer-specs/slots/{id}")).exists(),
            "pinned copy left behind"
        );
        assert!(
            !Path::new(&format!("{root}/vms/{id}")).exists(),
            "slot directory left behind"
        );
        assert!(
            !mirror.rows.lock().unwrap().contains(id),
            "PG mirror row left behind"
        );
        assert_eq!(
            *host.released.lock().unwrap(),
            vec![(id.to_string(), "anthropic".to_string())],
            "the registry row was not given back"
        );

        let vm = create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        assert_eq!(vm.get("id").and_then(JsValue::as_str), Some(id));
        assert!(Path::new(&pinned(&root, id)).exists());
        assert!(mirror.rows.lock().unwrap().contains(id));
        assert_eq!(host.released.lock().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn r4_symlinks_in_a_bin_entry_are_never_restored() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        use crate::lifecycle::SlotCmd;
        use crate::trash::{SlotTrash, TrashError};
        let root = scratch("r4-bin-link");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let (a, _) = store
            .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let (lc, _) = real_lifecycle(&root, tool.clone());
        let env = create_env(&root, tool, true);
        let id = "vm-r4link";
        create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        let entry = lc
            .execute(
                id,
                SlotCmd::Delete {
                    force: false,
                    actor: "admin".into(),
                },
            )
            .await
            .unwrap()
            .extra
            .get("trash_entry")
            .and_then(JsValue::as_str)
            .unwrap()
            .to_string();
        let dir = format!("{root}/vms/.slot-trash/{entry}");
        let plain = SlotTrash::new(root.clone(), Arc::new(crate::util::SystemClock));
        let record = format!("{dir}/record.json");
        let real_record = format!("{root}/record.saved");
        fs::rename(&record, &real_record).unwrap();
        let is_link = |p: &str| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
        let check = |what: &str| {
            for trash in [lc.deps.trash.as_ref(), &plain] {
                let e = trash.restore(&entry).unwrap_err();
                assert!(
                    matches!(e, TrashError::Damaged(ref n) if *n == entry),
                    "{what}: {e:?}"
                );
                assert!(
                    !Path::new(&format!("{root}/vms/{id}.json")).exists(),
                    "{what}"
                );
                assert!(
                    fs::symlink_metadata(format!("{root}/vms/{id}")).is_err(),
                    "{what}"
                );
                assert!(!Path::new(&pinned(&root, id)).exists(), "{what}");
                assert!(Path::new(&dir).is_dir(), "{what}: entry removed");
            }
        };
        std::os::unix::fs::symlink(format!("{root}/nowhere.json"), &record).unwrap();
        check("dangling record.json");
        assert!(is_link(&record));
        assert!(Path::new(&format!("{dir}/slot")).is_dir());
        assert!(Path::new(&format!("{dir}/computer-spec/spec.json")).exists());
        fs::remove_file(&record).unwrap();
        std::os::unix::fs::symlink(&real_record, &record).unwrap();
        check("record.json symlink");
        assert!(is_link(&record));
        fs::remove_file(&record).unwrap();
        fs::create_dir(&record).unwrap();
        check("record.json directory");
        fs::remove_dir(&record).unwrap();
        fs::rename(&real_record, &record).unwrap();
        for sub in ["slot", "computer-spec"] {
            let p = format!("{dir}/{sub}");
            let saved = format!("{root}/{sub}.saved");
            fs::rename(&p, &saved).unwrap();
            std::os::unix::fs::symlink(&saved, &p).unwrap();
            check(sub);
            assert!(is_link(&p), "{sub}");
            fs::remove_file(&p).unwrap();
            fs::rename(&saved, &p).unwrap();
        }
        lc.deps.trash.restore(&entry).unwrap();
        assert!(Path::new(&format!("{root}/vms/{id}.json")).exists());
        assert!(Path::new(&pinned(&root, id)).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn r3_a_broken_record_in_the_bin_is_never_restored() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        use crate::lifecycle::SlotCmd;
        use crate::trash::{SlotTrash, TrashError};
        let root = scratch("r3-bin-record");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let (a, _) = store
            .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let (lc, _) = real_lifecycle(&root, tool.clone());
        let env = create_env(&root, tool, true);
        let id = "vm-r3bin";
        create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        let entry = lc
            .execute(
                id,
                SlotCmd::Delete {
                    force: false,
                    actor: "admin".into(),
                },
            )
            .await
            .unwrap()
            .extra
            .get("trash_entry")
            .and_then(JsValue::as_str)
            .unwrap()
            .to_string();
        let dir = format!("{root}/vms/.slot-trash/{entry}");
        let plain = SlotTrash::new(root.clone(), Arc::new(crate::util::SystemClock));
        for broken in ["{not json", "[1, 2]"] {
            fs::write(format!("{dir}/record.json"), broken).unwrap();
            for trash in [lc.deps.trash.as_ref(), &plain] {
                let e = trash.restore(&entry).unwrap_err();
                assert!(
                    matches!(e, TrashError::Damaged(ref n) if *n == entry),
                    "{e:?}"
                );
                assert!(!Path::new(&format!("{root}/vms/{id}.json")).exists());
                assert!(!Path::new(&format!("{root}/vms/{id}")).exists());
                assert_eq!(
                    fs::read_to_string(format!("{dir}/record.json")).unwrap(),
                    broken
                );
                assert!(Path::new(&format!("{dir}/slot")).is_dir());
                assert!(Path::new(&format!("{dir}/computer-spec/spec.json")).exists());
                assert!(!Path::new(&pinned(&root, id)).exists());
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn r3_a_rolled_back_reset_keeps_the_chat_file() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        use crate::lifecycle::{ResetMode, SlotCmd};
        use std::sync::atomic::Ordering;
        let root = scratch("r3-reset");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let (a, _) = store
            .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let (lc, rt) = real_lifecycle(&root, tool.clone());
        let env = create_env(&root, tool, true);
        let reset = |lc: Arc<crate::lifecycle::SlotLifecycle>, id: &'static str| async move {
            lc.execute(
                id,
                SlotCmd::Reset {
                    mode: ResetMode::Traits,
                    actor: "admin".into(),
                },
            )
            .await
        };
        let digest = |path: &str| {
            use sha2::Digest as _;
            hex::encode(sha2::Sha256::digest(fs::read(path).unwrap()))
        };

        let id = "vm-r3a";
        create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        let marker = format!("{root}/vms/{id}/cli-home/marker");
        write(&marker, "old tree", 0o600);
        let chat = format!("{root}/vms/{id}-chat.json");
        write(&chat, "[\"hello\"]", 0o600);
        let record = fs::read(format!("{root}/vms/{id}.json")).unwrap();
        let pin_sha = digest(&pinned(&root, id));
        rt.fail_start.store(true, Ordering::SeqCst);
        let e = reset(lc.clone(), id).await.unwrap_err();
        rt.fail_start.store(false, Ordering::SeqCst);
        assert_eq!(e.code, "runtime_start_failed", "{e:?}");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "old tree");
        assert_eq!(
            fs::read_to_string(&chat).ok().as_deref(),
            Some("[\"hello\"]"),
            "the chat file was lost by a reset that was rolled back"
        );
        let back = lc.deps.store.read(id).unwrap().unwrap();
        let old: JsObject = match crate::jscompat_local::json::parse(
            std::str::from_utf8(&record).unwrap(),
        )
        .unwrap()
        {
            JsValue::Object(o) => o,
            _ => unreachable!(),
        };
        assert_eq!(
            back.get("fingerprint"),
            old.get("fingerprint"),
            "old record not back"
        );
        assert_eq!(digest(&pinned(&root, id)), pin_sha);
        assert!(lc.deps.trash.list().unwrap().is_empty(), "bin entry kept");
        reset(lc.clone(), id).await.unwrap();
        assert!(!Path::new(&chat).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn r3_a_reset_whose_record_cannot_be_written_back_keeps_its_backup() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        use crate::lifecycle::{ResetMode, SlotCmd};
        use std::sync::atomic::Ordering;
        let now = "2026-01-01T00:00:00.000Z";
        let reset = |lc: Arc<crate::lifecycle::SlotLifecycle>, id: &'static str| async move {
            lc.execute(
                id,
                SlotCmd::Reset {
                    mode: ResetMode::Traits,
                    actor: "admin".into(),
                },
            )
            .await
        };
        let digest = |path: &str| {
            use sha2::Digest as _;
            hex::encode(sha2::Sha256::digest(fs::read(path).unwrap()))
        };
        let root = scratch("r3-reset-b");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let (a, _) = store
            .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let (lc, rt) = real_lifecycle(&root, tool.clone());
        let env = create_env(&root, tool, true);
        let id = "vm-r3b";
        create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        let record = fs::read(format!("{root}/vms/{id}.json")).unwrap();
        let pin_sha = digest(&pinned(&root, id));
        *rt.break_record_on_start.lock().unwrap() = Some(format!("{root}/vms/{id}.json"));
        rt.fail_start.store(true, Ordering::SeqCst);
        let e = reset(lc.clone(), id).await.unwrap_err();
        rt.fail_start.store(false, Ordering::SeqCst);
        *rt.break_record_on_start.lock().unwrap() = None;
        assert_eq!(e.code, "reset_rollback_failed", "{e:?}");
        let entries = lc.deps.trash.list().unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        let entry = format!("{root}/vms/.slot-trash/{}", entries[0].0);
        assert_eq!(
            fs::read(format!("{entry}/record.json")).ok(),
            Some(record),
            "the old record backup is gone"
        );
        assert_eq!(
            digest(&format!("{entry}/computer-spec/spec.json")),
            pin_sha,
            "the pinned copy backup is gone"
        );
        let _ = fs::remove_dir_all(&root);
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

    #[tokio::test]
    async fn reset_checks_the_pinned_copy_before_teardown_and_restores_on_failure() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        use crate::lifecycle::{ResetMode, SlotCmd};
        let root = scratch("reset-pre");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let (a, _) = store
            .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let (lc, rt) = real_lifecycle(&root, tool.clone());
        let env = create_env(&root, tool.clone(), true);
        let id = "vm-r1";
        let vm = create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        let hostname = vm
            .get("fingerprint")
            .and_then(|f| f.get("hostname"))
            .cloned();
        let fp = fingerprint_dir(&root, id);
        let marker = format!("{root}/vms/{id}/cli-home/marker");
        write(&marker, "old tree", 0o600);
        let reset = |lc: Arc<crate::lifecycle::SlotLifecycle>| async move {
            lc.execute(
                id,
                SlotCmd::Reset {
                    mode: ResetMode::Traits,
                    actor: "admin".into(),
                },
            )
            .await
        };
        let destroys = |rt: &crate::lifecycle::create::codex_lifecycle_tests::StubRuntime| {
            rt.ops
                .lock()
                .unwrap()
                .iter()
                .filter(|o| o.starts_with("destroy:"))
                .count()
        };

        let good = fs::read(pinned(&root, id)).unwrap();
        fs::write(pinned(&root, id), b"{}").unwrap();
        let e = reset(lc.clone()).await.unwrap_err();
        assert_eq!(
            (e.status, e.code.as_str()),
            (409, "computer_spec_snapshot_missing")
        );
        assert_eq!(destroys(&rt), 0, "destroyed before the check");
        assert!(fs::read_to_string(&marker).is_ok() && container_computer(&fp).is_some());
        assert!(lc.deps.trash.list().unwrap().is_empty());
        fs::write(pinned(&root, id), &good).unwrap();

        let (lc_old, rt_old) = real_lifecycle(&root, Arc::new(FakeTool::new(&[], false)));
        let e = reset(lc_old).await.unwrap_err();
        assert_eq!(
            (e.status, e.code.as_str()),
            (409, "kin_computer_custom_corpus_unsupported")
        );
        assert_eq!(destroys(&rt_old), 0);
        assert!(fs::read_to_string(&marker).is_ok() && container_computer(&fp).is_some());

        struct FailingTool(FakeTool);
        impl ComputerTool for FailingTool {
            fn bin(&self) -> String {
                self.0.bin()
            }
            fn exists(&self) -> bool {
                self.0.exists()
            }
            fn create_flags(&self) -> Option<BTreeSet<String>> {
                self.0.create_flags()
            }
            fn run(&self, _argv: &[String], _t: u64) -> Result<(), String> {
                Err("boom".into())
            }
        }
        let lc_f = {
            let deps = &lc.deps;
            let identity = Arc::new(super::super::source::SlotIdentity::new(
                root.clone(),
                Arc::new(FailingTool(FakeTool::new(CUSTOM_FLAGS, false))),
                Arc::new(SystemRandom),
                deps.env.clone(),
                Arc::new(super::super::source::FixedPepper("pepper".into())),
                Arc::new(crate::util::FixedClock(1_700_000_000_000)),
            ));
            crate::lifecycle::SlotLifecycle::new(crate::lifecycle::Deps {
                project_root: deps.project_root.clone(),
                store: deps.store.clone(),
                trash: deps.trash.clone(),
                runtime: deps.runtime.clone(),
                exit: deps.exit.clone(),
                mirror: deps.mirror.clone(),
                events: deps.events.clone(),
                scheduler: deps.scheduler.clone(),
                watchdog: deps.watchdog.clone(),
                credentials: deps.credentials.clone(),
                panel: deps.panel.clone(),
                identity,
                clock: deps.clock.clone(),
                env: deps.env.clone(),
                recover_settle_ms: 0,
                cluster: None,
            })
        };
        let e = reset(lc_f.clone()).await.unwrap_err();
        assert_eq!(e.code, "computer_create_failed", "{e:?}");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "old tree");
        assert!(
            container_computer(&fp).is_some(),
            "old computer not put back"
        );
        let rec = lc_f.deps.store.read(id).unwrap().unwrap();
        assert_eq!(
            rec.get("fingerprint")
                .and_then(|f| f.get("hostname"))
                .cloned(),
            hostname
        );
        assert!(
            lc_f.deps.trash.list().unwrap().is_empty(),
            "the reset entry was not dropped"
        );
        {
            let rec = lc.deps.store.read(id).unwrap().unwrap();
            let bad = b"{\"not\":\"a spec\"}".to_vec();
            fs::write(pinned(&root, id), &bad).unwrap();
            let mut forged = rec.clone();
            if let Some(JsValue::Object(snap)) = forged.get_mut("computer_spec_snapshot") {
                use sha2::Digest as _;
                snap.set("sha256", hex::encode(sha2::Sha256::digest(&bad)));
            }
            lc.deps.store.write(id, &forged).unwrap();
            let before = destroys(&rt);
            let e = reset(lc.clone()).await.unwrap_err();
            assert_eq!(
                (e.status, e.code.as_str()),
                (409, "computer_spec_snapshot_missing")
            );
            assert_eq!(destroys(&rt), before, "torn down for an invalid copy");
            assert_eq!(fs::read_to_string(&marker).unwrap(), "old tree");
            fs::write(pinned(&root, id), &good).unwrap();
            lc.deps.store.write(id, &rec).unwrap();
        }
        rt.fail_seed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let e = reset(lc.clone()).await.unwrap_err();
        assert_eq!(e.code, "seed_failed");
        rt.fail_seed
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(fs::read_to_string(&marker).unwrap(), "old tree");
        assert!(
            container_computer(&fp).is_some(),
            "old computer not put back"
        );
        let rec = lc.deps.store.read(id).unwrap().unwrap();
        assert_eq!(
            rec.get("fingerprint")
                .and_then(|f| f.get("hostname"))
                .cloned(),
            hostname,
            "the rewritten record was not put back"
        );
        assert!(lc.deps.trash.list().unwrap().is_empty());
        rt.fail_start
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let e = reset(lc.clone()).await.unwrap_err();
        rt.fail_start
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(e.code, "runtime_start_failed");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "old tree");
        assert!(
            container_computer(&fp).is_some(),
            "old computer not put back"
        );
        let rec = lc.deps.store.read(id).unwrap().unwrap();
        assert_eq!(
            rec.get("fingerprint")
                .and_then(|f| f.get("hostname"))
                .cloned(),
            hostname,
            "the old record was not put back after a failed boot"
        );
        assert!(lc.deps.trash.list().unwrap().is_empty());
        reset(lc.clone()).await.unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn pinned_copies_follow_the_slot_through_trash_restore_and_purge() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        use crate::lifecycle::SlotCmd;
        let root = scratch("trash-pin");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let (a, _) = store
            .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let (b, _) = store
            .create_spec(Some("u"), &mac_spec_doc("B", "Mac15,3", "Apple M3"), now)
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let (lc, _) = real_lifecycle(&root, tool.clone());
        let env = create_env(&root, tool.clone(), true);
        let id = "vm-t1";
        let delete = |lc: Arc<crate::lifecycle::SlotLifecycle>| async move {
            lc.execute(
                id,
                SlotCmd::Delete {
                    force: false,
                    actor: "admin".into(),
                },
            )
            .await
            .unwrap()
            .extra
            .get("trash_entry")
            .and_then(JsValue::as_str)
            .unwrap()
            .to_string()
        };
        let sha = |v: &JsObject| {
            v.get("computer_spec_snapshot")
                .and_then(|s| s.get("sha256"))
                .and_then(JsValue::as_str)
                .unwrap()
                .to_string()
        };
        let digest = |path: &str| hex::encode(sha2::Sha256::digest(fs::read(path).unwrap()));
        use sha2::Digest as _;

        let va = create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        let entry_a = delete(lc.clone()).await;
        assert!(!Path::new(&pinned(&root, id)).exists(), "pin left behind");
        let in_bin = format!("{root}/vms/.slot-trash/{entry_a}/computer-spec/spec.json");
        assert_eq!(digest(&in_bin), sha(&va));

        let vb = create_slot(&lc, &env, id, spec_body(&b["id"]))
            .await
            .unwrap();
        assert_ne!(sha(&va), sha(&vb));
        assert_eq!(digest(&pinned(&root, id)), sha(&vb));
        let entry_b = delete(lc.clone()).await;

        lc.deps.trash.restore(&entry_a).unwrap();
        assert_eq!(digest(&pinned(&root, id)), sha(&va));
        let in_bin_b = format!("{root}/vms/.slot-trash/{entry_b}/computer-spec/spec.json");
        assert_eq!(digest(&in_bin_b), sha(&vb));
        let restored = lc.deps.store.read(id).unwrap().unwrap();
        assert!(
            super::super::custom_spec::slot_computer_input(
                &root,
                &SlotEnv::empty(),
                &JsValue::Object(restored)
            )
            .is_ok()
        );

        let entry_a2 = delete(lc.clone()).await;
        fs::write(
            format!("{root}/vms/.slot-trash/{entry_a2}/computer-spec/spec.json"),
            b"{}",
        )
        .unwrap();
        assert!(lc.deps.trash.restore(&entry_a2).is_err());
        assert!(lc.deps.store.read(id).unwrap().is_none());
        assert!(!Path::new(&pinned(&root, id)).exists());

        lc.deps.trash.purge(&entry_a2).unwrap();
        lc.deps.trash.purge(&entry_b).unwrap();
        assert!(lc.deps.trash.list().unwrap().is_empty());
        let slots = format!("{root}/data/computer-specs/slots");
        assert!(
            fs::read_dir(&slots).map_or(true, |mut d| d.next().is_none()),
            "orphan pinned copies in {slots}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn spec_preset_beats_defaults_and_survives_reset() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        use crate::lifecycle::{ResetMode, SlotCmd};
        let root = scratch("preset");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let mut doc = mac_spec_doc("P", "Mac14,2", "Apple M2");
        doc["preset"] = serde_json::json!({
            "locale": "zh_CN.UTF-8", "timezone": "Asia/Tokyo", "theme": "light" });
        let (spec, _) = store.create_spec(Some("u"), &doc, now).unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let (lc, _) = real_lifecycle(&root, tool.clone());
        let env = create_env(&root, tool.clone(), true);
        let last = || tool.runs.lock().unwrap().last().unwrap().clone();
        let vm = create_slot(&lc, &env, "vm-p1", spec_body(&spec["id"]))
            .await
            .unwrap();
        let argv = last();
        assert_eq!(arg(&argv, "--locale"), Some("zh_CN.UTF-8"));
        assert_eq!(arg(&argv, "--tz"), Some("Asia/Tokyo"));
        assert_eq!(arg(&argv, "--theme"), Some("light"));
        assert_eq!(
            vm.get("locale").and_then(JsValue::as_str),
            Some("zh_CN.UTF-8")
        );
        assert_eq!(
            vm.get("timezone").and_then(JsValue::as_str),
            Some("Asia/Tokyo")
        );
        assert_eq!(
            vm.get("seed_policy")
                .and_then(|p| p.get("theme"))
                .and_then(JsValue::as_str),
            Some("light")
        );
        lc.execute(
            "vm-p1",
            SlotCmd::Reset {
                mode: ResetMode::Traits,
                actor: "admin".into(),
            },
        )
        .await
        .unwrap();
        let argv = last();
        assert_eq!(arg(&argv, "--locale"), Some("zh_CN.UTF-8"));
        assert_eq!(arg(&argv, "--tz"), Some("Asia/Tokyo"));
        assert_eq!(arg(&argv, "--theme"), Some("light"));
        let delete = |id: &'static str| {
            let lc = lc.clone();
            async move {
                lc.execute(
                    id,
                    SlotCmd::Delete {
                        force: false,
                        actor: "admin".into(),
                    },
                )
                .await
                .unwrap();
            }
        };
        delete("vm-p1").await;
        let body = spec_body(&spec["id"])
            .with("locale", "ja_JP.UTF-8")
            .with("timezone", "Europe/Berlin");
        let vm = create_slot(&lc, &env, "vm-p2", body).await.unwrap();
        let argv = last();
        assert_eq!(arg(&argv, "--locale"), Some("ja_JP.UTF-8"));
        assert_eq!(arg(&argv, "--tz"), Some("Europe/Berlin"));
        assert_eq!(
            vm.get("locale").and_then(JsValue::as_str),
            Some("ja_JP.UTF-8")
        );
        delete("vm-p2").await;
        let (plain, _) = store
            .create_spec(Some("u"), &mac_spec_doc("Q", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let routing =
            JsObject::new().with("vm", JsObject::new().with("default_locale", "ja_JP.UTF-8"));
        let vm = create_slot_with(&lc, &env, "vm-p4", spec_body(&plain["id"]), routing)
            .await
            .unwrap();
        assert_eq!(
            vm.get("locale").and_then(JsValue::as_str),
            Some("ja_JP.UTF-8")
        );
        assert_eq!(arg(&last(), "--locale"), Some("ja_JP.UTF-8"));
        delete("vm-p4").await;
        let vm = create_slot(
            &lc,
            &env,
            "vm-p3",
            JsObject::new().with("runtime_type", "docker"),
        )
        .await
        .unwrap();
        assert_eq!(
            vm.get("locale").and_then(JsValue::as_str),
            Some("en_US.UTF-8")
        );
        assert!(vm.get("timezone").is_some_and(JsValue::is_null));
        assert_eq!(
            vm.get("seed_policy")
                .and_then(|p| p.get("theme"))
                .and_then(JsValue::as_str),
            Some("dark")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gemini_unified_identity_preserves_windows_and_macos_os_without_debian_family() {
        struct OsAwareTool {
            runs: Mutex<Vec<Vec<String>>>,
        }
        impl ComputerTool for OsAwareTool {
            fn bin(&self) -> String {
                "/opt/kin/bin/kin-computer".into()
            }
            fn exists(&self) -> bool {
                true
            }
            fn create_flags(&self) -> Option<BTreeSet<String>> {
                Some(OLD_FLAGS.iter().map(|s| (*s).to_string()).collect())
            }
            fn run(&self, argv: &[String], _timeout_ms: u64) -> Result<(), String> {
                self.runs.lock().unwrap().push(argv.to_vec());
                let out = arg(argv, "--out").unwrap().to_string();
                let os = arg(argv, "--os").unwrap_or("linux");
                let p = |rel: &[&str]| {
                    let mut parts = vec![out.as_str()];
                    parts.extend_from_slice(rel);
                    jspath::join(&parts)
                };
                write(&p(&["system", "etc", "hostname"]), "pc-gem1\n", 0o644);
                write(
                    &p(&["system", "etc", "machine-id"]),
                    "0123456789abcdef0123456789abcdef\n",
                    0o644,
                );
                write(
                    &p(&["system", "hardware", "mac"]),
                    "aa:bb:cc:dd:ee:11\n",
                    0o644,
                );
                fs::create_dir_all(p(&["system", "dmi", "id"])).unwrap();
                let ident = match os {
                    "windows" => {
                        r#"{"hostname":"pc-gem1","machine_id":"0123456789abcdef0123456789abcdef","uuid":"12345678-1234-4234-8234-123456789abc","target_guest_os":"windows","os_release":{"name":"Microsoft Windows 11 Pro","version_id":"23H2","version_codename":"22631"}}"#
                    }
                    "macos" => {
                        r#"{"hostname":"pc-gem1","machine_id":"0123456789abcdef0123456789abcdef","uuid":"12345678-1234-4234-8234-123456789abc","target_guest_os":"macos","os_release":{"name":"macOS","version_id":"15.4","version_codename":"Sequoia"}}"#
                    }
                    _ => {
                        r#"{"hostname":"pc-gem1","machine_id":"0123456789abcdef0123456789abcdef","uuid":"12345678-1234-4234-8234-123456789abc","target_guest_os":"linux","os_release":{"name":"Debian GNU/Linux","version_id":"12","version_codename":"bookworm"}}"#
                    }
                };
                write(&p(&["identity.json"]), ident, 0o644);
                Ok(())
            }
        }

        let root = scratch("gemini-os-passthrough");
        let tool = OsAwareTool {
            runs: Mutex::new(Vec::new()),
        };
        let env = SlotEnv::empty();
        let ce = ComputerEnv {
            tool: &tool,
            random: &SystemRandom,
            env: &env,
            cpuinfo_path: "/nonexistent/cpuinfo",
        };

        let win_dir = jspath::join(&[&root, "computers", "gemini-win"]);
        let win_res = super::super::native::create_unified_computer_identity(
            &super::super::native::CreateIdentityArgs {
                env_id: "gemini-win".into(),
                out_dir: win_dir.clone(),
                ..Default::default()
            },
            &ce,
            "2026-12-26T00:00:00.000Z",
        )
        .unwrap();
        let runs = tool.runs.lock().unwrap().clone();
        assert_eq!(runs.len(), 1);
        assert_eq!(arg(&runs[0], "--os"), Some("windows"));
        assert_eq!(arg(&runs[0], "--os-family"), None);
        assert_eq!(
            fs::read_to_string(jspath::join(&[&win_dir, "system/etc/kin-computer"])).unwrap(),
            "source=windows-pc\n"
        );
        let profile = win_res.get("profile").unwrap();
        assert_eq!(
            profile.get("platform").and_then(JsValue::as_str),
            Some("windows")
        );
        let device = profile.get("device").unwrap();
        assert_eq!(
            device.get("os_name").and_then(JsValue::as_str),
            Some("Microsoft Windows 11 Pro")
        );
        assert_eq!(
            device.get("os_version").and_then(JsValue::as_str),
            Some("23H2")
        );
        assert_eq!(
            device.get("os_build").and_then(JsValue::as_str),
            Some("22631")
        );

        let mac_dir = jspath::join(&[&root, "computers", "gemini-mac"]);
        let _ = super::super::native::create_unified_computer_identity(
            &super::super::native::CreateIdentityArgs {
                env_id: "gemini-mac".into(),
                out_dir: mac_dir.clone(),
                platform: Some(JsValue::from("macos")),
                ..Default::default()
            },
            &ce,
            "2026-12-26T00:00:00.000Z",
        )
        .unwrap();
        let runs = tool.runs.lock().unwrap().clone();
        assert_eq!(runs.len(), 2);
        assert_eq!(arg(&runs[1], "--os"), Some("macos"));
        assert_eq!(arg(&runs[1], "--os-family"), None);
        assert_eq!(
            fs::read_to_string(jspath::join(&[&mac_dir, "system/etc/kin-computer"])).unwrap(),
            "source=macos-pc\n"
        );

        let slot_vm = JsValue::Object(
            JsObject::new()
                .with("id", "vm-99")
                .with("computer_os", "windows")
                .with("target_computer_os", "macos"),
        );
        let (slot_c, slot_argv) = ensure_slot_computer(
            &root,
            &slot_vm,
            &SlotComputerOpts {
                os: Some("macos".into()),
                ..Default::default()
            },
            &ce,
        )
        .unwrap();
        assert_eq!(arg(&slot_argv, "--os"), Some("macos"));
        assert_eq!(arg(&slot_argv, "--os-family"), None);
        assert_eq!(slot_c.target_guest_os, "macos");
        assert_eq!(
            fs::read_to_string(jspath::join(&[&slot_c.dir, "system/etc/kin-computer"])).unwrap(),
            "source=macos-pc\n"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn identity_alignment_detects_os_mismatch_and_text_chassis_type() {
        let root = scratch("align-check");
        let dmi = Path::new(&root).join("dmi/id");
        fs::create_dir_all(&dmi).unwrap();
        fs::write(dmi.join("chassis_type"), "3\n").unwrap();
        let vm = JsObject::new()
            .with("id", "vm-align")
            .with("target_computer_os", "linux")
            .with(
                "machine_profile",
                JsObject::new()
                    .with("os_family", "linux")
                    .with("username", "alice")
                    .with("hostname", "pc-01"),
            );
        let mut comp = Computer {
            dir: root.clone(),
            target_guest_os: "linux".into(),
            username: "alice".into(),
            hostname: "pc-01".into(),
            slot_machine_profile: Some(
                JsObject::new()
                    .with("os_family", "linux")
                    .with("username", "alice"),
            ),
            ..Computer::default()
        };
        assert!(is_computer_identity_aligned(&vm, &comp));

        // Text chassis_type (pre-fix bug) flags slot for auto-rebuild.
        fs::write(dmi.join("chassis_type"), "Desktop\n").unwrap();
        assert!(!is_computer_identity_aligned(&vm, &comp));
        fs::write(dmi.join("chassis_type"), "3\n").unwrap();
        assert!(is_computer_identity_aligned(&vm, &comp));

        // Split-brain username flags slot for auto-rebuild.
        comp.username = "bob".into();
        assert!(!is_computer_identity_aligned(&vm, &comp));
        comp.username = "alice".into();

        // Split-brain hostname flags slot for auto-rebuild.
        comp.hostname = "other-host".into();
        assert!(!is_computer_identity_aligned(&vm, &comp));
        comp.hostname = "pc-01".into();

        // Missing slot-machine-profile.json (pre-SSOT legacy slot) flags slot for auto-rebuild.
        let saved_smp = comp.slot_machine_profile.take();
        assert!(!is_computer_identity_aligned(&vm, &comp));
        comp.slot_machine_profile = saved_smp;
        assert!(is_computer_identity_aligned(&vm, &comp));

        // Loose 0644 product_uuid permissions flag slot for auto-rebuild.
        let uuid_path = dmi.join("product_uuid");
        fs::write(&uuid_path, "11111111-2222-4333-8444-555555555555\n").unwrap();
        fs::set_permissions(&uuid_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_computer_identity_aligned(&vm, &comp));
        fs::set_permissions(&uuid_path, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(is_computer_identity_aligned(&vm, &comp));

        // OS mismatch flags slot for auto-rebuild.
        comp.target_guest_os = "macos".into();
        assert!(!is_computer_identity_aligned(&vm, &comp));

        // Real macOS kin-computer outputs lowercase short hostname in system/etc/hostname while
        // slot-machine-profile.json carries Mixed-Case `.local` hostname + `display_hostname`.
        let mac_fp = Path::new(&root).join("vms/vm-mac-align/kvm/fingerprint");
        fs::create_dir_all(mac_fp.join("system/dmi/id")).unwrap();
        fs::write(mac_fp.join("macos_persona.json"), "{}\n").unwrap();
        let mac_smp = JsObject::new()
            .with("os_family", "darwin")
            .with("arch", "arm64")
            .with("username", "sophiaking")
            .with("hostname", "Sophia-Kings-MacBook-Pro.local")
            .with("display_hostname", "sophia-kings-macbook-pro")
            .with("machine_home", "/Users/sophiaking");
        let mac_vm = JsObject::new()
            .with("id", "vm-mac-align")
            .with("computer_os", "macos")
            .with("target_computer_os", "macos")
            .with("computer_arch", "arm64")
            .with("machine_profile", mac_smp.clone());
        let mut mac_comp = Computer {
            dir: mac_fp.to_string_lossy().into_owned(),
            target_guest_os: "macos".into(),
            username: "sophiaking".into(),
            hostname: "sophia-kings-macbook-pro".into(),
            slot_machine_profile: Some(mac_smp),
            ..Computer::default()
        };
        assert!(
            is_computer_identity_aligned(&mac_vm, &mac_comp),
            "aligned macOS slot with .local profile hostname must NOT trigger rebuild loop"
        );
        mac_comp.hostname = "unrelated-mac".into();
        assert!(!is_computer_identity_aligned(&mac_vm, &mac_comp));

        // normalize_untrusted_fingerprint_modes must strip exec bits while preserving 0400 DMI secrets.
        let untrusted = Path::new(&root).join("untrusted-fp");
        fs::create_dir_all(untrusted.join("system/dmi/id")).unwrap();
        fs::create_dir_all(untrusted.join("persona/usr/local/bin")).unwrap();
        let secret_uuid = untrusted.join("system/dmi/id/product_uuid");
        let rogue_bin = untrusted.join("persona/usr/local/bin/evil");
        fs::write(&secret_uuid, "11111111-2222-4333-8444-555555555555\n").unwrap();
        fs::write(&rogue_bin, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&rogue_bin, fs::Permissions::from_mode(0o755)).unwrap();
        normalize_untrusted_fingerprint_modes(&untrusted.to_string_lossy());
        assert_eq!(
            fs::symlink_metadata(&secret_uuid)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o400
        );
        assert_eq!(
            fs::symlink_metadata(&rogue_bin)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        let _ = fs::set_permissions(&secret_uuid, fs::Permissions::from_mode(0o600));

        let _ = fs::set_permissions(&uuid_path, fs::Permissions::from_mode(0o600));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scrub_retired_persona_files_removes_only_macos_persona_artifacts() {
        let root = scratch("scrub-persona");
        let fp = Path::new(&root).join("vms/vm-44/kvm/fingerprint");
        fs::create_dir_all(fp.join("persona/usr/local/bin")).unwrap();
        fs::create_dir_all(fp.join("system/etc")).unwrap();
        fs::write(fp.join("macos_persona.json"), r#"{"model":"Mac15,3"}"#).unwrap();
        fs::write(fp.join("SystemVersion.plist"), "<plist/>").unwrap();
        fs::write(fp.join("persona/usr/local/bin/sw_vers"), "#!/bin/sh\n").unwrap();
        fs::write(
            fp.join("identity.json"),
            r#"{"hostname":"pc-44","machine_id":"0123456789abcdef0123456789abcdef"}"#,
        )
        .unwrap();
        fs::write(fp.join("qemu-smbios.args"), "-uuid\n1234\n").unwrap();
        fs::write(fp.join("system/etc/hostname"), "pc-44\n").unwrap();

        assert!(scrub_retired_persona_files(&fp));
        assert!(!fp.join("macos_persona.json").exists());
        assert!(!fp.join("SystemVersion.plist").exists());
        assert!(!fp.join("persona").exists());
        assert!(fp.join("identity.json").is_file());
        assert!(fp.join("qemu-smbios.args").is_file());
        assert!(fp.join("system/etc/hostname").is_file());
        assert!(!scrub_retired_persona_files(&fp));

        let _ = fs::remove_dir_all(&root);
    }
}
