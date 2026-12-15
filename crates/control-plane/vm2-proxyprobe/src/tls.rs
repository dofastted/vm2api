//! TLS over an open tunnel, with Node-shaped failures.
//!
//! - Forwarder liveness (`_socksProbe` `startTlsProbe`, proxy-pool.mjs:2280): `rejectUnauthorized:
//!   false` — any certificate is fine, only a completed handshake counts.
//! - Verified handshakes (latency target, api.anthropic.com, HTTPS geo): system trust store
//!   (webpki roots) plus, in tests, an extra CA (Node: `NODE_EXTRA_CA_CERTS` / `ca`).
//!
//! Failures carry an OpenSSL-style `code` the classifiers read: `ERR_TLS_CERT_ALTNAME_INVALID`,
//! `DEPTH_ZERO_SELF_SIGNED_CERT`, `UNABLE_TO_VERIFY_LEAF_SIGNATURE`, `CERT_HAS_EXPIRED`,
//! `CERT_NOT_YET_VALID`, `ECONNRESET` (peer closed mid-handshake), `EPROTO`.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, Error as TlsError, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

/// Why a forwarder handshake did not complete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TlsFailure {
    Timeout,
    /// The proxy closed before the handshake (`egress_tls_closed`).
    Closed,
    /// `err.message`.
    Error(String),
}

/// A failed verified handshake: Node's `err.code` and `err.message`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsError2 {
    pub code: String,
    pub message: String,
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    // Same provider as vm2-crag's fetch client (no aws-lc-rs / C toolchain in this workspace).
    #[allow(deprecated)]
    let p = rustls::crypto::ring::default_provider();
    Arc::new(p)
}

/// Accepts any certificate (`rejectUnauthorized: false`); signatures are still checked so the
/// handshake is a real one.
#[derive(Debug)]
struct AnyCert(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn liveness_config() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let p = provider();
        let cfg = rustls::ClientConfig::builder_with_provider(p.clone())
            .with_safe_default_protocol_versions()
            .expect("ring supports the default protocol versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCert(p)))
            .with_no_client_auth();
        Arc::new(cfg)
    })
    .clone()
}

/// Trust for verified handshakes: webpki roots plus optional extra CAs (PEM).
#[derive(Clone, Default)]
pub struct Trust {
    pub extra_ca_pem: Option<Arc<Vec<u8>>>,
}

impl Trust {
    pub fn system() -> Self {
        Self::default()
    }

    pub fn with_ca_pem(pem: Vec<u8>) -> Self {
        Self {
            extra_ca_pem: Some(Arc::new(pem)),
        }
    }

    /// The client config (cached per extra CA).
    pub fn config(&self) -> Arc<rustls::ClientConfig> {
        static SYSTEM: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
        match &self.extra_ca_pem {
            None => SYSTEM.get_or_init(|| build_verified(None)).clone(),
            Some(pem) => build_verified(Some(pem)),
        }
    }
}

fn build_verified(extra: Option<&Arc<Vec<u8>>>) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(pem) = extra {
        use rustls_pki_types::pem::PemObject as _;
        for c in CertificateDer::pem_slice_iter(pem).flatten() {
            let _ = roots.add(c);
        }
    }
    let cfg = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(cfg)
}

fn server_name(name: &str) -> Option<ServerName<'static>> {
    ServerName::try_from(name.to_string()).ok()
}

/// `tls.connect({ socket, servername, rejectUnauthorized: false })` with the tunnel's idle
/// timer still running (`secure.setTimeout(timeout)`). The stream is dropped afterwards.
pub async fn forwarder_handshake<S>(
    sock: S,
    servername: &str,
    idle: Duration,
) -> Result<(), TlsFailure>
where
    S: AsyncRead + AsyncWrite + Send + Unpin,
{
    let Some(name) = server_name(servername) else {
        return Err(TlsFailure::Error("Invalid servername".into()));
    };
    let connector = TlsConnector::from(liveness_config());
    match tokio::time::timeout(idle, connector.connect(name, sock)).await {
        Err(_) => Err(TlsFailure::Timeout),
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => {
            let f = classify_io(&e);
            if f.code == "ECONNRESET" && f.message.starts_with("Client network socket") {
                // Node reports a close before the handshake as an ECONNRESET `error` event,
                // which `secure.once('error')` turns into egress_tls_failed with that message.
                Err(TlsFailure::Error(f.message))
            } else {
                Err(TlsFailure::Error(f.message))
            }
        }
    }
}

/// A verified handshake (`rejectUnauthorized: true`, `servername` = `name`).
pub async fn verified_handshake<S>(
    sock: S,
    name: &str,
    trust: &Trust,
) -> Result<TlsStream<S>, TlsError2>
where
    S: AsyncRead + AsyncWrite + Send + Unpin,
{
    let Some(sn) = server_name(name) else {
        return Err(TlsError2 {
            code: "ERR_INVALID_ARG_VALUE".into(),
            message: format!("Invalid servername {name}"),
        });
    };
    TlsConnector::from(trust.config())
        .connect(sn, sock)
        .await
        .map_err(|e| classify_io(&e))
}

/// The disconnect text Node gives a handshake the peer closed.
pub const DISCONNECTED: &str =
    "Client network socket disconnected before secure TLS connection was established";

/// Map a handshake failure onto Node's `code` / `message`.
pub fn classify_io(e: &std::io::Error) -> TlsError2 {
    if let Some(te) = e.get_ref().and_then(|r| r.downcast_ref::<TlsError>()) {
        return classify_tls(te);
    }
    match e.kind() {
        std::io::ErrorKind::UnexpectedEof => TlsError2 {
            code: "ECONNRESET".into(),
            message: DISCONNECTED.into(),
        },
        _ => {
            let n = crate::nodeio::io_error("read", e);
            TlsError2 {
                code: n.code,
                message: n.message,
            }
        }
    }
}

fn classify_tls(e: &TlsError) -> TlsError2 {
    let (code, message): (&str, String) = match e {
        TlsError::InvalidCertificate(c) => match c {
            CertificateError::NotValidForNameContext {
                expected,
                presented,
            } => (
                "ERR_TLS_CERT_ALTNAME_INVALID",
                altname_message(&expected.to_str(), presented),
            ),
            CertificateError::NotValidForName => (
                "ERR_TLS_CERT_ALTNAME_INVALID",
                "Hostname/IP does not match certificate's altnames".into(),
            ),
            CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
                ("CERT_HAS_EXPIRED", "certificate has expired".into())
            }
            CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
                ("CERT_NOT_YET_VALID", "certificate is not yet valid".into())
            }
            CertificateError::UnknownIssuer => (
                "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
                "unable to verify the first certificate".into(),
            ),
            CertificateError::BadSignature => (
                "CERT_SIGNATURE_FAILURE",
                "certificate signature failure".into(),
            ),
            _ => ("UNABLE_TO_VERIFY_LEAF_SIGNATURE", format!("{c:?}")),
        },
        TlsError::InvalidMessage(_) | TlsError::InappropriateMessage { .. } => (
            "ERR_SSL_WRONG_VERSION_NUMBER",
            "SSL routines:tls_validate_record_header:wrong version number".into(),
        ),
        TlsError::AlertReceived(a) => (
            "ERR_SSL_TLSV1_ALERT",
            format!("SSL routines:ssl3_read_bytes:tlsv1 alert {a:?}"),
        ),
        other => ("EPROTO", other.to_string()),
    };
    TlsError2 {
        code: code.into(),
        message,
    }
}

/// Node's `checkServerIdentity` text for a DNS name: `Hostname/IP does not match certificate's
/// altnames: Host: <name>. is not in the cert's altnames: DNS:a, DNS:b` (rustls presents
/// `DnsName("a")` / `IpAddress(1.2.3.4)`, rewritten to OpenSSL's `DNS:` / `IP Address:`).
pub fn altname_message(expected: &str, presented: &[String]) -> String {
    let names: Vec<String> = presented
        .iter()
        .map(|p| {
            if let Some(n) = p
                .strip_prefix("DnsName(\"")
                .and_then(|s| s.strip_suffix("\")"))
            {
                format!("DNS:{n}")
            } else if let Some(n) = p
                .strip_prefix("IpAddress(")
                .and_then(|s| s.strip_suffix(')'))
            {
                format!("IP Address:{n}")
            } else {
                p.clone()
            }
        })
        .collect();
    if expected.parse::<std::net::IpAddr>().is_ok() {
        format!(
            "Hostname/IP does not match certificate's altnames: IP: {expected} is not in the cert's list: {}",
            names.join(", ")
        )
    } else {
        format!(
            "Hostname/IP does not match certificate's altnames: Host: {expected}. is not in the cert's altnames: {}",
            names.join(", ")
        )
    }
}

/// A self-signed leaf (the only certificate presented, not trusted) is `DEPTH_ZERO_SELF_SIGNED_CERT`
/// in OpenSSL; rustls reports both it and an unknown chain as `UnknownIssuer`. The two classify the
/// same way in every consumer (`tls_cert_invalid` / `tls_error`), so the distinction is cosmetic.
pub const SELF_SIGNED_NOTE: &str = "UnknownIssuer covers DEPTH_ZERO_SELF_SIGNED_CERT";
