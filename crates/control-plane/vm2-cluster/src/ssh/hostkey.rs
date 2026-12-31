use base64::Engine as _;
use sha2::{Digest, Sha256};

pub fn host_key_digest(key_blob: &[u8]) -> String {
    let d = Sha256::digest(key_blob);
    let b = base64::engine::general_purpose::STANDARD.encode(d);
    format!("SHA256:{}", b.trim_end_matches('='))
}

pub fn host_key_algorithm(key_blob: &[u8]) -> String {
    if key_blob.len() < 4 {
        return "unknown".into();
    }
    let n = u32::from_be_bytes([key_blob[0], key_blob[1], key_blob[2], key_blob[3]]) as usize;
    let Some(name) = key_blob.get(4..4 + n) else {
        return "unknown".into();
    };
    match std::str::from_utf8(name) {
        Ok(s) if KNOWN_KEY_TYPES.contains(&s) => s.to_string(),
        _ => "unknown".into(),
    }
}

const KNOWN_KEY_TYPES: &[&str] = &[
    "ssh-ed25519",
    "ssh-rsa",
    "ssh-dss",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
];
