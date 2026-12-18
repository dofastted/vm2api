//! The native (newly drawn) Gemini & Codex computer identity —
//! identity/unified-identity.mjs `resolveGeoProfile` (:395), `buildComputerSeed`
//! (:410), `deriveDeviceIdentifiers` (:434), `createUnifiedComputerIdentity`
//! (:658), `deriveCodexIdentityFromComputerProfile` (:815),
//! `syncUnifiedIdentityNetwork` (:876), and identity/slot-computer.mjs
//! `computerWritesIdentity` (:166).
//!
//! `createUnifiedComputerIdentity` drives `kin-computer` (through
//! [`ensure_computer_dir`]) for a Windows (Gemini) or Linux x86_64 (Codex)
//! computer seeded by `<envId>:<initial ip>:v<rev>`, derives the device /
//! telemetry identifiers from the `identity.json` it wrote, and persists
//! `computer-profile.json`. `syncUnifiedIdentityNetwork` only moves the egress
//! IP / geo / timezone of an existing profile (hardware ids and
//! `installation_id` stay); it reads the proxy's facts it is given and never
//! binds or changes a proxy.

use hmac::{Hmac, Mac as _};
use sha2::{Digest as _, Sha256};

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::jscompat_local::path as jspath;
use crate::machine_profile::valid_timezone;
use crate::machine_spec::MachineRandom;

use super::computer::{
    ComputerDirOpts, ComputerEnv, ComputerError, ComputerTool, KinComputer, ensure_computer_dir,
    is_rfc4122_uuid, read_computer_identity_json,
};
use super::unified::{
    CODEX_DEFAULT_PLATFORM, CODEX_MACHINE_ARCH, CODEX_SUPPORTED_OS_IDS, COMPUTER_PROFILE_FILENAME,
    DEFAULT_UNIFIED_PLATFORM, UNIFIED_IDENTITY_SCHEMA_VERSION, clean_str, clean_text,
    collect_computer_system_files, normalize_account_meta, normalize_bcp47_locale,
    normalize_geo_candidate, normalize_ip, normalize_iso3166, normalize_provider,
    normalize_telemetry_mode, pick_fallback_geo, plain, read_computer_profile, str_nullish,
    str_or_empty, sync_computer_system_timezone, to_posix_locale,
};
use super::workstation::is_machine_id;

/// `computerWritesIdentity(bin)`: whether this `kin-computer` writes the
/// `identity.json` the unified identity needs (its `create --help` lists
/// `--tz`). Unknown support (help unreadable) keeps upstream behaviour (true).
pub fn computer_writes_identity(tool: &dyn ComputerTool) -> bool {
    tool.create_flags().is_none_or(|f| f.contains("--tz"))
}

fn plain_error(message: impl Into<String>) -> ComputerError {
    ComputerError {
        code: None,
        message: message.into(),
    }
}

/// `typeof v === 'object' && v !== null` (arrays included).
fn js_object_like(v: Option<&JsValue>) -> bool {
    matches!(v, Some(JsValue::Object(_) | JsValue::Array(_)))
}

/// `String(a || b || … || '')`.
fn first_truthy_string(chain: &[Option<&JsValue>]) -> String {
    chain
        .iter()
        .flatten()
        .find(|v| v.truthy())
        .map(|v| v.to_js_string())
        .unwrap_or_default()
}

const CODEX_FALLBACK_LINUX_PROFILES: [(&str, &str, &str); 6] = [
    ("ubuntu", "24.04", "xterm-256color"),
    ("ubuntu", "22.04", "xterm-256color"),
    ("debian", "12", "xterm-256color"),
    ("fedora", "41", "xterm-256color"),
    ("ubuntu", "24.04", "tmux-256color"),
    ("debian", "12", "tmux-256color"),
];

fn codex_distro_defaults(id: &str) -> (&'static str, &'static str) {
    match id {
        "ubuntu" => ("Ubuntu", "24.04"),
        "fedora" => ("Fedora Linux", "41"),
        _ => ("Debian GNU/Linux", "12"),
    }
}

fn strip_quotes(v: Option<&JsValue>) -> String {
    let s = js_trim(&str_nullish(v)).to_string();
    let trimmed = s.trim_matches(|c| c == '"' || c == '\'');
    js_trim(trimmed).to_string()
}

fn is_codex_semver(s: &str) -> bool {
    let mut count = 0usize;
    for part in s.split('.') {
        count += 1;
        if count > 3
            || part.is_empty()
            || part.len() > 10
            || !part.bytes().all(|b| b.is_ascii_digit())
        {
            return false;
        }
    }
    count >= 1
}

fn normalize_codex_semver(v: Option<&JsValue>) -> Option<String> {
    let cleaned = strip_quotes(v);
    (!cleaned.is_empty() && is_codex_semver(&cleaned)).then_some(cleaned)
}

fn extract_numeric_version_from_text(v: Option<&JsValue>) -> Option<String> {
    let text = strip_quotes(v);
    if text.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let prev_word = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if !prev_word && bytes[i].is_ascii_digit() {
            let start = i;
            let mut segs = 0usize;
            let mut ok = true;
            loop {
                let d0 = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let dlen = i - d0;
                segs += 1;
                if dlen == 0 || dlen > 4 || segs > 3 {
                    ok = false;
                    break;
                }
                if i < bytes.len()
                    && bytes[i] == b'.'
                    && i + 1 < bytes.len()
                    && bytes[i + 1].is_ascii_digit()
                {
                    i += 1;
                    continue;
                }
                break;
            }
            let next_word =
                i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_');
            if ok && !next_word {
                let cand = &text[start..i];
                if is_codex_semver(cand) {
                    return Some(cand.to_owned());
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

fn sanitize_codex_term(v: Option<&JsValue>) -> Option<String> {
    let cleaned = strip_quotes(v);
    if cleaned.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(cleaned.len().min(64));
    for ch in cleaned.chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '/' | '-') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    (!out.is_empty()).then_some(out)
}

fn pick_codex_fallback_profile(seed: &str) -> (&'static str, &'static str, &'static str) {
    let key = js_trim(seed);
    let key = if key.is_empty() { "default" } else { key };
    let digest = Sha256::digest(key.as_bytes());
    CODEX_FALLBACK_LINUX_PROFILES[(digest[0] as usize) % CODEX_FALLBACK_LINUX_PROFILES.len()]
}

fn has_ascii_word(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.len() > hb.len() {
        return false;
    }
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    for i in 0..=hb.len() - nb.len() {
        if &hb[i..i + nb.len()] == nb {
            let before_ok = i == 0 || !is_word(hb[i - 1]);
            let after_ok = i + nb.len() == hb.len() || !is_word(hb[i + nb.len()]);
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

fn infer_codex_distro_id(
    raw_id: Option<&JsValue>,
    candidates: &[Option<&JsValue>],
) -> Option<&'static str> {
    let id = strip_quotes(raw_id).to_lowercase();
    for known in CODEX_SUPPORTED_OS_IDS {
        if id == known {
            return Some(known);
        }
    }
    for cand in candidates {
        let text = strip_quotes(*cand).to_lowercase();
        if text.is_empty() {
            continue;
        }
        if has_ascii_word(&text, "ubuntu") {
            return Some("ubuntu");
        }
        if has_ascii_word(&text, "debian") {
            return Some("debian");
        }
        if has_ascii_word(&text, "fedora") {
            return Some("fedora");
        }
    }
    None
}

struct NormalizedCodexLinux {
    os_id: &'static str,
    os_name: String,
    os_version: String,
    term: String,
}

fn normalize_codex_linux_release(
    os_release: Option<&JsValue>,
    os_id: Option<&JsValue>,
    os_name: Option<&JsValue>,
    os_version: Option<&JsValue>,
    term: Option<&JsValue>,
    seed: &str,
) -> NormalizedCodexLinux {
    let rel = plain(os_release);
    let rg = |k: &str| rel.and_then(|o| o.get(k));
    let fallback = pick_codex_fallback_profile(seed);
    let raw_id = rg("id").or(os_id);
    let matched = infer_codex_distro_id(raw_id, &[rg("name"), rg("pretty_name"), os_name]);
    let (id, version_id, resolved_name) = if let Some(mid) = matched {
        let (def_name, def_ver) = codex_distro_defaults(mid);
        let ver = normalize_codex_semver(rg("version_id"))
            .or_else(|| normalize_codex_semver(os_version))
            .or_else(|| extract_numeric_version_from_text(rg("pretty_name")))
            .or_else(|| extract_numeric_version_from_text(os_name))
            .unwrap_or_else(|| def_ver.to_owned());
        let cand_name = clean_str(rg("name").filter(|v| v.truthy()).or(os_name));
        let name = match cand_name {
            Some(c)
                if !c.to_lowercase().contains("windows")
                    && !c.to_lowercase().contains("macos")
                    && !c.to_lowercase().contains("darwin") =>
            {
                c
            }
            _ => def_name.to_owned(),
        };
        (mid, ver, name)
    } else {
        let (def_name, _) = codex_distro_defaults(fallback.0);
        (fallback.0, fallback.1.to_owned(), def_name.to_owned())
    };
    let resolved_term = sanitize_codex_term(term).unwrap_or_else(|| fallback.2.to_owned());
    NormalizedCodexLinux {
        os_id: id,
        os_name: resolved_name,
        os_version: version_id,
        term: resolved_term,
    }
}

/// Pure derivation of Rust `kin-codex-kernel` identity fields from a unified `computer-profile.json`
/// (`deriveCodexIdentityFromComputerProfile`, unified-identity.mjs:815).
pub fn derive_codex_identity_from_computer_profile(
    computer_profile: Option<&JsValue>,
    fallback_opts: Option<&JsValue>,
) -> JsObject {
    let profile = plain(computer_profile);
    let fallback = plain(fallback_opts);
    let dev = profile.and_then(|p| plain(p.get("device")));
    let dg = |k: &str| dev.and_then(|d| d.get(k));
    let fg = |k: &str| fallback.and_then(|f| f.get(k));

    let profile_install = clean_str(dg("installation_id"));
    let fallback_install = clean_str(
        fg("installationId")
            .or_else(|| fg("installation_id"))
            .or_else(|| fg("deviceId"))
            .or_else(|| fg("device_id")),
    );
    let device_id = if profile_install
        .as_deref()
        .is_some_and(|s| is_uuid_v4(Some(&JsValue::from(s))))
    {
        profile_install.map(|s| s.to_lowercase())
    } else if fallback_install
        .as_deref()
        .is_some_and(|s| is_uuid_v4(Some(&JsValue::from(s))))
    {
        fallback_install.map(|s| s.to_lowercase())
    } else if profile_install.as_deref().is_some_and(is_rfc4122_uuid) {
        profile_install.map(|s| s.to_lowercase())
    } else if fallback_install.as_deref().is_some_and(is_rfc4122_uuid) {
        fallback_install.map(|s| s.to_lowercase())
    } else {
        None
    };

    let seed = device_id
        .clone()
        .or_else(|| clean_str(profile.and_then(|p| p.get("seed_id"))))
        .or_else(|| clean_str(profile.and_then(|p| p.get("env_id"))))
        .or_else(|| clean_str(fg("seedId").or_else(|| fg("envId")).or_else(|| fg("vmId"))))
        .unwrap_or_else(|| "default".to_owned());

    let norm = normalize_codex_linux_release(
        dg("os_release")
            .or_else(|| fg("osRelease"))
            .or_else(|| fg("os_release")),
        dg("os_id").or_else(|| fg("osId")).or_else(|| fg("os_id")),
        dg("os_name")
            .or_else(|| fg("osName"))
            .or_else(|| fg("os_name")),
        dg("os_version")
            .or_else(|| fg("osVersion"))
            .or_else(|| fg("os_version")),
        dg("term").or_else(|| fg("term")),
        &seed,
    );

    let mut os_rel = JsObject::new();
    os_rel.set("id", norm.os_id);
    os_rel.set("version_id", norm.os_version.as_str());

    let mut client_env = JsObject::new();
    client_env.set("os_release", os_rel);
    client_env.set("machine", CODEX_MACHINE_ARCH);
    client_env.set("term", norm.term.as_str());

    let mut tel_rt = JsObject::new();
    tel_rt.set("runtime_os", "linux");
    tel_rt.set("runtime_os_version", norm.os_version.as_str());
    tel_rt.set("runtime_arch", CODEX_MACHINE_ARCH);

    let mut out = JsObject::new();
    out.set(
        "deviceId",
        device_id.map(JsValue::from).unwrap_or(JsValue::Null),
    );
    out.set("clientEnvironment", client_env);
    out.set("telemetryRuntime", tel_rt);
    out
}

/// `UUID_V4_RE.test(String(v ?? '').trim())`.
fn is_uuid_v4(v: Option<&JsValue>) -> bool {
    let s = js_trim(&str_nullish(v)).to_lowercase();
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            14 => *c == b'4',
            19 => matches!(c, b'8' | b'9' | b'a' | b'b'),
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(c),
        })
}

/// `resolvePreservedInstallationId(value)`.
fn resolve_preserved_installation_id(v: Option<&JsValue>) -> Result<Option<String>, ComputerError> {
    let Some(v) = v.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let raw = v.to_js_string();
    let trimmed = js_trim(&raw).to_string();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !is_uuid_v4(Some(&JsValue::from(trimmed.as_str()))) {
        return Err(plain_error(format!(
            "preserveInstallationId must be a valid UUIDv4: {raw}"
        )));
    }
    Ok(Some(trimmed.to_lowercase()))
}

/// `Number(v)` → integer ≥ 1, else 1 (`fingerprintRev`).
fn fingerprint_rev(v: Option<&JsValue>) -> f64 {
    let n = match v {
        None => 1.0, // default parameter
        Some(v) => crate::engine::js_number(Some(v)),
    };
    if n.is_finite() && n.fract() == 0.0 && n >= 1.0 {
        n
    } else {
        1.0
    }
}

fn rev_text(rev: f64) -> String {
    jsjson::stringify(&JsValue::Number(rev))
}

/// `resolveGeoProfile({ proxyGeo, explicitGeo, fallbackSeed })`: explicit, then
/// the proxy's measured geo, then the NY / LA / OR fallback.
pub fn resolve_geo_profile(
    proxy_geo: Option<&JsValue>,
    explicit_geo: Option<&JsValue>,
    fallback_seed: Option<&JsValue>,
    r: &dyn MachineRandom,
) -> JsObject {
    normalize_geo_candidate(explicit_geo, "explicit")
        .or_else(|| normalize_geo_candidate(proxy_geo, "proxy_geo"))
        .unwrap_or_else(|| pick_fallback_geo(fallback_seed, r))
}

/// `buildComputerSeed(envId, initialIp, fingerprintRev)` → `<envId>:<ip|noip>:v<rev>`.
pub fn build_computer_seed(
    env_id: &str,
    initial_ip: Option<&JsValue>,
    rev: Option<&JsValue>,
) -> Result<String, ComputerError> {
    let env = js_trim(env_id);
    if env.is_empty() {
        return Err(plain_error("envId required"));
    }
    let ip = normalize_ip(initial_ip)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "noip".into());
    Ok(format!("{env}:{ip}:v{}", rev_text(fingerprint_rev(rev))))
}

fn format_uuid36(hex32: &str) -> String {
    format!(
        "{}-{}-{}-{}-{}",
        &hex32[0..8],
        &hex32[8..12],
        &hex32[12..16],
        &hex32[16..20],
        &hex32[20..32]
    )
}

fn format_deterministic_uuid_v4(bytes: &[u8]) -> String {
    let mut b = [0u8; 16];
    b.copy_from_slice(&bytes[..16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format_uuid36(&hex::encode(b))
}

fn hmac_sha256(key: &str, data: &str) -> Vec<u8> {
    let mut m = <Hmac<Sha256>>::new_from_slice(key.as_bytes()).expect("hmac accepts any key");
    m.update(data.as_bytes());
    m.finalize().into_bytes().to_vec()
}

fn is_mac_address(s: &str) -> bool {
    // MAC_RE = /^([0-9a-f]{2}:){5}[0-9a-f]{2}$/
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

/// `deriveDeviceIdentifiers({...})` options (Gemini and Codex).
#[derive(Clone, Debug, Default)]
pub struct DeviceIdArgs<'a> {
    pub seed_id: &'a str,
    pub identity_json: Option<&'a JsValue>,
    pub fallback_mac: &'a str,
    /// `provider` (`"codex"` / `"openai"` vs `"gemini"`).
    pub provider: Option<&'a JsValue>,
    /// `platform` (`null` → windows for Gemini, linux for Codex).
    pub platform: Option<&'a JsValue>,
    pub preserve_installation_id: Option<&'a JsValue>,
    pub term: Option<&'a JsValue>,
}

/// `deriveDeviceIdentifiers({...})`: hardware / device / installation ids derived
/// from a `kin-computer` `identity.json` (HMAC-SHA256 / SHA-256, no randomness).
pub fn derive_device_identifiers(a: &DeviceIdArgs<'_>) -> Result<JsObject, ComputerError> {
    let seed = js_trim(a.seed_id).to_string();
    if seed.is_empty() {
        return Err(plain_error(
            "seedId required for device identifier derivation",
        ));
    }
    let Some(JsValue::Object(ij)) = a.identity_json else {
        return Err(plain_error("identityJson object required"));
    };
    let preserved = resolve_preserved_installation_id(a.preserve_installation_id)?;
    let hw_v = ij
        .get("hardware")
        .filter(|v| v.truthy() && js_object_like(Some(v)));
    let hw = |k: &str| hw_v.and_then(|h| h.get(k));
    let hardware_uuid =
        js_trim(&first_truthy_string(&[ij.get("uuid"), hw("hardware_uuid")])).to_lowercase();
    if !is_rfc4122_uuid(&hardware_uuid) {
        return Err(plain_error(
            "invalid or missing hardware_uuid in identity.json",
        ));
    }
    let fallback_mac = JsValue::from(a.fallback_mac);
    let mac_address = js_trim(&first_truthy_string(&[
        hw("en0_mac"),
        ij.get("mac"),
        Some(&fallback_mac),
    ]))
    .to_lowercase();
    if !is_mac_address(&mac_address) {
        return Err(plain_error(
            "invalid or missing mac_address in identity.json",
        ));
    }
    let machine_id = js_trim(&first_truthy_string(&[ij.get("machine_id")])).to_lowercase();
    if !is_machine_id(&machine_id) {
        return Err(plain_error(
            "invalid or missing machine_id in identity.json",
        ));
    }
    let hostname = js_trim(&first_truthy_string(&[ij.get("hostname")])).to_string();
    if hostname.is_empty() {
        return Err(plain_error("missing hostname in identity.json"));
    }
    let trimmed = |chain: &[Option<&JsValue>]| js_trim(&first_truthy_string(chain)).to_string();
    let sys_serial = trimmed(&[hw("serial_number_12")]);
    let board_serial = trimmed(&[hw("mlb_serial_17")]);
    let source_profile = trimmed(&[ij.get("source_profile")]);

    let hw_hmac = hex::encode(hmac_sha256(
        "kin-hw-id-v1",
        &format!("{hardware_uuid}|{sys_serial}|{board_serial}|{mac_address}"),
    ));
    let hardware_identifier = format_uuid36(&hw_hmac[..32]);
    let device_fingerprint = hex::encode(Sha256::digest(
        format!(
            "kin-dev-fp-v1|{}",
            [
                hardware_uuid.as_str(),
                machine_id.as_str(),
                mac_address.as_str(),
                sys_serial.as_str(),
                board_serial.as_str(),
                source_profile.as_str(),
            ]
            .join("|")
        )
        .as_bytes(),
    ));
    let installation_id = match preserved {
        Some(p) => p,
        None => format_deterministic_uuid_v4(&hmac_sha256(
            "kin-install-id-v1",
            &format!("{seed}|{hardware_uuid}"),
        )),
    };
    let os_v = ij
        .get("os_release")
        .filter(|v| v.truthy() && js_object_like(Some(v)));
    let os = |k: &str| os_v.and_then(|o| o.get(k));

    let mut o = JsObject::new();
    o.set("hardware_uuid", hardware_uuid.as_str());
    o.set("mac_address", mac_address.as_str());
    o.set("machine_id", machine_id.as_str());
    o.set("hostname", hostname.as_str());
    o.set("hardware_identifier", hardware_identifier);
    o.set("device_fingerprint", device_fingerprint);
    o.set("installation_id", installation_id.as_str());
    o.set("source_profile", source_profile);
    o.set("sys_vendor", trimmed(&[hw("sys_vendor")]));
    o.set(
        "product_name",
        trimmed(&[hw("model_identifier"), hw("marketing_name")]),
    );
    o.set(
        "cpu_brand",
        trimmed(&[hw("cpu_brand"), ij.get("cpu_model_id")]),
    );
    let is_codex = normalize_provider(a.provider) == "codex";
    if is_codex {
        let codex_linux =
            normalize_codex_linux_release(os_v, None, None, None, a.term, &installation_id);
        let kernel_profile = ij
            .get("kernel_profile")
            .filter(|v| v.truthy() && js_object_like(Some(v)));
        let os_build = clean_str(os("version_codename"))
            .or_else(|| clean_str(kernel_profile.and_then(|kp| kp.get("release"))))
            .unwrap_or_default();
        let mut os_rel = JsObject::new();
        os_rel.set("id", codex_linux.os_id);
        os_rel.set("version_id", codex_linux.os_version.as_str());
        o.set("os_id", codex_linux.os_id);
        o.set("os_name", codex_linux.os_name.as_str());
        o.set("os_version", codex_linux.os_version.as_str());
        o.set("os_build", os_build.as_str());
        o.set("os_release", os_rel);
        o.set("machine", CODEX_MACHINE_ARCH);
        o.set("term", codex_linux.term.as_str());
        return Ok(o);
    }
    let platform = js_trim(&first_truthy_string(&[
        a.platform,
        Some(&JsValue::from(DEFAULT_UNIFIED_PLATFORM)),
    ]))
    .to_lowercase();
    let linux = platform == "linux";
    let pick = |k: &str, linux_d: &str, win_d: &str| {
        let d = JsValue::from(if linux { linux_d } else { win_d });
        js_trim(&first_truthy_string(&[os(k), Some(&d)])).to_string()
    };
    o.set("clearcut_device_id", installation_id.as_str());
    o.set(
        "os_name",
        pick("name", "Debian GNU/Linux", "Microsoft Windows 11 Pro"),
    );
    o.set("os_version", pick("version_id", "12", "23H2"));
    o.set("os_build", pick("version_codename", "bookworm", "22631"));
    Ok(o)
}

/// `createUnifiedComputerIdentity({...})` options (the JS option names in
/// [`CreateIdentityArgs::from_js`]). `out_dir` is resolved by the caller
/// (`computerDirFor(envId)`); `runtime` is Node's default `docker`.
#[derive(Clone, Debug, Default)]
pub struct CreateIdentityArgs {
    pub env_id: String,
    pub out_dir: String,
    pub provider: Option<JsValue>,
    pub preserve_installation_id: Option<JsValue>,
    pub bound_ip: Option<JsValue>,
    pub request_ip: Option<JsValue>,
    pub proxy_geo: Option<JsValue>,
    pub explicit_geo: Option<JsValue>,
    pub fingerprint_rev: Option<JsValue>,
    pub telemetry_enabled: Option<JsValue>,
    pub telemetry_mode: Option<JsValue>,
    pub account: Option<JsValue>,
    pub platform: Option<JsValue>,
    pub runtime: Option<JsValue>,
    pub fallback_seed: Option<JsValue>,
    pub force: Option<JsValue>,
    pub term: Option<JsValue>,
    /// `zoneinfoRoot` (`None` = `/usr/share/zoneinfo`).
    pub zoneinfo_root: Option<String>,
}

impl CreateIdentityArgs {
    /// From the Node option object (`boundIp`, `requestIp`, `proxyGeo`,
    /// `explicitGeo`, `fingerprintRev`, `telemetryEnabled`, `telemetryMode`,
    /// `account`, `platform`, `runtime`, `fallbackSeed`, `force`, `provider`,
    /// `preserveInstallationId`, `zoneinfoRoot`).
    pub fn from_js(out_dir: &str, env_id: &str, o: &JsValue) -> Self {
        let g = |k: &str| o.get(k).cloned();
        Self {
            env_id: env_id.into(),
            out_dir: out_dir.into(),
            provider: g("provider"),
            preserve_installation_id: g("preserveInstallationId"),
            bound_ip: g("boundIp"),
            request_ip: g("requestIp"),
            proxy_geo: g("proxyGeo"),
            explicit_geo: g("explicitGeo"),
            fingerprint_rev: g("fingerprintRev"),
            telemetry_enabled: g("telemetryEnabled"),
            telemetry_mode: g("telemetryMode"),
            account: g("account"),
            platform: g("platform"),
            runtime: g("runtime"),
            fallback_seed: g("fallbackSeed"),
            force: g("force"),
            term: g("term"),
            zoneinfo_root: o
                .get("zoneinfoRoot")
                .and_then(JsValue::as_str)
                .map(str::to_string),
        }
    }
}

fn ip_value(ip: Option<String>) -> JsValue {
    ip.map(JsValue::from).unwrap_or(JsValue::Null)
}

/// `normalizeIp(a) || normalizeIp(b) || …` (`None` when all are blank).
fn first_ip(chain: &[Option<&JsValue>]) -> Option<String> {
    chain
        .iter()
        .find_map(|v| normalize_ip(*v).filter(|s| !s.is_empty()))
}

/// `proxyGeo?.ip`.
fn geo_ip(v: Option<&JsValue>) -> Option<&JsValue> {
    v.filter(|v| !v.is_null()).and_then(|g| g.get("ip"))
}

/// `atomicWriteJson(path, "<pretty>\n", { mode: 0o644 })`.
fn write_profile(path: &str, profile: &JsObject) -> Result<(), ComputerError> {
    let text = format!(
        "{}\n",
        jsjson::stringify_pretty(&JsValue::Object(profile.clone()))
    );
    crate::vm_file::write_atomic_text(path, &text, Some(0o644))
        .map_err(|e| plain_error(e.to_string()))
}

/// `createUnifiedComputerIdentity({...})` (Gemini) → `{ profile, computerDir,
/// profilePath, systemFiles, created }`. `now_iso` = `new Date().toISOString()`.
/// Draws: `crypto.randomInt(0, 3)` only for the geo fallback without a seed
/// (and the KVM UUID repair of [`ensure_computer_dir`], not used here).
pub fn create_unified_computer_identity(
    a: &CreateIdentityArgs,
    ce: &ComputerEnv<'_>,
    now_iso: &str,
) -> Result<JsObject, ComputerError> {
    let env_id = js_trim(&a.env_id).to_string();
    if env_id.is_empty() {
        return Err(plain_error("envId required"));
    }
    let out_dir = js_trim(&a.out_dir).to_string();
    if out_dir.is_empty() {
        return Err(plain_error("outDir or projectRoot required"));
    }
    let provider = normalize_provider(a.provider.as_ref());
    let is_codex = provider == "codex";
    let preserved = resolve_preserved_installation_id(a.preserve_installation_id.as_ref())?;
    let telemetry = match &a.telemetry_enabled {
        Some(JsValue::Bool(b)) => *b,
        _ => !is_codex,
    };
    let default_platform = if is_codex {
        CODEX_DEFAULT_PLATFORM
    } else {
        DEFAULT_UNIFIED_PLATFORM
    };
    let platform = js_trim(&first_truthy_string(&[
        a.platform.as_ref(),
        Some(&JsValue::from(default_platform)),
    ]))
    .to_lowercase();
    let rev = fingerprint_rev(a.fingerprint_rev.as_ref());
    let proxy_geo = a.proxy_geo.as_ref();
    let initial_ip = first_ip(&[
        a.bound_ip.as_ref(),
        a.request_ip.as_ref(),
        geo_ip(proxy_geo),
    ]);
    let request_ip =
        first_ip(&[a.request_ip.as_ref(), geo_ip(proxy_geo)]).or_else(|| initial_ip.clone());
    let seed_id = build_computer_seed(
        &env_id,
        initial_ip.clone().map(JsValue::from).as_ref(),
        Some(&JsValue::Number(rev)),
    )?;

    let geo = resolve_geo_profile(
        proxy_geo,
        a.explicit_geo.as_ref(),
        a.fallback_seed.as_ref(),
        ce.random,
    );
    let geo_tz = geo
        .get("timezone")
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    let geo_locale = geo.get("locale").cloned().unwrap_or(JsValue::Null);
    let posix_locale = to_posix_locale(Some(&geo_locale));

    let prev_profile = read_computer_profile(&out_dir);
    let prev_identity = read_computer_identity_json(&out_dir);
    let seed_v = JsValue::from(seed_id.as_str());
    let differs = |v: Option<&JsValue>, want: &JsValue| v.is_some_and(|v| v.truthy() && v != want);
    let prev_provider = prev_profile
        .as_ref()
        .and_then(|p| p.get("provider"))
        .filter(|v| v.truthy())
        .map_or("gemini", |v| normalize_provider(Some(v)));
    let seed_changed = prev_profile
        .as_ref()
        .is_some_and(|p| differs(p.get("seed_id"), &seed_v))
        || prev_identity
            .as_ref()
            .is_some_and(|i| differs(i.get("vm_id"), &seed_v))
        || prev_profile
            .as_ref()
            .is_some_and(|p| differs(p.get("platform"), &JsValue::from(platform.as_str())))
        || (prev_profile.is_some() && prev_provider != provider);
    let force = a.force.as_ref().is_some_and(JsValue::truthy) || seed_changed;

    let (computer, _argv) = ensure_computer_dir(
        &ComputerDirOpts {
            seed_id: seed_id.clone(),
            out_dir: out_dir.clone(),
            runtime: a
                .runtime
                .as_ref()
                .filter(|v| v.truthy())
                .map_or_else(|| "docker".into(), JsValue::to_js_string),
            os: platform.clone(),
            os_family: None,
            tz: geo_tz.clone(),
            locale: posix_locale.clone(),
            theme: String::new(),
            cpu_vendor: None,
            username: String::new(),
            taken_usernames: None,
            telemetry,
            force,
            custom_input: None,
            custom_input_error: None,
        },
        ce,
    )?;

    let zoneinfo = a
        .zoneinfo_root
        .clone()
        .unwrap_or_else(|| super::unified::ZONEINFO_ROOT.to_string());
    sync_computer_system_timezone(&out_dir, &geo_tz, &zoneinfo);

    let Some(identity_json) = read_computer_identity_json(&out_dir) else {
        return Err(plain_error(format!(
            "missing identity.json in computer directory: {out_dir}"
        )));
    };
    let same_seed = prev_profile
        .as_ref()
        .is_some_and(|p| p.get("seed_id") == Some(&seed_v));
    let prev_install = prev_profile
        .as_ref()
        .and_then(|p| p.get("device"))
        .and_then(|d| d.get("installation_id"));
    let effective_preserve = preserved.or_else(|| {
        (!force && same_seed && is_uuid_v4(prev_install))
            .then(|| prev_install.map(|v| v.to_js_string().to_lowercase()))
            .flatten()
    });
    let identity_v = JsValue::Object(identity_json);
    let provider_v = JsValue::from(provider);
    let platform_v = JsValue::from(platform.as_str());
    let preserve_v = effective_preserve.map(JsValue::from);
    let device_ids = derive_device_identifiers(&DeviceIdArgs {
        seed_id: &seed_id,
        identity_json: Some(&identity_v),
        fallback_mac: &computer.mac,
        provider: Some(&provider_v),
        platform: Some(&platform_v),
        preserve_installation_id: preserve_v.as_ref(),
        term: a.term.as_ref(),
    })?;

    let mut profile = JsObject::new();
    profile.set("schema_version", UNIFIED_IDENTITY_SCHEMA_VERSION);
    if is_codex {
        profile.set("provider", "codex");
    }
    profile.set("platform", platform.as_str());
    profile.set("env_id", env_id.as_str());
    profile.set("seed_id", seed_id.as_str());
    profile.set("fingerprint_rev", rev);
    let prev_created = prev_profile
        .as_ref()
        .and_then(|p| p.get("created_at"))
        .filter(|v| v.truthy());
    profile.set(
        "created_at",
        match prev_created {
            Some(c) if !force && same_seed => c.clone(),
            _ => JsValue::from(now_iso),
        },
    );
    profile.set("updated_at", now_iso);
    let mut egress = JsObject::new();
    egress.set("bound_ip", ip_value(initial_ip));
    egress.set("request_ip_address", ip_value(request_ip));
    if !is_codex {
        egress.set("use_client_ip_as_quota_user", true);
        egress.set("block_in_embargoed_countries", false);
    }
    egress.set("geo", geo.clone());
    profile.set("egress", egress);
    let mut device = device_ids;
    device.set("platform", platform.as_str());
    device.set("locale", geo_locale);
    device.set("posix_locale", posix_locale.as_str());
    device.set("timezone", geo_tz.as_str());
    profile.set("device", device);
    let empty = JsObject::new();
    let account = match &a.account {
        Some(JsValue::Object(o)) => o,
        _ => &empty,
    };
    profile.set("account", normalize_account_meta(account, provider));
    let mut tele = JsObject::new();
    tele.set("enabled", telemetry);
    tele.set("mode", normalize_telemetry_mode(a.telemetry_mode.as_ref()));
    if !is_codex {
        tele.set("clearcut_per_device_sampling", true);
    }
    profile.set("telemetry", tele);

    let profile_path = jspath::join(&[&out_dir, COMPUTER_PROFILE_FILENAME]);
    write_profile(&profile_path, &profile)?;
    let system_files = collect_computer_system_files(
        &out_dir,
        Some(&JsValue::from(geo_tz.as_str())),
        Some(&JsValue::from(posix_locale.as_str())),
    );
    let mut out = JsObject::new();
    out.set("profile", profile);
    out.set("computerDir", out_dir.as_str());
    out.set("profilePath", profile_path);
    out.set("systemFiles", system_files);
    out.set("created", computer.created);
    Ok(out)
}

/// `syncUnifiedIdentityNetwork({...})` options.
#[derive(Clone, Debug, Default)]
pub struct SyncNetworkArgs {
    /// `computerDir` (`None` = no directory).
    pub computer_dir: Option<String>,
    pub existing_profile: Option<JsValue>,
    pub request_ip: Option<JsValue>,
    pub proxy_geo: Option<JsValue>,
    pub explicit_geo: Option<JsValue>,
    pub fallback_seed: Option<JsValue>,
    /// `persist` (default true).
    pub persist: bool,
    pub zoneinfo_root: Option<String>,
}

/// `{ ...v }` of an object-typed value (arrays spread their indices).
fn spread(v: Option<&JsValue>) -> JsObject {
    match v {
        Some(JsValue::Object(o)) => o.clone(),
        Some(JsValue::Array(a)) => {
            let mut o = JsObject::new();
            for (i, x) in a.iter().enumerate() {
                o.set(i.to_string(), x.clone());
            }
            o
        }
        _ => JsObject::new(),
    }
}

/// `syncUnifiedIdentityNetwork({...})` → `{ profile, computerDir, profilePath,
/// systemFiles, timezoneSync }`: the new egress IP / geo / timezone / locale on
/// the existing profile; hardware ids and `installation_id` are kept. Writes
/// (`system/etc/{timezone,localtime}`, `computer-profile.json`) only with a
/// directory and `persist`. Reads the geo / IP it is given; binds nothing.
pub fn sync_unified_identity_network(
    a: &SyncNetworkArgs,
    now_iso: &str,
    r: &dyn MachineRandom,
) -> Result<JsObject, ComputerError> {
    let dir = a.computer_dir.clone().filter(|d| !d.is_empty());
    let base: JsObject = match &a.existing_profile {
        Some(v @ (JsValue::Object(_) | JsValue::Array(_))) => spread(Some(v)),
        _ => match dir.as_deref().and_then(read_computer_profile) {
            Some(p) => p,
            None => {
                return Err(plain_error(
                    "existingProfile or computerDir with computer-profile.json required",
                ));
            }
        },
    };
    let base_egress = base.get("egress").filter(|v| v.truthy());
    let eg = |k: &str| base_egress.and_then(|e| e.get(k));
    let next_geo = match normalize_geo_candidate(a.explicit_geo.as_ref(), "explicit")
        .or_else(|| normalize_geo_candidate(a.proxy_geo.as_ref(), "proxy_geo"))
    {
        Some(g) => g,
        None => {
            let prev = eg("geo").filter(|v| v.truthy());
            let pg = |k: &str| prev.and_then(|g| g.get(k));
            let prev_tz = valid_timezone(&str_or_empty(pg("timezone")));
            if js_object_like(prev) && !prev_tz.is_empty() {
                let mut g = JsObject::new();
                g.set("country", clean_text(pg("country")));
                g.set("iso3166", normalize_iso3166(pg("iso3166"), pg("country")));
                g.set("region", clean_text(pg("region")));
                g.set("region_code", clean_text(pg("region_code")));
                g.set("city", clean_text(pg("city")));
                g.set("timezone", prev_tz);
                let iso_raw = pg("iso3166")
                    .filter(|v| v.truthy())
                    .map(JsValue::to_js_string);
                g.set(
                    "locale",
                    normalize_bcp47_locale(pg("locale"), iso_raw.as_deref()),
                );
                let source = clean_text(pg("source"));
                g.set(
                    "source",
                    if source.is_null() {
                        JsValue::from("fallback_random")
                    } else {
                        source
                    },
                );
                g
            } else {
                pick_fallback_geo(a.fallback_seed.as_ref(), r)
            }
        }
    };
    let next_ip = first_ip(&[
        a.request_ip.as_ref(),
        geo_ip(a.proxy_geo.as_ref()),
        eg("request_ip_address"),
        eg("bound_ip"),
    ]);
    let geo_tz = next_geo
        .get("timezone")
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    let geo_locale = next_geo.get("locale").cloned().unwrap_or(JsValue::Null);
    let posix_locale = to_posix_locale(Some(&geo_locale));

    let is_codex = normalize_provider(base.get("provider")) == "codex";
    let mut profile = base.clone();
    profile.set("updated_at", now_iso);
    let mut egress = if js_object_like(base_egress) {
        spread(base_egress)
    } else {
        JsObject::new()
    };
    egress.set("bound_ip", eg("bound_ip").cloned().unwrap_or(JsValue::Null));
    egress.set("request_ip_address", ip_value(next_ip));
    if !is_codex {
        let bool_or = |k: &str, d: bool| match eg(k) {
            Some(JsValue::Bool(b)) => *b,
            _ => d,
        };
        egress.set(
            "use_client_ip_as_quota_user",
            bool_or("use_client_ip_as_quota_user", true),
        );
        egress.set(
            "block_in_embargoed_countries",
            bool_or("block_in_embargoed_countries", false),
        );
    }
    egress.set("geo", next_geo);
    profile.set("egress", egress);
    let base_device = base.get("device").filter(|v| v.truthy());
    let mut device = if js_object_like(base_device) {
        spread(base_device)
    } else {
        JsObject::new()
    };
    device.set("timezone", geo_tz.as_str());
    device.set("locale", geo_locale);
    device.set("posix_locale", posix_locale.as_str());
    profile.set("device", device.clone());

    let mut timezone_sync = JsValue::Null;
    let mut profile_path = JsValue::Null;
    let zoneinfo = a
        .zoneinfo_root
        .clone()
        .unwrap_or_else(|| super::unified::ZONEINFO_ROOT.to_string());
    let tz_v = JsValue::from(geo_tz.as_str());
    let loc_v = JsValue::from(posix_locale.as_str());
    let system_files = match &dir {
        Some(d) if a.persist => {
            timezone_sync = JsValue::Object(sync_computer_system_timezone(d, &geo_tz, &zoneinfo));
            let p = jspath::join(&[d, COMPUTER_PROFILE_FILENAME]);
            super::mkdir_p_755(d).map_err(|e| plain_error(e.to_string()))?;
            write_profile(&p, &profile)?;
            profile_path = JsValue::from(p);
            collect_computer_system_files(d, Some(&tz_v), Some(&loc_v))
        }
        Some(d) => collect_computer_system_files(d, Some(&tz_v), Some(&loc_v)),
        None => {
            let text = |k: &str| first_truthy_string(&[device.get(k)]);
            let mut sf = JsObject::new();
            sf.set("hostname", text("hostname"));
            sf.set("machine_id", text("machine_id"));
            sf.set("timezone", geo_tz.as_str());
            sf.set("locale", posix_locale.as_str());
            sf.set("os_release", "");
            sf.set("kin_computer", "");
            sf.set("dmi", JsObject::new());
            sf.set("hardware", JsObject::new());
            sf
        }
    };
    let mut out = JsObject::new();
    out.set("profile", profile);
    out.set(
        "computerDir",
        dir.map(JsValue::from).unwrap_or(JsValue::Null),
    );
    out.set("profilePath", profile_path);
    out.set("systemFiles", system_files);
    out.set("timezoneSync", timezone_sync);
    Ok(out)
}

/// Pure-Rust deterministic fallback for host Codex `identity.json` + `computer-profile.json`
/// when `kin-computer` is not installed (e.g. unit tests or minimal hosts).
fn write_synthetic_codex_identity_json(
    out_dir: &str,
    seed_id: &str,
    geo_tz: &str,
    posix_locale: &str,
    now_iso: &str,
) -> Result<(JsObject, String), ComputerError> {
    std::fs::create_dir_all(out_dir).map_err(|e| plain_error(e.to_string()))?;
    let distros = [("debian", "12"), ("ubuntu", "24.04"), ("fedora", "41")];
    let h = Sha256::digest(seed_id.as_bytes());
    let (os_id, os_ver) = distros[(h[0] as usize) % distros.len()];
    let host_hex = hex::encode(hmac_sha256("kin-codex-host-v1", seed_id));
    let hostname = format!("ws-{}", &host_hex[..8]);
    let mac_bytes = hmac_sha256("kin-codex-mac-v1", seed_id);
    let mac = format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        (mac_bytes[0] & 0xfe) | 0x02,
        mac_bytes[1],
        mac_bytes[2],
        mac_bytes[3],
        mac_bytes[4],
        mac_bytes[5]
    );
    let mid_hex = hex::encode(hmac_sha256("kin-codex-mid-v1", seed_id));
    let machine_id = mid_hex[..32].to_string();
    let hardware_uuid = format_deterministic_uuid_v4(&hmac_sha256("kin-codex-hwuuid-v1", seed_id));
    let boot_id = format_deterministic_uuid_v4(&hmac_sha256("kin-codex-boot-v1", seed_id));

    let mut os_rel = JsObject::new();
    os_rel.set("id", os_id);
    os_rel.set("version_id", os_ver);

    let mut hw_obj = JsObject::new();
    hw_obj.set("hardware_uuid", hardware_uuid.as_str());
    hw_obj.set("en0_mac", mac.as_str());

    let mut id_obj = JsObject::new();
    id_obj.set("vm_id", seed_id);
    id_obj.set("uuid", hardware_uuid.as_str());
    id_obj.set("hostname", hostname.as_str());
    id_obj.set("mac", mac.as_str());
    id_obj.set("machine_id", machine_id.as_str());
    id_obj.set("hardware_uuid", hardware_uuid.as_str());
    id_obj.set("hardware", hw_obj);
    id_obj.set("boot_id", boot_id.as_str());
    id_obj.set("os", CODEX_DEFAULT_PLATFORM);
    id_obj.set("os_release", os_rel);
    id_obj.set("arch", CODEX_MACHINE_ARCH);
    id_obj.set("timezone", geo_tz);
    id_obj.set("locale", posix_locale);
    id_obj.set("updated_at", now_iso);

    let id_path = jspath::join(&[out_dir, "identity.json"]);
    write_profile(&id_path, &id_obj)?;
    Ok((id_obj, mac))
}

/// Initialize (or refresh) a host Codex slot's unified computer identity under
/// `<project_root>/data/computers/<env_id>`. Uses `kin-computer` when installed on the host
/// (1:1 with Node `createUnifiedComputerIdentity`), and falls back to deterministic Linux
/// identity synthesis through [`derive_device_identifiers`] when the binary is absent.
pub fn init_host_codex_computer_identity(
    project_root: &str,
    env_id: &str,
    bound_ip: Option<&str>,
    proxy_geo: Option<&JsValue>,
    explicit_geo: Option<&JsValue>,
    fingerprint_rev_num: f64,
    now_iso: &str,
) -> Result<JsObject, ComputerError> {
    let out_dir = jspath::join(&[project_root, "data", "computers", env_id]);
    let env = crate::env::SlotEnv::from_process();
    let tool = KinComputer::from_env(&env, project_root);
    let random = crate::machine_spec::SystemRandom;
    let ce = ComputerEnv {
        tool: &tool,
        random: &random,
        env: &env,
        cpuinfo_path: "/proc/cpuinfo",
    };
    let args = CreateIdentityArgs {
        env_id: env_id.to_string(),
        out_dir: out_dir.clone(),
        provider: Some(JsValue::from("codex")),
        bound_ip: bound_ip.map(JsValue::from),
        request_ip: bound_ip.map(JsValue::from),
        proxy_geo: proxy_geo.cloned(),
        explicit_geo: explicit_geo.cloned(),
        fingerprint_rev: Some(JsValue::Number(fingerprint_rev_num.max(1.0))),
        platform: Some(JsValue::from(CODEX_DEFAULT_PLATFORM)),
        ..CreateIdentityArgs::default()
    };
    if tool.exists() {
        return create_unified_computer_identity(&args, &ce, now_iso);
    }

    let env_id_trim = js_trim(env_id).to_string();
    if env_id_trim.is_empty() {
        return Err(plain_error("envId required"));
    }
    let rev = fingerprint_rev(args.fingerprint_rev.as_ref());
    let initial_ip = first_ip(&[
        args.bound_ip.as_ref(),
        args.request_ip.as_ref(),
        geo_ip(args.proxy_geo.as_ref()),
    ]);
    let request_ip = first_ip(&[args.request_ip.as_ref(), geo_ip(args.proxy_geo.as_ref())])
        .or_else(|| initial_ip.clone());
    let seed_id = build_computer_seed(
        &env_id_trim,
        initial_ip.clone().map(JsValue::from).as_ref(),
        Some(&JsValue::Number(rev)),
    )?;
    let geo = resolve_geo_profile(
        args.proxy_geo.as_ref(),
        args.explicit_geo.as_ref(),
        args.fallback_seed.as_ref(),
        ce.random,
    );
    let geo_tz = geo
        .get("timezone")
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    let geo_locale = geo.get("locale").cloned().unwrap_or(JsValue::Null);
    let posix_locale = to_posix_locale(Some(&geo_locale));

    let prev_profile = read_computer_profile(&out_dir);
    let seed_v = JsValue::from(seed_id.as_str());
    let same_seed = prev_profile
        .as_ref()
        .is_some_and(|p| p.get("seed_id") == Some(&seed_v));
    let prev_install = prev_profile
        .as_ref()
        .and_then(|p| p.get("device"))
        .and_then(|d| d.get("installation_id"));
    let effective_preserve = (same_seed && is_uuid_v4(prev_install))
        .then(|| prev_install.map(|v| v.to_js_string().to_lowercase()))
        .flatten();

    let (identity_json, fallback_mac) =
        write_synthetic_codex_identity_json(&out_dir, &seed_id, &geo_tz, &posix_locale, now_iso)?;
    let identity_v = JsValue::Object(identity_json);
    let provider_v = JsValue::from("codex");
    let platform_v = JsValue::from(CODEX_DEFAULT_PLATFORM);
    let preserve_v = effective_preserve.map(JsValue::from);
    let device_ids = derive_device_identifiers(&DeviceIdArgs {
        seed_id: &seed_id,
        identity_json: Some(&identity_v),
        fallback_mac: &fallback_mac,
        provider: Some(&provider_v),
        platform: Some(&platform_v),
        preserve_installation_id: preserve_v.as_ref(),
        term: None,
    })?;

    let mut profile = JsObject::new();
    profile.set("schema_version", UNIFIED_IDENTITY_SCHEMA_VERSION);
    profile.set("provider", "codex");
    profile.set("platform", CODEX_DEFAULT_PLATFORM);
    profile.set("env_id", env_id_trim.as_str());
    profile.set("seed_id", seed_id.as_str());
    profile.set("fingerprint_rev", rev);
    let prev_created = prev_profile
        .as_ref()
        .and_then(|p| p.get("created_at"))
        .filter(|v| v.truthy());
    profile.set(
        "created_at",
        match prev_created {
            Some(c) if same_seed => c.clone(),
            _ => JsValue::from(now_iso),
        },
    );
    profile.set("updated_at", now_iso);
    let mut egress = JsObject::new();
    egress.set("bound_ip", ip_value(initial_ip));
    egress.set("request_ip_address", ip_value(request_ip));
    egress.set("geo", geo);
    profile.set("egress", egress);
    let mut device = device_ids;
    device.set("platform", CODEX_DEFAULT_PLATFORM);
    device.set("locale", geo_locale);
    device.set("posix_locale", posix_locale.as_str());
    device.set("timezone", geo_tz.as_str());
    profile.set("device", device);
    profile.set("account", normalize_account_meta(&JsObject::new(), "codex"));
    let mut tele = JsObject::new();
    tele.set("enabled", false);
    tele.set("mode", normalize_telemetry_mode(None));
    profile.set("telemetry", tele);

    let profile_path = jspath::join(&[&out_dir, COMPUTER_PROFILE_FILENAME]);
    write_profile(&profile_path, &profile)?;
    let system_files = collect_computer_system_files(
        &out_dir,
        Some(&JsValue::from(geo_tz.as_str())),
        Some(&JsValue::from(posix_locale.as_str())),
    );
    let mut out = JsObject::new();
    out.set("profile", profile);
    out.set("computerDir", out_dir.as_str());
    out.set("profilePath", profile_path);
    out.set("systemFiles", system_files);
    out.set("created", prev_profile.is_none());
    Ok(out)
}
