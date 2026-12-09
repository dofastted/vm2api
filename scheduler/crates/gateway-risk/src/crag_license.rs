use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD as BASE64_URL};
use chrono::{Datelike, TimeZone, Timelike, Utc};
use compact_str::CompactString;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use gateway_store::VmRuntimeRecord;
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519StaticSecret};
use zeroize::Zeroizing;

pub const CRAG_LICENSE_PREFIX: &str = "CRAGL1";
pub const CRAG_LICENSE_SIGNING_DOMAIN: &[u8] = b"CRAG-LICENSE-V1\0";
pub const CRAG_LICENSE_KEYWRAP_INFO: &[u8] = b"CRAG-LICENSE-KEYWRAP-V1\0";

pub const CRAG_UNIVERSAL_PREFIX: &str = "CRAGU1";
pub const CRAG_UNIVERSAL_SIGNING_DOMAIN: &[u8] = b"CRAG-UNIVERSAL-LICENSE-V1\0";
pub const CRAG_UNIVERSAL_WRAP_DOMAIN: &[u8] = b"CRAG-UNIVERSAL-WRAP-V1\0";

pub const CRAG_HOST_ENTITLEMENT_V1_PREFIX: &str = "CRAGH1";
pub const CRAG_HOST_ENTITLEMENT_V2_PREFIX: &str = "CRAGH2";
pub const CRAG_SLOT_PERMIT_PREFIX: &str = "CRAGS1";
pub const CRAG_PAYLOAD_SIGNING_DOMAIN: &[u8] = b"CRAG-PAYLOAD-V1\0";

/// Production pinned CRAG v2 authority identity (from `deploy/payload.json`, ZERO key rotation).
pub const CRAG_DEFAULT_ISSUER_PUBLIC_KEY_ID: &str =
    "9dbb4bc2109f1637e64174d80d659168910843b34dbe4870f70a14af49ccb902";
pub const CRAG_DEFAULT_ISSUER_PUBLIC_KEY_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA1sovI5IFrxepSfwV/2qg2W377vK6UhK7EgS1TshlTXk=\n-----END PUBLIC KEY-----\n";
pub const CRAG_DEFAULT_PAYLOAD_KEY_ID: &str =
    "835451e266145220a2e75b1f39ff22a0d7b17be48395553a24666b1946e0333a";

/// Host fingerprint domain & default mount path matching `src/lib/vm/crag-subscription.mjs`.
pub const CRAG_HOST_FINGERPRINT_DOMAIN: &str = "crag-host-v1:";
pub const CRAG_HOST_ID_MOUNT: &str = "/run/crag-host-machine-id";

pub const MAX_CRAG_HOST_ENTITLEMENT_BYTES: usize = 1536 * 1024;
const MAX_SUBSCRIPTION_TOKEN_BYTES: usize = 8192;
const MAX_HOST_ROSTER_ENTRIES: usize = 10_000;
const MAX_TRUST_ROOTS: usize = 512;
const MAX_PRIVATE_FILE_BYTES: u64 = 32_768;
const MAX_REGISTRATION_LEN: usize = 32_768;
const MAX_UNIVERSAL_LEN: usize = 4096;

/// DER SPKI prefix for Ed25519 public keys (OID 1.3.101.112).
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum CragLicenseVerdict {
    Allowed,
    Denied {
        code: CompactString,
        status: u16,
        message: String,
    },
}

impl CragLicenseVerdict {
    pub fn denied(code: &str) -> Self {
        let (canonical, message) = match code {
            "license_required" => (
                "license_required",
                "Activate a CRAG registration code for this VM before using CRAG.",
            ),
            "license_expired" => (
                "license_expired",
                "The CRAG license has expired. Activate a renewed registration code.",
            ),
            "license_not_yet_valid" => (
                "license_not_yet_valid",
                "The CRAG license is not yet valid. Check the UTC clock and activation date.",
            ),
            "license_binding_mismatch" => (
                "license_binding_mismatch",
                "This CRAG registration code belongs to a different VM or device.",
            ),
            "license_crag_host_over_quota" => (
                "license_crag_host_over_quota",
                "This VM exceeds the CRAG host subscription seat limit.",
            ),
            "license_payload_key_mismatch" => (
                "license_payload_key_mismatch",
                "The signed registration is for a different CRAG package. Request a grant for this package.",
            ),
            "license_unconfigured" => (
                "license_unconfigured",
                "CRAG requires a configured encrypted native package and private Linux runtime storage.",
            ),
            _ => (
                "license_invalid",
                "The CRAG registration code or device data is invalid.",
            ),
        };
        Self::Denied {
            code: CompactString::new(canonical),
            status: 403,
            message: message.to_owned(),
        }
    }

    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Allowed => None,
            Self::Denied { code, .. } => Some(code.as_str()),
        }
    }
}

pub trait CragLicenseVerifier: Send + Sync {
    fn check_slot(
        &self,
        project_root: &Path,
        vm: &VmRuntimeRecord,
        now_sec: i64,
    ) -> CragLicenseVerdict;
}

/// Calendar expiry matching `src/lib/vm/crag-license.mjs` (`1m`, `3m`, `6m`, `1y`)
/// with UTC end-of-month clamping (e.g. Jan 31 + 1m -> Feb 28/29).
pub fn calendar_expiry(issued_sec: i64, term: &str) -> Option<i64> {
    let months_to_add: i32 = match term {
        "1m" => 1,
        "3m" => 3,
        "6m" => 6,
        "1y" => 12,
        _ => return None,
    };
    let dt = Utc.timestamp_opt(issued_sec, 0).single()?;
    let total_months = (dt.year() * 12 + (dt.month() as i32 - 1)) + months_to_add;
    let target_year = total_months.div_euclid(12);
    let target_month = (total_months.rem_euclid(12) + 1) as u32;
    let max_day = days_in_month(target_year, target_month);
    let target_day = dt.day().min(max_day);
    let target = Utc
        .with_ymd_and_hms(
            target_year,
            target_month,
            target_day,
            dt.hour(),
            dt.minute(),
            dt.second(),
        )
        .single()?;
    Some(target.timestamp())
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_text(value: &str) -> bool {
    !value.is_empty() && value.len() <= 512 && !value.as_bytes().contains(&0)
}

fn is_valid_vm_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 256 {
        return false;
    }
    bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn is_lower_uuid(value: &str) -> bool {
    let b = value.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &ch) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !matches!(ch, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

/// Canonical base64url (no padding) decoder matching `decodeLicenseBytes` in `crag-license.mjs`.
pub fn decode_license_bytes(
    value: &str,
    expected_len: Option<usize>,
) -> Result<Vec<u8>, CragLicenseVerdict> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    let bytes = BASE64_URL
        .decode(value)
        .map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    if let Some(len) = expected_len {
        if bytes.len() != len {
            return Err(CragLicenseVerdict::denied("license_invalid"));
        }
    }
    if BASE64_URL.encode(&bytes) != value {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    Ok(bytes)
}

/// Parse an Ed25519 SPKI PEM public key and return `(raw_32_bytes, VerifyingKey, issuer_public_key_id)`.
pub fn parse_ed25519_public_key_pem(
    pem: &str,
) -> Result<([u8; 32], VerifyingKey, String), CragLicenseVerdict> {
    let trimmed = pem.trim();
    let rest = trimmed
        .strip_prefix("-----BEGIN PUBLIC KEY-----")
        .and_then(|s| s.strip_suffix("-----END PUBLIC KEY-----"))
        .ok_or_else(|| CragLicenseVerdict::denied("license_unconfigured"))?;
    if !rest.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'\r' | b'\n' | b' ' | b'\t')
    }) {
        return Err(CragLicenseVerdict::denied("license_unconfigured"));
    }
    let b64: String = rest.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let der = BASE64_STD
        .decode(&b64)
        .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;
    if der.len() != 44 || der[..12] != ED25519_SPKI_PREFIX {
        return Err(CragLicenseVerdict::denied("license_unconfigured"));
    }
    let mut raw = [0u8; 32];
    raw.copy_from_slice(&der[12..]);
    let vk = VerifyingKey::from_bytes(&raw)
        .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;
    let issuer_id = sha256_hex(&raw);
    Ok((raw, vk, issuer_id))
}

/// Normalize a 32-hex or hyphenated UUID machine-id; rejects all-0 or all-f placeholders.
pub fn normalize_machine_id(input: &str) -> Option<String> {
    let trimmed = input.trim().to_ascii_lowercase();
    let flat = if trimmed.len() == 36 && is_lower_uuid(&trimmed) {
        trimmed.replace('-', "")
    } else {
        trimmed
    };
    if flat.len() != 32 || !flat.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    if flat.bytes().all(|b| b == b'0') || flat.bytes().all(|b| b == b'f') {
        return None;
    }
    Some(flat)
}

/// Derive host subscription fingerprint `sha256("crag-host-v1:" || raw32hex)`.
pub fn derive_host_id_from_raw(raw_machine_id: &str) -> Option<String> {
    let flat = normalize_machine_id(raw_machine_id)?;
    let mut h = Sha256::new();
    h.update(CRAG_HOST_FINGERPRINT_DOMAIN.as_bytes());
    h.update(flat.as_bytes());
    Some(hex::encode(h.finalize()))
}

/// Format a 32-lowercase-hex raw device ID as canonical hyphenated UUID (`8-4-4-4-12`),
/// matching `formatDeviceUuid` in `src/lib/vm/crag-subscription.mjs`.
pub fn format_device_uuid(raw_32_hex: &str) -> Option<String> {
    if raw_32_hex.len() != 32
        || !raw_32_hex
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        || raw_32_hex.bytes().all(|b| b == b'0')
        || raw_32_hex.bytes().all(|b| b == b'f')
    {
        return None;
    }
    Some(format!(
        "{}-{}-{}-{}-{}",
        &raw_32_hex[0..8],
        &raw_32_hex[8..12],
        &raw_32_hex[12..16],
        &raw_32_hex[16..20],
        &raw_32_hex[20..32],
    ))
}

/// Normalize any-case, dashed or undashed device UUID to canonical lowercase `8-4-4-4-12`,
/// rejecting all-0 or all-f placeholders (`normalizeDeviceUuid` in `crag-subscription.mjs`).
pub fn normalize_device_uuid(input: &str) -> Option<String> {
    let flat = input.trim().to_ascii_lowercase().replace('-', "");
    format_device_uuid(&flat)
}

/// Derive host subscription fingerprint `sha256("crag-host-v1:" || raw32hex)` from a device UUID,
/// matching `uuidToHostId` in `src/lib/vm/crag-subscription.mjs`.
pub fn uuid_to_host_id(uuid: &str) -> Option<String> {
    let normalized = normalize_device_uuid(uuid)?;
    derive_host_id_from_raw(&normalized)
}

/// Read `data/crag-subscription/public/device_uuid` (if present) without following symlinks
/// and derive its `host_id = sha256("crag-host-v1:" || flat32hex)`.
///
/// Matches `readStoredUuid` in `src/lib/vm/crag-subscription.mjs`:
/// - Returns `Ok(None)` when `device_uuid` does not exist (legacy pre-v1.4.175 install).
/// - Returns `Ok(Some(host_id))` when `device_uuid` is a regular non-symlink file containing
///   a canonical lowercase `8-4-4-4-12` UUID (optional trailing newline).
/// - Returns `Err(license_binding_mismatch)` when `device_uuid` exists but is a symlink,
///   non-regular file, hardlinked, oversized, non-canonical, or invalid/placeholder UUID.
pub fn read_host_id_from_device_uuid_file(
    path: &Path,
) -> Result<Option<String>, CragLicenseVerdict> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(CragLicenseVerdict::denied("license_binding_mismatch")),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() < 36 || meta.len() > 37 {
        return Err(CragLicenseVerdict::denied("license_binding_mismatch"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(CragLicenseVerdict::denied("license_binding_mismatch"));
        }
    }
    let text = fs::read_to_string(path)
        .map_err(|_| CragLicenseVerdict::denied("license_binding_mismatch"))?;
    let trimmed = text.strip_suffix('\n').unwrap_or(&text);
    let Some(normalized) = normalize_device_uuid(trimmed) else {
        return Err(CragLicenseVerdict::denied("license_binding_mismatch"));
    };
    if normalized != trimmed {
        return Err(CragLicenseVerdict::denied("license_binding_mismatch"));
    }
    let derived = derive_host_id_from_raw(&normalized)
        .ok_or_else(|| CragLicenseVerdict::denied("license_binding_mismatch"))?;
    Ok(Some(derived))
}

/// Read `/run/crag-host-machine-id` (or custom path) without following symlinks and derive host ID.
pub fn read_host_id_from_machine_id_file(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 || meta.len() > 64 {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    derive_host_id_from_raw(&text)
}

/// Verify `public/host_id` binding against `public/device_uuid` (primary, v1.4.175+) or
/// legacy `host_machine_id_file` (`/run/crag-host-machine-id`), matching Node SSOT
/// (`src/lib/vm/crag-subscription.mjs`).
fn verify_host_identity_binding(
    pub_dir: &Path,
    host_id: &str,
    host_machine_id_file: Option<&Path>,
) -> Result<(), CragLicenseVerdict> {
    let uuid_file = pub_dir.join("device_uuid");
    if let Some(derived_from_uuid) = read_host_id_from_device_uuid_file(&uuid_file)? {
        if derived_from_uuid != host_id {
            return Err(CragLicenseVerdict::denied("license_binding_mismatch"));
        }
        return Ok(());
    }
    // Legacy pre-v1.4.175 path (no `public/device_uuid`): cross-check against
    // `/run/crag-host-machine-id` (or configured override) when configured.
    if let Some(mid_file) = host_machine_id_file {
        let derived = read_host_id_from_machine_id_file(mid_file)
            .ok_or_else(|| CragLicenseVerdict::denied("license_binding_mismatch"))?;
        if derived != host_id {
            return Err(CragLicenseVerdict::denied("license_binding_mismatch"));
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct CragAuthority {
    pub public_key: VerifyingKey,
    pub raw_public_key: [u8; 32],
    pub issuer_id: String,
    pub payload_key_id: String,
}

impl CragAuthority {
    pub fn from_pem_and_key_id(
        pem: &str,
        payload_key_id: &str,
    ) -> Result<Self, CragLicenseVerdict> {
        if !is_lower_hex_64(payload_key_id) {
            return Err(CragLicenseVerdict::denied("license_unconfigured"));
        }
        let (raw_public_key, public_key, issuer_id) = parse_ed25519_public_key_pem(pem)?;
        Ok(Self {
            public_key,
            raw_public_key,
            issuer_id,
            payload_key_id: payload_key_id.to_owned(),
        })
    }

    /// Production pinned authority from `deploy/payload.json` (ZERO key rotation).
    pub fn pinned_default() -> Self {
        let auth = Self::from_pem_and_key_id(
            CRAG_DEFAULT_ISSUER_PUBLIC_KEY_PEM,
            CRAG_DEFAULT_PAYLOAD_KEY_ID,
        )
        .expect("pinned production CRAG authority PEM must be valid");
        debug_assert_eq!(auth.issuer_id, CRAG_DEFAULT_ISSUER_PUBLIC_KEY_ID);
        auth
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CragDeviceRecord {
    pub version: u64,
    pub product: String,
    pub vm_id: String,
    pub machine_id_hash: String,
    pub private_key: String,
    pub public_key: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SlotLimit {
    Unlimited,
    Count(u32),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostRosterEntry {
    pub seat: u32,
    pub permit_sha256: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CragHostEntitlementClaims {
    pub version: u64,
    pub host_id: String,
    pub revision: u64,
    pub issued_at: i64,
    pub expires_at: i64,
    pub slot_limit: SlotLimit,
    pub roster: Vec<HostRosterEntry>,
}

fn verify_ed25519_domain(
    public_key: &VerifyingKey,
    domain: &[u8],
    raw_payload: &[u8],
    sig_b64: &str,
) -> Result<(), CragLicenseVerdict> {
    let sig_bytes = decode_license_bytes(sig_b64, Some(64))?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    let sig = Signature::from_bytes(&sig_arr);
    let mut msg = Vec::with_capacity(domain.len() + raw_payload.len());
    msg.extend_from_slice(domain);
    msg.extend_from_slice(raw_payload);
    public_key
        .verify(&msg, &sig)
        .map_err(|_| CragLicenseVerdict::denied("license_invalid"))
}

fn verify_device_keypair(device: &CragDeviceRecord) -> Result<[u8; 32], CragLicenseVerdict> {
    let priv_vec = Zeroizing::new(decode_license_bytes(&device.private_key, Some(32))?);
    let pub_vec = decode_license_bytes(&device.public_key, Some(32))?;
    let mut priv_arr = Zeroizing::new([0u8; 32]);
    priv_arr.copy_from_slice(&priv_vec);
    let secret = X25519StaticSecret::from(*priv_arr);
    let derived = X25519PublicKey::from(&secret);
    if derived.as_bytes() != pub_vec.as_slice() {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    Ok(*priv_arr)
}

fn unwrap_device_key(
    wrapped: &serde_json::Map<String, serde_json::Value>,
    device: &CragDeviceRecord,
    key_id: &str,
) -> Result<(), CragLicenseVerdict> {
    let eph_b64 = wrapped
        .get("ephemeral_public_key")
        .and_then(|v| v.as_str())
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    let nonce_b64 = wrapped
        .get("nonce")
        .and_then(|v| v.as_str())
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    let ct_b64 = wrapped
        .get("ciphertext")
        .and_then(|v| v.as_str())
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    let tag_b64 = wrapped
        .get("tag")
        .and_then(|v| v.as_str())
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;

    let priv_arr = Zeroizing::new(verify_device_keypair(device)?);
    let eph_bytes = decode_license_bytes(eph_b64, Some(32))?;
    let nonce_bytes = decode_license_bytes(nonce_b64, Some(12))?;
    let ct_bytes = decode_license_bytes(ct_b64, Some(32))?;
    let tag_bytes = decode_license_bytes(tag_b64, Some(16))?;

    let mut eph_arr = [0u8; 32];
    eph_arr.copy_from_slice(&eph_bytes);
    let secret = X25519StaticSecret::from(*priv_arr);
    let shared = Zeroizing::new(
        secret
            .diffie_hellman(&X25519PublicKey::from(eph_arr))
            .to_bytes(),
    );
    if shared.iter().all(|&b| b == 0) {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }

    let salt = hex::decode(key_id).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    let hk = Hkdf::<Sha256>::new(Some(&salt), shared.as_slice());
    let mut wrap_key = Zeroizing::new([0u8; 32]);
    hk.expand(CRAG_LICENSE_KEYWRAP_INFO, wrap_key.as_mut())
        .map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;

    let cipher = Aes256Gcm::new_from_slice(wrap_key.as_slice())
        .map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    let nonce = Nonce::from_slice(&nonce_bytes);
    let aad = format!(
        "{}\0{}\0{}\0{}",
        device.vm_id, device.machine_id_hash, device.public_key, key_id
    );
    let mut combined = Vec::with_capacity(48);
    combined.extend_from_slice(&ct_bytes);
    combined.extend_from_slice(&tag_bytes);

    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                nonce,
                Payload {
                    msg: &combined,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| CragLicenseVerdict::denied("license_invalid"))?,
    );
    if plaintext.len() != 32 || sha256_hex(&plaintext) != key_id {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    Ok(())
}

fn exact_keys(
    obj: &serde_json::Map<String, serde_json::Value>,
    expected: &[&str],
) -> Result<(), CragLicenseVerdict> {
    if obj.len() != expected.len() || expected.iter().any(|k| !obj.contains_key(*k)) {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    Ok(())
}

/// Strict byte-exact port of `verifyCragRegistration` (`src/lib/vm/crag-license.mjs:297-388`).
pub fn verify_crag_registration(
    code: &str,
    device: &CragDeviceRecord,
    authority: &CragAuthority,
    now_sec: i64,
) -> CragLicenseVerdict {
    match verify_crag_registration_inner(code, device, authority, now_sec) {
        Ok(verdict) => verdict,
        Err(denied) => denied,
    }
}

fn verify_crag_registration_inner(
    code: &str,
    device: &CragDeviceRecord,
    authority: &CragAuthority,
    now_sec: i64,
) -> Result<CragLicenseVerdict, CragLicenseVerdict> {
    if code.len() > MAX_REGISTRATION_LEN {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    let parts: Vec<&str> = code.trim().split('.').collect();
    if parts.len() != 3 || parts[0] != CRAG_LICENSE_PREFIX {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    let raw = decode_license_bytes(parts[1], None)?;
    verify_ed25519_domain(
        &authority.public_key,
        CRAG_LICENSE_SIGNING_DOMAIN,
        &raw,
        parts[2],
    )?;

    let text =
        std::str::from_utf8(&raw).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    let claims: serde_json::Value =
        serde_json::from_str(text).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    let obj = claims
        .as_object()
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;

    let version = obj.get("version").and_then(|v| v.as_u64());
    let product = obj.get("product").and_then(|v| v.as_str());
    let license_id = obj.get("license_id").and_then(|v| v.as_str()).unwrap_or("");
    let vm_id = obj.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
    let machine_id_hash = obj
        .get("machine_id_hash")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let payload_key_id = obj
        .get("payload_key_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let term = obj.get("term").and_then(|v| v.as_str()).unwrap_or("");

    if version != Some(1)
        || product != Some("crag-v2")
        || !is_valid_text(license_id)
        || !is_valid_text(vm_id)
        || !is_lower_hex_64(machine_id_hash)
        || !is_lower_hex_64(payload_key_id)
        || !matches!(term, "1m" | "3m" | "6m" | "1y")
    {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }

    let issued_at = obj
        .get("issued_at")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    let not_before = obj
        .get("not_before")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    let expires_at = obj
        .get("expires_at")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;

    if not_before < issued_at
        || expires_at <= not_before
        || calendar_expiry(issued_at, term) != Some(expires_at)
    {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }

    let device_public_key = obj
        .get("device_public_key")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if vm_id != device.vm_id
        || machine_id_hash != device.machine_id_hash
        || device_public_key != device.public_key
    {
        return Err(CragLicenseVerdict::denied("license_binding_mismatch"));
    }
    decode_license_bytes(device_public_key, Some(32))?;

    if payload_key_id != authority.payload_key_id {
        return Err(CragLicenseVerdict::denied("license_payload_key_mismatch"));
    }

    let wrapped = obj
        .get("wrapped_key")
        .and_then(|v| v.as_object())
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    unwrap_device_key(wrapped, device, &authority.payload_key_id)?;

    if now_sec < issued_at || now_sec < not_before {
        return Ok(CragLicenseVerdict::denied("license_not_yet_valid"));
    }
    if now_sec >= expires_at {
        return Ok(CragLicenseVerdict::denied("license_expired"));
    }
    Ok(CragLicenseVerdict::Allowed)
}

/// Strict byte-exact port of `verifyCragUniversal` (`src/lib/vm/crag-license.mjs:995-1067`).
pub fn verify_crag_universal(
    code: &str,
    authority: &CragAuthority,
    now_sec: i64,
) -> CragLicenseVerdict {
    match verify_crag_universal_inner(code, authority, now_sec) {
        Ok(v) => v,
        Err(d) => d,
    }
}

fn verify_crag_universal_inner(
    code: &str,
    authority: &CragAuthority,
    now_sec: i64,
) -> Result<CragLicenseVerdict, CragLicenseVerdict> {
    if code.len() > MAX_UNIVERSAL_LEN {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    let parts: Vec<&str> = code.trim().split('.').collect();
    if parts.len() != 4 || parts[0] != CRAG_UNIVERSAL_PREFIX {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    let raw = decode_license_bytes(parts[1], None)?;
    verify_ed25519_domain(
        &authority.public_key,
        CRAG_UNIVERSAL_SIGNING_DOMAIN,
        &raw,
        parts[2],
    )?;
    let bearer = Zeroizing::new(decode_license_bytes(parts[3], Some(32))?);

    let text =
        std::str::from_utf8(&raw).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    let claims: serde_json::Value =
        serde_json::from_str(text).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    let obj = claims
        .as_object()
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    exact_keys(
        obj,
        &[
            "version",
            "product",
            "license_id",
            "issued_at",
            "not_before",
            "expires_at",
            "term",
            "payload_key_id",
            "wrapped_key",
        ],
    )?;
    let wrapped = obj
        .get("wrapped_key")
        .and_then(|v| v.as_object())
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    exact_keys(wrapped, &["nonce", "ciphertext", "tag"])?;

    let version = obj.get("version").and_then(|v| v.as_u64());
    let product = obj.get("product").and_then(|v| v.as_str());
    let license_id = obj.get("license_id").and_then(|v| v.as_str()).unwrap_or("");
    let term = obj.get("term").and_then(|v| v.as_str()).unwrap_or("");
    let payload_key_id = obj
        .get("payload_key_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let issued_at = obj
        .get("issued_at")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    let not_before = obj
        .get("not_before")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    let expires_at = obj
        .get("expires_at")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;

    if version != Some(1)
        || product != Some("crag-v2")
        || !is_lower_uuid(license_id)
        || !matches!(term, "1m" | "3m" | "6m" | "1y")
        || not_before != issued_at
        || expires_at <= issued_at
        || calendar_expiry(issued_at, term) != Some(expires_at)
        || !is_lower_hex_64(payload_key_id)
    {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    if payload_key_id != authority.payload_key_id {
        return Err(CragLicenseVerdict::denied("license_payload_key_mismatch"));
    }

    let nonce_bytes = decode_license_bytes(
        wrapped
            .get("nonce")
            .and_then(|v| v.as_str())
            .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?,
        Some(12),
    )?;
    let ct_bytes = decode_license_bytes(
        wrapped
            .get("ciphertext")
            .and_then(|v| v.as_str())
            .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?,
        Some(32),
    )?;
    let tag_bytes = decode_license_bytes(
        wrapped
            .get("tag")
            .and_then(|v| v.as_str())
            .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?,
        Some(16),
    )?;

    let mut aad = Vec::with_capacity(
        CRAG_UNIVERSAL_WRAP_DOMAIN.len() + license_id.len() + 1 + payload_key_id.len(),
    );
    aad.extend_from_slice(CRAG_UNIVERSAL_WRAP_DOMAIN);
    aad.extend_from_slice(license_id.as_bytes());
    aad.push(0);
    aad.extend_from_slice(payload_key_id.as_bytes());

    let mut combined = Vec::with_capacity(48);
    combined.extend_from_slice(&ct_bytes);
    combined.extend_from_slice(&tag_bytes);

    let cipher = Aes256Gcm::new_from_slice(bearer.as_slice())
        .map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &combined,
                    aad: &aad,
                },
            )
            .map_err(|_| CragLicenseVerdict::denied("license_invalid"))?,
    );
    if plaintext.len() != 32 || sha256_hex(&plaintext) != payload_key_id {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }

    if now_sec < issued_at {
        return Ok(CragLicenseVerdict::denied("license_not_yet_valid"));
    }
    if now_sec >= expires_at {
        return Ok(CragLicenseVerdict::denied("license_expired"));
    }
    Ok(CragLicenseVerdict::Allowed)
}

/// Strict port of `hostEntitlement` (`CRAGH1.` / `CRAGH2.`) in `crag-license.mjs:594-642`.
pub fn verify_crag_host_entitlement(
    code: &str,
    expected_host_id: &str,
    authority: &CragAuthority,
    now_sec: i64,
) -> Result<CragHostEntitlementClaims, CragLicenseVerdict> {
    let roster_required = code.starts_with("CRAGH2.");
    let prefix = if roster_required {
        CRAG_HOST_ENTITLEMENT_V2_PREFIX
    } else {
        CRAG_HOST_ENTITLEMENT_V1_PREFIX
    };
    let max_bytes = if roster_required {
        MAX_CRAG_HOST_ENTITLEMENT_BYTES
    } else {
        MAX_SUBSCRIPTION_TOKEN_BYTES
    };
    if code.len() > max_bytes {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    let parts: Vec<&str> = code.split('.').collect();
    if parts.len() != 3 || parts[0] != prefix {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    let raw = decode_license_bytes(parts[1], None)?;
    let domain = format!("{prefix}\0");
    verify_ed25519_domain(&authority.public_key, domain.as_bytes(), &raw, parts[2])?;

    let text =
        std::str::from_utf8(&raw).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    let val: serde_json::Value =
        serde_json::from_str(text).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    if roster_required {
        exact_keys(
            obj,
            &[
                "version",
                "product",
                "host_id",
                "revision",
                "issued_at",
                "expires_at",
                "slot_limit",
                "roster",
            ],
        )?;
    } else {
        exact_keys(
            obj,
            &[
                "version",
                "product",
                "host_id",
                "revision",
                "issued_at",
                "expires_at",
                "slot_limit",
            ],
        )?;
    }

    let version = obj.get("version").and_then(|v| v.as_u64());
    let product = obj.get("product").and_then(|v| v.as_str());
    let host_id = obj.get("host_id").and_then(|v| v.as_str()).unwrap_or("");
    if version != Some(if roster_required { 2 } else { 1 })
        || product != Some("crag-v2")
        || !is_lower_hex_64(host_id)
    {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    let revision = obj
        .get("revision")
        .and_then(|v| v.as_u64())
        .filter(|&r| r >= 1 && r <= i64::MAX as u64)
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    let issued_at = obj
        .get("issued_at")
        .and_then(|v| v.as_i64())
        .filter(|&t| t >= 0)
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    let expires_at = obj
        .get("expires_at")
        .and_then(|v| v.as_i64())
        .filter(|&t| t > issued_at)
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;

    let slot_limit = match obj.get("slot_limit") {
        Some(serde_json::Value::String(s)) if s == "unlimited" => SlotLimit::Unlimited,
        Some(v) => {
            let n = v
                .as_u64()
                .filter(|&n| (1..=2_147_483_647).contains(&n))
                .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
            SlotLimit::Count(n as u32)
        }
        None => return Err(CragLicenseVerdict::denied("license_invalid")),
    };

    let mut roster = Vec::new();
    if roster_required {
        let arr = obj
            .get("roster")
            .and_then(|v| v.as_array())
            .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
        if arr.len() > MAX_HOST_ROSTER_ENTRIES {
            return Err(CragLicenseVerdict::denied("license_invalid"));
        }
        let mut seen_digests = HashSet::with_capacity(arr.len());
        let mut prev_seat = 0u32;
        for entry in arr {
            let e_obj = entry
                .as_object()
                .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
            exact_keys(e_obj, &["seat", "permit_sha256"])?;
            let seat = e_obj
                .get("seat")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&s| s > prev_seat)
                .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
            if let SlotLimit::Count(limit) = slot_limit {
                if seat > limit {
                    return Err(CragLicenseVerdict::denied("license_invalid"));
                }
            }
            let digest = e_obj
                .get("permit_sha256")
                .and_then(|v| v.as_str())
                .filter(|s| is_lower_hex_64(s))
                .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
            if !seen_digests.insert(digest.to_owned()) {
                return Err(CragLicenseVerdict::denied("license_invalid"));
            }
            prev_seat = seat;
            roster.push(HostRosterEntry {
                seat,
                permit_sha256: digest.to_owned(),
            });
        }
    }

    if host_id != expected_host_id {
        return Err(CragLicenseVerdict::denied("license_binding_mismatch"));
    }
    if now_sec < issued_at {
        return Err(CragLicenseVerdict::denied("license_not_yet_valid"));
    }
    if now_sec >= expires_at {
        return Err(CragLicenseVerdict::denied("license_expired"));
    }

    Ok(CragHostEntitlementClaims {
        version: version.unwrap_or(1),
        host_id: host_id.to_owned(),
        revision,
        issued_at,
        expires_at,
        slot_limit,
        roster,
    })
}

/// Strict port of `CRAGS1.` slot permit + `CRAGH1`/`CRAGH2` host entitlement binding check.
pub fn verify_crag_slot_permit(
    slot_permit: &str,
    entitlement_code: &str,
    expected_host_id: &str,
    device: &CragDeviceRecord,
    authority: &CragAuthority,
    now_sec: i64,
) -> CragLicenseVerdict {
    match verify_crag_slot_permit_inner(
        slot_permit,
        entitlement_code,
        expected_host_id,
        device,
        authority,
        now_sec,
    ) {
        Ok(v) => v,
        Err(d) => d,
    }
}

fn verify_crag_slot_permit_inner(
    slot_permit: &str,
    entitlement_code: &str,
    expected_host_id: &str,
    device: &CragDeviceRecord,
    authority: &CragAuthority,
    now_sec: i64,
) -> Result<CragLicenseVerdict, CragLicenseVerdict> {
    let entitlement =
        verify_crag_host_entitlement(entitlement_code, expected_host_id, authority, now_sec)?;

    let trimmed = slot_permit.trim();
    if trimmed.len() > MAX_SUBSCRIPTION_TOKEN_BYTES {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() != 3 || parts[0] != CRAG_SLOT_PERMIT_PREFIX {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    let raw = decode_license_bytes(parts[1], None)?;
    verify_ed25519_domain(&authority.public_key, b"CRAGS1\0", &raw, parts[2])?;

    let text =
        std::str::from_utf8(&raw).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    let val: serde_json::Value =
        serde_json::from_str(text).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    exact_keys(
        obj,
        &[
            "version",
            "product",
            "host_id",
            "seat",
            "vm_id",
            "machine_id_hash",
            "device_public_key",
            "payload_key_id",
            "wrapped_key",
        ],
    )?;
    let wrapped = obj
        .get("wrapped_key")
        .and_then(|v| v.as_object())
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    exact_keys(
        wrapped,
        &["ephemeral_public_key", "nonce", "ciphertext", "tag"],
    )?;

    let version = obj.get("version").and_then(|v| v.as_u64());
    let product = obj.get("product").and_then(|v| v.as_str());
    let host_id = obj.get("host_id").and_then(|v| v.as_str()).unwrap_or("");
    let vm_id = obj.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
    let machine_id_hash = obj
        .get("machine_id_hash")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let device_public_key = obj
        .get("device_public_key")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let payload_key_id = obj
        .get("payload_key_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let seat = obj
        .get("seat")
        .and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&s| s >= 1)
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;

    if version != Some(1) || product != Some("crag-v2") {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    if host_id != entitlement.host_id
        || vm_id != device.vm_id
        || machine_id_hash != device.machine_id_hash
        || device_public_key != device.public_key
    {
        return Err(CragLicenseVerdict::denied("license_binding_mismatch"));
    }
    if let SlotLimit::Count(limit) = entitlement.slot_limit {
        if seat > limit {
            return Err(CragLicenseVerdict::denied("license_crag_host_over_quota"));
        }
    }
    if entitlement.version == 2 {
        let permit_digest = sha256_hex(trimmed.as_bytes());
        let listed = entitlement
            .roster
            .iter()
            .any(|e| e.seat == seat && e.permit_sha256 == permit_digest);
        if !listed {
            return Err(CragLicenseVerdict::denied("license_binding_mismatch"));
        }
    }
    if !is_lower_hex_64(payload_key_id) {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    if payload_key_id != authority.payload_key_id {
        return Err(CragLicenseVerdict::denied("license_payload_key_mismatch"));
    }
    unwrap_device_key(wrapped, device, &authority.payload_key_id)?;
    Ok(CragLicenseVerdict::Allowed)
}

#[derive(Clone)]
struct CachedTrustEntry {
    fingerprint: String,
    authority: CragAuthority,
}

#[derive(Default)]
struct TrustCacheState {
    entries: HashMap<PathBuf, CachedTrustEntry>,
    order: VecDeque<PathBuf>,
}

/// Concrete `CragLicenseVerifier` implementing fail-closed local CRAG v2 package trust +
/// `CRAGL1` / `CRAGU1` / `CRAGS1`+`CRAGH1|H2` verification with bounded LRU package caching.
pub struct LocalCragLicenseVerifier {
    fixed_authority: Option<CragAuthority>,
    expected_issuer_id: Option<String>,
    expected_payload_key_id: Option<String>,
    host_machine_id_file: Option<PathBuf>,
    trust_cache: RwLock<TrustCacheState>,
}

impl Default for LocalCragLicenseVerifier {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalCragLicenseVerifier {
    pub fn new() -> Self {
        Self {
            fixed_authority: None,
            expected_issuer_id: None,
            expected_payload_key_id: None,
            host_machine_id_file: None,
            trust_cache: RwLock::new(TrustCacheState::default()),
        }
    }

    /// Pin expected issuer public key ID (e.g. `CRAG_DEFAULT_ISSUER_PUBLIC_KEY_ID`)
    /// and optional payload key ID (`CRAG_DEFAULT_PAYLOAD_KEY_ID`). Zero key rotation.
    pub fn with_pinned_identity(
        expected_issuer_id: impl Into<String>,
        expected_payload_key_id: Option<String>,
    ) -> Self {
        Self {
            fixed_authority: None,
            expected_issuer_id: Some(expected_issuer_id.into()),
            expected_payload_key_id,
            host_machine_id_file: None,
            trust_cache: RwLock::new(TrustCacheState::default()),
        }
    }

    /// Use a pre-validated fixed `CragAuthority` (skipping on-disk package tree hashing).
    pub fn with_fixed_authority(authority: CragAuthority) -> Self {
        Self {
            fixed_authority: Some(authority),
            expected_issuer_id: None,
            expected_payload_key_id: None,
            host_machine_id_file: None,
            trust_cache: RwLock::new(TrustCacheState::default()),
        }
    }

    /// Override host machine-id file path (defaults to `/run/crag-host-machine-id` when checking host subscriptions).
    pub fn with_host_machine_id_file(mut self, path: PathBuf) -> Self {
        self.host_machine_id_file = Some(path);
        self
    }

    fn resolve_authority(
        &self,
        project_root: &Path,
        vm: &VmRuntimeRecord,
    ) -> Result<CragAuthority, CragLicenseVerdict> {
        if let Some(ref fixed) = self.fixed_authority {
            self.check_pinned_ids(fixed)?;
            return Ok(fixed.clone());
        }
        let installed = installed_crag_v2_root(project_root, &vm.vm_id);
        let (pkg_root, use_installed) = if let Some(inst) = installed {
            (inst, true)
        } else {
            let shared = crag_v2_package_root(project_root)
                .ok_or_else(|| CragLicenseVerdict::denied("license_unconfigured"))?;
            (shared, false)
        };
        let root_meta = fs::symlink_metadata(&pkg_root)
            .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            return Err(CragLicenseVerdict::denied("license_unconfigured"));
        }
        let canonical = fs::canonicalize(&pkg_root)
            .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;
        let fp = package_tree_fingerprint(&canonical)
            .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;

        if let Ok(guard) = self.trust_cache.read() {
            if let Some(cached) = guard.entries.get(&canonical) {
                if cached.fingerprint == fp {
                    if use_installed
                        && !matches_factory_or_payload_issuer(
                            project_root,
                            &cached.authority.issuer_id,
                        )
                    {
                        return Err(CragLicenseVerdict::denied("license_unconfigured"));
                    }
                    self.check_pinned_ids(&cached.authority)?;
                    return Ok(cached.authority.clone());
                }
            }
        }

        let authority = verify_package_tree(&canonical)?;
        if use_installed && !matches_factory_or_payload_issuer(project_root, &authority.issuer_id) {
            return Err(CragLicenseVerdict::denied("license_unconfigured"));
        }
        self.check_pinned_ids(&authority)?;
        // Reject TOCTOU modification during verification.
        let fp_after = package_tree_fingerprint(&canonical)
            .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;
        if fp_after != fp {
            return Err(CragLicenseVerdict::denied("license_unconfigured"));
        }

        if let Ok(mut guard) = self.trust_cache.write() {
            if !guard.entries.contains_key(&canonical) {
                if guard.entries.len() >= MAX_TRUST_ROOTS {
                    if let Some(evicted) = guard.order.pop_front() {
                        guard.entries.remove(&evicted);
                    }
                }
                guard.order.push_back(canonical.clone());
            }
            guard.entries.insert(
                canonical,
                CachedTrustEntry {
                    fingerprint: fp,
                    authority: authority.clone(),
                },
            );
        }
        Ok(authority)
    }

    fn check_pinned_ids(&self, authority: &CragAuthority) -> Result<(), CragLicenseVerdict> {
        if let Some(ref exp_issuer) = self.expected_issuer_id {
            if &authority.issuer_id != exp_issuer {
                return Err(CragLicenseVerdict::denied("license_unconfigured"));
            }
        }
        if let Some(ref exp_payload) = self.expected_payload_key_id {
            if &authority.payload_key_id != exp_payload {
                return Err(CragLicenseVerdict::denied("license_payload_key_mismatch"));
            }
        }
        Ok(())
    }

    fn check_slot_inner(
        &self,
        project_root: &Path,
        vm: &VmRuntimeRecord,
        now_sec: i64,
    ) -> Result<CragLicenseVerdict, CragLicenseVerdict> {
        if !vm.dataplane.eq_ignore_ascii_case("crag") {
            return Ok(CragLicenseVerdict::Allowed);
        }
        if !is_valid_vm_id(&vm.vm_id) {
            return Err(CragLicenseVerdict::denied("license_unconfigured"));
        }

        let authority = self.resolve_authority(project_root, vm)?;
        let license_dir = slot_license_dir(project_root, vm)?;
        let stored = read_optional_registration(&license_dir)?;

        // 1. Host subscription (`CRAGS1.`)
        if stored == "CRAGS1" || stored.starts_with("CRAGS1.") {
            let device = load_verified_device(project_root, vm, &license_dir)?;
            let pub_dir = crag_subscription_public_dir(project_root);
            let host_id = read_regular_text(&pub_dir.join("host_id"), 65)?
                .trim()
                .to_owned();
            if !is_lower_hex_64(&host_id) {
                return Err(CragLicenseVerdict::denied("license_invalid"));
            }
            verify_host_identity_binding(&pub_dir, &host_id, self.host_machine_id_file.as_deref())?;
            let entitlement_code = read_regular_text(
                &pub_dir.join("entitlement.code"),
                MAX_CRAG_HOST_ENTITLEMENT_BYTES as u64 + 1,
            )?
            .trim()
            .to_owned();
            return Ok(verify_crag_slot_permit(
                &stored,
                &entitlement_code,
                &host_id,
                &device,
                &authority,
                now_sec,
            ));
        }

        // 2. Slot-local universal grant (`CRAGU1.`)
        if stored.starts_with("CRAGU1.") {
            let verdict = verify_crag_universal(&stored, &authority, now_sec);
            if verdict.is_allowed() {
                return Ok(verdict);
            }
            if let Some(shared_verdict) = try_shared_universal(project_root, &authority, now_sec)? {
                return Ok(shared_verdict);
            }
            return Ok(verdict);
        }

        // 3. Shared installation universal grant (`CRAGU1.`) when slot has no `CRAGL1.`
        if !stored.starts_with("CRAGL1.") {
            if let Some(shared_verdict) = try_shared_universal(project_root, &authority, now_sec)? {
                return Ok(shared_verdict);
            }
        }

        // 4. Missing registration
        if stored.is_empty() {
            return Ok(CragLicenseVerdict::denied("license_required"));
        }

        // 5. Device-bound registration (`CRAGL1.`)
        let device = load_verified_device(project_root, vm, &license_dir)?;
        Ok(verify_crag_registration(
            &stored, &device, &authority, now_sec,
        ))
    }
}

impl CragLicenseVerifier for LocalCragLicenseVerifier {
    fn check_slot(
        &self,
        project_root: &Path,
        vm: &VmRuntimeRecord,
        now_sec: i64,
    ) -> CragLicenseVerdict {
        match self.check_slot_inner(project_root, vm, now_sec) {
            Ok(v) => v,
            Err(denied) => denied,
        }
    }
}

fn is_drvfs_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    bytes.len() >= 6
        && &bytes[..5] == b"/mnt/"
        && bytes[5].is_ascii_alphabetic()
        && (bytes.len() == 6 || bytes[6] == b'/')
}

fn slot_license_dir(
    project_root: &Path,
    vm: &VmRuntimeRecord,
) -> Result<PathBuf, CragLicenseVerdict> {
    let run_dir = if let Ok(env_root) = std::env::var("KIN_SLOT_RUN_ROOT") {
        let trimmed = env_root.trim();
        if !trimmed.is_empty() {
            PathBuf::from(trimmed).join(vm.vm_id.as_str())
        } else {
            default_slot_run_dir(project_root, vm)
        }
    } else {
        default_slot_run_dir(project_root, vm)
    };
    let dir = run_dir.join("crag-license");
    if is_drvfs_path(&dir) {
        return Err(CragLicenseVerdict::denied("license_unconfigured"));
    }
    Ok(dir)
}

fn default_slot_run_dir(project_root: &Path, vm: &VmRuntimeRecord) -> PathBuf {
    // The token file lives in the slot's run dir (`worker_run_dir`, as JS `workerPaths`
    // resolves it). A cluster-node slot's kernel socket is a relay under
    // `data/cluster/<node>/slots/<id>/`, which holds no `crag-license`.
    if let Some(ref token) = vm.worker_token_file {
        if let Some(parent) = token.parent() {
            if !parent.as_os_str().is_empty() {
                return parent.to_path_buf();
            }
        }
    }
    if let Some(ref sock) = vm.kernel_socket {
        if let Some(parent) = sock.parent() {
            return parent.to_path_buf();
        }
    }
    project_root.join("vms").join(vm.vm_id.as_str()).join("run")
}

fn crag_universal_dir(project_root: &Path) -> PathBuf {
    if let Ok(env_root) = std::env::var("KIN_SLOT_RUN_ROOT") {
        let trimmed = env_root.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("crag-universal");
        }
    }
    project_root.join("run").join("crag-universal")
}

fn crag_subscription_public_dir(project_root: &Path) -> PathBuf {
    if let Ok(data_dir) = std::env::var("KIN_DATA_DIR") {
        let trimmed = data_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed)
                .join("crag-subscription")
                .join("public");
        }
    }
    project_root
        .join("src")
        .join("data")
        .join("crag-subscription")
        .join("public")
}

fn check_private_dir(dir: &Path) -> Result<(), CragLicenseVerdict> {
    if is_drvfs_path(dir) {
        return Err(CragLicenseVerdict::denied("license_unconfigured"));
    }
    let meta =
        fs::symlink_metadata(dir).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    let canonical =
        fs::canonicalize(dir).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    if is_drvfs_path(&canonical) {
        return Err(CragLicenseVerdict::denied("license_unconfigured"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.mode() & 0o777) != 0o700 {
            return Err(CragLicenseVerdict::denied("license_invalid"));
        }
    }
    Ok(())
}

fn read_private_file(file: &Path) -> Result<String, CragLicenseVerdict> {
    let parent = file
        .parent()
        .ok_or_else(|| CragLicenseVerdict::denied("license_invalid"))?;
    check_private_dir(parent)?;
    let meta =
        fs::symlink_metadata(file).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_PRIVATE_FILE_BYTES {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let dir_meta =
            fs::metadata(parent).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
        if (meta.mode() & 0o777) != 0o600 || meta.uid() != dir_meta.uid() {
            return Err(CragLicenseVerdict::denied("license_invalid"));
        }
    }
    fs::read_to_string(file).map_err(|_| CragLicenseVerdict::denied("license_invalid"))
}

fn read_regular_text(file: &Path, max_bytes: u64) -> Result<String, CragLicenseVerdict> {
    let meta =
        fs::symlink_metadata(file).map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max_bytes {
        return Err(CragLicenseVerdict::denied("license_invalid"));
    }
    fs::read_to_string(file).map_err(|_| CragLicenseVerdict::denied("license_invalid"))
}

fn read_optional_registration(dir: &Path) -> Result<String, CragLicenseVerdict> {
    let file = dir.join("registration.code");
    match fs::symlink_metadata(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(_) => Err(CragLicenseVerdict::denied("license_invalid")),
        Ok(_) => Ok(read_private_file(&file)?.trim().to_owned()),
    }
}

fn try_shared_universal(
    project_root: &Path,
    authority: &CragAuthority,
    now_sec: i64,
) -> Result<Option<CragLicenseVerdict>, CragLicenseVerdict> {
    let udir = crag_universal_dir(project_root);
    let stored = read_optional_registration(&udir)?;
    if !stored.starts_with("CRAGU1.") {
        return Ok(None);
    }
    let verdict = verify_crag_universal(&stored, authority, now_sec);
    // Match `sharedUniversalLicense` (#1263): ignore payload key mismatch on shared grant
    // so unbound slots report `license_required` instead of inheriting another payload's mismatch.
    if verdict.code() == Some("license_payload_key_mismatch") {
        return Ok(None);
    }
    Ok(Some(verdict))
}

fn is_kvm_runtime_type(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.eq_ignore_ascii_case("kvm")
        || trimmed.eq_ignore_ascii_case("qemu")
        || trimmed.eq_ignore_ascii_case("libvirt")
}

fn normalize_guest_machine_id(raw: &str) -> Option<String> {
    let norm = raw.trim().replace('-', "").to_ascii_lowercase();
    if norm.len() == 32 && norm.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(norm)
    } else {
        None
    }
}

/// Read `(is_kvm, guest_machine_id)` from `vms/<vm_id>.json` without following symlinks,
/// matching `isKvmRuntime` (`runtime-kind.mjs`) and `kvmGuestId` (`crag-license.mjs`).
fn read_slot_vm_meta(project_root: &Path, vm_id: &str) -> (bool, Option<String>) {
    let vm_json = project_root.join("vms").join(format!("{vm_id}.json"));
    let Ok(meta) = fs::symlink_metadata(&vm_json) else {
        return (false, None);
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 512 * 1024 {
        return (false, None);
    }
    let Ok(text) = fs::read_to_string(&vm_json) else {
        return (false, None);
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (false, None);
    };
    let is_kvm = val
        .get("runtime")
        .and_then(|r| r.get("type"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            val.get("runtime_type")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .is_some_and(is_kvm_runtime_type);
    let guest_mid = val
        .get("fingerprint")
        .and_then(|f| f.get("guest_machine_id"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            val.get("machine_profile")
                .and_then(|m| m.get("guest_machine_id"))
                .and_then(|v| v.as_str())
        })
        .map(|s| s.trim().replace('-', "").to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    (is_kvm, guest_mid)
}

fn load_verified_device(
    project_root: &Path,
    vm: &VmRuntimeRecord,
    license_dir: &Path,
) -> Result<CragDeviceRecord, CragLicenseVerdict> {
    let machine_file = project_root
        .join("vms")
        .join(vm.vm_id.as_str())
        .join("machine-id");
    let raw_machine = fs::read_to_string(&machine_file)
        .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;
    let machine = raw_machine.trim();
    if machine.len() != 32 || !machine.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CragLicenseVerdict::denied("license_unconfigured"));
    }
    let (disk_is_kvm, disk_guest_mid) = read_slot_vm_meta(project_root, vm.vm_id.as_str());
    // Parity with `deviceContext` in `src/lib/vm/crag-license.mjs:246-260`:
    // Docker slots bind `vms/<id>/machine-id` directly into `/etc/machine-id` and only verify
    // `machine-id` against `device.json.machine_id_hash`. Only KVM guests cross-check
    // `fingerprint.guest_machine_id` (falling back to legacy 32-hex `fingerprint_machine_id`).
    if vm.is_kvm || disk_is_kvm {
        let candidate_guest = vm
            .guest_machine_id
            .as_deref()
            .map(|s| s.trim().replace('-', "").to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .or(disk_guest_mid)
            .or_else(|| {
                vm.fingerprint_machine_id
                    .as_deref()
                    .and_then(normalize_guest_machine_id)
            });
        match candidate_guest {
            Some(guest_mid) if guest_mid == machine.to_ascii_lowercase() => {}
            Some(_) => return Err(CragLicenseVerdict::denied("license_binding_mismatch")),
            None => return Err(CragLicenseVerdict::denied("license_unconfigured")),
        }
    }
    let expected_hash = sha256_hex(machine.as_bytes());

    let device_text = read_private_file(&license_dir.join("device.json"))?;
    let device: CragDeviceRecord = serde_json::from_str(&device_text)
        .map_err(|_| CragLicenseVerdict::denied("license_invalid"))?;
    if device.version != 1
        || device.product != "crag-v2"
        || device.vm_id != vm.vm_id.as_str()
        || device.machine_id_hash != expected_hash
    {
        return Err(CragLicenseVerdict::denied("license_binding_mismatch"));
    }
    verify_device_keypair(&device)?;
    Ok(device)
}

fn target_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    }
}

fn installed_crag_v2_root(project_root: &Path, vm_id: &str) -> Option<PathBuf> {
    let dir = project_root
        .join("vms")
        .join(vm_id)
        .join("cli-home")
        .join("crag-v2");
    dir.join("manifest.json").is_file().then_some(dir)
}

fn crag_v2_package_root(project_root: &Path) -> Option<PathBuf> {
    if let Ok(env_root) = std::env::var("KIN_CRAG_V2_ROOT") {
        let trimmed = env_root.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.join("manifest.json").is_file() {
                return Some(p);
            }
        }
    }
    let arch = target_arch();
    let base = project_root
        .join("share")
        .join("crag")
        .join("kernels")
        .join("v2");
    let pointer = base.join(format!("current-{arch}.json"));
    if let Ok(meta) = fs::symlink_metadata(&pointer) {
        if meta.is_file() && meta.len() <= 4096 {
            if let Ok(text) = fs::read_to_string(&pointer) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(rel) = v.get("package").and_then(|x| x.as_str()) {
                        let cand = base.join(rel);
                        if cand.join("manifest.json").is_file() {
                            return Some(cand);
                        }
                    }
                }
            }
        }
    }
    let staged = base.join(arch);
    staged.join("manifest.json").is_file().then_some(staged)
}

fn matches_factory_or_payload_issuer(project_root: &Path, issuer_id: &str) -> bool {
    let arch = target_arch();
    let factory_pem = project_root
        .join("share")
        .join("crag")
        .join("kernels")
        .join("v2")
        .join(arch)
        .join("crag-license-public.pem");
    if let Ok(pem) = fs::read_to_string(&factory_pem) {
        if let Ok((_, _, factory_issuer)) = parse_ed25519_public_key_pem(&pem) {
            return factory_issuer == issuer_id;
        }
        return false;
    }
    if let Ok(text) = fs::read_to_string(project_root.join("deploy").join("payload.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(pinned) = v
                .get("crag_authorization")
                .and_then(|c| c.get("issuer_public_key_id"))
                .and_then(|s| s.as_str())
            {
                return pinned == issuer_id;
            }
        }
    }
    false
}

fn package_tree_fingerprint(root: &Path) -> Result<String, std::io::Error> {
    let mut rows = Vec::new();
    visit_tree(root, "", &mut rows)?;
    Ok(rows.join("\n"))
}

fn visit_tree(dir: &Path, rel: &str, rows: &mut Vec<String>) -> Result<(), std::io::Error> {
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || (!meta.is_dir() && !meta.is_file()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid entry",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        rows.push(format!(
            "{rel}|{}|{}|{}|{}|{}|{}|{}|{}",
            meta.dev(),
            meta.ino(),
            meta.mode(),
            meta.uid(),
            meta.gid(),
            meta.size(),
            meta.mtime_nsec(),
            meta.ctime_nsec()
        ));
    }
    #[cfg(not(unix))]
    {
        rows.push(format!("{rel}|{}", meta.len()));
    }
    if meta.is_dir() {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            names.push(name);
        }
        names.sort();
        for name in names {
            let next_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            visit_tree(&dir.join(&name), &next_rel, rows)?;
        }
    }
    Ok(())
}

fn verify_package_tree(root: &Path) -> Result<CragAuthority, CragLicenseVerdict> {
    let manifest_text = fs::read_to_string(root.join("manifest.json"))
        .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest_text)
        .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;
    let obj = manifest
        .as_object()
        .ok_or_else(|| CragLicenseVerdict::denied("license_unconfigured"))?;

    if obj.get("family").and_then(|v| v.as_str()) != Some("crag")
        || obj.get("version").and_then(|v| v.as_str()) != Some("v2")
        || obj.get("encrypted").and_then(|v| v.as_bool()) != Some(true)
        || obj.get("runtime").and_then(|v| v.as_str()) != Some("native")
        || obj.get("entrypoint").and_then(|v| v.as_str()) != Some("crag-v2")
    {
        return Err(CragLicenseVerdict::denied("license_unconfigured"));
    }

    let sha_map = obj
        .get("sha256")
        .and_then(|v| v.as_object())
        .ok_or_else(|| CragLicenseVerdict::denied("license_unconfigured"))?;

    // Collect all files under root (excluding manifest.json) and verify exact membership + SHA-256.
    let mut present = Vec::new();
    collect_files(root, "", &mut present)
        .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;
    let present_set: HashSet<String> = present
        .into_iter()
        .filter(|rel| rel != "manifest.json")
        .collect();

    if present_set.len() != sha_map.len() {
        return Err(CragLicenseVerdict::denied("license_unconfigured"));
    }
    for (rel, expected_val) in sha_map {
        let Some(expected_hex) = expected_val.as_str().filter(|s| is_lower_hex_64(s)) else {
            return Err(CragLicenseVerdict::denied("license_unconfigured"));
        };
        if rel.contains('\\')
            || rel.contains('\0')
            || rel.contains(':')
            || rel
                .split('/')
                .any(|p| p.is_empty() || p == "." || p == "..")
            || !present_set.contains(rel)
        {
            return Err(CragLicenseVerdict::denied("license_unconfigured"));
        }
        let body = fs::read(root.join(rel))
            .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;
        if sha256_hex(&body) != expected_hex {
            return Err(CragLicenseVerdict::denied("license_unconfigured"));
        }
    }

    let pem = fs::read_to_string(root.join("crag-license-public.pem"))
        .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;
    let (raw_pub, vk, issuer_id) = parse_ed25519_public_key_pem(&pem)?;

    let auth = obj
        .get("authorization")
        .and_then(|v| v.as_object())
        .ok_or_else(|| CragLicenseVerdict::denied("license_unconfigured"))?;
    let payload = obj
        .get("payload")
        .and_then(|v| v.as_object())
        .ok_or_else(|| CragLicenseVerdict::denied("license_unconfigured"))?;

    let auth_pub_bytes = decode_license_bytes(
        auth.get("public_key")
            .and_then(|v| v.as_str())
            .ok_or_else(|| CragLicenseVerdict::denied("license_unconfigured"))?,
        Some(32),
    )
    .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;
    if auth.get("scheme").and_then(|v| v.as_str()) != Some("ed25519-x25519-v1")
        || auth.get("product").and_then(|v| v.as_str()) != Some("crag-v2")
        || auth_pub_bytes.as_slice() != raw_pub
        || auth.get("public_key_id").and_then(|v| v.as_str()) != Some(issuer_id.as_str())
    {
        return Err(CragLicenseVerdict::denied("license_unconfigured"));
    }

    let payload_path = payload.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let format = payload.get("format").and_then(|v| v.as_str()).unwrap_or("");
    let algorithm = payload
        .get("algorithm")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let key_id = payload.get("key_id").and_then(|v| v.as_str()).unwrap_or("");
    let plaintext_sha256 = payload
        .get("plaintext_sha256")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let ciphertext_sha256 = payload
        .get("ciphertext_sha256")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let payload_sig = payload
        .get("signature")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if payload_path != "crag-v2.payload.enc"
        || format != "CRAGV2E1"
        || algorithm != "aes-256-gcm"
        || !is_lower_hex_64(key_id)
        || !is_lower_hex_64(plaintext_sha256)
        || !is_lower_hex_64(ciphertext_sha256)
        || sha_map.get(payload_path).and_then(|v| v.as_str()) != Some(ciphertext_sha256)
    {
        return Err(CragLicenseVerdict::denied("license_unconfigured"));
    }

    let enc_bytes = fs::read(root.join(payload_path))
        .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;
    if enc_bytes.len() <= 36 || &enc_bytes[..8] != b"CRAGV2E1" {
        return Err(CragLicenseVerdict::denied("license_unconfigured"));
    }

    // Exact canonical key order matching `wrap-cli-runtime.mjs:557-568`.
    let signed_json = format!(
        r#"{{"product":"crag-v2","format":"{format}","algorithm":"{algorithm}","key_id":"{key_id}","plaintext_sha256":"{plaintext_sha256}","ciphertext_sha256":"{ciphertext_sha256}"}}"#
    );
    verify_ed25519_domain(
        &vk,
        CRAG_PAYLOAD_SIGNING_DOMAIN,
        signed_json.as_bytes(),
        payload_sig,
    )
    .map_err(|_| CragLicenseVerdict::denied("license_unconfigured"))?;

    Ok(CragAuthority {
        public_key: vk,
        raw_public_key: raw_pub,
        issuer_id,
        payload_key_id: key_id.to_owned(),
    })
}

fn collect_files(dir: &Path, prefix: &str, out: &mut Vec<String>) -> Result<(), std::io::Error> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let abs = dir.join(&name);
        let meta = fs::symlink_metadata(&abs)?;
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "symlink",
            ));
        }
        if meta.is_dir() {
            collect_files(&abs, &rel, out)?;
        } else if meta.is_file() {
            out.push(rel);
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "non-regular",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    // Exact vectors generated by Node.js (`src/lib/vm/crag-license.mjs` + `crag-subscription.mjs`).
    const VEC_ED_PUB_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA0EqyMnQrtKs6E2i9RhXk5tAiSrcaAWuvhSCjMsl3hzc=\n-----END PUBLIC KEY-----\n";
    const VEC_ISSUER_ID: &str = "10ba682c8ad13513971e8b56881aab8bd702bb807796eca81932c735a94d6e6d";
    const VEC_KEY_ID: &str = "bb391415c05e39d77ca17381d3be3f7d0cd5e5332e5a579311adaa0aa62106e9";
    const VEC_MACHINE_ID_HASH: &str =
        "ff25d2389ab7917a77cc0c3546331401054d53cb7b2edeedb7b4e7742bb5286d";
    const VEC_DEV_PRIV_B64: &str = "IiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiI";
    const VEC_DEV_PUB_B64: &str = "D6poTtKIZ7l_Smot7l34zpdOdrcBjj8iocTPJnhXDyA";
    const VEC_CRAGL1: &str = "CRAGL1.eyJ2ZXJzaW9uIjoxLCJwcm9kdWN0IjoiY3JhZy12MiIsImxpY2Vuc2VfaWQiOiJsaWMtdmVjdG9yLTEiLCJ2bV9pZCI6InZtLTEzIiwibWFjaGluZV9pZF9oYXNoIjoiZmYyNWQyMzg5YWI3OTE3YTc3Y2MwYzM1NDYzMzE0MDEwNTRkNTNjYjdiMmVkZWVkYjdiNGU3NzQyYmI1Mjg2ZCIsImRldmljZV9wdWJsaWNfa2V5IjoiRDZwb1R0S0laN2xfU21vdDdsMzR6cGRPZHJjQmpqOGlvY1RQSm5oWER5QSIsImlzc3VlZF9hdCI6MTcwNjcwNDQ5Niwibm90X2JlZm9yZSI6MTcwNjcwNDQ5NiwiZXhwaXJlc19hdCI6MTcwOTIxMDA5NiwidGVybSI6IjFtIiwicGF5bG9hZF9rZXlfaWQiOiJiYjM5MTQxNWMwNWUzOWQ3N2NhMTczODFkM2JlM2Y3ZDBjZDVlNTMzMmU1YTU3OTMxMWFkYWEwYWE2MjEwNmU5Iiwid3JhcHBlZF9rZXkiOnsiZXBoZW1lcmFsX3B1YmxpY19rZXkiOiJldzFIMlRRbi1ERVJZSGdjZkhNXzJKLUlsd3J2U1EyS29PNFpwTXVLR3hRIiwibm9uY2UiOiJWVlZWVlZWVlZWVlZWVlZWIiwiY2lwaGVydGV4dCI6InAwa2I5YnBwZU04NWpoRXNrYXhwUFNmMGJDekNKanpQQ2hLWEY2SUoxVUEiLCJ0YWciOiIyMlVVZlNXQ2lzeUZfRzlHOWZVMVR3In19.gNWXs8ij2AcJ7tqJmaFSvlbgKvXRt1fnNkpk2XmVHgRDXk_D6r2narwzdpcpcJHqDcdq6Tx3QeMOVC1PTwHkDw";
    const VEC_CRAGU1: &str = "CRAGU1.eyJ2ZXJzaW9uIjoxLCJwcm9kdWN0IjoiY3JhZy12MiIsImxpY2Vuc2VfaWQiOiIxMjM0NTY3OC0xMjM0LTQxMjMtODEyMy0xMjM0NTY3ODlhYmMiLCJpc3N1ZWRfYXQiOjE3MDY3MDQ0OTYsIm5vdF9iZWZvcmUiOjE3MDY3MDQ0OTYsImV4cGlyZXNfYXQiOjE3MDkyMTAwOTYsInRlcm0iOiIxbSIsInBheWxvYWRfa2V5X2lkIjoiYmIzOTE0MTVjMDVlMzlkNzdjYTE3MzgxZDNiZTNmN2QwY2Q1ZTUzMzJlNWE1NzkzMTFhZGFhMGFhNjIxMDZlOSIsIndyYXBwZWRfa2V5Ijp7Im5vbmNlIjoiZDNkM2QzZDNkM2QzZDNkMyIsImNpcGhlcnRleHQiOiJtVTd2RDRQajAxR2Nvb0dKMnh2Y1JrMDZMbFY4UkY3U0QtYXVjV0ZiOTJjIiwidGFnIjoiSS00YlZtT3ViLWRmWlFsNDI0Y2tkdyJ9fQ.GSKdWspAMPIMGIqyEA1CjzzfHugVTrqEeWqLzBHcXl6j2Bc1oMdlYLZtsAYkpV-L2o9z3YsTDh3kpSvJV595Bg.ZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmY";
    const VEC_HOST_RAW: &str = "11223344556677889900aabbccddeeff";
    const VEC_HOST_ID: &str = "12772882cab1bfca33cd336e391e8c431225a856f75cfd2a7c6412169ecac541";
    const VEC_CRAGS1: &str = "CRAGS1.eyJ2ZXJzaW9uIjoxLCJwcm9kdWN0IjoiY3JhZy12MiIsImhvc3RfaWQiOiIxMjc3Mjg4MmNhYjFiZmNhMzNjZDMzNmUzOTFlOGM0MzEyMjVhODU2Zjc1Y2ZkMmE3YzY0MTIxNjllY2FjNTQxIiwic2VhdCI6MSwidm1faWQiOiJ2bS0xMyIsIm1hY2hpbmVfaWRfaGFzaCI6ImZmMjVkMjM4OWFiNzkxN2E3N2NjMGMzNTQ2MzMxNDAxMDU0ZDUzY2I3YjJlZGVlZGI3YjRlNzc0MmJiNTI4NmQiLCJkZXZpY2VfcHVibGljX2tleSI6IkQ2cG9UdEtJWjdsX1Ntb3Q3bDM0enBkT2RyY0Jqajhpb2NUUEpuaFhEeUEiLCJwYXlsb2FkX2tleV9pZCI6ImJiMzkxNDE1YzA1ZTM5ZDc3Y2ExNzM4MWQzYmUzZjdkMGNkNWU1MzMyZTVhNTc5MzExYWRhYTBhYTYyMTA2ZTkiLCJ3cmFwcGVkX2tleSI6eyJlcGhlbWVyYWxfcHVibGljX2tleSI6ImV3MUgyVFFuLURFUllIZ2NmSE1fMkotSWx3cnZTUTJLb080WnBNdUtHeFEiLCJub25jZSI6IlZWVlZWVlZWVlZWVlZWVlYiLCJjaXBoZXJ0ZXh0IjoicDBrYjlicHBlTTg1amhFc2theHBQU2YwYkN6Q0pqelBDaEtYRjZJSjFVQSIsInRhZyI6IjIyVVVmU1dDaXN5Rl9HOUc5ZlUxVHcifX0.n31xkDFN_wMLP1jNMvP-f1zZQMxz9q_HoYu_tY_eqYZuH3capH2wPr1sgTjZwi_PCSl-G56xQfcfSQ4_-_YNCA";
    const VEC_CRAGH2: &str = "CRAGH2.eyJ2ZXJzaW9uIjoyLCJwcm9kdWN0IjoiY3JhZy12MiIsImhvc3RfaWQiOiIxMjc3Mjg4MmNhYjFiZmNhMzNjZDMzNmUzOTFlOGM0MzEyMjVhODU2Zjc1Y2ZkMmE3YzY0MTIxNjllY2FjNTQxIiwicmV2aXNpb24iOjEsImlzc3VlZF9hdCI6MTcwNjcwNDQ5NiwiZXhwaXJlc19hdCI6MTcwOTIxMDA5Niwic2xvdF9saW1pdCI6Miwicm9zdGVyIjpbeyJzZWF0IjoxLCJwZXJtaXRfc2hhMjU2IjoiNWU1YjEzYWIxYThkM2JlYmQxOThhYWU0NzQ0ZmUwMDA2Y2RhYTMyMzc3MmM1MTQyNTEyNDFmN2M1ZmYwOWI0MSJ9XX0.GeAxGfjAqQsbHqlNbTG5khqZe3EJ7ueYNWendXvN2uCza1AowRiwaeoy1LMZWofGM72XVZMjvA5Mc-_DTosPCg";
    const VEC_ISSUED_AT: i64 = 1_706_704_496; // 2024-01-31T12:34:56Z
    const VEC_EXPIRES_AT: i64 = 1_709_210_096; // 2024-02-29T12:34:56Z

    fn vec_authority() -> CragAuthority {
        let auth = CragAuthority::from_pem_and_key_id(VEC_ED_PUB_PEM, VEC_KEY_ID).unwrap();
        assert_eq!(auth.issuer_id, VEC_ISSUER_ID);
        auth
    }

    fn vec_device() -> CragDeviceRecord {
        CragDeviceRecord {
            version: 1,
            product: "crag-v2".to_owned(),
            vm_id: "vm-13".to_owned(),
            machine_id_hash: VEC_MACHINE_ID_HASH.to_owned(),
            private_key: VEC_DEV_PRIV_B64.to_owned(),
            public_key: VEC_DEV_PUB_B64.to_owned(),
        }
    }

    #[test]
    fn pinned_production_issuer_and_payload_ids_match_deploy_payload() {
        let auth = CragAuthority::pinned_default();
        assert_eq!(auth.issuer_id, CRAG_DEFAULT_ISSUER_PUBLIC_KEY_ID);
        assert!(auth.issuer_id.starts_with("9dbb4bc2"));
        assert_eq!(auth.payload_key_id, CRAG_DEFAULT_PAYLOAD_KEY_ID);
        assert!(auth.payload_key_id.starts_with("835451e2"));
    }

    #[test]
    fn node_vector_cragl1_verifies_and_enforces_utc_calendar_boundaries() {
        let auth = vec_authority();
        let dev = vec_device();
        assert_eq!(
            verify_crag_registration(VEC_CRAGL1, &dev, &auth, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );
        assert_eq!(
            verify_crag_registration(VEC_CRAGL1, &dev, &auth, VEC_EXPIRES_AT - 1),
            CragLicenseVerdict::Allowed
        );
        // Exact UTC expiry boundary -> fail closed
        assert_eq!(
            verify_crag_registration(VEC_CRAGL1, &dev, &auth, VEC_EXPIRES_AT).code(),
            Some("license_expired")
        );
        // Before issued_at -> fail closed
        assert_eq!(
            verify_crag_registration(VEC_CRAGL1, &dev, &auth, VEC_ISSUED_AT - 1).code(),
            Some("license_not_yet_valid")
        );
    }

    #[test]
    fn node_vector_cragu1_verifies_and_enforces_boundaries() {
        let auth = vec_authority();
        assert_eq!(
            verify_crag_universal(VEC_CRAGU1, &auth, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );
        assert_eq!(
            verify_crag_universal(VEC_CRAGU1, &auth, VEC_EXPIRES_AT).code(),
            Some("license_expired")
        );
        assert_eq!(
            verify_crag_universal(VEC_CRAGU1, &auth, VEC_ISSUED_AT - 1).code(),
            Some("license_not_yet_valid")
        );
    }

    #[test]
    fn node_vector_host_fingerprint_and_cragh2_crags1_verify() {
        let auth = vec_authority();
        let dev = vec_device();
        let derived = derive_host_id_from_raw(VEC_HOST_RAW).unwrap();
        assert_eq!(derived, VEC_HOST_ID);
        assert_eq!(
            verify_crag_slot_permit(VEC_CRAGS1, VEC_CRAGH2, &derived, &dev, &auth, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );
        // Wrong host fingerprint -> license_binding_mismatch
        let wrong_host = derive_host_id_from_raw("ffeeddccbbaa00998877665544332211").unwrap();
        assert_eq!(
            verify_crag_slot_permit(
                VEC_CRAGS1,
                VEC_CRAGH2,
                &wrong_host,
                &dev,
                &auth,
                VEC_ISSUED_AT
            )
            .code(),
            Some("license_binding_mismatch")
        );
    }

    #[test]
    fn fail_closed_one_rule_at_a_time_negative_cases() {
        let auth = vec_authority();
        let dev = vec_device();

        // 1. Bad signature (flipped last char of signature)
        let mut bad_sig = VEC_CRAGL1.to_owned();
        let replacement = if bad_sig.ends_with('w') { 'x' } else { 'w' };
        bad_sig.pop();
        bad_sig.push(replacement);
        assert_eq!(
            verify_crag_registration(&bad_sig, &dev, &auth, VEC_ISSUED_AT).code(),
            Some("license_invalid")
        );

        // 2. Wrong issuer public key (signed by different Ed25519 authority)
        let other_sk = SigningKey::from_bytes(&[0x99; 32]);
        let other_auth = CragAuthority {
            public_key: other_sk.verifying_key(),
            raw_public_key: other_sk.verifying_key().to_bytes(),
            issuer_id: sha256_hex(&other_sk.verifying_key().to_bytes()),
            payload_key_id: VEC_KEY_ID.to_owned(),
        };
        assert_eq!(
            verify_crag_registration(VEC_CRAGL1, &dev, &other_auth, VEC_ISSUED_AT).code(),
            Some("license_invalid")
        );

        // 3. Wrong payload key ID
        let mut wrong_key_auth = auth.clone();
        wrong_key_auth.payload_key_id = "0".repeat(64);
        assert_eq!(
            verify_crag_registration(VEC_CRAGL1, &dev, &wrong_key_auth, VEC_ISSUED_AT).code(),
            Some("license_payload_key_mismatch")
        );

        // 4. Wrong device / VM binding
        let mut wrong_vm_dev = dev.clone();
        wrong_vm_dev.vm_id = "vm-other".to_owned();
        assert_eq!(
            verify_crag_registration(VEC_CRAGL1, &wrong_vm_dev, &auth, VEC_ISSUED_AT).code(),
            Some("license_binding_mismatch")
        );

        let mut wrong_machine_dev = dev.clone();
        wrong_machine_dev.machine_id_hash = "0".repeat(64);
        assert_eq!(
            verify_crag_registration(VEC_CRAGL1, &wrong_machine_dev, &auth, VEC_ISSUED_AT).code(),
            Some("license_binding_mismatch")
        );

        // 5. Tampered payload (re-signed with valid issuer key but corrupted GCM auth tag)
        let sk = SigningKey::from_bytes(&[0x11; 32]);
        let parts: Vec<&str> = VEC_CRAGL1.split('.').collect();
        let raw = decode_license_bytes(parts[1], None).unwrap();
        let mut claims: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        claims["wrapped_key"]["tag"] = serde_json::Value::String(BASE64_URL.encode([0u8; 16]));
        let new_raw = serde_json::to_vec(&claims).unwrap();
        let mut msg = Vec::new();
        msg.extend_from_slice(CRAG_LICENSE_SIGNING_DOMAIN);
        msg.extend_from_slice(&new_raw);
        let new_sig = sk.sign(&msg);
        let tampered_tag_code = format!(
            "CRAGL1.{}.{}",
            BASE64_URL.encode(&new_raw),
            BASE64_URL.encode(new_sig.to_bytes())
        );
        assert_eq!(
            verify_crag_registration(&tampered_tag_code, &dev, &auth, VEC_ISSUED_AT).code(),
            Some("license_invalid")
        );

        // 6. Tampered expires_at (+1s off UTC calendar boundary, even if validly signed)
        let mut bad_exp: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        bad_exp["expires_at"] = serde_json::json!(VEC_EXPIRES_AT + 1);
        let bad_exp_raw = serde_json::to_vec(&bad_exp).unwrap();
        let mut bad_exp_msg = Vec::new();
        bad_exp_msg.extend_from_slice(CRAG_LICENSE_SIGNING_DOMAIN);
        bad_exp_msg.extend_from_slice(&bad_exp_raw);
        let bad_exp_sig = sk.sign(&bad_exp_msg);
        let bad_exp_code = format!(
            "CRAGL1.{}.{}",
            BASE64_URL.encode(&bad_exp_raw),
            BASE64_URL.encode(bad_exp_sig.to_bytes())
        );
        assert_eq!(
            verify_crag_registration(&bad_exp_code, &dev, &auth, VEC_ISSUED_AT).code(),
            Some("license_invalid")
        );
    }

    #[test]
    fn calendar_expiry_handles_leap_year_and_month_ends_matching_node_tests() {
        let cases = [
            ((2024, 1, 31, 12, 34, 56), "1m", (2024, 2, 29, 12, 34, 56)),
            ((2024, 2, 29, 12, 34, 56), "1y", (2025, 2, 28, 12, 34, 56)),
            ((2025, 8, 31, 12, 34, 56), "6m", (2026, 2, 28, 12, 34, 56)),
            ((2025, 11, 30, 0, 0, 0), "3m", (2026, 2, 28, 0, 0, 0)),
        ];
        for ((y1, m1, d1, h1, min1, s1), term, (y2, m2, d2, h2, min2, s2)) in cases {
            let start = Utc
                .with_ymd_and_hms(y1, m1, d1, h1, min1, s1)
                .unwrap()
                .timestamp();
            let end = Utc
                .with_ymd_and_hms(y2, m2, d2, h2, min2, s2)
                .unwrap()
                .timestamp();
            assert_eq!(calendar_expiry(start, term), Some(end));
        }
    }

    #[test]
    fn local_verifier_checks_filesystem_slot_and_rejects_bad_host_fingerprint() {
        let tmp =
            std::env::temp_dir().join(format!("gateway-risk-crag-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let vm_dir = tmp.join("vms").join("vm-13");
        let lic_dir = vm_dir.join("run").join("crag-license");
        fs::create_dir_all(&lic_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&lic_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(
            vm_dir.join("machine-id"),
            "a1b2c3d4e5f60718293a4b5c6d7e8f90\n",
        )
        .unwrap();
        let dev_path = lic_dir.join("device.json");
        let reg_path = lic_dir.join("registration.code");
        fs::write(&dev_path, serde_json::to_string(&vec_device()).unwrap()).unwrap();
        fs::write(&reg_path, format!("{VEC_CRAGL1}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dev_path, fs::Permissions::from_mode(0o600)).unwrap();
            fs::set_permissions(&reg_path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let verifier = LocalCragLicenseVerifier::with_fixed_authority(vec_authority());
        let mut vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-13"),
            dataplane: CompactString::const_new("wrap"),
            ..VmRuntimeRecord::default()
        };
        // Non-CRAG dataplane always allowed
        assert_eq!(
            verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );

        // CRAG dataplane with valid CRAGL1 -> Allowed
        vm.dataplane = CompactString::const_new("crag");
        assert_eq!(
            verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );

        // CRAG dataplane at UTC expiry -> license_expired
        assert_eq!(
            verifier.check_slot(&tmp, &vm, VEC_EXPIRES_AT).code(),
            Some("license_expired")
        );

        // Docker slot (`is_kvm = false`) skips fingerprint machine-id cross-check (Node SSOT parity).
        vm.fingerprint_machine_id =
            Some(CompactString::const_new("11111111111111111111111111111111"));
        assert_eq!(
            verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );
        // KVM slot (`is_kvm = true`) enforces guest machine-id binding.
        vm.is_kvm = true;
        assert_eq!(
            verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_binding_mismatch")
        );
        vm.guest_machine_id = Some(CompactString::const_new("a1b2c3d4e5f60718293a4b5c6d7e8f90"));
        assert_eq!(
            verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );
        vm.is_kvm = false;
        vm.guest_machine_id = None;
        vm.fingerprint_machine_id = None;

        // Host subscription with matching vs mismatched host machine-id file
        let pub_dir = tmp
            .join("src")
            .join("data")
            .join("crag-subscription")
            .join("public");
        fs::create_dir_all(&pub_dir).unwrap();
        fs::write(pub_dir.join("host_id"), format!("{VEC_HOST_ID}\n")).unwrap();
        fs::write(pub_dir.join("entitlement.code"), format!("{VEC_CRAGH2}\n")).unwrap();
        fs::write(&reg_path, format!("{VEC_CRAGS1}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&reg_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let host_mid_file = tmp.join("crag-host-machine-id");
        fs::write(&host_mid_file, format!("{VEC_HOST_RAW}\n")).unwrap();

        let sub_verifier = LocalCragLicenseVerifier::with_fixed_authority(vec_authority())
            .with_host_machine_id_file(host_mid_file.clone());
        assert_eq!(
            sub_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );

        // Corrupt host machine-id file -> license_binding_mismatch
        fs::write(&host_mid_file, "00112233445566778899aabbccddeeff\n").unwrap();
        assert_eq!(
            sub_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_binding_mismatch")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn package_tree_verification_cache_invalidation_pinned_ids_and_fail_closed_fs() {
        let tmp =
            std::env::temp_dir().join(format!("gateway-risk-pkg-tree-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);

        let arch = target_arch();
        let pkg_dir = tmp
            .join("share")
            .join("crag")
            .join("kernels")
            .join("v2")
            .join(arch);
        fs::create_dir_all(&pkg_dir).unwrap();

        let sk = SigningKey::from_bytes(&[0x11; 32]);
        let pub_raw = sk.verifying_key().to_bytes();
        let pub_b64 = BASE64_URL.encode(pub_raw);
        let issuer_id = sha256_hex(&pub_raw);
        assert_eq!(issuer_id, VEC_ISSUER_ID);

        let crag_bin = b"\x7fELF-crag-v2-fixture";
        let mut payload_enc = b"CRAGV2E1".to_vec();
        payload_enc.extend_from_slice(&[0xab; 64]);
        let ciphertext_sha256 = sha256_hex(&payload_enc);
        let plaintext_sha256 = sha256_hex(b"plaintext-fixture");

        let signed_json = format!(
            r#"{{"product":"crag-v2","format":"CRAGV2E1","algorithm":"aes-256-gcm","key_id":"{VEC_KEY_ID}","plaintext_sha256":"{plaintext_sha256}","ciphertext_sha256":"{ciphertext_sha256}"}}"#
        );
        let mut payload_msg = Vec::new();
        payload_msg.extend_from_slice(CRAG_PAYLOAD_SIGNING_DOMAIN);
        payload_msg.extend_from_slice(signed_json.as_bytes());
        let payload_sig = BASE64_URL.encode(sk.sign(&payload_msg).to_bytes());

        fs::write(pkg_dir.join("crag-v2"), crag_bin).unwrap();
        fs::write(pkg_dir.join("crag-v2.payload.enc"), &payload_enc).unwrap();
        fs::write(pkg_dir.join("crag-license-public.pem"), VEC_ED_PUB_PEM).unwrap();

        let manifest = serde_json::json!({
            "family": "crag",
            "version": "v2",
            "arch": arch,
            "runtime": "native",
            "entrypoint": "crag-v2",
            "encrypted": true,
            "authorization": {
                "scheme": "ed25519-x25519-v1",
                "product": "crag-v2",
                "public_key": pub_b64,
                "public_key_id": issuer_id,
            },
            "payload": {
                "path": "crag-v2.payload.enc",
                "product": "crag-v2",
                "format": "CRAGV2E1",
                "algorithm": "aes-256-gcm",
                "key_id": VEC_KEY_ID,
                "plaintext_sha256": plaintext_sha256,
                "ciphertext_sha256": ciphertext_sha256,
                "signature": payload_sig,
            },
            "sha256": {
                "crag-v2": sha256_hex(crag_bin),
                "crag-v2.payload.enc": ciphertext_sha256,
                "crag-license-public.pem": sha256_hex(VEC_ED_PUB_PEM.as_bytes()),
            }
        });
        fs::write(
            pkg_dir.join("manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        // Install shared universal grant (CRAGU1) in run/crag-universal/registration.code
        let uni_dir = tmp.join("run").join("crag-universal");
        fs::create_dir_all(&uni_dir).unwrap();
        let uni_reg = uni_dir.join("registration.code");
        fs::write(&uni_reg, format!("{VEC_CRAGU1}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&uni_dir, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&uni_reg, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-13"),
            dataplane: CompactString::const_new("crag"),
            ..VmRuntimeRecord::default()
        };

        // Valid package + matching pinned issuer/payload IDs -> Allowed
        let pinned = LocalCragLicenseVerifier::with_pinned_identity(
            VEC_ISSUER_ID,
            Some(VEC_KEY_ID.to_owned()),
        );
        assert_eq!(
            pinned.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );
        // Second call hits trust cache
        assert_eq!(
            pinned.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );

        // Wrong pinned issuer ID -> license_unconfigured
        let wrong_issuer = LocalCragLicenseVerifier::with_pinned_identity(
            CRAG_DEFAULT_ISSUER_PUBLIC_KEY_ID,
            Some(VEC_KEY_ID.to_owned()),
        );
        assert_eq!(
            wrong_issuer.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_unconfigured")
        );

        // Wrong pinned payload key ID -> license_payload_key_mismatch
        let wrong_payload = LocalCragLicenseVerifier::with_pinned_identity(
            VEC_ISSUER_ID,
            Some(CRAG_DEFAULT_PAYLOAD_KEY_ID.to_owned()),
        );
        assert_eq!(
            wrong_payload.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_payload_key_mismatch")
        );

        // Unlisted member added -> invalidates cached package trust -> license_unconfigured
        let unlisted = pkg_dir.join("unlisted-file");
        fs::write(&unlisted, b"injected").unwrap();
        assert_eq!(
            pinned.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_unconfigured")
        );
        fs::remove_file(&unlisted).unwrap();

        // Tampered payload file -> license_unconfigured
        fs::write(
            pkg_dir.join("crag-v2.payload.enc"),
            b"CRAGV2E1tampered_bytes_123456789012345678901234567890",
        )
        .unwrap();
        assert_eq!(
            pinned.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_unconfigured")
        );

        // DrvFS path -> fail closed with license_unconfigured
        let drvfs = Path::new("/mnt/c/not-allowed");
        assert_eq!(
            pinned.check_slot(drvfs, &vm, VEC_ISSUED_AT).code(),
            Some("license_unconfigured")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn host_subscription_rejects_over_quota_and_revoked_roster_permit() {
        let sk = SigningKey::from_bytes(&[0x11; 32]);
        let auth = vec_authority();
        let dev = vec_device();

        // Build CRAGH1 with slot_limit=1 and CRAGS1 with seat=2 -> license_crag_host_over_quota
        let h1_claims = serde_json::json!({
            "version": 1,
            "product": "crag-v2",
            "host_id": VEC_HOST_ID,
            "revision": 1,
            "issued_at": VEC_ISSUED_AT,
            "expires_at": VEC_EXPIRES_AT,
            "slot_limit": 1
        });
        let h1_raw = serde_json::to_vec(&h1_claims).unwrap();
        let mut h1_msg = b"CRAGH1\0".to_vec();
        h1_msg.extend_from_slice(&h1_raw);
        let h1_code = format!(
            "CRAGH1.{}.{}",
            BASE64_URL.encode(&h1_raw),
            BASE64_URL.encode(sk.sign(&h1_msg).to_bytes())
        );

        let s_parts: Vec<&str> = VEC_CRAGS1.split('.').collect();
        let mut s_claims: serde_json::Value =
            serde_json::from_slice(&decode_license_bytes(s_parts[1], None).unwrap()).unwrap();
        s_claims["seat"] = serde_json::json!(2);
        let s_raw = serde_json::to_vec(&s_claims).unwrap();
        let mut s_msg = b"CRAGS1\0".to_vec();
        s_msg.extend_from_slice(&s_raw);
        let s_seat2 = format!(
            "CRAGS1.{}.{}",
            BASE64_URL.encode(&s_raw),
            BASE64_URL.encode(sk.sign(&s_msg).to_bytes())
        );
        assert_eq!(
            verify_crag_slot_permit(&s_seat2, &h1_code, VEC_HOST_ID, &dev, &auth, VEC_ISSUED_AT)
                .code(),
            Some("license_crag_host_over_quota")
        );

        // CRAGH2 with empty roster revokes VEC_CRAGS1 -> license_binding_mismatch
        let h2_empty = serde_json::json!({
            "version": 2,
            "product": "crag-v2",
            "host_id": VEC_HOST_ID,
            "revision": 2,
            "issued_at": VEC_ISSUED_AT,
            "expires_at": VEC_EXPIRES_AT,
            "slot_limit": 2,
            "roster": []
        });
        let h2_raw = serde_json::to_vec(&h2_empty).unwrap();
        let mut h2_msg = b"CRAGH2\0".to_vec();
        h2_msg.extend_from_slice(&h2_raw);
        let h2_code = format!(
            "CRAGH2.{}.{}",
            BASE64_URL.encode(&h2_raw),
            BASE64_URL.encode(sk.sign(&h2_msg).to_bytes())
        );
        assert_eq!(
            verify_crag_slot_permit(
                VEC_CRAGS1,
                &h2_code,
                VEC_HOST_ID,
                &dev,
                &auth,
                VEC_ISSUED_AT
            )
            .code(),
            Some("license_binding_mismatch")
        );
    }

    #[test]
    fn device_uuid_normalization_and_host_id_derivation_match_node_ssot() {
        // Matches `formatDeviceUuid`, `normalizeDeviceUuid`, `uuidToHostId` in `crag-subscription.mjs`.
        let expected_uuid = "11223344-5566-7788-9900-aabbccddeeff";
        assert_eq!(
            format_device_uuid(VEC_HOST_RAW).as_deref(),
            Some(expected_uuid)
        );
        assert_eq!(
            normalize_device_uuid(" 11223344-5566-7788-9900-AABBCCDDEEFF ").as_deref(),
            Some(expected_uuid)
        );
        assert_eq!(
            normalize_device_uuid(VEC_HOST_RAW).as_deref(),
            Some(expected_uuid)
        );
        assert_eq!(uuid_to_host_id(expected_uuid).as_deref(), Some(VEC_HOST_ID));

        // Real production vectors verified against Node `crag-subscription.mjs` (`ph24` & `claudeify`).
        assert_eq!(
            uuid_to_host_id("6b86919e-a1ad-435b-9c08-a069b0ef8185").as_deref(),
            Some("d098635bbe7e1904dfb6429e9a14486d46d85173e1c57f008473c9101a7a72c4")
        );
        assert_eq!(
            uuid_to_host_id("00b1f83b-0b35-4184-a86a-2895b0a9033b").as_deref(),
            Some("d78b247d903795b3d3c56f68ffc13b2c621fc458c6616f5697d74c6af1b731cc")
        );

        // Placeholders and malformed inputs rejected.
        assert_eq!(
            normalize_device_uuid("00000000-0000-0000-0000-000000000000"),
            None
        );
        assert_eq!(
            normalize_device_uuid("ffffffff-ffff-ffff-ffff-ffffffffffff"),
            None
        );
        assert_eq!(normalize_device_uuid("not-a-uuid"), None);
    }

    #[test]
    fn host_subscription_device_uuid_overrides_differing_machine_id_and_rejects_tampering() {
        let tmp = std::env::temp_dir().join(format!(
            "gateway-risk-crag-device-uuid-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let vm_dir = tmp.join("vms").join("vm-13");
        let lic_dir = vm_dir.join("run").join("crag-license");
        let pub_dir = tmp
            .join("src")
            .join("data")
            .join("crag-subscription")
            .join("public");
        fs::create_dir_all(&lic_dir).unwrap();
        fs::create_dir_all(&pub_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&lic_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(
            vm_dir.join("machine-id"),
            "a1b2c3d4e5f60718293a4b5c6d7e8f90\n",
        )
        .unwrap();
        let dev_path = lic_dir.join("device.json");
        let reg_path = lic_dir.join("registration.code");
        fs::write(&dev_path, serde_json::to_string(&vec_device()).unwrap()).unwrap();
        fs::write(&reg_path, format!("{VEC_CRAGS1}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dev_path, fs::Permissions::from_mode(0o600)).unwrap();
            fs::set_permissions(&reg_path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let host_id_path = pub_dir.join("host_id");
        let uuid_path = pub_dir.join("device_uuid");
        let ent_path = pub_dir.join("entitlement.code");
        let host_mid_file = tmp.join("crag-host-machine-id");

        let canonical_uuid = format_device_uuid(VEC_HOST_RAW).unwrap();
        fs::write(&host_id_path, VEC_HOST_ID).unwrap();
        fs::write(&ent_path, format!("{VEC_CRAGH2}\n")).unwrap();
        // Simulate a migrated / MAC-derived host (like `ph24` and `claudeify`) where
        // `/run/crag-host-machine-id` differs from `public/device_uuid`.
        fs::write(&host_mid_file, "5b1980e1749540b99bb4b0c8030bccbc\n").unwrap();

        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-13"),
            dataplane: CompactString::const_new("crag"),
            ..VmRuntimeRecord::default()
        };
        let sub_verifier = LocalCragLicenseVerifier::with_fixed_authority(vec_authority())
            .with_host_machine_id_file(host_mid_file.clone());
        let plain_verifier = LocalCragLicenseVerifier::with_fixed_authority(vec_authority());

        // (a) Legacy path (no `public/device_uuid`) with mismatched `/run/crag-host-machine-id` -> rejected.
        assert_eq!(
            sub_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_binding_mismatch")
        );

        // (a2) Legacy path (no `public/device_uuid`) with matching `/run/crag-host-machine-id` -> Allowed.
        fs::write(&host_mid_file, format!("{VEC_HOST_RAW}\n")).unwrap();
        assert_eq!(
            sub_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );

        // (b) Modern path (v1.4.175+ `public/device_uuid` present): matches `public/host_id`
        // even when `/run/crag-host-machine-id` differs -> Allowed!
        fs::write(&host_mid_file, "5b1980e1749540b99bb4b0c8030bccbc\n").unwrap();
        fs::write(&uuid_path, &canonical_uuid).unwrap();
        assert_eq!(
            sub_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );
        assert_eq!(
            plain_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );

        // (b2) Trailing newline in `public/device_uuid` is tolerated.
        fs::write(&uuid_path, format!("{canonical_uuid}\n")).unwrap();
        assert_eq!(
            sub_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );

        // (b3) Missing `/run/crag-host-machine-id` still succeeds when `public/device_uuid` matches `public/host_id`.
        fs::remove_file(&host_mid_file).unwrap();
        assert_eq!(
            sub_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );
        fs::write(&host_mid_file, "5b1980e1749540b99bb4b0c8030bccbc\n").unwrap();

        // (c1) Tampered `public/device_uuid` (valid UUID deriving different host_id) -> rejected even without `host_machine_id_file`.
        fs::write(&uuid_path, "00112233-4455-6677-8899-aabbccddeeff").unwrap();
        assert_eq!(
            sub_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_binding_mismatch")
        );
        assert_eq!(
            plain_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_binding_mismatch")
        );

        // (c2) Non-canonical `public/device_uuid` (uppercase / undashed / placeholder) -> rejected.
        fs::write(&uuid_path, canonical_uuid.to_ascii_uppercase()).unwrap();
        assert_eq!(
            sub_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_binding_mismatch")
        );
        fs::write(&uuid_path, "00000000-0000-0000-0000-000000000000").unwrap();
        assert_eq!(
            sub_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_binding_mismatch")
        );

        // (c3) Symlink `public/device_uuid` -> rejected.
        #[cfg(unix)]
        {
            let target_uuid = tmp.join("symlink-uuid-target");
            fs::write(&target_uuid, &canonical_uuid).unwrap();
            fs::remove_file(&uuid_path).unwrap();
            std::os::unix::fs::symlink(&target_uuid, &uuid_path).unwrap();
            assert_eq!(
                sub_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
                Some("license_binding_mismatch")
            );
            fs::remove_file(&uuid_path).unwrap();
        }

        // (c4) Tampered `public/host_id` with original `public/device_uuid` -> rejected.
        fs::write(&uuid_path, &canonical_uuid).unwrap();
        let other_uuid = "ffeeddcc-bbaa-0099-8877-665544332211";
        let other_host_id = uuid_to_host_id(other_uuid).unwrap();
        fs::write(&host_id_path, &other_host_id).unwrap();
        assert_eq!(
            sub_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_binding_mismatch")
        );

        // (c5) Forged matching (`public/host_id`, `public/device_uuid`) pair still rejected
        // against Authority-signed `entitlement.code` and `CRAGS1`.
        fs::write(&uuid_path, other_uuid).unwrap();
        assert_eq!(
            sub_verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_binding_mismatch")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn slot_run_dir_prefers_token_dir_over_cluster_relay_socket() {
        let root = Path::new("/srv/vm2api");
        let relay = VmRuntimeRecord {
            vm_id: CompactString::const_new("cf-node"),
            dataplane: CompactString::const_new("crag"),
            kernel_socket: Some(PathBuf::from(
                "/srv/vm2api/data/cluster/node-1/slots/cf-node/kernel.sock",
            )),
            worker_token_file: Some(PathBuf::from("/srv/vm2api/vms/cf-node/run/internal.token")),
            ..VmRuntimeRecord::default()
        };
        assert_eq!(
            default_slot_run_dir(root, &relay),
            PathBuf::from("/srv/vm2api/vms/cf-node/run")
        );
        let socket_only = VmRuntimeRecord {
            worker_token_file: None,
            ..relay.clone()
        };
        assert_eq!(
            default_slot_run_dir(root, &socket_only),
            PathBuf::from("/srv/vm2api/data/cluster/node-1/slots/cf-node")
        );
        // A token path without a directory part has no run dir to offer; fall back to the socket's parent.
        let dirless_token = VmRuntimeRecord {
            worker_token_file: Some(PathBuf::from("internal.token")),
            ..relay.clone()
        };
        assert_eq!(
            default_slot_run_dir(root, &dirless_token),
            PathBuf::from("/srv/vm2api/data/cluster/node-1/slots/cf-node")
        );
        let bare = VmRuntimeRecord {
            kernel_socket: None,
            ..socket_only
        };
        assert_eq!(
            default_slot_run_dir(root, &bare),
            PathBuf::from("/srv/vm2api/vms/cf-node/run")
        );
    }

    #[test]
    fn load_verified_device_allows_64_hex_persona_machine_id_and_enforces_guest_machine_id() {
        let tmp = std::env::temp_dir().join(format!(
            "gateway-risk-crag-guest-mid-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let vm_dir = tmp.join("vms").join("vm-13");
        let lic_dir = vm_dir.join("run").join("crag-license");
        let pub_dir = tmp
            .join("src")
            .join("data")
            .join("crag-subscription")
            .join("public");
        fs::create_dir_all(&lic_dir).unwrap();
        fs::create_dir_all(&pub_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&lic_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let guest_mid = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
        fs::write(vm_dir.join("machine-id"), format!("{guest_mid}\n")).unwrap();
        let dev_path = lic_dir.join("device.json");
        let reg_path = lic_dir.join("registration.code");
        fs::write(&dev_path, serde_json::to_string(&vec_device()).unwrap()).unwrap();
        fs::write(&reg_path, format!("{VEC_CRAGS1}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dev_path, fs::Permissions::from_mode(0o600)).unwrap();
            fs::set_permissions(&reg_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        fs::write(pub_dir.join("host_id"), VEC_HOST_ID).unwrap();
        fs::write(
            pub_dir.join("device_uuid"),
            format_device_uuid(VEC_HOST_RAW).unwrap(),
        )
        .unwrap();
        fs::write(pub_dir.join("entitlement.code"), format!("{VEC_CRAGH2}\n")).unwrap();

        let verifier = LocalCragLicenseVerifier::with_fixed_authority(vec_authority());
        let mut vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-13"),
            dataplane: CompactString::const_new("crag"),
            // 64-hex persona/official machine_id (like `ph24/vm-10` & `claudeify/cf-*`)
            fingerprint_machine_id: Some(CompactString::const_new(
                "86a3d36488091877a1ea46a9cc91d4d6148cd35727dbee34ddfcde766152bd08",
            )),
            ..VmRuntimeRecord::default()
        };

        // 1. Docker slot (`is_kvm = false`): both 64-hex CC telemetry `fingerprint.machine_id`
        //    and stale/differing 32-hex `guest_machine_id` are ignored (Docker binds `/etc/machine-id`
        //    directly from `vms/<id>/machine-id`, matching `deviceContext` in `crag-license.mjs`).
        assert_eq!(
            verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );

        let vm_json = tmp.join("vms").join("vm-13.json");
        fs::write(
            &vm_json,
            serde_json::json!({
                "id": "vm-13",
                "runtime": { "type": "docker" },
                "fingerprint": {
                    "guest_machine_id": "11111111111111111111111111111111",
                    "machine_id": "86a3d36488091877a1ea46a9cc91d4d6148cd35727dbee34ddfcde766152bd08"
                }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );

        // 2. KVM slot (`runtime.type = "kvm"` on disk, even if `vm.is_kvm` wasn't set by caller):
        //    matching `fingerprint.guest_machine_id` + 64-hex `fingerprint.machine_id` -> Allowed.
        fs::write(
            &vm_json,
            serde_json::json!({
                "id": "vm-13",
                "runtime": { "type": "kvm" },
                "fingerprint": {
                    "guest_machine_id": guest_mid,
                    "machine_id": "86a3d36488091877a1ea46a9cc91d4d6148cd35727dbee34ddfcde766152bd08"
                }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );

        // 3. KVM slot with tampered `fingerprint.guest_machine_id` -> license_binding_mismatch.
        fs::write(
            &vm_json,
            serde_json::json!({
                "id": "vm-13",
                "runtime": { "type": "kvm" },
                "fingerprint": {
                    "guest_machine_id": "11111111111111111111111111111111",
                    "machine_id": "86a3d36488091877a1ea46a9cc91d4d6148cd35727dbee34ddfcde766152bd08"
                }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_binding_mismatch")
        );

        // 4. KVM slot without `guest_machine_id` and only 64-hex `fingerprint_machine_id` -> license_unconfigured.
        fs::remove_file(&vm_json).unwrap();
        vm.is_kvm = true;
        assert_eq!(
            verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_unconfigured")
        );

        // 5. Legacy KVM slot (no `vms/vm-13.json`) with mismatched 32-hex `fingerprint_machine_id` -> license_binding_mismatch.
        vm.fingerprint_machine_id =
            Some(CompactString::const_new("11111111111111111111111111111111"));
        assert_eq!(
            verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT).code(),
            Some("license_binding_mismatch")
        );
        // Matching `vm.guest_machine_id` takes precedence over stale `fingerprint_machine_id`.
        vm.guest_machine_id = Some(CompactString::const_new(guest_mid));
        assert_eq!(
            verifier.check_slot(&tmp, &vm, VEC_ISSUED_AT),
            CragLicenseVerdict::Allowed
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
