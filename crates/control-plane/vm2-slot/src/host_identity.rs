//! CRAG host identity derivation — port of the pure parts of
//! `vm/crag-subscription.mjs:73-227,685-835` (`hostIdFromRaw`,
//! `normalizeDeviceUuid`, `formatDeviceUuid`, `uuidToHostId`, `macDeviceRaw`,
//! `dmiDeviceRaw`, `cpuDeviceRaw`, `machineIdRaw` normalisation and the
//! `deviceIdentity` source order).
//!
//! The host id is the identity the paid host subscription is bound to
//! (`<KIN_DATA_DIR|P/src/data>/crag-subscription/public/host_id`). A stored id
//! always wins; hardware is sampled only on a first install, best source first:
//! explicit file (`KIN_CRAG_HOST_ID_FILE` or the `/run/crag-host-machine-id`
//! mount), else NIC MAC → DMI product UUID → machine-id (or the mount when
//! containerised) → CPU digest. The Rust control plane must land on the same
//! id as Node on the same machine, or the host subscription stops matching.
//!
//! File-safety checks of `load()` (owner, mode, nlink, read-only mount
//! detection) belong to the driver layer; here the sources are read as plain
//! files so the derivation can be tested against Node on synthetic trees.

use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

pub const HOST_DOMAIN: &str = "crag-host-v1:";
pub const MAC_DOMAIN: &str = "crag-host-mac-v1:";
pub const DMI_DOMAIN: &str = "crag-host-dmi-v1:";
pub const CPU_DOMAIN: &str = "crag-host-cpu-v1:";
pub const HOST_ID_MOUNT: &str = "/run/crag-host-machine-id";
pub const NET_DIRECTORY: &str = "/sys/class/net";
pub const DMI_UUID_FILE: &str = "/sys/class/dmi/id/product_uuid";
pub const CPU_INFO_FILE: &str = "/proc/cpuinfo";

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

fn is_hex32(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn placeholder(s: &str) -> bool {
    s.bytes().all(|b| b == b'0') || s.bytes().all(|b| b == b'f')
}

/// `hostIdFromRaw(raw)` = sha256(`crag-host-v1:` + raw) hex.
pub fn host_id_from_raw(raw: &str) -> String {
    sha256_hex(&format!("{HOST_DOMAIN}{raw}"))
}

/// `formatDeviceUuid(raw32)`.
pub fn format_device_uuid(raw: &str) -> String {
    format!(
        "{}-{}-{}-{}-{}",
        &raw[0..8],
        &raw[8..12],
        &raw[12..16],
        &raw[16..20],
        &raw[20..]
    )
}

/// `normalizeDeviceUuid(input)`: any case, dashes optional; zero/ff placeholders rejected.
pub fn normalize_device_uuid(input: &str) -> Option<String> {
    let raw = input.trim().to_lowercase().replace('-', "");
    (is_hex32(&raw) && !placeholder(&raw)).then(|| format_device_uuid(&raw))
}

/// `uuidToHostId(uuid)`.
pub fn uuid_to_host_id(uuid: &str) -> Option<String> {
    normalize_device_uuid(uuid).map(|u| host_id_from_raw(&u.replace('-', "")))
}

fn read_trim(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// `macDeviceRaw(netDirectory)`: lowest permanent unicast MAC of a NIC with a device.
pub fn mac_device_raw(net_dir: &Path) -> Option<String> {
    let mut best: Option<String> = None;
    for e in fs::read_dir(net_dir).ok()?.filter_map(|e| e.ok()) {
        let base = e.path();
        if !base.join("device").exists() {
            continue;
        }
        if read_trim(&base.join("addr_assign_type")).as_deref() != Some("0") {
            continue;
        }
        let Some(mac) = read_trim(&base.join("address")).map(|m| m.to_lowercase()) else {
            continue;
        };
        let ok = mac.len() == 17
            && mac.split(':').count() == 6
            && mac
                .split(':')
                .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()));
        if !ok || mac == "00:00:00:00:00:00" {
            continue;
        }
        if u8::from_str_radix(&mac[0..2], 16).unwrap_or(1) & 1 == 1 {
            continue;
        }
        if best.as_ref().is_none_or(|b| mac < *b) {
            best = Some(mac);
        }
    }
    best.map(|m| sha256_hex(&format!("{MAC_DOMAIN}{m}"))[..32].to_string())
}

/// `dmiDeviceRaw(file)`: SMBIOS product UUID, hashed into the DMI domain.
pub fn dmi_device_raw(file: &Path) -> Option<String> {
    let raw = read_trim(file)?.to_lowercase();
    let parts: Vec<&str> = raw.split('-').collect();
    let shape = [8, 4, 4, 4, 12];
    if parts.len() != 5
        || parts.iter().zip(shape).any(|(p, n)| {
            p.len() != n
                || !p
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    {
        return None;
    }
    let flat = raw.replace('-', "");
    if placeholder(&flat) {
        return None;
    }
    Some(sha256_hex(&format!("{DMI_DOMAIN}{flat}"))[..32].to_string())
}

/// `cpuDeviceRaw(file)`: processor count + stable `/proc/cpuinfo` fields.
pub fn cpu_device_raw(file: &Path) -> Option<String> {
    let text = fs::read_to_string(file).ok()?;
    let mut stable: Vec<String> = Vec::new();
    let mut processors = 0u32;
    for line in text.split('\n') {
        let mut it = line.split(':');
        let key = it.next().unwrap_or("").trim().to_lowercase();
        let value = it.collect::<Vec<_>>().join(":").trim().to_string();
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
    stable.sort();
    stable.dedup();
    Some(sha256_hex(&format!("{CPU_DOMAIN}{processors}\n{}", stable.join("\n")))[..32].to_string())
}

/// `machineIdRaw` normalisation (after the file is read): 32 hex (UUID dashes allowed).
pub fn machine_id_raw(text: &str) -> Option<String> {
    let mut raw = text.trim().to_lowercase();
    let dashed: Vec<&str> = raw.split('-').collect();
    if dashed.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(&dashed)
            .all(|(n, p)| p.len() == *n)
    {
        raw = raw.replace('-', "");
    }
    (is_hex32(&raw) && !placeholder(&raw)).then_some(raw)
}

/// Where the identity may be sampled from (`candidateRaws`).
#[derive(Clone, Debug, Default)]
pub struct HostSources {
    /// `KIN_CRAG_HOST_ID_FILE`, or the mount when present (`defaultCragHostIdFile`).
    pub override_files: Vec<String>,
    pub net_dir: String,
    pub dmi_file: String,
    pub cpu_file: String,
    /// Whether the mount exists or the process is containerised.
    pub use_mount: bool,
}

impl HostSources {
    /// Defaults of a host process (`createCragSubscription` arguments).
    pub fn system(kin_crag_host_id_file: Option<&str>) -> Self {
        let override_files = match kin_crag_host_id_file {
            Some(f) if !f.is_empty() => vec![f.to_string()],
            _ if Path::new(HOST_ID_MOUNT).exists() => vec![HOST_ID_MOUNT.to_string()],
            _ => Vec::new(),
        };
        let containerised = std::env::var_os("container").is_some()
            || [
                "/.dockerenv",
                "/run/.containerenv",
                "/run/systemd/container",
            ]
            .iter()
            .any(|f| Path::new(f).exists());
        Self {
            override_files,
            net_dir: NET_DIRECTORY.into(),
            dmi_file: DMI_UUID_FILE.into(),
            cpu_file: CPU_INFO_FILE.into(),
            use_mount: Path::new(HOST_ID_MOUNT).exists() || containerised,
        }
    }
}

/// `(source, raw)` candidates, best first; `None` entries are unusable sources.
pub fn candidate_raws(src: &HostSources) -> Vec<(&'static str, Option<String>)> {
    if !src.override_files.is_empty() {
        return src
            .override_files
            .iter()
            .map(|f| {
                (
                    "override",
                    fs::read_to_string(f).ok().and_then(|t| machine_id_raw(&t)),
                )
            })
            .collect();
    }
    let mut out = vec![
        ("mac", mac_device_raw(Path::new(&src.net_dir))),
        ("dmi", dmi_device_raw(Path::new(&src.dmi_file))),
    ];
    if src.use_mount {
        out.push((
            "mount",
            fs::read_to_string(HOST_ID_MOUNT)
                .ok()
                .and_then(|t| machine_id_raw(&t)),
        ));
    } else {
        for f in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
            out.push((
                "machine-id",
                fs::read_to_string(f).ok().and_then(|t| machine_id_raw(&t)),
            ));
        }
    }
    out.push(("cpu", cpu_device_raw(Path::new(&src.cpu_file))));
    out
}

/// A resolved identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostIdentity {
    pub host_id: String,
    pub uuid: Option<String>,
    pub source: &'static str,
}

/// `deviceIdentity()` minus storage checks: a stored id wins (its stored
/// `device_uuid` is kept only when it derives that id); otherwise the first
/// usable source decides. `None` = `crag_subscription_host_identity_unavailable`.
pub fn device_identity(
    stored_host_id: Option<&str>,
    stored_uuid: Option<&str>,
    src: &HostSources,
) -> Option<HostIdentity> {
    let sources: Vec<(&'static str, String)> = candidate_raws(src)
        .into_iter()
        .filter_map(|(s, r)| r.map(|r| (s, r)))
        .collect();
    if let Some(saved) = stored_host_id.filter(|s| !s.is_empty()) {
        if sources.is_empty() {
            return None;
        }
        let uuid = stored_uuid
            .filter(|u| {
                normalize_device_uuid(u).as_deref() == Some(*u)
                    && uuid_to_host_id(u).as_deref() == Some(saved)
            })
            .map(str::to_string)
            .or_else(|| {
                sources
                    .iter()
                    .find(|(_, r)| host_id_from_raw(r) == saved)
                    .map(|(_, r)| format_device_uuid(r))
            });
        return Some(HostIdentity {
            host_id: saved.to_string(),
            uuid,
            source: "saved",
        });
    }
    let (source, raw) = sources.into_iter().next()?;
    Some(HostIdentity {
        host_id: host_id_from_raw(&raw),
        uuid: Some(format_device_uuid(&raw)),
        source,
    })
}
