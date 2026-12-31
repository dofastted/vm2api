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
    pc_dmi: Vec<JsValue>,
    linux_distros: Vec<JsValue>,
    first_names: Vec<String>,
    last_names: Vec<String>,
    linux_terminals: Vec<String>,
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
            pc_dmi: arr("pc_dmi"),
            linux_distros: arr("linux_distros"),
            first_names: strings(&v, "first_names"),
            last_names: strings(&v, "last_names"),
            linux_terminals: strings(&v, "linux_terminals"),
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
        _ => "",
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

#[derive(Clone, Debug, Default)]
pub struct ProfileInput {
    pub account_uuid: String,
    pub email: String,
    pub reseed_nonce: String,
    pub fallback_seed: String,
    pub pepper: String,
    pub os_family: String,
    pub three_os: bool,
    pub timezone_hint: String,
    pub locale: String,
    pub observed_at: Option<String>,
}

pub fn three_os_opt_in(_input: &JsValue, _env: &SlotEnv) -> bool {
    false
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

    let os_family = "linux";
    let p = persona(&root);
    let hw_buf = hmac_buf(&root, "hardware-select-v1");
    let serial_buf = hmac_buf(&root, "hardware-serial-v1");
    let mac_buf = hmac_buf(&root, "network-mac-v1");
    let uuid_buf = hmac_buf(&root, "smbios-uuid-v1");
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
    let observed_at = input
        .observed_at
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_OBSERVED_AT.into());
    let sv = |v: &JsValue, k: &str| v.get(k).cloned().unwrap_or(JsValue::Null);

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
    let platform = "linux";
    let platform_raw = "linux";
    let deploy = "unknown-linux";
    let os_id = distro
        .get("id")
        .map(|v| v.to_js_string())
        .unwrap_or_default();
    let os_pretty = distro
        .get("os_pretty")
        .map(|v| v.to_js_string())
        .unwrap_or_default();
    let kernel_release = kernel.clone();
    let os_version = format!("Linux {kernel}");
    let lx_id = os_id.clone();
    let lx_ver = distro
        .get("version_id")
        .map(|v| v.to_js_string())
        .unwrap_or_default();
    let lx_kernel = kernel;
    let shell = "bash";
    let terminal = pick(&env_buf, 4, &c.linux_terminals).clone();
    let package_managers = distro
        .get("package_managers")
        .map(|v| v.to_js_string())
        .unwrap_or_default();
    let runtimes = "node,python3";
    let path_sep = "/";
    let machine_home = format!("/home/{}", p.username);
    let ls_group = p.username.clone();
    let hostnames = derive_linux_hostname(
        &p,
        h.get("host_slug").and_then(JsValue::as_str).unwrap_or(""),
        &env_buf,
    );
    let arch = "x64".to_string();
    let st_os = "Linux";
    let st_arch = "x64".to_string();
    let mem = h.get("memory_gb").and_then(JsValue::as_f64).unwrap_or(0.0);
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
    hw.set("shell", shell);
    hw.set("package_managers", package_managers.clone());
    hw.set("runtimes", runtimes);
    let mut dmi = JsObject::new();
    dmi.set("manufacturer", sv(h, "manufacturer"));
    dmi.set("product", sv(h, "product"));
    dmi.set("version", version_or("bios_version"));
    dmi.set("family", sv(h, "family"));
    dmi.set("serial", serial);
    dmi.set("uuid", hardware_uuid.clone());
    hw.set("dmi", dmi);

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
    o.set("linux_distro_id", lx_id);
    o.set("linux_distro_version", lx_ver);
    o.set("linux_kernel", lx_kernel);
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

pub fn coerce_legacy_profile_to_linux(profile: &JsObject, fallback_seed: &str) -> JsObject {
    let s = |k: &str| {
        profile
            .get(k)
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("")
    };
    let clean_linux = s("os_family") == "linux"
        && matches!(s("platform"), "" | "linux")
        && matches!(s("platform_raw"), "" | "linux")
        && matches!(s("stainless_os"), "" | "Linux")
        && !is_non_linux_home_path(s("machine_home"))
        && !is_non_linux_home_path(s("work_root"))
        && !is_non_linux_home_path(s("claude_config_dir"));
    if clean_linux {
        return profile.clone();
    }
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
        pepper: "legacy-linux-coerce".to_string(),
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
    if let Some(JsValue::Object(g)) = profile.get("git_persona") {
        let mut merged = match out.get("git_persona") {
            Some(JsValue::Object(base)) => base.clone(),
            _ => JsObject::new(),
        };
        for gk in ["name", "email", "handle", "feistel_seed"] {
            if let Some(JsValue::String(v)) = g.get(gk) {
                if !js_trim(v).is_empty() {
                    merged.set(gk, js_trim(v));
                }
            }
        }
        out.set("git_persona", merged);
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
    let coerced = coerce_legacy_profile_to_linux(profile, "telemetry");
    let s = |k: &str| {
        coerced
            .get(k)
            .filter(|v| v.truthy())
            .map(|v| v.to_js_string())
    };
    let mut o = JsObject::new();
    let device = s("device_id").unwrap_or_default();
    o.set("device_id", device.clone());
    o.set("user_id", device);
    o.set("platform", "linux");
    o.set("platform_raw", "linux");
    o.set("deployment_environment", "unknown-linux");
    o.set("arch", "x64");
    o.set(
        "node_version",
        s("node_version").unwrap_or_else(|| "v26.12.1".into()),
    );
    o.set("is_running_with_bun", true);
    o.set("shell", s("shell").unwrap_or_else(|| "bash".into()));
    o.set(
        "terminal",
        s("terminal").unwrap_or_else(|| "unknown".into()),
    );
    o.set(
        "package_managers",
        s("package_managers").unwrap_or_default(),
    );
    o.set("runtimes", s("runtimes").unwrap_or_else(|| "node".into()));
    if let Some(v) = s("linux_distro_id") {
        o.set("linux_distro_id", v);
    }
    if let Some(v) = s("linux_distro_version") {
        o.set("linux_distro_version", v);
    }
    if let Some(v) = s("linux_kernel").or_else(|| s("kernel_release")) {
        o.set("linux_kernel", v);
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_os_is_retired_and_always_emits_linux_profiles() {
        let env = SlotEnv::empty().with("KIN_SLOT_MACHINE_3OS", "1");
        let with_cap = JsValue::Object(JsObject::new().with(
            "capabilities",
            JsValue::Array(vec![JsValue::from("slot_machine_profile_v1")]),
        ));
        let explicit_3os = JsValue::Object(
            JsObject::new()
                .with("machine_profile_mode", "3os")
                .with("enable3Os", true)
                .with("enable_3os", true),
        );
        assert!(!three_os_opt_in(&with_cap, &env));
        assert!(!three_os_opt_in(&explicit_3os, &env));

        for req_os in ["", "linux", "darwin", "win32"] {
            let profile = derive_slot_machine_profile(&ProfileInput {
                account_uuid: format!("acct-test-{req_os}"),
                pepper: "test-pepper".into(),
                os_family: req_os.into(),
                three_os: true,
                ..Default::default()
            });
            assert_eq!(profile.get("os_family"), Some(&JsValue::from("linux")));
            assert_eq!(profile.get("platform"), Some(&JsValue::from("linux")));
            assert_eq!(profile.get("stainless_os"), Some(&JsValue::from("Linux")));
            assert_eq!(profile.get("arch"), Some(&JsValue::from("x64")));
            let home = profile
                .get("machine_home")
                .and_then(JsValue::as_str)
                .unwrap_or("");
            assert!(home.starts_with("/home/"), "unexpected home: {home}");
        }

        let mut legacy = JsObject::new();
        legacy.set("schema", SLOT_MACHINE_PROFILE_SCHEMA);
        legacy.set("os_family", "darwin");
        legacy.set("platform", "macos");
        legacy.set("stainless_os", "MacOS");
        legacy.set("machine_home", "/Users/alice");
        legacy.set("work_root", "/Users/alice/work");
        legacy.set("device_id", "a".repeat(64));
        legacy.set("account_key", "b".repeat(64));
        legacy.set("reseed_nonce", "n7");
        legacy.set("timezone", "America/Chicago");
        legacy.set("locale", "ja_JP.UTF-8");
        let coerced = coerce_legacy_profile_to_linux(&legacy, "vm-66");
        assert_eq!(coerced.get("os_family"), Some(&JsValue::from("linux")));
        assert_eq!(coerced.get("stainless_os"), Some(&JsValue::from("Linux")));
        assert_eq!(
            coerced.get("device_id"),
            Some(&JsValue::from("a".repeat(64)))
        );
        assert_eq!(
            coerced.get("account_key"),
            Some(&JsValue::from("b".repeat(64)))
        );
        assert_eq!(coerced.get("reseed_nonce"), Some(&JsValue::from("n7")));
        assert_eq!(
            coerced.get("timezone"),
            Some(&JsValue::from("America/Chicago"))
        );
        assert_eq!(coerced.get("locale"), Some(&JsValue::from("ja_JP.UTF-8")));
        assert!(
            coerced
                .get("machine_home")
                .and_then(JsValue::as_str)
                .is_some_and(|h| h.starts_with("/home/"))
        );
    }
}
