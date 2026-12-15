//! KSG1 direct links to a node's kin-slot-gate (`cluster/direct-link.mjs`).
//!
//! TCP + TLS 1.3 to the node's gate, certificate pinned by SHA-256 of its DER (no CA, no SNI);
//! only after the pin matched is the preface `KSG1 <token> <vm> <kernel|worker|ping>\n` sent,
//! and the gate answers `OK\n` (then raw bytes) or `ERR <code>\n`. A failed dial before the
//! preface leaves the SSH path untouched; the manager backs the node off for 30 s.

use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

pub const GATE_CONTAINER: &str = "kin-slot-gate";
pub const GATE_DEFAULT_PORT: u16 = 7790;
pub const GATE_DIAL_TIMEOUT_MS: u64 = 3_000;
pub const GATE_MOUNT: &str = concat!("/etc", "/kin-slot-gate");
pub const PREFACE: &str = "KSG1";
pub const REPLY_MAX: usize = 64;
pub const PREFACE_MAX: usize = 512;

/// `{ address, port, token, certSha256 }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateLink {
    pub address: String,
    pub port: u16,
    pub token: String,
    pub cert_sha256: Option<String>,
}

/// A gate failure (`err.code` of `gateError`).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct GateError {
    pub code: String,
    pub message: String,
}

fn gate_error(code: &str, message: impl Into<String>) -> GateError {
    GateError {
        code: code.to_string(),
        message: message.into(),
    }
}

/// `isSafePrefaceToken`: non-empty printable ASCII without spaces.
pub fn is_safe_preface_token(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|c| c > 0x20 && c < 0x7f)
}

/// The preface line, or `gate_bad_request`.
pub fn preface_line(token: &str, vm_id: &str, kind: &str) -> Result<String, GateError> {
    let line = format!("{PREFACE} {token} {vm_id} {kind}\n");
    if !is_safe_preface_token(token)
        || !is_safe_preface_token(vm_id)
        || !is_safe_preface_token(kind)
        || line.len() > PREFACE_MAX
    {
        return Err(gate_error("gate_bad_request", "invalid gate preface"));
    }
    Ok(line)
}

/// Normalized pin (`trim`, drop `:`, lower case, 64 hex), else `None`.
pub fn normalize_pin(pin: &str) -> Option<String> {
    let p = pin.trim().replace(':', "").to_lowercase();
    (p.len() == 64 && p.bytes().all(|b| b.is_ascii_hexdigit())).then_some(p)
}

/// The gate's reply line → `Ok` or the `gate_<code>` error (`onData`).
pub fn parse_reply(line: &str) -> Result<(), GateError> {
    let reply = line.strip_suffix('\r').unwrap_or(line);
    if reply == "OK" {
        return Ok(());
    }
    let code = reply
        .strip_prefix("ERR ")
        .filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
        .unwrap_or("bad_reply");
    Err(gate_error(
        &format!("gate_{code}"),
        format!("gate refused: {code}"),
    ))
}

/// `newGateToken()`.
pub fn new_gate_token() -> String {
    vm2_slot::util::random_hex(32).unwrap_or_default()
}

/// `parseDirectLinkInput(body)`: an IP literal and a port 1024–65535 (default 7790).
pub fn parse_direct_link_input(
    address: &str,
    port: Option<&serde_json::Value>,
) -> crate::ClusterResult<(String, u16)> {
    let address = address.trim().to_string();
    if address.parse::<IpAddr>().is_err() {
        return Err(crate::ClusterError::new(
            400,
            "invalid_direct_address",
            "直连地址必须是 IP",
        ));
    }
    let port = match port {
        None | Some(serde_json::Value::Null) => GATE_DEFAULT_PORT as f64,
        Some(serde_json::Value::String(s)) if s.is_empty() => GATE_DEFAULT_PORT as f64,
        Some(serde_json::Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(serde_json::Value::String(s)) => s.trim().parse::<f64>().unwrap_or(f64::NAN),
        Some(_) => f64::NAN,
    };
    if port.fract() != 0.0 || !(1024.0..=65535.0).contains(&port) {
        return Err(crate::ClusterError::new(
            400,
            "invalid_direct_port",
            "直连端口须为 1024–65535",
        ));
    }
    Ok((address, port as u16))
}

#[derive(Debug)]
struct PinVerifier {
    pin: [u8; 32],
    mismatch: Arc<AtomicBool>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let got: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if subtle_eq(&got, &self.pin) {
            Ok(ServerCertVerified::assertion())
        } else {
            self.mismatch.store(true, Ordering::Release);
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(
            rustls::PeerIncompatible::Tls12NotOfferedOrEnabled,
        ))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The workspace pins rustls with `ring` only (pure Rust, same as gateway-upstream).
#[allow(deprecated)]
fn ring_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn subtle_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// An authenticated gate stream with any bytes that followed `OK\n`.
pub struct GateStream {
    inner: TlsStream<TcpStream>,
    pending: Vec<u8>,
}

impl AsyncRead for GateStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if !self.pending.is_empty() {
            let n = self.pending.len().min(buf.remaining());
            let chunk: Vec<u8> = self.pending.drain(..n).collect();
            buf.put_slice(&chunk);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for GateStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        b: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, b)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// When the dial failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateStage {
    /// Nothing was sent: the caller may use SSH (`rejectConn`).
    BeforePreface,
    /// The preface went out and the gate refused or died (`rejectReady`).
    AfterPreface,
}

/// `dialGate({ ...link, vmId, kind, timeoutMs })` → the stream once the gate said `OK`.
/// Node resolves at "preface written" and lets the caller pipe before the reply; the relay
/// only splices after `OK`, so this waits for the reply (DIFFERENCES.md S10-03).
pub async fn dial_gate(
    link: &GateLink,
    vm_id: &str,
    kind: &str,
    timeout: Duration,
) -> Result<GateStream, (GateStage, GateError)> {
    let before = |e: GateError| (GateStage::BeforePreface, e);
    let pin = link
        .cert_sha256
        .as_deref()
        .and_then(normalize_pin)
        .ok_or_else(|| {
            before(gate_error(
                "gate_cert_mismatch",
                "no pinned gate certificate",
            ))
        })?;
    let line = preface_line(&link.token, vm_id, kind).map_err(before)?;
    let mut pin_bytes = [0u8; 32];
    hex::decode_to_slice(&pin, &mut pin_bytes)
        .map_err(|_| before(gate_error("gate_cert_mismatch", "bad pin")))?;
    let ip: IpAddr = link
        .address
        .parse()
        .map_err(|_| before(gate_error("gate_unreachable", "gate address is not an IP")))?;
    let addr = SocketAddr::new(ip, link.port);
    let sent = Arc::new(AtomicBool::new(false));
    let sent2 = sent.clone();
    let work = async move {
        let tcp = TcpStream::connect(addr)
            .await
            .map_err(|e| before(gate_error("gate_unreachable", e.to_string())))?;
        let _ = tcp.set_nodelay(true);
        let provider = ring_provider();
        let mismatch = Arc::new(AtomicBool::new(false));
        let verifier = Arc::new(PinVerifier {
            pin: pin_bytes,
            mismatch: mismatch.clone(),
            provider: provider.clone(),
        });
        let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| before(gate_error("gate_unreachable", e.to_string())))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        cfg.enable_sni = false;
        let name = ServerName::IpAddress(ip.into());
        let mut tls = match TlsConnector::from(Arc::new(cfg)).connect(name, tcp).await {
            Ok(s) => s,
            Err(e) => {
                return Err(before(if mismatch.load(Ordering::Acquire) {
                    gate_error(
                        "gate_cert_mismatch",
                        "gate certificate does not match the pinned one",
                    )
                } else {
                    gate_error("gate_unreachable", e.to_string())
                }));
            }
        };
        let after = |e: GateError| (GateStage::AfterPreface, e);
        tls.write_all(line.as_bytes())
            .await
            .map_err(|e| before(gate_error("gate_unreachable", e.to_string())))?;
        tls.flush()
            .await
            .map_err(|e| after(gate_error("gate_unreachable", e.to_string())))?;
        sent2.store(true, Ordering::Release);
        let mut buf = Vec::new();
        let mut scratch = [0u8; 256];
        loop {
            if let Some(nl) = buf.iter().position(|b| *b == b'\n') {
                let text = String::from_utf8_lossy(&buf[..nl]).into_owned();
                parse_reply(&text).map_err(after)?;
                return Ok(GateStream {
                    inner: tls,
                    pending: buf[nl + 1..].to_vec(),
                });
            }
            if buf.len() > REPLY_MAX {
                return Err(after(gate_error("gate_bad_reply", "gate reply too long")));
            }
            let n = tls
                .read(&mut scratch)
                .await
                .map_err(|e| after(gate_error("gate_unreachable", e.to_string())))?;
            if n == 0 {
                return Err(after(gate_error("gate_unreachable", "gate closed")));
            }
            buf.extend_from_slice(&scratch[..n]);
        }
    };
    match tokio::time::timeout(timeout, work).await {
        Ok(r) => r,
        Err(_) => {
            let stage = if sent.load(Ordering::Acquire) {
                GateStage::AfterPreface
            } else {
                GateStage::BeforePreface
            };
            Err((stage, gate_error("gate_unreachable", "gate timeout")))
        }
    }
}

/// `pingGate(link)`: round trip of one authenticated ping, in ms.
pub async fn ping_gate(link: &GateLink, timeout: Duration) -> Result<f64, GateError> {
    let t0 = std::time::Instant::now();
    let s = dial_gate(link, "-", "ping", timeout)
        .await
        .map_err(|(_, e)| e)?;
    drop(s);
    Ok(t0.elapsed().as_secs_f64() * 1000.0)
}

/// `certSha256(pem)`: hex SHA-256 of the certificate DER.
pub fn cert_sha256_of_der(der: &[u8]) -> String {
    hex::encode(Sha256::digest(der))
}

/// PEM → DER of the first certificate.
pub fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    let start = pem.find("-----BEGIN CERTIFICATE-----")? + "-----BEGIN CERTIFICATE-----".len();
    let end = pem[start..].find("-----END CERTIFICATE-----")? + start;
    let body: String = pem[start..end]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    base64::engine::general_purpose::STANDARD.decode(body).ok()
}
