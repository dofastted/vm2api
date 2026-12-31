use crate::error::{Result, StoreError};
use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::{AeadInPlace, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Nonce, Tag};
use base64::Engine as _;
use sha2::{Digest, Sha256};

pub const PREFIX: &str = "enc:v1:";
const IV_BYTES: usize = 12;
const AUTH_TAG_BYTES: usize = 16;
pub const AUTH_FAILED_MESSAGE: &str = "Unsupported state or unable to authenticate data";

pub fn db_secret_from_env() -> Option<String> {
    ["VM2API_DB_SECRET", "KIN_DB_SECRET"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty())
}

/// `None` hashes `"undefined"` to match legacy key derivation.
pub fn derive_key(secret: Option<&str>) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(&Sha256::digest(secret.unwrap_or("undefined").as_bytes()));
    out
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn node_base64_decode(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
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
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    out
}

pub fn encrypt_string_with_iv(plain: &str, secret: Option<&str>, iv: [u8; IV_BYTES]) -> String {
    let key = derive_key(secret);
    let cipher = Aes256Gcm::new_from_slice(&key).expect("32-byte key");
    let mut buf = plain.as_bytes().to_vec();
    let tag = cipher
        .encrypt_in_place_detached(Nonce::from_slice(&iv), b"", &mut buf)
        .expect("AES-GCM encryption cannot fail for in-memory buffers");
    format!("{PREFIX}{}:{}:{}", b64(&iv), b64(tag.as_slice()), b64(&buf))
}

pub fn encrypt_string(plain: &str, secret: Option<&str>) -> String {
    let mut iv = [0u8; IV_BYTES];
    OsRng.fill_bytes(&mut iv);
    encrypt_string_with_iv(plain, secret, iv)
}

pub fn is_encrypted(value: &str) -> bool {
    value.starts_with(PREFIX)
}

pub fn decrypt_string(value: &str, secret: Option<&str>) -> Result<String> {
    let Some(rest) = value.strip_prefix(PREFIX) else {
        return Ok(value.to_string());
    };
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.len() != 3 {
        return Err(StoreError::Crypto(
            "invalid encrypted payload format".to_string(),
        ));
    }
    let iv = node_base64_decode(parts[0]);
    if iv.len() != IV_BYTES {
        return Err(StoreError::Crypto(format!(
            "invalid AES-256-GCM IV length: expected {IV_BYTES}, got {}",
            iv.len()
        )));
    }
    let tag = node_base64_decode(parts[1]);
    if tag.len() != AUTH_TAG_BYTES {
        return Err(StoreError::Crypto(format!(
            "invalid AES-256-GCM auth tag length: expected {AUTH_TAG_BYTES}, got {}",
            tag.len()
        )));
    }
    let key = derive_key(secret);
    let cipher = Aes256Gcm::new_from_slice(&key).expect("32-byte key");
    let mut buf = node_base64_decode(parts[2]);
    cipher
        .decrypt_in_place_detached(Nonce::from_slice(&iv), b"", &mut buf, Tag::from_slice(&tag))
        .map_err(|_| StoreError::Crypto(AUTH_FAILED_MESSAGE.to_string()))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[derive(Clone, Debug, Default)]
pub struct SecretBox {
    secret: Option<String>,
}

impl SecretBox {
    pub fn new(secret: Option<String>) -> Self {
        Self {
            secret: secret.filter(|s| !s.is_empty()),
        }
    }

    pub fn from_env() -> Self {
        Self::new(db_secret_from_env())
    }

    pub fn enabled(&self) -> bool {
        self.secret.is_some()
    }

    pub fn maybe_encrypt(&self, plain: Option<&str>) -> Option<String> {
        let plain = plain?;
        Some(if self.enabled() {
            encrypt_string(plain, self.secret.as_deref())
        } else {
            plain.to_string()
        })
    }

    pub fn maybe_decrypt(&self, value: Option<&str>) -> Result<Option<String>> {
        match value {
            None => Ok(None),
            Some(v) if is_encrypted(v) => decrypt_string(v, self.secret.as_deref()).map(Some),
            Some(v) => Ok(Some(v.to_string())),
        }
    }
}
