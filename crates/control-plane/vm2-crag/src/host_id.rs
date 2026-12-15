//! Host identity derivation, unchanged from Node (`vm/crag-subscription.mjs:73-227`, `:685-742`):
//! the 32 hex digits a host id is derived from (`sha256("crag-host-v1:" + raw)`), sampled from —
//! best first — a configured override file, the lowest permanent NIC MAC, the SMBIOS product
//! UUID, the host machine-id (or the dedicated `/run/crag-host-machine-id` mount inside a
//! container), and last the CPU description. A stored `host_id` always wins over sampling
//! (see [`crate::subscription::HostSubscription::device_identity`]).

use crate::js;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const HOST_DOMAIN: &str = "crag-host-v1:";
pub const MAC_DOMAIN: &str = "crag-host-mac-v1:";
pub const DMI_DOMAIN: &str = "crag-host-dmi-v1:";
pub const CPU_DOMAIN: &str = "crag-host-cpu-v1:";
pub const NET_DIRECTORY: &str = "/sys/class/net";
pub const DMI_UUID_FILE: &str = "/sys/class/dmi/id/product_uuid";
pub const CPU_INFO_FILE: &str = "/proc/cpuinfo";
pub const HOST_ID_MOUNT: &str = "/run/crag-host-machine-id";

fn sha_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// `hostIdFromRaw(raw)`.
pub fn host_id_from_raw(raw: &str) -> String {
    sha_hex(&format!("{HOST_DOMAIN}{raw}"))
}

/// `formatDeviceUuid(raw)` (raw = 32 hex digits).
pub fn format_device_uuid(raw: &str) -> String {
    let at = |a: usize, b: usize| raw.get(a..b).unwrap_or("");
    format!(
        "{}-{}-{}-{}-{}",
        at(0, 8),
        at(8, 12),
        at(12, 16),
        at(16, 20),
        raw.get(20..).unwrap_or("")
    )
}

fn is_hex32(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn all_same(s: &str, c: u8) -> bool {
    !s.is_empty() && s.bytes().all(|b| b == c)
}

/// `/^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/` (lower-case input).
pub fn is_lower_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(c),
        })
}

/// JS `String.prototype.trim`.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(js::is_js_space)
}

/// `normalizeDeviceUuid(input)`: any case, dashes or not; never all-zero / all-f.
pub fn normalize_device_uuid(input: &str) -> Option<String> {
    let raw: String = js_trim(input).to_lowercase().replace('-', "");
    if !is_hex32(&raw) || all_same(&raw, b'0') || all_same(&raw, b'f') {
        return None;
    }
    Some(format_device_uuid(&raw))
}

/// `uuidToHostId(uuid)`.
pub fn uuid_to_host_id(uuid: &str) -> Option<String> {
    normalize_device_uuid(uuid).map(|n| host_id_from_raw(&n.replace('-', "")))
}

/// `defaultCragHostIdFile(env)`.
pub fn default_host_id_file(env_override: Option<&str>, mount_exists: bool) -> Option<PathBuf> {
    if let Some(f) = env_override.filter(|f| !f.is_empty()) {
        return Some(PathBuf::from(f));
    }
    mount_exists.then(|| PathBuf::from(HOST_ID_MOUNT))
}

fn read_text_lossy(p: &Path) -> Option<String> {
    std::fs::read(p)
        .ok()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// `macDeviceRaw(netDirectory)`.
pub fn mac_device_raw(net_directory: &Path) -> Option<String> {
    let names = std::fs::read_dir(net_directory).ok()?;
    let mut best: Option<String> = None;
    for ent in names.flatten() {
        let base = net_directory.join(ent.file_name());
        // fs.existsSync follows the `device` symlink.
        if std::fs::metadata(base.join("device")).is_err() {
            continue;
        }
        let Some(assign) = read_text_lossy(&base.join("addr_assign_type")) else {
            continue;
        };
        if js_trim(&assign) != "0" {
            continue;
        }
        let Some(addr) = read_text_lossy(&base.join("address")) else {
            continue;
        };
        let mac = js_trim(&addr).to_lowercase();
        if !is_mac(&mac) || mac == "00:00:00:00:00:00" {
            continue;
        }
        let first = u8::from_str_radix(&mac[0..2], 16).unwrap_or(1);
        if first & 1 == 1 {
            continue;
        }
        if best.as_ref().is_none_or(|b| mac < *b) {
            best = Some(mac);
        }
    }
    let best = best?;
    Some(sha_hex(&format!("{MAC_DOMAIN}{best}"))[..32].to_string())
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

/// `dmiDeviceRaw(file)`.
pub fn dmi_device_raw(file: &Path) -> Option<String> {
    let raw = js_trim(&read_text_lossy(file)?).to_lowercase();
    if !is_lower_uuid(&raw) {
        return None;
    }
    let flat = raw.replace('-', "");
    if all_same(&flat, b'0') || all_same(&flat, b'f') {
        return None;
    }
    Some(sha_hex(&format!("{DMI_DOMAIN}{flat}"))[..32].to_string())
}

/// JS default sort order on strings (UTF-16 code units).
pub fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// `cpuDeviceRaw(file)`.
pub fn cpu_device_raw(file: &Path) -> Option<String> {
    let text = read_text_lossy(file)?;
    let mut stable: Vec<String> = Vec::new();
    let mut processors = 0u64;
    for line in text.split('\n') {
        let mut parts = line.split(':');
        let raw_key = parts.next().unwrap_or("");
        let rest: Vec<&str> = parts.collect();
        let key = js_trim(raw_key).to_lowercase();
        let joined = rest.join(":");
        let value = js_trim(&joined);
        if key == "processor" {
            processors += 1;
            continue;
        }
        if value.is_empty() {
            continue;
        }
        if matches!(
            key.as_str(),
            "model name" | "vendor_id" | "physical id" | "cpu cores"
        ) {
            stable.push(format!("{key}={value}"));
        }
    }
    if stable.is_empty() || processors == 0 {
        return None;
    }
    let mut unique: Vec<String> = Vec::new();
    for s in stable {
        if !unique.contains(&s) {
            unique.push(s);
        }
    }
    unique.sort_by(|a, b| utf16_cmp(a, b));
    Some(sha_hex(&format!("{CPU_DOMAIN}{processors}\n{}", unique.join("\n")))[..32].to_string())
}

/// Normalize a machine-id text read by `machineIdRaw` (trimmed, lower-cased, dashes of a UUID
/// shape removed; 32 hex, not all-0 / all-f).
pub fn machine_id_from_text(text: &str) -> Option<String> {
    let mut raw = js_trim(text).to_lowercase();
    if is_lower_uuid(&raw) {
        raw = raw.replace('-', "");
    }
    if !is_hex32(&raw) || all_same(&raw, b'0') || all_same(&raw, b'f') {
        return None;
    }
    Some(raw)
}

/// Where identity may be sampled from (injectable so tests can describe a machine).
#[derive(Clone, Debug)]
pub struct IdentitySources {
    /// `machineIdFile` (one or more): when set, the only sources (`override`).
    pub machine_id_files: Option<Vec<PathBuf>>,
    pub net_directory: PathBuf,
    pub dmi_uuid_file: PathBuf,
    pub cpu_info_file: PathBuf,
    /// `HOST_ID_MOUNT`.
    pub host_id_mount: PathBuf,
    /// `/etc/machine-id`, `/var/lib/dbus/machine-id`.
    pub native_machine_ids: Vec<PathBuf>,
    /// `isContainerized()`.
    pub containerized: bool,
}

impl IdentitySources {
    /// Production defaults (`createCragSubscription` defaults + `defaultCragHostIdFile()`).
    pub fn system() -> Self {
        let mount = PathBuf::from(HOST_ID_MOUNT);
        let env_file = std::env::var("KIN_CRAG_HOST_ID_FILE").ok();
        let override_file = default_host_id_file(env_file.as_deref(), mount.exists());
        Self {
            machine_id_files: override_file.map(|f| vec![f]),
            net_directory: PathBuf::from(NET_DIRECTORY),
            dmi_uuid_file: PathBuf::from(DMI_UUID_FILE),
            cpu_info_file: PathBuf::from(CPU_INFO_FILE),
            host_id_mount: mount,
            native_machine_ids: vec![
                PathBuf::from("/etc/machine-id"),
                PathBuf::from("/var/lib/dbus/machine-id"),
            ],
            containerized: is_containerized(),
        }
    }
}

/// `isContainerized()`.
pub fn is_containerized() -> bool {
    std::env::var_os("container").is_some_and(|v| !v.is_empty())
        || [
            "/.dockerenv",
            "/run/.containerenv",
            "/run/systemd/container",
        ]
        .iter()
        .any(|f| Path::new(f).exists())
}

/// The kind of a sampled source (`identity_source`).
pub type SourceKind = &'static str;
