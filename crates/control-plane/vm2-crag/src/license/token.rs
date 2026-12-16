//! Signed CRAG tokens, verified exactly as `vm/crag-license.mjs` does:
//! `CRAGL1` device registration (:310), `CRAGU1` installation grant (:916), `CRAGH1`/`CRAGH2`
//! host entitlement (:594-650) and `CRAGS1` slot permit (:815-871), with the strict subscription
//! JSON reader (`subscriptionJson`, :478-546), `decodeLicenseBytes`, `calendarExpiry` and the
//! X25519 / HKDF / AES-256-GCM key unwrap (:364).

use crate::js;
use aes_gcm::aead::{Aead, KeyInit, Payload};
pub use ed25519_dalek::VerifyingKey;
use ed25519_dalek::{Signature, Verifier};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const MAX_SUBSCRIPTION_TOKEN_BYTES: usize = 8192;
pub const MAX_HOST_ROSTER_ENTRIES: usize = 10_000;
pub const MAX_CRAG_HOST_ENTITLEMENT_BYTES: usize = 1536 * 1024;
const UNIVERSAL_DOMAIN: &[u8] = b"CRAG-UNIVERSAL-LICENSE-V1\0";
const UNIVERSAL_WRAP: &[u8] = b"CRAG-UNIVERSAL-WRAP-V1\0";
const MAX_SAFE: u64 = 9_007_199_254_740_991;

/// `MESSAGES`.
pub fn message(code: &str) -> &'static str {
    match code {
        "license_required" => "Activate a CRAG registration code for this VM before using CRAG.",
        "license_expired" => "The CRAG license has expired. Activate a renewed registration code.",
        "license_not_yet_valid" => {
            "The CRAG license is not yet valid. Check the UTC clock and activation date."
        }
        "license_invalid" => "The CRAG registration code or device data is invalid.",
        "license_binding_mismatch" => {
            "This CRAG registration code belongs to a different VM or device."
        }
        "license_crag_host_over_quota" => "This VM exceeds the CRAG host subscription seat limit.",
        "license_payload_key_mismatch" => {
            "The signed registration is for a different CRAG package. Request a grant for this package."
        }
        "license_unconfigured" => {
            "CRAG requires a configured encrypted native package and private Linux runtime storage."
        }
        "license_redeem_unavailable" => "This online device voucher cannot be redeemed.",
        "license_redeem_conflict" => {
            "This voucher has already been bound to another device or payload."
        }
        "payload_key_conflict" => {
            "This voucher or slot conflicts with a different CRAG package key."
        }
        "issuer_mismatch" => "CRAG Authority does not recognize the target package issuer.",
        "payload_key_unknown" => "CRAG Authority does not have the target package payload key.",
        "license_redeem_target_changed" => {
            "The target slot, package or license changed. Restore the original target and retry."
        }
        "license_redeem_subscription" => {
            "This slot uses a host subscription. Its permit cannot be replaced by device redemption."
        }
        "license_redeem_service" => {
            "CRAG Authority is unavailable. Retry the same voucher on this slot."
        }
        "machine_code_upload_disabled" => {
            "Machine code upload to external authorities is disabled."
        }
        _ => "The CRAG registration code or device data is invalid.",
    }
}

/// Codes `MESSAGES` knows (`new CragLicenseError(code)` keeps only these).
pub fn known_code(code: &str) -> bool {
    matches!(
        code,
        "license_required"
            | "license_expired"
            | "license_not_yet_valid"
            | "license_invalid"
            | "license_binding_mismatch"
            | "license_crag_host_over_quota"
            | "license_payload_key_mismatch"
            | "license_unconfigured"
            | "license_redeem_unavailable"
            | "license_redeem_conflict"
            | "payload_key_conflict"
            | "issuer_mismatch"
            | "payload_key_unknown"
            | "license_redeem_target_changed"
            | "license_redeem_subscription"
            | "license_redeem_service"
            | "machine_code_upload_disabled"
    )
}

/// `STATES`.
pub fn state_of(code: &str) -> Option<&'static str> {
    Some(match code {
        "license_required" => "unlicensed",
        "license_expired" => "expired",
        "license_not_yet_valid" => "not_yet_valid",
        "license_invalid"
        | "license_binding_mismatch"
        | "license_crag_host_over_quota"
        | "license_payload_key_mismatch" => "invalid",
        "license_unconfigured" => "unconfigured",
        _ => return None,
    })
}

/// `CragLicenseError`: unknown codes become `license_invalid`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LicenseError {
    pub code: String,
    pub status: u16,
}

impl LicenseError {
    pub fn new(code: &str) -> Self {
        Self::with_status(code, 403)
    }
    pub fn with_status(code: &str, status: u16) -> Self {
        Self {
            code: if known_code(code) {
                code
            } else {
                "license_invalid"
            }
            .to_string(),
            status,
        }
    }
    pub fn invalid() -> Self {
        Self::new("license_invalid")
    }
    pub fn message(&self) -> &'static str {
        message(&self.code)
    }
}

impl std::fmt::Display for LicenseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.code)
    }
}
impl std::error::Error for LicenseError {}

pub type LResult<T> = Result<T, LicenseError>;

fn fail<T>() -> LResult<T> {
    Err(LicenseError::invalid())
}

pub fn sha_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// `hex(value)`: 64 lower-case hex.
pub fn is_hex64(v: &str) -> bool {
    v.len() == 64
        && v.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `text(value)`: 1..512 UTF-16 units, no NUL.
pub fn is_text(v: &str) -> bool {
    let n = v.encode_utf16().count();
    n > 0 && n <= 512 && !v.contains('\0')
}

/// `decodeLicenseBytes(value, length)`.
pub fn decode_license_bytes(value: &str, length: Option<usize>) -> LResult<Vec<u8>> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return fail();
    }
    let bytes = js::b64url_decode_lenient(value);
    if length.is_some_and(|n| bytes.len() != n) || js::b64url(&bytes) != value {
        return fail();
    }
    Ok(bytes)
}

fn verify_sig(public_key: &VerifyingKey, domain: &[u8], raw: &[u8], sig_b64: &str) -> LResult<()> {
    let sig = decode_license_bytes(sig_b64, Some(64))?;
    let sig = Signature::from_slice(&sig).map_err(|_| LicenseError::invalid())?;
    let mut msg = domain.to_vec();
    msg.extend_from_slice(raw);
    public_key
        .verify(&msg, &sig)
        .map_err(|_| LicenseError::invalid())
}

// ------------------------------------------------------------------ civil time (UTC)

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    days_from_civil(ny, nm, 1) - days_from_civil(y, m, 1)
}

/// `calendarExpiry(issued, term)`: same day-of-month `term` months later, clamped to the
/// month's last day, same time of day.
pub fn calendar_expiry(issued: i64, term: &str) -> Option<i64> {
    let months = match term {
        "1m" => 1,
        "3m" => 3,
        "6m" => 6,
        "1y" => 12,
        _ => return None,
    };
    let days = issued.div_euclid(86_400);
    let secs = issued.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let total = y * 12 + (m - 1) + months;
    let (ny, nm) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    let nd = d.min(days_in_month(ny, nm));
    Some(days_from_civil(ny, nm, nd) * 86_400 + secs)
}

// ------------------------------------------------------------------ strict subscription JSON

/// A value of `subscriptionJson`: objects, arrays (depth 1 only), strings, unsigned integers
/// (above 2^53-1 Node yields a BigInt — kept here as `big = true`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SJson {
    Obj(Vec<(String, SJson)>),
    Arr(Vec<SJson>),
    Str(String),
    Int(u64),
}

impl SJson {
    pub fn get(&self, key: &str) -> Option<&SJson> {
        match self {
            SJson::Obj(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            SJson::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_int(&self) -> Option<u64> {
        match self {
            SJson::Int(n) => Some(*n),
            _ => None,
        }
    }
    fn exact_keys(&self, keys: &[&str]) -> LResult<()> {
        let SJson::Obj(m) = self else { return fail() };
        if m.len() != keys.len() || keys.iter().any(|k| !m.iter().any(|(x, _)| x == k)) {
            return fail();
        }
        Ok(())
    }
}

/// `subscriptionJson(raw, maxArrayLength)`.
pub fn subscription_json(raw: &[u8], max_array: usize) -> LResult<SJson> {
    // TextDecoder({ fatal: true, ignoreBOM: true }): a BOM stays and then fails the parse.
    let source = std::str::from_utf8(raw).map_err(|_| LicenseError::invalid())?;
    let chars: Vec<char> = source.chars().collect();
    let mut p = Parser {
        s: &chars,
        o: 0,
        max_array,
    };
    let v = p.value(0)?;
    p.ws();
    if p.o != chars.len() {
        return fail();
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [char],
    o: usize,
    max_array: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.s.get(self.o).copied()
    }
    fn ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\r' | '\n')) {
            self.o += 1;
        }
    }
    fn value(&mut self, depth: usize) -> LResult<SJson> {
        self.ws();
        match self.peek() {
            Some('{') => {
                if depth > if self.max_array > 0 { 2 } else { 1 } {
                    return fail();
                }
                let mut out: Vec<(String, SJson)> = Vec::new();
                self.o += 1;
                self.ws();
                if self.peek() != Some('}') {
                    loop {
                        self.ws();
                        if self.peek() != Some('"') {
                            return fail();
                        }
                        let SJson::Str(key) = self.value(depth + 1)? else {
                            return fail();
                        };
                        if out.iter().any(|(k, _)| *k == key) {
                            return fail();
                        }
                        self.ws();
                        let c = self.peek();
                        self.o += 1;
                        if c != Some(':') {
                            return fail();
                        }
                        let v = self.value(depth + 1)?;
                        out.push((key, v));
                        self.ws();
                        if self.peek() != Some(',') {
                            break;
                        }
                        self.o += 1;
                    }
                }
                let c = self.peek();
                self.o += 1;
                if c != Some('}') {
                    return fail();
                }
                Ok(SJson::Obj(out))
            }
            Some('[') => {
                if self.max_array == 0 || depth != 1 {
                    return fail();
                }
                let mut out = Vec::new();
                self.o += 1;
                self.ws();
                if self.peek() != Some(']') {
                    loop {
                        if out.len() >= self.max_array {
                            return fail();
                        }
                        out.push(self.value(depth + 1)?);
                        self.ws();
                        if self.peek() != Some(',') {
                            break;
                        }
                        self.o += 1;
                    }
                }
                let c = self.peek();
                self.o += 1;
                if c != Some(']') {
                    return fail();
                }
                Ok(SJson::Arr(out))
            }
            Some('"') => {
                let start = self.o;
                self.o += 1;
                while self.o < self.s.len() {
                    let c = self.s[self.o];
                    self.o += 1;
                    if c == '\\' {
                        self.o += 1;
                    } else if c == '"' {
                        let lit: String = self.s[start..self.o.min(self.s.len())].iter().collect();
                        // JSON.parse of the literal, then `Buffer.from(s).toString() === s`
                        // (serde rejects lone surrogates, which is exactly that check).
                        return match serde_json::from_str::<String>(&lit) {
                            Ok(s) => Ok(SJson::Str(s)),
                            Err(_) => fail(),
                        };
                    }
                }
                fail()
            }
            _ => {
                // /(?:0|[1-9][0-9]{0,18})/y
                let mut end = self.o;
                match self.peek() {
                    Some('0') => end += 1,
                    Some(c) if ('1'..='9').contains(&c) => {
                        end += 1;
                        while end < self.s.len()
                            && end - self.o < 19
                            && self.s[end].is_ascii_digit()
                        {
                            end += 1;
                        }
                    }
                    _ => return fail(),
                }
                let token: String = self.s[self.o..end].iter().collect();
                self.o = end;
                token
                    .parse::<u64>()
                    .map(SJson::Int)
                    .map_err(|_| LicenseError::invalid())
            }
        }
    }
}

/// `subscriptionInteger(value, min, max)`.
fn sub_int(v: Option<&SJson>, min: u64, max: u64) -> LResult<u64> {
    match v {
        Some(SJson::Int(n)) if *n >= min && *n <= max => Ok(*n),
        _ => fail(),
    }
}

/// `authenticateSubscription(code, prefix, publicKey)`.
pub fn authenticate_subscription(code: &str, prefix: &str, key: &VerifyingKey) -> LResult<SJson> {
    let max = if prefix == "CRAGH2" {
        MAX_CRAG_HOST_ENTITLEMENT_BYTES
    } else {
        MAX_SUBSCRIPTION_TOKEN_BYTES
    };
    if code.encode_utf16().count() > max || code.len() > max {
        return fail();
    }
    let parts: Vec<&str> = code.split('.').collect();
    if parts.len() != 3 || parts[0] != prefix {
        return fail();
    }
    let raw = decode_license_bytes(parts[1], None)?;
    verify_sig(key, format!("{prefix}\0").as_bytes(), &raw, parts[2])?;
    subscription_json(
        &raw,
        if prefix == "CRAGH2" {
            MAX_HOST_ROSTER_ENTRIES
        } else {
            0
        },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotLimit {
    Unlimited,
    Count(u64),
}

impl SlotLimit {
    pub fn to_json(self) -> Value {
        match self {
            SlotLimit::Unlimited => Value::String("unlimited".into()),
            SlotLimit::Count(n) => Value::from(n),
        }
    }
    /// `Math.min(limit === 'unlimited' ? 10000 : limit, 10000)`.
    pub fn h2_cap(self) -> u64 {
        match self {
            SlotLimit::Unlimited => 10_000,
            SlotLimit::Count(n) => n.min(10_000),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RosterEntry {
    pub seat: u64,
    pub permit_sha256: String,
}

/// Verified `CRAGH1` / `CRAGH2` claims. Integers above 2^53-1 are BigInts in Node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostClaims {
    pub version: u64,
    pub product: String,
    pub host_id: String,
    pub revision: u64,
    pub issued_at: u64,
    pub expires_at: u64,
    pub slot_limit: SlotLimit,
    /// `Some` for CRAGH2.
    pub roster: Option<Vec<RosterEntry>>,
}

/// A Node `Number` (not a BigInt) equal to a JSON value from the Authority.
pub fn int_eq_json(n: u64, v: Option<&Value>) -> bool {
    if n > MAX_SAFE {
        return false;
    }
    v.and_then(Value::as_f64).is_some_and(|f| f == n as f64)
}

impl HostClaims {
    pub fn is_v2(&self) -> bool {
        self.version == 2
    }
    pub fn roster(&self) -> &[RosterEntry] {
        self.roster.as_deref().unwrap_or(&[])
    }
    /// JS view (BigInts as strings is how Node `publicInteger` shows them; claims themselves
    /// never cross JSON).
    pub fn slot_limit_json(&self) -> Value {
        self.slot_limit.to_json()
    }
    pub fn revision_is_safe(&self) -> bool {
        self.revision <= MAX_SAFE
    }
    pub fn expires_is_safe(&self) -> bool {
        self.expires_at <= MAX_SAFE
    }
}

/// `hostEntitlement(code, hostId, publicKey)`.
pub fn host_entitlement(code: &str, host_id: &str, key: &VerifyingKey) -> LResult<HostClaims> {
    let roster_required = code.starts_with("CRAGH2.");
    let claims =
        authenticate_subscription(code, if roster_required { "CRAGH2" } else { "CRAGH1" }, key)?;
    let mut keys = vec![
        "version",
        "product",
        "host_id",
        "revision",
        "issued_at",
        "expires_at",
        "slot_limit",
    ];
    if roster_required {
        keys.push("roster");
    }
    claims.exact_keys(&keys)?;
    let version = claims.get("version").and_then(SJson::as_int);
    let hid = claims.get("host_id").and_then(SJson::as_str).unwrap_or("");
    if version != Some(if roster_required { 2 } else { 1 })
        || claims.get("product").and_then(SJson::as_str) != Some("crag-v2")
        || !is_hex64(hid)
    {
        return fail();
    }
    let revision = sub_int(claims.get("revision"), 1, i64::MAX as u64)?;
    let issued_at = sub_int(claims.get("issued_at"), 0, i64::MAX as u64)?;
    let expires_at = sub_int(claims.get("expires_at"), 0, i64::MAX as u64)?;
    if expires_at <= issued_at {
        return fail();
    }
    let slot_limit = match claims.get("slot_limit") {
        Some(SJson::Str(s)) if s == "unlimited" => SlotLimit::Unlimited,
        other => SlotLimit::Count(sub_int(other, 1, 2_147_483_647)?),
    };
    let roster = if roster_required {
        let Some(SJson::Arr(items)) = claims.get("roster") else {
            return fail();
        };
        let mut out: Vec<RosterEntry> = Vec::with_capacity(items.len());
        let mut previous = 0u64;
        for e in items {
            e.exact_keys(&["seat", "permit_sha256"])?;
            let seat = sub_int(e.get("seat"), previous + 1, 4_294_967_295)?;
            let digest = e.get("permit_sha256").and_then(SJson::as_str).unwrap_or("");
            if matches!(slot_limit, SlotLimit::Count(n) if seat > n)
                || !is_hex64(digest)
                || out.iter().any(|x| x.permit_sha256 == digest)
            {
                return fail();
            }
            previous = seat;
            out.push(RosterEntry {
                seat,
                permit_sha256: digest.to_string(),
            });
        }
        Some(out)
    } else {
        None
    };
    if hid != host_id {
        return Err(LicenseError::new("license_binding_mismatch"));
    }
    Ok(HostClaims {
        version: version.unwrap_or(0),
        product: "crag-v2".into(),
        host_id: hid.to_string(),
        revision,
        issued_at,
        expires_at,
        slot_limit,
        roster,
    })
}

/// `hostTimeError(claims)`.
pub fn host_time_error(claims: &HostClaims, now_s: i64) -> Option<&'static str> {
    let now = now_s.max(0) as u64;
    if now_s < 0 || now < claims.issued_at {
        return Some("license_not_yet_valid");
    }
    if now >= claims.expires_at {
        return Some("license_expired");
    }
    None
}

/// `verifyCragHostEntitlement` minus package trust (the caller resolved the public key).
pub fn verify_host_entitlement(
    code: &str,
    host_id: &str,
    key: &VerifyingKey,
    allow_expired: bool,
    now_s: i64,
) -> LResult<HostClaims> {
    let claims = host_entitlement(code, host_id, key)?;
    if let Some(t) = host_time_error(&claims, now_s) {
        if !(allow_expired && t == "license_expired") {
            return Err(LicenseError::new(t));
        }
    }
    Ok(claims)
}

/// The device record of `device.json` (and its in-memory form).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceRecord {
    pub vm_id: String,
    pub machine_id_hash: String,
    pub private_key: String,
    pub public_key: String,
}

/// `unwrapDeviceKey(wrapped, device, privateKey, keyId)`.
pub fn unwrap_device_key(wrapped: &WrappedKey, device: &DeviceRecord, key_id: &str) -> LResult<()> {
    let sk = decode_license_bytes(&device.private_key, Some(32))?;
    let mut sk32 = [0u8; 32];
    sk32.copy_from_slice(&sk);
    let secret = x25519_dalek::StaticSecret::from(sk32);
    let eph = decode_license_bytes(&wrapped.ephemeral_public_key, Some(32))?;
    let mut eph32 = [0u8; 32];
    eph32.copy_from_slice(&eph);
    let shared = secret.diffie_hellman(&x25519_dalek::PublicKey::from(eph32));
    if shared.as_bytes().iter().all(|b| *b == 0) {
        return fail();
    }
    let salt = hex::decode(key_id).map_err(|_| LicenseError::invalid())?;
    let hk = hkdf::Hkdf::<Sha256>::new(Some(&salt), shared.as_bytes());
    let mut key = [0u8; 32];
    hk.expand(b"CRAG-LICENSE-KEYWRAP-V1\0", &mut key)
        .map_err(|_| LicenseError::invalid())?;
    let nonce = decode_license_bytes(&wrapped.nonce, Some(12))?;
    let tag = decode_license_bytes(&wrapped.tag, Some(16))?;
    let ct = decode_license_bytes(&wrapped.ciphertext, Some(32))?;
    let aad = format!(
        "{}\0{}\0{}\0{}",
        device.vm_id, device.machine_id_hash, device.public_key, key_id
    );
    let payload = gcm_open(&key, &nonce, aad.as_bytes(), &ct, &tag)?;
    if payload.len() != 32 || sha_hex(&payload) != key_id {
        return fail();
    }
    Ok(())
}

fn gcm_open(key: &[u8; 32], nonce: &[u8], aad: &[u8], ct: &[u8], tag: &[u8]) -> LResult<Vec<u8>> {
    let cipher = aes_gcm::Aes256Gcm::new_from_slice(key).map_err(|_| LicenseError::invalid())?;
    let mut msg = ct.to_vec();
    msg.extend_from_slice(tag);
    cipher
        .decrypt(
            aes_gcm::Nonce::from_slice(nonce),
            Payload { msg: &msg, aad },
        )
        .map_err(|_| LicenseError::invalid())
}

/// `wrapped_key` of a permit / registration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrappedKey {
    pub ephemeral_public_key: String,
    pub nonce: String,
    pub ciphertext: String,
    pub tag: String,
}

/// The verified `CRAGS1` permit fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotPermit {
    pub host_id: String,
    pub seat: u64,
    pub vm_id: String,
    pub machine_id_hash: String,
    pub device_public_key: String,
    pub payload_key_id: String,
    pub wrapped_key: WrappedKey,
}

/// The structural part of the permit check in `subscriptionBinding` (signature, exact keys,
/// string fields, version/product, seat range).
pub fn parse_slot_permit(permit: &str, key: &VerifyingKey) -> LResult<SlotPermit> {
    let p = authenticate_subscription(permit, "CRAGS1", key)?;
    p.exact_keys(&[
        "version",
        "product",
        "host_id",
        "seat",
        "vm_id",
        "machine_id_hash",
        "device_public_key",
        "payload_key_id",
        "wrapped_key",
    ])?;
    let w = p.get("wrapped_key").ok_or_else(LicenseError::invalid)?;
    w.exact_keys(&["ephemeral_public_key", "nonce", "ciphertext", "tag"])?;
    let s = |o: &SJson, k: &str| o.get(k).and_then(SJson::as_str).map(str::to_string);
    let strings = [
        s(&p, "host_id"),
        s(&p, "vm_id"),
        s(&p, "machine_id_hash"),
        s(&p, "device_public_key"),
        s(&p, "payload_key_id"),
        s(w, "ephemeral_public_key"),
        s(w, "nonce"),
        s(w, "ciphertext"),
        s(w, "tag"),
    ];
    if strings.iter().any(Option::is_none) {
        return fail();
    }
    let st: Vec<String> = strings.into_iter().map(Option::unwrap_or_default).collect();
    if p.get("version").and_then(SJson::as_int) != Some(1)
        || p.get("product").and_then(SJson::as_str) != Some("crag-v2")
    {
        return fail();
    }
    let seat = sub_int(p.get("seat"), 1, 4_294_967_295)?;
    Ok(SlotPermit {
        host_id: st[0].clone(),
        seat,
        vm_id: st[1].clone(),
        machine_id_hash: st[2].clone(),
        device_public_key: st[3].clone(),
        payload_key_id: st[4].clone(),
        wrapped_key: WrappedKey {
            ephemeral_public_key: st[5].clone(),
            nonce: st[6].clone(),
            ciphertext: st[7].clone(),
            tag: st[8].clone(),
        },
    })
}

/// Options of the permit-binding checks (`subscriptionBinding`).
#[derive(Clone, Debug, Default)]
pub struct PermitCheck<'a> {
    pub seat: Option<u64>,
    pub verified_rights: Option<&'a HostClaims>,
}

/// Everything `subscriptionBinding` checks between the permit, the entitlement and the device,
/// in Node's order.
pub fn check_permit_binding(
    permit_code: &str,
    permit: &SlotPermit,
    entitlement: &HostClaims,
    device: &DeviceRecord,
    key_id: &str,
    opts: &PermitCheck<'_>,
) -> LResult<()> {
    if opts.seat.is_some_and(|s| s != permit.seat) {
        return Err(LicenseError::new("license_binding_mismatch"));
    }
    if permit.host_id != entitlement.host_id
        || permit.vm_id != device.vm_id
        || permit.machine_id_hash != device.machine_id_hash
        || permit.device_public_key != device.public_key
    {
        return Err(LicenseError::new("license_binding_mismatch"));
    }
    if matches!(entitlement.slot_limit, SlotLimit::Count(n) if permit.seat > n) {
        return Err(LicenseError::new("license_crag_host_over_quota"));
    }
    if entitlement.version == 2 {
        let digest = sha_hex(permit_code.as_bytes());
        if !entitlement
            .roster()
            .iter()
            .any(|e| e.seat == permit.seat && e.permit_sha256 == digest)
        {
            return Err(LicenseError::new("license_binding_mismatch"));
        }
    }
    if let Some(v) = opts.verified_rights {
        if v.revision != entitlement.revision || v.host_id != entitlement.host_id {
            return Err(LicenseError::new("license_binding_mismatch"));
        }
    }
    if !is_hex64(&permit.payload_key_id) {
        return fail();
    }
    if permit.payload_key_id != key_id {
        return Err(LicenseError::new("license_payload_key_mismatch"));
    }
    unwrap_device_key(&permit.wrapped_key, device, key_id)
}

fn exact(m: &Map<String, Value>, keys: &[&str]) -> LResult<()> {
    if m.len() != keys.len() || keys.iter().any(|k| !m.contains_key(*k)) {
        return fail();
    }
    Ok(())
}

fn safe(v: Option<&Value>) -> LResult<i64> {
    v.and_then(js::safe_int).ok_or_else(LicenseError::invalid)
}

fn status_fields(c: &Map<String, Value>, base: Vec<(&str, Value)>) -> Map<String, Value> {
    let mut m = Map::new();
    for (k, v) in base {
        m.insert(k.into(), v);
    }
    for k in [
        "license_id",
        "term",
        "issued_at",
        "not_before",
        "expires_at",
    ] {
        m.insert(k.into(), c.get(k).cloned().unwrap_or(Value::Null));
    }
    m
}

fn time_status(
    mut status: Map<String, Value>,
    now: i64,
    issued: i64,
    not_before: i64,
    expires: i64,
) -> Value {
    if now < issued || now < not_before {
        status.insert("status".into(), Value::String("not_yet_valid".into()));
        status.insert("valid".into(), Value::Bool(false));
        status.insert("code".into(), Value::String("license_not_yet_valid".into()));
        status.insert(
            "message".into(),
            Value::String(message("license_not_yet_valid").into()),
        );
    } else if now >= expires {
        status.insert("status".into(), Value::String("expired".into()));
        status.insert("valid".into(), Value::Bool(false));
        status.insert("code".into(), Value::String("license_expired".into()));
        status.insert(
            "message".into(),
            Value::String(message("license_expired").into()),
        );
    }
    Value::Object(status)
}

fn as_str<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str)
}

/// `verifyCragRegistration(code, { device, privateKey, publicKey, keyId, now })`.
pub fn verify_registration(
    code: &str,
    device: &DeviceRecord,
    key: &VerifyingKey,
    key_id: &str,
    now: i64,
) -> LResult<Value> {
    if code.encode_utf16().count() > 32768 {
        return fail();
    }
    let trimmed = crate::host_id::js_trim(code);
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() != 3 || parts[0] != "CRAGL1" {
        return fail();
    }
    let raw = decode_license_bytes(parts[1], None)?;
    verify_sig(key, b"CRAG-LICENSE-V1\0", &raw, parts[2])?;
    let text = std::str::from_utf8(&raw).map_err(|_| LicenseError::invalid())?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let c: Value = serde_json::from_str(text).map_err(|_| LicenseError::invalid())?;
    let c = c.as_object().ok_or_else(LicenseError::invalid)?;
    let text_ok = |k: &str| as_str(c, k).is_some_and(is_text);
    if c.get("version").and_then(Value::as_f64) != Some(1.0)
        || as_str(c, "product") != Some("crag-v2")
        || !text_ok("license_id")
        || !text_ok("vm_id")
        || !as_str(c, "machine_id_hash").is_some_and(is_hex64)
        || !as_str(c, "payload_key_id").is_some_and(is_hex64)
        || !matches!(as_str(c, "term"), Some("1m" | "3m" | "6m" | "1y"))
    {
        return fail();
    }
    let issued = safe(c.get("issued_at"))?;
    let not_before = safe(c.get("not_before"))?;
    let expires = safe(c.get("expires_at"))?;
    if not_before < issued
        || expires <= not_before
        || Some(expires) != calendar_expiry(issued, as_str(c, "term").unwrap_or(""))
    {
        return fail();
    }
    if as_str(c, "vm_id") != Some(&device.vm_id)
        || as_str(c, "machine_id_hash") != Some(&device.machine_id_hash)
        || as_str(c, "device_public_key") != Some(&device.public_key)
    {
        return Err(LicenseError::new("license_binding_mismatch"));
    }
    decode_license_bytes(as_str(c, "device_public_key").unwrap_or(""), Some(32))?;
    if as_str(c, "payload_key_id") != Some(key_id) {
        return Err(LicenseError::new("license_payload_key_mismatch"));
    }
    let w = c
        .get("wrapped_key")
        .and_then(Value::as_object)
        .ok_or_else(LicenseError::invalid)?;
    let ws = |k: &str| {
        as_str(w, k)
            .map(str::to_string)
            .ok_or_else(LicenseError::invalid)
    };
    let wrapped = WrappedKey {
        ephemeral_public_key: ws("ephemeral_public_key")?,
        nonce: ws("nonce")?,
        ciphertext: ws("ciphertext")?,
        tag: ws("tag")?,
    };
    unwrap_device_key(&wrapped, device, key_id)?;
    let status = status_fields(
        c,
        vec![
            ("status", Value::String("valid".into())),
            ("valid", Value::Bool(true)),
            ("vm_id", Value::String(device.vm_id.clone())),
            ("kind", Value::String("online".into())),
            ("scope", Value::String("device".into())),
        ],
    );
    Ok(time_status(status, now, issued, not_before, expires))
}

/// `UNIVERSAL_ID`: lower-case UUID.
fn is_universal_id(s: &str) -> bool {
    crate::host_id::is_lower_uuid(s)
}

/// `verifyCragUniversal(code, { publicKey, keyId, now })`.
pub fn verify_universal(code: &str, key: &VerifyingKey, key_id: &str, now: i64) -> LResult<Value> {
    if code.encode_utf16().count() > 4096 {
        return fail();
    }
    let trimmed = crate::host_id::js_trim(code);
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() != 4 || parts[0] != "CRAGU1" {
        return fail();
    }
    let raw = decode_license_bytes(parts[1], None)?;
    verify_sig(key, UNIVERSAL_DOMAIN, &raw, parts[2])?;
    let bearer = decode_license_bytes(parts[3], Some(32))?;
    let text = std::str::from_utf8(&raw).map_err(|_| LicenseError::invalid())?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let c: Value = serde_json::from_str(text).map_err(|_| LicenseError::invalid())?;
    let c = c.as_object().ok_or_else(LicenseError::invalid)?;
    exact(
        c,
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
    let w = c
        .get("wrapped_key")
        .and_then(Value::as_object)
        .ok_or_else(LicenseError::invalid)?;
    exact(w, &["nonce", "ciphertext", "tag"])?;
    if c.get("version").and_then(Value::as_f64) != Some(1.0)
        || as_str(c, "product") != Some("crag-v2")
        || !as_str(c, "license_id").is_some_and(is_universal_id)
    {
        return fail();
    }
    let term = as_str(c, "term").unwrap_or("");
    if !matches!(term, "1m" | "3m" | "6m" | "1y") {
        return fail();
    }
    let issued = safe(c.get("issued_at"))?;
    let not_before = safe(c.get("not_before"))?;
    let expires = safe(c.get("expires_at"))?;
    let pk = as_str(c, "payload_key_id").unwrap_or("");
    if not_before != issued
        || expires <= issued
        || Some(expires) != calendar_expiry(issued, term)
        || !is_hex64(pk)
    {
        return fail();
    }
    if pk != key_id {
        return Err(LicenseError::new("license_payload_key_mismatch"));
    }
    let mut aad = UNIVERSAL_WRAP.to_vec();
    aad.extend_from_slice(as_str(c, "license_id").unwrap_or("").as_bytes());
    aad.push(0);
    aad.extend_from_slice(pk.as_bytes());
    let ws = |k: &str| as_str(w, k).ok_or_else(LicenseError::invalid);
    let nonce = decode_license_bytes(ws("nonce")?, Some(12))?;
    let tag = decode_license_bytes(ws("tag")?, Some(16))?;
    let ct = decode_license_bytes(ws("ciphertext")?, Some(32))?;
    let mut bk = [0u8; 32];
    bk.copy_from_slice(&bearer);
    let payload = gcm_open(&bk, &nonce, &aad, &ct, &tag)?;
    if payload.len() != 32 || sha_hex(&payload) != pk {
        return fail();
    }
    let status = status_fields(
        c,
        vec![
            ("status", Value::String("valid".into())),
            ("valid", Value::Bool(true)),
            ("vm_id", Value::String(String::new())),
            ("kind", Value::String("offline".into())),
            ("scope", Value::String("kernel".into())),
        ],
    );
    // Universal grants: not-yet-valid only on issued_at (not_before == issued_at).
    Ok(time_status(status, now, issued, issued, expires))
}

/// Ed25519 public key from an SPKI PEM (`crypto.createPublicKey(pem)` for Ed25519 keys).
pub fn ed25519_from_pem(pem: &str) -> Option<VerifyingKey> {
    let body: String = pem
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    use base64::Engine;
    let der = base64::engine::general_purpose::STANDARD
        .decode(body.trim())
        .ok()?;
    const PREFIX: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    if der.len() != 44 || der[..12] != PREFIX {
        return None;
    }
    let mut k = [0u8; 32];
    k.copy_from_slice(&der[12..]);
    VerifyingKey::from_bytes(&k).ok()
}

/// `sha256(raw public key)` = issuer id.
pub fn public_key_id(key: &VerifyingKey) -> String {
    sha_hex(key.as_bytes())
}

/// Verify an Ed25519 signature over `msg` using `key`.
pub fn verify_ed25519(key: &VerifyingKey, msg: &[u8], sig: &[u8]) -> bool {
    let Ok(signature) = ed25519_dalek::Signature::from_slice(sig) else {
        return false;
    };
    key.verify_strict(msg, &signature).is_ok()
}

/// The X25519 public key of a private scalar (device keypair consistency check).
pub fn x25519_public(private_key: &[u8; 32]) -> [u8; 32] {
    let s = x25519_dalek::StaticSecret::from(*private_key);
    *x25519_dalek::PublicKey::from(&s).as_bytes()
}
