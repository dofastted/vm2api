//! One self-signed certificate per node, kept across restarts so the fingerprint
//! the control plane pinned stays valid. Port of `slotgate/cert.go`; the two read
//! each other's files, which keeps rollback to the Go gate open.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Datelike, Months, NaiveDateTime, TimeDelta, Utc};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use rustls::ServerConfig;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

const COMMON_NAME: &[u8] = b"kin-slot-gate";

const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const PRINTABLE_STRING: u8 = 0x13;
const UTC_TIME: u8 = 0x17;
const GENERALIZED_TIME: u8 = 0x18;
const VERSION_TAG: u8 = 0xa0;
const EXTENSIONS_TAG: u8 = 0xa3;

/// ecdsa-with-SHA256 (1.2.840.10045.4.3.2).
const SIGNATURE_ALGORITHM: &[u8] = &[
    0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02,
];
/// id-ecPublicKey with secp256r1.
const PUBLIC_KEY_ALGORITHM: &[u8] = &[
    0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48,
    0xce, 0x3d, 0x03, 0x01, 0x07,
];
const COMMON_NAME_OID: &[u8] = &[0x06, 0x03, 0x55, 0x04, 0x03];
/// keyUsage (critical) digitalSignature, then extKeyUsage serverAuth.
const EXTENSIONS: &[u8] = &[
    0x30, 0x0e, 0x06, 0x03, 0x55, 0x1d, 0x0f, 0x01, 0x01, 0xff, 0x04, 0x04, 0x03, 0x02, 0x07, 0x80,
    0x30, 0x13, 0x06, 0x03, 0x55, 0x1d, 0x25, 0x04, 0x0c, 0x30, 0x0a, 0x06, 0x08, 0x2b, 0x06, 0x01,
    0x05, 0x05, 0x07, 0x03, 0x01,
];

/// Server config from `dir`, creating the pair first when it is missing, broken,
/// mismatched or outside its validity.
pub(super) fn load_or_create(dir: &Path) -> io::Result<ServerConfig> {
    // Workspace pins `rustls` to `ring` (see `cluster_direct.rs`).
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    if let Some(cfg) = load(dir, &provider) {
        return Ok(cfg);
    }
    create(dir)?;
    load(dir, &provider).ok_or_else(|| io::Error::other("new certificate pair does not load"))
}

fn load(dir: &Path, provider: &Arc<CryptoProvider>) -> Option<ServerConfig> {
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(dir.join("cert.pem"))
        .ok()?
        .collect::<Result<_, _>>()
        .ok()?;
    let (not_before, not_after) = validity(chain.first()?)?;
    let now = Utc::now();
    if now < not_before || now >= not_after {
        return None;
    }
    let key = PrivateKeyDer::from_pem_file(dir.join("key.pem")).ok()?;
    // `with_single_cert` rejects a key that does not belong to the certificate.
    ServerConfig::builder_with_provider(Arc::clone(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .ok()?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .ok()
}

fn create(dir: &Path) -> io::Result<()> {
    let failed = |_| io::Error::other("generate certificate");
    let rng = SystemRandom::new();
    let pkcs8 =
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).map_err(failed)?;
    let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
        .map_err(|_| io::Error::other("load generated key"))?;

    let mut serial = [0u8; 16];
    rng.fill(&mut serial).map_err(failed)?;
    let now = Utc::now();
    let not_after = now
        .checked_add_months(Months::new(20 * 12))
        .ok_or_else(|| io::Error::other("certificate end date out of range"))?;

    let name = der(
        SEQUENCE,
        &der(
            SET,
            &der(
                SEQUENCE,
                &[COMMON_NAME_OID, &der(PRINTABLE_STRING, COMMON_NAME)].concat(),
            ),
        ),
    );
    let mut public_key = vec![0];
    public_key.extend_from_slice(key.public_key().as_ref());
    let tbs = der(
        SEQUENCE,
        &[
            der(VERSION_TAG, &der(INTEGER, &[2])),
            der(INTEGER, &positive_integer(&serial)),
            SIGNATURE_ALGORITHM.to_vec(),
            name.clone(),
            der(
                SEQUENCE,
                &[time(now - TimeDelta::hours(1)), time(not_after)].concat(),
            ),
            name,
            der(
                SEQUENCE,
                &[PUBLIC_KEY_ALGORITHM, &der(BIT_STRING, &public_key)].concat(),
            ),
            der(EXTENSIONS_TAG, &der(SEQUENCE, EXTENSIONS)),
        ]
        .concat(),
    );
    let mut signature = vec![0];
    signature.extend_from_slice(key.sign(&rng, &tbs).map_err(failed)?.as_ref());
    let cert = der(
        SEQUENCE,
        &[
            tbs,
            SIGNATURE_ALGORITHM.to_vec(),
            der(BIT_STRING, &signature),
        ]
        .concat(),
    );

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    write_atomic(dir, "key.pem", &pem("PRIVATE KEY", pkcs8.as_ref()), 0o600)?;
    write_atomic(dir, "cert.pem", &pem("CERTIFICATE", &cert), 0o644)
}

fn write_atomic(dir: &Path, name: &str, data: &[u8], mode: u32) -> io::Result<()> {
    let mut nonce = [0u8; 8];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| io::Error::other("random temp name"))?;
    let tmp = dir.join(format!(".tmp-{:016x}", u64::from_le_bytes(nonce)));
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        // The umask applies to `mode` above; set it exactly.
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        file.write_all(data)?;
        file.sync_all()?;
        std::fs::rename(&tmp, dir.join(name))
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn pem(label: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!("-----BEGIN {label}-----\n").into_bytes();
    for line in STANDARD.encode(body).as_bytes().chunks(64) {
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out.extend_from_slice(format!("-----END {label}-----\n").as_bytes());
    out
}

fn der(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = body.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.extend_from_slice(&[0x81, len as u8]);
    } else {
        out.extend_from_slice(&[0x82, (len >> 8) as u8, len as u8]);
    }
    out.extend_from_slice(body);
    out
}

/// DER INTEGER body of an unsigned value.
fn positive_integer(bytes: &[u8]) -> Vec<u8> {
    let start = bytes
        .iter()
        .position(|&b| b != 0)
        .unwrap_or(bytes.len() - 1);
    let mut out = bytes[start..].to_vec();
    if out[0] & 0x80 != 0 {
        out.insert(0, 0);
    }
    out
}

/// RFC 5280: UTCTime through 2049, GeneralizedTime after.
fn time(at: DateTime<Utc>) -> Vec<u8> {
    if at.year() < 2050 {
        der(UTC_TIME, at.format("%y%m%d%H%M%SZ").to_string().as_bytes())
    } else {
        der(
            GENERALIZED_TIME,
            at.format("%Y%m%d%H%M%SZ").to_string().as_bytes(),
        )
    }
}

/// `(tag, body, rest)` of the first DER element.
fn element(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, input) = input.split_first()?;
    let (&first, mut input) = input.split_first()?;
    let mut len = usize::from(first);
    if first & 0x80 != 0 {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 3 || count > input.len() {
            return None;
        }
        len = input[..count]
            .iter()
            .fold(0, |n, &b| (n << 8) | usize::from(b));
        input = &input[count..];
    }
    (len <= input.len()).then(|| (tag, &input[..len], &input[len..]))
}

fn validity(cert: &[u8]) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let (_, certificate, _) = element(cert)?;
    let (_, mut tbs, _) = element(certificate)?;
    let (tag, _, after_version) = element(tbs)?;
    if tag == VERSION_TAG {
        tbs = after_version;
    }
    // serialNumber, signature, issuer
    for _ in 0..3 {
        tbs = element(tbs)?.2;
    }
    let (_, validity, _) = element(tbs)?;
    let (tag, not_before, rest) = element(validity)?;
    let not_before = parse_time(tag, not_before)?;
    let (tag, not_after, _) = element(rest)?;
    Some((not_before, parse_time(tag, not_after)?))
}

fn parse_time(tag: u8, body: &[u8]) -> Option<DateTime<Utc>> {
    let text = std::str::from_utf8(body).ok()?;
    let full = match tag {
        UTC_TIME => {
            let century = if text.get(..2)?.parse::<u8>().ok()? < 50 {
                "20"
            } else {
                "19"
            };
            format!("{century}{text}")
        }
        GENERALIZED_TIME => text.to_owned(),
        _ => return None,
    };
    NaiveDateTime::parse_from_str(&full, "%Y%m%d%H%M%SZ")
        .ok()
        .map(|at| at.and_utc())
}
