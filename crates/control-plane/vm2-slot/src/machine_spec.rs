//! The machine part of a new slot record — `vm/machine-spec.mjs` (2.0.148.2):
//! `normalizeVmConfig` (:217), the override checks of `validateVmConfigPatch`
//! (:262, the three keys a create may override), `resolveMachineSpec` (:377)
//! and its random identity (`randomSmbios` :134, `randomMac` :329,
//! `randomSerial` :335, `randomDiskSerial` :342).
//!
//! The random draws go through [`MachineRandom`] so a test can feed the
//! values a Node run drew; the assembly (keys, order, formats, validation
//! texts) is golden-tested through the create route (`golden_s6b_create`).

use crate::jscompat_local::json::{JsObject, JsValue, js_trim};

pub const VM_MEMORY_OPTIONS: [&str; 9] =
    ["256m", "512m", "1g", "1536m", "2g", "3g", "4g", "8g", "16g"];
pub const VM_KERNELS: [&str; 5] = [
    "ubuntu-24.04",
    "debian-12",
    "archlinux",
    "fedora-41",
    "crag-debian13",
];
pub const VM_CPU_MODELS: [&str; 6] = [
    "host",
    "qemu64",
    "Skylake-Client-v4",
    "Cascadelake-Server-v5",
    "EPYC-v4",
    "Haswell-noTSX-IBRS",
];
pub const VM_DISK_GB_MIN: f64 = 1.0;
pub const VM_DISK_GB_MAX: f64 = 200.0;
const SERIAL_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// `SMBIOS_CATALOG` (manufacturer, product, version, family).
pub const SMBIOS_CATALOG: [[&str; 4]; 18] = [
    ["Dell Inc.", "OptiPlex 7090", "1.0", "OptiPlex"],
    ["Dell Inc.", "Latitude 5440", "1.0", "Latitude"],
    ["Dell Inc.", "XPS 15 9530", "1.0", "XPS"],
    [
        "LENOVO",
        "ThinkPad T14 Gen 3",
        "ThinkPad T14 Gen 3",
        "ThinkPad T14 Gen 3",
    ],
    [
        "LENOVO",
        "ThinkPad X1 Carbon Gen 11",
        "ThinkPad X1 Carbon Gen 11",
        "ThinkPad X1 Carbon Gen 11",
    ],
    [
        "HP",
        "HP EliteBook 840 G8",
        "1.0",
        "103C_5336AN HP EliteBook",
    ],
    ["HP", "HP ProBook 450 G9", "1.0", "103C_5336AN HP ProBook"],
    [
        "ASUSTeK COMPUTER INC.",
        "ExpertBook B1502CBA",
        "1.0",
        "ExpertBook",
    ],
    ["Acer", "TravelMate P215-54", "V1.0", "TravelMate"],
    ["Framework", "Laptop 13", "1.0", "Laptop"],
    [
        "Micro-Star International Co. Ltd.",
        "Modern 15 A11MU",
        "1.0",
        "Modern",
    ],
    ["GIGABYTE", "AERO 16 YE5", "1.0", "AERO"],
    ["Dell Inc.", "Precision 3560", "1.0", "Precision"],
    ["Dell Inc.", "Inspiron 15 3520", "1.0", "Inspiron"],
    [
        "LENOVO",
        "ThinkCentre M70q Gen 3",
        "ThinkCentre M70q Gen 3",
        "ThinkCentre M70q",
    ],
    [
        "HP",
        "HP EliteDesk 800 G6",
        "1.0",
        "103C_53307F HP EliteDesk",
    ],
    [
        "ASUSTeK COMPUTER INC.",
        "VivoBook 15 X1502ZA",
        "1.0",
        "VivoBook",
    ],
    ["Acer", "Veriton N4670G", "V1.0", "Veriton"],
];

/// The random draws of a machine identity.
pub trait MachineRandom: Send + Sync {
    /// `crypto.randomInt(n)`.
    fn int_below(&self, n: usize) -> usize;
    /// `crypto.randomBytes(n)`.
    fn bytes(&self, n: usize) -> Vec<u8>;
    /// `crypto.randomUUID()`.
    fn uuid(&self) -> String;
}

/// `/dev/urandom`.
pub struct SystemRandom;

impl MachineRandom for SystemRandom {
    fn int_below(&self, n: usize) -> usize {
        if n <= 1 {
            return 0;
        }
        // Rejection sampling over u32 (unbiased like crypto.randomInt).
        let limit = u32::MAX - (u32::MAX % n as u32);
        loop {
            let b = crate::util::random_bytes(4).unwrap_or_else(|_| vec![0; 4]);
            let v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            if v < limit {
                return (v % n as u32) as usize;
            }
        }
    }
    fn bytes(&self, n: usize) -> Vec<u8> {
        crate::util::random_bytes(n).unwrap_or_else(|_| vec![0; n])
    }
    fn uuid(&self) -> String {
        crate::lifecycle::power::uuid_v4()
    }
}

/// `invalid_machine` (400) with Node's message.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidMachine(pub String);

fn is_int_in_range(v: Option<&JsValue>, min: f64, max: f64) -> bool {
    matches!(v, Some(JsValue::Number(n)) if n.fract() == 0.0 && *n >= min && *n <= max)
}

fn lower_trim(v: Option<&JsValue>) -> String {
    let s = match v {
        Some(v) if v.truthy() => v.to_js_string(),
        _ => String::new(),
    };
    js_trim(&s).to_lowercase()
}

fn memory_ok(v: Option<&JsValue>) -> bool {
    VM_MEMORY_OPTIONS.contains(&lower_trim(v).as_str())
}

fn mac_oui_ok(v: Option<&JsValue>) -> bool {
    let s = match v {
        Some(v) if v.truthy() => v.to_js_string(),
        _ => String::new(),
    };
    let raw = js_trim(&s);
    let b = raw.as_bytes();
    if b.len() != 8 || b[2] != b':' || b[5] != b':' {
        return false;
    }
    let hex = [&raw[0..2], &raw[3..5], &raw[6..8]];
    if !hex.iter().all(|h| h.bytes().all(|c| c.is_ascii_hexdigit())) {
        return false;
    }
    u8::from_str_radix(hex[0], 16).is_ok_and(|first| first & 1 == 0)
}

fn normalize_kernel_value(v: Option<&JsValue>) -> String {
    match v {
        Some(JsValue::String(s)) => {
            let raw = js_trim(s);
            if raw == "debian-13" {
                "crag-debian13".into()
            } else {
                raw.to_string()
            }
        }
        _ => String::new(),
    }
}

/// `routing.vm.default_computer_os` when absent or legacy/invalid.
pub const DEFAULT_COMPUTER_OS: &str = "linux";

/// 3-OS emulation is retired: only `"linux"` is valid (`None` otherwise).
pub fn normalize_computer_os(raw: Option<&str>) -> Option<&'static str> {
    match js_trim(raw?).to_lowercase().as_str() {
        "linux" => Some("linux"),
        _ => None,
    }
}

/// Legacy compatibility helper for reading persisted `vms/*.json`, `routing.json`, and
/// exported packages: maps `"linux"` and retired 3-OS values (`macos`/`darwin`/`windows`/
/// `win32`/`auto`) to `"linux"`, returning `None` for unrecognized values.
pub fn coerce_legacy_computer_os(raw: Option<&str>) -> Option<&'static str> {
    match js_trim(raw?).to_lowercase().as_str() {
        "linux" | "macos" | "darwin" | "windows" | "win32" | "auto" => Some("linux"),
        _ => None,
    }
}

/// Concrete computer system → `machine_profile.os_family` (locked to `"linux"`).
pub fn computer_os_family(_os: &str) -> &'static str {
    "linux"
}

/// `machine_profile.os_family` → concrete computer system (locked to `"linux"`).
pub fn computer_os_of_family(_family: &str) -> &'static str {
    "linux"
}

/// The fields of `normalizeVmConfig(routing.vm)` a create reads.
#[derive(Clone, Debug, PartialEq)]
pub struct VmConfig {
    pub default_runtime: String,
    /// `routing.vm.default_computer_os` (locked to `"linux"`).
    pub default_computer_os: String,
    pub default_kernel: String,
    pub memory: String,
    pub vcpus: f64,
    pub disk_gb: f64,
    pub cpu_model: String,
    pub mac_oui: String,
}

/// `normalizeVmConfig(raw)` (Claude platform).
pub fn normalize_vm_config(raw: Option<&JsValue>) -> VmConfig {
    let src = raw
        .and_then(JsValue::as_object)
        .cloned()
        .unwrap_or_default();
    let kernel = normalize_kernel_value(src.get("default_kernel"));
    VmConfig {
        default_runtime: match src.get("default_runtime").and_then(JsValue::as_str) {
            Some(r @ ("docker" | "kvm")) => r.to_string(),
            _ => "docker".into(),
        },
        default_computer_os: coerce_legacy_computer_os(
            src.get("default_computer_os").and_then(JsValue::as_str),
        )
        .unwrap_or(DEFAULT_COMPUTER_OS)
        .into(),
        default_kernel: if VM_KERNELS.contains(&kernel.as_str()) {
            kernel
        } else {
            "ubuntu-24.04".into()
        },
        memory: if memory_ok(src.get("memory")) {
            lower_trim(src.get("memory"))
        } else {
            "512m".into()
        },
        vcpus: if is_int_in_range(src.get("vcpus"), 1.0, 16.0) {
            src.get("vcpus").and_then(JsValue::as_f64).unwrap_or(2.0)
        } else {
            2.0
        },
        disk_gb: if is_int_in_range(src.get("disk_gb"), VM_DISK_GB_MIN, VM_DISK_GB_MAX) {
            src.get("disk_gb").and_then(JsValue::as_f64).unwrap_or(1.0)
        } else {
            1.0
        },
        cpu_model: match src.get("cpu_model").and_then(JsValue::as_str) {
            Some(m) if VM_CPU_MODELS.contains(&m) => m.to_string(),
            _ => "host".into(),
        },
        mac_oui: if mac_oui_ok(src.get("mac_oui")) {
            lower_trim(src.get("mac_oui"))
        } else {
            "52:54:00".into()
        },
    }
}

fn mac_of(oui: &str, r: &dyn MachineRandom) -> String {
    let tail: Vec<String> = r.bytes(3).iter().map(|b| format!("{b:02x}")).collect();
    format!("{oui}:{}", tail.join(":"))
}

fn serial_of(r: &dyn MachineRandom) -> String {
    let n = 7 + r.int_below(4);
    (0..n)
        .map(|_| SERIAL_ALPHABET[r.int_below(SERIAL_ALPHABET.len())] as char)
        .collect()
}

fn disk_serial_of(r: &dyn MachineRandom) -> String {
    let s = format!("KIN{}", hex::encode(r.bytes(8)));
    s.chars().take(20).collect()
}

/// `resolveMachineSpec({ config, overrides, runtime })` (no account tier on create).
pub fn resolve_machine_spec(
    config: &VmConfig,
    overrides: Option<&JsValue>,
    runtime: &str,
    r: &dyn MachineRandom,
) -> Result<JsObject, InvalidMachine> {
    let mut base = config.clone();
    let mut docker_cpus: Option<f64> = None;
    match overrides {
        None | Some(JsValue::Null) => {}
        Some(JsValue::Object(o)) => {
            if o.contains_key("docker_cpus") {
                if runtime == "kvm" {
                    return Err(InvalidMachine(
                        "docker_cpus is only supported for Docker slots; use vcpus for KVM".into(),
                    ));
                }
                let mut wrap = JsObject::new();
                wrap.set("machine", JsValue::Object(o.clone()));
                docker_cpus = Some(
                    crate::capacity::slot_docker_cpus(&JsValue::Object(wrap)).map_err(|_| {
                        InvalidMachine(
                            "docker_cpus must be 0 (unlimited) or a number from 0.01 to 16".into(),
                        )
                    })?,
                );
            }
            if o.contains_key("memory") && !memory_ok(o.get("memory")) {
                return Err(InvalidMachine(format!(
                    "memory 必须是 {}",
                    VM_MEMORY_OPTIONS.join("、")
                )));
            }
            if o.contains_key("vcpus") && !is_int_in_range(o.get("vcpus"), 1.0, 16.0) {
                return Err(InvalidMachine("vcpus 必须是 1 到 16 的整数".into()));
            }
            if o.contains_key("disk_gb")
                && !is_int_in_range(o.get("disk_gb"), VM_DISK_GB_MIN, VM_DISK_GB_MAX)
            {
                return Err(InvalidMachine("disk_gb 必须是 1 到 200 的整数".into()));
            }
            if o.contains_key("memory") {
                // String(patch.memory).trim().toLowerCase()
                base.memory = js_trim(
                    &o.get("memory")
                        .map(JsValue::to_js_string)
                        .unwrap_or_default(),
                )
                .to_lowercase();
            }
            if let Some(v) = o.get("vcpus").and_then(JsValue::as_f64) {
                base.vcpus = v;
            }
            if let Some(v) = o.get("disk_gb").and_then(JsValue::as_f64) {
                base.disk_gb = v;
            }
        }
        Some(_) => return Err(InvalidMachine("machine 必须是对象".into())),
    }
    base.disk_gb = base.disk_gb.max(VM_DISK_GB_MIN);
    let brand = SMBIOS_CATALOG[r.int_below(SMBIOS_CATALOG.len())];
    let mut m = JsObject::new();
    m.set("memory", base.memory.as_str());
    if let Some(c) = docker_cpus {
        m.set("docker_cpus", c);
    }
    m.set("vcpus", base.vcpus);
    m.set("disk_gb", base.disk_gb);
    m.set("cpu_model", base.cpu_model.as_str());
    m.set("mac", mac_of(&base.mac_oui, r));
    let mut smbios = JsObject::new();
    smbios.set("manufacturer", brand[0]);
    smbios.set("product", brand[1]);
    smbios.set("version", brand[2]);
    smbios.set("family", brand[3]);
    smbios.set("serial", serial_of(r));
    smbios.set("uuid", r.uuid());
    m.set("smbios", smbios);
    m.set("disk_serial", disk_serial_of(r));
    Ok(m)
}

/// `ensureSlotSmbios(vm)`: fill a missing manufacturer / product / family with one catalog row,
/// keeping an existing serial and uuid. `true` when the record changed.
pub fn ensure_slot_smbios(vm: &mut JsObject, r: &dyn MachineRandom) -> bool {
    if !vm.get("id").is_some_and(JsValue::truthy) {
        return false;
    }
    let mut machine = match vm.get("machine") {
        Some(JsValue::Object(o)) => o.clone(),
        _ => JsObject::new(),
    };
    let current = match machine.get("smbios") {
        Some(JsValue::Object(o)) => o.clone(),
        _ => JsObject::new(),
    };
    let has = |k: &str| current.get(k).is_some_and(JsValue::truthy);
    if has("manufacturer") && has("product") && has("family") {
        return false;
    }
    let brand = SMBIOS_CATALOG[r.int_below(SMBIOS_CATALOG.len())];
    let mut smbios = JsObject::new();
    smbios.set("manufacturer", brand[0]);
    smbios.set("product", brand[1]);
    smbios.set("version", brand[2]);
    smbios.set("family", brand[3]);
    match current.get("serial").filter(|v| v.truthy()) {
        Some(v) => smbios.set("serial", v.clone()),
        None => smbios.set("serial", serial_of(r)),
    }
    match current.get("uuid").filter(|v| v.truthy()) {
        Some(v) => smbios.set("uuid", v.clone()),
        None => smbios.set("uuid", r.uuid()),
    }
    machine.set("smbios", smbios);
    vm.set("machine", machine);
    true
}

/// `regenerateMachineIdentity(machine)` (machine-spec.mjs:422): sizing kept, new
/// MAC (old OUI when valid), SMBIOS row/serial/uuid and disk serial. Draw order
/// as Node: catalog row, MAC bytes, serial, uuid, disk serial.
pub fn regenerate_machine_identity(machine: Option<&JsValue>, r: &dyn MachineRandom) -> JsObject {
    let mut base = match machine {
        Some(JsValue::Object(o)) => o.clone(),
        _ => JsObject::new(),
    };
    let mac = base
        .get("mac")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    // `/^([0-9a-f]{2}:){2}[0-9a-f]{2}/i.exec(mac)?.[0]?.toLowerCase()`
    let old_oui = mac
        .get(..8)
        .filter(|p| {
            let b = p.as_bytes();
            b[2] == b':'
                && b[5] == b':'
                && [0usize, 1, 3, 4, 6, 7]
                    .iter()
                    .all(|&i| b[i].is_ascii_hexdigit())
        })
        .map(str::to_lowercase);
    let oui = match old_oui {
        Some(o) if mac_oui_ok(Some(&JsValue::from(o.as_str()))) => o,
        _ => "52:54:00".to_string(),
    };
    let brand = SMBIOS_CATALOG[r.int_below(SMBIOS_CATALOG.len())];
    base.set("mac", mac_of(&oui, r));
    let mut smbios = JsObject::new();
    smbios.set("manufacturer", brand[0]);
    smbios.set("product", brand[1]);
    smbios.set("version", brand[2]);
    smbios.set("family", brand[3]);
    smbios.set("serial", serial_of(r));
    smbios.set("uuid", r.uuid());
    base.set("smbios", smbios);
    base.set("disk_serial", disk_serial_of(r));
    base
}
