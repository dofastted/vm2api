use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::env::SlotEnv;
use crate::jscompat_local::json::{JsValue, js_trim};

pub const MAX_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
/// kin-computer reads at most 200 profiles from one corpus file.
pub const MAX_PROFILES_PER_DB: usize = 200;
pub const MAX_SHARED_DB_ENTRIES: usize = 3 * MAX_PROFILES_PER_DB;
pub const MAX_SHARED_SPECS: usize = 100;
pub const MAX_DEPTH: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputerSource {
    Builtin,
    Synthetic,
    UserDb,
    MergedPreferUser,
    CustomSpec,
}

impl ComputerSource {
    pub fn parse(raw: &str) -> Option<Self> {
        match js_trim(raw) {
            "builtin" => Some(Self::Builtin),
            "synthetic" | "algorithm" => Some(Self::Synthetic),
            "user_db" => Some(Self::UserDb),
            "merged_prefer_user" => Some(Self::MergedPreferUser),
            "custom_spec" => Some(Self::CustomSpec),
            "shared_db" => Some(Self::UserDb),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Synthetic => "synthetic",
            Self::UserDb => "user_db",
            Self::MergedPreferUser => "merged_prefer_user",
            Self::CustomSpec => "custom_spec",
        }
    }

    pub fn corpus_mode(self) -> Option<&'static str> {
        match self {
            Self::UserDb => Some("replace"),
            Self::MergedPreferUser => Some("merge_prefer_custom"),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceRequest {
    pub source: ComputerSource,
    pub db_id: Option<String>,
    pub spec_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpecError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    pub path: Option<String>,
}

impl SpecError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            path: None,
        }
    }

    fn at(mut self, path: &str) -> Self {
        self.path = Some(path.to_string());
        self
    }

    fn not_found() -> Self {
        Self::new(404, "not_found", "规格或真机库不存在")
    }
}

impl std::fmt::Display for SpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

const SECRET_KEYS: [&str; 19] = [
    "api_key",
    "apikey",
    "token",
    "access_token",
    "refresh_token",
    "id_token",
    "auth_token",
    "password",
    "passwd",
    "passphrase",
    "secret",
    "secret_key",
    "client_secret",
    "cookie",
    "cookies",
    "set_cookie",
    "authorization",
    "proxy_authorization",
    "private_key",
];

pub const IDENTIFIER_KEYS: [&str; 41] = [
    "serial",
    "serial_number",
    "serial_number_12",
    "serialnumber",
    "mlb",
    "mlb_serial_17",
    "uuid",
    "hardware_uuid",
    "platform_uuid",
    "ioplatformuuid",
    "ioplatformserialnumber",
    "io_platform_uuid",
    "io_platform_serial_number",
    "provisioning_udid",
    "udid",
    "machine_id",
    "guest_machine_id",
    "en0_mac",
    "mac",
    "mac_address",
    "macaddress",
    "secondary_mac",
    "rom",
    "rom_hex",
    "ssd_serial",
    "disk_serial",
    "chassis_serial",
    "baseboard_serial",
    "board_serial",
    "sys_serial",
    "system_serial",
    "cpu_serial",
    "asset_tag",
    "username",
    "user_name",
    "full_name",
    "hostname",
    "host_name",
    "local_hostname",
    "computer_name",
    "home_dir",
];
const IDENTIFIER_SUFFIXES: [&str; 8] = [
    "_serial",
    "_serial_number",
    "_uuid",
    "_udid",
    "_mac",
    "_mac_address",
    "_hostname",
    "_username",
];

static SECRET_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:^|[^A-Za-z0-9])sk-(?:ant|proj)-",
        r"|(?:^|[^A-Za-z0-9])sk-[A-Za-z0-9_-]{6,}",
        r"|(?:^|[^A-Za-z0-9])(?:gh[pousr]_[A-Za-z0-9]{6,}|github_pat_[A-Za-z0-9_]{6,})",
        r"|(?i:\bbearer\s+)[A-Za-z0-9._~+/=-]{6,}",
        r"|(?i:socks(?:4a?|5h?)://)[^\s@]*:[^\s@]*@",
        r"|(?i:https?://)[^\s@]*:[^\s@]*@",
        r"|-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
    ))
    .expect("static secret regex")
});
static SAFE_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9 _.()-]{1,40}$").expect("static regex"));
static UUID_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}")
        .expect("static regex")
});
/// Hex-bounded 6-byte MAC (mixed `:`/`-`) so `-`-prefixed strings cannot bypass; 3-byte OUIs never match.
static FULL_MAC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^0-9A-Fa-f])(?:[0-9A-Fa-f]{2}[:-]){5}[0-9A-Fa-f]{2}(?:$|[^0-9A-Fa-f])")
        .expect("static regex")
});
static ENV_HEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_.-]{0,63}$").expect("static regex"));
static VIRT_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)qemu|kvm|bochs|seabios|virtual|vmware|vbox|parallels|\bxen\b|hyper-v|innotek|docker",
    )
    .expect("static regex")
});
const PLACEHOLDERS: [&str; 33] = [
    "",
    "-",
    "--",
    "---",
    "none",
    "null",
    "n/a",
    "na",
    "not specified",
    "not available",
    "not applicable",
    "unknown",
    "default",
    "default string",
    "system serial number",
    "system product name",
    "system manufacturer",
    "system version",
    "chassis serial number",
    "chassis version",
    "base board serial number",
    "base board product name",
    "base board version",
    "fill by oem",
    "oem",
    "sku",
    "00000000",
    "0000000000",
    "123456789",
    "ffffffff",
    "no asset tag",
    "asset tag",
    "to be filled by o.e.m.",
];
const PLACEHOLDER_PREFIXES: [&str; 4] =
    ["to be filled", "filled by o.e.m", "fill by oem", "no asset"];
pub const REDACTED: &str = "<redacted>";

pub fn normalize_key(k: &str) -> String {
    let chars: Vec<char> = k.trim().chars().collect();
    let mut out = String::with_capacity(chars.len() + 4);
    let mut sep = false;
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
            if prev.is_ascii_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_ascii_uppercase() && next_lower)
            {
                sep = true;
            }
        }
        for c in c.to_lowercase() {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                if sep && !out.is_empty() {
                    out.push('_');
                }
                sep = false;
                out.push(c);
            } else {
                sep = true;
            }
        }
    }
    out
}

fn sensitive_key(k: &str) -> bool {
    let n = normalize_key(k);
    SECRET_KEYS
        .iter()
        .any(|s| n == *s || n.ends_with(&format!("_{s}")))
}

pub fn is_identifier_key(k: &str) -> bool {
    let n = normalize_key(k);
    IDENTIFIER_KEYS.contains(&n.as_str())
        || n.starts_with("serial")
        || IDENTIFIER_SUFFIXES.iter().any(|s| n.ends_with(s))
}

fn secret_value(s: &str) -> bool {
    SECRET_VALUE.is_match(s)
}

/// Maps credential keys to `<redacted>` and other refused keys to `<key>` so errors never echo secrets or identifiers.
pub fn key_label(k: &str) -> String {
    if sensitive_key(k) || secret_value(k) || credential_assignment(k) {
        REDACTED.to_string()
    } else if has_fixed_identifier(k)
        || !printable(k)
        || VIRT_MARKER.is_match(k)
        || is_placeholder(k)
    {
        "<key>".to_string()
    } else if SAFE_KEY.is_match(k) {
        k.to_string()
    } else {
        "<key>".to_string()
    }
}

fn assignment_head(s: &str) -> Option<&str> {
    s.split_once('=').map(|(head, _)| head.trim())
}

fn credential_assignment(s: &str) -> bool {
    assignment_head(s).is_some_and(|h| ENV_HEAD.is_match(h) && sensitive_key(h))
}

fn inspect_text(s: &str, path: &str) -> Result<(), SpecError> {
    if secret_value(s) || credential_assignment(s) {
        return Err(secret_error(path));
    }
    if assignment_head(s).is_some_and(forbidden_env_key) {
        return Err(forbidden_error(path));
    }
    Ok(())
}

fn join_key(path: &str, label: &str) -> String {
    if path.is_empty() {
        label.to_string()
    } else {
        format!("{path}.{label}")
    }
}

fn forbidden_env_key(k: &str) -> bool {
    super::projection::FORBIDDEN_PRESET_ENV_KEYS.contains(&k.trim().to_ascii_uppercase().as_str())
}

fn forbidden_error(path: &str) -> SpecError {
    SpecError::new(
        400,
        "forbidden_preset_env_key",
        "包含禁止写入槽位预设的环境变量键，整批已拒收",
    )
    .at(path)
}

pub fn inspect(v: &Value, path: &str) -> Result<(), SpecError> {
    inspect_at(v, path, 1)
}

fn inspect_at(v: &Value, path: &str, depth: usize) -> Result<(), SpecError> {
    if depth > MAX_DEPTH {
        return Err(
            SpecError::new(400, "too_deep", format!("JSON 嵌套超过 {MAX_DEPTH} 层")).at(path),
        );
    }
    match v {
        Value::String(s) => inspect_text(s, path),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                inspect_at(item, &format!("{path}[{i}]"), depth + 1)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (k, item) in map {
                // Check credential keys before forbidden env keys (e.g. ANTHROPIC_API_KEY is both) and never echo the key.
                if sensitive_key(k) || secret_value(k) {
                    return Err(secret_error(&join_key(path, REDACTED)));
                }
                if forbidden_env_key(k) {
                    return Err(forbidden_error(&join_key(path, &key_label(k))));
                }
                // Object keys (e.g. dimm_parts vendors) reach SMBIOS text, so scan them like string values.
                inspect_text(k, &join_key(path, REDACTED))?;
                inspect_at(item, &join_key(path, &key_label(k)), depth + 1)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn secret_error(path: &str) -> SpecError {
    SpecError::new(
        400,
        "secret_detected",
        "检测到疑似密钥或凭证，整批已拒收且未保存。请删除后再提交。",
    )
    .at(path)
}

fn is_placeholder(s: &str) -> bool {
    let f = s.trim().to_lowercase();
    PLACEHOLDERS.contains(&f.as_str()) || PLACEHOLDER_PREFIXES.iter().any(|p| f.starts_with(p))
}

fn has_fixed_identifier(s: &str) -> bool {
    FULL_MAC.is_match(s) || UUID_TEXT.is_match(s)
}

fn check_key_text(k: &str, path: &str) -> Result<(), String> {
    if FULL_MAC.is_match(k) || UUID_TEXT.is_match(k) {
        return Err(format!(
            "{path} 的键名含完整 MAC 地址或 UUID；这类标识每槽派生，不能固定"
        ));
    }
    if !printable(k) {
        return Err(format!("{path} 的键名含控制字符"));
    }
    if VIRT_MARKER.is_match(k) {
        return Err(format!(
            "{path} 的键名含虚拟化标记（如 QEMU / VMware / Virtual）"
        ));
    }
    Ok(())
}

fn check_strings(v: &Value, path: &str, placeholders: bool) -> Result<(), String> {
    match v {
        Value::String(s) => {
            if FULL_MAC.is_match(s) {
                return Err(format!(
                    "{path} 含完整 MAC 地址；只能填 3 字节 MAC 前缀，其余每槽派生"
                ));
            }
            if UUID_TEXT.is_match(s) {
                return Err(format!("{path} 含 UUID；UUID 每槽派生，不能固定"));
            }
            if !printable(s) {
                return Err(format!("{path} 含控制字符"));
            }
            if s.chars().count() > 256 {
                return Err(format!("{path} 超过 256 个字符"));
            }
            if VIRT_MARKER.is_match(s) {
                return Err(format!("{path} 含虚拟化标记（如 QEMU / VMware / Virtual）"));
            }
            if placeholders && is_placeholder(s) {
                return Err(format!("{path} 为空或是占位值"));
            }
            Ok(())
        }
        Value::Array(items) => items
            .iter()
            .enumerate()
            .try_for_each(|(i, x)| check_strings(x, &format!("{path}[{i}]"), placeholders)),
        Value::Object(map) => map.iter().try_for_each(|(k, x)| {
            check_key_text(k, path)?;
            check_strings(x, &join_key(path, &key_label(k)), placeholders)
        }),
        _ => Ok(()),
    }
}

#[derive(Clone, Copy)]
enum F {
    Str(usize),
    Int(f64, f64),
    Bool,
    StrList(usize, usize),
    IntList(f64, f64, usize),
    Obj(&'static [(&'static str, F)]),
    ObjOrNull(&'static [(&'static str, F)]),
    ObjList(&'static [(&'static str, F)], usize),
    StrMap(usize, usize),
}

const MAC_CORES: &[(&str, F)] = &[
    ("total", F::Int(0.0, 64.0)),
    ("perf", F::Int(0.0, 64.0)),
    ("eff", F::Int(0.0, 64.0)),
];
const MAC_DISPLAY: &[(&str, F)] = &[
    ("name", F::Str(64)),
    ("type", F::Str(96)),
    ("resolution", F::Str(64)),
];
const MAC_GPU: &[(&str, F)] = &[
    ("name", F::Str(96)),
    ("vram", F::Str(32)),
    ("vendor", F::Str(32)),
    ("device_id", F::Str(16)),
];
const MAC_PROFILE: &[(&str, F)] = &[
    ("model_identifier", F::Str(32)),
    ("arch", F::Str(8)),
    ("model_name", F::Str(64)),
    ("marketing_name", F::Str(96)),
    ("board_id", F::Str(64)),
    ("target_type", F::Str(32)),
    ("soc", F::Str(32)),
    ("chip_id", F::Str(16)),
    ("kernel_soc", F::Str(32)),
    ("chip_brand", F::Str(96)),
    ("cores", F::Obj(MAC_CORES)),
    ("threads", F::Int(1.0, 128.0)),
    ("gpu_cores", F::Int(1.0, 128.0)),
    ("ram_options_gb", F::IntList(8.0, 192.0, 16)),
    ("memory_type", F::Str(32)),
    ("memory_vendors", F::StrList(32, 32)),
    ("memory_speed", F::Str(32)),
    ("ssd_models", F::StrList(32, 64)),
    ("ssd_revision", F::Str(32)),
    ("display", F::ObjOrNull(MAC_DISPLAY)),
    ("battery", F::Bool),
    ("en0", F::Str(16)),
    ("min_macos", F::Str(16)),
    ("boot_rom_version", F::Str(96)),
    ("smc_version", F::Str(96)),
    ("bridge_model", F::Str(32)),
    ("plant_codes", F::StrList(32, 8)),
    ("mlb_board_codes", F::StrList(32, 8)),
    ("ssn_config_codes", F::StrList(32, 8)),
    ("mfg_years", F::IntList(2010.0, 2035.0, 2)),
    ("cpu_name", F::Str(96)),
    ("cpu_speed", F::Str(32)),
    ("cpu_family", F::Int(0.0, 255.0)),
    ("cpu_model", F::Int(0.0, 255.0)),
    ("cpu_stepping", F::Int(0.0, 15.0)),
    ("cpu_cur_mhz", F::Int(800.0, 6000.0)),
    ("cpu_max_mhz", F::Int(800.0, 6000.0)),
    ("l2_per_core_kb", F::Int(64.0, 4096.0)),
    ("l3_mb", F::Int(1.0, 256.0)),
    ("socket", F::Str(64)),
    ("dimm_slots", F::Int(1.0, 12.0)),
    ("dimm_parts", F::StrMap(8, 64)),
    ("gpu", F::Obj(MAC_GPU)),
];

const MAC_VERSION: &[(&str, F)] = &[
    ("product_version", F::Str(16)),
    ("build_version", F::Str(16)),
    ("marketing", F::Str(32)),
    ("darwin_release", F::Str(16)),
    ("xnu", F::Str(64)),
    ("kernel_date", F::Str(64)),
    ("ios_support_version", F::Str(16)),
    ("copyright", F::Str(64)),
    ("firmware_arm64", F::Str(64)),
    ("os_loader_arm64", F::Str(64)),
    ("firmware_x64", F::Str(96)),
    ("os_loader_x64", F::Str(64)),
    ("ibridge", F::Str(64)),
    ("weight", F::Int(1.0, 100.0)),
];
const MAC_ARCH_WEIGHTS: &[(&str, F)] =
    &[("arm64", F::Int(0.0, 1000.0)), ("x64", F::Int(0.0, 1000.0))];

const PC_BIOS: &[(&str, F)] = &[
    ("Vendor", F::Str(64)),
    ("Version", F::Str(64)),
    ("Release Date", F::Str(32)),
    ("BIOS Revision", F::Str(16)),
];
const PC_SYSTEM: &[(&str, F)] = &[
    ("Manufacturer", F::Str(64)),
    ("Product Name", F::Str(96)),
    ("Version", F::Str(64)),
    ("SKU Number", F::Str(64)),
    ("Family", F::Str(64)),
];
const PC_BASEBOARD: &[(&str, F)] = &[
    ("Manufacturer", F::Str(64)),
    ("Product Name", F::Str(64)),
    ("Version", F::Str(64)),
    ("Location In Chassis", F::Str(64)),
];
const PC_CHASSIS: &[(&str, F)] = &[
    ("Manufacturer", F::Str(64)),
    ("Type", F::Str(64)),
    ("Version", F::Str(64)),
    ("SKU Number", F::Str(64)),
];
const PC_PROCESSOR: &[(&str, F)] = &[
    ("Socket Designation", F::Str(64)),
    ("Manufacturer", F::Str(64)),
    ("Version", F::Str(96)),
    ("Part Number", F::Str(64)),
    ("cpu_family_num", F::Int(0.0, 255.0)),
    ("cpu_model_num", F::Int(0.0, 255.0)),
    ("cpu_stepping_num", F::Int(0.0, 15.0)),
    ("core_count_num", F::Int(1.0, 64.0)),
    ("thread_count_num", F::Int(1.0, 128.0)),
    ("max_speed_mhz", F::Int(400.0, 7000.0)),
    ("current_speed_mhz", F::Int(400.0, 7000.0)),
    ("cpuid_vendor", F::Str(16)),
    ("cpu_model_id", F::Str(96)),
];
const PC_MEM_DEVICE: &[(&str, F)] = &[
    ("Size", F::Str(16)),
    ("Locator", F::Str(32)),
    ("Bank Locator", F::Str(32)),
    ("Type", F::Str(16)),
    ("Speed", F::Str(32)),
    ("Manufacturer", F::Str(64)),
    ("Part Number", F::Str(64)),
];
const PC_DISK_HINT: &[(&str, F)] = &[
    ("bus", F::Str(16)),
    ("model", F::Str(64)),
    ("firmware", F::Str(32)),
];
const PC_ACPI: &[(&str, F)] = &[("oem_id", F::Str(8)), ("oem_table_id", F::Str(16))];
const PC_KERNEL: &[(&str, F)] = &[
    ("release", F::Str(64)),
    ("version", F::Str(160)),
    ("proc_mid", F::Str(256)),
];
const PC_OS_RELEASE: &[(&str, F)] = &[
    ("id", F::Str(32)),
    ("name", F::Str(64)),
    ("version_id", F::Str(32)),
    ("version", F::Str(64)),
    ("version_codename", F::Str(32)),
    ("pretty_name", F::Str(96)),
    ("id_like", F::Str(64)),
    ("home_url", F::Str(128)),
];

const PC_PROFILE: &[(&str, F)] = &[
    ("profile_id", F::Str(160)),
    ("category", F::Str(32)),
    ("vendor_key", F::Str(32)),
    ("smbios_version", F::Str(8)),
    ("bios", F::Obj(PC_BIOS)),
    ("system", F::Obj(PC_SYSTEM)),
    ("baseboard", F::Obj(PC_BASEBOARD)),
    ("chassis", F::Obj(PC_CHASSIS)),
    ("processor", F::Obj(PC_PROCESSOR)),
    ("mem_array_max_gb", F::Int(4.0, 4096.0)),
    ("mem_devices", F::ObjList(PC_MEM_DEVICE, 16)),
    ("disk_hint", F::Obj(PC_DISK_HINT)),
    ("acpi", F::Obj(PC_ACPI)),
    ("kernel_profile", F::Obj(PC_KERNEL)),
    ("os_release", F::Obj(PC_OS_RELEASE)),
];

const SPEC_MAC_HW: &[(&str, F)] = &[
    ("model_identifier", F::Str(32)),
    ("model_name", F::Str(64)),
    ("marketing_name", F::Str(96)),
    ("arch", F::Str(8)),
    ("chip_brand", F::Str(96)),
    ("cores_total", F::Int(1.0, 128.0)),
    ("cores_perf", F::Int(0.0, 128.0)),
    ("cores_eff", F::Int(0.0, 128.0)),
    ("threads", F::Int(1.0, 256.0)),
    ("ram_gb", F::Int(1.0, 1024.0)),
    ("ssd_model", F::Str(64)),
    ("macos_version", F::Str(16)),
    ("macos_build", F::Str(16)),
    ("min_macos", F::Str(16)),
    ("board_id", F::Str(64)),
    ("boot_rom_version", F::Str(96)),
];

const SPEC_PC_HW: &[(&str, F)] = &[
    ("manufacturer", F::Str(64)),
    ("product_name", F::Str(96)),
    ("family", F::Str(64)),
    ("version", F::Str(64)),
    ("sku", F::Str(64)),
    ("bios_vendor", F::Str(64)),
    ("bios_version", F::Str(64)),
    ("bios_date", F::Str(32)),
    ("board_manufacturer", F::Str(64)),
    ("board_product", F::Str(64)),
    ("chassis_type", F::Str(64)),
    ("cpu_model", F::Str(96)),
    ("cpuid_vendor", F::Str(16)),
    ("cores", F::Int(1.0, 256.0)),
    ("threads", F::Int(1.0, 512.0)),
    ("ram_gb", F::Int(1.0, 4096.0)),
    ("disk_model", F::Str(64)),
];

const SPEC_PRESET: &[(&str, F)] = &[
    ("theme", F::Str(8)),
    ("locale", F::Str(16)),
    ("timezone", F::Str(64)),
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dropped {
    pub stripped: BTreeMap<String, usize>,
    pub ignored: BTreeMap<String, usize>,
    pub ouis: Vec<String>,
}

impl Dropped {
    fn note(&mut self, key: &str, v: &Value) {
        let n = normalize_key(key);
        if is_identifier_key(key) {
            let label = if SAFE_KEY.is_match(&n) {
                n.clone()
            } else {
                "<key>".to_string()
            };
            *self.stripped.entry(label).or_default() += 1;
            if n == "mac" || n.ends_with("_mac") || n.contains("mac_address") {
                if let Some(o) = v.as_str().and_then(oui_of_mac) {
                    if !self.ouis.contains(&o) {
                        self.ouis.push(o);
                    }
                }
            }
        } else {
            *self.ignored.entry(key_label(key)).or_default() += 1;
        }
    }

    fn merge(&mut self, other: Dropped) {
        for (k, n) in other.stripped {
            *self.stripped.entry(k).or_default() += n;
        }
        for (k, n) in other.ignored {
            *self.ignored.entry(k).or_default() += n;
        }
        for o in other.ouis {
            if !self.ouis.contains(&o) {
                self.ouis.push(o);
            }
        }
    }
}

fn printable(s: &str) -> bool {
    !s.chars().any(|c| (c as u32) < 0x20 || c == '\u{7f}')
}

fn rebuild_obj(
    schema: &[(&str, F)],
    src: &Map<String, Value>,
    path: &str,
    d: &mut Dropped,
) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for (k, v) in src {
        match schema.iter().find(|(n, _)| *n == k) {
            Some((_, f)) => {
                if v.is_null() {
                    continue;
                }
                let p = format!("{path}.{k}");
                out.insert(k.clone(), rebuild_val(*f, v, &p, d)?);
            }
            None => d.note(k, v),
        }
    }
    Ok(out)
}

fn rebuild_val(f: F, v: &Value, path: &str, d: &mut Dropped) -> Result<Value, String> {
    let int_ok = |n: f64, lo: f64, hi: f64| n.is_finite() && n.fract() == 0.0 && n >= lo && n <= hi;
    match f {
        F::Str(max) => {
            let s = v.as_str().ok_or_else(|| format!("{path} 应为字符串"))?;
            let t = s.trim();
            if t.chars().count() > max {
                return Err(format!("{path} 超过 {max} 个字符"));
            }
            if !printable(t) {
                return Err(format!("{path} 含控制字符"));
            }
            Ok(Value::String(t.to_string()))
        }
        F::Int(lo, hi) => match v.as_f64() {
            Some(n) if int_ok(n, lo, hi) => Ok(json!(n as i64)),
            _ => Err(format!("{path} 应为 {lo}–{hi} 的整数")),
        },
        F::Bool => v
            .as_bool()
            .map(Value::Bool)
            .ok_or_else(|| format!("{path} 应为布尔值")),
        F::StrList(max_items, max_len) => {
            let arr = v.as_array().ok_or_else(|| format!("{path} 应为数组"))?;
            if arr.len() > max_items {
                return Err(format!("{path} 最多 {max_items} 项"));
            }
            arr.iter()
                .enumerate()
                .map(|(i, x)| rebuild_val(F::Str(max_len), x, &format!("{path}[{i}]"), d))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array)
        }
        F::IntList(lo, hi, max_items) => {
            let arr = v.as_array().ok_or_else(|| format!("{path} 应为数组"))?;
            if arr.len() > max_items {
                return Err(format!("{path} 最多 {max_items} 项"));
            }
            arr.iter()
                .enumerate()
                .map(|(i, x)| rebuild_val(F::Int(lo, hi), x, &format!("{path}[{i}]"), d))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array)
        }
        F::Obj(schema) => {
            let o = v.as_object().ok_or_else(|| format!("{path} 应为对象"))?;
            rebuild_obj(schema, o, path, d).map(Value::Object)
        }
        F::ObjOrNull(schema) => match v {
            Value::Null => Ok(Value::Null),
            Value::Object(o) => rebuild_obj(schema, o, path, d).map(Value::Object),
            _ => Err(format!("{path} 应为对象或 null")),
        },
        F::ObjList(schema, max_items) => {
            let arr = v.as_array().ok_or_else(|| format!("{path} 应为数组"))?;
            if arr.len() > max_items {
                return Err(format!("{path} 最多 {max_items} 项"));
            }
            let mut out = Vec::with_capacity(arr.len());
            for (i, x) in arr.iter().enumerate() {
                let p = format!("{path}[{i}]");
                let o = x.as_object().ok_or_else(|| format!("{p} 应为对象"))?;
                out.push(Value::Object(rebuild_obj(schema, o, &p, d)?));
            }
            Ok(Value::Array(out))
        }
        F::StrMap(max_items, max_len) => {
            let o = v.as_object().ok_or_else(|| format!("{path} 应为对象"))?;
            if o.len() > max_items {
                return Err(format!("{path} 最多 {max_items} 项"));
            }
            let mut out = Map::new();
            for (k, x) in o {
                if is_identifier_key(k) {
                    d.note(k, x);
                    continue;
                }
                if k.chars().count() > 32 || is_placeholder(k) {
                    return Err(format!("{path} 的键名无效"));
                }
                check_key_text(k, path)?;
                out.insert(
                    k.clone(),
                    rebuild_val(F::Str(max_len), x, &join_key(path, &key_label(k)), d)?,
                );
            }
            Ok(Value::Object(out))
        }
    }
}

fn nonempty_str(o: &Map<String, Value>, k: &str) -> bool {
    o.get(k)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

static MODEL_IDENTIFIER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z]{3,16}[0-9]{1,3},[0-9]{1,3}$").expect("static regex"));
static X64_PART: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:i[0-9]|W)-\w+").expect("static regex"));
static MIN_MACOS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{2}(?:\.[0-9]{1,2}){0,2}$").expect("static regex"));
static DARWIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{2}\.[0-9]{1,2}\.[0-9]{1,2}$").expect("static regex"));
static DIMM_SIZE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[0-9]+\s*(?:GB|MB)").expect("static regex"));

static BASE34_3: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9A-HJ-NP-Za-hj-np-z]{3}$").expect("static regex"));
static BASE34_4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9A-HJ-NP-Za-hj-np-z]{4}$").expect("static regex"));
static HEX4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9A-Fa-f]{4}$").expect("static regex"));
static SOC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z][0-9A-Z]{2,15}$").expect("static regex"));

pub const BUNDLED_MACOS_RELEASES: [(&str, &str, &str, &str); 3] = [
    ("15.8.2", "24H232", "24.6.0", "Sequoia"),
    ("15.7.3", "24G419", "24.6.0", "Sequoia"),
    ("14.8.4", "23J319", "23.6.0", "Sonoma"),
];

/// Structural arch consistency check without embedding a real Apple OEM hardware catalog.
fn bundled_arch_conflict(model_identifier: &str, arch: &str) -> Option<String> {
    let is_arm_id = model_identifier.starts_with("Mac")
        && model_identifier
            .as_bytes()
            .get(3)
            .is_some_and(u8::is_ascii_digit);
    let is_x64_legacy = model_identifier.starts_with("iMac")
        || model_identifier.starts_with("MacPro")
        || model_identifier.starts_with("Macmini8,")
        || model_identifier.starts_with("MacBookPro16,");
    if is_arm_id && arch == "x64" {
        return Some(format!(
            "型号标识 {model_identifier} 为 Apple Silicon 格式，与所填 x64 冲突"
        ));
    }
    if is_x64_legacy && arch == "arm64" {
        return Some(format!(
            "型号标识 {model_identifier} 为 Intel 架构格式，与所填 arm64 冲突"
        ));
    }
    None
}

pub fn effective_min_macos<'a>(
    model_identifier: &str,
    arch: &str,
    chip_brand: Option<&str>,
    model_name: Option<&str>,
    explicit: Option<&'a str>,
) -> &'a str {
    if let Some(m) = explicit.filter(|m| !m.is_empty()) {
        return m;
    }
    if model_identifier.starts_with("Mac16,") {
        return "15.1";
    }
    if matches!(model_identifier, "Mac15,12" | "Mac15,13") {
        return "14.3";
    }
    if model_identifier.starts_with("Mac15,") {
        return "14.1";
    }
    if model_identifier.starts_with("iMac20,") {
        return "10.15.6";
    }
    if model_identifier.starts_with("MacPro") && arch == "x64" {
        return "10.15.1";
    }
    if model_identifier.starts_with("MacBookPro") && arch == "x64" {
        return "10.15.1";
    }
    if model_identifier.starts_with("iMac") && arch == "x64" {
        return "10.15.6";
    }
    if arch == "arm64" {
        if let Some(b) = chip_brand {
            if b.contains("M4") {
                return "15.1";
            }
            if b.contains("M3") {
                return "14.1";
            }
            if b.contains("M2") {
                return "12.4";
            }
        }
        if model_name == Some("Mac Studio") {
            return "13.4";
        }
        if model_name == Some("Mac mini") {
            return "13.2";
        }
        return "14.1";
    }
    if let Some(b) = chip_brand {
        if b.contains("Xeon") {
            return "10.15.1";
        }
        if b.contains("-10") {
            return "10.15.6";
        }
    }
    if model_name == Some("iMac") {
        return "10.15.6";
    }
    "10.14"
}

fn check_mac_profile(p: &Map<String, Value>, path: &str) -> Result<(), String> {
    let text = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("");
    let int = |o: Option<&Value>| o.and_then(Value::as_i64);
    if !MODEL_IDENTIFIER.is_match(text("model_identifier")) {
        return Err(format!(
            "{path}.model_identifier 应形如 Mac14,2 / MacBookPro18,3"
        ));
    }
    let arch = text("arch");
    if !matches!(arch, "arm64" | "x64") {
        return Err(format!("{path}.arch 应为 arm64 或 x64"));
    }
    if let Some(m) = bundled_arch_conflict(text("model_identifier"), arch) {
        return Err(format!("{path}.arch：{m}"));
    }
    for k in ["model_name", "marketing_name", "chip_brand"] {
        if !nonempty_str(p, k) {
            return Err(format!("{path}.{k} 必填"));
        }
    }
    if !MAC_CHASSIS_NAMES.contains(&text("model_name")) {
        return Err(format!(
            "{path}.model_name 应为 {}",
            MAC_CHASSIS_NAMES.join(" / ")
        ));
    }
    let cores = p.get("cores");
    let (total, perf, eff) = (
        int(cores.and_then(|c| c.get("total"))),
        int(cores.and_then(|c| c.get("perf"))),
        int(cores.and_then(|c| c.get("eff"))),
    );
    let (Some(total), Some(perf), Some(eff)) = (total, perf, eff) else {
        return Err(format!("{path}.cores 需要 total、perf、eff 三项"));
    };
    if !(2..=64).contains(&total) || perf < 1 || perf + eff != total {
        return Err(format!(
            "{path}.cores：总核数 2–64，性能核至少 1 个，且性能核 + 能效核 = 总核数"
        ));
    }
    let Some(threads) = int(p.get("threads")) else {
        return Err(format!("{path}.threads 必填"));
    };
    if threads < total || threads > 2 * total {
        return Err(format!("{path}.threads 应在总核数与其 2 倍之间"));
    }
    if arch == "arm64" {
        if !text("chip_brand").starts_with("Apple M") {
            return Err(format!(
                "{path}.chip_brand：arm64 机型应为 Apple M 系列芯片"
            ));
        }
        if eff < 1 {
            return Err(format!("{path}.cores：Apple 芯片至少有 1 个能效核"));
        }
        if p.contains_key("smc_version")
            && p.contains_key("boot_rom_version")
            && text("smc_version") != text("boot_rom_version")
        {
            return Err(format!(
                "{path}.smc_version 在 Apple 芯片上应等于 boot_rom_version"
            ));
        }
    } else {
        if !X64_PART.is_match(text("chip_brand")) {
            return Err(format!(
                "{path}.chip_brand：x64 机型应写明 Intel Core iN-xxxx 或 Xeon W-xxxx 型号"
            ));
        }
        if let (Some(max), Some(cur)) = (int(p.get("cpu_max_mhz")), int(p.get("cpu_cur_mhz"))) {
            if max < cur {
                return Err(format!("{path}.cpu_max_mhz 不能小于 cpu_cur_mhz"));
            }
        }
    }
    for k in ["ram_options_gb", "ssd_models"] {
        if !p
            .get(k)
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            return Err(format!("{path}.{k} 至少一项"));
        }
    }
    for (i, m) in p["ssd_models"].as_array().into_iter().flatten().enumerate() {
        if !MAC_SSD.is_match(m.as_str().unwrap_or("")) {
            return Err(format!(
                "{path}.ssd_models[{i}] 应为 Apple AP0256–AP4096 部件，如 APPLE SSD AP0512Z"
            ));
        }
    }
    let list_ok = |k: &str, re: Option<&Regex>| {
        p.get(k).and_then(Value::as_array).is_none_or(|a| {
            !a.is_empty()
                && re.is_none_or(|re| a.iter().all(|x| re.is_match(x.as_str().unwrap_or(""))))
        })
    };
    for (k, re) in [
        ("memory_vendors", None),
        ("plant_codes", Some(&*BASE34_3)),
        ("mlb_board_codes", Some(&*BASE34_4)),
        ("ssn_config_codes", Some(&*BASE34_4)),
    ] {
        if !list_ok(k, re) {
            return Err(format!("{path}.{k} 为空或格式不对"));
        }
    }
    if let Some(y) = p.get("mfg_years").and_then(Value::as_array) {
        if y.len() != 2 || y[0].as_i64() > y[1].as_i64() {
            return Err(format!("{path}.mfg_years 应为 [起始年, 结束年]"));
        }
    }
    if p.get("en0").is_some() && !matches!(text("en0"), "wifi" | "ethernet") {
        return Err(format!("{path}.en0 应为 wifi 或 ethernet"));
    }
    if p.get("chip_id").is_some() && !HEX4.is_match(text("chip_id")) {
        return Err(format!("{path}.chip_id 应为 4 位十六进制"));
    }
    for k in ["soc", "kernel_soc"] {
        if p.get(k).is_some() && !SOC.is_match(text(k)) {
            return Err(format!("{path}.{k} 应形如 T8112"));
        }
    }
    if p.get("min_macos").is_some() && !MIN_MACOS.is_match(text("min_macos")) {
        return Err(format!("{path}.min_macos 应形如 12.4"));
    }
    for (k, keys) in [
        ("display", &["name", "type", "resolution"][..]),
        ("gpu", &["name", "vram", "vendor", "device_id"][..]),
    ] {
        if let Some(o) = p.get(k).and_then(Value::as_object) {
            if let Some(miss) = keys.iter().find(|x| !nonempty_str(o, x)) {
                return Err(format!("{path}.{k}.{miss} 必填"));
            }
        }
    }
    check_strings(&Value::Object(p.clone()), path, true)
}

fn version_tuple(v: &str) -> Vec<u32> {
    v.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

fn bundled_product_versions() -> Vec<String> {
    BUNDLED_MACOS_RELEASES
        .iter()
        .map(|(v, _, _, _)| (*v).to_string())
        .collect()
}

fn pool_has_release_for(pool: &[String], min_macos: &str) -> bool {
    let floor = version_tuple(min_macos);
    pool.iter().any(|v| version_tuple(v) >= floor)
}

fn valid_kernel_date(s: &str) -> bool {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 4 {
        return false;
    }
    let Some(m) = MONTHS.iter().position(|x| x.eq_ignore_ascii_case(parts[1])) else {
        return false;
    };
    let year = parts[parts.len() - 1];
    if year.len() != 4 || !year.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let y: u32 = year.parse().unwrap_or(0);
    let day = parts[2];
    if day.is_empty() || day.len() > 2 || !day.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let d: u32 = day.parse().unwrap_or(0);
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ][m];
    (1..=days).contains(&d)
}

fn check_mac_version(v: &Map<String, Value>, path: &str) -> Result<(), String> {
    const REQUIRED: [&str; 12] = [
        "product_version",
        "build_version",
        "marketing",
        "darwin_release",
        "xnu",
        "kernel_date",
        "ios_support_version",
        "copyright",
        "firmware_arm64",
        "os_loader_arm64",
        "firmware_x64",
        "os_loader_x64",
    ];
    let missing: Vec<&str> = REQUIRED
        .iter()
        .copied()
        .filter(|k| !nonempty_str(v, k))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "{path} 缺少 {}（kin-computer 要求每个 macOS 版本都写全）",
            missing.join(", ")
        ));
    }
    let t = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("");
    if !MACOS_VERSION.is_match(t("product_version")) {
        return Err(format!("{path}.product_version 应形如 15.7.3"));
    }
    if !MACOS_BUILD.is_match(t("build_version")) || !DARWIN.is_match(t("darwin_release")) {
        return Err(format!(
            "{path}.build_version / darwin_release 格式不对（如 24G419 / 24.6.0）"
        ));
    }
    if !valid_kernel_date(t("kernel_date")) {
        return Err(format!(
            "{path}.kernel_date 应形如 Sun Oct 11 23:36:58 PDT 2026"
        ));
    }
    if let Some((_, build, darwin, marketing)) = BUNDLED_MACOS_RELEASES
        .iter()
        .find(|(pv, _, _, _)| *pv == t("product_version"))
    {
        for (k, want) in [
            ("build_version", build),
            ("darwin_release", darwin),
            ("marketing", marketing),
        ] {
            if t(k) != *want {
                return Err(format!(
                    "{path}.{k} 与 kin-computer 内置的 macOS {} 不一致（应为 {want}）",
                    t("product_version")
                ));
            }
        }
    }
    check_strings(&Value::Object(v.clone()), path, true)
}

fn check_pc_profile(p: &Map<String, Value>, path: &str) -> Result<(), String> {
    let sect = |k: &str| p.get(k).and_then(Value::as_object);
    let need = [
        ("system", "Manufacturer"),
        ("system", "Product Name"),
        ("processor", "Version"),
        ("bios", "Vendor"),
    ];
    for (s, k) in need {
        if !sect(s).is_some_and(|o| nonempty_str(o, k)) {
            return Err(format!("{path}.{s}.{k} 必填"));
        }
    }
    let proc = sect("processor");
    if let Some(v) = proc.and_then(|o| o.get("cpuid_vendor")) {
        if !matches!(v.as_str(), Some("GenuineIntel" | "AuthenticAMD")) {
            return Err(format!(
                "{path}.processor.cpuid_vendor 应为 GenuineIntel 或 AuthenticAMD"
            ));
        }
    }
    // kin-computer defaults to 6 cores when only threads are given; threads must be >= cores.
    let num = |k: &str| proc.and_then(|o| o.get(k)).and_then(Value::as_i64);
    let cores = num("core_count_num").unwrap_or(6);
    let threads = num("thread_count_num").unwrap_or(if num("core_count_num").is_some() {
        cores * 2
    } else {
        12
    });
    if threads > 128 {
        return Err(format!("{path}.processor.thread_count_num 最多 128"));
    }
    if threads < cores {
        return Err(format!(
            "{path}.processor.thread_count_num 不能少于核心数（未填核心数时按 6 核计）"
        ));
    }
    let devices = p.get("mem_devices").and_then(Value::as_array);
    let Some(devices) = devices.filter(|a| !a.is_empty()) else {
        return Err(format!("{path}.mem_devices 至少一项"));
    };
    for (i, d) in devices.iter().enumerate() {
        if !DIMM_SIZE.is_match(d.get("Size").and_then(Value::as_str).unwrap_or("")) {
            return Err(format!("{path}.mem_devices[{i}].Size 应形如 16 GB"));
        }
    }
    for k in ["category", "vendor_key", "smbios_version"] {
        if p.get(k).is_some() && !nonempty_str(p, k) {
            return Err(format!("{path}.{k} 不能为空"));
        }
    }
    if let Some(os) = sect("os_release") {
        if !nonempty_str(os, "id") {
            return Err(format!("{path}.os_release.id 必填"));
        }
    }
    check_strings(&Value::Object(p.clone()), path, false)
}

pub fn normalize_oui(raw: &str) -> Option<String> {
    let hex: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | '.'))
        .collect();
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let hex = hex.to_ascii_lowercase();
    let first = u8::from_str_radix(&hex[..2], 16).ok()?;
    if first & 1 == 1 {
        return None;
    }
    Some(format!("{}:{}:{}", &hex[..2], &hex[2..4], &hex[4..6]))
}

fn oui_of_mac(mac: &str) -> Option<String> {
    let hex: String = mac.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() < 12 {
        return None;
    }
    normalize_oui(&hex[..6])
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedInput {
    pub root: Map<String, Value>,
    pub profiles: Vec<Value>,
}

pub fn parse_database_input(content: &Value) -> Result<ParsedInput, SpecError> {
    let doc = match content {
        Value::String(text) => {
            if text.len() > MAX_PAYLOAD_BYTES {
                return Err(SpecError::new(
                    413,
                    "payload_too_large",
                    "内容超过 2 MiB 上限",
                ));
            }
            parse_text(text)?
        }
        Value::Array(_) | Value::Object(_) => {
            inspect(content, "")?;
            content.clone()
        }
        _ => {
            return Err(SpecError::new(
                400,
                "invalid_database",
                "content 应为 JSON / JSONL 文本",
            ));
        }
    };
    let mut out = ParsedInput::default();
    match doc {
        Value::Array(items) => out.profiles = items,
        Value::Object(mut root) => match root.remove("profiles") {
            Some(Value::Array(items)) => {
                out.profiles = items;
                out.root = root;
            }
            Some(_) => {
                return Err(SpecError::new(400, "invalid_database", "profiles 应为数组"));
            }
            None => out.profiles = vec![Value::Object(root)],
        },
        _ => {
            return Err(SpecError::new(
                400,
                "invalid_database",
                "应为 JSON 数组、{\"profiles\": [...]} 或 JSONL",
            ));
        }
    }
    if out.profiles.is_empty() {
        return Err(SpecError::new(400, "empty_database", "没有任何模板条目"));
    }
    if out.profiles.len() > MAX_PROFILES_PER_DB {
        return Err(SpecError::new(
            400,
            "too_many_profiles",
            format!("单库最多 {MAX_PROFILES_PER_DB} 条模板"),
        ));
    }
    Ok(out)
}

fn parse_text(text: &str) -> Result<Value, SpecError> {
    let t = text.trim_start_matches('\u{feff}').trim();
    if t.is_empty() {
        return Err(SpecError::new(400, "empty_database", "没有任何模板条目"));
    }
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        inspect(&v, "")?;
        return Ok(v);
    }
    let mut items = Vec::new();
    for (i, line) in t.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(l) {
            Ok(v @ Value::Object(_)) => {
                inspect(&v, &format!("line {}", i + 1))?;
                items.push(v);
            }
            _ => {
                return Err(SpecError::new(
                    400,
                    "invalid_json",
                    format!("第 {} 行不是合法的 JSON 对象", i + 1),
                ));
            }
        }
        if items.len() > MAX_PROFILES_PER_DB {
            return Err(SpecError::new(
                400,
                "too_many_profiles",
                format!("单库最多 {MAX_PROFILES_PER_DB} 条模板"),
            ));
        }
    }
    Ok(Value::Array(items))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbReport {
    pub macos_corpus: Option<Value>,
    pub linux_corpus: Option<Value>,
    pub windows_corpus: Option<Value>,
    pub pc_corpus: Option<Value>,
    pub macos_count: usize,
    pub linux_count: usize,
    pub windows_count: usize,
    pub pc_count: usize,
    pub total: usize,
    pub dropped: Dropped,
    pub warnings: Vec<String>,
    pub errors: Vec<Value>,
}

impl DbReport {
    pub fn entries(&self) -> usize {
        self.macos_count + self.linux_count + self.windows_count
    }

    pub fn valid(&self) -> bool {
        self.errors.is_empty() && self.entries() > 0
    }

    pub fn kinds(&self) -> Vec<&'static str> {
        let mut k = Vec::new();
        if self.linux_count > 0 {
            k.push("linux");
        }
        if self.windows_count > 0 {
            k.push("windows");
        }
        if self.macos_count > 0 {
            k.push("macos");
        }
        k
    }

    pub fn to_json(&self) -> Value {
        json!({
            "valid": self.valid(),
            "total": self.total,
            "entries": self.entries(),
            "kinds": self.kinds(),
            "distribution": {
                "linux": self.linux_count,
                "windows": self.windows_count,
                "macos": self.macos_count,
                "pc": self.linux_count,
            },
            "stripped_fields": self.dropped.stripped,
            "ignored_fields": self.dropped.ignored,
            "warnings": self.warnings,
            "errors": self.errors,
        })
    }
}

pub fn sanitize_database(input: &ParsedInput) -> DbReport {
    sanitize_database_with_os(input, None)
}

pub fn sanitize_database_with_os(input: &ParsedInput, target_os_hint: Option<&str>) -> DbReport {
    let mut r = DbReport {
        total: input.profiles.len(),
        ..DbReport::default()
    };
    let hint_os = target_os_hint
        .and_then(|s| crate::machine_spec::normalize_computer_os(Some(s)))
        .or_else(|| {
            input
                .root
                .get("os")
                .or_else(|| input.root.get("target_os"))
                .and_then(Value::as_str)
                .and_then(|s| crate::machine_spec::normalize_computer_os(Some(s)))
        });
    let mut mac = Vec::new();
    let mut linux = Vec::new();
    let mut windows = Vec::new();
    for (i, entry) in input.profiles.iter().enumerate() {
        let path = format!("profiles[{i}]");
        let Some(o) = entry.as_object() else {
            r.errors
                .push(json!({ "index": i, "message": format!("{path} 应为对象") }));
            continue;
        };
        let is_mac = o.contains_key("model_identifier");
        let is_pc = ["system", "bios", "processor", "baseboard"]
            .iter()
            .any(|k| o.contains_key(*k));
        let entry_os = o
            .get("target_os")
            .or_else(|| o.get("os"))
            .or_else(|| o.get("os_release").and_then(|r| r.get("id")))
            .and_then(Value::as_str)
            .and_then(|s| crate::machine_spec::normalize_computer_os(Some(s)));
        let mut d = Dropped::default();
        if is_mac {
            match rebuild_obj(MAC_PROFILE, o, &path, &mut d)
                .and_then(|p| check_mac_profile(&p, &path).map(|()| p))
            {
                Ok(p) => {
                    r.dropped.merge(d);
                    mac.push(Value::Object(p));
                }
                Err(m) => r.errors.push(json!({ "index": i, "message": m })),
            }
        } else if is_pc {
            let mut stripped_entry = o.clone();
            stripped_entry.remove("os");
            stripped_entry.remove("target_os");
            match rebuild_obj(PC_PROFILE, &stripped_entry, &path, &mut d)
                .and_then(|p| check_pc_profile(&p, &path).map(|()| p))
            {
                Ok(p) => {
                    r.dropped.merge(d);
                    let bucket = entry_os.or(hint_os).unwrap_or("linux");
                    if bucket == "windows" {
                        windows.push(Value::Object(p));
                    } else {
                        linux.push(Value::Object(p));
                    }
                }
                Err(m) => r.errors.push(json!({ "index": i, "message": m })),
            }
        } else {
            r.errors.push(json!({
                "index": i,
                "message": format!("{path} 无法识别：既不是 macOS 模板（缺 model_identifier），也不是 PC DMI 模板（缺 system / bios / processor）")
            }));
        }
    }
    r.macos_count = mac.len();
    r.linux_count = linux.len();
    r.windows_count = windows.len();
    r.pc_count = linux.len();
    let mut root = Map::new();
    let mut root_drop = Dropped::default();
    for (k, v) in &input.root {
        let res = match k.as_str() {
            "macos_versions" => rebuild_val(
                F::ObjList(MAC_VERSION, MAX_MACOS_VERSIONS),
                v,
                k,
                &mut root_drop,
            )
            .and_then(|list| {
                let items = list.as_array().map(Vec::as_slice).unwrap_or(&[]);
                if items.is_empty() {
                    return Err("macos_versions 至少一项".to_string());
                }
                for (i, x) in items.iter().enumerate() {
                    let o = x.as_object().cloned().unwrap_or_default();
                    check_mac_version(&o, &format!("macos_versions[{i}]"))?;
                }
                Ok(list)
            }),
            "arch_weights" => arch_weights_ok(v, &mut root_drop),
            "apple_ouis" => match v.as_array() {
                Some(a) if a.len() <= MAX_APPLE_OUIS => {
                    let mut ok = Vec::new();
                    for x in a {
                        match x.as_str().and_then(normalize_oui) {
                            Some(o) => ok.push(Value::String(o)),
                            None => r
                                .warnings
                                .push("apple_ouis 中有非单播或格式错误的前缀，已忽略".into()),
                        }
                    }
                    Ok(Value::Array(ok))
                }
                _ => Err("apple_ouis 应为不超过 64 项的数组".to_string()),
            },
            "schema_version" | "note" | "os" | "target_os" => continue,
            _ => {
                root_drop.note(k, v);
                continue;
            }
        };
        match res {
            Ok(v) => {
                root.insert(k.clone(), v);
            }
            Err(m) => r.errors.push(json!({ "index": null, "message": m })),
        }
    }
    r.dropped.merge(root_drop);
    if !mac.is_empty() {
        let mut ouis: Vec<Value> = root
            .get("apple_ouis")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for o in &r.dropped.ouis {
            let v = Value::String(o.clone());
            if !ouis.contains(&v) {
                ouis.push(v);
            }
        }
        let mut corpus = Map::new();
        corpus.insert("schema_version".into(), json!(2));
        corpus.insert("profiles".into(), Value::Array(mac));
        for k in ["macos_versions", "arch_weights"] {
            if let Some(v) = root.get(k) {
                corpus.insert(k.into(), v.clone());
            }
        }
        if !ouis.is_empty() {
            corpus.insert("apple_ouis".into(), Value::Array(ouis));
        }
        r.macos_corpus = Some(Value::Object(corpus));
    } else if !root.is_empty() {
        r.warnings
            .push("没有 macOS 机型模板，macos_versions / apple_ouis 等根字段未使用".into());
    }
    if !linux.is_empty() {
        r.linux_corpus = Some(Value::Array(linux.clone()));
        r.pc_corpus = Some(Value::Array(linux));
    }
    if !windows.is_empty() {
        r.windows_corpus = Some(Value::Array(windows));
    }
    r
}

fn arch_weights_cover(weights: &Value, profiles: &[Value]) -> Result<(), String> {
    let covered = profiles.iter().any(|p| {
        p.get("arch")
            .and_then(Value::as_str)
            .and_then(|a| weights.get(a))
            .and_then(Value::as_i64)
            .is_some_and(|w| w > 0)
    });
    if profiles.is_empty() || covered {
        Ok(())
    } else {
        Err("arch_weights 给现有 macOS 模板的架构权重都是 0（kin-computer 会拒收整个库）".into())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpecBody {
    pub name: String,
    pub os: &'static str,
    pub hardware: Map<String, Value>,
    pub preset: Map<String, Value>,
    pub mac_oui: Option<String>,
    pub dropped: Dropped,
}

fn field_error(path: &str, message: impl Into<String>) -> SpecError {
    SpecError::new(400, "invalid_spec", message).at(path)
}

pub fn sanitize_spec_input(input: &Value) -> Result<SpecBody, SpecError> {
    inspect(input, "")?;
    let o = input
        .as_object()
        .ok_or_else(|| field_error("", "应为 JSON 对象"))?;
    let name = o
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if name.is_empty() || name.chars().count() > 64 || !printable(name) {
        return Err(field_error("name", "名称必填，最多 64 个字符"));
    }
    if has_fixed_identifier(name) {
        return Err(field_error("name", "名称里不能含完整 MAC 地址或 UUID"));
    }
    let os = match crate::machine_spec::normalize_computer_os(o.get("os").and_then(Value::as_str)) {
        Some(os @ ("linux" | "macos" | "windows")) => os,
        _ => return Err(field_error("os", "仅支持 linux、macos 或 windows 系统规格")),
    };
    let mut dropped = Dropped::default();
    let hw_src = match o.get("hardware") {
        Some(Value::Object(h)) => h.clone(),
        None | Some(Value::Null) => Map::new(),
        Some(_) => return Err(field_error("hardware", "hardware 应为对象")),
    };
    let schema = if os == "macos" {
        SPEC_MAC_HW
    } else {
        SPEC_PC_HW
    };
    let hardware = rebuild_obj(schema, &hw_src, "hardware", &mut dropped)
        .map_err(|m| field_error("hardware", m))?;
    check_spec_hardware(os, &hardware)?;
    if let Some((k, v)) = hardware.iter().find_map(|(k, v)| {
        check_strings(v, &format!("hardware.{k}"), os == "macos")
            .err()
            .map(|m| (k.clone(), m))
    }) {
        return Err(field_error(&format!("hardware.{k}"), v));
    }
    let preset_src = match o.get("preset") {
        Some(Value::Object(p)) => p.clone(),
        None | Some(Value::Null) => Map::new(),
        Some(_) => return Err(field_error("preset", "preset 应为对象")),
    };
    let mut preset = rebuild_obj(SPEC_PRESET, &preset_src, "preset", &mut dropped)
        .map_err(|m| field_error("preset", m))?;
    preset.retain(|_, v| v.as_str().is_some_and(|s| !s.is_empty()));
    if let Some(t) = preset.get("theme").and_then(Value::as_str) {
        if !matches!(t, "light" | "dark") {
            return Err(field_error("preset.theme", "主题应为 light 或 dark"));
        }
    }
    if let Some(l) = preset.get("locale").and_then(Value::as_str) {
        if !crate::lifecycle::create::SLOT_LOCALES.contains(&l) {
            return Err(field_error(
                "preset.locale",
                format!(
                    "语言应为 {}",
                    crate::lifecycle::create::SLOT_LOCALES.join("、")
                ),
            ));
        }
    }
    if let Some(tz) = preset
        .get("timezone")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        let canon = crate::machine_profile::valid_timezone(&tz);
        if canon.is_empty() {
            return Err(field_error(
                "preset.timezone",
                "时区应为 IANA 名称，如 America/Los_Angeles",
            ));
        }
        preset.insert("timezone".into(), Value::String(canon));
    }
    let mac_oui =
        match o.get("mac_oui") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) => Some(normalize_oui(s).ok_or_else(|| {
                field_error("mac_oui", "MAC 前缀应为三字节十六进制，且组播位为 0")
            })?),
            Some(_) => return Err(field_error("mac_oui", "MAC 前缀应为字符串")),
        };
    for (k, v) in o {
        if !matches!(
            k.as_str(),
            "name"
                | "os"
                | "hardware"
                | "preset"
                | "mac_oui"
                | "shared"
                | "scope"
                | "owner_user_id"
        ) {
            dropped.note(k, v);
        }
    }
    Ok(SpecBody {
        name: name.to_string(),
        os,
        hardware,
        preset,
        mac_oui,
        dropped,
    })
}

pub const MAC_CHASSIS_NAMES: [&str; 6] = [
    "MacBook Air",
    "MacBook Pro",
    "iMac",
    "Mac mini",
    "Mac Studio",
    "Mac Pro",
];

static MAC_SSD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"AP(0256|0512|1024|2048|4096)").expect("static regex"));
static MACOS_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{2}\.[0-9]{1,2}(\.[0-9]{1,2})?$").expect("static regex"));
static MACOS_BUILD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{2}[A-Z][0-9]{1,4}[a-z]?$").expect("static regex"));

fn check_spec_hardware(os: &str, hw: &Map<String, Value>) -> Result<(), SpecError> {
    let num = |k: &str| hw.get(k).and_then(Value::as_i64);
    let text = |k: &str| hw.get(k).and_then(Value::as_str).unwrap_or("");
    let range = |k: &str, lo: i64, hi: i64| -> Result<(), SpecError> {
        match num(k) {
            Some(n) if n < lo || n > hi => Err(field_error(
                &format!("hardware.{k}"),
                format!("{k} 应在 {lo}–{hi} 之间"),
            )),
            _ => Ok(()),
        }
    };
    let required: &[&str] = if os == "macos" {
        &[
            "model_identifier",
            "model_name",
            "arch",
            "chip_brand",
            "cores_total",
            "cores_perf",
            "cores_eff",
            "ram_gb",
        ]
    } else {
        &["manufacturer", "product_name", "cpu_model", "ram_gb"]
    };
    for k in required {
        let present = match hw.get(*k) {
            Some(Value::String(s)) => !s.is_empty(),
            Some(_) => true,
            None => false,
        };
        if !present {
            return Err(field_error(&format!("hardware.{k}"), format!("{k} 必填")));
        }
    }
    if os == "macos" {
        if !MODEL_IDENTIFIER.is_match(text("model_identifier")) {
            return Err(field_error(
                "hardware.model_identifier",
                "型号标识应形如 Mac14,2 / MacBookPro18,3",
            ));
        }
        if !MAC_CHASSIS_NAMES.contains(&text("model_name")) {
            return Err(field_error(
                "hardware.model_name",
                format!("机型应为 {}", MAC_CHASSIS_NAMES.join(" / ")),
            ));
        }
        let arch = text("arch");
        if !matches!(arch, "arm64" | "x64") {
            return Err(field_error("hardware.arch", "架构应为 arm64 或 x64"));
        }
        if let Some(m) = bundled_arch_conflict(text("model_identifier"), arch) {
            return Err(field_error("hardware.arch", m));
        }
        let (total, perf, eff) = (
            num("cores_total").unwrap_or(0),
            num("cores_perf").unwrap_or(0),
            num("cores_eff").unwrap_or(0),
        );
        if !(2..=64).contains(&total) {
            return Err(field_error("hardware.cores_total", "总核数应在 2–64 之间"));
        }
        if perf < 1 || perf + eff != total {
            return Err(field_error(
                "hardware.cores_perf",
                "性能核至少 1 个，且性能核 + 能效核 = 总核数",
            ));
        }
        if arch == "x64" && !X64_PART.is_match(text("chip_brand")) {
            return Err(field_error(
                "hardware.chip_brand",
                "x64 机型的芯片应写明 Intel Core iN-xxxx 或 Xeon W-xxxx 型号（如 Intel(R) Core(TM) i7-8700B CPU @ 3.20GHz）",
            ));
        }
        if arch == "arm64" {
            if !text("chip_brand").starts_with("Apple M") {
                return Err(field_error(
                    "hardware.chip_brand",
                    "arm64 机型的芯片应为 Apple M 系列（如 Apple M2）",
                ));
            }
            if eff < 1 {
                return Err(field_error(
                    "hardware.cores_eff",
                    "Apple 芯片至少有 1 个能效核",
                ));
            }
        }
        if let Some(t) = num("threads") {
            if t < total || t > 2 * total {
                return Err(field_error(
                    "hardware.threads",
                    "线程数应在总核数与其 2 倍之间",
                ));
            }
        }
        range("ram_gb", 8, 192)?;
        if hw.contains_key("ssd_model") && !MAC_SSD.is_match(text("ssd_model")) {
            return Err(field_error(
                "hardware.ssd_model",
                "SSD 型号应为 Apple AP0256–AP4096 部件，如 APPLE SSD AP0512Z",
            ));
        }
        if hw.contains_key("macos_version") && !MACOS_VERSION.is_match(text("macos_version")) {
            return Err(field_error(
                "hardware.macos_version",
                "macOS 版本应形如 15.7.3",
            ));
        }
        if hw.contains_key("macos_build") {
            if !hw.contains_key("macos_version") {
                return Err(field_error(
                    "hardware.macos_build",
                    "填写 macOS Build 时也要填 macOS 版本",
                ));
            }
            if !MACOS_BUILD.is_match(text("macos_build")) {
                return Err(field_error(
                    "hardware.macos_build",
                    "macOS Build 应形如 24G419",
                ));
            }
        }
        if hw.contains_key("min_macos") && !MIN_MACOS.is_match(text("min_macos")) {
            return Err(field_error(
                "hardware.min_macos",
                "最低 macOS 版本应形如 12.4",
            ));
        }
        let min = effective_min_macos(
            text("model_identifier"),
            arch,
            hw.get("chip_brand").and_then(Value::as_str),
            hw.get("model_name").and_then(Value::as_str),
            hw.get("min_macos").and_then(Value::as_str),
        );
        if hw.contains_key("macos_version") {
            if version_tuple(text("macos_version")) < version_tuple(min) {
                return Err(field_error(
                    "hardware.macos_version",
                    format!("macOS 版本早于该机型的最低版本 {min}"),
                ));
            }
        } else if !pool_has_release_for(&bundled_product_versions(), min) {
            return Err(field_error(
                "hardware.min_macos",
                format!(
                    "kin-computer 内置版本池（{}）里没有不低于 {min} 的 macOS 版本",
                    bundled_product_versions().join(" / ")
                ),
            ));
        }
        if hw.contains_key("macos_version") {
            let pv = text("macos_version");
            let bv = hw.get("macos_build").and_then(Value::as_str);
            match BUNDLED_MACOS_RELEASES.iter().find(|(v, _, _, _)| *v == pv) {
                Some((_, build, _, _)) => {
                    if bv.is_some_and(|b| b != *build) {
                        return Err(field_error(
                            "hardware.macos_build",
                            format!("macOS {pv} 的 Build 是 {build}"),
                        ));
                    }
                }
                None => {
                    let major = version_tuple(pv)[0];
                    let majors: Vec<u32> = BUNDLED_MACOS_RELEASES
                        .iter()
                        .map(|(v, _, _, _)| version_tuple(v)[0])
                        .collect();
                    if !majors.contains(&major) {
                        return Err(field_error(
                            "hardware.macos_version",
                            "kin-computer 只带 macOS 14 / 15 的版本数据",
                        ));
                    }
                    let Some(bv) = bv else {
                        return Err(field_error(
                            "hardware.macos_build",
                            "内置版本池以外的 macOS 版本必须填写 Build（如 24G84）",
                        ));
                    };
                    if bv.get(..2) != Some((major + 9).to_string().as_str()) {
                        return Err(field_error(
                            "hardware.macos_build",
                            format!("Build 与 macOS {pv} 不匹配（应以 {} 开头）", major + 9),
                        ));
                    }
                }
            }
        }
    } else {
        if hw.contains_key("cpuid_vendor")
            && !matches!(text("cpuid_vendor"), "GenuineIntel" | "AuthenticAMD")
        {
            return Err(field_error(
                "hardware.cpuid_vendor",
                "CPU 厂商应为 GenuineIntel 或 AuthenticAMD",
            ));
        }
        range("cores", 1, 64)?;
        range("threads", 1, 128)?;
        range("ram_gb", 2, 1024)?;
        // Threads without cores are checked against kin-computer's 6-core default.
        if let Some(t) = num("threads") {
            if t < num("cores").unwrap_or(6) {
                return Err(field_error(
                    "hardware.threads",
                    "线程数不能少于核心数（未填核心数时按 6 核计）",
                ));
            }
        }
    }
    Ok(())
}

pub fn spec_kin_file(doc: &Value) -> Value {
    let hw = doc.get("hardware").cloned().unwrap_or_else(|| json!({}));
    let s = |k: &str| hw.get(k).cloned();
    let os = doc.get("os").and_then(Value::as_str).unwrap_or("linux");
    let mut out = Map::new();
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v {
            out.insert(k.to_string(), v);
        }
    };
    let section = |pairs: &[(&str, &str)]| {
        let m: Map<String, Value> = pairs
            .iter()
            .filter_map(|(src, dst)| s(src).map(|v| ((*dst).to_string(), v)))
            .collect();
        (!m.is_empty()).then_some(Value::Object(m))
    };
    if os == "macos" {
        for k in [
            "model_identifier",
            "arch",
            "model_name",
            "marketing_name",
            "chip_brand",
            "threads",
            "ram_gb",
            "ssd_model",
            "board_id",
            "boot_rom_version",
            "min_macos",
        ] {
            put(k, s(k));
        }
        if let (Some(t), Some(p), Some(e)) = (s("cores_total"), s("cores_perf"), s("cores_eff")) {
            put("cores", Some(json!({ "total": t, "perf": p, "eff": e })));
        }
        put("macos_product_version", s("macos_version"));
        put("macos_build_version", s("macos_build"));
    } else {
        put(
            "system",
            section(&[
                ("manufacturer", "Manufacturer"),
                ("product_name", "Product Name"),
                ("version", "Version"),
                ("sku", "SKU Number"),
                ("family", "Family"),
            ]),
        );
        put(
            "bios",
            section(&[
                ("bios_vendor", "Vendor"),
                ("bios_version", "Version"),
                ("bios_date", "Release Date"),
            ]),
        );
        put(
            "baseboard",
            section(&[
                ("board_manufacturer", "Manufacturer"),
                ("board_product", "Product Name"),
            ]),
        );
        put("chassis", section(&[("chassis_type", "Type")]));
        put(
            "processor",
            section(&[
                ("cpu_model", "Version"),
                ("cpuid_vendor", "cpuid_vendor"),
                ("cores", "cores"),
                ("threads", "threads"),
            ]),
        );
        put("ram_gb", s("ram_gb"));
        put("disk_hint", section(&[("disk_model", "model")]));
    }
    if let Some(Value::Object(preset)) = doc.get("preset") {
        for k in ["locale", "theme", "timezone"] {
            put(k, preset.get(k).cloned());
        }
    }
    put(
        "mac_oui",
        doc.get("mac_oui").filter(|v| v.is_string()).cloned(),
    );
    Value::Object(out)
}

pub fn database_template(kind: &str) -> Option<Value> {
    match kind {
        "linux" | "pc" => Some(json!([{
            "profile_id": "Workstation/Example/Linux-WS500",
            "category": "Desktop",
            "bios": { "Vendor": "Example Firmware Corp.", "Version": "1.0.0", "Release Date": "06/15/2024" },
            "system": { "Manufacturer": "Example Systems", "Product Name": "Workstation WS-500", "Family": "Workstation" },
            "baseboard": { "Manufacturer": "Example Systems", "Product Name": "MB-WS500" },
            "chassis": { "Manufacturer": "Example Systems", "Type": "Desktop" },
            "processor": {
                "Manufacturer": "Intel(R) Corporation", "Version": "13th Gen Intel(R) Core(TM) i5-13500",
                "core_count_num": 14, "thread_count_num": 20, "cpuid_vendor": "GenuineIntel",
                "cpu_model_id": "13th Gen Intel(R) Core(TM) i5-13500"
            },
            "mem_devices": [{ "Size": "16 GB", "Type": "DDR5", "Speed": "4800 MT/s", "Manufacturer": "Example Memory" }],
            "disk_hint": { "bus": "nvme", "model": "NVMe SSD 512GB" },
            "os_release": { "id": "debian", "version_id": "13", "pretty_name": "Debian GNU/Linux 13 (trixie)" }
        }])),
        "windows" => Some(json!([{
            "target_os": "windows",
            "profile_id": "Desktop/Example/Win-WS700",
            "category": "Desktop",
            "bios": { "Vendor": "Example Firmware Corp.", "Version": "2.1.0", "Release Date": "09/10/2024" },
            "system": { "Manufacturer": "Example Systems", "Product Name": "Workstation WS-700", "Family": "Workstation" },
            "baseboard": { "Manufacturer": "Example Systems", "Product Name": "MB-WS700" },
            "chassis": { "Manufacturer": "Example Systems", "Type": "Desktop" },
            "processor": {
                "Manufacturer": "Intel(R) Corporation", "Version": "13th Gen Intel(R) Core(TM) i7-13700",
                "core_count_num": 16, "thread_count_num": 24, "cpuid_vendor": "GenuineIntel",
                "cpu_model_id": "13th Gen Intel(R) Core(TM) i7-13700"
            },
            "mem_devices": [{ "Size": "32 GB", "Type": "DDR5", "Speed": "4800 MT/s", "Manufacturer": "Example Memory" }],
            "disk_hint": { "bus": "nvme", "model": "NVMe SSD 1TB" }
        }])),
        "macos" => Some(json!({
            "schema_version": 2,
            "profiles": [{
                "model_identifier": "Mac15,3",
                "arch": "arm64",
                "model_name": "MacBook Pro",
                "marketing_name": "MacBook Pro (14-inch, M3)",
                "chip_brand": "Apple M3",
                "cores": { "total": 8, "perf": 4, "eff": 4 },
                "threads": 8,
                "ram_options_gb": [16, 24],
                "ssd_models": ["APPLE SSD AP0512Z"],
                "en0": "wifi",
                "min_macos": "14.1"
            }]
        })),
        _ => None,
    }
}

static SPEC_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^cs_[0-9a-f]{16}$").expect("static regex"));
static ENTRY_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ce_[0-9a-f]{16}$").expect("static regex"));
static VM_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").expect("static regex"));

pub const SHARED_DB_ID: &str = "shared";
const SHARED_DB_NAME: &str = "共享真机数据库";
const MAX_MACOS_VERSIONS: usize = 50;
const MAX_APPLE_OUIS: usize = 64;

const PINNED_FILES: [&str; 5] = [
    "spec.json",
    "macos-corpus.json",
    "pc-corpus.json",
    "linux-corpus.json",
    "windows-corpus.json",
];

pub fn computer_specs_root(project_root: &str, env: &SlotEnv) -> PathBuf {
    let data = env.trimmed("KIN_DATA_DIR");
    let base = if data.is_empty() {
        Path::new(project_root).join("data")
    } else {
        PathBuf::from(data)
    };
    base.join("computer-specs")
}

fn sha256_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn mkdir_0700(dir: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

fn io_error(e: std::io::Error) -> SpecError {
    SpecError::new(500, "storage_failed", format!("写入失败：{}", e.kind()))
}

const MAX_STORE_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Reads a regular file without following symlinks (lstat + O_NOFOLLOW + fstat), capped at `limit` bytes.
fn read_regular(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let refuse =
        |what: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, what.to_string());
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(refuse("not a regular file"));
    }
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(refuse("not a regular file"));
    }
    if meta.len() > limit {
        return Err(refuse("file too large"));
    }
    let mut out = Vec::with_capacity(meta.len() as usize);
    f.take(limit + 1).read_to_end(&mut out)?;
    if out.len() as u64 > limit {
        return Err(refuse("file too large"));
    }
    Ok(out)
}

fn storage_corrupt() -> SpecError {
    SpecError::new(
        500,
        "storage_corrupt",
        "共享规格 / 真机库文件已损坏，未做任何修改。请管理员检查数据目录。",
    )
}

fn database_shape_ok(doc: &Value) -> bool {
    let Some(o) = doc.as_object() else {
        return false;
    };
    if !o.contains_key("macos")
        && !o.contains_key("pc")
        && !o.contains_key("linux")
        && !o.contains_key("windows")
    {
        return false;
    }
    let counts_ok = o.get("stripped_fields").is_none_or(|v| {
        v.as_object()
            .is_some_and(|m| m.values().all(|n| n.as_u64().is_some()))
    });
    let sections_ok = ["macos", "pc", "linux", "windows"]
        .iter()
        .all(|k| match o.get(*k) {
            None => true,
            Some(Value::Object(sec)) => match sec.get("entries") {
                None => true,
                Some(Value::Array(items)) => items.iter().all(|e| {
                    e.get("id").is_some_and(Value::is_string)
                        && e.get("profile").is_some_and(Value::is_object)
                }),
                Some(_) => false,
            },
            Some(_) => false,
        });
    let mac = o.get("macos").and_then(Value::as_object);
    let extra_ok = |k: &str, ok: &dyn Fn(&Value) -> bool| mac.and_then(|m| m.get(k)).is_none_or(ok);
    // Validate extras strictly as corruption; otherwise replace/append would silently overwrite damaged data.
    counts_ok
        && sections_ok
        && extra_ok("macos_versions", &stored_macos_versions_ok)
        && extra_ok("apple_ouis", &|v| {
            v.as_array().is_some_and(|a| {
                (1..=MAX_APPLE_OUIS).contains(&a.len())
                    && a.iter()
                        .all(|x| x.as_str().and_then(normalize_oui).is_some())
            })
        })
        && extra_ok("arch_weights", &|v| {
            v.as_object()
                .is_some_and(|m| m.keys().all(|k| matches!(k.as_str(), "arm64" | "x64")))
                && arch_weights_ok(v, &mut Dropped::default()).is_ok()
        })
}

fn stored_macos_versions_ok(v: &Value) -> bool {
    let Some(items) = v.as_array() else {
        return false;
    };
    (1..=MAX_MACOS_VERSIONS).contains(&items.len())
        && items.iter().enumerate().all(|(i, x)| {
            let path = format!("macos_versions[{i}]");
            x.as_object()
                .and_then(|o| rebuild_obj(MAC_VERSION, o, &path, &mut Dropped::default()).ok())
                .is_some_and(|o| check_mac_version(&o, &path).is_ok())
        })
}

fn arch_weights_ok(v: &Value, d: &mut Dropped) -> Result<Value, String> {
    let w = rebuild_val(F::Obj(MAC_ARCH_WEIGHTS), v, "arch_weights", d)?;
    let sum: i64 = ["arm64", "x64"]
        .iter()
        .filter_map(|a| w.get(*a).and_then(Value::as_i64))
        .sum();
    if sum <= 0 {
        Err("arch_weights 至少一项大于 0".to_string())
    } else {
        Ok(w)
    }
}

fn spec_shape_ok(doc: &Value) -> bool {
    ["id", "name", "os"]
        .iter()
        .all(|k| doc.get(*k).is_some_and(Value::is_string))
        && doc.get("hardware").is_some_and(Value::is_object)
        && doc
            .get("preset")
            .is_none_or(|p| p.is_object() || p.is_null())
}

/// Returns Ok(None) only when missing; corrupt/unreadable JSON must error and never be overwritten as empty.
fn read_doc(path: &Path) -> Result<Option<Value>, SpecError> {
    let bytes = match read_regular(path, MAX_STORE_FILE_BYTES) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(SpecError::new(
                500,
                "storage_failed",
                format!("读取失败：{}", e.kind()),
            ));
        }
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(v @ Value::Object(_)) => Ok(Some(v)),
        _ => Err(SpecError::new(
            500,
            "storage_corrupt",
            "共享规格 / 真机库文件已损坏，未做任何修改。请管理员检查数据目录。",
        )),
    }
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        crate::util::random_hex(6)?
    ));
    let res = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

fn canonical(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let sorted: BTreeMap<&String, String> =
                m.iter().map(|(k, x)| (k, canonical(x))).collect();
            let parts: Vec<String> = sorted
                .into_iter()
                .map(|(k, x)| format!("{}:{x}", Value::String(k.clone())))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportMode {
    Append,
    Replace,
}

impl ImportMode {
    pub fn parse(v: Option<&Value>) -> Result<Self, SpecError> {
        match v.and_then(Value::as_str).map(str::trim) {
            None | Some("") | Some("append") | Some("merge") => Ok(Self::Append),
            Some("replace") => Ok(Self::Replace),
            _ => Err(field_error("mode", "mode 应为 append 或 replace")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Append => "append",
            Self::Replace => "replace",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImportOutcome {
    pub mode: ImportMode,
    pub added: usize,
    pub duplicates: usize,
    pub replaced: usize,
    pub report: DbReport,
}

impl ImportOutcome {
    pub fn to_json(&self) -> Value {
        let mut v = self.report.to_json();
        v["mode"] = json!(self.mode.as_str());
        v["added"] = json!(self.added);
        v["duplicates"] = json!(self.duplicates);
        v["replaced"] = json!(self.replaced);
        v
    }
}

fn entries_of<'a>(db: &'a Value, kind: &str) -> &'a [Value] {
    let slice = |k: &str| {
        db.get(k)
            .and_then(|sec| sec.get("entries"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
    };
    match kind {
        "linux" | "pc" => {
            if let Some(lx) = slice("linux") {
                if !lx.is_empty() || slice("pc").is_none() {
                    return lx;
                }
            }
            slice("pc").unwrap_or(&[])
        }
        other => slice(other).unwrap_or(&[]),
    }
}

fn normalize_loaded_database(mut doc: Value) -> Value {
    if let Some(o) = doc.as_object_mut() {
        let has_linux = o
            .get("linux")
            .and_then(|v| v.get("entries"))
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        if !has_linux {
            if let Some(pc) = o.get("pc").cloned() {
                if pc
                    .get("entries")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
                {
                    o.insert("linux".into(), pc);
                }
            }
        }
        for k in ["linux", "windows", "macos"] {
            if !o.contains_key(k) {
                o.insert(k.into(), json!({ "entries": [] }));
            }
        }
    }
    doc
}

fn entry_label(kind: &str, p: &Value) -> String {
    let s = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or("").to_string();
    let parts = if kind == "macos" {
        vec![
            s(p.get("marketing_name")),
            s(p.get("model_identifier")),
            s(p.get("chip_brand")),
        ]
    } else {
        let sys = p.get("system");
        vec![
            s(sys.and_then(|x| x.get("Manufacturer"))),
            s(sys.and_then(|x| x.get("Product Name"))),
            s(p.get("processor").and_then(|x| x.get("Version"))),
        ]
    };
    parts
        .into_iter()
        .filter(|x| !x.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

pub struct ComputerSpecStore {
    root: PathBuf,
    write_lock: Mutex<()>,
}

impl ComputerSpecStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            write_lock: Mutex::new(()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn specs_dir(&self) -> PathBuf {
        self.root.join("specs")
    }

    fn db_path(&self) -> PathBuf {
        self.root.join("database.json")
    }

    fn ensure_dir(&self, dir: &Path) -> Result<(), SpecError> {
        self.checked_dir(dir, true)?;
        Ok(())
    }

    /// Walks from store root to `dir` rejecting any symlink component; all store I/O must go through this.
    fn checked_dir(&self, dir: &Path, create: bool) -> Result<bool, SpecError> {
        let unsafe_dir = || {
            SpecError::new(
                500,
                "storage_failed",
                "规格存储目录中有符号链接或非目录项，已拒绝访问",
            )
        };
        let rel = dir
            .strip_prefix(&self.root)
            .map_err(|_| SpecError::new(500, "storage_failed", "目录不在规格存储目录下"))?;
        let step = |cur: &Path| -> Result<bool, SpecError> {
            match fs::symlink_metadata(cur) {
                Ok(m) if m.file_type().is_dir() => Ok(true),
                Ok(_) => Err(unsafe_dir()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(false);
                    }
                    match fs::DirBuilder::new().mode(0o700).create(cur) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(io_error(e)),
                    }
                    if fs::symlink_metadata(cur).is_ok_and(|m| m.file_type().is_dir()) {
                        Ok(true)
                    } else {
                        Err(unsafe_dir())
                    }
                }
                Err(e) => Err(io_error(e)),
            }
        };
        // Start symlink checks at store root; parent data dir may legitimately be a mount or symlink.
        if create {
            if let Some(parent) = self.root.parent().filter(|p| !p.as_os_str().is_empty()) {
                if fs::symlink_metadata(parent).is_err() {
                    mkdir_0700(parent).map_err(io_error)?;
                }
            }
        }
        if !step(&self.root)? {
            return Ok(false);
        }
        let mut cur = self.root.clone();
        for c in rel.components() {
            match c {
                std::path::Component::Normal(n) => cur.push(n),
                _ => return Err(SpecError::new(500, "storage_failed", "目录路径无效")),
            }
            if !step(&cur)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn read_store_doc(&self, path: &Path) -> Result<Option<Value>, SpecError> {
        let dir = path.parent().unwrap_or(&self.root);
        if !self.checked_dir(dir, false)? {
            return Ok(None);
        }
        read_doc(path)
    }

    fn safe_slot_dir(&self, vm_id: &str) -> Option<PathBuf> {
        let dir = self.slot_dir(vm_id)?;
        matches!(self.checked_dir(&dir, false), Ok(true)).then_some(dir)
    }

    fn write_json(&self, path: &Path, doc: &Value) -> Result<(), SpecError> {
        if let Some(dir) = path.parent() {
            self.ensure_dir(dir)?;
        }
        let text = serde_json::to_vec_pretty(doc)
            .map_err(|e| SpecError::new(500, "storage_failed", format!("序列化失败：{e}")))?;
        write_private_atomic(path, &text).map_err(io_error)
    }

    fn new_id(prefix: &str) -> Result<String, SpecError> {
        Ok(format!(
            "{prefix}_{}",
            crate::util::random_hex(8).map_err(io_error)?
        ))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_lock.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn list_specs(&self) -> Result<Vec<Value>, SpecError> {
        if !self.checked_dir(&self.specs_dir(), false)? {
            return Ok(Vec::new());
        }
        let rd = fs::read_dir(self.specs_dir()).map_err(io_error)?;
        let mut out: Vec<Value> = Vec::new();
        for e in rd {
            let e = e.map_err(io_error)?;
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            let Some(id) = name.strip_suffix(".json").filter(|id| SPEC_ID.is_match(id)) else {
                continue;
            };
            match self.read_store_doc(&self.specs_dir().join(format!("{id}.json")))? {
                Some(doc) if spec_shape_ok(&doc) => out.push(doc),
                Some(_) => return Err(storage_corrupt()),
                None => {}
            }
        }
        let key = |v: &Value| {
            (
                v.get("created_at")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                v.get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            )
        };
        out.sort_by_key(key);
        Ok(out)
    }

    pub fn get_spec(&self, id: &str) -> Result<Option<Value>, SpecError> {
        if !SPEC_ID.is_match(id) {
            return Ok(None);
        }
        match self.read_store_doc(&self.specs_dir().join(format!("{id}.json")))? {
            Some(doc) if !spec_shape_ok(&doc) => Err(storage_corrupt()),
            other => Ok(other),
        }
    }

    fn spec_doc(
        id: &str,
        b: &SpecBody,
        created: (&str, Option<&str>),
        now: &str,
        actor: Option<&str>,
    ) -> Value {
        let mut doc = json!({
            "id": id,
            "name": b.name,
            "os": b.os,
            "hardware": Value::Object(b.hardware.clone()),
            "preset": Value::Object(b.preset.clone()),
            "created_at": created.0,
            "created_by": created.1,
            "updated_at": now,
            "updated_by": actor,
        });
        if let Some(o) = &b.mac_oui {
            doc["mac_oui"] = json!(o);
        }
        doc
    }

    pub fn create_spec(
        &self,
        actor: Option<&str>,
        body: &Value,
        now: &str,
    ) -> Result<(Value, Dropped), SpecError> {
        let b = sanitize_spec_input(body)?;
        let _g = self.lock();
        if self.list_specs()?.len() >= MAX_SHARED_SPECS {
            return Err(SpecError::new(
                409,
                "limit_reached",
                format!("自定义规格最多 {MAX_SHARED_SPECS} 条（全员共享）"),
            ));
        }
        let id = Self::new_id("cs")?;
        let doc = Self::spec_doc(&id, &b, (now, actor), now, actor);
        self.write_json(&self.specs_dir().join(format!("{id}.json")), &doc)?;
        Ok((doc, b.dropped))
    }

    pub fn update_spec(
        &self,
        actor: Option<&str>,
        id: &str,
        body: &Value,
        now: &str,
    ) -> Result<(Value, Dropped), SpecError> {
        let b = sanitize_spec_input(body)?;
        let _g = self.lock();
        let cur = self.get_spec(id)?.ok_or_else(SpecError::not_found)?;
        let created = cur
            .get("created_at")
            .and_then(Value::as_str)
            .unwrap_or(now)
            .to_string();
        let created_by = cur
            .get("created_by")
            .and_then(Value::as_str)
            .map(str::to_string);
        let doc = Self::spec_doc(id, &b, (&created, created_by.as_deref()), now, actor);
        self.write_json(&self.specs_dir().join(format!("{id}.json")), &doc)?;
        Ok((doc, b.dropped))
    }

    pub fn delete_spec(&self, id: &str) -> Result<(), SpecError> {
        let _g = self.lock();
        if self.get_spec(id)?.is_none() {
            return Err(SpecError::not_found());
        }
        fs::remove_file(self.specs_dir().join(format!("{id}.json"))).map_err(io_error)
    }

    pub fn database(&self) -> Result<Value, SpecError> {
        if let Some(doc) = self.read_store_doc(&self.db_path())? {
            return if database_shape_ok(&doc) {
                Ok(normalize_loaded_database(doc))
            } else {
                Err(storage_corrupt())
            };
        }
        Ok(json!({
            "schema_version": 2,
            "id": SHARED_DB_ID,
            "name": SHARED_DB_NAME,
            "linux": { "entries": [] },
            "windows": { "entries": [] },
            "macos": { "entries": [] },
            "stripped_fields": {},
            "updated_at": null,
            "updated_by": null,
        }))
    }

    pub fn database_summary(&self) -> Result<Value, SpecError> {
        let db = self.database()?;
        let mut items = Vec::new();
        for kind in ["linux", "windows", "macos"] {
            for e in entries_of(&db, kind) {
                let p = e.get("profile").cloned().unwrap_or(Value::Null);
                items.push(json!({
                    "id": e.get("id").cloned().unwrap_or(Value::Null),
                    "kind": kind,
                    "label": entry_label(kind, &p),
                    "added_at": e.get("added_at").cloned().unwrap_or(Value::Null),
                }));
            }
        }
        let lx = entries_of(&db, "linux").len();
        let win = entries_of(&db, "windows").len();
        let mac = entries_of(&db, "macos").len();
        let mut kinds = Vec::new();
        if lx > 0 {
            kinds.push("linux");
        }
        if win > 0 {
            kinds.push("windows");
        }
        if mac > 0 {
            kinds.push("macos");
        }
        Ok(json!({
            "id": SHARED_DB_ID,
            "name": SHARED_DB_NAME,
            "entries": lx + win + mac,
            "limit": MAX_SHARED_DB_ENTRIES,
            "kinds": kinds,
            "distribution": { "linux": lx, "windows": win, "macos": mac, "pc": lx },
            "stripped_fields": db.get("stripped_fields").cloned().unwrap_or_else(|| json!({})),
            "updated_at": db.get("updated_at").cloned().unwrap_or(Value::Null),
            "updated_by": db.get("updated_by").cloned().unwrap_or(Value::Null),
            "items": items,
        }))
    }

    fn intake(body: &Value) -> Result<(ImportMode, DbReport), SpecError> {
        // Scan the outer envelope too so tokens alongside `content` are still rejected.
        let mut envelope = body.clone();
        if let Some(o) = envelope.as_object_mut() {
            o.remove("content");
        }
        inspect(&envelope, "")?;
        let mode = ImportMode::parse(body.get("mode"))?;
        let target_os = body
            .get("os")
            .or_else(|| body.get("kind"))
            .and_then(Value::as_str);
        let content = body.get("content").cloned().unwrap_or(Value::Null);
        let parsed = parse_database_input(&content)?;
        Ok((mode, sanitize_database_with_os(&parsed, target_os)))
    }

    pub fn import_database(
        &self,
        actor: Option<&str>,
        body: &Value,
        now: &str,
    ) -> Result<ImportOutcome, SpecError> {
        let (mode, report) = Self::intake(body)?;
        if !report.valid() {
            let mut e = SpecError::new(
                400,
                "invalid_database",
                "有条目未通过校验，未保存。请先「校验并预览」修正后再导入。",
            );
            e.path = report
                .errors
                .first()
                .and_then(|x| x.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string);
            return Err(e);
        }
        let _g = self.lock();
        let (mut db, out) = Self::merge_import(self.database()?, report, mode, now, actor)?;
        db["updated_at"] = json!(now);
        db["updated_by"] = json!(actor);
        self.write_json(&self.db_path(), &db)?;
        Ok(out)
    }

    pub fn preview_database(&self, body: &Value) -> Result<DbReport, SpecError> {
        let (mode, mut report) = Self::intake(body)?;
        if report.entries() > 0 {
            let db = self.database()?;
            match Self::merge_import(db, report.clone(), mode, "", None) {
                Ok(_) => {}
                Err(e) if e.status >= 500 => return Err(e),
                Err(e) => report
                    .errors
                    .push(json!({ "index": null, "message": e.message })),
            }
        }
        Ok(report)
    }

    /// Shared merge/validation path for import and preview so dry-run and real import cannot disagree.
    fn merge_import(
        mut db: Value,
        report: DbReport,
        mode: ImportMode,
        now: &str,
        actor: Option<&str>,
    ) -> Result<(Value, ImportOutcome), SpecError> {
        let incoming: [(&str, Vec<Value>); 3] = [
            (
                "macos",
                report
                    .macos_corpus
                    .as_ref()
                    .and_then(|c| c.get("profiles"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
            (
                "linux",
                report
                    .linux_corpus
                    .as_ref()
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
            (
                "windows",
                report
                    .windows_corpus
                    .as_ref()
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
        ];
        let mut out = ImportOutcome {
            mode,
            added: 0,
            duplicates: 0,
            replaced: 0,
            report,
        };
        for (kind, profiles) in incoming {
            if profiles.is_empty() {
                continue;
            }
            let mut section = db[kind].as_object().cloned().unwrap_or_default();
            let mut entries: Vec<Value> = section
                .get("entries")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if mode == ImportMode::Replace {
                out.replaced += entries.len();
                entries.clear();
                if kind == "macos" {
                    for k in ["macos_versions", "apple_ouis", "arch_weights"] {
                        section.remove(k);
                    }
                }
            }
            let mut seen: std::collections::HashSet<String> = entries
                .iter()
                .filter_map(|e| e.get("profile"))
                .map(canonical)
                .collect();
            for p in profiles {
                if !seen.insert(canonical(&p)) {
                    out.duplicates += 1;
                    continue;
                }
                entries.push(json!({
                    "id": Self::new_id("ce")?,
                    "profile": p,
                    "added_at": now,
                    "added_by": actor,
                }));
                out.added += 1;
            }
            section.insert("entries".into(), Value::Array(entries));
            if kind == "macos" {
                Self::merge_mac_extras(&mut section, out.report.macos_corpus.as_ref());
            }
            db[kind] = Value::Object(section);
        }
        if let Some(o) = db.as_object_mut() {
            o.remove("pc");
            o.insert("schema_version".into(), json!(2));
        }
        Self::check_final_database(&db)?;
        for kind in ["linux", "windows", "macos"] {
            if entries_of(&db, kind).is_empty() {
                continue;
            }
            let bytes = serde_json::to_vec(&corpus_of(&db, kind)).map_or(usize::MAX, |b| b.len());
            if bytes > MAX_PAYLOAD_BYTES {
                return Err(corpus_too_large(kind));
            }
        }
        for (kind, label) in [
            ("linux", "Linux"),
            ("windows", "Windows"),
            ("macos", "macOS"),
        ] {
            let n = entries_of(&db, kind).len();
            if n > MAX_PROFILES_PER_DB {
                return Err(SpecError::new(
                    409,
                    "limit_reached",
                    format!(
                        "共享真机数据库每种系统最多 {MAX_PROFILES_PER_DB} 条模板，导入后 {label} 将有 {n} 条；未保存。可改用「按系统替换」或先删除部分模板。"
                    ),
                ));
            }
        }
        let mut stripped: BTreeMap<String, usize> = match db.get("stripped_fields") {
            None => BTreeMap::new(),
            Some(v) => serde_json::from_value(v.clone()).map_err(|_| storage_corrupt())?,
        };
        for (k, n) in &out.report.dropped.stripped {
            *stripped.entry(k.clone()).or_default() += n;
        }
        db["stripped_fields"] = json!(stripped);
        Ok((db, out))
    }

    fn check_final_database(db: &Value) -> Result<(), SpecError> {
        let profiles: Vec<Value> = entries_of(db, "macos")
            .iter()
            .filter_map(|e| e.get("profile").cloned())
            .collect();
        if let Some(w) = db["macos"].get("arch_weights") {
            arch_weights_cover(w, &profiles)
                .map_err(|m| SpecError::new(400, "invalid_database", m))?;
        }
        let own: Vec<String> = db["macos"]
            .get("macos_versions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.get("product_version").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        let pool = if own.is_empty() {
            bundled_product_versions()
        } else {
            own
        };
        for p in &profiles {
            // Without explicit min_macos, kin-computer applies the matched bundled base template's floor.
            let s = |k: &str| p.get(k).and_then(Value::as_str);
            let model = s("model_identifier").unwrap_or("?");
            let min = effective_min_macos(
                model,
                s("arch").unwrap_or(""),
                s("chip_brand"),
                s("model_name"),
                s("min_macos"),
            );
            if !pool_has_release_for(&pool, min) {
                return Err(SpecError::new(
                    400,
                    "invalid_database",
                    format!(
                        "macOS 模板 {model} 的 min_macos {min} 高于版本池中的所有版本（{}；未带 macos_versions 时用 kin-computer 内置版本池），kin-computer 会拒收整个库",
                        pool.join(" / ")
                    ),
                ));
            }
        }
        Ok(())
    }

    fn merge_mac_extras(section: &mut Map<String, Value>, corpus: Option<&Value>) {
        let Some(c) = corpus else { return };
        if let Some(new) = c.get("macos_versions").and_then(Value::as_array) {
            let mut list = section
                .get("macos_versions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for v in new {
                let pv = v.get("product_version");
                if !list.iter().any(|x| x.get("product_version") == pv) {
                    list.push(v.clone());
                }
            }
            list.truncate(MAX_MACOS_VERSIONS);
            section.insert("macos_versions".into(), Value::Array(list));
        }
        if let Some(new) = c.get("apple_ouis").and_then(Value::as_array) {
            let mut list = section
                .get("apple_ouis")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for o in new {
                if !list.contains(o) {
                    list.push(o.clone());
                }
            }
            list.truncate(MAX_APPLE_OUIS);
            section.insert("apple_ouis".into(), Value::Array(list));
        }
        if let Some(w) = c.get("arch_weights") {
            section.insert("arch_weights".into(), w.clone());
        }
    }

    pub fn delete_database_entry(
        &self,
        actor: Option<&str>,
        id: &str,
        now: &str,
    ) -> Result<(), SpecError> {
        if !ENTRY_ID.is_match(id) {
            return Err(SpecError::not_found());
        }
        let _g = self.lock();
        let mut db = self.database()?;
        let mut hit = false;
        for kind in ["linux", "windows", "macos", "pc"] {
            if let Some(list) = db
                .get_mut(kind)
                .and_then(|s| s.get_mut("entries"))
                .and_then(Value::as_array_mut)
            {
                let before = list.len();
                list.retain(|e| e.get("id").and_then(Value::as_str) != Some(id));
                hit |= list.len() != before;
            }
        }
        if !hit {
            return Err(SpecError::not_found());
        }
        Self::check_final_database(&db)?;
        db["updated_at"] = json!(now);
        db["updated_by"] = json!(actor);
        self.write_json(&self.db_path(), &db)
    }

    pub fn clear_database(
        &self,
        actor: Option<&str>,
        kind: &str,
        now: &str,
    ) -> Result<usize, SpecError> {
        let kinds: &[&str] = match kind {
            "macos" => &["macos"],
            "linux" | "pc" => &["linux"],
            "windows" => &["windows"],
            "all" => &["linux", "windows", "macos"],
            _ => {
                return Err(SpecError::new(
                    400,
                    "invalid_kind",
                    "kind 应为 linux、windows、macos、pc 或 all",
                ));
            }
        };
        let _g = self.lock();
        let mut db = self.database()?;
        let mut removed = 0;
        for k in kinds {
            removed += entries_of(&db, k).len();
            db[*k] = json!({ "entries": [] });
            if *k == "linux" {
                if let Some(o) = db.as_object_mut() {
                    o.remove("pc");
                }
            }
        }
        if kind == "all" {
            db["stripped_fields"] = json!({});
        }
        db["updated_at"] = json!(now);
        db["updated_by"] = json!(actor);
        self.write_json(&self.db_path(), &db)?;
        Ok(removed)
    }

    pub fn resolve(&self, req: &SourceRequest) -> Result<Value, SpecError> {
        match req.source {
            ComputerSource::Builtin | ComputerSource::Synthetic => Err(SpecError::new(
                400,
                "invalid_computer_source",
                "内置真机池或算法合成模式不需要解析自定义库",
            )),
            ComputerSource::CustomSpec => {
                let id = req.spec_id.as_deref().ok_or_else(|| {
                    SpecError::new(
                        400,
                        "computer_spec_required",
                        "computer_source=custom_spec 需要 computer_spec_id",
                    )
                })?;
                self.get_spec(id)?.ok_or_else(SpecError::not_found)
            }
            ComputerSource::UserDb | ComputerSource::MergedPreferUser => {
                match req.db_id.as_deref() {
                    None | Some(SHARED_DB_ID) => self.database(),
                    Some(_) => Err(SpecError::not_found()),
                }
            }
        }
    }

    pub fn slot_dir(&self, vm_id: &str) -> Option<PathBuf> {
        VM_ID
            .is_match(vm_id)
            .then(|| self.root.join("slots").join(vm_id))
    }

    pub fn export_slot_pin(&self, vm_id: &str, dest: &Path) -> std::io::Result<bool> {
        let Some(dir) = self.slot_dir(vm_id) else {
            return Ok(false);
        };
        match self.checked_dir(&dir, false) {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(e) => return Err(std::io::Error::other(e.message)),
        }
        let mut copied = false;
        for f in PINNED_FILES {
            let bytes = match read_regular(&dir.join(f), MAX_PAYLOAD_BYTES as u64) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if !copied {
                fs::DirBuilder::new().mode(0o700).create(dest)?;
                copied = true;
            }
            write_private_atomic(&dest.join(f), &bytes)?;
        }
        Ok(copied)
    }

    pub fn forget_slot_pin(&self, vm_id: &str) {
        if let Some(dir) = self.safe_slot_dir(vm_id) {
            let _ = fs::remove_dir_all(dir);
        }
    }

    pub fn import_slot_pin(
        &self,
        vm_id: &str,
        src: &Path,
        file: &str,
        sha256: &str,
    ) -> Result<(), SpecError> {
        let damaged = || {
            SpecError::new(
                409,
                "computer_spec_snapshot_missing",
                "回收站中的固定副本缺失或与槽位记录不一致",
            )
        };
        if !PINNED_FILES.contains(&file) || sha256.is_empty() {
            return Err(damaged());
        }
        let bytes =
            read_regular(&src.join(file), MAX_PAYLOAD_BYTES as u64).map_err(|_| damaged())?;
        if sha256_hex(&bytes) != sha256 {
            return Err(damaged());
        }
        let dir = self
            .slot_dir(vm_id)
            .ok_or_else(|| SpecError::new(400, "invalid_id", "槽位 id 无效"))?;
        self.ensure_dir(&dir)?;
        for f in PINNED_FILES {
            if f != file {
                let _ = fs::remove_file(dir.join(f));
            }
        }
        write_private_atomic(&dir.join(file), &bytes).map_err(io_error)
    }

    /// `merged_prefer_user` with empty DB pins nothing (entries=0) and falls back to builtin; `user_db` fails.
    pub fn pin_for_slot(
        &self,
        vm_id: &str,
        source: ComputerSource,
        doc: &Value,
        target_os: &str,
        now: &str,
    ) -> Result<Value, SpecError> {
        let dir = self
            .slot_dir(vm_id)
            .ok_or_else(|| SpecError::new(400, "invalid_id", "槽位 id 无效"))?;
        let (file, content, entries) = match source {
            ComputerSource::CustomSpec => {
                if doc.get("os").and_then(Value::as_str) != Some(target_os) {
                    return Err(SpecError::new(
                        400,
                        "computer_os_mismatch",
                        "模拟计算机系统与所选自定义规格的系统不一致",
                    ));
                }
                (Some("spec.json"), spec_kin_file(doc), 1)
            }
            ComputerSource::UserDb | ComputerSource::MergedPreferUser => {
                let (file, kind) = match target_os {
                    "macos" => ("macos-corpus.json", "macos"),
                    "windows" => ("windows-corpus.json", "windows"),
                    _ => ("linux-corpus.json", "linux"),
                };
                let n = entries_of(doc, kind).len();
                if n == 0 {
                    if source == ComputerSource::UserDb {
                        return Err(database_empty_error(target_os));
                    }
                    (None, Value::Null, 0)
                } else {
                    (Some(file), corpus_of(doc, kind), n)
                }
            }
            ComputerSource::Builtin | ComputerSource::Synthetic => {
                return Err(SpecError::new(
                    400,
                    "invalid_computer_source",
                    "内置真机池或算法合成模式不需要固定副本",
                ));
            }
        };
        self.ensure_dir(&dir)?;
        for f in PINNED_FILES {
            if Some(f) != file {
                let _ = fs::remove_file(dir.join(f));
            }
        }
        let id_key = if source == ComputerSource::CustomSpec {
            "spec_id"
        } else {
            "db_id"
        };
        let mut snap = json!({
            "source": source.as_str(),
            id_key: doc.get("id").cloned().unwrap_or(Value::Null),
            "name": doc.get("name").cloned().unwrap_or(Value::Null),
            "os": target_os,
            "file": file,
            "entries": entries,
            "pinned_at": now,
        });
        if let Some(f) = file {
            // Must be compact JSON: kin-computer's 2 MiB cap counts serialized bytes.
            let text = serde_json::to_vec(&content)
                .map_err(|e| SpecError::new(500, "storage_failed", format!("序列化失败：{e}")))?;
            if text.len() > MAX_PAYLOAD_BYTES {
                return Err(corpus_too_large(target_os));
            }
            write_private_atomic(&dir.join(f), &text).map_err(io_error)?;
            snap["sha256"] = json!(sha256_hex(&text));
        }
        if let Some(m) = source.corpus_mode() {
            snap["corpus_mode"] = json!(m);
        }
        if source == ComputerSource::CustomSpec {
            let hw = doc.get("hardware");
            let pick = |k: &str| hw.and_then(|h| h.get(k)).cloned().unwrap_or(Value::Null);
            snap["summary"] = if target_os == "macos" {
                json!({ "model": pick("model_identifier"), "chip": pick("chip_brand"), "ram_gb": pick("ram_gb") })
            } else {
                json!({ "model": pick("product_name"), "cpu": pick("cpu_model"), "ram_gb": pick("ram_gb") })
            };
        }
        Ok(snap)
    }

    pub fn unpin_slot(&self, vm_id: &str) {
        if let Some(dir) = self.safe_slot_dir(vm_id) {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// Removes orphan pins older than `grace_ms` so in-flight creates between pinning and record write are spared.
    pub fn sweep_orphan_pins(
        &self,
        keep: &dyn Fn(&str) -> bool,
        now_ms: i64,
        grace_ms: i64,
    ) -> Vec<String> {
        let slots = self.root.join("slots");
        if !matches!(self.checked_dir(&slots, false), Ok(true)) {
            return Vec::new();
        }
        let Ok(rd) = fs::read_dir(&slots) else {
            return Vec::new();
        };
        let mut removed = Vec::new();
        for e in rd.flatten() {
            let Ok(id) = e.file_name().into_string() else {
                continue;
            };
            if !VM_ID.is_match(&id) || keep(&id) {
                continue;
            }
            let modified_ms = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64);
            if modified_ms.is_none_or(|ms| ms + grace_ms > now_ms) {
                continue;
            }
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if fs::remove_dir_all(e.path()).is_ok() {
                removed.push(id);
            }
        }
        removed.sort();
        removed
    }
}

pub fn sweep_orphan_slot_pins(
    project_root: &str,
    env: &SlotEnv,
    trash: &crate::trash::SlotTrash,
    now_ms: i64,
) -> Result<Vec<String>, String> {
    // Entry names are `<id>.<epoch_ms>.<hex>`; unreadable/damaged bin entries still protect their slot's pin.
    let held: std::collections::HashSet<String> = trash
        .list_all()
        .map_err(|e| format!("list trash: {e}"))?
        .into_iter()
        .filter_map(|l| l.name.split('.').next().map(str::to_string))
        .collect();
    let vms = Path::new(project_root).join("vms");
    let keep = |id: &str| held.contains(id) || vms.join(format!("{id}.json")).exists();
    let store = ComputerSpecStore::new(computer_specs_root(project_root, env));
    Ok(store.sweep_orphan_pins(&keep, now_ms, crate::trash::UNFINISHED_GRACE_MS))
}

fn corpus_of(doc: &Value, kind: &str) -> Value {
    let profiles: Vec<Value> = entries_of(doc, kind)
        .iter()
        .filter_map(|e| e.get("profile").cloned())
        .collect();
    if kind != "macos" {
        return Value::Array(profiles);
    }
    let mut corpus = json!({ "schema_version": 2, "profiles": profiles });
    for k in ["macos_versions", "apple_ouis", "arch_weights"] {
        if let Some(v) = doc["macos"].get(k).filter(|v| match v {
            Value::Array(a) => !a.is_empty(),
            v => !v.is_null(),
        }) {
            corpus[k] = v.clone();
        }
    }
    corpus
}

fn corpus_too_large(os: &str) -> SpecError {
    SpecError::new(
        400,
        "corpus_too_large",
        format!(
            "{} 模板合计超过 2 MiB（kin-computer 单个语料文件上限），未保存。请删减模板或改用「按系统替换」。",
            if os == "macos" { "macOS" } else { "PC" }
        ),
    )
}

fn database_empty_error(os: &str) -> SpecError {
    SpecError::new(
        400,
        "computer_db_empty",
        match os {
            "macos" => {
                "共享真机数据库还没有 macOS 机型模板。请先在「规格」页导入，或改选算法生成的虚拟机环境。"
            }
            "windows" => {
                "共享真机数据库还没有 Windows 机型模板。请先在「规格」页导入，或改选算法生成的虚拟机环境。"
            }
            _ => {
                "共享真机数据库还没有 Linux DMI 模板。请先在「规格」页导入，或改选算法生成的虚拟机环境。"
            }
        },
    )
}

pub fn database_supports(doc: &Value, os: &str) -> bool {
    match os {
        "linux" => !entries_of(doc, "linux").is_empty(),
        "windows" => !entries_of(doc, "windows").is_empty(),
        "macos" => !entries_of(doc, "macos").is_empty(),
        _ => false,
    }
}

pub fn database_empty(os: &str) -> SpecError {
    database_empty_error(os)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputerInput {
    pub flag: &'static str,
    pub path: String,
    pub corpus_mode: Option<&'static str>,
}

impl ComputerInput {
    pub fn required_flags(&self) -> Vec<&'static str> {
        let mut v = vec![self.flag];
        if self.corpus_mode.is_some() {
            v.push("--corpus-mode");
        }
        v
    }
}

pub fn record_computer_source(vm: &JsValue) -> ComputerSource {
    vm.get("computer_source")
        .and_then(JsValue::as_str)
        .and_then(ComputerSource::parse)
        .unwrap_or(ComputerSource::Builtin)
}

/// Missing or digest-mismatched pinned copy must error; never silently fall back to builtin.
pub fn slot_computer_input(
    project_root: &str,
    env: &SlotEnv,
    vm: &JsValue,
) -> Result<Option<ComputerInput>, SpecError> {
    let source = record_computer_source(vm);
    if matches!(source, ComputerSource::Builtin | ComputerSource::Synthetic) {
        return Ok(None);
    }
    let missing = || {
        SpecError::new(
            409,
            "computer_spec_snapshot_missing",
            "槽位的自定义规格 / 真机库固定副本缺失或已损坏，无法按原来源重建计算机",
        )
    };
    let snap = vm.get("computer_spec_snapshot").ok_or_else(missing)?;
    if source == ComputerSource::MergedPreferUser
        && snap.get("file").is_some_and(JsValue::is_null)
        && snap.get("entries").and_then(JsValue::as_f64) == Some(0.0)
    {
        return Ok(None);
    }
    let file = snap.get("file").and_then(JsValue::as_str).unwrap_or("");
    let os = snap.get("os").and_then(JsValue::as_str).unwrap_or("");
    let digest = snap.get("sha256").and_then(JsValue::as_str).unwrap_or("");
    if !PINNED_FILES.contains(&file) || digest.is_empty() {
        return Err(missing());
    }
    let id = vm.get("id").and_then(JsValue::as_str).unwrap_or("");
    let store = ComputerSpecStore::new(computer_specs_root(project_root, env));
    let path = store.safe_slot_dir(id).ok_or_else(missing)?.join(file);
    let bytes = read_regular(&path, MAX_PAYLOAD_BYTES as u64).map_err(|_| missing())?;
    if sha256_hex(&bytes) != digest {
        return Err(missing());
    }
    if !pinned_content_ok(file, os, &bytes) {
        return Err(missing());
    }
    let flag = match file {
        "spec.json" => "--spec-file",
        "macos-corpus.json" => "--macos-corpus",
        "linux-corpus.json" => "--linux-corpus",
        "windows-corpus.json" => "--windows-corpus",
        _ => "--pc-corpus",
    };
    if (flag == "--spec-file") != (source == ComputerSource::CustomSpec) {
        return Err(missing());
    }
    Ok(Some(ComputerInput {
        flag,
        path: path.to_string_lossy().into_owned(),
        corpus_mode: source.corpus_mode(),
    }))
}

const PC_KIN_SECTIONS: &[(&str, &[(&str, &str)])] = &[
    (
        "system",
        &[
            ("manufacturer", "Manufacturer"),
            ("product_name", "Product Name"),
            ("version", "Version"),
            ("sku", "SKU Number"),
            ("family", "Family"),
        ],
    ),
    (
        "bios",
        &[
            ("bios_vendor", "Vendor"),
            ("bios_version", "Version"),
            ("bios_date", "Release Date"),
        ],
    ),
    (
        "baseboard",
        &[
            ("board_manufacturer", "Manufacturer"),
            ("board_product", "Product Name"),
        ],
    ),
    ("chassis", &[("chassis_type", "Type")]),
    (
        "processor",
        &[
            ("cpu_model", "Version"),
            ("cpuid_vendor", "cpuid_vendor"),
            ("cores", "cores"),
            ("threads", "threads"),
        ],
    ),
    ("disk_hint", &[("disk_model", "model")]),
];

/// Digest match alone is insufficient: verify pinned bytes match kin-computer's structure and contain no secrets.
fn pinned_content_ok(file: &str, os: &str, bytes: &[u8]) -> bool {
    let Ok(doc) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    if inspect(&doc, "").is_err() {
        return false;
    }
    let mac = |p: &Value| {
        p.get("model_identifier")
            .and_then(Value::as_str)
            .is_some_and(|m| !m.trim().is_empty())
    };
    let pc = |p: &Value| {
        p.is_object()
            && PC_KIN_SECTIONS
                .iter()
                .all(|(k, _)| p.get(*k).is_none_or(Value::is_object))
            && ["system", "bios", "baseboard", "processor"]
                .iter()
                .any(|k| p.get(*k).is_some_and(Value::is_object))
    };
    let all = |a: Option<&Vec<Value>>, f: &dyn Fn(&Value) -> bool| {
        a.is_some_and(|a| !a.is_empty() && a.iter().all(f))
    };
    match (file, os == "macos") {
        ("spec.json", true) => mac(&doc),
        ("spec.json", false) => pc(&doc),
        ("macos-corpus.json", true) => {
            doc.get("schema_version").and_then(Value::as_u64) == Some(2)
                && all(doc.get("profiles").and_then(Value::as_array), &mac)
        }
        ("pc-corpus.json" | "linux-corpus.json" | "windows-corpus.json", false) => {
            all(doc.as_array(), &pc)
        }
        _ => false,
    }
}

fn spec_input_from_kin(kin: &Map<String, Value>, os: &str, name: &str) -> Value {
    let mut hw = Map::new();
    let mut preset = Map::new();
    let mut mac_oui = Value::Null;
    for (k, v) in kin {
        match k.as_str() {
            "locale" | "theme" | "timezone" => {
                preset.insert(k.clone(), v.clone());
            }
            "mac_oui" => mac_oui = v.clone(),
            "cores" if os == "macos" => {
                for (src, dst) in [
                    ("total", "cores_total"),
                    ("perf", "cores_perf"),
                    ("eff", "cores_eff"),
                ] {
                    if let Some(x) = v.get(src) {
                        hw.insert(dst.into(), x.clone());
                    }
                }
            }
            "macos_product_version" if os == "macos" => {
                hw.insert("macos_version".into(), v.clone());
            }
            "macos_build_version" if os == "macos" => {
                hw.insert("macos_build".into(), v.clone());
            }
            section if os != "macos" && v.is_object() => {
                match PC_KIN_SECTIONS.iter().find(|(s, _)| *s == section) {
                    Some((_, pairs)) => {
                        for (form, smbios) in *pairs {
                            if let Some(x) = v.get(*smbios) {
                                hw.insert((*form).into(), x.clone());
                            }
                        }
                    }
                    None => {
                        hw.insert(k.clone(), v.clone());
                    }
                }
            }
            _ => {
                hw.insert(k.clone(), v.clone());
            }
        }
    }
    json!({ "name": name, "os": os, "hardware": hw, "preset": preset, "mac_oui": mac_oui })
}

pub fn export_slot_source(
    project_root: &str,
    env: &SlotEnv,
    vm: &JsValue,
) -> Result<Option<Value>, SpecError> {
    let source = record_computer_source(vm);
    if matches!(source, ComputerSource::Builtin | ComputerSource::Synthetic) {
        return Ok(None);
    }
    let snap = vm
        .get("computer_spec_snapshot")
        .map(crate::json_bridge::to_serde)
        .unwrap_or(Value::Null);
    let input = slot_computer_input(project_root, env, vm)?;
    let missing = || {
        SpecError::new(
            409,
            "computer_spec_snapshot_missing",
            "槽位的自定义规格 / 真机库固定副本缺失或已损坏，无法导出",
        )
    };
    let content = match input {
        None => Value::Null,
        Some(i) => {
            let bytes = read_regular(Path::new(&i.path), MAX_PAYLOAD_BYTES as u64)
                .map_err(|_| missing())?;
            if Some(sha256_hex(&bytes).as_str()) != snap.get("sha256").and_then(Value::as_str) {
                return Err(missing());
            }
            serde_json::from_slice::<Value>(&bytes).map_err(|_| missing())?
        }
    };
    Ok(Some(json!({
        "source": source.as_str(),
        "spec_id": snap.get("spec_id").cloned().unwrap_or(Value::Null),
        "os": snap.get("os").cloned().unwrap_or(Value::Null),
        "name": snap.get("name").cloned().unwrap_or(Value::Null),
        "sha256": snap.get("sha256").cloned().unwrap_or(Value::Null),
        "content": content,
    })))
}

#[derive(Clone, Debug, PartialEq)]
pub struct PackagedSource {
    pub source: ComputerSource,
    pub os: &'static str,
    pub doc: Value,
}

/// Re-validates imported package `computer_spec` with full intake rules; never trust exported bytes.
pub fn parse_packaged_source(v: &Value) -> Result<PackagedSource, SpecError> {
    inspect(v, "computer_spec")?;
    let bad = |m: &str| SpecError::new(400, "invalid_package", format!("computer_spec：{m}"));
    let o = v.as_object().ok_or_else(|| bad("应为对象"))?;
    let source = o
        .get("source")
        .and_then(Value::as_str)
        .and_then(ComputerSource::parse)
        .filter(|s| !matches!(s, ComputerSource::Builtin | ComputerSource::Synthetic))
        .ok_or_else(|| bad("source 无效"))?;
    let os = match crate::machine_spec::normalize_computer_os(o.get("os").and_then(Value::as_str)) {
        Some(os @ ("linux" | "macos" | "windows")) => os,
        _ => return Err(bad("仅支持 linux、macos 或 windows 系统规格")),
    };
    let name = o
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| {
            !n.is_empty() && n.chars().count() <= 64 && printable(n) && !has_fixed_identifier(n)
        })
        .unwrap_or("导入的规格");
    let content = o.get("content").cloned().unwrap_or(Value::Null);
    let doc = match source {
        ComputerSource::CustomSpec => {
            let kin = content.as_object().ok_or_else(|| bad("content 应为对象"))?;
            let b = sanitize_spec_input(&spec_input_from_kin(kin, os, name))?;
            if b.os != os {
                return Err(bad("规格系统与 os 不一致"));
            }
            let id = o
                .get("spec_id")
                .and_then(Value::as_str)
                .filter(|s| SPEC_ID.is_match(s));
            let mut doc = json!({
                "id": id,
                "name": b.name,
                "os": b.os,
                "hardware": b.hardware,
                "preset": b.preset,
            });
            if let Some(m) = b.mac_oui {
                doc["mac_oui"] = json!(m);
            }
            doc
        }
        _ => {
            let kind = os;
            let mut section = Map::new();
            let mut entries = Vec::new();
            if content.is_null() {
                if source != ComputerSource::MergedPreferUser {
                    return Err(bad("content 缺失"));
                }
            } else {
                let report = sanitize_database_with_os(&parse_database_input(&content)?, Some(os));
                if !report.valid() || report.kinds() != vec![kind] {
                    let first = report
                        .errors
                        .first()
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("模板与系统不一致")
                        .to_string();
                    return Err(SpecError::new(400, "invalid_database", first));
                }
                let corpus = match kind {
                    "macos" => report.macos_corpus,
                    "windows" => report.windows_corpus,
                    _ => report.linux_corpus,
                }
                .unwrap_or(Value::Null);
                let profiles = match &corpus {
                    Value::Array(a) => a.clone(),
                    c => c
                        .get("profiles")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                };
                entries = profiles
                    .into_iter()
                    .map(|p| json!({ "profile": p }))
                    .collect();
                for k in ["macos_versions", "apple_ouis", "arch_weights"] {
                    if let Some(x) = corpus.get(k) {
                        section.insert(k.into(), x.clone());
                    }
                }
            }
            section.insert("entries".into(), Value::Array(entries));
            let mut doc = json!({ "id": SHARED_DB_ID, "name": name });
            doc[kind] = Value::Object(section);
            ComputerSpecStore::check_final_database(&doc)?;
            doc
        }
    };
    Ok(PackagedSource { source, os, doc })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    const MAC_SAMPLE: &str =
        include_str!("../../tests/fixtures/computer-corpus/macos_machine_profiles.sample.json");
    const PC_SAMPLE: &str =
        include_str!("../../tests/fixtures/computer-corpus/pc_dmi_profiles.sample.json");

    fn scratch(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "vm2-custom-spec-{tag}-{}-{}",
            std::process::id(),
            crate::util::random_hex(4).unwrap()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn normalize_key_splits_camel_case() {
        for (k, want) in [
            ("apiKey", "api_key"),
            ("APIKey", "api_key"),
            ("accessToken", "access_token"),
            ("SerialNumber", "serial_number"),
            ("HardwareUUID", "hardware_uuid"),
            ("Serial Number", "serial_number"),
            ("serial-number", "serial_number"),
            ("MLB", "mlb"),
            ("en0_mac", "en0_mac"),
        ] {
            assert_eq!(normalize_key(k), want, "{k}");
        }
    }

    #[test]
    fn camel_case_credential_keys_are_refused() {
        for key in [
            "apiKey",
            "accessToken",
            "refreshToken",
            "clientSecret",
            "APIKey",
        ] {
            let spec = json!({
                "name": "x", "os": "macos",
                "hardware": { "model_identifier": "Mac14,2", "dimm_parts": { key: "abcdef0123456789" } }
            });
            let e = sanitize_spec_input(&spec).unwrap_err();
            assert_eq!(e.code, "secret_detected", "{key}");
        }
    }

    #[test]
    fn secret_shaped_key_is_not_echoed_in_path() {
        let key = "sk-ant-abcdef0123456789";
        let e = inspect(&json!({ "profiles": [{ key: 1 }] }), "").unwrap_err();
        assert_eq!(e.code, "secret_detected");
        let path = e.path.unwrap();
        assert_eq!(path, "profiles[0].<redacted>");
        assert!(!path.contains("sk-"));
        let e = inspect(&json!({ key: 1 }), "").unwrap_err();
        assert_eq!(e.path.as_deref(), Some("<redacted>"));
        let e = inspect(&json!({ "profiles": [{ "password": "x" }] }), "").unwrap_err();
        assert_eq!(e.path.as_deref(), Some("profiles[0].<redacted>"));
    }

    #[test]
    fn orphan_pin_sweep_keeps_live_and_trashed_slots() {
        let root = scratch("sweep");
        let store = ComputerSpecStore::new(&root);
        for id in ["vm-live", "vm-trashed", "vm-gone", "vm-gone-2"] {
            let dir = store.slot_dir(id).unwrap();
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("spec.json"), "{}").unwrap();
        }
        fs::create_dir_all(root.join("slots").join("not.an.id")).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let keep = |id: &str| matches!(id, "vm-live" | "vm-trashed");
        assert!(store.sweep_orphan_pins(&keep, now, 60_000).is_empty());
        let removed = store.sweep_orphan_pins(&keep, now + 120_000, 60_000);
        assert_eq!(removed, ["vm-gone", "vm-gone-2"]);
        assert!(store.slot_dir("vm-live").unwrap().exists());
        assert!(store.slot_dir("vm-trashed").unwrap().exists());
        assert!(!store.slot_dir("vm-gone").unwrap().exists());
        assert!(root.join("slots").join("not.an.id").exists());
        let _ = fs::remove_dir_all(root);
    }

    fn pc_spec(name: &str) -> Value {
        json!({
            "name": name,
            "os": "linux",
            "hardware": {
                "manufacturer": "Dell Inc.",
                "product_name": "OptiPlex 7010",
                "cpu_model": "Intel Core i5-13500",
                "cpuid_vendor": "GenuineIntel",
                "cores": 6,
                "threads": 12,
                "ram_gb": 16,
                "bios_vendor": "Dell Inc.",
                "chassis_type": "Desktop",
                "disk_model": "PM9A1",
                "serial_number": "C02XXXXXXX",
                "hardware_uuid": "501725B8-5020-445C-B5A1-7ABC85CA2107"
            },
            "preset": { "theme": "dark", "locale": "en_US.UTF-8", "timezone": "america/los_angeles" },
            "mac_oui": "3C-22-FB"
        })
    }

    fn mac_spec(name: &str) -> Value {
        json!({
            "name": name,
            "os": "macos",
            "hardware": {
                "model_identifier": "Mac14,2", "model_name": "MacBook Air", "arch": "arm64",
                "chip_brand": "Apple M2", "cores_total": 8, "cores_perf": 4, "cores_eff": 4,
                "threads": 8, "ram_gb": 16, "ssd_model": "APPLE SSD AP0512Z", "macos_version": "15.7.3",
                "macos_build": "24G419",
                "serial_number": "C02XXXXXXX", "hardware_uuid": "501725B8-5020-445C-B5A1-7ABC85CA2107"
            },
            "preset": { "theme": "dark", "locale": "en_US.UTF-8", "timezone": "america/los_angeles" },
            "mac_oui": "3C-22-FB"
        })
    }

    #[test]
    fn computer_source_parses_the_four_choices_only() {
        for s in ["builtin", "user_db", "merged_prefer_user", "custom_spec"] {
            assert_eq!(ComputerSource::parse(s).unwrap().as_str(), s);
        }
        assert_eq!(
            ComputerSource::parse("shared_db"),
            Some(ComputerSource::UserDb)
        );
        assert_eq!(ComputerSource::parse("db"), None);
        assert_eq!(ComputerSource::UserDb.corpus_mode(), Some("replace"));
        assert_eq!(
            ComputerSource::MergedPreferUser.corpus_mode(),
            Some("merge_prefer_custom")
        );
        assert_eq!(ComputerSource::CustomSpec.corpus_mode(), None);
    }

    #[test]
    fn secrets_in_keys_or_values_refuse_the_whole_batch() {
        let cases = [
            json!([{ "model_identifier": "Mac14,2", "api_key": "x" }]),
            json!([{ "model_identifier": "Mac14,2", "nested": { "Refresh-Token": "" } }]),
            json!([{ "model_identifier": "Mac14,2", "note": "sk-ant-api03-abcdefghijk" }]),
            json!([{ "model_identifier": "Mac14,2", "note": "use sk-proj-abcdefgh123" }]),
            json!([{ "model_identifier": "Mac14,2", "note": "ghp_abcdefghijklmnop" }]),
            json!([{ "model_identifier": "Mac14,2", "note": "Bearer eyJhbGciOiJIUzI1NiJ9" }]),
            json!([{ "model_identifier": "Mac14,2", "proxy": "socks5://u:p@1.2.3.4:1080" }]),
            json!([{ "model_identifier": "Mac14,2", "url": "https://user:pw@example.com/x" }]),
            json!([{ "model_identifier": "Mac14,2", "k": "-----BEGIN RSA PRIVATE KEY-----\nMII" }]),
            json!({ "profiles": [{ "model_identifier": "Mac14,2" }], "client_secret": "abc" }),
        ];
        for c in cases {
            let e = parse_database_input(&c).unwrap_err();
            assert_eq!(e.status, 400, "{c}");
            assert_eq!(e.code, "secret_detected", "{c}");
            assert!(!e.message.contains("sk-") && !e.message.contains("eyJ"));
        }
        let text = "{\"model_identifier\":\"Mac14,2\"}\n{\"system\":{\"Manufacturer\":\"x\"},\"password\":\"hunter2\"}\n";
        let e = parse_database_input(&Value::String(text.into())).unwrap_err();
        assert_eq!(e.code, "secret_detected");
        assert_eq!(e.path.as_deref(), Some("line 2.<redacted>"));
    }

    #[test]
    fn ordinary_hardware_strings_are_not_mistaken_for_secrets() {
        let v = json!([{ "model_identifier": "Mac14,2", "note": "Desk-Mini Disk-1 https://www.ubuntu.com/" }]);
        assert!(parse_database_input(&v).is_ok());
        assert!(parse_database_input(&Value::String(MAC_SAMPLE.into())).is_ok());
        assert!(parse_database_input(&Value::String(PC_SAMPLE.into())).is_ok());
    }

    #[test]
    fn forbidden_preset_env_keys_are_refused() {
        let spec = json!({ "name": "x", "os": "linux", "preset": { "env": { "ANTHROPIC_BASE_URL": "http://x" } } });
        let e = sanitize_spec_input(&spec).unwrap_err();
        assert_eq!(e.code, "forbidden_preset_env_key");
        assert_eq!(e.path.as_deref(), Some("preset.env.ANTHROPIC_BASE_URL"));
    }

    #[test]
    fn size_count_and_depth_limits() {
        let big = Value::String("x".repeat(MAX_PAYLOAD_BYTES + 1));
        let e = parse_database_input(&big).unwrap_err();
        assert_eq!((e.status, e.code), (413, "payload_too_large"));

        let many: Vec<Value> = (0..=MAX_PROFILES_PER_DB)
            .map(|_| json!({ "model_identifier": "Mac14,2" }))
            .collect();
        let e = parse_database_input(&Value::Array(many.clone())).unwrap_err();
        assert_eq!(e.code, "too_many_profiles");
        let jsonl = many
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            parse_database_input(&Value::String(jsonl))
                .unwrap_err()
                .code,
            "too_many_profiles"
        );
        assert!(parse_database_input(&Value::Array(many[..MAX_PROFILES_PER_DB].to_vec())).is_ok());

        let deep = json!([{ "a": { "b": { "c": { "d": { "e": { "f": { "g": 1 } } } } } } }]);
        let e = parse_database_input(&deep).unwrap_err();
        assert_eq!(e.code, "too_deep");
        let ok = json!([{ "a": { "b": { "c": { "d": { "e": { "f": 1 } } } } } }]);
        assert!(parse_database_input(&ok).is_ok());
    }

    #[test]
    fn json_array_profiles_object_and_jsonl_all_parse() {
        let arr = parse_database_input(&Value::String(PC_SAMPLE.into())).unwrap();
        assert_eq!(arr.profiles.len(), 3);
        let obj = parse_database_input(&Value::String(MAC_SAMPLE.into())).unwrap();
        assert!(obj.root.contains_key("macos_versions"));
        let pcs: Vec<Value> = serde_json::from_str(PC_SAMPLE).unwrap();
        let ndjson = pcs
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            parse_database_input(&Value::String(ndjson))
                .unwrap()
                .profiles
                .len(),
            3
        );
        let e = parse_database_input(&Value::String("{\"a\":1}\nnot json".into())).unwrap_err();
        assert_eq!(e.code, "invalid_json");
    }

    #[test]
    fn the_real_corpus_survives_the_whitelist_unchanged() {
        let mac = parse_database_input(&Value::String(MAC_SAMPLE.into())).unwrap();
        let r = sanitize_database(&mac);
        assert!(r.valid(), "{:?}", r.errors);
        assert!(r.macos_corpus.is_some());
        assert_eq!(r.kinds(), vec!["macos"]);

        let pc = parse_database_input(&Value::String(PC_SAMPLE.into())).unwrap();
        let r = sanitize_database(&pc);
        assert!(r.valid(), "{:?}", r.errors);
        assert!(r.dropped.ignored.is_empty(), "{:?}", r.dropped.ignored);
        assert_eq!(
            r.pc_corpus.clone().unwrap(),
            serde_json::from_str::<Value>(PC_SAMPLE).unwrap()
        );
        assert_eq!(r.kinds(), vec!["linux"]);
    }

    #[test]
    fn personal_identifiers_are_stripped_and_counted() {
        let mut pcs: Vec<Value> = serde_json::from_str(PC_SAMPLE).unwrap();
        pcs[0]["system"]["Serial Number"] = json!("5CD123ABC");
        pcs[0]["system"]["UUID"] = json!("4C4C4544-0035-3010-8052-B4C04F4E3732");
        pcs[0]["baseboard_serial"] = json!("/ABCDEF/");
        pcs[0]["hostname"] = json!("alices-pc");
        pcs[0]["username"] = json!("alice");
        pcs[0]["full_name"] = json!("Alice Doe");
        pcs[0]["en0_mac"] = json!("a4:83:e7:12:34:56");
        let input = ParsedInput {
            root: Map::new(),
            profiles: pcs,
        };
        let r = sanitize_database(&input);
        assert!(r.valid(), "{:?}", r.errors);
        for k in [
            "serial_number",
            "uuid",
            "baseboard_serial",
            "hostname",
            "username",
            "full_name",
            "en0_mac",
        ] {
            assert!(r.dropped.stripped.contains_key(k), "{k} not reported");
        }
        let stored = r.pc_corpus.clone().unwrap().to_string();
        for needle in [
            "5CD123ABC",
            "4C4C4544",
            "ABCDEF",
            "alices-pc",
            "Alice",
            "12:34:56",
        ] {
            assert!(
                !stored.contains(needle),
                "{needle} reached the stored corpus"
            );
        }
        assert_eq!(
            r.to_json()["distribution"],
            json!({ "linux": 3, "windows": 0, "macos": 0, "pc": 3 })
        );
    }

    #[test]
    fn bad_entries_are_reported_with_their_index() {
        let input = parse_database_input(&json!([
            { "model_identifier": "Mac14,2", "arch": "ppc" },
            { "something": 1 },
            { "system": { "Manufacturer": "Dell" } }
        ]))
        .unwrap();
        let r = sanitize_database(&input);
        assert!(!r.valid());
        assert_eq!(r.errors.len(), 3);
        assert_eq!(r.errors[1]["index"], json!(1));
        assert_eq!(r.entries(), 0);
    }

    #[test]
    fn spec_input_is_validated_and_rebuilt() {
        let mac = sanitize_spec_input(&mac_spec("Air")).unwrap();
        assert_eq!(mac.os, "macos");
        assert_eq!(mac.hardware["model_identifier"], json!("Mac14,2"));
        let win = json!({ "name": "Workstation", "os": "windows", "hardware": {
            "manufacturer": "Example Systems Inc.", "product_name": "Workstation W10",
            "cpu_model": "Intel(R) Core(TM) i5-13500", "ram_gb": 16 } });
        let win_b = sanitize_spec_input(&win).unwrap();
        assert_eq!(win_b.os, "windows");
        let solaris = json!({ "name": "Bad", "os": "solaris", "hardware": {} });
        assert_eq!(
            sanitize_spec_input(&solaris).unwrap_err().path.as_deref(),
            Some("os")
        );

        let b = sanitize_spec_input(&pc_spec("OptiPlex")).unwrap();
        assert_eq!(b.os, "linux");
        assert_eq!(b.mac_oui.as_deref(), Some("3c:22:fb"));
        assert_eq!(b.preset["timezone"], json!("America/Los_Angeles"));
        assert!(!b.hardware.contains_key("serial_number"));
        assert_eq!(b.dropped.stripped.get("hardware_uuid"), Some(&1));

        let mut bad = pc_spec("OptiPlex");
        bad["mac_oui"] = json!("01:00:5e");
        assert_eq!(
            sanitize_spec_input(&bad).unwrap_err().path.as_deref(),
            Some("mac_oui")
        );
        let mut bad = pc_spec("OptiPlex");
        bad["hardware"]["cpuid_vendor"] = json!("CyrixInstead");
        assert_eq!(
            sanitize_spec_input(&bad).unwrap_err().path.as_deref(),
            Some("hardware.cpuid_vendor")
        );
        let mut no_cpu = pc_spec("OptiPlex");
        no_cpu["hardware"]
            .as_object_mut()
            .unwrap()
            .remove("cpu_model");
        assert_eq!(
            sanitize_spec_input(&no_cpu).unwrap_err().path.as_deref(),
            Some("hardware.cpu_model")
        );
    }

    #[test]
    fn spec_file_is_one_flat_kin_computer_template() {
        let store = ComputerSpecStore::new(scratch("specfile"));
        let pc = json!({ "name": "Dell", "os": "linux", "hardware": {
            "manufacturer": "Dell Inc.", "product_name": "Latitude 7440", "cpu_model": "i7-1365U",
            "cpuid_vendor": "GenuineIntel", "cores": 10, "threads": 12, "ram_gb": 32,
            "bios_vendor": "Dell Inc.", "chassis_type": "Notebook", "disk_model": "PM9A1",
            "serial_number": "C02XXXXXXX", "hardware_uuid": "501725B8-5020-445C-B5A1-7ABC85CA2107" },
            "preset": { "theme": "dark", "locale": "en_US.UTF-8", "timezone": "america/los_angeles" },
            "mac_oui": "3C-22-FB" });
        let (doc, _) = store
            .create_spec(Some("u-a"), &pc, "2026-01-01T00:00:00.000Z")
            .unwrap();
        let f = spec_kin_file(&doc);
        assert_eq!(
            f["system"],
            json!({ "Manufacturer": "Dell Inc.", "Product Name": "Latitude 7440" })
        );
        assert_eq!(
            f["processor"],
            json!({ "Version": "i7-1365U", "cpuid_vendor": "GenuineIntel", "cores": 10, "threads": 12 })
        );
        assert_eq!(f["ram_gb"], 32);
        assert_eq!(f["chassis"], json!({ "Type": "Notebook" }));
        assert_eq!(f["disk_hint"], json!({ "model": "PM9A1" }));
        assert_eq!(f["mac_oui"], "3c:22:fb");
        assert_eq!(f["timezone"], "America/Los_Angeles");
        assert!(f.get("profile").is_none() && f.get("kind").is_none());
        let s = f.to_string();
        assert!(!s.contains("C02XXXXXXX") && !s.contains("501725B8"));
    }

    #[test]
    fn one_shared_store_every_member_reads_and_changes_and_files_are_0600() {
        let root = scratch("shared");
        let store = ComputerSpecStore::new(&root);
        let now = "2026-01-01T00:00:00.000Z";
        let (a_spec, _) = store.create_spec(Some("u-a"), &pc_spec("A"), now).unwrap();
        let a_id = a_spec["id"].as_str().unwrap().to_string();
        assert_eq!(a_spec["created_by"], "u-a");
        assert!(a_spec.get("owner_user_id").is_none() && a_spec.get("shared").is_none());
        let out = store
            .import_database(Some("u-a"), &json!({ "content": PC_SAMPLE }), now)
            .unwrap();
        assert_eq!((out.added, out.duplicates), (3, 0));
        let out_mac = store
            .import_database(Some("u-b"), &json!({ "content": MAC_SAMPLE }), now)
            .unwrap();
        assert_eq!((out_mac.added, out_mac.duplicates), (2, 0));

        assert_eq!(store.list_specs().unwrap().len(), 1);
        let sum = store.database_summary().unwrap();
        assert_eq!(sum["id"], "shared");
        assert_eq!(
            sum["distribution"],
            json!({ "linux": 3, "windows": 0, "macos": 2, "pc": 3 })
        );
        assert_eq!(sum["kinds"], json!(["linux", "macos"]));
        assert_eq!(sum["updated_by"], "u-b");
        assert_eq!(sum["items"].as_array().unwrap().len(), 5);
        assert!(
            !sum.to_string().contains("\"profile\""),
            "the summary carries no profile content"
        );
        let (upd, _) = store
            .update_spec(Some("u-b"), &a_id, &pc_spec("A by B"), now)
            .unwrap();
        assert_eq!(
            (
                upd["name"].as_str(),
                upd["created_by"].as_str(),
                upd["updated_by"].as_str()
            ),
            (Some("A by B"), Some("u-a"), Some("u-b"))
        );
        let req = SourceRequest {
            source: ComputerSource::CustomSpec,
            db_id: None,
            spec_id: Some(a_id.clone()),
        };
        assert_eq!(store.resolve(&req).unwrap()["name"], "A by B");
        let req = SourceRequest {
            source: ComputerSource::UserDb,
            db_id: None,
            spec_id: None,
        };
        let db_doc = store.resolve(&req).unwrap();
        assert!(database_supports(&db_doc, "linux"));
        assert!(database_supports(&db_doc, "macos"));
        assert!(!database_supports(&db_doc, "windows"));
        let req = SourceRequest {
            source: ComputerSource::UserDb,
            db_id: Some("shared".into()),
            spec_id: None,
        };
        assert!(store.resolve(&req).is_ok());
        let req = SourceRequest {
            source: ComputerSource::UserDb,
            db_id: Some("cdb_0123456789abcdef".into()),
            spec_id: None,
        };
        assert_eq!(store.resolve(&req).unwrap_err().status, 404);

        let out = store
            .import_database(Some("u-a"), &json!({ "content": PC_SAMPLE }), now)
            .unwrap();
        assert_eq!((out.added, out.duplicates), (0, 3));
        let one_pc: Vec<Value> =
            serde_json::from_str::<Vec<Value>>(PC_SAMPLE).unwrap()[..1].to_vec();
        let out = store
            .import_database(
                Some("u-a"),
                &json!({ "mode": "replace", "content": Value::Array(one_pc) }),
                now,
            )
            .unwrap();
        assert_eq!((out.added, out.replaced), (1, 3));
        assert_eq!(
            store.database_summary().unwrap()["distribution"],
            json!({ "linux": 1, "windows": 0, "macos": 2, "pc": 1 })
        );
        assert_eq!(
            store
                .import_database(None, &json!({ "mode": "wipe", "content": PC_SAMPLE }), now)
                .unwrap_err()
                .path
                .as_deref(),
            Some("mode")
        );

        let first_id = store.database_summary().unwrap()["items"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        store
            .delete_database_entry(Some("u-b"), &first_id, now)
            .unwrap();
        assert_eq!(
            store
                .delete_database_entry(None, &first_id, now)
                .unwrap_err()
                .status,
            404
        );
        assert_eq!(store.database_summary().unwrap()["entries"], 2);
        store
            .import_database(Some("u-a"), &json!({ "content": PC_SAMPLE }), now)
            .unwrap();
        assert_eq!(store.clear_database(None, "pc", now).unwrap(), 3);
        assert_eq!(
            store.clear_database(None, "bogus", now).unwrap_err().code,
            "invalid_kind"
        );
        assert_eq!(store.clear_database(None, "all", now).unwrap(), 2);
        store.delete_spec(&a_id).unwrap();
        assert_eq!(store.delete_spec(&a_id).unwrap_err().status, 404);

        let f = root.join("database.json");
        assert_eq!(
            fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(root.join("specs"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert!(!root.join("users").exists() && !root.join("global").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn traversal_ids_never_reach_the_filesystem() {
        let root = scratch("trav");
        let store = ComputerSpecStore::new(root.join("computer-specs"));
        fs::write(root.join("secret.json"), "{\"id\":\"x\"}").unwrap();
        let now = "2026-01-01T00:00:00.000Z";
        for id in [
            "../../secret",
            "..%2F..%2Fsecret",
            "cs_../../x",
            "cs_0123456789abcdeg",
            "/etc/passwd",
            "ce_../x",
        ] {
            assert!(store.get_spec(id).unwrap().is_none(), "{id}");
            assert_eq!(store.delete_spec(id).unwrap_err().status, 404);
            assert_eq!(
                store
                    .update_spec(None, id, &pc_spec("x"), now)
                    .unwrap_err()
                    .status,
                404
            );
            assert_eq!(
                store
                    .delete_database_entry(None, id, now)
                    .unwrap_err()
                    .status,
                404
            );
        }
        assert!(store.slot_dir("../vm").is_none());
        assert!(root.join("secret.json").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn shared_capacity_limits() {
        let store = ComputerSpecStore::new(scratch("limits"));
        let now = "2026-01-01T00:00:00.000Z";
        let pcs = |tag: &str| -> Value {
            let base: Value = serde_json::from_str::<Vec<Value>>(PC_SAMPLE).unwrap()[0].clone();
            Value::Array(
                (0..MAX_PROFILES_PER_DB)
                    .map(|i| {
                        let mut p = base.clone();
                        p["system"]["Version"] = json!(format!("{tag}-{i}"));
                        p
                    })
                    .collect(),
            )
        };
        store
            .import_database(None, &json!({ "content": pcs("a") }), now)
            .unwrap();
        let e = store
            .import_database(None, &json!({ "content": pcs("b") }), now)
            .unwrap_err();
        assert_eq!((e.status, e.code), (409, "limit_reached"));
        assert_eq!(
            store.database_summary().unwrap()["entries"],
            MAX_PROFILES_PER_DB,
            "a refused import writes nothing"
        );
        store
            .import_database(
                None,
                &json!({ "mode": "replace", "content": pcs("b") }),
                now,
            )
            .unwrap();
        for i in 0..MAX_SHARED_SPECS {
            store
                .create_spec(Some("u-a"), &pc_spec(&format!("s{i}")), now)
                .unwrap();
        }
        let e = store
            .create_spec(Some("u-b"), &pc_spec("x"), now)
            .unwrap_err();
        assert_eq!((e.status, e.code), (409, "limit_reached"));
    }

    #[test]
    fn import_refuses_secrets_and_bad_entries_without_writing() {
        let root = scratch("refuse");
        let store = ComputerSpecStore::new(&root);
        let now = "2026-01-01T00:00:00.000Z";
        let e = store
            .import_database(
                Some("u-a"),
                &json!({ "content": "[{\"model_identifier\":\"Mac14,2\",\"token\":\"abc\"}]" }),
                now,
            )
            .unwrap_err();
        assert_eq!((e.status, e.code), (400, "secret_detected"));
        let e = store
            .import_database(
                Some("u-a"),
                &json!({ "token": "t", "content": PC_SAMPLE }),
                now,
            )
            .unwrap_err();
        assert_eq!(e.code, "secret_detected");
        let e = store
            .import_database(Some("u-a"), &json!({ "content": "[{\"system\":{}}]" }), now)
            .unwrap_err();
        assert_eq!(e.code, "invalid_database");
        assert!(
            !root.join("database.json").exists(),
            "nothing may be written on refusal"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pinned_copy_survives_template_deletion_and_detects_tampering() {
        let project = scratch("pin");
        let root = computer_specs_root(&project.to_string_lossy(), &SlotEnv::empty());
        let store = ComputerSpecStore::new(&root);
        let now = "2026-01-01T00:00:00.000Z";
        store
            .import_database(Some("u-b"), &json!({ "content": PC_SAMPLE }), now)
            .unwrap();
        let doc = store.database().unwrap();
        assert!(database_supports(&doc, "linux") && !database_supports(&doc, "macos"));
        let snap = store
            .pin_for_slot(
                "vm-07",
                ComputerSource::MergedPreferUser,
                &doc,
                "linux",
                now,
            )
            .unwrap();
        assert_eq!(snap["file"], "linux-corpus.json");
        assert_eq!(snap["entries"], 3);
        assert_eq!(snap["corpus_mode"], "merge_prefer_custom");
        assert!(!snap.to_string().contains(&*root.to_string_lossy()));
        store.clear_database(Some("u-a"), "all", now).unwrap();

        let vm = |id: &str, source: &str, snap: &Value| {
            JsValue::Object(
                crate::jscompat_local::json::JsObject::new()
                    .with("id", id)
                    .with("computer_source", source)
                    .with(
                        "computer_spec_snapshot",
                        crate::json_bridge::from_serde(snap),
                    ),
            )
        };
        let v7 = vm("vm-07", "merged_prefer_user", &snap);
        let ci = slot_computer_input(&project.to_string_lossy(), &SlotEnv::empty(), &v7)
            .unwrap()
            .unwrap();
        assert_eq!(ci.flag, "--linux-corpus");
        assert_eq!(ci.corpus_mode, Some("merge_prefer_custom"));
        assert_eq!(ci.required_flags(), vec!["--linux-corpus", "--corpus-mode"]);
        let pinned = PathBuf::from(&ci.path);
        assert_eq!(
            fs::metadata(&pinned).unwrap().permissions().mode() & 0o777,
            0o600
        );

        fs::write(&pinned, "[]").unwrap();
        let e =
            slot_computer_input(&project.to_string_lossy(), &SlotEnv::empty(), &v7).unwrap_err();
        assert_eq!(e.code, "computer_spec_snapshot_missing");
        let builtin =
            JsValue::Object(crate::jscompat_local::json::JsObject::new().with("id", "vm-08"));
        assert_eq!(
            slot_computer_input(&project.to_string_lossy(), &SlotEnv::empty(), &builtin),
            Ok(None)
        );

        let empty = store.database().unwrap();
        assert_eq!(
            store
                .pin_for_slot("vm-09", ComputerSource::UserDb, &empty, "linux", now)
                .unwrap_err()
                .code,
            "computer_db_empty"
        );
        let snap = store
            .pin_for_slot(
                "vm-09",
                ComputerSource::MergedPreferUser,
                &empty,
                "linux",
                now,
            )
            .unwrap();
        assert_eq!(
            (snap["file"].clone(), snap["entries"].clone()),
            (Value::Null, json!(0))
        );
        assert!(!root.join("slots/vm-09/pc-corpus.json").exists());
        let v9 = vm("vm-09", "merged_prefer_user", &snap);
        assert_eq!(
            slot_computer_input(&project.to_string_lossy(), &SlotEnv::empty(), &v9),
            Ok(None)
        );
        let v9u = vm("vm-09", "user_db", &snap);
        assert_eq!(
            slot_computer_input(&project.to_string_lossy(), &SlotEnv::empty(), &v9u)
                .unwrap_err()
                .code,
            "computer_spec_snapshot_missing"
        );
        let _ = fs::remove_dir_all(project);
    }

    fn first_pc() -> Value {
        serde_json::from_str::<Vec<Value>>(PC_SAMPLE).unwrap()[0].clone()
    }

    fn first_mac() -> (Value, Value) {
        let mac: Value = serde_json::from_str(MAC_SAMPLE).unwrap();
        (mac["profiles"][0].clone(), mac["macos_versions"][0].clone())
    }

    fn refused(content: Value) -> String {
        let r = sanitize_database(&parse_database_input(&content).unwrap());
        assert!(!r.valid(), "accepted: {content}");
        r.errors[0]["message"].as_str().unwrap_or("").to_string()
    }

    #[test]
    fn downloaded_templates_import_and_pin_cleanly() {
        assert!(database_template("solaris").is_none());
        let project = scratch("tmpl");
        let p = project.to_string_lossy().to_string();
        let store = ComputerSpecStore::new(computer_specs_root(&p, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        for (kind, os, want_file) in [
            ("linux", "linux", "linux-corpus.json"),
            ("macos", "macos", "macos-corpus.json"),
            ("windows", "windows", "windows-corpus.json"),
        ] {
            let t = database_template(kind).unwrap();
            let out = store
                .import_database(None, &json!({ "content": t.to_string() }), now)
                .unwrap_or_else(|e| panic!("{kind}: {e:?}"));
            assert!(out.added >= 1 && out.report.errors.is_empty(), "{kind}");
            let req = SourceRequest {
                source: ComputerSource::UserDb,
                db_id: None,
                spec_id: None,
            };
            let doc = store.resolve(&req).unwrap();
            let snap = store
                .pin_for_slot(&format!("vm-{os}"), ComputerSource::UserDb, &doc, os, now)
                .unwrap();
            assert_eq!(snap["file"], want_file);
            let vm = JsValue::Object(
                crate::jscompat_local::json::JsObject::new()
                    .with("id", format!("vm-{os}"))
                    .with("computer_os", os)
                    .with("computer_source", "user_db")
                    .with(
                        "computer_spec_snapshot",
                        crate::json_bridge::from_serde(&snap),
                    ),
            );
            assert!(
                slot_computer_input(&p, &SlotEnv::empty(), &vm)
                    .unwrap()
                    .is_some()
            );
        }
        let _ = fs::remove_dir_all(project);
    }

    #[test]
    fn database_entries_follow_kin_computer_rules() {
        let (mut bad_mac, _) = first_mac();
        bad_mac["arch"] = json!("ppc");
        refused(json!([bad_mac]));
        let pc = first_pc();
        let dimm = pc["mem_devices"][0].clone();
        let mut p = pc.clone();
        p["mem_devices"] = Value::Array(vec![dimm.clone(); 17]);
        refused(json!([p]));
        for size in [None, Some("lots")] {
            let mut d = dimm.clone();
            match size {
                None => {
                    d.as_object_mut().unwrap().remove("Size");
                }
                Some(s) => d["Size"] = json!(s),
            }
            let mut p = pc.clone();
            p["mem_devices"] = json!([d]);
            refused(json!([p]));
        }
        let mut p = pc.clone();
        p["processor"]
            .as_object_mut()
            .unwrap()
            .remove("core_count_num");
        p["processor"]["thread_count_num"] = json!(4);
        refused(json!([p]));
        let mut p = pc.clone();
        p["processor"]["core_count_num"] = json!(65);
        refused(json!([p]));
        let mut p = pc.clone();
        p["system"]["Product Name"] = json!("VMware Virtual Platform");
        refused(json!([p]));
        let r = sanitize_database(&parse_database_input(&Value::String(PC_SAMPLE.into())).unwrap());
        assert!(r.valid(), "{:?}", r.errors);
    }

    #[test]
    fn credential_patterns_match_kin_computer_and_paths_are_redacted() {
        let values = [
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnop",
            "ghs_abcdefghijklmnop1234",
            "ghu_abcdefghijklmnop1234",
            "ghr_abcdefghijklmnop1234",
            "socks4://u:p@host:1080",
            "socks4a://u:p@host:1080",
            "socks5h://u:p@host:1080",
            "socks5://u:pa/ss@host:1080",
        ];
        for v in values {
            let c = json!([{ "model_identifier": "Mac14,2", "note": v }]);
            let e = parse_database_input(&c).unwrap_err();
            assert_eq!((e.status, e.code), (400, "secret_detected"), "{v}");
            assert!(!format!("{e:?}").contains(v), "{v} echoed");
        }
        for k in [
            "apikey",
            "api-key",
            "X-Api-Key",
            "x_api_key",
            "Proxy-Authorization",
            "id_token",
        ] {
            let mut o = Map::new();
            o.insert("model_identifier".into(), json!("Mac14,2"));
            o.insert(k.into(), json!("v4lue-zzz"));
            let e = parse_database_input(&Value::Array(vec![Value::Object(o)])).unwrap_err();
            assert_eq!((e.status, e.code), (400, "secret_detected"), "{k}");
            let shown = format!("{:?} {}", e.path, e.message);
            assert!(
                !shown.contains(k) && !shown.contains("v4lue"),
                "{k}: {shown}"
            );
            assert!(shown.contains("<redacted>"), "{k}: {shown}");
        }
        let c = json!([{ "model_identifier": "Mac14,2", "ghp_abcdefghijklmnop": 1 }]);
        let e = parse_database_input(&c).unwrap_err();
        assert!(!format!("{e:?}").contains("ghp_"));
        for c in [
            json!([{ "model_identifier": "Mac14,2", "anthropic_base_url": "x" }]),
            json!([{ "model_identifier": "Mac14,2", "note": "ANTHROPIC_BASE_URL=http://x" }]),
        ] {
            assert_eq!(
                parse_database_input(&c).unwrap_err().code,
                "forbidden_preset_env_key",
                "{c}"
            );
        }
    }

    #[test]
    fn fixed_identifiers_are_refused_and_aliases_stripped() {
        let mut p = first_pc();
        p["system"]["Product Name"] = json!("OptiPlex a4:83:e7:12:34:56");
        let msg = refused(json!([p]));
        assert!(!msg.contains("12:34:56"), "{msg}");
        let mut p = first_pc();
        p["system"]["Version"] = json!("4C4C4544-0035-3010-8052-B4C04F4E3732");
        refused(json!([p]));
        let mut top = first_pc().as_object().unwrap().clone();
        top.insert("IOPlatformSerialNumber".into(), json!("C02X"));
        top.insert("wifi_mac".into(), json!("a4:83:e7:00:00:02"));
        top.insert("board_serial".into(), json!("B1"));
        let r = sanitize_database(&parse_database_input(&json!([top])).unwrap());
        assert!(r.valid(), "{:?}", r.errors);
        for k in ["io_platform_serial_number", "wifi_mac", "board_serial"] {
            assert!(
                r.dropped.stripped.contains_key(k),
                "{k}: {:?}",
                r.dropped.stripped
            );
        }
        let kept = r.pc_corpus.unwrap().to_string();
        for needle in ["00:00:0", "C02X", "B1\""] {
            assert!(!kept.contains(needle), "{needle} kept");
        }
        let mut s = pc_spec("OptiPlex");
        s["hardware"]["product_name"] = json!("OptiPlex-501725B8-5020-445C-B5A1-7ABC85CA2107");
        assert_eq!(sanitize_spec_input(&s).unwrap_err().status, 400);
    }

    #[test]
    fn corpus_files_are_compact_and_capped_at_two_mib() {
        let project = scratch("compact");
        let p = project.to_string_lossy().to_string();
        let root = computer_specs_root(&p, &SlotEnv::empty());
        let store = ComputerSpecStore::new(&root);
        let now = "2026-01-01T00:00:00.000Z";
        store
            .import_database(None, &json!({ "content": PC_SAMPLE }), now)
            .unwrap();
        let req = SourceRequest {
            source: ComputerSource::UserDb,
            db_id: None,
            spec_id: None,
        };
        let doc = store.resolve(&req).unwrap();
        store
            .pin_for_slot("vm-01", ComputerSource::UserDb, &doc, "linux", now)
            .unwrap();
        let bytes = fs::read(root.join("slots/vm-01/linux-corpus.json")).unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            bytes,
            serde_json::to_vec(&v).unwrap(),
            "pinned corpus is compact"
        );

        let wide = |s: usize| "中".repeat(s);
        let big: Vec<Value> = (0..MAX_PROFILES_PER_DB)
            .map(|i| {
                let mut p = first_pc();
                p["system"]["Version"] = json!(format!("v{i}"));
                let d = json!({ "Size": "2 GB", "Locator": wide(32), "Bank Locator": wide(32),
                    "Type": wide(16), "Speed": wide(32), "Manufacturer": wide(64),
                    "Part Number": wide(64) });
                p["mem_devices"] = Value::Array(vec![d; 16]);
                p
            })
            .collect();
        let before = fs::read(root.join("database.json")).unwrap();
        let e = store
            .import_database(None, &json!({ "content": Value::Array(big) }), now)
            .unwrap_err();
        assert_eq!((e.status, e.code), (400, "corpus_too_large"));
        assert_eq!(fs::read(root.join("database.json")).unwrap(), before);
        let _ = fs::remove_dir_all(project);
    }

    #[test]
    fn corrupt_database_and_symlinks_are_refused() {
        let project = scratch("io");
        let p = project.to_string_lossy().to_string();
        let root = computer_specs_root(&p, &SlotEnv::empty());
        let store = ComputerSpecStore::new(&root);
        let now = "2026-01-01T00:00:00.000Z";
        let req = SourceRequest {
            source: ComputerSource::MergedPreferUser,
            db_id: None,
            spec_id: None,
        };
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("database.json"), "{broken").unwrap();
        let e = store
            .import_database(None, &json!({ "content": PC_SAMPLE }), now)
            .unwrap_err();
        assert_eq!(e.status, 500, "{e:?}");
        assert_eq!(
            fs::read_to_string(root.join("database.json")).unwrap(),
            "{broken"
        );
        assert_eq!(store.resolve(&req).unwrap_err().status, 500);
        assert!(store.clear_database(None, "all", now).is_err());
        assert_eq!(
            fs::read_to_string(root.join("database.json")).unwrap(),
            "{broken"
        );

        let outside = project.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let other = ComputerSpecStore::new(&outside);
        other
            .import_database(None, &json!({ "content": PC_SAMPLE }), now)
            .unwrap();
        fs::remove_file(root.join("database.json")).unwrap();
        std::os::unix::fs::symlink(outside.join("database.json"), root.join("database.json"))
            .unwrap();
        assert!(
            store.resolve(&req).is_err(),
            "a symlinked database is never read"
        );

        fs::remove_file(root.join("database.json")).unwrap();
        store
            .import_database(None, &json!({ "content": PC_SAMPLE }), now)
            .unwrap();
        let doc = store.resolve(&req).unwrap();
        let elsewhere = project.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::create_dir_all(root.join("slots")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("slots/vm-02")).unwrap();
        assert!(
            store
                .pin_for_slot("vm-02", ComputerSource::UserDb, &doc, "linux", now)
                .is_err()
        );
        assert!(fs::read_dir(&elsewhere).unwrap().next().is_none());

        let snap = store
            .pin_for_slot("vm-03", ComputerSource::UserDb, &doc, "linux", now)
            .unwrap();
        let pinned = root.join("slots/vm-03/linux-corpus.json");
        let copy = project.join("copy.json");
        fs::copy(&pinned, &copy).unwrap();
        fs::remove_file(&pinned).unwrap();
        std::os::unix::fs::symlink(&copy, &pinned).unwrap();
        let vm = JsValue::Object(
            crate::jscompat_local::json::JsObject::new()
                .with("id", "vm-03")
                .with("computer_source", "user_db")
                .with(
                    "computer_spec_snapshot",
                    crate::json_bridge::from_serde(&snap),
                ),
        );
        assert_eq!(
            slot_computer_input(&p, &SlotEnv::empty(), &vm)
                .unwrap_err()
                .code,
            "computer_spec_snapshot_missing"
        );
        let _ = fs::remove_dir_all(project);
    }

    #[test]
    fn short_tokens_and_forbidden_credential_keys_are_refused_without_echo() {
        for v in [
            "Bearer abcdef",
            "sk-abcdef",
            "ghp_abcdef",
            "gho_abcdef",
            "ghs_abcdef",
            "github_pat_abcdef",
        ] {
            let e = inspect(&json!({ "note": v }), "").unwrap_err();
            assert_eq!(e.code, "secret_detected", "{v}");
        }
        for key in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "OPENAI_API_KEY",
        ] {
            let body = json!({ "name": "x", "os": "linux", "preset_env": { key: "abc" } });
            let e = sanitize_spec_input(&body).unwrap_err();
            assert_eq!(e.code, "secret_detected", "{key}");
            let shown = format!("{} {:?} {}", e.message, e.path, e.code);
            assert!(!shown.contains(key), "{key} echoed: {shown}");
            assert!(!shown.contains("abc"), "value echoed: {shown}");
        }
    }

    #[test]
    fn profile_ids_and_spec_names_hold_no_fixed_identifiers() {
        for bad in [
            "Desktop/Dell/12345678-1234-4234-8234-123456789abc",
            "Desktop/Dell/a4:83:e7:00:00:01",
        ] {
            let mut pc = first_pc();
            pc["profile_id"] = json!(bad);
            let m = refused(json!([pc]));
            assert!(!m.contains(bad), "{m}");
        }
        for bad in [
            "PC 12345678-1234-4234-8234-123456789abc",
            "PC a4:83:e7:00:00:01",
        ] {
            let mut spec = pc_spec("x");
            spec["name"] = json!(bad);
            let e = sanitize_spec_input(&spec).unwrap_err();
            assert!(!e.message.contains(bad), "{e:?}");
            assert_eq!(e.status, 400);
        }
    }

    #[test]
    fn symlinked_store_directories_are_never_followed() {
        let base = scratch("chain");
        let now = "2026-01-01T00:00:00.000Z";
        let outside = base.join("outside");
        fs::create_dir_all(outside.join("slots/vm-gone")).unwrap();
        fs::write(outside.join("slots/vm-gone/spec.json"), "{}").unwrap();
        fs::write(outside.join("database.json"), "{}").unwrap();
        let spec_body = pc_spec("OptiPlex");

        let root = base.join("root");
        std::os::unix::fs::symlink(&outside, &root).unwrap();
        let store = ComputerSpecStore::new(&root);
        assert!(store.database().is_err(), "read through a symlinked root");
        assert!(store.create_spec(None, &spec_body, now).is_err());
        assert!(
            store
                .import_database(None, &json!({ "content": PC_SAMPLE }), now)
                .is_err()
        );
        assert!(
            store
                .sweep_orphan_pins(&|_| false, i64::MAX / 2, 0)
                .is_empty()
        );
        assert!(outside.join("slots/vm-gone/spec.json").exists());
        assert_eq!(
            fs::read_to_string(outside.join("database.json")).unwrap(),
            "{}"
        );

        let root2 = base.join("root2");
        fs::create_dir_all(&root2).unwrap();
        std::os::unix::fs::symlink(outside.join("slots"), root2.join("slots")).unwrap();
        let store2 = ComputerSpecStore::new(&root2);
        store2.forget_slot_pin("vm-gone");
        store2.unpin_slot("vm-gone");
        assert!(
            store2
                .sweep_orphan_pins(&|_| false, i64::MAX / 2, 0)
                .is_empty()
        );
        assert!(outside.join("slots/vm-gone/spec.json").exists());
        let (spec, _) = ComputerSpecStore::new(base.join("real"))
            .create_spec(None, &spec_body, now)
            .unwrap();
        assert!(
            store2
                .pin_for_slot("vm-new", ComputerSource::CustomSpec, &spec, "linux", now)
                .is_err()
        );
        assert!(!outside.join("slots/vm-new").exists());

        let root3 = base.join("root3");
        fs::create_dir_all(&root3).unwrap();
        std::os::unix::fs::symlink(&outside, root3.join("specs")).unwrap();
        let store3 = ComputerSpecStore::new(&root3);
        assert!(store3.create_spec(None, &spec_body, now).is_err());
        assert!(store3.list_specs().is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 2);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn structurally_broken_documents_are_never_treated_as_empty() {
        let now = "2026-01-01T00:00:00.000Z";
        for broken in [
            json!({ "pc": { "entries": "corrupt" } }),
            json!({ "macos": { "entries": 123 } }),
            json!({ "macos": "x", "pc": { "entries": [] } }),
            json!({ "pc": { "entries": [ "not an entry" ] } }),
            json!({ "unexpected": true }),
        ] {
            let root = scratch("broken");
            let text = broken.to_string();
            fs::write(root.join("database.json"), &text).unwrap();
            let store = ComputerSpecStore::new(&root);
            assert!(store.database().is_err(), "{text}");
            assert!(store.database_summary().is_err(), "{text}");
            assert!(
                store
                    .import_database(None, &json!({ "content": PC_SAMPLE }), now)
                    .is_err(),
                "{text}"
            );
            assert_eq!(
                fs::read_to_string(root.join("database.json")).unwrap(),
                text
            );
            let _ = fs::remove_dir_all(root);
        }
        let root = scratch("broken-spec");
        fs::create_dir_all(root.join("specs")).unwrap();
        let path = root.join("specs/cs_0123456789abcdef.json");
        fs::write(&path, r#"{"id":"cs_0123456789abcdef","hardware":"x"}"#).unwrap();
        let store = ComputerSpecStore::new(&root);
        assert!(store.get_spec("cs_0123456789abcdef").is_err());
        assert!(store.list_specs().is_err());
        assert!(store.create_spec(None, &pc_spec("OptiPlex"), now).is_err());
        assert_eq!(fs::read_dir(root.join("specs")).unwrap().count(), 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn valid_specs_and_sample_corpora_pass_the_pinned_structure_check() {
        let project = scratch("pin-roundtrip");
        let env = SlotEnv::empty();
        let store = ComputerSpecStore::new(computer_specs_root(project.to_str().unwrap(), &env));
        let now = "2026-01-01T00:00:00.000Z";
        let pc = json!({ "name": "Dell", "os": "linux", "hardware": { "manufacturer": "Dell Inc.",
            "product_name": "OptiPlex 7010", "cpu_model": "i5-13500", "ram_gb": 16 } });
        let input = |vm: &str, source: ComputerSource, snap: &Value| {
            let rec = crate::jscompat_local::json::JsObject::new()
                .with("id", vm)
                .with("computer_source", source.as_str())
                .with(
                    "computer_spec_snapshot",
                    crate::json_bridge::from_serde(snap),
                );
            slot_computer_input(project.to_str().unwrap(), &env, &JsValue::Object(rec))
        };
        let (doc, _) = store.create_spec(None, &pc, now).unwrap();
        let snap = store
            .pin_for_slot("vm-s0", ComputerSource::CustomSpec, &doc, "linux", now)
            .unwrap();
        assert!(
            input("vm-s0", ComputerSource::CustomSpec, &snap)
                .unwrap()
                .is_some()
        );
        store
            .import_database(None, &json!({ "content": PC_SAMPLE }), now)
            .unwrap();
        let db = store.database().unwrap();
        for source in [ComputerSource::UserDb, ComputerSource::MergedPreferUser] {
            let vm = format!("vm-d0{}", source.as_str().len());
            let snap = store.pin_for_slot(&vm, source, &db, "linux", now).unwrap();
            assert!(input(&vm, source, &snap).unwrap().is_some());
        }
        // Synthetic slots carry no pinned spec/corpus snapshot: export must omit computer_spec
        // (matching builtin) and packaged synthetic specs must be rejected rather than corrupting import.
        let synth_vm = crate::jscompat_local::json::JsObject::new()
            .with("id", "vm-synth-exp")
            .with("computer_source", "synthetic");
        assert_eq!(
            export_slot_source(project.to_str().unwrap(), &env, &JsValue::Object(synth_vm))
                .unwrap(),
            None
        );
        let err = parse_packaged_source(&json!({
            "source": "synthetic",
            "os": "linux",
            "content": null
        }))
        .unwrap_err();
        assert_eq!(err.code, "invalid_package");
        let _ = fs::remove_dir_all(project);
    }

    #[test]
    fn spec_form_follows_kin_computer_rules() {
        let pc = |hw: Value| json!({ "name": "Dell", "os": "linux", "hardware": hw });
        let base = json!({ "manufacturer": "Dell Inc.", "product_name": "OptiPlex 7010",
            "cpu_model": "i5-13500", "ram_gb": 16 });
        let mut h = base.clone();
        h["threads"] = json!(4);
        assert_eq!(
            sanitize_spec_input(&pc(h)).unwrap_err().path.as_deref(),
            Some("hardware.threads")
        );
        let mut h = base.clone();
        h["threads"] = json!(6);
        assert!(sanitize_spec_input(&pc(h)).is_ok());
    }

    const NOW: &str = "2026-01-01T00:00:00.000Z";

    fn x64_profile() -> Value {
        serde_json::from_str::<Value>(MAC_SAMPLE).unwrap()["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["arch"] == "x64")
            .cloned()
            .unwrap()
    }

    fn import_body(content: &Value, mode: Option<&str>) -> Value {
        let mut b = json!({ "content": content.to_string() });
        if let Some(m) = mode {
            b["mode"] = json!(m);
        }
        b
    }

    #[test]
    fn r3_secret_key_and_credential_assignments_are_refused_without_echo() {
        let (mac, _) = first_mac();
        let mut dimm = mac.clone();
        dimm["dimm_parts"] = json!({ "secretKey": "x" });
        let mut client = mac.clone();
        client["marketing_name"] = json!("clientSecret=placeholder");
        let mut openai = mac.clone();
        openai["marketing_name"] = json!("OPENAI_API_KEY=placeholder");
        let mut anthropic = mac.clone();
        anthropic["marketing_name"] = json!("ANTHROPIC_API_KEY=placeholder");
        for (case, p, secret) in [
            ("dimm_parts.secretKey", dimm, "secretKey"),
            ("clientSecret=", client, "clientSecret"),
            ("OPENAI_API_KEY=", openai, "OPENAI_API_KEY"),
            ("ANTHROPIC_API_KEY=", anthropic, "ANTHROPIC_API_KEY"),
        ] {
            let e =
                parse_database_input(&json!({ "profiles": [p] }).to_string().into()).unwrap_err();
            assert_eq!((e.status, e.code), (400, "secret_detected"), "{case}");
            let shown = format!("{} {:?}", e.message, e.path);
            assert!(
                !shown.contains(secret) && !shown.contains("placeholder"),
                "{case}: {shown}"
            );
        }
        let mut s = pc_spec("x");
        s["name"] = json!("apiKey=placeholder");
        let e = sanitize_spec_input(&s).unwrap_err();
        assert_eq!(e.code, "secret_detected");
        let shown = format!("{} {:?}", e.message, e.path);
        assert!(
            !shown.contains("apiKey") && !shown.contains("placeholder"),
            "{shown}"
        );
        assert!(inspect(&json!({ "note": "Version=1.2" }), "").is_ok());
        assert_eq!(
            inspect(&json!({ "note": "ANTHROPIC_BASE_URL=http://x" }), "")
                .unwrap_err()
                .code,
            "forbidden_preset_env_key"
        );
    }

    #[test]
    fn r3_prefixed_and_mixed_separator_macs_are_refused() {
        let bad = [
            "lab-02:00:00:00:00:01",
            "PC-02-00-00-00-00-01",
            "ab-02-00-00-00-00-01-cd",
            "02:00-00:00-00:01",
        ];
        for b in bad {
            let mut s = pc_spec("x");
            s["name"] = json!(b);
            let e = sanitize_spec_input(&s).unwrap_err();
            assert_eq!((e.status, e.path.as_deref()), (400, Some("name")), "{b}");
            let mut pc = first_pc();
            pc["profile_id"] = json!(format!("Desktop/{b}"));
            let m = refused(json!([pc]));
            assert!(!m.contains(b), "{m}");
        }
        for ok in [
            "A4:83:E7",
            "A4-83-E7",
            "PC A4:83:E7",
            "DDR4-3200 2x8GB",
            "Intel(R) Core(TM) i7-8700B CPU @ 3.20GHz",
            "OptiPlex 7010",
        ] {
            let mut s = pc_spec("x");
            s["name"] = json!(ok);
            assert!(sanitize_spec_input(&s).is_ok(), "{ok}");
        }
    }

    #[test]
    fn r3_damaged_stripped_fields_and_mac_extras_are_storage_errors() {
        let base = || json!({ "macos": { "entries": [] }, "pc": { "entries": [] } });
        let mut docs = Vec::new();
        for bad in [
            json!("corrupt"),
            json!([1]),
            json!({ "serial": -1 }),
            json!({ "serial": "x" }),
            json!(null),
        ] {
            let mut d = base();
            d["stripped_fields"] = bad;
            docs.push(d);
        }
        for (k, bad) in [
            ("macos_versions", json!("x")),
            ("macos_versions", json!([1])),
            ("macos_versions", json!([{ "build_version": "24G419" }])),
            ("macos_versions", json!([{ "product_version": 15 }])),
            ("apple_ouis", json!("a4:83:e7")),
            ("apple_ouis", json!([1])),
            ("arch_weights", json!([100])),
            ("arch_weights", json!({ "arm64": "x" })),
        ] {
            let mut d = base();
            d["macos"][k] = bad;
            docs.push(d);
        }
        let req = SourceRequest {
            source: ComputerSource::UserDb,
            db_id: None,
            spec_id: None,
        };
        for doc in docs {
            let root = scratch("r3-damaged");
            let text = doc.to_string();
            fs::write(root.join("database.json"), &text).unwrap();
            let store = ComputerSpecStore::new(&root);
            assert!(store.database().is_err(), "{text}");
            assert!(store.database_summary().is_err(), "{text}");
            assert!(store.resolve(&req).is_err(), "{text}");
            let e = store
                .import_database(None, &json!({ "content": PC_SAMPLE }), NOW)
                .unwrap_err();
            assert_eq!(e.status, 500, "{text}: {e:?}");
            assert_eq!(
                fs::read_to_string(root.join("database.json")).unwrap(),
                text
            );
            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn r4_effective_min_macos_follows_the_bundled_models() {
        let f = |m: &str, arch: &str, explicit: Option<&'static str>| {
            effective_min_macos(m, arch, None, None, explicit)
        };
        assert_eq!(f("Mac16,1", "arm64", None), "15.1");
        assert_eq!(f("Mac15,12", "arm64", None), "14.3");
        assert_eq!(f("iMac20,1", "x64", None), "10.15.6");
        assert_eq!(f("Mac16,1", "arm64", Some("14.0")), "14.0");
    }

    #[test]
    fn r4_invalid_mac_extras_are_storage_corrupt() {
        let (mac, ver) = first_mac();
        let mut bad_build = ver.clone();
        bad_build["build_version"] = json!(3);
        let mut bad_weight = ver.clone();
        bad_weight["weight"] = json!(0);
        let mut bad_ibridge = ver.clone();
        bad_ibridge["ibridge"] = json!(7);
        let mut bad_date = ver.clone();
        bad_date["kernel_date"] = json!("yesterday");
        let cases = [
            ("apple_ouis", json!(["bad"])),
            ("apple_ouis", json!([])),
            ("apple_ouis", json!(["01:00:5e"])),
            ("arch_weights", json!({ "arm64": 1, "x64": -1 })),
            ("arch_weights", json!({ "arm64": 0, "x64": 0 })),
            ("arch_weights", json!({ "arm64": 1001 })),
            ("arch_weights", json!({ "arm64": 1, "ppc": 1 })),
            ("arch_weights", json!({ "arm64": 1.5 })),
            (
                "macos_versions",
                json!([{ "product_version": "15.8.2", "build_version": 3 }]),
            ),
            ("macos_versions", json!([])),
            ("macos_versions", json!([bad_build])),
            ("macos_versions", json!([bad_weight])),
            ("macos_versions", json!([bad_ibridge])),
            ("macos_versions", json!([bad_date])),
        ];
        let req = SourceRequest {
            source: ComputerSource::UserDb,
            db_id: None,
            spec_id: None,
        };
        for (k, bad) in cases {
            let mut doc = json!({ "macos": { "entries": [] }, "pc": { "entries": [] } });
            doc["macos"][k] = bad;
            let root = scratch("r4-extras");
            let text = doc.to_string();
            fs::write(root.join("database.json"), &text).unwrap();
            let store = ComputerSpecStore::new(&root);
            let corrupt = |r: Result<(), SpecError>| {
                let e = r.unwrap_err();
                assert_eq!((e.status, e.code), (500, "storage_corrupt"), "{text}");
            };
            corrupt(store.database().map(drop));
            corrupt(store.database_summary().map(drop));
            corrupt(store.resolve(&req).map(drop));
            for mode in [None, Some("append"), Some("replace")] {
                let mut body = json!({ "content": PC_SAMPLE });
                if let Some(m) = mode {
                    body["mode"] = json!(m);
                }
                corrupt(store.preview_database(&body).map(drop));
                corrupt(store.import_database(None, &body, NOW).map(drop));
            }
            assert_eq!(
                fs::read_to_string(root.join("database.json")).unwrap(),
                text
            );
            let _ = fs::remove_dir_all(root);
        }
        let root = scratch("r4-extras-ok");
        let legacy_doc = json!({
            "id": "shared",
            "name": "共享真机数据库",
            "macos": {
                "entries": [{ "id": "ce_0123456789abcdef", "profile": mac }],
                "macos_versions": [ver],
                "apple_ouis": ["a4:83:e7"],
                "arch_weights": { "arm64": 70, "x64": 30 }
            },
            "pc": { "entries": [] }
        });
        fs::write(root.join("database.json"), legacy_doc.to_string()).unwrap();
        let store = ComputerSpecStore::new(&root);
        let db = store.database().unwrap();
        for k in ["macos_versions", "apple_ouis", "arch_weights"] {
            assert!(db["macos"].get(k).is_some(), "{k}");
        }
        assert_eq!(store.clear_database(None, "macos", NOW).unwrap(), 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn r5_effective_min_macos_follows_base_mac_template() {
        let f = effective_min_macos;
        assert_eq!(
            f("Mac99,9", "arm64", Some("Apple M4"), None, Some("14.0")),
            "14.0"
        );
        assert_eq!(f("Mac16,1", "arm64", Some("Apple M2"), None, None), "15.1");
        assert_eq!(f("iMac20,1", "x64", None, None, None), "10.15.6");
        assert_eq!(f("Mac99,9", "arm64", Some("Apple M4"), None, None), "15.1");
        assert_eq!(
            f("Mac99,9", "arm64", Some("Apple M3 Max"), None, None),
            "14.1"
        );
        assert_eq!(
            f(
                "Mac99,9",
                "arm64",
                Some("Apple M4"),
                Some("MacBook Air"),
                None
            ),
            "15.1"
        );
        assert_eq!(
            f(
                "Macmini99,1",
                "x64",
                Some("Intel(R) Core(TM) i5-10500 CPU @ 3.10GHz"),
                None,
                None
            ),
            "10.15.6"
        );
        assert_eq!(
            f("Mac99,8", "arm64", Some("Apple M4 Ultra"), None, None),
            "15.1"
        );
        assert_eq!(
            f("Mac99,8", "arm64", Some("Apple  M2   Ultra"), None, None),
            "12.4"
        );
        assert_eq!(
            f(
                "MacPro99,1",
                "x64",
                Some("Intel(R) Xeon(R) W-9999"),
                None,
                None
            ),
            "10.15.1"
        );
        assert_eq!(
            f(
                "Mac99,7",
                "arm64",
                Some("Apple M9"),
                Some("Mac Studio"),
                None
            ),
            "13.4"
        );
        assert_eq!(
            f("Mac99,7", "arm64", Some("Apple M9"), Some("Mac mini"), None),
            "13.2"
        );
        assert_eq!(
            f(
                "iMac99,1",
                "x64",
                Some("Intel(R) Core(TM) i9-9999 CPU"),
                Some("iMac"),
                None
            ),
            "10.15.6"
        );
        assert_eq!(
            f(
                "Macmini99,1",
                "x64",
                Some("Intel(R) Core(TM) i9-9999 CPU"),
                Some("Mac mini"),
                None
            ),
            "10.14"
        );
        assert_eq!(f("Mac99,7", "arm64", Some("Apple M9"), None, None), "14.1");
        assert_eq!(
            f("Mac99,7", "arm64", Some("Apple M9"), Some("Laptop"), None),
            "14.1"
        );
        assert_eq!(
            f(
                "MacBookPro99,1",
                "x64",
                Some("Intel(R) Core(TM) i9-9999 CPU"),
                None,
                None
            ),
            "10.15.1"
        );
        assert_eq!(
            f("Mac99,9", "arm64", Some("Apple M4"), None, Some("")),
            "15.1"
        );
    }

    #[test]
    fn r5_refused_dimm_part_keys_are_never_echoed() {
        let with_key = |k: &str| {
            let mut p = x64_profile();
            p["dimm_parts"] = json!({ k: "DDR4 2666 SO-DIMM" });
            json!({ "profiles": [p] })
        };
        for (k, shown) in [
            ("Virtual Corp", "Virtual Corp"),
            ("vbox-ram", "vbox-ram"),
            ("Unknown", ".Unknown"),
            ("N/A", "N/A"),
            ("Sam\u{1}sung", "Sam"),
            ("Kingston\nQEMU", "Kingston"),
        ] {
            let content = with_key(k);
            let m = refused(content.clone());
            assert!(!m.contains(shown), "{k:?}: {m}");
            let root = scratch("r5-dimm-key");
            let store = ComputerSpecStore::new(&root);
            let body = import_body(&content, None);
            let r = store.preview_database(&body).unwrap();
            assert!(!r.valid(), "{k:?}");
            assert!(!r.to_json().to_string().contains(shown), "{k:?}");
            let e = store.import_database(None, &body, NOW).unwrap_err();
            assert_eq!(e.status, 400, "{k:?}");
            assert!(
                !format!("{} {:?}", e.message, e.path).contains(shown),
                "{k:?}"
            );
            assert!(!root.join("database.json").exists());
            let _ = fs::remove_dir_all(root);
        }
        assert_eq!(key_label("Sam\u{1}sung"), "<key>");
        assert_eq!(key_label("N/A"), "<key>");
    }

    #[test]
    fn r6_key_label_masks_refused_key_names() {
        for k in [
            "clientSecret=placeholder",
            "OPENAI_API_KEY=placeholder",
            "api_key = x",
            "api_key",
            "sk-1234567890",
        ] {
            assert_eq!(key_label(k), REDACTED, "{k:?}");
        }
        for k in [
            "lab-02:00:00:00:00:01",
            "PC-02-00-00-00-00-01",
            "550e8400-e29b-41d4-a716-446655440000",
            "QEMU",
            "VMware",
            "Unknown",
            "Micron\tA",
        ] {
            assert_eq!(key_label(k), "<key>", "{k:?}");
        }
        for k in [
            "model_identifier",
            "arch",
            "dimm_parts",
            "macos_versions",
            "Micron",
            "SK Hynix",
            "Samsung",
            "Hynix",
        ] {
            assert_eq!(key_label(k), k);
        }
    }

    #[test]
    fn r6_secret_under_a_refused_dimm_key_names_no_key() {
        for (k, v) in [
            ("Unknown", "api_key=placeholder"),
            ("QEMU", "sk-123456"),
            ("VMware", "Bearer abc123"),
        ] {
            let leaks = |path: &str| {
                [k, v, "api_key", "placeholder", "sk-", "Bearer", "abc123"]
                    .iter()
                    .any(|x| path.contains(x))
            };
            let check = |e: SpecError| {
                assert_eq!((e.status, e.code), (400, "secret_detected"), "{k}: {e:?}");
                let path = e.path.unwrap_or_default();
                assert!(path.contains(".<key>"), "{k}: {path}");
                assert!(!leaks(&path) && !leaks(&e.message), "{k}: {path}");
            };
            let mut p = x64_profile();
            p["dimm_parts"] = json!({ k: v });
            let content = json!({ "profiles": [p] });
            check(inspect(&content, "").unwrap_err());
            let root = scratch("r6-dimm-secret");
            let store = ComputerSpecStore::new(&root);
            for body in [json!({ "content": content }), import_body(&content, None)] {
                check(store.preview_database(&body).unwrap_err());
                check(store.import_database(None, &body, NOW).unwrap_err());
            }
            assert!(!root.join("database.json").exists());
            let mut s = pc_spec("OptiPlex");
            s["hardware"]["dimm_parts"] = json!({ k: v });
            check(sanitize_spec_input(&s).unwrap_err());
            assert!(store.create_spec(None, &s, NOW).is_err());
            let _ = fs::remove_dir_all(root);
        }
    }
}
