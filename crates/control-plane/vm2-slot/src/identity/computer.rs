//! One computer per slot, created by the closed `kin-computer` binary —
//! identity/slot-computer.mjs: `computerBin` (:122), `computerCreateFlags`
//! (:136), `filterComputerCreateArgv` (:173), `fingerprintDir` (:195),
//! `readComputerIdentityJson` (:211), `linuxComputer` / `containerComputer`
//! (:248 / :272), `ensureContainerComputerSourceFile` (:297),
//! `normalizeFingerprintModes` (:317), `ensureComputerDir` (:777),
//! `ensureSlotComputer` (:908), `assignComputerFingerprint` (:928),
//! `rememberComputer` (:957); identity/kvm-fingerprint-uuid.mjs
//! (`patchQemuSmbiosArgsUuid`, `repairKvmFingerprintUuid`);
//! identity/rfc4122-uuid.mjs; vm/slot-identity.mjs:170 `detectHostCpuVendor`.
//!
//! The binary keeps the algorithm and the device codes; the control plane
//! builds the same argv (dropping flags an older binary does not list), runs it
//! with the same timeout, and reads hostname / machine-id / MAC / username back
//! from the directory it wrote.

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

/// Node's message when the binary is missing (`computer_service_missing`).
pub const SERVICE_MISSING_MESSAGE: &str =
    "计算机服务未安装。放好 kin-computer 后可再次创建，已完成的身份不会重抽。";
const INCOMPLETE_MESSAGE: &str = "计算机身份不完整，目录已清掉，可再次创建。";

/// An identity failure with Node's `err.code` (`None` = plain `Error`).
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

// ---------------------------------------------------------------------------
// The binary

/// The `kin-computer` executable as the control plane drives it.
pub trait ComputerTool: Send + Sync {
    /// `computerBin()`.
    fn bin(&self) -> String;
    /// `fs.existsSync(bin)`.
    fn exists(&self) -> bool {
        Path::new(&self.bin()).exists()
    }
    /// `computerCreateFlags(bin)`: the flags `create --help` lists, `None` = unknown.
    fn create_flags(&self) -> Option<BTreeSet<String>>;
    /// `runChecked(argv, timeout)`: `Err(detail)` on a non-zero exit / timeout.
    fn run(&self, argv: &[String], timeout_ms: u64) -> Result<(), String>;
}

/// `--[a-z][a-z0-9-]*` matches of a help text.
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

/// The real binary: `KIN_COMPUTER_BIN` or `<repo>/bin/kin-computer`.
pub struct KinComputer {
    bin: String,
    /// `computerFlagCache` keyed by path + size + mtime (only answers that listed the core flags).
    cache: Mutex<HashMap<String, BTreeSet<String>>>,
}

impl KinComputer {
    pub fn new(bin: impl Into<String>) -> Self {
        Self {
            bin: bin.into(),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// `computerBin()`: `KIN_COMPUTER_BIN` (trimmed) or `<repo_root>/bin/kin-computer`.
    pub fn from_env(env: &SlotEnv, repo_root: &str) -> Self {
        let from_env = env.trimmed("KIN_COMPUTER_BIN");
        Self::new(if from_env.is_empty() {
            jspath::join(&[repo_root, "bin", "kin-computer"])
        } else {
            from_env
        })
    }
}

/// Output of a finished child: `(status ok, stdout, stderr)`, `Err` = spawn error / timeout.
fn run_with_timeout(argv: &[String], timeout_ms: u64) -> Result<(bool, String, String), String> {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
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
                // execFileSync's default killSignal.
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

/// `String(e.stderr || e.stdout || e.message).trim()`.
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
        let (ok, stdout, _) = run_with_timeout(&argv, 15_000).ok()?;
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

    fn run(&self, argv: &[String], timeout_ms: u64) -> Result<(), String> {
        let (ok, stdout, stderr) = run_with_timeout(argv, timeout_ms)?;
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

/// `filterComputerCreateArgv(argv, supported)` → `(argv, dropped)`.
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
            // `argv[i + 1]` (undefined past the end is pushed by Node too; never happens here).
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

// ---------------------------------------------------------------------------
// The directory

/// `fingerprintDir(projectRoot, vmId)`.
pub fn fingerprint_dir(project_root: &str, vm_id: &str) -> String {
    jspath::join(&[project_root, "vms", vm_id, "kvm", "fingerprint"])
}

/// `RFC4122_UUID_RE` (any version / variant nibble), `isRfc4122Uuid`.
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

/// `coerceRfc4122Uuid(value)`.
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

/// `readComputerIdentityJson(dir)`: `identity.json`, else `pc_identity.json`.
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

/// What `linuxComputer` / `containerComputer` (+ `created`) return.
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
    /// `identity.json` `target_guest_os` (`linux` / `windows` / `macos`), else `macos`
    /// when the directory carries a `macos_persona.json`; empty = unknown (older binary).
    pub target_guest_os: String,
    /// `identity.json` `arch` (`x64` / `arm64`); empty = not written.
    pub arch: String,
    /// `identity.json` `home_dir` (e.g. `/Users/<user>` on a macOS computer).
    pub home_dir: String,
    /// `identity.json` `macos_persona`, else the directory's `macos_persona.json`.
    pub macos_persona: Option<JsValue>,
    pub created: bool,
}

/// `<dir>/macos_persona.json` (a JSON object), the persona a macOS computer was stamped with.
pub fn read_macos_persona(dir: &str) -> Option<JsObject> {
    read_json_object(&jspath::join(&[dir, "macos_persona.json"]))
}

impl Computer {
    /// The Node object (for goldens and the panel).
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
        if let Some(p) = &self.macos_persona {
            o.set("macos_persona", p.clone());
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

/// `extractIdentityExtras(data)` onto `c`.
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
    if home.starts_with('/') && !home.contains("..") {
        c.home_dir = home;
    }
    if let Some(p) = d
        .get("macos_persona")
        .filter(|v| matches!(v, JsValue::Object(_)))
    {
        c.macos_persona = Some(p.clone());
    }
}

/// The macOS persona of a computer directory that carries no `identity.json`
/// `macos_persona` (older `kin-computer` builds only write `macos_persona.json`).
fn apply_persona_file(c: &mut Computer) {
    if c.macos_persona.is_none() {
        c.macos_persona = read_macos_persona(&c.dir).map(JsValue::Object);
    }
    if c.target_guest_os.is_empty() && c.macos_persona.is_some() {
        c.target_guest_os = "macos".into();
    }
}

/// The Apple computer facts a slot record keeps (`fingerprint.macos_persona`) so its
/// `darwin` machine profile can be aligned with the computer: release, kernel, model,
/// hardware, CPU architecture, and the computer's own hostname / user.
pub fn macos_persona_summary(c: &Computer) -> Option<JsObject> {
    let JsValue::Object(p) = c.macos_persona.as_ref()? else {
        return None;
    };
    let mut out = JsObject::new();
    // Summary key ← persona keys, current `kin-computer` names first (`chip_brand`,
    // `cores_total`, `ssd_model`, `serial_number`), then the older ones.
    for (k, from) in [
        ("macos_product_version", &["macos_product_version"][..]),
        ("macos_build_version", &["macos_build_version"][..]),
        ("darwin_kernel_release", &["darwin_kernel_release"][..]),
        ("model_identifier", &["model_identifier"][..]),
        ("marketing_name", &["marketing_name"][..]),
        (
            "cpu_brand",
            &["chip_brand", "cpu_brand_string", "cpu_brand"][..],
        ),
        ("physical_cores", &["cores_total", "physical_cores"][..]),
        ("ram_gb", &["ram_gb"][..]),
        ("disk_model", &["ssd_model", "disk_model"][..]),
        ("serial_number", &["serial_number", "serial_number_12"][..]),
        ("mlb", &["mlb"][..]),
        ("smc_version", &["smc_version"][..]),
        ("hardware_uuid", &["hardware_uuid"][..]),
        ("board_id", &["board_id"][..]),
        ("boot_rom_version", &["boot_rom_version"][..]),
        ("en0_mac", &["en0_mac"][..]),
        ("terminal", &["terminal"][..]),
    ] {
        let v = from.iter().find_map(|f| match p.get(f) {
            Some(v @ JsValue::String(s)) if !js_trim(s).is_empty() => Some(v.clone()),
            Some(v @ JsValue::Number(n)) if n.is_finite() => Some(v.clone()),
            _ => None,
        });
        if let Some(v) = v {
            out.set(k, v);
        }
    }
    let arch = match (c.arch.as_str(), p.get("arch").and_then(JsValue::as_str)) {
        (a @ ("x64" | "arm64"), _) | ("", Some(a @ ("x64" | "arm64"))) => a,
        _ => "",
    };
    if !arch.is_empty() {
        out.set("arch", arch);
    }
    out.set("computer_hostname", c.hostname.as_str());
    if is_valid_slot_username(&JsValue::from(c.username.as_str())) {
        out.set("computer_username", c.username.as_str());
    }
    Some(out)
}

/// `linuxComputer(dir)` (KVM): `identity.json` + a non-empty `qemu-smbios.args`.
pub fn linux_computer(dir: &str) -> Option<Computer> {
    let ident = jspath::join(&[dir, "identity.json"]);
    let smbios = jspath::join(&[dir, "qemu-smbios.args"]);
    if !Path::new(&ident).exists() || !Path::new(&smbios).exists() {
        return None;
    }
    // Node: `JSON.parse` then `data.hostname` (a `null` document would throw there).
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
        ..Computer::default()
    };
    apply_extras(&mut c, Some(&data));
    apply_persona_file(&mut c);
    Some(c)
}

/// `readFileSync(f, 'utf8').replace(/\s+/g, '')`.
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

/// `containerComputer(dir)` (Docker): `system/etc/{hostname,machine-id}`,
/// `system/hardware/mac`, a `system/dmi/id` directory.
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
        ..Computer::default()
    };
    apply_extras(&mut c, read_computer_identity_json(dir).as_ref());
    apply_persona_file(&mut c);
    Some(c)
}

/// `ensureContainerComputerSourceFile(dir, os)`: `system/etc/kin-computer` = `source=<os>-pc\n`.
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

/// `normalizeFingerprintModes(dir)`: directories 0755, regular files 0644,
/// symlinks untouched. Files under a `bin/` or `sbin/` directory of the macOS
/// persona tree (`persona/usr/local/bin/sw_vers`, …) are the tools the slot
/// runs: a tool the local `kin-computer` wrote executable stays executable (0755).
/// The exec bit is never granted here: a file that arrived without it (a
/// package import writes every file 0644) stays 0644 and never runs in the slot.
pub fn normalize_fingerprint_modes(path: &str) {
    normalize_modes_in(path, false, false);
}

/// [`normalize_fingerprint_modes`] for computer files from outside this host (a
/// package import): every regular file 0644, persona tools included, so nothing an
/// archive carries becomes an executable on the slot's PATH.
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
    } else if st.is_file() && st.permissions().mode() & 0o777 != 0o644 {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o644));
    }
}

/// `in_persona`: `path` is below a `persona/` directory; `in_exec_dir`: the
/// parent of `path` is a persona `bin/` / `sbin/` directory.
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
    let trusted_tool = in_exec_dir && st.permissions().mode() & 0o111 != 0;
    let want = if trusted_tool { 0o755 } else { 0o644 };
    if st.is_file() && st.permissions().mode() & 0o777 != want {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(want));
    }
}

// ---------------------------------------------------------------------------
// qemu-smbios.args UUID repair

/// `splitSmbios(body)`: `,` separates, `,,` is a literal comma.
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

/// JS `String.prototype.trim` on a line.
fn t(s: &str) -> &str {
    js_trim(s)
}

/// `/\r?\n/` split.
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

/// `patchQemuSmbiosArgsUuid(text, uuid)`.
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

/// `repairKvmFingerprintUuid(dir)`: a valid RFC 4122 UUID in `identity.json`
/// (and `hardware.hardware_uuid`) and in `qemu-smbios.args` before QEMU reads it.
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

/// `detectHostCpuVendor({ env, cpuinfoPath })`.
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

// ---------------------------------------------------------------------------
// ensureComputerDir / ensureSlotComputer / assignComputerFingerprint

/// `ensureComputerDir({...})` options.
#[derive(Clone, Debug, Default)]
pub struct ComputerDirOpts {
    pub seed_id: String,
    pub out_dir: String,
    pub runtime: String,
    pub os: String,
    /// `None` = argument absent (`osKey === 'linux' ? 'debian' : ''`).
    pub os_family: Option<String>,
    pub tz: String,
    pub locale: String,
    /// `--theme` of the slot preset (empty = the binary's default).
    pub theme: String,
    /// `None` = detect (KVM) / `any` (Docker).
    pub cpu_vendor: Option<String>,
    pub username: String,
    pub taken_usernames: Option<Vec<String>>,
    pub telemetry: bool,
    pub force: bool,
    /// A hand-filled spec or user corpus (`computer_source` other than `builtin`): its flag
    /// (`--spec-file` / `--macos-corpus` / `--pc-corpus`) and `--corpus-mode` are required, so a
    /// binary that does not list them fails the create instead of building a builtin computer.
    pub custom_input: Option<super::custom_spec::ComputerInput>,
    /// The slot names a non-builtin source whose pinned copy is unusable: an existing computer
    /// directory is still reused, but a new one is never built (no silent builtin fallback).
    pub custom_input_error: Option<ComputerError>,
}

/// `kin-computer` too old for a hand-filled spec or user corpus.
pub const CUSTOM_CORPUS_UNSUPPORTED_MESSAGE: &str = "当前 kin-computer 不支持自定义规格 / 共享真机数据库（缺少参数：{flags}）。请升级 bin/kin-computer 后再创建，或改用内置真机池。";

fn rm_rf(dir: &str) {
    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_file(dir);
}

/// The environment of a computer create: the binary, the RNG for UUID repair,
/// the env and `/proc/cpuinfo`.
pub struct ComputerEnv<'a> {
    pub tool: &'a dyn ComputerTool,
    pub random: &'a dyn MachineRandom,
    pub env: &'a SlotEnv,
    pub cpuinfo_path: &'a str,
}

/// `ensureComputerDir(opts)`; also returns the argv it ran (empty when reused).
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
    if let Some(input) = &o.custom_input {
        // The flags must be listed: an unknown help text (`None`) is not proof of support either,
        // and `filter_computer_create_argv` would otherwise drop them silently.
        let missing: Vec<&str> = input
            .required_flags()
            .into_iter()
            .filter(|f| !flags.as_ref().is_some_and(|set| set.contains(*f)))
            .collect();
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
    // A KVM macOS computer needs a binary that builds one (`--arch` marks it). Older
    // binaries refuse `--runtime kvm --os macos`: the runner then gets a host-vendor PC
    // (CPUID stays host compatible) and the slot keeps its macOS target on the record.
    let kvm_macos_known_unsupported = kvm
        && os == "macos"
        && o.custom_input.is_none()
        && flags.as_ref().is_some_and(|f| !f.contains("--arch"));
    let first_os = if kvm_macos_known_unsupported {
        "linux".to_string()
    } else {
        os.clone()
    };
    let timeout = if kvm { 120_000 } else { 180_000 };
    let mut argv = run_computer_create(o, &seed, &dir, &runtime, &first_os, flags.as_ref(), ce)?;
    let mut ran = ce.tool.run(&argv, timeout);
    if let Err(detail) = &ran {
        if kvm
            && first_os == "macos"
            && o.custom_input.is_none()
            && detail.contains(KVM_MACOS_UNSUPPORTED)
        {
            argv = run_computer_create(o, &seed, &dir, &runtime, "linux", flags.as_ref(), ce)?;
            ran = ce.tool.run(&argv, timeout);
        }
    }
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

/// What a `kin-computer` build without KVM macOS support prints for `--runtime kvm --os macos`.
const KVM_MACOS_UNSUPPORTED: &str = "kvm computers are linux or windows";

/// Empty the output directory and build the `kin-computer create` argv for `os`
/// (flags the binary does not list are dropped, as Node's `filterComputerCreateArgv`).
#[allow(clippy::too_many_arguments)]
fn run_computer_create(
    o: &ComputerDirOpts,
    seed: &str,
    dir: &str,
    runtime: &str,
    os: &str,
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
        argv.push(input.flag.into());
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
    // Node: console.warn(JSON.stringify({ event: 'kin_computer_flags_unsupported', vm, dropped })).
    let mut o = JsObject::new();
    o.set("event", "kin_computer_flags_unsupported");
    o.set("vm", vm);
    o.set(
        "dropped",
        JsValue::Array(dropped.iter().map(|d| JsValue::from(d.as_str())).collect()),
    );
    eprintln!("{}", jsjson::stringify(&JsValue::Object(o)));
}

/// `ensureSlotComputer(projectRoot, vm, opts)` options.
#[derive(Clone, Debug, Default)]
pub struct SlotComputerOpts<'a> {
    pub timezone: Option<&'a JsValue>,
    pub locale: Option<&'a JsValue>,
    pub cpu_vendor: Option<String>,
    pub username: Option<&'a JsValue>,
    pub taken: Option<&'a TakenKeys>,
    /// Explicit computer system (`macos` / `linux` / `windows`); wins over the record.
    pub os: Option<String>,
    /// A new slot: never reuse a computer directory found under its id (an orphan of an older
    /// failed create); build one, through every check a build runs.
    pub fresh: bool,
}

/// The concrete computer system a slot is built as: `opts.os` → `vm.target_computer_os`
/// → a concrete (non-`auto`) `vm.computer_os` → `linux`. `machine_profile.os_family` is
/// never read: slots created before the computer choice existed (including 3-OS
/// profiles) keep the Linux computer they were built with on reset or repair.
pub fn slot_computer_os(vm: &JsValue, explicit: Option<&str>) -> &'static str {
    let concrete =
        |v: Option<&str>| crate::machine_spec::normalize_computer_os(v).filter(|os| *os != "auto");
    concrete(explicit)
        .or_else(|| concrete(vm.get("target_computer_os").and_then(JsValue::as_str)))
        .or_else(|| concrete(vm.get("computer_os").and_then(JsValue::as_str)))
        .unwrap_or("linux")
}

/// `ensureSlotComputer(projectRoot, vm, opts)`.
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
    let theme = vm
        .get("seed_policy")
        .and_then(|p| p.get("theme"))
        .and_then(JsValue::as_str)
        .map(|t| js_trim(t).to_string())
        .unwrap_or_default();
    // A slot created from a hand-filled spec or user corpus rebuilds from its pinned copy.
    let (custom_input, custom_input_error) =
        match super::custom_spec::slot_computer_input(project_root, ce.env, vm) {
            Ok(c) => (c, None),
            Err(e) => (None, Some(ComputerError::new(Some(e.code), e.message))),
        };
    ensure_computer_dir(
        &ComputerDirOpts {
            seed_id: id.clone(),
            out_dir: fingerprint_dir(project_root, &id),
            runtime: if kvm { "kvm" } else { "docker" }.into(),
            os: os.into(),
            // Only a Linux computer is pinned to a Debian-family PC profile.
            os_family: (os == "linux").then(|| "debian".into()),
            // `validTimezone(tz)` = `String(tz || '')`.
            tz: js_str(tz),
            // `String(… ?? '').trim()`.
            locale: js_trim(&super::profile::string_nullish(locale)).to_string(),
            theme,
            cpu_vendor: opts.cpu_vendor.clone(),
            // `String(username ?? '').trim()` then the slot-user check.
            username: super::profile::string_nullish(username),
            taken_usernames: opts.taken.map(|t| t.username.iter().cloned().collect()),
            telemetry,
            force: opts.fresh,
            custom_input,
            custom_input_error,
        },
        ce,
    )
}

/// `assignComputerFingerprint(projectRoot, vm, { taken, now, cpuVendor })` →
/// the generated pack (and the computer it read).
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
    if let Some(rel) = computer
        .kernel_profile
        .as_ref()
        .and_then(|k| k.get("release"))
        .filter(|v| v.truthy())
    {
        out.set("linux_kernel", js_trim(&rel.to_js_string()));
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
    if let Some(summary) = macos_persona_summary(&computer) {
        out.set("macos_persona", summary);
    }
    Ok((out, computer, argv))
}

/// `rememberComputer(projectRoot, vm, computer)`: point the record at the
/// computer (hostname / `computer_hostname`, machine-id, a first username).
/// Mutates `vm`; returns the patch for `vms/<id>.json` (`None` = no change),
/// which the caller applies to the on-disk record together with `updated_at`.
pub fn remember_computer(
    vm: &mut JsObject,
    computer: &Computer,
    env: &SlotEnv,
) -> Option<RememberPatch> {
    if computer.hostname.is_empty() || !vm.get("id").is_some_and(JsValue::truthy) {
        return None;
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
        && next_user.is_none();
    if same {
        return None;
    }
    let patch = RememberPatch {
        hostname: computer.hostname.clone(),
        guest_machine_id: computer.guest_machine_id.clone(),
        username: next_user,
        guest_ids,
    };
    let mut next = fp;
    patch.apply(&mut next, has_profile);
    vm.set("fingerprint", next);
    Some(patch)
}

/// `rememberComputer(projectRoot, vm, computer)` including the on-disk record
/// (`vms/<id>.json`, patched and rewritten 0600 when it exists). `Ok(changed)`.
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
    // Node: existsSync → readFileSync → patch → atomicWriteJson in one synchronous block. The
    // record lock spans the same read → write (SLOTRISK); the write never moves the exit.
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

/// The fingerprint patch of [`remember_computer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RememberPatch {
    pub hostname: String,
    pub guest_machine_id: String,
    pub username: Option<String>,
    pub guest_ids: bool,
}

impl RememberPatch {
    /// `{ ...fp, ...buildPatch(profilePresent) }`.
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

    /// The on-disk half of `rememberComputer`: patch `disk` (the record read
    /// from `vms/<id>.json`) the way Node does; the caller writes it (0600).
    pub fn apply_to_disk(&self, disk: &mut JsObject, mem_has_profile: bool, now_iso: &str) {
        let disk_has_profile = mem_has_profile
            || matches!(
                disk.get("machine_profile"),
                Some(JsValue::Object(_) | JsValue::Array(_))
            );
        let mut fp = match disk.get("fingerprint") {
            Some(JsValue::Object(o)) => o.clone(),
            _ => JsObject::new(),
        };
        self.apply(&mut fp, disk_has_profile);
        disk.set("fingerprint", fp);
        disk.set("updated_at", now_iso);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::machine_spec::SystemRandom;

    /// Every flag an older binary lists (package tests build a stand-in from it).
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

    /// A `kin-computer` stand-in: records every argv and writes a minimal computer.
    struct FakeTool {
        flags: Option<BTreeSet<String>>,
        /// `--runtime kvm --os macos` exits like a binary without KVM macOS support.
        refuse_kvm_macos: bool,
        runs: Mutex<Vec<Vec<String>>>,
    }

    impl FakeTool {
        fn new(extra: &[&str], refuse_kvm_macos: bool) -> Self {
            let flags = OLD_FLAGS
                .iter()
                .chain(extra)
                .map(|f| f.to_string())
                .collect();
            Self {
                flags: Some(flags),
                refuse_kvm_macos,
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
            let os = arg(argv, "--os").unwrap_or("linux");
            let p = |rel: &[&str]| {
                let mut parts = vec![out.as_str()];
                parts.extend_from_slice(rel);
                jspath::join(&parts)
            };
            if arg(argv, "--runtime") == Some("kvm") {
                if os == "macos" && self.refuse_kvm_macos {
                    return Err(format!(
                        "usage: computer create\nerror: {KVM_MACOS_UNSUPPORTED}"
                    ));
                }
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
            write(&p(&["system", "etc", "hostname"]), "mbp-a1\n", 0o644);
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
            if os == "macos" {
                write(
                    &p(&["macos_persona.json"]),
                    r#"{"macos_product_version":"14.5","darwin_kernel_release":"23.5.0","model_identifier":"MacBookPro16,1","hostname":"MacBookPro16,1.local"}"#,
                    0o664,
                );
                write(
                    &p(&["persona", "usr", "local", "bin", "sw_vers"]),
                    "#!/usr/bin/env python3\n",
                    0o775,
                );
                write(&p(&["persona", "etc", "macos_persona.json"]), "{}", 0o664);
            }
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
    fn slot_computer_os_prefers_explicit_then_target_then_concrete_choice() {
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
        // Slots from before the choice (even with a darwin profile) keep their Linux computer.
        assert_eq!(slot_computer_os(&vm(&[]), None), "linux");
        assert_eq!(
            slot_computer_os(&vm(&[("computer_os", "auto")]), None),
            "linux"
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
            slot_computer_os(&vm(&[("target_computer_os", "macos")]), Some("linux")),
            "linux"
        );
        assert_eq!(
            slot_computer_os(&vm(&[("target_computer_os", "bogus")]), None),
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
        assert!(c.macos_persona.is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn docker_macos_computer_keeps_persona_tools_executable() {
        let root = scratch("docker-macos");
        let tool = FakeTool::new(&[], false);
        let vm = JsObject::new()
            .with("id", "vm-07")
            .with("computer_os", "auto")
            .with("target_computer_os", "macos")
            .with("seed_policy", JsObject::new().with("theme", "light"));
        let c = create(&root, vm, &tool);
        let runs = tool.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(arg(&runs[0], "--os"), Some("macos"));
        assert_eq!(arg(&runs[0], "--os-family"), None);
        assert_eq!(arg(&runs[0], "--theme"), Some("light"));
        assert_eq!(c.target_guest_os, "macos");
        assert_eq!(
            c.macos_persona
                .as_ref()
                .and_then(|p| p.get("macos_product_version")),
            Some(&JsValue::from("14.5"))
        );
        let dir = fingerprint_dir(&root, "vm-07");
        assert_eq!(
            mode(&jspath::join(&[&dir, "persona/usr/local/bin/sw_vers"])),
            0o755
        );
        assert_eq!(mode(&jspath::join(&[&dir, "persona/usr/local/bin"])), 0o755);
        assert_eq!(
            mode(&jspath::join(&[&dir, "persona/etc/macos_persona.json"])),
            0o644
        );
        assert_eq!(mode(&jspath::join(&[&dir, "macos_persona.json"])), 0o644);
        assert_eq!(mode(&jspath::join(&[&dir, "system/etc/hostname"])), 0o644);

        // Reuse (next start): the trusted tool stays 0755; a tool that is not executable
        // (an imported file) is never promoted.
        let foreign = jspath::join(&[&dir, "persona/usr/local/bin/ioreg"]);
        write(&foreign, "#!/bin/sh\n", 0o644);
        let vm = JsObject::new()
            .with("id", "vm-07")
            .with("target_computer_os", "macos");
        let env = SlotEnv::empty();
        let ce = ComputerEnv {
            tool: &tool,
            random: &SystemRandom,
            env: &env,
            cpuinfo_path: "/nonexistent/cpuinfo",
        };
        let (again, argv) = ensure_slot_computer(
            &root,
            &JsValue::Object(vm),
            &SlotComputerOpts::default(),
            &ce,
        )
        .unwrap();
        assert!(argv.is_empty() && !again.created);
        assert_eq!(
            mode(&jspath::join(&[&dir, "persona/usr/local/bin/sw_vers"])),
            0o755
        );
        assert_eq!(mode(&foreign), 0o644);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn kvm_macos_uses_a_host_vendor_pc_when_the_binary_cannot_build_one() {
        // `create --help` without `--arch`: the macOS attempt is skipped up front.
        let root = scratch("kvm-old");
        let tool = FakeTool::new(&[], true);
        let c = create(&root, kvm_vm(&[("target_computer_os", "macos")]), &tool);
        let runs = tool.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(arg(&runs[0], "--os"), None);
        assert_eq!(arg(&runs[0], "--cpu-vendor"), Some("amd"));
        assert!(c.kvm);
        let _ = fs::remove_dir_all(&root);

        // Flags unknown: the binary's refusal triggers one Linux retry, not a failure.
        let root = scratch("kvm-refuse");
        let tool = FakeTool {
            flags: None,
            ..FakeTool::new(&[], true)
        };
        create(&root, kvm_vm(&[("computer_os", "macos")]), &tool);
        let runs = tool.runs();
        assert_eq!(runs.len(), 2);
        assert_eq!(arg(&runs[0], "--os"), Some("macos"));
        assert_eq!(arg(&runs[1], "--os"), None);
        let _ = fs::remove_dir_all(&root);

        // A binary that lists `--arch` builds the KVM macOS computer.
        let root = scratch("kvm-new");
        let tool = FakeTool::new(&["--arch"], false);
        create(&root, kvm_vm(&[("target_computer_os", "macos")]), &tool);
        let runs = tool.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(arg(&runs[0], "--os"), Some("macos"));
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

    /// The computer system pins the machine profile (create, account binding and
    /// reset), the Apple computer's facts land in the darwin profile, and slots from
    /// before the choice keep the profile they drew.
    #[test]
    fn machine_profile_follows_the_computer_system() {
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
        assert_eq!(s(&p, "kernel_release").as_deref(), Some("23.5.0"));
        assert_eq!(s(&p, "os_version").as_deref(), Some("Darwin 23.5.0"));
        assert_eq!(s(&p, "os_pretty").as_deref(), Some("macOS Sonoma 14.5"));
        assert_eq!(s(&p, "hostname").as_deref(), Some("mbp-a1"));
        assert_eq!(s(&p, "shell").as_deref(), Some("zsh"));
        let user = s(&p, "username").unwrap();
        assert_eq!(s(&p, "machine_home"), Some(format!("/Users/{user}")));
        assert_eq!(
            p.get("hardware").and_then(|h| h.get("model_id")),
            Some(&JsValue::from("MacBookPro16,1"))
        );

        // An existing profile of another family is redrawn for the chosen system.
        let mut linux_profile = p.clone();
        linux_profile.set("os_family", "linux");
        let mut vm2 = vm.clone();
        vm2.set("machine_profile", linux_profile);
        assert_eq!(
            s(&ensure_profile(&mut vm2), "os_family").as_deref(),
            Some("darwin")
        );

        // Reset rotation keeps the chosen system.
        let rotated = super::super::rotated_machine_profile(
            &vm,
            "gen-1-abc",
            &JsValue::from("UTC"),
            None,
            "pepper",
            &SlotEnv::empty(),
        );
        assert_eq!(s(&rotated, "os_family").as_deref(), Some("darwin"));

        // A slot from before the choice keeps the family it drew.
        let mut legacy = JsObject::new()
            .with("id", "vm-07")
            .with("machine_profile_opt_in", true);
        let first = s(&ensure_profile(&mut legacy), "os_family");
        let mut again = legacy.clone();
        assert_eq!(s(&ensure_profile(&mut again), "os_family"), first);
        let _ = fs::remove_dir_all(&root);
    }

    /// The kernel.json plan of a slot record (cli-node on a plain host, no capabilities).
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

    /// P1-1: a Claude slot created with (or defaulted to) a computer system carries its
    /// machine profile from the create route on — nothing is pre-seeded — so the first
    /// kernel.json has `machine_profile` and `telemetry.identity` of that system; a slot
    /// from before the choice stays a legacy slot.
    #[tokio::test]
    async fn new_slot_first_kernel_json_carries_the_computer_system_profile() {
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
        let mut create = |body: JsObject| {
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
            async move { f.build(&id, idx as u64, &[]).await.unwrap().record }
        };

        for (body_os, family) in [
            (None, "darwin"),
            (Some("windows"), "win32"),
            (Some("linux"), "linux"),
        ] {
            let mut body = JsObject::new().with("runtime_type", "docker");
            if let Some(os) = body_os {
                body.set("computer_os", os);
            }
            let rec = create(body).await;
            let mp = rec
                .get("machine_profile")
                .and_then(JsValue::as_object)
                .unwrap_or_else(|| panic!("{body_os:?}: create left no machine_profile"));
            assert_eq!(s(mp, "os_family").as_deref(), Some(family), "{body_os:?}");
            assert_eq!(
                rec.get("machine_profile_opt_in"),
                Some(&JsValue::Bool(true))
            );
            // Never a legacy slot, even with a computer fingerprint and no opt-in mode.
            assert!(
                !super::super::profile::is_legacy_slot_without_machine_profile(&JsValue::Object(
                    rec.clone()
                ))
            );
            let cfg = first_kernel_json(&rec);
            let kmp = cfg
                .get("machine_profile")
                .unwrap_or_else(|| panic!("{body_os:?}: first kernel.json has no profile"));
            assert_eq!(kmp.get("os_family").and_then(JsValue::as_str), Some(family));
            assert_eq!(telemetry_platform(&cfg).as_deref(), Some(family));
        }

        // The macOS computer's persona shapes the darwin profile (default create).
        let mac = create(JsObject::new().with("runtime_type", "docker")).await;
        let mp = mac
            .get("machine_profile")
            .and_then(JsValue::as_object)
            .unwrap();
        assert_eq!(s(mp, "kernel_release").as_deref(), Some("23.5.0"));
        assert_eq!(s(mp, "hostname").as_deref(), Some("mbp-a1"));

        // `auto` resolves to the concrete system its 3-OS draw picked.
        let auto = create(
            JsObject::new()
                .with("runtime_type", "docker")
                .with("computer_os", "auto"),
        )
        .await;
        let target = s(&auto, "target_computer_os").unwrap();
        let want = crate::machine_spec::computer_os_family(&target);
        let cfg = first_kernel_json(&auto);
        assert_eq!(
            cfg.get("machine_profile")
                .and_then(|m| m.get("os_family"))
                .and_then(JsValue::as_str),
            Some(want)
        );

        // A slot from before the choice (fingerprint, no computer system) stays legacy.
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

    /// `macos_persona.json` exactly as `kin-computer` (macOS computer, schema 2) writes it.
    const PERSONA_ARM64: &str = r#"{"schema_version":2,"target_guest_os":"macos","os_family":"darwin","arch":"arm64","cpu_arch_uname":"arm64","stainless_os":"MacOS","stainless_arch":"arm64","model_identifier":"Mac15,3","model_name":"MacBook Pro","marketing_name":"MacBook Pro (14-inch, M3, Nov 2023)","chip_brand":"Apple M3","cpu_brand_string":"Apple M3","cores_total":8,"cores_perf":4,"cores_eff":4,"cpu_threads":8,"ram_gb":16,"ram_bytes":17179869184,"memory_type":"LPDDR5","board_id":"J504AP","boot_rom_version":"20457.41.3","os_loader_version":"11881.140.96","smc_version":"20457.41.3","serial_number":"W46W3ZD9TM","mlb":"FVF347VD0R2K4FN60","hardware_uuid":"501725B8-5020-445C-B5A1-7ABC85CA2107","provisioning_udid":"00008122-557E3F894C178EB8","rom_hex":"3C22FB26AAD4","en0_mac":"3c:22:fb:26:aa:d4","en0_interface":"Wi-Fi","apfs_container_bytes":494384795648,"apfs_used_bytes":264992669696,"apfs_free_bytes":229392125952,"apfs_container":"disk3","root_device":"disk3s1s1","data_device":"disk3s5","ssd_model":"APPLE SSD AP0512Z","ssd_revision":"2914.80.","ssd_serial":"e7e3f081976294bd","ssd_capacity_bytes":500277792768,"macos_product_name":"macOS","macos_product_version":"15.8.2","macos_build_version":"24H232","macos_marketing_name":"Sequoia","ios_support_version":"18.8","darwin_kernel_release":"24.6.0","darwin_kernel_version":"Darwin Kernel Version 24.6.0: Sun Oct 11 23:36:58 PDT 2026; root:xnu-11417.140.69.713.47~2/RELEASE_ARM64_T8122","username":"calebhaynes","full_name":"Caleb Haynes","hostname":"Caleb-Hayness-MacBook-Pro.local","computer_name":"Caleb Haynes’s MacBook Pro","local_hostname":"Caleb-Hayness-MacBook-Pro.local","home_dir":"/Users/calebhaynes","work_root":"/Users/calebhaynes/Projects","shell":"/bin/zsh","terminal":"iTerm.app","package_managers":"homebrew,npm","runtimes":"node,python3","timezone":"America/Los_Angeles","locale":"en_US.UTF-8","theme":"dark"}"#;
    const PERSONA_X64: &str = r#"{"schema_version":2,"target_guest_os":"macos","os_family":"darwin","arch":"x64","cpu_arch_uname":"x86_64","stainless_os":"MacOS","stainless_arch":"x64","model_identifier":"iMac20,1","model_name":"iMac","marketing_name":"iMac (Retina 5K, 27-inch, 2020)","chip_brand":"Intel(R) Core(TM) i5-10500 CPU @ 3.10GHz","cpu_brand_string":"Intel(R) Core(TM) i5-10500 CPU @ 3.10GHz","cores_total":6,"cores_perf":6,"cores_eff":0,"cpu_threads":12,"ram_gb":16,"ram_bytes":17179869184,"memory_type":"DDR4","board_id":"Mac-CFF7D910A743CAAF","boot_rom_version":"2103.160.2.0.0 (iBridge: 23.16.16068.0.0,0)","os_loader_version":"583~900","smc_version":"23.16.16068.0.0,0","serial_number":"F5KJ7ZGQPN5T","mlb":"F5K233QEKNW6EMM0A","hardware_uuid":"1AEC66E7-60D8-415D-A40E-8F17B315249D","provisioning_udid":"1AEC66E7-60D8-415D-A40E-8F17B315249D","rom_hex":"3C22FB8DF37D","en0_mac":"3c:22:fb:8d:f3:7d","en0_interface":"Ethernet","apfs_container_bytes":250685595648,"apfs_used_bytes":86281162752,"apfs_free_bytes":164404432896,"apfs_container":"disk3","root_device":"disk3s1s1","data_device":"disk3s5","ssd_model":"APPLE SSD AP0256N","ssd_revision":"1381.140.1","ssd_serial":"C02339VMK4F3EF3U","ssd_capacity_bytes":251000193024,"macos_product_name":"macOS","macos_product_version":"15.8.2","macos_build_version":"24H232","macos_marketing_name":"Sequoia","ios_support_version":"18.8","darwin_kernel_release":"24.6.0","darwin_kernel_version":"Darwin Kernel Version 24.6.0: Sun Oct 11 23:36:58 PDT 2026; root:xnu-11417.140.69.713.47~2/RELEASE_X86_64","username":"jerrysutton","full_name":"Jerry Sutton","hostname":"Jerry-Suttons-iMac.local","computer_name":"Jerry Sutton’s iMac","local_hostname":"Jerry-Suttons-iMac.local","home_dir":"/Users/jerrysutton","work_root":"/Users/jerrysutton/Projects","shell":"/bin/zsh","terminal":"Apple_Terminal","package_managers":"homebrew,npm","runtimes":"node,python3","timezone":"America/Los_Angeles","locale":"en_US.UTF-8","theme":"dark"}"#;

    /// P2-6: the summary and the darwin machine profile read the current `kin-computer`
    /// persona keys (`chip_brand`, `cores_total`, `ssd_model`, `serial_number`, `mlb`,
    /// `smc_version`) for both Apple silicon and Intel Macs; older key names still work.
    #[test]
    fn macos_summary_and_profile_read_the_kin_computer_persona() {
        let s = |o: &JsObject, k: &str| o.get(k).and_then(JsValue::as_str).map(str::to_owned);
        for (fixture, arch, user, host) in [
            (
                PERSONA_ARM64,
                "arm64",
                "calebhaynes",
                "caleb-hayness-macbook-pro",
            ),
            (PERSONA_X64, "x64", "jerrysutton", "jerry-suttons-imac"),
        ] {
            let JsValue::Object(persona) = jsjson::parse(fixture).unwrap() else {
                panic!("fixture is an object");
            };
            let c = Computer {
                hostname: host.into(),
                username: user.into(),
                macos_persona: Some(JsValue::Object(persona.clone())),
                ..Computer::default()
            };
            let sum = macos_persona_summary(&c).unwrap();
            for (k, from) in [
                ("cpu_brand", "chip_brand"),
                ("disk_model", "ssd_model"),
                ("serial_number", "serial_number"),
                ("mlb", "mlb"),
                ("smc_version", "smc_version"),
                ("model_identifier", "model_identifier"),
                ("darwin_kernel_release", "darwin_kernel_release"),
            ] {
                assert_eq!(s(&sum, k), s(&persona, from), "{arch}: summary {k}");
                assert!(
                    s(&sum, k).is_some_and(|v| !v.is_empty()),
                    "{arch}: {k} empty"
                );
            }
            assert_eq!(sum.get("physical_cores"), persona.get("cores_total"));
            assert_eq!(s(&sum, "arch").as_deref(), Some(arch));
            assert_eq!(s(&sum, "computer_username").as_deref(), Some(user));

            let mut profile = crate::machine_profile::derive_slot_machine_profile(
                &crate::machine_profile::ProfileInput {
                    fallback_seed: "vm-a-01".into(),
                    os_family: "darwin".into(),
                    ..Default::default()
                },
            );
            assert!(super::super::profile::merge_macos_persona_into_profile(
                &mut profile,
                &sum
            ));
            let hw = profile
                .get("hardware")
                .and_then(JsValue::as_object)
                .unwrap();
            assert_eq!(s(hw, "cpu_model"), s(&persona, "chip_brand"), "{arch}");
            assert_eq!(s(hw, "root_disk"), s(&persona, "ssd_model"), "{arch}");
            assert_eq!(s(hw, "serial"), s(&persona, "serial_number"), "{arch}");
            assert_eq!(s(hw, "board_serial"), s(&persona, "mlb"), "{arch}");
            assert_eq!(s(hw, "smc_version"), s(&persona, "smc_version"), "{arch}");
            assert_eq!(hw.get("cpu_cores"), persona.get("cores_total"), "{arch}");
            assert_eq!(s(&profile, "arch").as_deref(), Some(arch));
            assert_eq!(s(&profile, "hostname").as_deref(), Some(host));
            assert_eq!(s(&profile, "machine_home"), Some(format!("/Users/{user}")));
            let dmi = hw.get("dmi").and_then(JsValue::as_object).unwrap();
            assert_eq!(s(dmi, "serial"), s(&persona, "serial_number"));
        }

        // Older persona keys (`cpu_brand`, `physical_cores`, `disk_model`, `serial_number_12`).
        let old = jsjson::parse(
            r#"{"cpu_brand":"Apple M2","physical_cores":8,"disk_model":"APPLE SSD AP0256Z","serial_number_12":"C02XL0GHJGH5"}"#,
        )
        .unwrap();
        let c = Computer {
            hostname: "mbp-a1".into(),
            macos_persona: Some(old),
            ..Computer::default()
        };
        let sum = macos_persona_summary(&c).unwrap();
        assert_eq!(s(&sum, "cpu_brand").as_deref(), Some("Apple M2"));
        assert_eq!(sum.get("physical_cores"), Some(&JsValue::Number(8.0)));
        assert_eq!(s(&sum, "disk_model").as_deref(), Some("APPLE SSD AP0256Z"));
        assert_eq!(s(&sum, "serial_number").as_deref(), Some("C02XL0GHJGH5"));
    }

    // ------------------------------------------------------------- user spec / corpus input

    const CUSTOM_FLAGS: &[&str] = &[
        "--spec-file",
        "--macos-corpus",
        "--pc-corpus",
        "--corpus-mode",
    ];

    /// A slot pinned to a user spec / database (the copy create would have written).
    fn pinned_vm(root: &str, source: &str, os: &str) -> JsObject {
        use super::super::custom_spec::{ComputerSource, ComputerSpecStore, computer_specs_root};
        let store = ComputerSpecStore::new(computer_specs_root(root, &SlotEnv::empty()));
        let src = ComputerSource::parse(source).unwrap();
        let doc = if src == ComputerSource::CustomSpec {
            serde_json::json!({ "id": "cs_0123456789abcdef", "name": "Air", "os": os,
                "hardware": { "model_identifier": "Mac14,2", "arch": "arm64" }, "preset": {} })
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
            ("custom_spec", "macos", "--spec-file", "spec.json", None),
            (
                "user_db",
                "macos",
                "--macos-corpus",
                "macos-corpus.json",
                Some("replace"),
            ),
            (
                "user_db",
                "linux",
                "--pc-corpus",
                "pc-corpus.json",
                Some("replace"),
            ),
            (
                "merged_prefer_user",
                "windows",
                "--pc-corpus",
                "pc-corpus.json",
                Some("merge_prefer_custom"),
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
            ("custom_spec", "macos", "--spec-file"),
            ("user_db", "macos", "--macos-corpus --corpus-mode"),
            ("merged_prefer_user", "linux", "--pc-corpus --corpus-mode"),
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
            // Only the corpus flag listed, not --corpus-mode: still refused.
            let partial = FakeTool::new(&["--pc-corpus", "--macos-corpus"], false);
            if source != "custom_spec" {
                let e = try_create(&root, pinned_vm(&root, source, os), &partial).unwrap_err();
                assert_eq!(
                    e.code.as_deref(),
                    Some("kin_computer_custom_corpus_unsupported")
                );
            }
            // An unknown help text is not proof of support either.
            let unknown = FakeTool {
                flags: None,
                refuse_kvm_macos: false,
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
            .with("target_computer_os", "macos");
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
        let vm = pinned_vm(&root, "user_db", "macos");
        fs::write(
            format!("{root}/data/computer-specs/slots/vm-07/macos-corpus.json"),
            "{}",
        )
        .unwrap();
        let e = try_create(&root, vm.clone(), &tool).unwrap_err();
        assert_eq!(e.code.as_deref(), Some("computer_spec_snapshot_missing"));
        assert!(tool.runs().is_empty());
        // A computer that already exists is still reused (start path of an existing slot).
        let built = FakeTool::new(&[], false);
        try_create(&root, JsObject::new().with("id", "vm-07"), &built).unwrap();
        let (c, argv) = try_create(&root, vm, &tool).unwrap();
        assert!(argv.is_empty() && !c.created);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_kvm_macos_user_spec_is_not_rebuilt_as_linux() {
        let root = scratch("custom-kvm-macos");
        let tool = FakeTool::new(CUSTOM_FLAGS, true);
        let mut vm = pinned_vm(&root, "custom_spec", "macos");
        vm.set("runtime", JsObject::new().with("type", "kvm"));
        let e = try_create(&root, vm, &tool).unwrap_err();
        assert_eq!(e.code.as_deref(), Some("computer_create_failed"));
        let runs = tool.runs();
        assert_eq!(runs.len(), 1, "no silent linux retry");
        assert_eq!(arg(&runs[0], "--os"), Some("macos"));
        let _ = fs::remove_dir_all(&root);
    }

    // ----------------------------------------------------- Codex round 1 (#4563) regressions

    use std::sync::Arc;

    /// A create-path `CreateEnv` around the real [`super::super::source::SlotIdentity`]: host
    /// checks pass or fail on demand (`kernels_ok = false` → `kernel_package_missing`).
    struct ToggleHost {
        kernels_ok: std::sync::atomic::AtomicBool,
        /// Slot ids `ensure_slot_for_provider` registered (an active `slot_identities` row).
        ensured: Mutex<Vec<String>>,
        /// `(id, provider)` of every registration a failed create gave back.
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
        /// A CRAG-capable host: every Claude create preflights both kernel packages.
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

    /// P1-4: every check that can refuse a create runs before the computer is built; a create
    /// that fails anyway leaves no fingerprint directory behind, and a retry under the same id
    /// never reuses an orphan directory (it builds from its own spec, through the flag check).
    #[tokio::test]
    async fn a_failed_create_leaves_no_computer_and_a_retry_builds_its_own() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        let root = scratch("create-rollback");
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let spec = |name: &str, chip: &str, model: &str| {
            serde_json::json!({ "name": name, "os": "macos", "hardware": {
                "model_identifier": model, "model_name": "MacBook Air", "arch": "arm64",
                "chip_brand": chip, "cores_total": 8, "cores_perf": 4, "cores_eff": 4,
                "ram_gb": 16 } })
        };
        let (a, _) = store
            .create_spec(Some("u"), &spec("A", "Apple M2", "Mac14,2"), now)
            .unwrap();
        let (b, _) = store
            .create_spec(Some("u"), &spec("B", "Apple M3", "Mac15,3"), now)
            .unwrap();
        let body = |id: &serde_json::Value| {
            JsObject::new()
                .with("runtime_type", "docker")
                .with("computer_source", "custom_spec")
                .with("computer_spec_id", id.as_str().unwrap())
        };
        let fp = fingerprint_dir(&root, "vm-a-07");
        let slot = jspath::join(&[&root, "vms", "vm-a-07"]);

        // 1. Spec A with a kernel package missing: refused before any computer is built.
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let env = create_env(&root, tool.clone(), false);
        let e = build_slot(&env, body(&a["id"])).await.unwrap_err();
        assert_eq!((e.status, e.code.as_str()), (409, "kernel_package_missing"));
        assert!(
            tool.runs().is_empty(),
            "kin-computer ran before the kernel check"
        );
        assert!(!Path::new(&slot).exists(), "{slot} left behind");

        // 2. Spec A builds a computer, then a later step fails (a collision with a live slot's
        //    hostname): the directory this attempt made is removed again.
        let env = create_env(&root, tool.clone(), true);
        let live = JsObject::new()
            .with("id", "vm-x")
            .with("fingerprint", JsObject::new().with("hostname", "mbp-a1"));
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

        // 3. An orphan directory from an older crash (a complete computer, no record) is never
        //    reused: an old binary is refused for spec B, a new one rebuilds from spec B.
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
        assert_eq!(pinned["model_identifier"], "Mac15,3", "built from spec B");
        assert_eq!(
            built
                .record
                .get("computer_spec_id")
                .and_then(JsValue::as_str),
            b["id"].as_str()
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Round 2 P1-4: a failure after the record write (the guest machine-id) rolls the whole
    /// create back (record, computer, pinned copy), so a retry under the same id succeeds.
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
        // A retry under the same id goes through.
        lc.create(spec(), &factory(&env)).await.unwrap();
        assert!(Path::new(&pinned(&root, id)).exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// Round 2 P1-6: every bin entry of a pinned slot is self-contained: a delete entry whose
    /// copy is missing is refused (entry kept, nothing restored), and a reset entry carries
    /// its own copy, so it restores after the live slot was deleted and purged.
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

        // (a) A delete entry without its computer-spec/ copy: refused, entry kept.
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

        // (b) reset → delete the live slot → purge its entry → restore the reset entry.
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

    /// A lifecycle around the real [`super::super::source::SlotIdentity`] (kin-computer stand-in
    /// `tool`) and the real recycle bin; runtime, exit and PG are stubs.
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

    /// The PG rows a [`RecordingMirror`] holds: upserted and not deleted since.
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

    /// Codex round 3 P1-4: a create whose slot queue refuses it (an exclusive job owns the id)
    /// leaves nothing behind (no record, no PG row, no slot directory, no pinned copy) and the
    /// same id is created once the job is gone.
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

        // An exclusive job (a reset, a kernel install …) owns the id's queue.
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
        // Round 4 P2-1 ①: the queue refused before anything was built, so the slot registry
        // was never touched (no active `slot_identities` row, no counter bump).
        assert!(
            host.ensured.lock().unwrap().is_empty(),
            "slot registry row written by a refused create"
        );
        assert!(tool.runs().is_empty(), "computer built by a refused create");

        // The job ends: the same id is created normally.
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

    /// A PG mirror whose next `upsert` records the row, signals, and never returns: the create
    /// future is parked inside `write`, with the record already on disk.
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

    /// Round 4 P2-1 ②: a create future dropped while it holds the slot queue, after the
    /// computer, the pinned copy and the registry row exist and the record is on disk (parked
    /// inside `write`), leaves nothing behind; the queue moves on and the same id is created.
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
            // Parked inside `write`: everything the create made is there right now.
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

        // The queue is free and the id too: the same create succeeds.
        let vm = create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        assert_eq!(vm.get("id").and_then(JsValue::as_str), Some(id));
        assert!(Path::new(&pinned(&root, id)).exists());
        assert!(mirror.rows.lock().unwrap().contains(id));
        assert_eq!(host.released.lock().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    /// Round 4 P2-2: a dangling `record.json` symlink in a bin entry (or a symlinked `slot/` /
    /// `computer-spec/`) is damage: the restore is refused and the entry kept as it was.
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
        // ① A dangling record link: refused, the link and the rest of the entry kept.
        std::os::unix::fs::symlink(format!("{root}/nowhere.json"), &record).unwrap();
        check("dangling record.json");
        assert!(is_link(&record));
        assert!(Path::new(&format!("{dir}/slot")).is_dir());
        assert!(Path::new(&format!("{dir}/computer-spec/spec.json")).exists());
        // ② A record link to a real record: refused all the same.
        fs::remove_file(&record).unwrap();
        std::os::unix::fs::symlink(&real_record, &record).unwrap();
        check("record.json symlink");
        assert!(is_link(&record));
        // ③ A record that is a directory.
        fs::remove_file(&record).unwrap();
        fs::create_dir(&record).unwrap();
        check("record.json directory");
        fs::remove_dir(&record).unwrap();
        fs::rename(&real_record, &record).unwrap();
        // ④ A symlinked `slot/` or `computer-spec/`.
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
        // Intact again: the restore goes through.
        lc.deps.trash.restore(&entry).unwrap();
        assert!(Path::new(&format!("{root}/vms/{id}.json")).exists());
        assert!(Path::new(&pinned(&root, id)).exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// Codex round 3 P2: a bin entry whose `record.json` cannot be read as a record is damaged:
    /// the restore is refused and the entry stays as it is (with or without a pinned-spec store).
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

    /// Codex round 3 P1-5 ②: a reset that fails after its rebuild and is rolled back leaves the
    /// old tree, record, pinned copy and `<id>-chat.json` as they were and drops its temporary
    /// bin entry; a reset that completes still drops the chat file.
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

        // ② The boot fails and the rollback succeeds: tree, record, pin and chat file all back,
        //    the temporary bin entry gone.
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
        // A reset that completes still drops the chat file.
        reset(lc.clone(), id).await.unwrap();
        assert!(!Path::new(&chat).exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// Codex round 3 P1-5 ①: the boot fails and writing the old record back fails too:
    /// `reset_rollback_failed`, and the bin entry still holds the old record and the pinned copy.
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
        serde_json::json!({ "name": name, "os": "macos", "hardware": {
            "model_identifier": model, "model_name": "MacBook Air", "arch": "arm64",
            "chip_brand": chip, "cores_total": 8, "cores_perf": 4, "cores_eff": 4, "ram_gb": 16 } })
    }

    fn pinned(root: &str, id: &str) -> String {
        format!("{root}/data/computer-specs/slots/{id}/spec.json")
    }

    /// P1-5: a traits reset checks the pinned copy and kin-computer's flags before it tears the
    /// slot down; a refusal is the accurate 409 and the slot is untouched. A rebuild that still
    /// fails puts the old tree back.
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

        // 1. Pinned copy tampered with: 409, nothing torn down, nothing moved.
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

        // 2. kin-computer lost the flags (downgraded binary): 409 before teardown.
        let (lc_old, rt_old) = real_lifecycle(&root, Arc::new(FakeTool::new(&[], false)));
        let e = reset(lc_old).await.unwrap_err();
        assert_eq!(
            (e.status, e.code.as_str()),
            (409, "kin_computer_custom_corpus_unsupported")
        );
        assert_eq!(destroys(&rt_old), 0);
        assert!(fs::read_to_string(&marker).is_ok() && container_computer(&fp).is_some());

        // 3. The rebuild itself fails after the teardown: the old tree comes back.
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
        // The same slot, rebuilt through a binary that lists the flags but exits non-zero.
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
        // 1b. (Round 2) A copy whose digest matches the record but whose content is not a
        //     valid spec (the record's digest rewritten to it): 409 before teardown.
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
        // 4. A step after the record write fails (home seeding): old tree and old record back.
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
        // 5. (Round 2) The boot after the rebuild fails: old tree and old record back too.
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
        // A good reset still works afterwards.
        reset(lc.clone()).await.unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// P1-6: the pinned copy goes with the slot into the recycle bin and comes back on restore
    /// (digest checked); a new slot under the same id pins its own copy; purge leaves nothing.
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

        // A → bin: the pinned copy leaves the store with the slot.
        let va = create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        let entry_a = delete(lc.clone()).await;
        assert!(!Path::new(&pinned(&root, id)).exists(), "pin left behind");
        let in_bin = format!("{root}/vms/.slot-trash/{entry_a}/computer-spec/spec.json");
        assert_eq!(digest(&in_bin), sha(&va));

        // B under the same id: its own copy.
        let vb = create_slot(&lc, &env, id, spec_body(&b["id"]))
            .await
            .unwrap();
        assert_ne!(sha(&va), sha(&vb));
        assert_eq!(digest(&pinned(&root, id)), sha(&vb));
        let entry_b = delete(lc.clone()).await;

        // Restore A: A's copy is back, matching A's record; B's stays in the bin.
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

        // A restore whose copy was tampered with is refused, the slot id stays free.
        let entry_a2 = delete(lc.clone()).await;
        fs::write(
            format!("{root}/vms/.slot-trash/{entry_a2}/computer-spec/spec.json"),
            b"{}",
        )
        .unwrap();
        assert!(lc.deps.trash.restore(&entry_a2).is_err());
        assert!(lc.deps.store.read(id).unwrap().is_none());
        assert!(!Path::new(&pinned(&root, id)).exists());

        // Purge (by hand and by expiry) leaves no copy anywhere.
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

    /// P2-4: a custom spec's preset (locale / timezone / theme) beats the global defaults, an
    /// explicit slot value beats the preset, and a traits reset keeps the effective values.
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
        // A traits reset rebuilds with the same effective values (not `dark` / en_US).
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
        // (The fake binary writes one fixed hostname: one live slot at a time.)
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
        // An explicit slot value beats the preset.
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
        // A spec without a locale preset and a request without one: the global default.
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
        // Builtin slots are as before: no preset, the global fallbacks.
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
}
