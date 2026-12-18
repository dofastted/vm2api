//! User-defined computer specs and user computer databases (the `/specs` page), and the
//! slot-pinned copy `kin-computer` reads when a slot is created from one of them.
//!
//! * [`ComputerSource`] — where a slot's computer comes from: the bundled corpus (`builtin`, the
//!   default and the only source before this module), the shared computer database (`user_db`;
//!   `shared_db` is accepted as an alias), the bundled corpus merged with the shared database
//!   (`merged_prefer_user`), or one manually filled spec (`custom_spec`).
//! * Intake ([`parse_database_input`], [`sanitize_database`], [`sanitize_spec_input`]): size,
//!   count and depth limits; a recursive credential scan that refuses the whole batch
//!   (`secret_detected`); every profile rebuilt from a whitelist, so personal device identifiers
//!   (serials, UUIDs, MACs, user / host names) never reach the disk — the caller gets a
//!   `stripped_fields` summary instead.
//! * [`ComputerSpecStore`] — one system-wide store shared by every signed-in panel member (no
//!   per-account visibility): `<data>/computer-specs/specs/<cs_id>.json` (the shared spec list) and
//!   `<data>/computer-specs/database.json` (the shared database, templates by system), atomic
//!   `0600` writes, ids checked against a strict pattern before any path is built.
//! * Slot pinning ([`ComputerSpecStore::pin_for_slot`] / [`slot_computer_input`]) — the chosen
//!   spec or corpus is copied once to `<data>/computer-specs/slots/<vm>/` and its digest stored on
//!   the record (`computer_spec_snapshot`), so deleting the template never changes an existing
//!   slot and a reset rebuilds the same computer.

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

/// Request body / pasted content cap (bytes).
pub const MAX_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
/// Templates in one import, and per system in the shared database (kin-computer reads at most
/// 200 profiles from one corpus file).
pub const MAX_PROFILES_PER_DB: usize = 200;
/// Shared database capacity: [`MAX_PROFILES_PER_DB`] per system (macOS / PC).
pub const MAX_SHARED_DB_ENTRIES: usize = 2 * MAX_PROFILES_PER_DB;
/// Hand-filled specs in the shared list.
pub const MAX_SHARED_SPECS: usize = 100;
/// JSON nesting depth (the document root is depth 1).
pub const MAX_DEPTH: usize = 8;

// ---------------------------------------------------------------------------------- source

/// Where a slot's computer comes from (`POST /vms/create` `computer_source`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputerSource {
    Builtin,
    UserDb,
    MergedPreferUser,
    CustomSpec,
}

impl ComputerSource {
    pub fn parse(raw: &str) -> Option<Self> {
        match js_trim(raw) {
            "builtin" => Some(Self::Builtin),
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
            Self::UserDb => "user_db",
            Self::MergedPreferUser => "merged_prefer_user",
            Self::CustomSpec => "custom_spec",
        }
    }

    /// `kin-computer create --corpus-mode` of a database source.
    pub fn corpus_mode(self) -> Option<&'static str> {
        match self {
            Self::UserDb => Some("replace"),
            Self::MergedPreferUser => Some("merge_prefer_custom"),
            _ => None,
        }
    }

    pub fn uses_database(self) -> bool {
        matches!(self, Self::UserDb | Self::MergedPreferUser)
    }
}

/// The create request's source choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceRequest {
    pub source: ComputerSource,
    pub db_id: Option<String>,
    pub spec_id: Option<String>,
}

/// A refused request: HTTP status, stable code, message (never contains submitted values).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpecError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    /// JSON path of the offending key (`profiles[3].api_key`), when there is one.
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

// ------------------------------------------------------------------- credential / depth scan

const SENSITIVE_KEYS: [&str; 9] = [
    "api_key",
    "token",
    "access_token",
    "refresh_token",
    "password",
    "secret",
    "cookie",
    "authorization",
    "private_key",
];

/// Personal device identifiers: never stored, counted in `stripped_fields`.
pub const IDENTIFIER_KEYS: [&str; 21] = [
    "serial_number",
    "serial_number_12",
    "mlb",
    "mlb_serial_17",
    "hardware_uuid",
    "uuid",
    "provisioning_udid",
    "machine_id",
    "guest_machine_id",
    "en0_mac",
    "mac",
    "rom_hex",
    "ssd_serial",
    "disk_serial",
    "chassis_serial",
    "baseboard_serial",
    "username",
    "full_name",
    "hostname",
    "local_hostname",
    "computer_name",
];

static SECRET_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:^|[^A-Za-z0-9])sk-(?:ant-|proj-)?[A-Za-z0-9_\-]{6,}",
        r"|(?:^|[^A-Za-z0-9])gh[po]_[A-Za-z0-9]{6,}",
        r"|\b(?i:bearer)\s+[A-Za-z0-9._~+/=\-]{6,}",
        r"|(?i:socks5h?)://[^\s/@]*:[^\s/@]*@",
        r"|(?i:https?)://[^\s/@]*:[^\s/@]*@",
        r"|-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
    ))
    .expect("static secret regex")
});

/// `Serial Number` / `serial-number` / `SerialNumber`-ish keys → `serial_number`.
pub fn normalize_key(k: &str) -> String {
    let chars: Vec<char> = k.trim().chars().collect();
    let mut out = String::with_capacity(chars.len() + 4);
    for (i, &c) in chars.iter().enumerate() {
        match c {
            ' ' | '-' | '.' => out.push('_'),
            c => {
                // Word boundaries: `apiKey` → `api_key`, `APIKey` → `api_key`.
                if c.is_ascii_uppercase() && i > 0 {
                    let prev = chars[i - 1];
                    let next_lower = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
                    if prev.is_ascii_lowercase()
                        || prev.is_ascii_digit()
                        || (prev.is_ascii_uppercase() && next_lower)
                    {
                        out.push('_');
                    }
                }
                out.push(c.to_ascii_lowercase());
            }
        }
    }
    out
}

fn sensitive_key(k: &str) -> bool {
    let n = normalize_key(k);
    SENSITIVE_KEYS
        .iter()
        .any(|s| n == *s || n.ends_with(&format!("_{s}")))
}

fn secret_value(s: &str) -> bool {
    SECRET_VALUE.is_match(s)
}

/// Depth, credential and forbidden-preset-env scan of a whole submitted document. The first hit
/// refuses everything; the error names the JSON path, never the value.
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
        Value::String(s) if secret_value(s) => Err(secret_error(path)),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                inspect_at(item, &format!("{path}[{i}]"), depth + 1)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (k, item) in map {
                let p = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                if secret_value(k) {
                    // The key itself looks like a credential: name its parent, never the key.
                    let redacted = if path.is_empty() {
                        "<redacted>".to_string()
                    } else {
                        format!("{path}.<redacted>")
                    };
                    return Err(secret_error(&redacted));
                }
                if sensitive_key(k) {
                    return Err(secret_error(&p));
                }
                if super::projection::FORBIDDEN_PRESET_ENV_KEYS.contains(&k.trim()) {
                    return Err(SpecError::new(
                        400,
                        "forbidden_preset_env_key",
                        "包含禁止写入槽位预设的环境变量键，整批已拒收",
                    )
                    .at(&p));
                }
                inspect_at(item, &p, depth + 1)?;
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

// ----------------------------------------------------------------------------- whitelist

#[derive(Clone, Copy)]
enum F {
    Str(usize),
    Int(f64, f64),
    Num(f64, f64),
    Bool,
    StrList(usize, usize),
    IntList(f64, f64, usize),
    Obj(&'static [(&'static str, F)]),
    ObjOrNull(&'static [(&'static str, F)]),
    ObjList(&'static [(&'static str, F)], usize),
    StrMap(usize, usize),
}

const MAC_CORES: &[(&str, F)] = &[
    ("total", F::Int(1.0, 256.0)),
    ("perf", F::Int(0.0, 256.0)),
    ("eff", F::Int(0.0, 256.0)),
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

/// One macOS model template (kin-computer `macos_machine_profiles.json` `profiles[]`).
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
    ("threads", F::Int(1.0, 512.0)),
    ("gpu_cores", F::Int(0.0, 512.0)),
    ("ram_options_gb", F::IntList(1.0, 4096.0, 16)),
    ("memory_type", F::Str(32)),
    ("memory_vendors", F::StrList(8, 32)),
    ("memory_speed", F::Str(32)),
    ("ssd_models", F::StrList(16, 64)),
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
    ("mfg_years", F::IntList(1990.0, 2100.0, 4)),
    ("cpu_name", F::Str(96)),
    ("cpu_speed", F::Str(32)),
    ("cpu_family", F::Int(0.0, 1e6)),
    ("cpu_model", F::Int(0.0, 1e6)),
    ("cpu_stepping", F::Int(0.0, 1e6)),
    ("cpu_cur_mhz", F::Int(0.0, 1e5)),
    ("cpu_max_mhz", F::Int(0.0, 1e5)),
    ("l2_per_core_kb", F::Int(0.0, 1e6)),
    ("l3_mb", F::Num(0.0, 1e4)),
    ("socket", F::Str(64)),
    ("dimm_slots", F::Int(0.0, 64.0)),
    ("dimm_parts", F::StrMap(8, 64)),
    ("gpu", F::Obj(MAC_GPU)),
];

/// `macos_machine_profiles.json` `macos_versions[]`.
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
    ("weight", F::Num(0.0, 1000.0)),
];
const MAC_ARCH_WEIGHTS: &[(&str, F)] =
    &[("arm64", F::Num(0.0, 1000.0)), ("x64", F::Num(0.0, 1000.0))];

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
    ("cpu_family_num", F::Int(0.0, 1e6)),
    ("cpu_model_num", F::Int(0.0, 1e6)),
    ("cpu_stepping_num", F::Int(0.0, 1e6)),
    ("core_count_num", F::Int(1.0, 512.0)),
    ("thread_count_num", F::Int(1.0, 1024.0)),
    ("max_speed_mhz", F::Int(0.0, 1e5)),
    ("current_speed_mhz", F::Int(0.0, 1e5)),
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

/// One PC DMI template (kin-computer `pc_dmi_profiles.json` entry).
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
    ("mem_array_max_gb", F::Int(0.0, 65536.0)),
    ("mem_devices", F::ObjList(PC_MEM_DEVICE, 32)),
    ("disk_hint", F::Obj(PC_DISK_HINT)),
    ("acpi", F::Obj(PC_ACPI)),
    ("kernel_profile", F::Obj(PC_KERNEL)),
    ("os_release", F::Obj(PC_OS_RELEASE)),
];

/// Hand-filled macOS hardware (`/specs` form).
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
    ("board_id", F::Str(64)),
    ("boot_rom_version", F::Str(96)),
];

/// Hand-filled PC (Linux / Windows) hardware.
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

/// What a whitelist rebuild dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dropped {
    /// Personal device identifiers (`serial_number` → count).
    pub stripped: BTreeMap<String, usize>,
    /// Other keys outside the whitelist (ignored, not stored).
    pub ignored: BTreeMap<String, usize>,
    /// Unicast OUIs recovered from stripped MAC addresses (first three bytes only).
    pub ouis: Vec<String>,
}

impl Dropped {
    fn note(&mut self, key: &str, v: &Value) {
        let n = normalize_key(key);
        if IDENTIFIER_KEYS.contains(&n.as_str()) {
            *self.stripped.entry(n.clone()).or_default() += 1;
            if n == "en0_mac" || n == "mac" {
                if let Some(o) = v.as_str().and_then(oui_of_mac) {
                    if !self.ouis.contains(&o) {
                        self.ouis.push(o);
                    }
                }
            }
        } else {
            let k: String = key.chars().take(64).collect();
            *self.ignored.entry(k).or_default() += 1;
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
                if v.is_null() && !matches!(f, F::ObjOrNull(_)) {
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
        F::Num(lo, hi) => match v.as_f64() {
            Some(n) if n.is_finite() && n >= lo && n <= hi => Ok(v.clone()),
            _ => Err(format!("{path} 应为 {lo}–{hi} 的数字")),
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
                let n = normalize_key(k);
                if IDENTIFIER_KEYS.contains(&n.as_str()) {
                    d.note(k, x);
                    continue;
                }
                if k.chars().count() > 32 || !printable(k) {
                    return Err(format!("{path} 的键名无效"));
                }
                out.insert(
                    k.clone(),
                    rebuild_val(F::Str(max_len), x, &format!("{path}.{k}"), d)?,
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
    LazyLock::new(|| Regex::new(r"^[A-Za-z]+[0-9]+,[0-9]+$").expect("static regex"));

fn check_mac_profile(p: &Map<String, Value>, path: &str) -> Result<(), String> {
    let model = p
        .get("model_identifier")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !MODEL_IDENTIFIER.is_match(model) {
        return Err(format!(
            "{path}.model_identifier 应形如 Mac14,2 / MacBookPro18,3"
        ));
    }
    match p.get("arch").and_then(Value::as_str) {
        Some("arm64" | "x64") => {}
        _ => return Err(format!("{path}.arch 应为 arm64 或 x64")),
    }
    for k in ["model_name", "marketing_name", "chip_brand"] {
        if !nonempty_str(p, k) {
            return Err(format!("{path}.{k} 必填"));
        }
    }
    if p.get("cores").and_then(|c| c.get("total")).is_none() {
        return Err(format!("{path}.cores.total 必填"));
    }
    if p.get("threads").is_none() {
        return Err(format!("{path}.threads 必填"));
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
    Ok(())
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
    if let Some(v) = sect("processor").and_then(|o| o.get("cpuid_vendor")) {
        if !matches!(v.as_str(), Some("GenuineIntel" | "AuthenticAMD")) {
            return Err(format!(
                "{path}.processor.cpuid_vendor 应为 GenuineIntel 或 AuthenticAMD"
            ));
        }
    }
    if !p
        .get("mem_devices")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return Err(format!("{path}.mem_devices 至少一项"));
    }
    Ok(())
}

/// `aa:bb:cc` (lowercase) when `raw` is a unicast OUI, else `None`.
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

// -------------------------------------------------------------------------- database intake

/// A submitted database before sanitising: the root extras of a macOS corpus document and the
/// profile list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedInput {
    pub root: Map<String, Value>,
    pub profiles: Vec<Value>,
}

/// Accepts a JSON array, `{"profiles": [...]}` (the kin-computer macOS corpus shape, root extras
/// kept), a single profile object, or JSONL / NDJSON text — as a string (file content / paste) or
/// an already-parsed JSON value. Runs the credential / depth scan over everything.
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

/// The sanitised database: corpora in kin-computer's own shapes plus the dry-run report.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbReport {
    /// `{schema_version: 2, profiles, macos_versions?, apple_ouis?, arch_weights?}` or `None`.
    pub macos_corpus: Option<Value>,
    /// `[ ...DMI profiles ]` or `None`.
    pub pc_corpus: Option<Value>,
    pub macos_count: usize,
    pub pc_count: usize,
    pub total: usize,
    pub dropped: Dropped,
    pub warnings: Vec<String>,
    /// `{index, message}` per refused entry.
    pub errors: Vec<Value>,
}

impl DbReport {
    pub fn entries(&self) -> usize {
        self.macos_count + self.pc_count
    }

    pub fn valid(&self) -> bool {
        self.errors.is_empty() && self.entries() > 0
    }

    pub fn kinds(&self) -> Vec<&'static str> {
        let mut k = Vec::new();
        if self.macos_count > 0 {
            k.push("macos");
        }
        if self.pc_count > 0 {
            k.push("pc");
        }
        k
    }

    /// The JSON the validate endpoint answers with (no profile content).
    pub fn to_json(&self) -> Value {
        json!({
            "valid": self.valid(),
            "total": self.total,
            "entries": self.entries(),
            "kinds": self.kinds(),
            "distribution": { "macos": self.macos_count, "pc": self.pc_count },
            "stripped_fields": self.dropped.stripped,
            "ignored_fields": self.dropped.ignored,
            "warnings": self.warnings,
            "errors": self.errors,
        })
    }
}

/// Whitelist-rebuild every profile. Entries that fail are listed in `errors` (nothing of them is
/// kept); personal identifiers are dropped and counted.
pub fn sanitize_database(input: &ParsedInput) -> DbReport {
    let mut r = DbReport {
        total: input.profiles.len(),
        ..DbReport::default()
    };
    let mut mac = Vec::new();
    let mut pc = Vec::new();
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
        let mut d = Dropped::default();
        let rebuilt = if is_mac {
            rebuild_obj(MAC_PROFILE, o, &path, &mut d)
                .and_then(|p| check_mac_profile(&p, &path).map(|()| p))
        } else if is_pc {
            rebuild_obj(PC_PROFILE, o, &path, &mut d)
                .and_then(|p| check_pc_profile(&p, &path).map(|()| p))
        } else {
            Err(format!(
                "{path} 无法识别：既不是 macOS 机型模板（缺 model_identifier），也不是 PC DMI 模板（缺 system / bios / processor）"
            ))
        };
        match rebuilt {
            Ok(p) => {
                r.dropped.merge(d);
                if is_mac {
                    mac.push(Value::Object(p));
                } else {
                    pc.push(Value::Object(p));
                }
            }
            Err(m) => r.errors.push(json!({ "index": i, "message": m })),
        }
    }
    r.macos_count = mac.len();
    r.pc_count = pc.len();
    // Root extras of a macOS corpus document.
    let mut root = Map::new();
    let mut root_drop = Dropped::default();
    for (k, v) in &input.root {
        let res = match k.as_str() {
            "macos_versions" => rebuild_val(F::ObjList(MAC_VERSION, 32), v, k, &mut root_drop),
            "arch_weights" => rebuild_val(F::Obj(MAC_ARCH_WEIGHTS), v, k, &mut root_drop),
            "apple_ouis" => match v.as_array() {
                Some(a) if a.len() <= 64 => {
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
            "schema_version" | "note" => continue,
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
    if !pc.is_empty() {
        r.pc_corpus = Some(Value::Array(pc));
    }
    r
}

// ----------------------------------------------------------------------------- spec intake

/// A sanitised hand-filled spec body (`name`, `os`, `hardware`, `preset`, `mac_oui`).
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

/// Validate and whitelist-rebuild a hand-filled spec.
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
    let os = match crate::machine_spec::normalize_computer_os(o.get("os").and_then(Value::as_str)) {
        Some(os @ ("macos" | "linux" | "windows")) => os,
        _ => return Err(field_error("os", "系统应为 macos、linux 或 windows")),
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

/// Mac chassis names kin-computer accepts (`custom_corpus.MAC_CHASSIS_NAMES`).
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

/// The same bounds kin-computer checks a `--spec-file` against, so a spec saved here builds.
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
        if let (Some(t), Some(c)) = (num("threads"), num("cores")) {
            if t < c {
                return Err(field_error("hardware.threads", "线程数不能少于核心数"));
            }
        }
    }
    Ok(())
}

/// A stored spec → the kin-computer `--spec-file` document: one machine as a flat JSON object in
/// kin-computer's own template shape (`custom_corpus.load_*_entries(spec=True)`): a Mac with
/// `model_identifier` / `cores` / `ram_gb` / `ssd_model` / `macos_product_version`, or a PC with
/// SMBIOS sections. Preset (`locale` / `theme` / `timezone`) and `mac_oui` ride along. Serials,
/// UUIDs and MAC tails are still derived per slot by kin-computer.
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

/// Example download for the import panel (`kind` = `macos` | `pc`).
pub fn database_template(kind: &str) -> Option<Value> {
    match kind {
        "macos" => Some(json!({
            "schema_version": 2,
            "note": "macOS 机型模板示例：只填公开机型规格。序列号、MLB、硬件 UUID、MAC、用户名 / 主机名不要填，导入时会自动剥离，每槽独立随机派生。",
            "macos_versions": [{
                "product_version": "15.7.3", "build_version": "24G419", "marketing": "Sequoia",
                "darwin_release": "24.6.0", "weight": 1
            }],
            "profiles": [{
                "model_identifier": "Mac14,2", "arch": "arm64", "model_name": "MacBook Air",
                "marketing_name": "MacBook Air (M2, 2022)", "board_id": "J413AP", "soc": "T8112",
                "chip_brand": "Apple M2", "cores": { "total": 8, "perf": 4, "eff": 4 }, "threads": 8,
                "gpu_cores": 10, "ram_options_gb": [8, 16, 24], "memory_type": "LPDDR5",
                "ssd_models": ["APPLE SSD AP0256Z", "APPLE SSD AP0512Z"], "battery": true,
                "en0": "wifi", "min_macos": "12.4"
            }]
        })),
        "pc" => Some(json!([{
            "profile_id": "Desktop/Dell/OptiPlex/7010 SFF",
            "category": "Desktop",
            "bios": { "Vendor": "Dell Inc.", "Version": "1.11.0", "Release Date": "11/02/2023" },
            "system": { "Manufacturer": "Dell Inc.", "Product Name": "OptiPlex SFF 7010", "Family": "OptiPlex" },
            "baseboard": { "Manufacturer": "Dell Inc.", "Product Name": "0P03K2" },
            "chassis": { "Manufacturer": "Dell Inc.", "Type": "Low Profile Desktop" },
            "processor": {
                "Manufacturer": "Intel(R) Corporation", "Version": "13th Gen Intel(R) Core(TM) i5-13500",
                "core_count_num": 14, "thread_count_num": 20, "cpuid_vendor": "GenuineIntel",
                "cpu_model_id": "13th Gen Intel(R) Core(TM) i5-13500"
            },
            "mem_devices": [{ "Size": "16 GB", "Type": "DDR4", "Speed": "3200 MT/s", "Manufacturer": "SK Hynix" }],
            "disk_hint": { "bus": "nvme", "model": "PC801 NVMe SK hynix 512GB" }
        }])),
        _ => None,
    }
}

// --------------------------------------------------------------------------------- storage

static SPEC_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^cs_[0-9a-f]{16}$").expect("static regex"));
static ENTRY_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ce_[0-9a-f]{16}$").expect("static regex"));
static VM_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").expect("static regex"));

/// The id of the one shared database (`computer_db_id`, `computer_spec_snapshot.db_id`).
pub const SHARED_DB_ID: &str = "shared";
const SHARED_DB_NAME: &str = "共享真机数据库";
/// `macos_versions` kept in the shared database (kin-computer accepts up to 50).
const MAX_MACOS_VERSIONS: usize = 50;
/// `apple_ouis` kept in the shared database (kin-computer accepts up to 64).
const MAX_APPLE_OUIS: usize = 64;

/// The pinned files a slot may name (`computer_spec_snapshot.file`).
const PINNED_FILES: [&str; 3] = ["spec.json", "macos-corpus.json", "pc-corpus.json"];

/// `<KIN_DATA_DIR | project/data>/computer-specs`.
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

fn read_doc(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()
        .filter(Value::is_object)
}

/// Key-order independent text of a value (duplicate detection).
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

/// `append` (default: add, skip exact duplicates) or `replace` (the systems present in the
/// import replace that system's templates; the other system is left alone).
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

/// What an import changed, plus the dry-run report of the submitted content.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportOutcome {
    pub mode: ImportMode,
    pub added: usize,
    pub duplicates: usize,
    /// Templates removed by `replace`.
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
    db.get(kind)
        .and_then(|k| k.get("entries"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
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

/// The system-wide store: one shared spec list and one shared computer database, read and
/// changed by every signed-in panel member (no per-account visibility).
///
/// `<root>/specs/<cs_id>.json`, `<root>/database.json`, `<root>/slots/<vm>/<pinned file>`; dirs
/// `0700`, files written atomically `0600`; ids are matched against a strict pattern before any
/// path is built.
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

    fn write_json(path: &Path, doc: &Value) -> Result<(), SpecError> {
        if let Some(dir) = path.parent() {
            mkdir_0700(dir).map_err(io_error)?;
        }
        let text = serde_json::to_string_pretty(doc)
            .map_err(|e| SpecError::new(500, "storage_failed", format!("序列化失败：{e}")))?;
        crate::vm_file::write_atomic_text(&path.to_string_lossy(), &text, Some(0o600))
            .map_err(io_error)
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

    // ---- specs

    /// Every saved spec, oldest first.
    pub fn list_specs(&self) -> Vec<Value> {
        let Ok(rd) = fs::read_dir(self.specs_dir()) else {
            return Vec::new();
        };
        let mut out: Vec<Value> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let id = name.strip_suffix(".json")?;
                SPEC_ID.is_match(id).then(|| read_doc(&e.path()))?
            })
            .collect();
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
        out
    }

    pub fn get_spec(&self, id: &str) -> Option<Value> {
        if !SPEC_ID.is_match(id) {
            return None;
        }
        read_doc(&self.specs_dir().join(format!("{id}.json")))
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

    /// Create a spec → `(doc, stripped/ignored summary)`.
    pub fn create_spec(
        &self,
        actor: Option<&str>,
        body: &Value,
        now: &str,
    ) -> Result<(Value, Dropped), SpecError> {
        let b = sanitize_spec_input(body)?;
        let _g = self.lock();
        if self.list_specs().len() >= MAX_SHARED_SPECS {
            return Err(SpecError::new(
                409,
                "limit_reached",
                format!("自定义规格最多 {MAX_SHARED_SPECS} 条（全员共享）"),
            ));
        }
        let id = Self::new_id("cs")?;
        let doc = Self::spec_doc(&id, &b, (now, actor), now, actor);
        Self::write_json(&self.specs_dir().join(format!("{id}.json")), &doc)?;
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
        let cur = self.get_spec(id).ok_or_else(SpecError::not_found)?;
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
        Self::write_json(&self.specs_dir().join(format!("{id}.json")), &doc)?;
        Ok((doc, b.dropped))
    }

    pub fn delete_spec(&self, id: &str) -> Result<(), SpecError> {
        let _g = self.lock();
        if self.get_spec(id).is_none() {
            return Err(SpecError::not_found());
        }
        fs::remove_file(self.specs_dir().join(format!("{id}.json"))).map_err(io_error)
    }

    // ---- the shared database

    /// The whole shared database document (profiles included; never sent to the browser).
    pub fn database(&self) -> Value {
        read_doc(&self.db_path()).unwrap_or_else(|| {
            json!({
                "schema_version": 1,
                "id": SHARED_DB_ID,
                "name": SHARED_DB_NAME,
                "macos": { "entries": [] },
                "pc": { "entries": [] },
                "stripped_fields": {},
                "updated_at": null,
                "updated_by": null,
            })
        })
    }

    /// Counts plus one label line per template (no profile content).
    pub fn database_summary(&self) -> Value {
        let db = self.database();
        let mut items = Vec::new();
        for kind in ["macos", "pc"] {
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
        let mac = entries_of(&db, "macos").len();
        let pc = entries_of(&db, "pc").len();
        let mut kinds = Vec::new();
        if mac > 0 {
            kinds.push("macos");
        }
        if pc > 0 {
            kinds.push("pc");
        }
        json!({
            "id": SHARED_DB_ID,
            "name": SHARED_DB_NAME,
            "entries": mac + pc,
            "limit": MAX_SHARED_DB_ENTRIES,
            "kinds": kinds,
            "distribution": { "macos": mac, "pc": pc },
            "stripped_fields": db.get("stripped_fields").cloned().unwrap_or_else(|| json!({})),
            "updated_at": db.get("updated_at").cloned().unwrap_or(Value::Null),
            "updated_by": db.get("updated_by").cloned().unwrap_or(Value::Null),
            "items": items,
        })
    }

    /// Validate, sanitise and add (or replace by system) templates in the shared database.
    /// Refusals (secrets, bad entries, over the limit) write nothing.
    pub fn import_database(
        &self,
        actor: Option<&str>,
        body: &Value,
        now: &str,
    ) -> Result<ImportOutcome, SpecError> {
        // The scan covers the envelope too (a token next to the content is still a token).
        let mut envelope = body.clone();
        if let Some(o) = envelope.as_object_mut() {
            o.remove("content");
        }
        inspect(&envelope, "")?;
        let mode = ImportMode::parse(body.get("mode"))?;
        let content = body.get("content").cloned().unwrap_or(Value::Null);
        let parsed = parse_database_input(&content)?;
        let report = sanitize_database(&parsed);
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
        let mut db = self.database();
        let mut out = ImportOutcome {
            mode,
            added: 0,
            duplicates: 0,
            replaced: 0,
            report: report.clone(),
        };
        let incoming: [(&str, Vec<Value>); 2] = [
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
                "pc",
                report
                    .pc_corpus
                    .as_ref()
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
        ];
        for (kind, profiles) in incoming {
            if profiles.is_empty() {
                continue;
            }
            let section = db[kind].as_object_mut().cloned().unwrap_or_default();
            let mut section = section;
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
                Self::merge_mac_extras(&mut section, report.macos_corpus.as_ref());
            }
            db[kind] = Value::Object(section);
        }
        for (kind, label) in [("macos", "macOS"), ("pc", "PC")] {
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
        let mut stripped: BTreeMap<String, usize> = db
            .get("stripped_fields")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        for (k, n) in &report.dropped.stripped {
            *stripped.entry(k.clone()).or_default() += n;
        }
        db["stripped_fields"] = json!(stripped);
        db["updated_at"] = json!(now);
        db["updated_by"] = json!(actor);
        Self::write_json(&self.db_path(), &db)?;
        Ok(out)
    }

    /// Union of `macos_versions` (by `product_version`) and `apple_ouis`; `arch_weights` of the
    /// newest import wins.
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

    /// Remove one template (`ce_…`).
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
        let mut db = self.database();
        let mut hit = false;
        for kind in ["macos", "pc"] {
            if let Some(list) = db[kind].get_mut("entries").and_then(Value::as_array_mut) {
                let before = list.len();
                list.retain(|e| e.get("id").and_then(Value::as_str) != Some(id));
                hit |= list.len() != before;
            }
        }
        if !hit {
            return Err(SpecError::not_found());
        }
        db["updated_at"] = json!(now);
        db["updated_by"] = json!(actor);
        Self::write_json(&self.db_path(), &db)
    }

    /// Empty one system (`macos` / `pc`) or everything (`all`) → templates removed.
    pub fn clear_database(
        &self,
        actor: Option<&str>,
        kind: &str,
        now: &str,
    ) -> Result<usize, SpecError> {
        let kinds: &[&str] = match kind {
            "macos" => &["macos"],
            "pc" => &["pc"],
            "all" => &["macos", "pc"],
            _ => {
                return Err(SpecError::new(
                    400,
                    "invalid_kind",
                    "kind 应为 macos、pc 或 all",
                ));
            }
        };
        let _g = self.lock();
        let mut db = self.database();
        let mut removed = 0;
        for k in kinds {
            removed += entries_of(&db, k).len();
            db[*k] = json!({ "entries": [] });
        }
        if kind == "all" {
            db["stripped_fields"] = json!({});
        }
        db["updated_at"] = json!(now);
        db["updated_by"] = json!(actor);
        Self::write_json(&self.db_path(), &db)?;
        Ok(removed)
    }

    // ---- slots

    /// The spec / database a create request names: a shared spec by id, or the shared database
    /// (`computer_db_id` absent or `shared`). Anything else answers `404`.
    pub fn resolve(&self, req: &SourceRequest) -> Result<Value, SpecError> {
        match req.source {
            ComputerSource::Builtin => Err(SpecError::new(
                400,
                "invalid_computer_source",
                "内置真机池不需要解析",
            )),
            ComputerSource::CustomSpec => {
                let id = req.spec_id.as_deref().ok_or_else(|| {
                    SpecError::new(
                        400,
                        "computer_spec_required",
                        "computer_source=custom_spec 需要 computer_spec_id",
                    )
                })?;
                self.get_spec(id).ok_or_else(SpecError::not_found)
            }
            ComputerSource::UserDb | ComputerSource::MergedPreferUser => {
                match req.db_id.as_deref() {
                    None | Some(SHARED_DB_ID) => Ok(self.database()),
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

    /// Copy what `kin-computer` reads for this slot to `slots/<vm>/` (0600) and return the
    /// record-safe `computer_spec_snapshot` (no paths, no profile content).
    ///
    /// `merged_prefer_user` while the shared database has no template for the system pins
    /// nothing (`entries: 0`, no `file`): the slot is drawn from the bundled pool, and the record
    /// says so. `user_db` in the same case is refused (`computer_db_empty`).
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
                let (file, kind) = if target_os == "macos" {
                    ("macos-corpus.json", "macos")
                } else {
                    ("pc-corpus.json", "pc")
                };
                let profiles: Vec<Value> = entries_of(doc, kind)
                    .iter()
                    .filter_map(|e| e.get("profile").cloned())
                    .collect();
                let n = profiles.len();
                if n == 0 {
                    if source == ComputerSource::UserDb {
                        return Err(database_empty_error(target_os));
                    }
                    (None, Value::Null, 0)
                } else if kind == "macos" {
                    let mut corpus = json!({ "schema_version": 2, "profiles": profiles });
                    for k in ["macos_versions", "apple_ouis", "arch_weights"] {
                        if let Some(v) = doc["macos"].get(k).filter(|v| match v {
                            Value::Array(a) => !a.is_empty(),
                            v => !v.is_null(),
                        }) {
                            corpus[k] = v.clone();
                        }
                    }
                    (Some(file), corpus, n)
                } else {
                    (Some(file), Value::Array(profiles), n)
                }
            }
            ComputerSource::Builtin => {
                return Err(SpecError::new(
                    400,
                    "invalid_computer_source",
                    "内置真机池不需要固定副本",
                ));
            }
        };
        mkdir_0700(&dir).map_err(io_error)?;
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
            let text = serde_json::to_string_pretty(&content)
                .map_err(|e| SpecError::new(500, "storage_failed", format!("序列化失败：{e}")))?;
            crate::vm_file::write_atomic_text(&dir.join(f).to_string_lossy(), &text, Some(0o600))
                .map_err(io_error)?;
            snap["sha256"] = json!(sha256_hex(text.as_bytes()));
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

    /// Drop a slot's pinned copy (a create that failed after pinning).
    pub fn unpin_slot(&self, vm_id: &str) {
        if let Some(dir) = self.slot_dir(vm_id) {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// Remove pinned copies (`slots/<vm>/`) whose slot is gone for good: `keep(vm)` is false
    /// (no record, no recycle-bin entry) and the directory is older than `grace_ms`, so a
    /// create between pinning and writing its record is left alone. Returns the removed ids.
    pub fn sweep_orphan_pins(
        &self,
        keep: &dyn Fn(&str) -> bool,
        now_ms: i64,
        grace_ms: i64,
    ) -> Vec<String> {
        let Ok(rd) = fs::read_dir(self.root.join("slots")) else {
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
            if fs::remove_dir_all(e.path()).is_ok() {
                removed.push(id);
            }
        }
        removed.sort();
        removed
    }
}

/// Pinned copies of slots that no longer exist: no `vms/<id>.json` and no recycle-bin entry
/// (a restore within the retention still rebuilds from its pin). Leader maintenance only.
pub fn sweep_orphan_slot_pins(
    project_root: &str,
    env: &SlotEnv,
    trash: &crate::trash::SlotTrash,
    now_ms: i64,
) -> Result<Vec<String>, String> {
    // Entry names are `<id>.<epoch ms>.<hex>`; slot ids never contain a dot. Damaged entries
    // (no readable meta) still protect their slot's pin.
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

fn database_empty_error(os: &str) -> SpecError {
    SpecError::new(
        400,
        "computer_db_empty",
        if os == "macos" {
            "共享真机数据库还没有 macOS 机型模板。请先在「规格」页导入，或改选「合并」/ 内置真机池。"
        } else {
            "共享真机数据库还没有 PC（Linux / Windows）DMI 模板。请先在「规格」页导入，或改选「合并」/ 内置真机池。"
        },
    )
}

/// Whether the shared database has templates for `os` (`macos` / `linux` / `windows`).
pub fn database_supports(doc: &Value, os: &str) -> bool {
    match os {
        "macos" => !entries_of(doc, "macos").is_empty(),
        "linux" | "windows" => !entries_of(doc, "pc").is_empty(),
        _ => false,
    }
}

/// `user_db` against a system the shared database has nothing for.
pub fn database_empty(os: &str) -> SpecError {
    database_empty_error(os)
}

// ------------------------------------------------------------------------- slot → kin-computer

/// What `kin-computer create` gets for a slot with a non-builtin source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputerInput {
    /// `--spec-file`, `--macos-corpus` or `--pc-corpus`.
    pub flag: &'static str,
    pub path: String,
    /// `--corpus-mode` (database sources only).
    pub corpus_mode: Option<&'static str>,
}

impl ComputerInput {
    /// Every flag the binary must list for this input.
    pub fn required_flags(&self) -> Vec<&'static str> {
        let mut v = vec![self.flag];
        if self.corpus_mode.is_some() {
            v.push("--corpus-mode");
        }
        v
    }
}

/// The record's `computer_source` (absent / unknown = builtin).
pub fn record_computer_source(vm: &JsValue) -> ComputerSource {
    vm.get("computer_source")
        .and_then(JsValue::as_str)
        .and_then(ComputerSource::parse)
        .unwrap_or(ComputerSource::Builtin)
}

/// The pinned kin-computer input of a slot (`None` = builtin). A pinned copy that is missing or
/// does not match the digest on the record is an error, never a silent builtin fallback.
pub fn slot_computer_input(
    project_root: &str,
    env: &SlotEnv,
    vm: &JsValue,
) -> Result<Option<ComputerInput>, SpecError> {
    let source = record_computer_source(vm);
    if source == ComputerSource::Builtin {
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
    // `merged_prefer_user` while the shared database had nothing for this system: the record
    // says it was drawn from the bundled pool, and it is rebuilt that way.
    if source == ComputerSource::MergedPreferUser
        && snap.get("file").is_some_and(JsValue::is_null)
        && snap.get("entries").and_then(JsValue::as_f64) == Some(0.0)
    {
        return Ok(None);
    }
    let file = snap.get("file").and_then(JsValue::as_str).unwrap_or("");
    let digest = snap.get("sha256").and_then(JsValue::as_str).unwrap_or("");
    if !PINNED_FILES.contains(&file) || digest.is_empty() {
        return Err(missing());
    }
    let id = vm.get("id").and_then(JsValue::as_str).unwrap_or("");
    let store = ComputerSpecStore::new(computer_specs_root(project_root, env));
    let path = store.slot_dir(id).ok_or_else(missing)?.join(file);
    let bytes = fs::read(&path).map_err(|_| missing())?;
    if sha256_hex(&bytes) != digest {
        return Err(missing());
    }
    let flag = match file {
        "spec.json" => "--spec-file",
        "macos-corpus.json" => "--macos-corpus",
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
        // A sensitive but non-secret key name is still named.
        let e = inspect(&json!({ "profiles": [{ "password": "x" }] }), "").unwrap_err();
        assert_eq!(e.path.as_deref(), Some("profiles[0].password"));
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
        // Everything is younger than the grace: nothing goes.
        assert!(store.sweep_orphan_pins(&keep, now, 60_000).is_empty());
        // Past the grace: only the slot with neither record nor bin entry goes.
        let removed = store.sweep_orphan_pins(&keep, now + 120_000, 60_000);
        assert_eq!(removed, ["vm-gone", "vm-gone-2"]);
        assert!(store.slot_dir("vm-live").unwrap().exists());
        assert!(store.slot_dir("vm-trashed").unwrap().exists());
        assert!(!store.slot_dir("vm-gone").unwrap().exists());
        assert!(root.join("slots").join("not.an.id").exists());
        let _ = fs::remove_dir_all(root);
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

    // ----------------------------------------------------------------- source parsing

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

    // ------------------------------------------------------------- credential refusal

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
            // Never echoes the value.
            assert!(!e.message.contains("sk-") && !e.message.contains("eyJ"));
        }
        // The same from text (JSONL) input.
        let text = "{\"model_identifier\":\"Mac14,2\"}\n{\"system\":{\"Manufacturer\":\"x\"},\"password\":\"hunter2\"}\n";
        let e = parse_database_input(&Value::String(text.into())).unwrap_err();
        assert_eq!(e.code, "secret_detected");
        assert_eq!(e.path.as_deref(), Some("line 2.password"));
    }

    #[test]
    fn ordinary_hardware_strings_are_not_mistaken_for_secrets() {
        // `Desk-`, `Disk-` contain `sk-` but not at a word start; plain https URLs carry no userinfo.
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

    // ------------------------------------------------------------------ size / count / depth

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

        // Root array (1) > object (2) > a (3) > ... depth 9.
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

    // ------------------------------------------------------------------- whitelist / strip

    #[test]
    fn the_real_corpus_survives_the_whitelist_unchanged() {
        let mac = parse_database_input(&Value::String(MAC_SAMPLE.into())).unwrap();
        let r = sanitize_database(&mac);
        assert!(r.valid(), "{:?}", r.errors);
        assert!(r.dropped.ignored.is_empty(), "{:?}", r.dropped.ignored);
        let src: Value = serde_json::from_str(MAC_SAMPLE).unwrap();
        assert_eq!(
            r.macos_corpus.as_ref().unwrap()["profiles"],
            src["profiles"]
        );
        assert_eq!(
            r.macos_corpus.as_ref().unwrap()["macos_versions"],
            src["macos_versions"]
        );

        let pc = parse_database_input(&Value::String(PC_SAMPLE.into())).unwrap();
        let r = sanitize_database(&pc);
        assert!(r.valid(), "{:?}", r.errors);
        assert!(r.dropped.ignored.is_empty(), "{:?}", r.dropped.ignored);
        assert_eq!(
            r.pc_corpus.clone().unwrap(),
            serde_json::from_str::<Value>(PC_SAMPLE).unwrap()
        );
        assert_eq!(r.kinds(), vec!["pc"]);
    }

    #[test]
    fn personal_identifiers_are_stripped_and_counted() {
        let mut pcs: Vec<Value> = serde_json::from_str(PC_SAMPLE).unwrap();
        pcs[0]["system"]["Serial Number"] = json!("5CD123ABC");
        pcs[0]["system"]["UUID"] = json!("4C4C4544-0035-3010-8052-B4C04F4E3732");
        pcs[0]["baseboard_serial"] = json!("/ABCDEF/");
        pcs[0]["hostname"] = json!("alices-pc");
        let mut mac: Value = serde_json::from_str(MAC_SAMPLE).unwrap();
        let p0 = mac["profiles"][0].as_object_mut().unwrap();
        for (k, v) in [
            ("serial_number", "C02XX1"),
            ("mlb", "C0212345"),
            ("hardware_uuid", "501725B8-5020-445C-B5A1-7ABC85CA2107"),
            ("provisioning_udid", "00008122-1"),
            ("en0_mac", "a4:83:e7:12:34:56"),
            ("rom_hex", "3C22FB26AAD4"),
            ("ssd_serial", "e7e3f081976294bd"),
            ("username", "alice"),
            ("full_name", "Alice Doe"),
            ("computer_name", "Alice’s MacBook"),
            ("local_hostname", "Alices-MacBook.local"),
        ] {
            p0.insert(k.into(), json!(v));
        }
        let mut all = mac["profiles"].as_array().unwrap().clone();
        all.extend(pcs);
        let input = ParsedInput {
            root: mac
                .as_object()
                .unwrap()
                .clone()
                .into_iter()
                .filter(|(k, _)| k != "profiles")
                .collect(),
            profiles: all,
        };
        let r = sanitize_database(&input);
        assert!(r.valid(), "{:?}", r.errors);
        for k in [
            "serial_number",
            "uuid",
            "baseboard_serial",
            "hostname",
            "mlb",
            "hardware_uuid",
            "provisioning_udid",
            "en0_mac",
            "rom_hex",
            "ssd_serial",
            "username",
            "full_name",
            "computer_name",
            "local_hostname",
        ] {
            assert!(r.dropped.stripped.contains_key(k), "{k} not reported");
        }
        let stored = format!(
            "{} {}",
            r.macos_corpus.clone().unwrap(),
            r.pc_corpus.clone().unwrap()
        );
        for needle in [
            "5CD123ABC",
            "4C4C4544",
            "ABCDEF",
            "alices-pc",
            "C02XX1",
            "501725B8",
            "e7e3f08",
            "Alice",
            "12:34:56",
        ] {
            assert!(
                !stored.contains(needle),
                "{needle} reached the stored corpus"
            );
        }
        // Only the unicast OUI of the stripped MAC is kept.
        let ouis = r.macos_corpus.clone().unwrap()["apple_ouis"].clone();
        assert!(ouis.as_array().unwrap().contains(&json!("a4:83:e7")));
        assert_eq!(
            r.to_json()["distribution"],
            json!({ "macos": r.macos_count, "pc": 3 })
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
        let b = sanitize_spec_input(&mac_spec("Air")).unwrap();
        assert_eq!(b.os, "macos");
        assert_eq!(b.mac_oui.as_deref(), Some("3c:22:fb"));
        assert_eq!(b.preset["timezone"], json!("America/Los_Angeles"));
        assert!(!b.hardware.contains_key("serial_number"));
        assert_eq!(b.dropped.stripped.get("hardware_uuid"), Some(&1));

        let mut bad = mac_spec("Air");
        bad["hardware"]["arch"] = json!("ppc");
        assert_eq!(
            sanitize_spec_input(&bad).unwrap_err().path.as_deref(),
            Some("hardware.arch")
        );
        let mut bad = mac_spec("Air");
        bad["mac_oui"] = json!("01:00:5e");
        assert_eq!(
            sanitize_spec_input(&bad).unwrap_err().path.as_deref(),
            Some("mac_oui")
        );
        // kin-computer's own bounds, so a saved spec also builds.
        for (k, v, path) in [
            ("cores_perf", json!(9), "hardware.cores_perf"),
            ("cores_eff", json!(0), "hardware.cores_perf"),
            ("model_name", json!("PowerBook"), "hardware.model_name"),
            ("chip_brand", json!("Intel Core i7"), "hardware.chip_brand"),
            ("ram_gb", json!(4), "hardware.ram_gb"),
            ("ssd_model", json!("Samsung 990"), "hardware.ssd_model"),
            ("threads", json!(32), "hardware.threads"),
        ] {
            let mut bad = mac_spec("Air");
            bad["hardware"][k] = v;
            assert_eq!(
                sanitize_spec_input(&bad).unwrap_err().path.as_deref(),
                Some(path),
                "{k}"
            );
        }
        let pc = json!({ "name": "Dell", "os": "windows", "hardware": { "manufacturer": "Dell Inc.", "product_name": "OptiPlex 7010", "cpu_model": "i5-13500", "ram_gb": 16 } });
        assert_eq!(sanitize_spec_input(&pc).unwrap().os, "windows");
        let mut no_cpu = pc.clone();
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
        let (doc, _) = store
            .create_spec(Some("u-a"), &mac_spec("Air"), "2026-01-01T00:00:00.000Z")
            .unwrap();
        let f = spec_kin_file(&doc);
        // The shape `kin-computer create --spec-file` reads (custom_corpus MAC_PROFILE_KEYS /
        // MAC_SLIM_KEYS): no wrapper, nothing outside its key set.
        let allowed = [
            "model_identifier",
            "arch",
            "model_name",
            "marketing_name",
            "chip_brand",
            "cores",
            "threads",
            "ram_gb",
            "ssd_model",
            "board_id",
            "boot_rom_version",
            "macos_product_version",
            "macos_build_version",
            "locale",
            "theme",
            "timezone",
            "mac_oui",
        ];
        for k in f.as_object().unwrap().keys() {
            assert!(
                allowed.contains(&k.as_str()),
                "{k} is not a kin-computer spec key"
            );
        }
        assert_eq!(f["model_identifier"], "Mac14,2");
        assert_eq!(f["cores"], json!({ "total": 8, "perf": 4, "eff": 4 }));
        assert_eq!(f["ram_gb"], 16);
        assert_eq!(f["macos_product_version"], "15.7.3");
        assert_eq!(f["macos_build_version"], "24G419");
        assert_eq!(f["mac_oui"], "3c:22:fb");
        assert_eq!(f["timezone"], "America/Los_Angeles");
        let s = f.to_string();
        assert!(!s.contains("C02XXXXXXX") && !s.contains("501725B8"));

        let pc = json!({ "name": "Dell", "os": "linux", "hardware": {
            "manufacturer": "Dell Inc.", "product_name": "Latitude 7440", "cpu_model": "i7-1365U",
            "cpuid_vendor": "GenuineIntel", "cores": 10, "threads": 12, "ram_gb": 32,
            "bios_vendor": "Dell Inc.", "chassis_type": "Notebook", "disk_model": "PM9A1" } });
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
        assert!(f.get("profile").is_none() && f.get("kind").is_none());
    }

    // ------------------------------------------------------------------------- storage

    #[test]
    fn one_shared_store_every_member_reads_and_changes_and_files_are_0600() {
        let root = scratch("shared");
        let store = ComputerSpecStore::new(&root);
        let now = "2026-01-01T00:00:00.000Z";
        // A fills in a spec and imports PC templates; B imports Mac templates.
        let (a_spec, _) = store.create_spec(Some("u-a"), &mac_spec("A"), now).unwrap();
        let a_id = a_spec["id"].as_str().unwrap().to_string();
        assert_eq!(a_spec["created_by"], "u-a");
        assert!(a_spec.get("owner_user_id").is_none() && a_spec.get("shared").is_none());
        let out = store
            .import_database(Some("u-a"), &json!({ "content": PC_SAMPLE }), now)
            .unwrap();
        assert_eq!((out.added, out.duplicates), (3, 0));
        store
            .import_database(Some("u-b"), &json!({ "content": MAC_SAMPLE }), now)
            .unwrap();

        // Everyone sees the one list and the one database, and may change either.
        assert_eq!(store.list_specs().len(), 1);
        let sum = store.database_summary();
        assert_eq!(sum["id"], "shared");
        assert_eq!(sum["distribution"], json!({ "macos": 2, "pc": 3 }));
        assert_eq!(sum["kinds"], json!(["macos", "pc"]));
        assert_eq!(sum["updated_by"], "u-b");
        assert_eq!(sum["items"].as_array().unwrap().len(), 5);
        assert!(
            !sum.to_string().contains("\"profile\""),
            "the summary carries no profile content"
        );
        let (upd, _) = store
            .update_spec(Some("u-b"), &a_id, &mac_spec("A by B"), now)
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
        assert!(database_supports(&store.resolve(&req).unwrap(), "windows"));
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

        // Append skips exact duplicates; replace swaps only the imported system.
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
            store.database_summary()["distribution"],
            json!({ "macos": 2, "pc": 1 })
        );
        assert_eq!(
            store
                .import_database(None, &json!({ "mode": "wipe", "content": PC_SAMPLE }), now)
                .unwrap_err()
                .path
                .as_deref(),
            Some("mode")
        );

        // Single-entry delete, clear by system, clear all.
        let first_mac = store.database_summary()["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["kind"] == "macos")
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        store
            .delete_database_entry(Some("u-b"), &first_mac, now)
            .unwrap();
        assert_eq!(
            store
                .delete_database_entry(None, &first_mac, now)
                .unwrap_err()
                .status,
            404
        );
        assert_eq!(
            store.database_summary()["distribution"],
            json!({ "macos": 1, "pc": 1 })
        );
        assert_eq!(store.clear_database(None, "pc", now).unwrap(), 1);
        assert_eq!(store.database_summary()["kinds"], json!(["macos"]));
        assert_eq!(
            store.clear_database(None, "bogus", now).unwrap_err().code,
            "invalid_kind"
        );
        assert_eq!(store.clear_database(None, "all", now).unwrap(), 1);
        assert_eq!(store.database_summary()["entries"], 0);
        store.delete_spec(&a_id).unwrap();
        assert_eq!(store.delete_spec(&a_id).unwrap_err().status, 404);

        // On disk: one flat store, 0600 files, 0700 dirs.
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
            assert!(store.get_spec(id).is_none(), "{id}");
            assert_eq!(store.delete_spec(id).unwrap_err().status, 404);
            assert_eq!(
                store
                    .update_spec(None, id, &mac_spec("x"), now)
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
        // 200 distinct PC templates per import; the shared database holds 400 in total and a
        // system never more than one corpus file can carry (200).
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
            store.database_summary()["entries"],
            MAX_PROFILES_PER_DB,
            "a refused import writes nothing"
        );
        // Replace instead of append fits.
        store
            .import_database(
                None,
                &json!({ "mode": "replace", "content": pcs("b") }),
                now,
            )
            .unwrap();
        for i in 0..MAX_SHARED_SPECS {
            store
                .create_spec(Some("u-a"), &mac_spec(&format!("s{i}")), now)
                .unwrap();
        }
        let e = store
            .create_spec(Some("u-b"), &mac_spec("x"), now)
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

    // ------------------------------------------------------------------------ slot pinning

    #[test]
    fn pinned_copy_survives_template_deletion_and_detects_tampering() {
        let project = scratch("pin");
        let root = computer_specs_root(&project.to_string_lossy(), &SlotEnv::empty());
        let store = ComputerSpecStore::new(&root);
        let now = "2026-01-01T00:00:00.000Z";
        store
            .import_database(Some("u-a"), &json!({ "content": MAC_SAMPLE }), now)
            .unwrap();
        store
            .import_database(Some("u-b"), &json!({ "content": PC_SAMPLE }), now)
            .unwrap();
        let doc = store.database();
        assert!(database_supports(&doc, "macos") && database_supports(&doc, "windows"));
        // The macOS pin is a kin-computer corpus document with the shared root extras.
        let snap = store
            .pin_for_slot("vm-06", ComputerSource::UserDb, &doc, "macos", now)
            .unwrap();
        let mac_pin: Value = serde_json::from_str(
            &fs::read_to_string(root.join("slots/vm-06/macos-corpus.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(mac_pin["profiles"].as_array().unwrap().len(), 2);
        assert!(mac_pin.get("macos_versions").is_some() && mac_pin.get("apple_ouis").is_some());
        assert_eq!(snap["db_id"], "shared");
        let snap = store
            .pin_for_slot(
                "vm-07",
                ComputerSource::MergedPreferUser,
                &doc,
                "windows",
                now,
            )
            .unwrap();
        assert_eq!(snap["file"], "pc-corpus.json");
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
        assert_eq!(ci.flag, "--pc-corpus");
        assert_eq!(ci.corpus_mode, Some("merge_prefer_custom"));
        assert_eq!(ci.required_flags(), vec!["--pc-corpus", "--corpus-mode"]);
        let pinned = PathBuf::from(&ci.path);
        assert_eq!(
            fs::metadata(&pinned).unwrap().permissions().mode() & 0o777,
            0o600
        );

        fs::write(&pinned, "[]").unwrap();
        let e =
            slot_computer_input(&project.to_string_lossy(), &SlotEnv::empty(), &v7).unwrap_err();
        assert_eq!(e.code, "computer_spec_snapshot_missing");
        // Builtin records never look for a pinned copy.
        let builtin =
            JsValue::Object(crate::jscompat_local::json::JsObject::new().with("id", "vm-08"));
        assert_eq!(
            slot_computer_input(&project.to_string_lossy(), &SlotEnv::empty(), &builtin),
            Ok(None)
        );

        // The database is empty now: user_db is refused, merged pins nothing and rebuilds builtin.
        let empty = store.database();
        assert_eq!(
            store
                .pin_for_slot("vm-09", ComputerSource::UserDb, &empty, "macos", now)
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
        // ...but a user_db record without a file is a broken snapshot, never builtin.
        let v9u = vm("vm-09", "user_db", &snap);
        assert_eq!(
            slot_computer_input(&project.to_string_lossy(), &SlotEnv::empty(), &v9u)
                .unwrap_err()
                .code,
            "computer_spec_snapshot_missing"
        );
        let _ = fs::remove_dir_all(project);
    }
}
