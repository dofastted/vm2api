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
    pub created: bool,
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
/// symlinks untouched.
pub fn normalize_fingerprint_modes(path: &str) {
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
        if let Ok(rd) = fs::read_dir(path) {
            for e in rd.flatten() {
                normalize_fingerprint_modes(&jspath::join(&[
                    path,
                    &e.file_name().to_string_lossy(),
                ]));
            }
        }
        return;
    }
    if st.is_file() && st.permissions().mode() & 0o777 != 0o644 {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o644));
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
    /// `None` = detect (KVM) / `any` (Docker).
    pub cpu_vendor: Option<String>,
    pub username: String,
    pub taken_usernames: Option<Vec<String>>,
    pub telemetry: bool,
    pub force: bool,
}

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
    let bin = ce.tool.bin();
    if !ce.tool.exists() {
        return Err(ComputerError::new(
            Some("computer_service_missing"),
            SERVICE_MISSING_MESSAGE,
        ));
    }
    if Path::new(&dir).exists() {
        rm_rf(&dir);
    }
    fs::create_dir_all(&dir).map_err(|e| ComputerError::new(None, e.to_string()))?;
    let mut argv: Vec<String> = vec![
        bin,
        "create".into(),
        "--runtime".into(),
        runtime.clone(),
        format!("--vm-id={seed}"),
        "--out".into(),
        dir.clone(),
    ];
    if os != "linux" {
        argv.push("--os".into());
        argv.push(os.clone());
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
        Some(f) => js_trim(f).to_lowercase(),
        None if os == "linux" => "debian".into(),
        None => String::new(),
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
    let flags = ce.tool.create_flags();
    let (argv, dropped) = filter_computer_create_argv(&argv, flags.as_ref());
    if !dropped.is_empty() {
        tracing_warn(&seed, &dropped);
    }
    if let Err(detail) = ce.tool.run(&argv, if kvm { 120_000 } else { 180_000 }) {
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
    ensure_computer_dir(
        &ComputerDirOpts {
            seed_id: id.clone(),
            out_dir: fingerprint_dir(project_root, &id),
            runtime: if kvm { "kvm" } else { "docker" }.into(),
            os: "linux".into(),
            os_family: Some("debian".into()),
            // `validTimezone(tz)` = `String(tz || '')`.
            tz: js_str(tz),
            // `String(… ?? '').trim()`.
            locale: js_trim(&super::profile::string_nullish(locale)).to_string(),
            cpu_vendor: opts.cpu_vendor.clone(),
            // `String(username ?? '').trim()` then the slot-user check.
            username: super::profile::string_nullish(username),
            taken_usernames: opts.taken.map(|t| t.username.iter().cloned().collect()),
            telemetry,
            force: false,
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
    ce: &ComputerEnv<'_>,
) -> Result<(JsObject, Computer, Vec<String>), ComputerError> {
    let (computer, argv) = ensure_slot_computer(
        project_root,
        vm,
        &SlotComputerOpts {
            cpu_vendor,
            taken: Some(taken),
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
