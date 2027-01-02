//! Lossless AES-256-GCM envelope encryption for Anthropic `thinking.signature`.
//!
//! - When disabled (default), hot paths perform a single `ArcSwap::load()` (~1–2 ns)
//!   with zero allocations and keep upstream/downstream wire bytes unchanged.
//! - Keys live exclusively in the local VPS keyring file (0600, never in PG/backups).
//! - Nonce layout: `64-bit CSPRNG epoch_prefix || 32-bit AtomicU32 counter`,
//!   re-drawing the prefix before counter hits `2^31` (NIST SP 800-38D safe across
//!   restarts and blue-green overlap).
//! - Inner plaintext: `[proto_tag: u8, acct_len: u8, acct_utf8, raw_signature_utf8]`
//!   for 100% byte-exact lossless round-trip and restart-proof owner recovery.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use compact_str::CompactString;
use gateway_ir::VendorProto;
use parking_lot::{Mutex, RwLock};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::crypto_util::hex_encode_lower;

pub const PLUGIN_ID: &str = "anthropic-thinking-signature";
pub const PLUGIN_NAME: &str = "Anthropic 思考签名加密";
pub const PLUGIN_VERSION: &str = "1.0.0";
pub const PLUGIN_CATEGORY: &str = "security";
pub const ENVELOPE_PREFIX: &str = "v2sig1.";
pub const MAX_RETIRED_KEYS: usize = 3;
pub const ALGORITHM_NAME: &str = "AES-256-GCM";
pub const ENVELOPE_VERSION: &str = "v2sig1";
pub const NONCE_SCHEME: &str = "64b-epoch-32b-counter";
pub const DAILY_TIMEZONE: &str = "Asia/Shanghai";

const KEY_LEN: usize = 32;
const KEY_ID_HEX_LEN: usize = 8;
const NONCE_LEN: usize = 12;
const NONCE_COUNTER_ROTATE_AT: u32 = 0x8000_0000;
const AAD_PREFIX: &[u8] = b"vm2api:thinking-sig:v1:";
const KID_DOMAIN: &[u8] = b"vm2api:thinking-sig:kid:v1:";
const FP_DOMAIN: &[u8] = b"vm2api:thinking-sig:fp:v1:";
const PROTO_TAG_ANTHROPIC: u8 = 1;
const PROTO_TAG_GEMINI: u8 = 2;
const UTC8_OFFSET_MS: i64 = 8 * 3600 * 1000;
const MS_PER_DAY: i64 = 86_400_000;

/// Raw 256-bit key bytes zeroized automatically on drop.
#[derive(Clone)]
pub struct RawKeyBytes([u8; KEY_LEN]);

impl RawKeyBytes {
    pub fn generate() -> Result<Self, &'static str> {
        let rng = SystemRandom::new();
        let mut buf = [0u8; KEY_LEN];
        rng.fill(&mut buf).map_err(|_| "thinking_sig_rng_failed")?;
        Ok(Self(buf))
    }

    pub fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }

    pub fn key_id(&self) -> String {
        let mut pre = [0u8; KID_DOMAIN.len() + KEY_LEN];
        pre[..KID_DOMAIN.len()].copy_from_slice(KID_DOMAIN);
        pre[KID_DOMAIN.len()..].copy_from_slice(&self.0);
        let d = digest(&SHA256, &pre);
        pre.zeroize();
        hex_encode_lower(&d.as_ref()[..4])
    }

    pub fn fingerprint_sha256(&self) -> String {
        let mut pre = [0u8; FP_DOMAIN.len() + KEY_LEN];
        pre[..FP_DOMAIN.len()].copy_from_slice(FP_DOMAIN);
        pre[FP_DOMAIN.len()..].copy_from_slice(&self.0);
        let d = digest(&SHA256, &pre);
        pre.zeroize();
        hex_encode_lower(&d.as_ref()[..8])
    }

    fn build_aead_key(&self) -> Result<LessSafeKey, &'static str> {
        let unbound =
            UnboundKey::new(&AES_256_GCM, &self.0).map_err(|_| "thinking_sig_invalid_key")?;
        Ok(LessSafeKey::new(unbound))
    }
}

impl Drop for RawKeyBytes {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl std::fmt::Debug for RawKeyBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RawKeyBytes([REDACTED])")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyMeta {
    pub key_id: String,
    pub fingerprint_sha256: String,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetiredKeyMeta {
    pub key_id: String,
    pub fingerprint_sha256: String,
    pub created_at: String,
    pub retired_at: String,
}

#[derive(Clone, Debug)]
pub struct ActiveKeyMaterial {
    pub key_id: String,
    pub fingerprint_sha256: String,
    pub created_at: String,
    pub raw: RawKeyBytes,
}

#[derive(Clone, Debug)]
pub struct RetiredKeyMaterial {
    pub key_id: String,
    pub fingerprint_sha256: String,
    pub created_at: String,
    pub retired_at: String,
    pub raw: RawKeyBytes,
}

#[derive(Clone, Debug, Default)]
pub struct CipherConfigInput {
    pub configured_enabled: bool,
    pub strip_unencrypted_inbound: bool,
    pub key_missing: bool,
    pub active_key: Option<ActiveKeyMaterial>,
    pub retired_keys: Vec<RetiredKeyMaterial>,
}

struct NonceEpoch {
    prefix: [u8; 8],
    counter: AtomicU32,
}

struct EpochNonceGen {
    epoch: ArcSwap<NonceEpoch>,
    rotate_lock: Mutex<()>,
}

impl EpochNonceGen {
    fn new() -> Result<Self, &'static str> {
        Ok(Self {
            epoch: ArcSwap::from_pointee(Self::fresh_epoch()?),
            rotate_lock: Mutex::new(()),
        })
    }

    fn fresh_epoch() -> Result<NonceEpoch, &'static str> {
        let rng = SystemRandom::new();
        let mut prefix = [0u8; 8];
        rng.fill(&mut prefix)
            .map_err(|_| "thinking_sig_rng_failed")?;
        Ok(NonceEpoch {
            prefix,
            counter: AtomicU32::new(0),
        })
    }

    fn next(&self) -> Result<[u8; NONCE_LEN], &'static str> {
        loop {
            let cur = self.epoch.load();
            let c = cur.counter.fetch_add(1, Ordering::Relaxed);
            if c < NONCE_COUNTER_ROTATE_AT {
                let mut nonce = [0u8; NONCE_LEN];
                nonce[..8].copy_from_slice(&cur.prefix);
                nonce[8..].copy_from_slice(&c.to_be_bytes());
                return Ok(nonce);
            }
            // Rotate under mutex; re-check so only one thread draws a fresh epoch.
            let _g = self.rotate_lock.lock();
            if self.epoch.load().counter.load(Ordering::Relaxed) >= NONCE_COUNTER_ROTATE_AT {
                let next_epoch = Arc::new(Self::fresh_epoch()?);
                self.epoch.store(next_epoch);
            }
        }
    }
}

struct ActiveCipherKey {
    key_id: [u8; KEY_ID_HEX_LEN],
    meta: KeyMeta,
    aead_key: LessSafeKey,
    nonce_gen: EpochNonceGen,
}

#[derive(Default)]
pub struct CipherSnapshot {
    pub configured_enabled: bool,
    pub effective_enabled: bool,
    pub strip_unencrypted_inbound: bool,
    pub key_missing: bool,
    pub load_error: bool,
    active_key: Option<Arc<ActiveCipherKey>>,
    retired_meta: Vec<RetiredKeyMeta>,
    decrypt_ring: HashMap<String, (LessSafeKey, bool)>,
}

impl CipherSnapshot {
    pub fn active_meta(&self) -> Option<&KeyMeta> {
        self.active_key.as_ref().map(|k| &k.meta)
    }

    pub fn retired_meta(&self) -> &[RetiredKeyMeta] {
        &self.retired_meta
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecryptedSignature {
    pub proto: VendorProto,
    pub origin_account_id: Option<CompactString>,
    pub raw_signature: String,
    pub used_retired_key: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfTestReport {
    pub ok: bool,
    pub key_id: String,
    pub sample_plain_bytes: usize,
    pub sample_encrypted_bytes: usize,
    pub lossless_verified: bool,
    pub tamper_rejected: bool,
    pub encrypt_us: u64,
    pub decrypt_us: u64,
    pub tested_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DailyStatsSnapshot {
    pub date: String,
    pub timezone: String,
    // Thinking dimension
    pub outbound_thinking_responses: u64,
    pub outbound_thinking_blocks: u64,
    pub outbound_redacted_thinking_blocks: u64,
    pub inbound_thinking_requests: u64,
    pub inbound_thinking_blocks: u64,
    // Signature dimension
    pub outbound_signatures: u64,
    pub inbound_encrypted_signatures: u64,
    pub inbound_plaintext_signatures: u64,
    // Cipher dimension
    pub encrypted_count: u64,
    pub encrypted_stream_count: u64,
    pub encrypted_non_stream_count: u64,
    pub decrypted_count: u64,
    pub decrypted_active_key_count: u64,
    pub decrypted_retired_key_count: u64,
    pub decrypt_failed_count: u64,
    pub plaintext_passthrough_count: u64,
    pub plaintext_stripped_count: u64,
    pub plain_signature_bytes: u64,
    pub encrypted_signature_bytes: u64,
    pub last_encrypt_at_ms: Option<u64>,
    pub last_decrypt_at_ms: Option<u64>,
    pub last_op_duration_ns: Option<u64>,
}

impl Default for DailyStatsSnapshot {
    fn default() -> Self {
        Self::empty_for_date(format_utc8_date(utc8_day_index(now_epoch_ms())))
    }
}

impl DailyStatsSnapshot {
    pub fn empty_for_date(date: String) -> Self {
        Self {
            date,
            timezone: DAILY_TIMEZONE.to_owned(),
            outbound_thinking_responses: 0,
            outbound_thinking_blocks: 0,
            outbound_redacted_thinking_blocks: 0,
            inbound_thinking_requests: 0,
            inbound_thinking_blocks: 0,
            outbound_signatures: 0,
            inbound_encrypted_signatures: 0,
            inbound_plaintext_signatures: 0,
            encrypted_count: 0,
            encrypted_stream_count: 0,
            encrypted_non_stream_count: 0,
            decrypted_count: 0,
            decrypted_active_key_count: 0,
            decrypted_retired_key_count: 0,
            decrypt_failed_count: 0,
            plaintext_passthrough_count: 0,
            plaintext_stripped_count: 0,
            plain_signature_bytes: 0,
            encrypted_signature_bytes: 0,
            last_encrypt_at_ms: None,
            last_decrypt_at_ms: None,
            last_op_duration_ns: None,
        }
    }

    pub fn is_zero(&self) -> bool {
        self.outbound_thinking_responses == 0
            && self.outbound_thinking_blocks == 0
            && self.outbound_redacted_thinking_blocks == 0
            && self.inbound_thinking_requests == 0
            && self.inbound_thinking_blocks == 0
            && self.outbound_signatures == 0
            && self.inbound_encrypted_signatures == 0
            && self.inbound_plaintext_signatures == 0
            && self.encrypted_count == 0
            && self.encrypted_stream_count == 0
            && self.encrypted_non_stream_count == 0
            && self.decrypted_count == 0
            && self.decrypted_active_key_count == 0
            && self.decrypted_retired_key_count == 0
            && self.decrypt_failed_count == 0
            && self.plaintext_passthrough_count == 0
            && self.plaintext_stripped_count == 0
            && self.plain_signature_bytes == 0
            && self.encrypted_signature_bytes == 0
            && self.last_encrypt_at_ms.is_none()
            && self.last_decrypt_at_ms.is_none()
    }

    pub fn merge_from(&mut self, other: &Self) {
        if self.date != other.date {
            if other.date > self.date {
                *self = other.clone();
            }
            return;
        }
        self.outbound_thinking_responses = self
            .outbound_thinking_responses
            .saturating_add(other.outbound_thinking_responses);
        self.outbound_thinking_blocks = self
            .outbound_thinking_blocks
            .saturating_add(other.outbound_thinking_blocks);
        self.outbound_redacted_thinking_blocks = self
            .outbound_redacted_thinking_blocks
            .saturating_add(other.outbound_redacted_thinking_blocks);
        self.inbound_thinking_requests = self
            .inbound_thinking_requests
            .saturating_add(other.inbound_thinking_requests);
        self.inbound_thinking_blocks = self
            .inbound_thinking_blocks
            .saturating_add(other.inbound_thinking_blocks);
        self.outbound_signatures = self
            .outbound_signatures
            .saturating_add(other.outbound_signatures);
        self.inbound_encrypted_signatures = self
            .inbound_encrypted_signatures
            .saturating_add(other.inbound_encrypted_signatures);
        self.inbound_plaintext_signatures = self
            .inbound_plaintext_signatures
            .saturating_add(other.inbound_plaintext_signatures);
        self.encrypted_stream_count = self
            .encrypted_stream_count
            .saturating_add(other.encrypted_stream_count);
        self.encrypted_non_stream_count = self
            .encrypted_non_stream_count
            .saturating_add(other.encrypted_non_stream_count);
        self.encrypted_count = self
            .encrypted_stream_count
            .saturating_add(self.encrypted_non_stream_count);
        self.decrypted_active_key_count = self
            .decrypted_active_key_count
            .saturating_add(other.decrypted_active_key_count);
        self.decrypted_retired_key_count = self
            .decrypted_retired_key_count
            .saturating_add(other.decrypted_retired_key_count);
        self.decrypted_count = self
            .decrypted_active_key_count
            .saturating_add(self.decrypted_retired_key_count);
        self.decrypt_failed_count = self
            .decrypt_failed_count
            .saturating_add(other.decrypt_failed_count);
        self.plaintext_passthrough_count = self
            .plaintext_passthrough_count
            .saturating_add(other.plaintext_passthrough_count);
        self.plaintext_stripped_count = self
            .plaintext_stripped_count
            .saturating_add(other.plaintext_stripped_count);
        self.plain_signature_bytes = self
            .plain_signature_bytes
            .saturating_add(other.plain_signature_bytes);
        self.encrypted_signature_bytes = self
            .encrypted_signature_bytes
            .saturating_add(other.encrypted_signature_bytes);
        self.last_encrypt_at_ms = max_opt_u64(self.last_encrypt_at_ms, other.last_encrypt_at_ms);
        self.last_decrypt_at_ms = max_opt_u64(self.last_decrypt_at_ms, other.last_decrypt_at_ms);
        if other.last_op_duration_ns.is_some() {
            self.last_op_duration_ns = other.last_op_duration_ns;
        }
    }
}

#[inline]
fn max_opt_u64(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

struct AtomicDailyBucket {
    day_index: i64,
    date: String,
    dirty: AtomicBool,
    outbound_thinking_responses: AtomicU64,
    outbound_thinking_blocks: AtomicU64,
    outbound_redacted_thinking_blocks: AtomicU64,
    inbound_thinking_requests: AtomicU64,
    inbound_thinking_blocks: AtomicU64,
    outbound_signatures: AtomicU64,
    inbound_encrypted_signatures: AtomicU64,
    inbound_plaintext_signatures: AtomicU64,
    encrypted_stream_count: AtomicU64,
    encrypted_non_stream_count: AtomicU64,
    decrypted_active_key_count: AtomicU64,
    decrypted_retired_key_count: AtomicU64,
    decrypt_failed_count: AtomicU64,
    plaintext_passthrough_count: AtomicU64,
    plaintext_stripped_count: AtomicU64,
    plain_signature_bytes: AtomicU64,
    encrypted_signature_bytes: AtomicU64,
    last_encrypt_at_ms: AtomicU64,
    last_decrypt_at_ms: AtomicU64,
    last_op_duration_ns: AtomicU64,
}

impl AtomicDailyBucket {
    fn new(day_index: i64) -> Self {
        Self {
            day_index,
            date: format_utc8_date(day_index),
            dirty: AtomicBool::new(false),
            outbound_thinking_responses: AtomicU64::new(0),
            outbound_thinking_blocks: AtomicU64::new(0),
            outbound_redacted_thinking_blocks: AtomicU64::new(0),
            inbound_thinking_requests: AtomicU64::new(0),
            inbound_thinking_blocks: AtomicU64::new(0),
            outbound_signatures: AtomicU64::new(0),
            inbound_encrypted_signatures: AtomicU64::new(0),
            inbound_plaintext_signatures: AtomicU64::new(0),
            encrypted_stream_count: AtomicU64::new(0),
            encrypted_non_stream_count: AtomicU64::new(0),
            decrypted_active_key_count: AtomicU64::new(0),
            decrypted_retired_key_count: AtomicU64::new(0),
            decrypt_failed_count: AtomicU64::new(0),
            plaintext_passthrough_count: AtomicU64::new(0),
            plaintext_stripped_count: AtomicU64::new(0),
            plain_signature_bytes: AtomicU64::new(0),
            encrypted_signature_bytes: AtomicU64::new(0),
            last_encrypt_at_ms: AtomicU64::new(0),
            last_decrypt_at_ms: AtomicU64::new(0),
            last_op_duration_ns: AtomicU64::new(0),
        }
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    fn read_snapshot(&self) -> DailyStatsSnapshot {
        let enc_stream = self.encrypted_stream_count.load(Ordering::Relaxed);
        let enc_non = self.encrypted_non_stream_count.load(Ordering::Relaxed);
        let dec_active = self.decrypted_active_key_count.load(Ordering::Relaxed);
        let dec_retired = self.decrypted_retired_key_count.load(Ordering::Relaxed);
        let last_enc = self.last_encrypt_at_ms.load(Ordering::Relaxed);
        let last_dec = self.last_decrypt_at_ms.load(Ordering::Relaxed);
        let last_dur = self.last_op_duration_ns.load(Ordering::Relaxed);
        DailyStatsSnapshot {
            date: self.date.clone(),
            timezone: DAILY_TIMEZONE.to_owned(),
            outbound_thinking_responses: self.outbound_thinking_responses.load(Ordering::Relaxed),
            outbound_thinking_blocks: self.outbound_thinking_blocks.load(Ordering::Relaxed),
            outbound_redacted_thinking_blocks: self
                .outbound_redacted_thinking_blocks
                .load(Ordering::Relaxed),
            inbound_thinking_requests: self.inbound_thinking_requests.load(Ordering::Relaxed),
            inbound_thinking_blocks: self.inbound_thinking_blocks.load(Ordering::Relaxed),
            outbound_signatures: self.outbound_signatures.load(Ordering::Relaxed),
            inbound_encrypted_signatures: self.inbound_encrypted_signatures.load(Ordering::Relaxed),
            inbound_plaintext_signatures: self.inbound_plaintext_signatures.load(Ordering::Relaxed),
            encrypted_count: enc_stream.saturating_add(enc_non),
            encrypted_stream_count: enc_stream,
            encrypted_non_stream_count: enc_non,
            decrypted_count: dec_active.saturating_add(dec_retired),
            decrypted_active_key_count: dec_active,
            decrypted_retired_key_count: dec_retired,
            decrypt_failed_count: self.decrypt_failed_count.load(Ordering::Relaxed),
            plaintext_passthrough_count: self.plaintext_passthrough_count.load(Ordering::Relaxed),
            plaintext_stripped_count: self.plaintext_stripped_count.load(Ordering::Relaxed),
            plain_signature_bytes: self.plain_signature_bytes.load(Ordering::Relaxed),
            encrypted_signature_bytes: self.encrypted_signature_bytes.load(Ordering::Relaxed),
            last_encrypt_at_ms: (last_enc > 0).then_some(last_enc),
            last_decrypt_at_ms: (last_dec > 0).then_some(last_dec),
            last_op_duration_ns: (last_dur > 0).then_some(last_dur),
        }
    }

    fn take_snapshot(&self) -> Option<DailyStatsSnapshot> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return None;
        }
        let enc_stream = self.encrypted_stream_count.swap(0, Ordering::Relaxed);
        let enc_non = self.encrypted_non_stream_count.swap(0, Ordering::Relaxed);
        let dec_active = self.decrypted_active_key_count.swap(0, Ordering::Relaxed);
        let dec_retired = self.decrypted_retired_key_count.swap(0, Ordering::Relaxed);
        let last_enc = self.last_encrypt_at_ms.swap(0, Ordering::Relaxed);
        let last_dec = self.last_decrypt_at_ms.swap(0, Ordering::Relaxed);
        let last_dur = self.last_op_duration_ns.swap(0, Ordering::Relaxed);
        let snap = DailyStatsSnapshot {
            date: self.date.clone(),
            timezone: DAILY_TIMEZONE.to_owned(),
            outbound_thinking_responses: self
                .outbound_thinking_responses
                .swap(0, Ordering::Relaxed),
            outbound_thinking_blocks: self.outbound_thinking_blocks.swap(0, Ordering::Relaxed),
            outbound_redacted_thinking_blocks: self
                .outbound_redacted_thinking_blocks
                .swap(0, Ordering::Relaxed),
            inbound_thinking_requests: self.inbound_thinking_requests.swap(0, Ordering::Relaxed),
            inbound_thinking_blocks: self.inbound_thinking_blocks.swap(0, Ordering::Relaxed),
            outbound_signatures: self.outbound_signatures.swap(0, Ordering::Relaxed),
            inbound_encrypted_signatures: self
                .inbound_encrypted_signatures
                .swap(0, Ordering::Relaxed),
            inbound_plaintext_signatures: self
                .inbound_plaintext_signatures
                .swap(0, Ordering::Relaxed),
            encrypted_count: enc_stream.saturating_add(enc_non),
            encrypted_stream_count: enc_stream,
            encrypted_non_stream_count: enc_non,
            decrypted_count: dec_active.saturating_add(dec_retired),
            decrypted_active_key_count: dec_active,
            decrypted_retired_key_count: dec_retired,
            decrypt_failed_count: self.decrypt_failed_count.swap(0, Ordering::Relaxed),
            plaintext_passthrough_count: self
                .plaintext_passthrough_count
                .swap(0, Ordering::Relaxed),
            plaintext_stripped_count: self.plaintext_stripped_count.swap(0, Ordering::Relaxed),
            plain_signature_bytes: self.plain_signature_bytes.swap(0, Ordering::Relaxed),
            encrypted_signature_bytes: self.encrypted_signature_bytes.swap(0, Ordering::Relaxed),
            last_encrypt_at_ms: (last_enc > 0).then_some(last_enc),
            last_decrypt_at_ms: (last_dec > 0).then_some(last_dec),
            last_op_duration_ns: (last_dur > 0).then_some(last_dur),
        };
        if snap.is_zero() { None } else { Some(snap) }
    }

    fn restore(&self, delta: &DailyStatsSnapshot) {
        self.outbound_thinking_responses
            .fetch_add(delta.outbound_thinking_responses, Ordering::Relaxed);
        self.outbound_thinking_blocks
            .fetch_add(delta.outbound_thinking_blocks, Ordering::Relaxed);
        self.outbound_redacted_thinking_blocks
            .fetch_add(delta.outbound_redacted_thinking_blocks, Ordering::Relaxed);
        self.inbound_thinking_requests
            .fetch_add(delta.inbound_thinking_requests, Ordering::Relaxed);
        self.inbound_thinking_blocks
            .fetch_add(delta.inbound_thinking_blocks, Ordering::Relaxed);
        self.outbound_signatures
            .fetch_add(delta.outbound_signatures, Ordering::Relaxed);
        self.inbound_encrypted_signatures
            .fetch_add(delta.inbound_encrypted_signatures, Ordering::Relaxed);
        self.inbound_plaintext_signatures
            .fetch_add(delta.inbound_plaintext_signatures, Ordering::Relaxed);
        self.encrypted_stream_count
            .fetch_add(delta.encrypted_stream_count, Ordering::Relaxed);
        self.encrypted_non_stream_count
            .fetch_add(delta.encrypted_non_stream_count, Ordering::Relaxed);
        self.decrypted_active_key_count
            .fetch_add(delta.decrypted_active_key_count, Ordering::Relaxed);
        self.decrypted_retired_key_count
            .fetch_add(delta.decrypted_retired_key_count, Ordering::Relaxed);
        self.decrypt_failed_count
            .fetch_add(delta.decrypt_failed_count, Ordering::Relaxed);
        self.plaintext_passthrough_count
            .fetch_add(delta.plaintext_passthrough_count, Ordering::Relaxed);
        self.plaintext_stripped_count
            .fetch_add(delta.plaintext_stripped_count, Ordering::Relaxed);
        self.plain_signature_bytes
            .fetch_add(delta.plain_signature_bytes, Ordering::Relaxed);
        self.encrypted_signature_bytes
            .fetch_add(delta.encrypted_signature_bytes, Ordering::Relaxed);
        if let Some(ts) = delta.last_encrypt_at_ms {
            self.last_encrypt_at_ms.fetch_max(ts, Ordering::Relaxed);
        }
        if let Some(ts) = delta.last_decrypt_at_ms {
            self.last_decrypt_at_ms.fetch_max(ts, Ordering::Relaxed);
        }
        if let Some(dur) = delta.last_op_duration_ns {
            self.last_op_duration_ns.store(dur, Ordering::Relaxed);
        }
        self.mark_dirty();
    }
}

/// Process-wide cipher handle shared lock-free across `FailoverRunner` and the panel plugin.
pub struct ThinkingSigCipher {
    snapshot: ArcSwap<CipherSnapshot>,
    persisted_base: RwLock<DailyStatsSnapshot>,
    live_bucket: ArcSwap<AtomicDailyBucket>,
    rollover_lock: Mutex<()>,
}

impl Default for ThinkingSigCipher {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ThinkingSigCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = self.snapshot.load();
        f.debug_struct("ThinkingSigCipher")
            .field("configured_enabled", &s.configured_enabled)
            .field("effective_enabled", &s.effective_enabled)
            .field("key_missing", &s.key_missing)
            .field("load_error", &s.load_error)
            .field("active_key_id", &s.active_meta().map(|m| m.key_id.as_str()))
            .finish()
    }
}

impl ThinkingSigCipher {
    pub fn new() -> Self {
        let day_idx = utc8_day_index(now_epoch_ms());
        Self {
            snapshot: ArcSwap::from_pointee(CipherSnapshot::default()),
            persisted_base: RwLock::new(DailyStatsSnapshot::empty_for_date(format_utc8_date(
                day_idx,
            ))),
            live_bucket: ArcSwap::from_pointee(AtomicDailyBucket::new(day_idx)),
            rollover_lock: Mutex::new(()),
        }
    }

    pub fn apply_config(&self, cfg: CipherConfigInput) -> Result<(), &'static str> {
        let mut decrypt_ring = HashMap::new();
        let mut active_key = None;
        if let Some(active) = cfg.active_key {
            let kid_bytes = active.key_id.as_bytes();
            let mut key_id = [0u8; KEY_ID_HEX_LEN];
            if kid_bytes.len() != KEY_ID_HEX_LEN {
                return Err("thinking_sig_invalid_key_id");
            }
            key_id.copy_from_slice(kid_bytes);
            let aead_enc = active.raw.build_aead_key()?;
            let aead_dec = active.raw.build_aead_key()?;
            decrypt_ring.insert(active.key_id.clone(), (aead_dec, false));
            active_key = Some(Arc::new(ActiveCipherKey {
                key_id,
                meta: KeyMeta {
                    key_id: active.key_id,
                    fingerprint_sha256: active.fingerprint_sha256,
                    created_at: active.created_at,
                },
                aead_key: aead_enc,
                nonce_gen: EpochNonceGen::new()?,
            }));
        }
        let mut retired_meta = Vec::with_capacity(cfg.retired_keys.len());
        for retired in cfg.retired_keys {
            if !decrypt_ring.contains_key(&retired.key_id) {
                let aead_dec = retired.raw.build_aead_key()?;
                decrypt_ring.insert(retired.key_id.clone(), (aead_dec, true));
            }
            retired_meta.push(RetiredKeyMeta {
                key_id: retired.key_id,
                fingerprint_sha256: retired.fingerprint_sha256,
                created_at: retired.created_at,
                retired_at: retired.retired_at,
            });
        }
        let effective_enabled = cfg.configured_enabled && active_key.is_some();
        self.snapshot.store(Arc::new(CipherSnapshot {
            configured_enabled: cfg.configured_enabled,
            effective_enabled,
            strip_unencrypted_inbound: cfg.strip_unencrypted_inbound,
            key_missing: cfg.key_missing,
            load_error: false,
            active_key,
            retired_meta,
            decrypt_ring,
        }));
        Ok(())
    }

    /// Fail-safes the cipher when PG/disk reload fails or times out so stale keys are never used.
    pub fn mark_load_failed(&self) {
        let prev = self.snapshot.load();
        self.snapshot.store(Arc::new(CipherSnapshot {
            configured_enabled: prev.configured_enabled,
            effective_enabled: false,
            strip_unencrypted_inbound: false,
            key_missing: false,
            load_error: true,
            active_key: None,
            retired_meta: Vec::new(),
            decrypt_ring: HashMap::new(),
        }));
    }

    /// Pins a single snapshot for the lifetime of one SSE stream to prevent mid-stream inconsistencies.
    pub fn pin_stream_snapshot(&self) -> Arc<CipherSnapshot> {
        self.snapshot.load_full()
    }

    pub fn persisted_base_for_today(&self, now_ms: i64) -> DailyStatsSnapshot {
        let today = format_utc8_date(utc8_day_index(now_ms));
        let base = self.persisted_base.read();
        if base.date == today {
            base.clone()
        } else {
            DailyStatsSnapshot::empty_for_date(today)
        }
    }

    pub fn snapshot(&self) -> arc_swap::Guard<Arc<CipherSnapshot>> {
        self.snapshot.load()
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.snapshot.load().effective_enabled
    }

    #[inline]
    pub fn is_envelope(sig: &str) -> bool {
        sig.starts_with(ENVELOPE_PREFIX)
    }

    #[inline]
    pub fn strip_unencrypted_inbound(&self) -> bool {
        let s = self.snapshot.load();
        s.effective_enabled && s.strip_unencrypted_inbound
    }

    /// Encrypts an outbound thinking signature and records daily counters.
    /// Returns the original string untouched when disabled or on internal error.
    pub fn encrypt_outbound(
        &self,
        raw_sig: &str,
        proto: VendorProto,
        origin_account_id: Option<&str>,
        is_stream: bool,
    ) -> String {
        let snap = self.snapshot.load();
        self.encrypt_outbound_with_snapshot(&snap, raw_sig, proto, origin_account_id, is_stream)
    }

    /// Encrypts an outbound thinking signature using a stream-pinned `CipherSnapshot`.
    pub fn encrypt_outbound_with_snapshot(
        &self,
        snap: &CipherSnapshot,
        raw_sig: &str,
        proto: VendorProto,
        origin_account_id: Option<&str>,
        is_stream: bool,
    ) -> String {
        if raw_sig.is_empty() {
            return String::new();
        }
        if !snap.effective_enabled {
            return raw_sig.to_owned();
        }
        let Some(ref key) = snap.active_key else {
            return raw_sig.to_owned();
        };
        let started = Instant::now();
        let Ok(envelope) = seal_with_key(key, raw_sig, proto, origin_account_id) else {
            tracing::warn!("[plugin:anthropic-thinking-signature] encrypt failed; passing raw");
            return raw_sig.to_owned();
        };
        let elapsed_ns = started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        let now_ms = now_epoch_ms();
        let bucket = self.bucket_for(now_ms);
        bucket.outbound_signatures.fetch_add(1, Ordering::Relaxed);
        if is_stream {
            bucket
                .encrypted_stream_count
                .fetch_add(1, Ordering::Relaxed);
        } else {
            bucket
                .encrypted_non_stream_count
                .fetch_add(1, Ordering::Relaxed);
        }
        bucket
            .plain_signature_bytes
            .fetch_add(raw_sig.len() as u64, Ordering::Relaxed);
        bucket
            .encrypted_signature_bytes
            .fetch_add(envelope.len() as u64, Ordering::Relaxed);
        if now_ms > 0 {
            bucket
                .last_encrypt_at_ms
                .store(now_ms as u64, Ordering::Relaxed);
        }
        bucket
            .last_op_duration_ns
            .store(elapsed_ns.max(1), Ordering::Relaxed);
        bucket.mark_dirty();
        envelope
    }

    /// Decrypts an inbound `v2sig1.` envelope and records daily counters.
    pub fn decrypt_inbound(&self, envelope: &str) -> Result<DecryptedSignature, &'static str> {
        let snap = self.snapshot.load();
        let started = Instant::now();
        let res = open_with_ring(&snap.decrypt_ring, envelope);
        let elapsed_ns = started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        let now_ms = now_epoch_ms();
        let bucket = self.bucket_for(now_ms);
        match res {
            Ok(out) => {
                if out.used_retired_key {
                    bucket
                        .decrypted_retired_key_count
                        .fetch_add(1, Ordering::Relaxed);
                } else {
                    bucket
                        .decrypted_active_key_count
                        .fetch_add(1, Ordering::Relaxed);
                }
                if now_ms > 0 {
                    bucket
                        .last_decrypt_at_ms
                        .store(now_ms as u64, Ordering::Relaxed);
                }
                bucket
                    .last_op_duration_ns
                    .store(elapsed_ns.max(1), Ordering::Relaxed);
                bucket.mark_dirty();
                Ok(out)
            }
            Err(err) => {
                bucket.decrypt_failed_count.fetch_add(1, Ordering::Relaxed);
                bucket.mark_dirty();
                Err(err)
            }
        }
    }

    /// Decrypts an envelope without touching traffic counters (for self-tests and opaque checks).
    pub fn open_envelope_unchecked(
        &self,
        envelope: &str,
    ) -> Result<DecryptedSignature, &'static str> {
        let snap = self.snapshot.load();
        open_with_ring(&snap.decrypt_ring, envelope)
    }

    pub fn record_outbound_thinking_block(&self, recorded_response: &mut bool) {
        let snap = self.snapshot.load();
        self.record_outbound_thinking_block_with_snapshot(&snap, recorded_response);
    }

    pub fn record_outbound_thinking_block_with_snapshot(
        &self,
        snap: &CipherSnapshot,
        recorded_response: &mut bool,
    ) {
        if !snap.effective_enabled {
            return;
        }
        let bucket = self.bucket_for(now_epoch_ms());
        if !*recorded_response {
            *recorded_response = true;
            bucket
                .outbound_thinking_responses
                .fetch_add(1, Ordering::Relaxed);
        }
        bucket
            .outbound_thinking_blocks
            .fetch_add(1, Ordering::Relaxed);
        bucket.mark_dirty();
    }

    pub fn record_outbound_redacted_thinking_block(&self) {
        let snap = self.snapshot.load();
        self.record_outbound_redacted_thinking_block_with_snapshot(&snap);
    }

    pub fn record_outbound_redacted_thinking_block_with_snapshot(&self, snap: &CipherSnapshot) {
        if !snap.effective_enabled {
            return;
        }
        let bucket = self.bucket_for(now_epoch_ms());
        bucket
            .outbound_redacted_thinking_blocks
            .fetch_add(1, Ordering::Relaxed);
        bucket.mark_dirty();
    }

    pub fn record_inbound_scan(
        &self,
        thinking_blocks: u64,
        encrypted_sigs: u64,
        plaintext_sigs: u64,
    ) {
        if thinking_blocks == 0 && encrypted_sigs == 0 && plaintext_sigs == 0 {
            return;
        }
        let bucket = self.bucket_for(now_epoch_ms());
        if thinking_blocks > 0 {
            bucket
                .inbound_thinking_requests
                .fetch_add(1, Ordering::Relaxed);
            bucket
                .inbound_thinking_blocks
                .fetch_add(thinking_blocks, Ordering::Relaxed);
        }
        if encrypted_sigs > 0 {
            bucket
                .inbound_encrypted_signatures
                .fetch_add(encrypted_sigs, Ordering::Relaxed);
        }
        if plaintext_sigs > 0 {
            bucket
                .inbound_plaintext_signatures
                .fetch_add(plaintext_sigs, Ordering::Relaxed);
        }
        bucket.mark_dirty();
    }

    pub fn record_plaintext_disposition(&self, stripped: bool) {
        let bucket = self.bucket_for(now_epoch_ms());
        if stripped {
            bucket
                .plaintext_stripped_count
                .fetch_add(1, Ordering::Relaxed);
        } else {
            bucket
                .plaintext_passthrough_count
                .fetch_add(1, Ordering::Relaxed);
        }
        bucket.mark_dirty();
    }

    /// Runs a real encrypt -> tamper reject -> lossless decrypt round-trip using the active key
    /// without mutating live traffic counters.
    pub fn self_test(&self, tested_at: String) -> Result<SelfTestReport, &'static str> {
        let snap = self.snapshot.load();
        let Some(ref active) = snap.active_key else {
            return Err("thinking_sig_key_missing");
        };
        let sample = "EqQBCgIYAhIM1234567890abcdef".repeat(24); // ~672B realistic base64-like payload
        let enc_start = Instant::now();
        let envelope = seal_with_key(
            active,
            &sample,
            VendorProto::Anthropic,
            Some("slot-self-test"),
        )?;
        let encrypt_us = enc_start.elapsed().as_micros().min(u64::MAX as u128) as u64;

        let mut tampered = envelope.clone().into_bytes();
        // Flip one base64url character inside the ciphertext body (after `v2sig1.<kid>.` + nonce).
        let flip_idx = ENVELOPE_PREFIX.len() + KEY_ID_HEX_LEN + 1 + 20;
        let Some(byte) = tampered.get_mut(flip_idx) else {
            return Err("thinking_sig_self_test_failed");
        };
        *byte = if *byte == b'A' { b'B' } else { b'A' };
        let tampered_str =
            std::str::from_utf8(&tampered).map_err(|_| "thinking_sig_self_test_failed")?;
        let tamper_rejected = open_with_ring(&snap.decrypt_ring, tampered_str).is_err();

        let dec_start = Instant::now();
        let opened = open_with_ring(&snap.decrypt_ring, &envelope)?;
        let decrypt_us = dec_start.elapsed().as_micros().min(u64::MAX as u128) as u64;
        let lossless_verified = opened.raw_signature == sample
            && opened.proto == VendorProto::Anthropic
            && opened.origin_account_id.as_deref() == Some("slot-self-test")
            && !opened.used_retired_key;
        if !lossless_verified || !tamper_rejected {
            return Err("thinking_sig_self_test_failed");
        }
        Ok(SelfTestReport {
            ok: true,
            key_id: active.meta.key_id.clone(),
            sample_plain_bytes: sample.len(),
            sample_encrypted_bytes: envelope.len(),
            lossless_verified,
            tamper_rejected,
            encrypt_us,
            decrypt_us,
            tested_at,
        })
    }

    fn bucket_for(&self, now_ms: i64) -> arc_swap::Guard<Arc<AtomicDailyBucket>> {
        let day_idx = utc8_day_index(now_ms);
        let cur = self.live_bucket.load();
        if cur.day_index == day_idx {
            return cur;
        }
        let _g = self.rollover_lock.lock();
        let recheck = self.live_bucket.load();
        if recheck.day_index != day_idx {
            let today_date = format_utc8_date(day_idx);
            self.live_bucket
                .store(Arc::new(AtomicDailyBucket::new(day_idx)));
            let mut base = self.persisted_base.write();
            if base.date != today_date && today_date > base.date {
                *base = DailyStatsSnapshot::empty_for_date(today_date);
            }
        }
        self.live_bucket.load()
    }

    pub fn set_persisted_base(&self, mut snap: DailyStatsSnapshot, now_ms: i64) {
        let today = format_utc8_date(utc8_day_index(now_ms));
        if snap.date != today {
            snap = DailyStatsSnapshot::empty_for_date(today);
        }
        snap.timezone = DAILY_TIMEZONE.to_owned();
        *self.persisted_base.write() = snap;
    }

    pub fn today_stats(&self, now_ms: i64) -> DailyStatsSnapshot {
        let day_idx = utc8_day_index(now_ms);
        let today = format_utc8_date(day_idx);
        let mut out = {
            let base = self.persisted_base.read();
            if base.date == today {
                base.clone()
            } else {
                DailyStatsSnapshot::empty_for_date(today.clone())
            }
        };
        let live = self.live_bucket.load();
        if live.day_index == day_idx {
            out.merge_from(&live.read_snapshot());
        }
        out
    }

    pub fn take_pending_deltas(&self, now_ms: i64) -> Option<DailyStatsSnapshot> {
        let day_idx = utc8_day_index(now_ms);
        let cur = self.live_bucket.load();
        if cur.day_index == day_idx {
            cur.take_snapshot()
        } else {
            // Drain stale bucket only if dirty for yesterday, then roll over.
            let old = cur.take_snapshot();
            let _ = self.bucket_for(now_ms);
            old
        }
    }

    pub fn restore_deltas_on_flush_err(&self, delta: &DailyStatsSnapshot, now_ms: i64) {
        if delta.is_zero() {
            return;
        }
        let bucket = self.bucket_for(now_ms);
        if bucket.date == delta.date {
            bucket.restore(delta);
        }
    }
}

fn build_aad(key_id_ascii: &[u8]) -> [u8; AAD_PREFIX.len() + KEY_ID_HEX_LEN] {
    let mut aad = [0u8; AAD_PREFIX.len() + KEY_ID_HEX_LEN];
    aad[..AAD_PREFIX.len()].copy_from_slice(AAD_PREFIX);
    aad[AAD_PREFIX.len()..].copy_from_slice(key_id_ascii);
    aad
}

fn seal_with_key(
    key: &ActiveCipherKey,
    raw_sig: &str,
    proto: VendorProto,
    origin_account_id: Option<&str>,
) -> Result<String, &'static str> {
    let proto_tag = match proto {
        VendorProto::Gemini => PROTO_TAG_GEMINI,
        _ => PROTO_TAG_ANTHROPIC,
    };
    let acct_bytes = origin_account_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= u8::MAX as usize)
        .map(str::as_bytes)
        .unwrap_or(&[]);

    let nonce_bytes = key.nonce_gen.next()?;
    let aad_bytes = build_aad(&key.key_id);

    let sig_bytes = raw_sig.as_bytes();
    let plain_len = 2 + acct_bytes.len() + sig_bytes.len();
    let mut buf = Vec::with_capacity(NONCE_LEN + plain_len + AES_256_GCM.tag_len());
    buf.extend_from_slice(&nonce_bytes);
    buf.push(proto_tag);
    buf.push(acct_bytes.len() as u8);
    buf.extend_from_slice(acct_bytes);
    buf.extend_from_slice(sig_bytes);

    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let mut in_out = buf.split_off(NONCE_LEN);
    key.aead_key
        .seal_in_place_append_tag(nonce, Aad::from(&aad_bytes), &mut in_out)
        .map_err(|_| "thinking_sig_encrypt_failed")?;
    buf.extend_from_slice(&in_out);

    let mut out = String::with_capacity(
        ENVELOPE_PREFIX.len() + KEY_ID_HEX_LEN + 1 + (buf.len() * 4).div_ceil(3) + 2,
    );
    out.push_str(ENVELOPE_PREFIX);
    out.push_str(&key.meta.key_id);
    out.push('.');
    URL_SAFE_NO_PAD.encode_string(&buf, &mut out);
    Ok(out)
}

fn open_with_ring(
    decrypt_ring: &HashMap<String, (LessSafeKey, bool)>,
    envelope: &str,
) -> Result<DecryptedSignature, &'static str> {
    let rest = envelope
        .strip_prefix(ENVELOPE_PREFIX)
        .ok_or("thinking_sig_bad_prefix")?;
    let (kid, payload_b64) = rest.split_once('.').ok_or("thinking_sig_bad_format")?;
    if kid.len() != KEY_ID_HEX_LEN {
        return Err("thinking_sig_bad_key_id");
    }
    let Some((aead_key, used_retired_key)) = decrypt_ring.get(kid) else {
        return Err("thinking_sig_unknown_key");
    };
    let mut raw = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| "thinking_sig_bad_base64")?;
    if raw.len() < NONCE_LEN + 2 + AES_256_GCM.tag_len() {
        return Err("thinking_sig_truncated");
    }
    let mut nonce_bytes = [0u8; NONCE_LEN];
    nonce_bytes.copy_from_slice(&raw[..NONCE_LEN]);
    let aad_bytes = build_aad(kid.as_bytes());
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let plain = aead_key
        .open_in_place(nonce, Aad::from(&aad_bytes), &mut raw[NONCE_LEN..])
        .map_err(|_| "thinking_sig_auth_failed")?;
    if plain.len() < 2 {
        return Err("thinking_sig_bad_payload");
    }
    let proto = match plain[0] {
        PROTO_TAG_ANTHROPIC => VendorProto::Anthropic,
        PROTO_TAG_GEMINI => VendorProto::Gemini,
        _ => return Err("thinking_sig_bad_proto"),
    };
    let acct_len = plain[1] as usize;
    if plain.len() < 2 + acct_len {
        return Err("thinking_sig_bad_payload");
    }
    let acct_bytes = &plain[2..2 + acct_len];
    let origin_account_id = if acct_bytes.is_empty() {
        None
    } else {
        let acct = std::str::from_utf8(acct_bytes).map_err(|_| "thinking_sig_bad_utf8")?;
        Some(CompactString::from(acct))
    };
    let sig_bytes = &plain[2 + acct_len..];
    let raw_signature = std::str::from_utf8(sig_bytes)
        .map_err(|_| "thinking_sig_bad_utf8")?
        .to_owned();
    Ok(DecryptedSignature {
        proto,
        origin_account_id,
        raw_signature,
        used_retired_key: *used_retired_key,
    })
}

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Day index in `Asia/Shanghai` (`UTC+8`).
#[inline]
pub fn utc8_day_index(now_ms: i64) -> i64 {
    now_ms.saturating_add(UTC8_OFFSET_MS).div_euclid(MS_PER_DAY)
}

/// Converts a Unix day index (days since 1970-01-01) into `"YYYY-MM-DD"` (Howard Hinnant's algorithm).
pub fn format_utc8_date(days_since_epoch: i64) -> String {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_active(seed: u8) -> ActiveKeyMaterial {
        let raw = RawKeyBytes::from_bytes([seed; KEY_LEN]);
        ActiveKeyMaterial {
            key_id: raw.key_id(),
            fingerprint_sha256: raw.fingerprint_sha256(),
            created_at: "2027-01-02T00:00:00.000Z".to_owned(),
            raw,
        }
    }

    #[test]
    fn lossless_roundtrip_and_tamper_rejection() {
        let cipher = ThinkingSigCipher::new();
        let active = test_active(0x42);
        cipher
            .apply_config(CipherConfigInput {
                configured_enabled: true,
                strip_unencrypted_inbound: false,
                key_missing: false,
                active_key: Some(active.clone()),
                retired_keys: Vec::new(),
            })
            .unwrap();

        for (proto, acct, sig) in [
            (
                VendorProto::Anthropic,
                Some("vm-1"),
                "EqQBCgIYAh+/=raw\n特殊签名",
            ),
            (VendorProto::Gemini, Some("gem-slot-2"), "gem_sig_bytes_001"),
            (VendorProto::Anthropic, None, "sig_without_owner"),
        ] {
            let enc = cipher.encrypt_outbound(sig, proto, acct, true);
            assert!(enc.starts_with(&format!("{ENVELOPE_PREFIX}{}.", active.key_id)));
            assert_ne!(enc, sig);
            let dec = cipher.decrypt_inbound(&enc).unwrap();
            assert_eq!(dec.raw_signature, sig);
            assert_eq!(dec.proto, proto);
            assert_eq!(dec.origin_account_id.as_deref(), acct);
            assert!(!dec.used_retired_key);

            let mut flipped = enc.into_bytes();
            let idx = flipped.len() - 3;
            flipped[idx] = if flipped[idx] == b'A' { b'B' } else { b'A' };
            assert!(
                cipher
                    .decrypt_inbound(std::str::from_utf8(&flipped).unwrap())
                    .is_err()
            );
        }

        // Long account ID (> 255B) still round-trips raw signature losslessly with acct omitted.
        let long_acct = "a".repeat(300);
        let enc_long = cipher.encrypt_outbound(
            "sig_long_acct",
            VendorProto::Anthropic,
            Some(&long_acct),
            false,
        );
        let dec_long = cipher.decrypt_inbound(&enc_long).unwrap();
        assert_eq!(dec_long.raw_signature, "sig_long_acct");
        assert_eq!(dec_long.origin_account_id, None);
    }

    #[test]
    fn key_rotation_keeps_retired_decryption_until_pruned() {
        let cipher = ThinkingSigCipher::new();
        let k1 = test_active(0x11);
        cipher
            .apply_config(CipherConfigInput {
                configured_enabled: true,
                active_key: Some(k1.clone()),
                ..Default::default()
            })
            .unwrap();
        let old_env =
            cipher.encrypt_outbound("old_sig_1", VendorProto::Anthropic, Some("vm-a"), true);

        let k2 = test_active(0x22);
        cipher
            .apply_config(CipherConfigInput {
                configured_enabled: true,
                active_key: Some(k2.clone()),
                retired_keys: vec![RetiredKeyMaterial {
                    key_id: k1.key_id,
                    fingerprint_sha256: k1.fingerprint_sha256,
                    created_at: k1.created_at,
                    retired_at: "2027-01-02T01:00:00.000Z".to_owned(),
                    raw: k1.raw,
                }],
                ..Default::default()
            })
            .unwrap();
        let new_env =
            cipher.encrypt_outbound("new_sig_2", VendorProto::Anthropic, Some("vm-b"), false);
        assert!(new_env.starts_with(&format!("{ENVELOPE_PREFIX}{}.", k2.key_id)));

        let dec_old = cipher.decrypt_inbound(&old_env).unwrap();
        assert_eq!(dec_old.raw_signature, "old_sig_1");
        assert!(dec_old.used_retired_key);

        let dec_new = cipher.decrypt_inbound(&new_env).unwrap();
        assert_eq!(dec_new.raw_signature, "new_sig_2");
        assert!(!dec_new.used_retired_key);

        // Prune retired keys -> old envelope rejected, new envelope still valid.
        cipher
            .apply_config(CipherConfigInput {
                configured_enabled: true,
                active_key: Some(k2),
                retired_keys: Vec::new(),
                ..Default::default()
            })
            .unwrap();
        assert!(cipher.decrypt_inbound(&old_env).is_err());
        assert_eq!(
            cipher.decrypt_inbound(&new_env).unwrap().raw_signature,
            "new_sig_2"
        );
    }

    #[test]
    fn utc8_date_rollover_and_delta_restore() {
        // 2027-01-01 23:59:59 UTC+8 == 2027-01-01 15:59:59 UTC
        let before_midnight_ms: i64 = 1_798_819_199_000;
        let after_midnight_ms: i64 = before_midnight_ms + 2_000;
        assert_eq!(
            format_utc8_date(utc8_day_index(before_midnight_ms)),
            "2027-01-01"
        );
        assert_eq!(
            format_utc8_date(utc8_day_index(after_midnight_ms)),
            "2027-01-02"
        );

        let cipher = ThinkingSigCipher::new();
        let now = now_epoch_ms();
        let today = format_utc8_date(utc8_day_index(now));
        let mut base = DailyStatsSnapshot::empty_for_date(today.clone());
        base.outbound_thinking_blocks = 5;
        base.encrypted_stream_count = 3;
        base.encrypted_count = 3;
        cipher.set_persisted_base(base, now);
        cipher.record_inbound_scan(2, 1, 1);

        let view = cipher.today_stats(now);
        assert_eq!(view.date, today);
        assert_eq!(view.outbound_thinking_blocks, 5);
        assert_eq!(view.inbound_thinking_blocks, 2);
        assert_eq!(view.inbound_encrypted_signatures, 1);
        assert_eq!(view.inbound_plaintext_signatures, 1);

        let delta = cipher.take_pending_deltas(now).unwrap();
        assert_eq!(delta.inbound_thinking_blocks, 2);
        assert!(cipher.take_pending_deltas(now).is_none());

        // Roll back on simulated PG flush error.
        cipher.restore_deltas_on_flush_err(&delta, now);
        let restored = cipher.today_stats(now);
        assert_eq!(restored.inbound_thinking_blocks, 2);
    }

    #[test]
    fn disabled_and_key_missing_stay_passthrough() {
        let cipher = ThinkingSigCipher::new();
        assert!(!cipher.is_enabled());
        assert_eq!(
            cipher.encrypt_outbound("raw_plain", VendorProto::Anthropic, Some("vm-1"), true),
            "raw_plain"
        );
        cipher
            .apply_config(CipherConfigInput {
                configured_enabled: true,
                key_missing: true,
                active_key: None,
                ..Default::default()
            })
            .unwrap();
        assert!(!cipher.is_enabled());
        assert_eq!(
            cipher.encrypt_outbound("raw_plain", VendorProto::Anthropic, Some("vm-1"), false),
            "raw_plain"
        );
    }

    #[test]
    fn self_test_verifies_lossless_and_tamper_without_polluting_stats() {
        let cipher = ThinkingSigCipher::new();
        let active = test_active(0x77);
        cipher
            .apply_config(CipherConfigInput {
                configured_enabled: true,
                active_key: Some(active),
                ..Default::default()
            })
            .unwrap();
        let report = cipher
            .self_test("2027-01-02T00:00:00.000Z".to_owned())
            .unwrap();
        assert!(report.ok);
        assert!(report.lossless_verified);
        assert!(report.tamper_rejected);
        assert!(cipher.today_stats(now_epoch_ms()).is_zero());
    }
}
