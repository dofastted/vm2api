//! Nonces expire at timestamp+180s (max 65,536; reject when full rather than evicting live entries).

use crate::classify::ClientClass;
use crate::js;
use crate::patterns::RELAY_HEADER;
use hmac::{Hmac, Mac};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};

pub const CLIENT_ADMISSION_HEADER: &str = "x-sub2-client-admission";
pub const SECRET_ENV: &str = "VM2_CLIENT_ADMISSION_SECRET";
pub const WINDOW_SECONDS: i64 = 180;
pub const MAX_NONCES: usize = 65_536;
const MIN_SECRET_BYTES: usize = 32;
const MAX_HEADER_LEN: usize = 256;
const SIGNED_PATHS: [&str; 2] = ["/v1/messages", "/v1/messages/count_tokens"];

pub fn body_digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn secret_from_env() -> Vec<u8> {
    std::env::var_os(SECRET_ENV)
        .map(|v| v.to_string_lossy().into_owned().into_bytes())
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RelayReject {
    Secret,
    Format,
    Stale,
    Path,
    Digest,
    Signature,
    Replay,
    Capacity,
}

impl RelayReject {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Secret => "secret",
            Self::Format => "format",
            Self::Stale => "stale",
            Self::Path => "path",
            Self::Digest => "digest",
            Self::Signature => "signature",
            Self::Replay => "replay",
            Self::Capacity => "capacity",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayVerdict {
    Absent,
    Accepted(ClientClass),
    Rejected(RelayReject),
}

#[derive(Clone, Copy, Debug)]
pub struct RelayRequest<'a> {
    pub header: Option<&'a str>,
    pub method: &'a str,
    pub url: &'a str,
    pub body_digest: Option<&'a str>,
}

#[derive(Default)]
struct NonceStore {
    order: VecDeque<(String, i64)>,
    live: HashSet<String>,
}

pub struct RelayVerifier {
    max_nonces: usize,
    nonces: Mutex<NonceStore>,
}

impl Default for RelayVerifier {
    fn default() -> Self {
        Self::new(MAX_NONCES)
    }
}

impl RelayVerifier {
    pub fn new(max_nonces: usize) -> Self {
        Self {
            max_nonces,
            nonces: Mutex::new(NonceStore::default()),
        }
    }

    pub fn held(&self) -> usize {
        self.nonces.lock().order.len()
    }

    pub fn verify(&self, req: &RelayRequest<'_>, secret: &[u8], now_ms: i64) -> RelayVerdict {
        let Some(header) = req.header else {
            return RelayVerdict::Absent;
        };
        let reject = RelayVerdict::Rejected;
        if secret.len() < MIN_SECRET_BYTES {
            return reject(RelayReject::Secret);
        }
        if js::utf16_len(header) > MAX_HEADER_LEN {
            return reject(RelayReject::Format);
        }
        let Some(caps) = RELAY_HEADER.captures(header) else {
            return reject(RelayReject::Format);
        };
        let group = |i: usize| caps.get(i).map_or("", |m| m.as_str());
        let (timestamp, nonce, client, signature) = (group(1), group(2), group(3), group(4));
        let Some(client) = ClientClass::parse(client) else {
            return reject(RelayReject::Format);
        };
        let now = now_ms.div_euclid(1000);
        let ts: i64 = timestamp.parse().unwrap_or(i64::MAX);
        if (now - ts).abs() > WINDOW_SECONDS {
            return reject(RelayReject::Stale);
        }
        let path = req.url.split('?').next().unwrap_or("");
        if req.method != "POST" || !SIGNED_PATHS.contains(&path) {
            return reject(RelayReject::Path);
        }
        let Some(digest) = req.body_digest else {
            return reject(RelayReject::Digest);
        };
        let message = [
            "vm2-client-admission-v1",
            req.method,
            path,
            timestamp,
            nonce,
            client.as_str(),
            digest,
        ]
        .join("\n");
        let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else {
            return reject(RelayReject::Secret);
        };
        mac.update(message.as_bytes());
        let Ok(sig) = hex::decode(signature) else {
            return reject(RelayReject::Format);
        };
        if mac.verify_slice(&sig).is_err() {
            return reject(RelayReject::Signature);
        }
        let mut store = self.nonces.lock();
        // Insertion order tracks verify time, so expiries are nearly sorted: stop at the first live entry.
        while let Some((_, expiry)) = store.order.front() {
            if *expiry >= now {
                break;
            }
            if let Some((key, _)) = store.order.pop_front() {
                store.live.remove(&key);
            }
        }
        if store.live.contains(nonce) {
            return reject(RelayReject::Replay);
        }
        if store.order.len() >= self.max_nonces {
            return reject(RelayReject::Capacity);
        }
        store.live.insert(nonce.to_string());
        store
            .order
            .push_back((nonce.to_string(), ts + WINDOW_SECONDS));
        RelayVerdict::Accepted(client)
    }
}
