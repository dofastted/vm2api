//! RFC 4226 (HOTP) / RFC 6238 (TOTP), a port of `src/lib/core/totp.mjs` (lines 11-197, 249-260:
//! `normalizeSecret`, `decodeSecret`, `encodeSecret`, `generateSecret`, `hotp`, `counterFor`,
//! `generateCode`, `matchCounter`, `validate`, `timeRemaining`, `buildOtpauthUri`).

use crate::jscompat_local::{encode_uri_component, form_urlencode, random_bytes, timing_safe_eq};
use hmac::{Hmac, Mac};

const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub const DEFAULT_DIGITS: u32 = 6;
pub const DEFAULT_PERIOD: u64 = 30;
pub const DEFAULT_SKEW: i64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
    Sha1,
    Sha256,
    Sha512,
}

impl Algorithm {
    pub fn as_str(self) -> &'static str {
        match self {
            Algorithm::Sha1 => "SHA1",
            Algorithm::Sha256 => "SHA256",
            Algorithm::Sha512 => "SHA512",
        }
    }
}

/// `TotpError` (`code` + message).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TotpError {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for TotpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TotpError {}

fn invalid_secret(detail: Option<String>) -> TotpError {
    TotpError {
        code: "invalid_secret",
        message: match detail {
            Some(d) => format!("invalid base32 secret: {d}"),
            None => "invalid base32 secret".to_owned(),
        },
    }
}

/// `parseAlgorithm(value)`.
pub fn parse_algorithm(value: Option<&str>) -> Result<Algorithm, TotpError> {
    let raw = value.unwrap_or("");
    let name = crate::jscompat_local::js_trim(raw).to_uppercase();
    match name.as_str() {
        "" | "SHA1" => Ok(Algorithm::Sha1),
        "SHA256" => Ok(Algorithm::Sha256),
        "SHA512" => Ok(Algorithm::Sha512),
        _ => Err(TotpError {
            code: "invalid_algorithm",
            message: format!(
                "unsupported algorithm {}",
                serde_json::to_string(raw).unwrap_or_default()
            ),
        }),
    }
}

/// Options as accepted by `normalizeOptions` (JS numbers; validated on use).
#[derive(Clone, Debug, Default)]
pub struct TotpOptions {
    pub digits: Option<f64>,
    pub period: Option<f64>,
    pub algorithm: Option<String>,
    pub skew: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Normalized {
    pub digits: u32,
    pub period: u64,
    pub algorithm: Algorithm,
    pub skew: i64,
}

fn is_integer(v: f64) -> bool {
    v.is_finite() && v.fract() == 0.0
}

/// `normalizeOptions(opts)`.
pub fn normalize_options(opts: &TotpOptions) -> Result<Normalized, TotpError> {
    let digits = opts.digits.unwrap_or(f64::from(DEFAULT_DIGITS));
    let period = opts.period.unwrap_or(DEFAULT_PERIOD as f64);
    if !is_integer(digits) || !(1.0..=10.0).contains(&digits) {
        return Err(TotpError {
            code: "invalid_digits",
            message: "digits must be an integer between 1 and 10".to_owned(),
        });
    }
    if !is_integer(period) || period < 1.0 {
        return Err(TotpError {
            code: "invalid_period",
            message: "period must be a positive integer".to_owned(),
        });
    }
    let skew = opts.skew.unwrap_or(DEFAULT_SKEW as f64);
    if !is_integer(skew) || skew < 0.0 {
        return Err(TotpError {
            code: "invalid_skew",
            message: "skew must be a non-negative integer".to_owned(),
        });
    }
    Ok(Normalized {
        digits: digits as u32,
        period: period as u64,
        algorithm: parse_algorithm(opts.algorithm.as_deref())?,
        skew: skew as i64,
    })
}

/// `normalizeSecret(secret)`: strips space, dash, `=`, tab, CR, LF; upper-cases a-z.
pub fn normalize_secret(secret: &str) -> String {
    secret
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '=' | '\t' | '\r' | '\n'))
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// `decodeSecret(secret)`.
pub fn decode_secret(secret: &str) -> Result<Vec<u8>, TotpError> {
    let norm = normalize_secret(secret);
    if norm.is_empty() {
        return Err(invalid_secret(None));
    }
    let mut bytes = Vec::with_capacity(norm.len() * 5 / 8);
    let mut bits = 0u32;
    let mut value: u32 = 0;
    for ch in norm.chars() {
        let Some(idx) = (ch.is_ascii())
            .then(|| BASE32_ALPHABET.iter().position(|&b| b == ch as u8))
            .flatten()
        else {
            return Err(invalid_secret(Some(format!(
                "illegal character {}",
                serde_json::to_string(&ch.to_string()).unwrap_or_default()
            ))));
        };
        // JS: `value = (value << 5) | idx` on int32; only the low bits are ever read back.
        value = (value << 5) | idx as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push(((value >> bits) & 0xff) as u8);
        }
    }
    if bits > 0 && (value & ((1 << bits) - 1)) != 0 {
        return Err(invalid_secret(Some("non-zero padding bits".to_owned())));
    }
    if bytes.is_empty() {
        return Err(invalid_secret(Some("decodes to an empty key".to_owned())));
    }
    Ok(bytes)
}

/// `encodeSecret(key)`: unpadded base32.
pub fn encode_secret(key: &[u8]) -> String {
    let mut out = String::with_capacity(key.len().div_ceil(5) * 8);
    let mut bits = 0u32;
    let mut value: u32 = 0;
    for &byte in key {
        value = (value << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(BASE32_ALPHABET[((value >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(BASE32_ALPHABET[((value << (5 - bits)) & 0x1f) as usize] as char);
    }
    out
}

/// `generateSecret(bytes = 20)`.
pub fn generate_secret() -> String {
    encode_secret(&random_bytes::<20>())
}

fn hmac_digest(algorithm: Algorithm, key: &[u8], msg: &[u8]) -> Vec<u8> {
    match algorithm {
        Algorithm::Sha1 => {
            let mut m = Hmac::<sha1::Sha1>::new_from_slice(key).expect("hmac accepts any key");
            m.update(msg);
            m.finalize().into_bytes().to_vec()
        }
        Algorithm::Sha256 => {
            let mut m = Hmac::<sha2::Sha256>::new_from_slice(key).expect("hmac accepts any key");
            m.update(msg);
            m.finalize().into_bytes().to_vec()
        }
        Algorithm::Sha512 => {
            let mut m = Hmac::<sha2::Sha512>::new_from_slice(key).expect("hmac accepts any key");
            m.update(msg);
            m.finalize().into_bytes().to_vec()
        }
    }
}

/// `hotp(key, counter, digits, algorithm)`.
pub fn hotp(key: &[u8], counter: u64, digits: u32, algorithm: Algorithm) -> String {
    let sum = hmac_digest(algorithm, key, &counter.to_be_bytes());
    let offset = (sum[sum.len() - 1] & 0x0f) as usize;
    let bin = (u32::from(sum[offset] & 0x7f) << 24)
        | (u32::from(sum[offset + 1]) << 16)
        | (u32::from(sum[offset + 2]) << 8)
        | u32::from(sum[offset + 3]);
    let modulo = 10u64.pow(digits);
    format!(
        "{:0width$}",
        u64::from(bin) % modulo,
        width = digits as usize
    )
}

/// `counterFor(at, period)`: `None` for a negative step (JS then throws in `hotp`).
pub fn counter_for(at_ms: i64, period: u64) -> i64 {
    let seconds = at_ms.div_euclid(1000);
    seconds.div_euclid(period.max(1) as i64)
}

/// `timeRemaining(at, period)` in milliseconds.
pub fn time_remaining(at_ms: i64, period: u64) -> i64 {
    let p = period.max(1) as i64;
    let seconds = at_ms.div_euclid(1000);
    (p - seconds.rem_euclid(p)) * 1000
}

/// `generateCode(secret, at, opts)`.
pub fn generate_code(secret: &str, at_ms: i64, opts: &TotpOptions) -> Result<String, TotpError> {
    let o = normalize_options(opts)?;
    let key = decode_secret(secret)?;
    let counter = counter_for(at_ms, o.period);
    if counter < 0 {
        return Err(TotpError {
            code: "invalid_counter",
            message: "counter out of range".to_owned(),
        });
    }
    Ok(hotp(&key, counter as u64, o.digits, o.algorithm))
}

/// `matchCounter(code, secret, at, opts)`: the matching time step, or `None`.
/// `code` is the JS value already stringified (`String(code ?? '')`).
pub fn match_counter(
    code: &str,
    secret: &str,
    at_ms: i64,
    opts: &TotpOptions,
) -> Result<Option<i64>, TotpError> {
    let o = normalize_options(opts)?;
    let key = decode_secret(secret)?;
    let trimmed = crate::jscompat_local::js_trim(code);
    if trimmed.encode_utf16().count() != o.digits as usize {
        return Ok(None);
    }
    let center = counter_for(at_ms, o.period);
    for delta in -o.skew..=o.skew {
        let counter = center + delta;
        if counter < 0 {
            continue;
        }
        if timing_safe_eq(
            hotp(&key, counter as u64, o.digits, o.algorithm).as_bytes(),
            trimmed.as_bytes(),
        ) {
            return Ok(Some(counter));
        }
    }
    Ok(None)
}

/// `buildOtpauthUri({ secret, issuer, account, ...opts })`.
pub fn build_otpauth_uri(
    secret: &str,
    issuer: &str,
    account: &str,
    opts: &TotpOptions,
) -> Result<String, TotpError> {
    let o = normalize_options(opts)?;
    let normalized = normalize_secret(secret);
    decode_secret(&normalized)?;
    let label = if issuer.is_empty() {
        account.to_owned()
    } else {
        format!("{issuer}:{account}")
    };
    let mut params = vec![format!("secret={}", form_urlencode(&normalized))];
    if !issuer.is_empty() {
        params.push(format!("issuer={}", form_urlencode(issuer)));
    }
    params.push(format!("algorithm={}", o.algorithm.as_str()));
    params.push(format!("digits={}", o.digits));
    params.push(format!("period={}", o.period));
    Ok(format!(
        "otpauth://totp/{}?{}",
        encode_uri_component(&label),
        params.join("&")
    ))
}
