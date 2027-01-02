use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::schema::{
    SPEC_MAC_HW, SPEC_PC_HW, SPEC_PRESET, check_strings, has_fixed_identifier, printable,
    rebuild_obj,
};
use super::{Dropped, SpecError, inspect, normalize_oui};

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

pub(super) fn check_mac_profile(p: &Map<String, Value>, path: &str) -> Result<(), String> {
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

pub(super) fn bundled_product_versions() -> Vec<String> {
    BUNDLED_MACOS_RELEASES
        .iter()
        .map(|(v, _, _, _)| (*v).to_string())
        .collect()
}

pub(super) fn pool_has_release_for(pool: &[String], min_macos: &str) -> bool {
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

pub(super) fn check_mac_version(v: &Map<String, Value>, path: &str) -> Result<(), String> {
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

pub(super) fn check_pc_profile(p: &Map<String, Value>, path: &str) -> Result<(), String> {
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

#[derive(Clone, Debug, PartialEq)]
pub struct SpecBody {
    pub name: String,
    pub os: &'static str,
    pub hardware: Map<String, Value>,
    pub preset: Map<String, Value>,
    pub mac_oui: Option<String>,
    pub dropped: Dropped,
}

pub(super) fn field_error(path: &str, message: impl Into<String>) -> SpecError {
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
