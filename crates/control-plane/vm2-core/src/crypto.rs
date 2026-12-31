use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use sha2::{Digest, Sha256};

pub const PREFIX: &str = "enc:v1:";
const IV_BYTES: usize = 12;
const TAG_BYTES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct DecryptError(pub String);

fn derive_key(secret: Option<&str>) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(secret.unwrap_or("undefined").as_bytes());
    h.finalize().into()
}

pub fn encrypt_string(plain: &str, secret: Option<&str>) -> String {
    let mut iv = [0u8; IV_BYTES];
    fill_random(&mut iv);
    encrypt_with_iv(plain, secret, &iv)
}

pub fn encrypt_with_iv(plain: &str, secret: Option<&str>, iv: &[u8; IV_BYTES]) -> String {
    let key = derive_key(secret);
    let cipher = Aes256Gcm::new_from_slice(&key).unwrap_or_else(|_| unreachable!("32-byte key"));
    // aes-gcm appends the 16-byte tag to the ciphertext.
    let sealed = cipher
        .encrypt(
            Nonce::from_slice(iv),
            Payload {
                msg: plain.as_bytes(),
                aad: &[],
            },
        )
        .unwrap_or_default();
    let (ct, tag) = sealed.split_at(sealed.len().saturating_sub(TAG_BYTES));
    let b64 = base64::engine::general_purpose::STANDARD;
    format!(
        "{PREFIX}{}:{}:{}",
        b64.encode(iv),
        b64.encode(tag),
        b64.encode(ct)
    )
}

pub fn decrypt_string(value: &str, secret: Option<&str>) -> Result<String, DecryptError> {
    let Some(rest) = value.strip_prefix(PREFIX) else {
        return Ok(value.to_owned());
    };
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.len() != 3 {
        return Err(DecryptError("invalid encrypted payload format".to_owned()));
    }
    let iv = node_base64_decode(parts[0]);
    if iv.len() != IV_BYTES {
        return Err(DecryptError(format!(
            "invalid AES-256-GCM IV length: expected {IV_BYTES}, got {}",
            iv.len()
        )));
    }
    let tag = node_base64_decode(parts[1]);
    if tag.len() != TAG_BYTES {
        return Err(DecryptError(format!(
            "invalid AES-256-GCM auth tag length: expected {TAG_BYTES}, got {}",
            tag.len()
        )));
    }
    let mut sealed = node_base64_decode(parts[2]);
    sealed.extend_from_slice(&tag);
    let key = derive_key(secret);
    let cipher = Aes256Gcm::new_from_slice(&key).unwrap_or_else(|_| unreachable!("32-byte key"));
    let plain = cipher
        .decrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: &sealed,
                aad: &[],
            },
        )
        .map_err(|_| DecryptError("Unsupported state or unable to authenticate data".to_owned()))?;
    Ok(String::from_utf8_lossy(&plain).into_owned())
}

pub fn is_encrypted(value: &str) -> bool {
    value.starts_with(PREFIX)
}

pub fn maybe_encrypt(plain: &str, secret: Option<&str>) -> String {
    match secret.filter(|s| !s.is_empty()) {
        Some(s) => encrypt_string(plain, Some(s)),
        None => plain.to_owned(),
    }
}

pub fn maybe_decrypt(value: &str, secret: Option<&str>) -> Result<String, DecryptError> {
    if is_encrypted(value) {
        decrypt_string(value, secret)
    } else {
        Ok(value.to_owned())
    }
}

pub fn node_base64_decode(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

fn fill_random(buf: &mut [u8]) {
    use aes_gcm::aead::OsRng;
    use aes_gcm::aead::rand_core::RngCore as _;
    OsRng.fill_bytes(buf);
}
