use crate::jscompat_local::{node_base64_decode, node_hex_decode, random_bytes, timing_safe_eq};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use sha2::{Digest, Sha256};

const SCRYPT_N: u64 = 16_384;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;
const KEYLEN: usize = 32;
const SCRYPT_MAXMEM: u128 = 32 * 1024 * 1024;

fn scrypt_raw(password: &[u8], salt: &[u8], n: u64, r: u32, p: u32, len: usize) -> Option<Vec<u8>> {
    if n < 2 || !n.is_power_of_two() || r == 0 || p == 0 {
        return None;
    }
    if u64::from(r) * u64::from(p) >= 1 << 30 {
        return None;
    }
    let log_n = n.trailing_zeros();
    if 16 * u64::from(r) <= 63 && u64::from(log_n) >= 16 * u64::from(r) {
        return None;
    }
    let mem =
        128u128 * u128::from(r) * (u128::from(n) + 2) + 128u128 * u128::from(r) * u128::from(p);
    if mem > SCRYPT_MAXMEM {
        return None;
    }
    // `len` in `Params` only bounds the PHC string output; the derived length is `out.len()`.
    let params = scrypt::Params::new(log_n as u8, r, p, len.clamp(10, 64)).ok()?;
    let mut out = vec![0u8; len];
    scrypt::scrypt(password, salt, &params, &mut out).ok()?;
    Some(out)
}

pub fn hash_password(password: &str) -> String {
    let salt = random_bytes::<16>();
    let hash = scrypt_raw(
        password.as_bytes(),
        &salt,
        SCRYPT_N,
        SCRYPT_R,
        SCRYPT_P,
        KEYLEN,
    )
    .expect("default scrypt parameters are valid");
    format!(
        "scrypt${SCRYPT_N}${SCRYPT_R}${SCRYPT_P}${}${}",
        hex::encode(salt),
        hex::encode(hash)
    )
}

fn scrypt_param(part: &str) -> Option<f64> {
    let n = crate::config::js_number(part);
    n.is_finite().then_some(n)
}

pub fn verify_password(password: &str, stored: Option<&str>) -> bool {
    let stored = stored.unwrap_or("");
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() != 6 || parts[0] != "scrypt" {
        return false;
    }
    let (Some(n), Some(r), Some(p)) = (
        scrypt_param(parts[1]),
        scrypt_param(parts[2]),
        scrypt_param(parts[3]),
    ) else {
        return false;
    };
    let salt = node_hex_decode(parts[4]);
    let expected = node_hex_decode(parts[5]);
    if salt.is_empty() || expected.is_empty() {
        return false;
    }
    if n.fract() != 0.0 || r.fract() != 0.0 || p.fract() != 0.0 || n < 0.0 || r < 0.0 || p < 0.0 {
        return false;
    }
    if r > f64::from(u32::MAX) || p > f64::from(u32::MAX) || n > u64::MAX as f64 {
        return false;
    }
    match scrypt_raw(
        password.as_bytes(),
        &salt,
        n as u64,
        r as u32,
        p as u32,
        expected.len(),
    ) {
        Some(actual) => timing_safe_eq(&actual, &expected),
        None => false,
    }
}

const ENC_PREFIX: &str = "enc:v1:";

/// Fallback literal `"undefined"` preserves compatibility with existing encrypted DB values.
pub fn db_secret_from_env(env: &crate::config::Env) -> String {
    env.first_non_empty(&["VM2API_DB_SECRET", "KIN_DB_SECRET"])
        .unwrap_or("undefined")
        .to_owned()
}

fn derive_key(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

pub fn encrypt_string(plain: &str, secret: &str) -> String {
    let cipher = Aes256Gcm::new_from_slice(&derive_key(secret)).expect("32-byte key");
    let iv = random_bytes::<12>();
    let sealed = cipher
        .encrypt(Nonce::from_slice(&iv), plain.as_bytes())
        .expect("AES-GCM encryption cannot fail for in-memory input");
    let (ct, tag) = sealed.split_at(sealed.len() - 16);
    let b64 = base64::engine::general_purpose::STANDARD;
    format!(
        "{ENC_PREFIX}{}:{}:{}",
        b64.encode(iv),
        b64.encode(tag),
        b64.encode(ct)
    )
}

pub fn decrypt_string(value: &str, secret: &str) -> Result<String, String> {
    let Some(rest) = value.strip_prefix(ENC_PREFIX) else {
        return Ok(value.to_owned());
    };
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.len() != 3 {
        return Err("invalid encrypted payload format".to_owned());
    }
    let iv = node_base64_decode(parts[0]);
    if iv.len() != 12 {
        return Err(format!(
            "invalid AES-256-GCM IV length: expected 12, got {}",
            iv.len()
        ));
    }
    let tag = node_base64_decode(parts[1]);
    if tag.len() != 16 {
        return Err(format!(
            "invalid AES-256-GCM auth tag length: expected 16, got {}",
            tag.len()
        ));
    }
    let mut sealed = node_base64_decode(parts[2]);
    sealed.extend_from_slice(&tag);
    let cipher = Aes256Gcm::new_from_slice(&derive_key(secret)).expect("32-byte key");
    let plain = cipher
        .decrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: &sealed,
                aad: &[],
            },
        )
        .map_err(|_| "Unsupported state or unable to authenticate data".to_owned())?;
    Ok(String::from_utf8_lossy(&plain).into_owned())
}
