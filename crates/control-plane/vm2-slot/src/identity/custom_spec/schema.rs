use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::{MAX_DEPTH, SpecError};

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

pub(super) fn has_fixed_identifier(s: &str) -> bool {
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

pub(super) fn check_strings(v: &Value, path: &str, placeholders: bool) -> Result<(), String> {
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
pub(super) enum F {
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
pub(super) const MAC_PROFILE: &[(&str, F)] = &[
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

pub(super) const MAC_VERSION: &[(&str, F)] = &[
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
pub(super) const MAC_ARCH_WEIGHTS: &[(&str, F)] =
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

pub(super) const PC_PROFILE: &[(&str, F)] = &[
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

pub(super) const SPEC_MAC_HW: &[(&str, F)] = &[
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

pub(super) const SPEC_PC_HW: &[(&str, F)] = &[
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

pub(super) const SPEC_PRESET: &[(&str, F)] = &[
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
    pub(super) fn note(&mut self, key: &str, v: &Value) {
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

    pub(super) fn merge(&mut self, other: Dropped) {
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

pub(super) fn printable(s: &str) -> bool {
    !s.chars().any(|c| (c as u32) < 0x20 || c == '\u{7f}')
}

pub(super) fn rebuild_obj(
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

pub(super) fn rebuild_val(f: F, v: &Value, path: &str, d: &mut Dropped) -> Result<Value, String> {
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
