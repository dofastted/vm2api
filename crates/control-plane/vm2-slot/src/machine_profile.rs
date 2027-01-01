//! Deterministic HMAC-SHA256 machine profile derived from account + pepper; catalog JSON is generated.

use std::collections::HashMap;
use std::sync::OnceLock;

use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::env::SlotEnv;
use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};

type HmacSha256 = Hmac<Sha256>;

pub const SLOT_MACHINE_PROFILE_SCHEMA: &str = "kin-slot-machine-profile/1";
pub const MACHINE_PROFILE_PEPPER_SETTINGS_KEY: &str = "slot_machine_profile_pepper";
pub const DEFAULT_OBSERVED_AT: &str = "2026-11-09T15:53:28.000Z";
const STANDARD_LOCALE: &str = "en_US.UTF-8";
const SECRET_SEED_KEYS: [&str; 4] = ["tool_id_seed", "session_id_seed", "cwd_seed", "account_key"];
const CATALOG_JSON: &str = include_str!("../data/machine_profile_catalog.json");
const TIMEZONES_JSON: &str = include_str!("../data/timezones.json");

struct Catalog {
    darwin_hardware: Vec<JsValue>,
    pc_dmi: Vec<JsValue>,
    linux_distros: Vec<JsValue>,
    first_names: Vec<String>,
    last_names: Vec<String>,
    apple_ouis: Vec<String>,
    apple_serial_chars: String,
    intel_mac_plants: Vec<String>,
    darwin_terminals: Vec<String>,
    linux_terminals: Vec<String>,
    win32_terminals: Vec<String>,
    disallowed_usernames: Vec<String>,
    us_timezones: Vec<String>,
}

fn strings(v: &JsValue, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(JsValue::as_array)
        .map(|a| {
            a.iter()
                .map(|x| x.as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn catalog() -> &'static Catalog {
    static C: OnceLock<Catalog> = OnceLock::new();
    C.get_or_init(|| {
        let v = jsjson::parse(CATALOG_JSON).expect("embedded catalog is valid JSON");
        let arr = |k: &str| {
            v.get(k)
                .and_then(JsValue::as_array)
                .cloned()
                .unwrap_or_default()
        };
        Catalog {
            darwin_hardware: arr("darwin_hardware"),
            pc_dmi: arr("pc_dmi"),
            linux_distros: arr("linux_distros"),
            first_names: strings(&v, "first_names"),
            last_names: strings(&v, "last_names"),
            apple_ouis: strings(&v, "apple_ouis"),
            apple_serial_chars: v
                .get("apple_serial_chars")
                .and_then(JsValue::as_str)
                .unwrap_or("CDFGHJKLMNPQRSTVWXYZ0123456789")
                .to_string(),
            intel_mac_plants: strings(&v, "intel_mac_plants"),
            darwin_terminals: strings(&v, "darwin_terminals"),
            linux_terminals: strings(&v, "linux_terminals"),
            win32_terminals: strings(&v, "win32_terminals"),
            disallowed_usernames: strings(&v, "disallowed_persona_usernames"),
            us_timezones: strings(&v, "us_timezones"),
        }
    })
}

fn timezones() -> &'static HashMap<String, String> {
    static T: OnceLock<HashMap<String, String>> = OnceLock::new();
    T.get_or_init(|| {
        let v = jsjson::parse(TIMEZONES_JSON).expect("embedded timezone table is valid JSON");
        v.get("zones")
            .and_then(JsValue::as_object)
            .map(|o| {
                o.iter()
                    .map(|(k, v)| (k.to_string(), v.as_str().unwrap_or_default().to_string()))
                    .collect()
            })
            .unwrap_or_default()
    })
}

pub fn valid_timezone(value: &str) -> String {
    let tz = js_trim(value);
    if tz.is_empty() || tz.starts_with('+') || tz.starts_with('-') {
        return String::new();
    }
    timezones()
        .get(&tz.to_lowercase())
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn hmac_buf(key: &[u8], label: &str) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(label.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

pub(crate) fn hmac_hex(key: &[u8], label: &str) -> String {
    hex::encode(hmac_buf(key, label))
}

pub(crate) fn compute_root_key(
    account_uuid: &str,
    email: &str,
    reseed_nonce: &str,
    fallback_seed: &str,
    pepper: &str,
) -> (Vec<u8>, String, bool, String) {
    let uuid = js_trim(account_uuid).to_lowercase();
    let email = normalize_email(email);
    let nonce = js_trim(reseed_nonce).to_string();
    let has_account = !uuid.is_empty() || !email.is_empty();
    let material = if has_account {
        format!("{uuid}|{email}|{nonce}")
    } else {
        let seed = if fallback_seed.is_empty() {
            "unassigned-slot"
        } else {
            js_trim(fallback_seed)
        };
        format!("ephemeral|{seed}|{nonce}")
    };
    let root = hmac_buf(pepper.as_bytes(), &material);
    let account_key = hmac_hex(&root, "account-key-v1");
    (root, account_key, !has_account, nonce)
}

fn read_u32_be(buf: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

fn read_u16_be(buf: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([buf[offset], buf[offset + 1]])
}

fn pick<'a, T>(buf: &[u8], offset: usize, list: &'a [T]) -> &'a T {
    let n = read_u32_be(buf, offset % (buf.len() - 3));
    &list[(n as usize) % list.len()]
}

fn title_case_word(word: &str) -> String {
    let clean: String = js_trim(word)
        .chars()
        .filter(char::is_ascii_alphabetic)
        .collect();
    if clean.is_empty() {
        return "Alex".into();
    }
    let mut out = clean[..1].to_uppercase();
    out.push_str(&clean[1..].to_lowercase());
    out
}

pub(crate) fn normalize_email(raw: &str) -> String {
    let s = js_trim(raw).to_lowercase();
    if s.contains('@') { s } else { String::new() }
}

pub fn normalize_os_family(raw: &str) -> &'static str {
    match js_trim(raw).to_lowercase().as_str() {
        "linux" => "linux",
        "darwin" | "macos" | "mac" => "darwin",
        "win32" | "windows" | "win" => "win32",
        _ => "",
    }
}

pub fn sanitize_official_package_managers(raw: &str) -> String {
    let mut out = Vec::new();
    for item in raw.split(',') {
        let tok = js_trim(item).to_ascii_lowercase();
        if matches!(tok.as_str(), "npm" | "yarn" | "pnpm") && !out.contains(&tok) {
            out.push(tok);
        }
    }
    if out.is_empty() {
        "npm".into()
    } else {
        out.join(",")
    }
}

pub fn sanitize_official_runtimes(raw: &str) -> String {
    let mut out = Vec::new();
    for item in raw.split(',') {
        let tok = js_trim(item).to_ascii_lowercase();
        if matches!(tok.as_str(), "bun" | "deno" | "node") && !out.contains(&tok) {
            out.push(tok);
        }
    }
    if out.is_empty() {
        "node".into()
    } else {
        out.join(",")
    }
}

pub fn is_known_legacy_os_family(raw: &str) -> bool {
    matches!(
        js_trim(raw).to_lowercase().as_str(),
        "linux" | "darwin" | "macos" | "mac" | "win32" | "windows" | "win"
    )
}

pub fn is_non_linux_home_path(path: &str) -> bool {
    let trimmed = js_trim(path);
    if trimmed.is_empty() {
        return false;
    }
    let b = trimmed.as_bytes();
    let is_win =
        (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') || trimmed.contains('\\');
    let is_mac_users = trimmed.eq_ignore_ascii_case("/users")
        || trimmed
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("/users/"));
    let is_mac = is_mac_users
        || trimmed.starts_with("/Volumes/")
        || trimmed.starts_with("/Applications/")
        || trimmed.starts_with("/Library/");
    is_win || is_mac
}

pub(crate) fn to_posix_locale(locale: &str) -> String {
    let raw = js_trim(locale);
    if raw.is_empty() {
        return STANDARD_LOCALE.into();
    }
    let base = raw
        .split('.')
        .next()
        .unwrap_or("")
        .split('@')
        .next()
        .unwrap_or("")
        .replace('-', "_");
    let parts: Vec<&str> = base.split('_').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 2
        && (2..=3).contains(&parts[0].len())
        && parts[0].chars().all(|c| c.is_ascii_alphabetic())
        && parts[1].len() == 2
        && parts[1].chars().all(|c| c.is_ascii_alphabetic())
    {
        return format!(
            "{}_{}.UTF-8",
            parts[0].to_lowercase(),
            parts[1].to_uppercase()
        );
    }
    STANDARD_LOCALE.into()
}

fn uuid_v4_from(buf: &[u8]) -> String {
    let mut b = buf[..16].to_vec();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn mac_from_oui(oui: &str, buf: &[u8], offset: usize) -> String {
    let b = |i: usize| format!("{:02x}", buf[(offset + i) % buf.len()]);
    format!("{}:{}:{}:{}", oui.to_lowercase(), b(0), b(1), b(2))
}

fn pc_serial(buf: &[u8]) -> String {
    let chars: Vec<char> = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789".chars().collect();
    (0..8)
        .map(|i| chars[(buf[i] as usize) % chars.len()])
        .collect()
}

struct Persona {
    first_lower: String,
    last_lower: String,
    username: String,
    full_name: String,
    handle: String,
    noreply: String,
}

fn persona(root: &[u8]) -> Persona {
    let c = catalog();
    let buf = hmac_buf(root, "persona-identity-v1");
    let first =
        title_case_word(&c.first_names[(read_u16_be(&buf, 0) as usize) % c.first_names.len()]);
    let last = title_case_word(&c.last_names[(read_u16_be(&buf, 2) as usize) % c.last_names.len()]);
    let fl = first.to_lowercase();
    let ll = last.to_lowercase();
    let mut username: String = format!("{fl}{ll}").chars().take(14).collect();
    if username.chars().count() < 3 || c.disallowed_usernames.contains(&username) {
        username = format!(
            "{fl}{}{}",
            ll.chars().take(4).collect::<String>(),
            (buf[4] % 89) + 10
        )
        .chars()
        .take(15)
        .collect();
    }
    let suffix = (read_u16_be(&buf, 6) % 900) + 100;
    let handle = format!("{fl}-{ll}-{suffix}");
    Persona {
        noreply: format!("{handle}@users.noreply.github.com"),
        full_name: format!("{first} {last}"),
        first_lower: fl,
        last_lower: ll,
        username,
        handle,
    }
}

fn hostname_ok(s: &str) -> bool {
    let b = s.as_bytes();
    let alnum = |c: &u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    !b.is_empty()
        && b.len() <= 63
        && alnum(&b[0])
        && alnum(&b[b.len() - 1])
        && b.iter().all(|c| alnum(c) || *c == b'-')
}

fn derive_linux_hostname(p: &Persona, slug: &str, buf: &[u8]) -> (String, String) {
    let tag = hex::encode(&buf[0..2]);
    let cand: String = format!("{}-{slug}-{tag}", p.first_lower)
        .chars()
        .take(32)
        .collect();
    let cand = cand.trim_end_matches('-').to_string();
    let h = if hostname_ok(&cand) {
        cand
    } else {
        format!("workstation-{tag}")
    };
    (h.clone(), h)
}

fn apple_serial(arch: &str, buf: &[u8]) -> String {
    let c = catalog();
    let chars: Vec<char> = c.apple_serial_chars.chars().collect();
    if arch == "arm64" {
        return (0..10)
            .map(|i| chars[(buf[i % buf.len()] as usize) % chars.len()])
            .collect();
    }
    let plant = if c.intel_mac_plants.is_empty() {
        "C02"
    } else {
        c.intel_mac_plants[(buf[0] as usize) % c.intel_mac_plants.len()].as_str()
    };
    let tail: String = (0..9)
        .map(|i| chars[(buf[(i + 1) % buf.len()] as usize) % chars.len()])
        .collect();
    format!("{plant}{tail}")
}

fn derive_darwin_hostname(p: &Persona, slug: &str, buf: &[u8]) -> (String, String) {
    let tag = hex::encode(&buf[0..1]);
    let base: String = format!("{}-{slug}", p.first_lower)
        .chars()
        .take(26)
        .collect();
    let base = base.trim_end_matches('-');
    let h = if hostname_ok(base) {
        format!("{base}-{tag}")
    } else {
        format!("macbook-{tag}")
    };
    (format!("{h}.local"), format!("{h}.local"))
}

fn derive_windows_hostname(buf: &[u8]) -> (String, String) {
    let chars: Vec<char> = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789".chars().collect();
    let suffix: String = (0..7)
        .map(|i| chars[(buf[i % buf.len()] as usize) % chars.len()])
        .collect();
    let h = format!("DESKTOP-{suffix}");
    (h.clone(), h)
}

#[derive(Clone, Debug, Default)]
pub struct ProfileInput {
    pub account_uuid: String,
    pub email: String,
    pub reseed_nonce: String,
    pub fallback_seed: String,
    pub pepper: String,
    pub os_family: String,
    pub arch: String,
    pub three_os: bool,
    pub timezone_hint: String,
    pub locale: String,
    pub observed_at: Option<String>,
}

pub fn three_os_opt_in(_input: &JsValue, _env: &SlotEnv) -> bool {
    true
}

pub fn derive_slot_machine_profile(input: &ProfileInput) -> JsObject {
    let c = catalog();
    let (root, account_key, ephemeral, nonce) = compute_root_key(
        &input.account_uuid,
        &input.email,
        &input.reseed_nonce,
        &input.fallback_seed,
        &input.pepper,
    );
    let has_account = !ephemeral;

    let req_os = normalize_os_family(&input.os_family);
    let os_family = if !req_os.is_empty() { req_os } else { "linux" };
    let p = persona(&root);
    let hw_buf = hmac_buf(&root, "hardware-select-v1");
    let serial_buf = hmac_buf(&root, "hardware-serial-v1");
    let mac_buf = hmac_buf(&root, "network-mac-v1");
    let uuid_buf = hmac_buf(&root, "smbios-uuid-v1");
    let boot_buf = hmac_buf(&root, "boot-id-v1");
    let env_buf = hmac_buf(&root, "runtime-env-v1");
    let device_id = hmac_hex(&root, "device-id-user-id-v1");
    let machine_id = hmac_hex(&root, "machine-id-v1");
    let guest_machine_id = hmac_hex(&root, "guest-machine-id-v1")[..32].to_string();
    let cwd_seed = hmac_hex(&root, "cwd-mapper-seed-v1");
    let tool_id_seed = hmac_hex(&root, "tool-id-feistel-seed-v1");
    let session_id_seed = hmac_hex(&root, "session-id-seed-v1");
    let feistel_seed = hmac_hex(&root, "git-commit-feistel-seed-v1");
    let tz = valid_timezone(&input.timezone_hint);
    let timezone = if tz.is_empty() {
        pick(&env_buf, 0, &c.us_timezones).clone()
    } else {
        tz
    };
    let locale = to_posix_locale(&input.locale);
    let hardware_uuid = uuid_v4_from(&uuid_buf);
    let boot_id = uuid_v4_from(&boot_buf);
    let observed_at = input
        .observed_at
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_OBSERVED_AT.into());
    let sv = |v: &JsValue, k: &str| v.get(k).cloned().unwrap_or(JsValue::Null);

    let (
        platform,
        platform_raw,
        deploy,
        arch,
        st_os,
        st_arch,
        os_id,
        os_pretty,
        os_version,
        kernel_release,
        lx_id,
        lx_ver,
        lx_kernel,
        windows_current_build,
        shell,
        terminal,
        package_managers,
        runtimes,
        path_sep,
        machine_home,
        ls_group,
        hostnames,
        hw,
    ) = if os_family == "darwin" {
        let req_arch = js_trim(&input.arch).to_lowercase();
        let filtered: Vec<&JsValue> = if matches!(req_arch.as_str(), "arm64" | "x64") {
            c.darwin_hardware
                .iter()
                .filter(|x| x.get("arch").and_then(JsValue::as_str) == Some(req_arch.as_str()))
                .collect()
        } else {
            c.darwin_hardware.iter().collect()
        };
        let h = if filtered.is_empty() {
            pick(&hw_buf, 0, &c.darwin_hardware)
        } else {
            *pick(&hw_buf, 0, &filtered)
        };
        let arch = h
            .get("arch")
            .and_then(JsValue::as_str)
            .unwrap_or("arm64")
            .to_string();
        let oui = if c.apple_ouis.is_empty() {
            "3c:22:fb"
        } else {
            pick(&mac_buf, 0, &c.apple_ouis).as_str()
        };
        let mac = mac_from_oui(oui, &mac_buf, 4);
        let serial = apple_serial(&arch, &serial_buf);
        let releases = h
            .get("releases")
            .and_then(JsValue::as_array)
            .cloned()
            .unwrap_or_default();
        let rel_entry = if releases.is_empty() {
            JsValue::Null
        } else {
            pick(&hw_buf, 4, &releases).clone()
        };
        let kernel = rel_entry
            .get("kernel")
            .and_then(JsValue::as_str)
            .unwrap_or("24.6.0")
            .to_string();
        let os_pretty = rel_entry
            .get("os_pretty")
            .and_then(JsValue::as_str)
            .unwrap_or("macOS Sequoia 15.8.2")
            .to_string();
        let mem_opts = h
            .get("memory_gb_options")
            .and_then(JsValue::as_array)
            .cloned()
            .unwrap_or_default();
        let mem = if mem_opts.is_empty() {
            16.0
        } else {
            pick(&hw_buf, 8, &mem_opts).as_f64().unwrap_or(16.0)
        };
        let terminal = if c.darwin_terminals.is_empty() {
            "Apple_Terminal".to_string()
        } else {
            pick(&env_buf, 4, &c.darwin_terminals).clone()
        };
        let hostnames = derive_darwin_hostname(
            &p,
            h.get("host_slug")
                .and_then(JsValue::as_str)
                .unwrap_or("macbook-pro"),
            &env_buf,
        );
        let mut hw = JsObject::new();
        hw.set("observed_at", observed_at.clone());
        hw.set("model_id", sv(h, "model_id"));
        hw.set("model_name", sv(h, "model_name"));
        hw.set("manufacturer", "Apple Inc.");
        hw.set("cpu_model", sv(h, "cpu_model"));
        hw.set("cpu_cores", sv(h, "cpu_cores"));
        hw.set("memory_gb", mem);
        hw.set("memory_bytes", mem * 1024f64.powi(3));
        hw.set("root_disk", sv(h, "root_disk"));
        hw.set("mac", mac);
        hw.set("board_name", sv(h, "board_name"));
        hw.set("bios_version", sv(h, "bios_version"));
        hw.set("serial", serial.clone());
        hw.set("hardware_uuid", hardware_uuid.to_uppercase());
        hw.set("machine_id", guest_machine_id.clone());
        hw.set("shell", "zsh");
        hw.set("package_managers", "npm");
        hw.set("runtimes", "node");
        (
            "macos",
            "darwin",
            "unknown-darwin",
            arch.clone(),
            "MacOS",
            arch,
            "macos".to_string(),
            os_pretty,
            format!("Darwin {kernel}"),
            kernel,
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            "zsh",
            terminal,
            "npm".to_string(),
            "node",
            "/",
            format!("/Users/{}", p.username),
            "staff".to_string(),
            hostnames,
            hw,
        )
    } else if os_family == "win32" {
        let h = pick(&hw_buf, 0, &c.pc_dmi);
        let oui = h.get("oui").map(|v| v.to_js_string()).unwrap_or_default();
        let mac = mac_from_oui(&oui, &mac_buf, 4);
        let serial = pc_serial(&serial_buf);
        let version_or = |fallback: &str| match h.get("version") {
            Some(v) if v.truthy() => v.clone(),
            _ => sv(h, fallback),
        };
        let win_build = "22631".to_string();
        let kernel = format!("10.0.{win_build}");
        let terminal = if c.win32_terminals.is_empty() {
            "WindowsTerminal".to_string()
        } else {
            pick(&env_buf, 4, &c.win32_terminals).clone()
        };
        let hostnames = derive_windows_hostname(&env_buf);
        let mem = h.get("memory_gb").and_then(JsValue::as_f64).unwrap_or(16.0);
        let uuid_upper = hardware_uuid.to_uppercase();
        let mut hw = JsObject::new();
        hw.set("observed_at", observed_at.clone());
        hw.set("model_id", sv(h, "product"));
        hw.set("model_name", version_or("product"));
        hw.set("manufacturer", sv(h, "manufacturer"));
        hw.set("cpu_model", sv(h, "cpu_model"));
        hw.set("cpu_cores", sv(h, "cpu_cores"));
        hw.set("memory_gb", sv(h, "memory_gb"));
        hw.set("memory_bytes", mem * 1024f64.powi(3));
        hw.set("root_disk", sv(h, "root_disk"));
        hw.set("gpu_model", sv(h, "gpu_model"));
        hw.set("mac", mac);
        hw.set("board_name", sv(h, "board_name"));
        hw.set("bios_version", sv(h, "bios_version"));
        hw.set("serial", serial.clone());
        hw.set("hardware_uuid", uuid_upper.clone());
        hw.set("machine_id", guest_machine_id.clone());
        hw.set("shell", "powershell");
        hw.set("package_managers", "npm");
        hw.set("runtimes", "node");
        let mut dmi = JsObject::new();
        dmi.set("manufacturer", sv(h, "manufacturer"));
        dmi.set("product", sv(h, "product"));
        dmi.set("version", version_or("bios_version"));
        dmi.set("family", sv(h, "family"));
        dmi.set("serial", serial);
        dmi.set("uuid", uuid_upper);
        hw.set("dmi", dmi);
        (
            "windows",
            "win32",
            "unknown-win32",
            "x64".to_string(),
            "Windows",
            "x64".to_string(),
            "windows".to_string(),
            "Windows 11 Pro".to_string(),
            format!("Windows_NT {kernel}"),
            kernel,
            String::new(),
            String::new(),
            String::new(),
            win_build,
            "powershell",
            terminal,
            "npm".to_string(),
            "node",
            "\\",
            format!("C:\\Users\\{}", p.username),
            p.username.clone(),
            hostnames,
            hw,
        )
    } else {
        let h = pick(&hw_buf, 0, &c.pc_dmi);
        let oui = h.get("oui").map(|v| v.to_js_string()).unwrap_or_default();
        let mac = mac_from_oui(&oui, &mac_buf, 4);
        let serial = pc_serial(&serial_buf);
        let version_or = |fallback: &str| match h.get("version") {
            Some(v) if v.truthy() => v.clone(),
            _ => sv(h, fallback),
        };
        let distro = pick(&hw_buf, 4, &c.linux_distros).clone();
        let kernels = distro
            .get("kernels")
            .and_then(JsValue::as_array)
            .cloned()
            .unwrap_or_default();
        let kernel = pick(&hw_buf, 8, &kernels).to_js_string();
        let os_id = distro
            .get("id")
            .map(|v| v.to_js_string())
            .unwrap_or_default();
        let os_pretty = distro
            .get("os_pretty")
            .map(|v| v.to_js_string())
            .unwrap_or_default();
        let lx_ver = distro
            .get("version_id")
            .map(|v| v.to_js_string())
            .unwrap_or_default();
        let terminal = pick(&env_buf, 4, &c.linux_terminals).clone();
        let package_managers = sanitize_official_package_managers(
            &distro
                .get("package_managers")
                .map(|v| v.to_js_string())
                .unwrap_or_default(),
        );
        let hostnames = derive_linux_hostname(
            &p,
            h.get("host_slug").and_then(JsValue::as_str).unwrap_or(""),
            &env_buf,
        );
        let mem = h.get("memory_gb").and_then(JsValue::as_f64).unwrap_or(16.0);
        let mut hw = JsObject::new();
        hw.set("observed_at", observed_at.clone());
        hw.set("model_id", sv(h, "product"));
        hw.set("model_name", version_or("product"));
        hw.set("manufacturer", sv(h, "manufacturer"));
        hw.set("cpu_model", sv(h, "cpu_model"));
        hw.set("cpu_cores", sv(h, "cpu_cores"));
        hw.set("memory_gb", sv(h, "memory_gb"));
        hw.set("memory_bytes", mem * 1024f64.powi(3));
        hw.set("root_disk", sv(h, "root_disk"));
        hw.set("gpu_model", sv(h, "gpu_model"));
        hw.set("mac", mac);
        hw.set("board_name", sv(h, "board_name"));
        hw.set("bios_version", sv(h, "bios_version"));
        hw.set("serial", serial.clone());
        hw.set("hardware_uuid", hardware_uuid.clone());
        hw.set("machine_id", guest_machine_id.clone());
        hw.set("shell", "bash");
        hw.set("package_managers", package_managers.clone());
        hw.set("runtimes", "node");
        let mut dmi = JsObject::new();
        dmi.set("manufacturer", sv(h, "manufacturer"));
        dmi.set("product", sv(h, "product"));
        dmi.set("version", version_or("bios_version"));
        dmi.set("family", sv(h, "family"));
        dmi.set("serial", serial);
        dmi.set("uuid", hardware_uuid.clone());
        hw.set("dmi", dmi);
        (
            "linux",
            "linux",
            "unknown-linux",
            "x64".to_string(),
            "Linux",
            "x64".to_string(),
            os_id.clone(),
            os_pretty,
            format!("Linux {kernel}"),
            kernel.clone(),
            os_id,
            lx_ver,
            kernel,
            String::new(),
            "bash",
            terminal,
            package_managers,
            "node",
            "/",
            format!("/home/{}", p.username),
            p.username.clone(),
            hostnames,
            hw,
        )
    };

    let claude_config_dir = format!("{machine_home}{path_sep}.claude");
    let work_root = format!("{machine_home}{path_sep}work");
    let mut o = JsObject::new();
    o.set("schema", SLOT_MACHINE_PROFILE_SCHEMA);
    o.set("ephemeral", !has_account);
    o.set("account_key", account_key);
    o.set("reseed_nonce", nonce);
    o.set("os_family", os_family);
    o.set("platform", platform);
    o.set("platform_raw", platform_raw);
    o.set("deployment_environment", deploy);
    o.set("arch", arch);
    o.set("stainless_os", st_os);
    o.set("stainless_arch", st_arch);
    o.set("os_id", os_id);
    o.set("os_pretty", os_pretty);
    o.set("os_version", os_version);
    o.set("kernel_release", kernel_release);
    if os_family == "linux" {
        o.set("linux_distro_id", lx_id);
        o.set("linux_distro_version", lx_ver);
        o.set("linux_kernel", lx_kernel);
    }
    if !windows_current_build.is_empty() {
        o.set("windows_current_build", windows_current_build);
    }
    o.set("boot_id", boot_id);
    o.set("node_version", "v26.12.1");
    o.set("shell", shell);
    o.set("terminal", terminal);
    o.set("package_managers", package_managers);
    o.set("runtimes", runtimes);
    o.set("username", p.username.clone());
    o.set("ls_owner", p.username.clone());
    o.set("ls_group", ls_group);
    o.set("path_sep", path_sep);
    o.set("machine_home", machine_home);
    o.set("claude_config_dir", claude_config_dir);
    o.set("work_root", work_root);
    o.set("hostname", hostnames.0);
    o.set("display_hostname", hostnames.1);
    o.set("device_id", device_id);
    o.set("machine_id", machine_id);
    o.set("guest_machine_id", guest_machine_id);
    o.set("timezone", timezone);
    o.set("locale", locale);
    o.set("cwd_seed", cwd_seed);
    o.set("tool_id_seed", tool_id_seed);
    o.set("session_id_seed", session_id_seed);
    let mut git = JsObject::new();
    git.set("name", p.full_name);
    git.set("email", p.noreply);
    git.set("handle", p.handle);
    git.set("feistel_seed", feistel_seed);
    o.set("git_persona", git);
    o.set("hardware", hw);
    let _ = p.last_lower;
    o
}

/// Overlay `kin-computer`'s `slot-machine-profile.json` SSOT onto a slot `machine_profile`,
/// keeping account/pepper-derived cryptographic seeds (`account_key`, `device_id`, `machine_id`,
/// `cwd_seed`, `tool_id_seed`, `session_id_seed`, `git_persona.feistel_seed`) intact while
/// ensuring OS, kernel, hardware, username, home, hostname, and boot_id never split-brain.
pub fn merge_computer_ssot_into_profile(profile: &mut JsObject, computer_smp: &JsObject) {
    let os_family = normalize_os_family(
        computer_smp
            .get("os_family")
            .and_then(JsValue::as_str)
            .unwrap_or(""),
    );
    if os_family.is_empty() {
        return;
    }
    for k in [
        "os_family",
        "platform",
        "platform_raw",
        "deployment_environment",
        "arch",
        "stainless_os",
        "stainless_arch",
        "os_id",
        "os_pretty",
        "os_version",
        "kernel_release",
        "kernel_version",
        "shell",
        "terminal",
        "username",
        "ls_owner",
        "ls_group",
        "path_sep",
        "machine_home",
        "claude_config_dir",
        "work_root",
        "hostname",
        "display_hostname",
        "guest_machine_id",
        "boot_id",
        "windows_current_build",
        "timezone",
        "locale",
        "hardware",
        "macos_persona",
    ] {
        if let Some(v) = computer_smp.get(k) {
            if !v.is_null() {
                profile.set(k, v.clone());
            }
        }
    }
    if let Some(pm) = computer_smp
        .get("package_managers")
        .and_then(JsValue::as_str)
    {
        profile.set("package_managers", sanitize_official_package_managers(pm));
    }
    if let Some(rt) = computer_smp.get("runtimes").and_then(JsValue::as_str) {
        profile.set("runtimes", sanitize_official_runtimes(rt));
    }
    if os_family == "linux" {
        for k in ["linux_distro_id", "linux_distro_version", "linux_kernel"] {
            if let Some(v) = computer_smp.get(k).filter(|v| v.truthy()) {
                profile.set(k, v.clone());
            }
        }
        profile.remove("macos_persona");
        profile.remove("windows_current_build");
    } else {
        for k in ["linux_distro_id", "linux_distro_version", "linux_kernel"] {
            profile.remove(k);
        }
        if os_family != "darwin" {
            profile.remove("macos_persona");
        }
        if os_family != "win32" {
            profile.remove("windows_current_build");
        }
    }
    // Always keep OS-dependent canonical platform / path_sep / claude_config_dir / ls_owner / ls_group
    // converged with the merged SSOT so stale pre-merge defaults never survive.
    let (canon_platform, canon_raw, canon_deploy, canon_stainless, canon_sep) = match os_family {
        "darwin" => ("macos", "darwin", "unknown-darwin", "MacOS", "/"),
        "win32" => ("windows", "win32", "unknown-win32", "Windows", "\\"),
        _ => ("linux", "linux", "unknown-linux", "Linux", "/"),
    };
    profile.set("os_family", os_family);
    profile.set("platform", canon_platform);
    profile.set("platform_raw", canon_raw);
    profile.set("deployment_environment", canon_deploy);
    profile.set("stainless_os", canon_stainless);
    profile.set("path_sep", canon_sep);
    if let Some(home) = profile
        .get("machine_home")
        .and_then(JsValue::as_str)
        .map(js_trim)
        .filter(|h| !h.is_empty())
        .map(str::to_owned)
    {
        let has_ssot_cc = computer_smp
            .get("claude_config_dir")
            .and_then(JsValue::as_str)
            .is_some_and(|s| !js_trim(s).is_empty());
        if !has_ssot_cc {
            let trimmed = home.trim_end_matches(['/', '\\']);
            let cc_dir = if os_family == "win32" {
                format!("{trimmed}\\.claude")
            } else {
                format!("{trimmed}/.claude")
            };
            profile.set("claude_config_dir", cc_dir);
        }
    }
    if let Some(user) = profile
        .get("username")
        .and_then(JsValue::as_str)
        .map(js_trim)
        .filter(|u| !u.is_empty())
        .map(str::to_owned)
    {
        if !computer_smp
            .get("ls_owner")
            .and_then(JsValue::as_str)
            .is_some_and(|s| !js_trim(s).is_empty())
        {
            profile.set("ls_owner", user.as_str());
        }
        if !computer_smp
            .get("ls_group")
            .and_then(JsValue::as_str)
            .is_some_and(|s| !js_trim(s).is_empty())
        {
            let grp = match os_family {
                "darwin" => "staff",
                "win32" => "Users",
                _ => user.as_str(),
            };
            profile.set("ls_group", grp);
        }
    }
}

pub fn coerce_legacy_profile_to_linux(profile: &JsObject, fallback_seed: &str) -> JsObject {
    let raw_os = profile
        .get("os_family")
        .and_then(JsValue::as_str)
        .map(normalize_os_family)
        .unwrap_or("");
    if !raw_os.is_empty() {
        let mut out = profile.clone();
        if let Some(pm) = out
            .get("package_managers")
            .and_then(JsValue::as_str)
            .map(str::to_owned)
        {
            out.set("package_managers", sanitize_official_package_managers(&pm));
        }
        if let Some(rt) = out
            .get("runtimes")
            .and_then(JsValue::as_str)
            .map(str::to_owned)
        {
            out.set("runtimes", sanitize_official_runtimes(&rt));
        }
        if raw_os != "linux" {
            out.remove("linux_distro_id");
            out.remove("linux_distro_version");
            out.remove("linux_kernel");
        }
        return out;
    }
    let s = |k: &str| {
        profile
            .get(k)
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("")
    };
    let dev = s("device_id");
    let seed = if !dev.is_empty() {
        dev
    } else if !fallback_seed.is_empty() {
        fallback_seed
    } else {
        "legacy-slot"
    };
    let mut out = derive_slot_machine_profile(&ProfileInput {
        reseed_nonce: s("reseed_nonce").to_string(),
        fallback_seed: seed.to_string(),
        pepper: "legacy-profile-normalize".to_string(),
        os_family: "linux".to_string(),
        timezone_hint: s("timezone").to_string(),
        locale: s("locale").to_string(),
        ..ProfileInput::default()
    });
    if let Some(v @ JsValue::Bool(_)) = profile.get("ephemeral") {
        out.set("ephemeral", v.clone());
    }
    for k in [
        "device_id",
        "account_key",
        "machine_id",
        "guest_machine_id",
        "cwd_seed",
        "tool_id_seed",
        "session_id_seed",
    ] {
        if let Some(JsValue::String(v)) = profile.get(k) {
            if !js_trim(v).is_empty() {
                out.set(k, js_trim(v));
            }
        }
    }
    out
}

pub fn to_public_slot_machine_profile(profile: &JsObject) -> JsObject {
    let non_linux = profile.get("os_family").and_then(JsValue::as_str) != Some("linux");
    let mut out = JsObject::new();
    for (k, v) in profile.iter() {
        if SECRET_SEED_KEYS.contains(&k) {
            continue;
        }
        if non_linux && k.starts_with("linux_") {
            continue;
        }
        if k == "git_persona" {
            if let JsValue::Object(g) = v {
                let mut pg = JsObject::new();
                for (gk, gv) in g.iter() {
                    if gk != "feistel_seed" {
                        pg.set(gk, gv.clone());
                    }
                }
                out.set("git_persona", pg);
                continue;
            }
        }
        out.set(k, v.clone());
    }
    out
}

pub fn build_telemetry_identity_from_profile(profile: &JsObject) -> JsObject {
    let s = |k: &str| {
        profile
            .get(k)
            .filter(|v| v.truthy())
            .map(|v| v.to_js_string())
    };
    let os_family = normalize_os_family(&s("os_family").unwrap_or_default());
    let os_family = if os_family.is_empty() {
        "linux"
    } else {
        os_family
    };
    let (default_plat, default_raw, default_deploy, default_arch, default_shell, default_term) =
        match os_family {
            "darwin" => (
                "macos",
                "darwin",
                "unknown-darwin",
                "arm64",
                "zsh",
                "Apple_Terminal",
            ),
            "win32" => (
                "windows",
                "win32",
                "unknown-win32",
                "x64",
                "powershell",
                "WindowsTerminal",
            ),
            _ => (
                "linux",
                "linux",
                "unknown-linux",
                "x64",
                "bash",
                "xterm-256color",
            ),
        };
    let mut o = JsObject::new();
    let device = s("device_id").unwrap_or_default();
    o.set("device_id", device.clone());
    o.set("user_id", device);
    o.set(
        "platform",
        s("platform").unwrap_or_else(|| default_plat.into()),
    );
    o.set(
        "platform_raw",
        s("platform_raw").unwrap_or_else(|| default_raw.into()),
    );
    o.set(
        "deployment_environment",
        s("deployment_environment").unwrap_or_else(|| default_deploy.into()),
    );
    o.set("arch", s("arch").unwrap_or_else(|| default_arch.into()));
    o.set(
        "node_version",
        s("node_version").unwrap_or_else(|| "v26.12.1".into()),
    );
    o.set("is_running_with_bun", true);
    o.set("shell", s("shell").unwrap_or_else(|| default_shell.into()));
    o.set(
        "terminal",
        s("terminal").unwrap_or_else(|| default_term.into()),
    );
    o.set(
        "package_managers",
        sanitize_official_package_managers(&s("package_managers").unwrap_or_default()),
    );
    o.set(
        "runtimes",
        sanitize_official_runtimes(&s("runtimes").unwrap_or_default()),
    );
    if let Some(v) = s("kernel_release") {
        o.set("kernel_release", v);
    }
    if let Some(v) = s("kernel_version") {
        o.set("kernel_version", v);
    }
    if let Some(v) = s("hostname") {
        o.set("hostname", v);
    }
    if let Some(v) = s("boot_id") {
        o.set("boot_id", v);
    }
    if os_family == "win32" {
        if let Some(v) = s("windows_current_build") {
            o.set("windows_current_build", v);
        }
    }
    if os_family == "linux" {
        if let Some(v) = s("linux_distro_id") {
            o.set("linux_distro_id", v);
        }
        if let Some(v) = s("linux_distro_version") {
            o.set("linux_distro_version", v);
        }
        if let Some(v) = s("linux_kernel").or_else(|| s("kernel_release")) {
            o.set("linux_kernel", v);
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_os_profiles_align_os_home_arch_and_official_probe_domain() {
        let env = SlotEnv::empty();
        assert!(three_os_opt_in(&JsValue::Null, &env));

        let linux = derive_slot_machine_profile(&ProfileInput {
            account_uuid: "acct-linux".into(),
            pepper: "test-pepper".into(),
            os_family: "linux".into(),
            ..Default::default()
        });
        assert_eq!(linux.get("os_family"), Some(&JsValue::from("linux")));
        assert_eq!(linux.get("stainless_os"), Some(&JsValue::from("Linux")));
        assert_eq!(linux.get("package_managers"), Some(&JsValue::from("npm")));
        assert_eq!(linux.get("runtimes"), Some(&JsValue::from("node")));
        assert!(
            linux
                .get("machine_home")
                .and_then(JsValue::as_str)
                .is_some_and(|h| h.starts_with("/home/"))
        );

        for req_arch in ["arm64", "x64"] {
            let mac = derive_slot_machine_profile(&ProfileInput {
                account_uuid: format!("acct-mac-{req_arch}"),
                pepper: "test-pepper".into(),
                os_family: "darwin".into(),
                arch: req_arch.into(),
                ..Default::default()
            });
            assert_eq!(mac.get("os_family"), Some(&JsValue::from("darwin")));
            assert_eq!(mac.get("platform"), Some(&JsValue::from("macos")));
            assert_eq!(mac.get("stainless_os"), Some(&JsValue::from("MacOS")));
            assert_eq!(mac.get("arch"), Some(&JsValue::from(req_arch)));
            assert_eq!(mac.get("package_managers"), Some(&JsValue::from("npm")));
            assert_eq!(mac.get("runtimes"), Some(&JsValue::from("node")));
            assert!(mac.get("linux_distro_id").is_none());
            assert!(
                mac.get("machine_home")
                    .and_then(JsValue::as_str)
                    .is_some_and(|h| h.starts_with("/Users/"))
            );
            let tel = build_telemetry_identity_from_profile(&mac);
            assert_eq!(tel.get("platform_raw"), Some(&JsValue::from("darwin")));
            assert_eq!(tel.get("arch"), Some(&JsValue::from(req_arch)));
            assert!(tel.get("linux_kernel").is_none());
        }

        let win = derive_slot_machine_profile(&ProfileInput {
            account_uuid: "acct-win".into(),
            pepper: "test-pepper".into(),
            os_family: "win32".into(),
            ..Default::default()
        });
        assert_eq!(win.get("os_family"), Some(&JsValue::from("win32")));
        assert_eq!(win.get("stainless_os"), Some(&JsValue::from("Windows")));
        assert_eq!(win.get("path_sep"), Some(&JsValue::from("\\")));
        assert_eq!(
            win.get("windows_current_build"),
            Some(&JsValue::from("22631"))
        );
        assert!(
            win.get("machine_home")
                .and_then(JsValue::as_str)
                .is_some_and(|h| h.starts_with("C:\\Users\\"))
        );
        let win_tel = build_telemetry_identity_from_profile(&win);
        assert_eq!(win_tel.get("platform_raw"), Some(&JsValue::from("win32")));
        assert!(win_tel.get("linux_kernel").is_none());

        let mut merged = linux.clone();
        let mut ssot = JsObject::new();
        ssot.set("os_family", "darwin");
        ssot.set("platform", "macos");
        ssot.set("platform_raw", "darwin");
        ssot.set("stainless_os", "MacOS");
        ssot.set("arch", "x64");
        ssot.set("stainless_arch", "x64");
        ssot.set("username", "kenji");
        ssot.set("machine_home", "/Users/kenji");
        ssot.set("package_managers", "homebrew,npm");
        ssot.set("runtimes", "node,python3");
        merge_computer_ssot_into_profile(&mut merged, &ssot);
        assert_eq!(merged.get("device_id"), linux.get("device_id"));
        assert_eq!(merged.get("os_family"), Some(&JsValue::from("darwin")));
        assert_eq!(merged.get("platform"), Some(&JsValue::from("macos")));
        assert_eq!(merged.get("platform_raw"), Some(&JsValue::from("darwin")));
        assert_eq!(merged.get("path_sep"), Some(&JsValue::from("/")));
        assert_eq!(merged.get("username"), Some(&JsValue::from("kenji")));
        assert_eq!(
            merged.get("claude_config_dir"),
            Some(&JsValue::from("/Users/kenji/.claude"))
        );
        assert_eq!(merged.get("ls_owner"), Some(&JsValue::from("kenji")));
        assert_eq!(merged.get("ls_group"), Some(&JsValue::from("staff")));
        assert_eq!(merged.get("package_managers"), Some(&JsValue::from("npm")));
        assert_eq!(merged.get("runtimes"), Some(&JsValue::from("node")));
        assert!(merged.get("linux_kernel").is_none());

        let mut merged_win = linux.clone();
        let mut ssot_win = JsObject::new();
        ssot_win.set("os_family", "win32");
        ssot_win.set("username", "bob");
        ssot_win.set("machine_home", r"C:\Users\bob");
        merge_computer_ssot_into_profile(&mut merged_win, &ssot_win);
        assert_eq!(merged_win.get("platform"), Some(&JsValue::from("windows")));
        assert_eq!(
            merged_win.get("platform_raw"),
            Some(&JsValue::from("win32"))
        );
        assert_eq!(merged_win.get("path_sep"), Some(&JsValue::from("\\")));
        assert_eq!(
            merged_win.get("claude_config_dir"),
            Some(&JsValue::from(r"C:\Users\bob\.claude"))
        );
        assert_eq!(merged_win.get("ls_owner"), Some(&JsValue::from("bob")));
        assert_eq!(merged_win.get("ls_group"), Some(&JsValue::from("Users")));
    }
}
