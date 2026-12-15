//! CRAGGemini token verification (gemini/subscription.mjs:105-398): host entitlements
//! (`CRAGH1` seat counter, `CRAGH2` signed roster, `CRAGH3` time-boxed grants), slot permits
//! (`CRAGS1`), machine codes (`CRAGM1`). Product `craggemini`.

use super::{GResult, gfail};
use base64::Engine as _;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const PRODUCT: &str = "craggemini";
pub const MAX_HOST_ENTITLEMENT_BYTES: usize = 1536 * 1024;
pub const MAX_SUBSCRIPTION_TOKEN_BYTES: usize = 8192;
pub const MAX_HOST_ROSTER_ENTRIES: usize = 10_000;
pub const MAX_HOST_GRANTS: usize = 10_000;
const MAX_SLOT: i64 = 2_147_483_647;
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

pub fn is_hex64(v: &str) -> bool {
    v.len() == 64 && v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn b64url_bytes(v: &str) -> Vec<u8> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(v.trim_end_matches('='))
        .or_else(|_| {
            // Node decodes leniently (stray bits); the round-trip check below rejects those.
            let pad = (4 - v.len() % 4) % 4;
            base64::engine::general_purpose::URL_SAFE.decode(format!("{v}{}", "=".repeat(pad)))
        })
        .unwrap_or_default()
}

/// `decodeBase64Url(value, expectedLength)` (403 `license_invalid`).
pub fn decode_b64url(v: &str, len: Option<usize>, status: u16) -> GResult<Vec<u8>> {
    if v.is_empty()
        || !v
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(gfail("license_invalid", status));
    }
    let bytes = b64url_bytes(v);
    let back = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes);
    if len.is_some_and(|n| bytes.len() != n) || back != v {
        return Err(gfail("license_invalid", status));
    }
    Ok(bytes)
}

/// `validVoucher(code)`: `CRAGR1.<43 base64url chars>` that round-trips.
pub fn valid_voucher(code: &str) -> bool {
    let Some(body) = code.strip_prefix("CRAGR1.") else {
        return false;
    };
    if body.len() != 43
        || !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return false;
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b64url_bytes(body)) == body
}

/// `validVmId(value)`.
pub fn valid_vm_id(v: &str) -> bool {
    let n = v.encode_utf16().count();
    n > 0 && n <= 256 && !v.contains('\0') && vm2_catalog::gemini_policy::js::trim(v) == v
}

fn exact_keys(v: &Value, keys: &[&str], status: u16) -> GResult<()> {
    let Value::Object(m) = v else {
        return Err(gfail("license_invalid", status));
    };
    if m.len() != keys.len() || keys.iter().any(|k| !m.contains_key(*k)) {
        return Err(gfail("license_invalid", status));
    }
    Ok(())
}

fn safe_int(v: Option<&Value>) -> Option<i64> {
    let x = v?.as_f64()?;
    (x.fract() == 0.0 && x.abs() <= MAX_SAFE).then_some(x as i64)
}

fn fatal_utf8_json(raw: &[u8], status: u16) -> GResult<Value> {
    let text = std::str::from_utf8(raw).map_err(|_| gfail("license_invalid", status))?;
    serde_json::from_str(text).map_err(|_| gfail("license_invalid", status))
}

/// `verifyTokenEnvelope(code, prefix, domain, publicKey, maxBytes)`.
fn verify_envelope(
    code: &str,
    prefix: &str,
    domain: &[u8],
    key: &VerifyingKey,
    max: usize,
) -> GResult<Value> {
    if code.encode_utf16().count() > max || code.len() > max {
        return Err(gfail("license_invalid", 403));
    }
    let parts: Vec<&str> = vm2_catalog::gemini_policy::js::trim(code)
        .split('.')
        .collect();
    if parts.len() != 3 || parts[0] != prefix {
        return Err(gfail("license_invalid", 403));
    }
    let raw = decode_b64url(parts[1], None, 403)?;
    let sig = decode_b64url(parts[2], Some(64), 403)?;
    let sig = Signature::from_slice(&sig).map_err(|_| gfail("license_invalid", 403))?;
    let mut msg = domain.to_vec();
    msg.extend_from_slice(&raw);
    key.verify(&msg, &sig)
        .map_err(|_| gfail("license_invalid", 403))?;
    fatal_utf8_json(&raw, 403)
}

/// A slot limit: a seat count or `unlimited`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotLimit {
    Count(i64),
    Unlimited,
}

impl SlotLimit {
    fn parse(v: Option<&Value>) -> GResult<Self> {
        if v.and_then(Value::as_str) == Some("unlimited") {
            return Ok(Self::Unlimited);
        }
        match safe_int(v) {
            Some(n) if (1..=MAX_SLOT).contains(&n) => Ok(Self::Count(n)),
            _ => Err(gfail("license_invalid", 403)),
        }
    }

    pub fn allows(self, seat: i64) -> bool {
        seat >= 1
            && match self {
                Self::Unlimited => true,
                Self::Count(n) => seat <= n,
            }
    }

    fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::Count(a), Self::Count(b)) => Self::Count((a + b).min(MAX_SLOT)),
            _ => Self::Unlimited,
        }
    }

    pub fn to_json(self) -> Value {
        match self {
            Self::Unlimited => Value::from("unlimited"),
            Self::Count(n) => Value::from(n),
        }
    }
}

/// Verified host entitlement claims.
#[derive(Clone, Debug, PartialEq)]
pub struct HostClaims {
    pub version: i64,
    pub host_id: String,
    pub revision: i64,
    pub issued_at: i64,
    pub expires_at: i64,
    /// v1 / v2.
    pub slot_limit: Option<SlotLimit>,
    /// v2: `(seat, permit_sha256)`.
    pub roster: Vec<(i64, String)>,
    /// v3: `(slots, expires_at)`.
    pub grants: Vec<(SlotLimit, i64)>,
}

/// `effectiveGrantedSlots(grants, now)`.
pub fn effective_granted_slots(grants: &[(SlotLimit, i64)], now_s: i64) -> Option<SlotLimit> {
    let mut limit: Option<SlotLimit> = None;
    for (slots, exp) in grants {
        if *exp > now_s {
            limit = Some(match limit {
                None => *slots,
                Some(l) => l.union(*slots),
            });
        }
    }
    limit
}

fn common_fields(c: &Value, version: i64) -> GResult<(String, i64, i64, i64)> {
    let host = c.get("host_id").and_then(Value::as_str).unwrap_or("");
    let revision = safe_int(c.get("revision"));
    let issued = safe_int(c.get("issued_at"));
    let expires = safe_int(c.get("expires_at"));
    let ok = safe_int(c.get("version")) == Some(version)
        && c.get("product").and_then(Value::as_str) == Some(PRODUCT)
        && is_hex64(host)
        && revision.is_some_and(|r| r >= 1)
        && issued.is_some_and(|i| i >= 0)
        && matches!((issued, expires), (Some(i), Some(e)) if e > i);
    if !ok {
        return Err(gfail("license_invalid", 403));
    }
    Ok((
        host.to_owned(),
        revision.unwrap_or(0),
        issued.unwrap_or(0),
        expires.unwrap_or(0),
    ))
}

/// `verifyCragGeminiHostEntitlement(code, hostId, publicKey, { allowExpired, now })`.
pub fn verify_host_entitlement(
    code: &str,
    host_id: &str,
    key: &VerifyingKey,
    allow_expired: bool,
    now_s: i64,
) -> GResult<HostClaims> {
    let t = vm2_catalog::gemini_policy::js::trim(code);
    let claims = if t.starts_with("CRAGH2.") {
        let c = verify_envelope(t, "CRAGH2", b"CRAGH2\0", key, MAX_HOST_ENTITLEMENT_BYTES)?;
        exact_keys(
            &c,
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
            403,
        )?;
        let (h, r, i, e) = common_fields(&c, 2)?;
        let limit = SlotLimit::parse(c.get("slot_limit"))?;
        let roster_v = c
            .get("roster")
            .and_then(Value::as_array)
            .ok_or_else(|| gfail("license_invalid", 403))?;
        if roster_v.len() > MAX_HOST_ROSTER_ENTRIES {
            return Err(gfail("license_invalid", 403));
        }
        let mut prev = 0;
        let mut seen = std::collections::HashSet::new();
        let mut roster = Vec::new();
        for entry in roster_v {
            exact_keys(entry, &["seat", "permit_sha256"], 403)?;
            let seat = safe_int(entry.get("seat"));
            let sha = entry
                .get("permit_sha256")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ok = seat.is_some_and(|s| s > prev && limit.allows(s))
                && is_hex64(sha)
                && !seen.contains(sha);
            if !ok {
                return Err(gfail("license_invalid", 403));
            }
            seen.insert(sha.to_owned());
            prev = seat.unwrap_or(0);
            roster.push((prev, sha.to_owned()));
        }
        HostClaims {
            version: 2,
            host_id: h,
            revision: r,
            issued_at: i,
            expires_at: e,
            slot_limit: Some(limit),
            roster,
            grants: Vec::new(),
        }
    } else if t.starts_with("CRAGH3.") {
        let c = verify_envelope(t, "CRAGH3", b"CRAGH3\0", key, MAX_HOST_ENTITLEMENT_BYTES)?;
        exact_keys(
            &c,
            &[
                "version",
                "product",
                "host_id",
                "revision",
                "issued_at",
                "expires_at",
                "grants",
            ],
            403,
        )?;
        let (h, r, i, e) = common_fields(&c, 3)?;
        let grants_v = c
            .get("grants")
            .and_then(Value::as_array)
            .ok_or_else(|| gfail("license_invalid", 403))?;
        if grants_v.is_empty() || grants_v.len() > MAX_HOST_GRANTS {
            return Err(gfail("license_invalid", 403));
        }
        let mut prev = 0;
        let mut grants = Vec::new();
        for g in grants_v {
            exact_keys(g, &["slots", "expires_at"], 403)?;
            let slots = SlotLimit::parse(g.get("slots"))?;
            let exp = safe_int(g.get("expires_at"))
                .filter(|x| *x > prev)
                .ok_or_else(|| gfail("license_invalid", 403))?;
            prev = exp;
            grants.push((slots, exp));
        }
        if e != prev {
            return Err(gfail("license_invalid", 403));
        }
        HostClaims {
            version: 3,
            host_id: h,
            revision: r,
            issued_at: i,
            expires_at: e,
            slot_limit: None,
            roster: Vec::new(),
            grants,
        }
    } else if t.starts_with("CRAGH1.") {
        let c = verify_envelope(t, "CRAGH1", b"CRAGH1\0", key, MAX_SUBSCRIPTION_TOKEN_BYTES)?;
        exact_keys(
            &c,
            &[
                "version",
                "product",
                "host_id",
                "revision",
                "issued_at",
                "expires_at",
                "slot_limit",
            ],
            403,
        )?;
        let (h, r, i, e) = common_fields(&c, 1)?;
        let limit = SlotLimit::parse(c.get("slot_limit"))?;
        HostClaims {
            version: 1,
            host_id: h,
            revision: r,
            issued_at: i,
            expires_at: e,
            slot_limit: Some(limit),
            roster: Vec::new(),
            grants: Vec::new(),
        }
    } else {
        return Err(gfail("license_invalid", 403));
    };
    if claims.host_id != host_id {
        return Err(gfail("license_binding_mismatch", 403));
    }
    if now_s < claims.issued_at {
        return Err(gfail("license_not_yet_valid", 403));
    }
    if !allow_expired && now_s >= claims.expires_at {
        return Err(gfail("license_expired", 403));
    }
    Ok(claims)
}

/// `verifyCragGeminiSlotPermit(permit, claims, key, { expectedHostId, expectedVmId, expectedPayloadKeyId, now })`
/// -> `(seat, permit_sha256)`.
pub fn verify_slot_permit(
    permit_code: &str,
    claims: &HostClaims,
    key: &VerifyingKey,
    expected_host: &str,
    expected_vm: &str,
    expected_payload_key: &str,
    now_s: i64,
) -> GResult<(i64, String)> {
    let trimmed = vm2_catalog::gemini_policy::js::trim(permit_code);
    let p = verify_envelope(
        trimmed,
        "CRAGS1",
        b"CRAGS1\0",
        key,
        MAX_SUBSCRIPTION_TOKEN_BYTES,
    )?;
    exact_keys(
        &p,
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
        403,
    )?;
    let version = safe_int(p.get("version"));
    let host = p.get("host_id").and_then(Value::as_str).unwrap_or("");
    let seat = safe_int(p.get("seat"));
    let vm = p.get("vm_id").and_then(Value::as_str).unwrap_or("");
    let ok = matches!(version, Some(1 | 2))
        && p.get("product").and_then(Value::as_str) == Some(PRODUCT)
        && is_hex64(host)
        && seat.is_some_and(|s| s >= 1)
        && valid_vm_id(vm)
        && p.get("machine_id_hash")
            .and_then(Value::as_str)
            .is_some_and(is_hex64)
        && p.get("payload_key_id")
            .and_then(Value::as_str)
            .is_some_and(is_hex64);
    if !ok {
        return Err(gfail("license_invalid", 403));
    }
    decode_b64url(
        p.get("device_public_key")
            .and_then(Value::as_str)
            .unwrap_or(""),
        Some(32),
        403,
    )?;
    let wk = p.get("wrapped_key").cloned().unwrap_or(Value::Null);
    exact_keys(
        &wk,
        &["ephemeral_public_key", "nonce", "ciphertext", "tag"],
        403,
    )?;
    for (k, n) in [
        ("ephemeral_public_key", 32),
        ("nonce", 12),
        ("ciphertext", 32),
        ("tag", 16),
    ] {
        decode_b64url(
            wk.get(k).and_then(Value::as_str).unwrap_or(""),
            Some(n),
            403,
        )?;
    }
    if host != expected_host || vm != expected_vm || host != claims.host_id {
        return Err(gfail("license_binding_mismatch", 403));
    }
    if p.get("payload_key_id").and_then(Value::as_str) != Some(expected_payload_key) {
        return Err(gfail("license_payload_key_mismatch", 403));
    }
    let seat = seat.unwrap_or(0);
    let sha = sha256_hex(trimmed.as_bytes());
    match claims.version {
        1 => {
            if !claims.slot_limit.is_some_and(|l| l.allows(seat)) {
                return Err(gfail("license_binding_mismatch", 403));
            }
        }
        2 => {
            let in_roster = claims.roster.iter().any(|(s, h)| *s == seat && *h == sha);
            if !claims.slot_limit.is_some_and(|l| l.allows(seat)) || !in_roster {
                return Err(gfail("license_binding_mismatch", 403));
            }
        }
        3 => {
            let Some(live) = effective_granted_slots(&claims.grants, now_s) else {
                return Err(gfail("license_expired", 403));
            };
            if !live.allows(seat) {
                return Err(gfail("license_binding_mismatch", 403));
            }
        }
        _ => return Err(gfail("license_invalid", 403)),
    }
    Ok((seat, sha))
}

/// `parseCragGeminiMachineCode(code)` -> `vm_id`.
pub fn parse_machine_code(code: &str) -> GResult<String> {
    if code.encode_utf16().count() > MAX_SUBSCRIPTION_TOKEN_BYTES || !code.starts_with("CRAGM1.") {
        return Err(gfail("license_invalid", 400));
    }
    // decodeBase64Url / exactKeys always fail with 403, even here.
    let raw = decode_b64url(&code["CRAGM1.".len()..], None, 403)?;
    let parsed = fatal_utf8_json(&raw, 400)?;
    exact_keys(
        &parsed,
        &[
            "version",
            "product",
            "vm_id",
            "machine_id_hash",
            "device_public_key",
        ],
        403,
    )?;
    let vm = parsed.get("vm_id").and_then(Value::as_str).unwrap_or("");
    let ok = safe_int(parsed.get("version")) == Some(1)
        && parsed.get("product").and_then(Value::as_str) == Some(PRODUCT)
        && valid_vm_id(vm)
        && parsed
            .get("machine_id_hash")
            .and_then(Value::as_str)
            .is_some_and(is_hex64);
    if !ok {
        return Err(gfail("license_invalid", 400));
    }
    decode_b64url(
        parsed
            .get("device_public_key")
            .and_then(Value::as_str)
            .unwrap_or(""),
        Some(32),
        403,
    )?;
    Ok(vm.to_owned())
}

/// Claims as the recorder prints them (for goldens).
pub fn claims_json(c: &HostClaims) -> Value {
    let mut m = Map::new();
    m.insert("version".into(), Value::from(c.version));
    m.insert("host_id".into(), Value::from(c.host_id.as_str()));
    m.insert("revision".into(), Value::from(c.revision));
    m.insert("issued_at".into(), Value::from(c.issued_at));
    m.insert("expires_at".into(), Value::from(c.expires_at));
    if let Some(l) = c.slot_limit {
        m.insert("slot_limit".into(), l.to_json());
    }
    m.insert("roster_len".into(), Value::from(c.roster.len()));
    m.insert("grants_len".into(), Value::from(c.grants.len()));
    Value::Object(m)
}
