use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::jscompat_local::path as jspath;
use crate::kind::is_valid_slot_username;

use super::super::workstation::{is_hostname, is_machine_id};
use super::{is_rfc4122_uuid, js_str};

pub fn fingerprint_dir(project_root: &str, vm_id: &str) -> String {
    jspath::join(&[project_root, "vms", vm_id, "kvm", "fingerprint"])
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
