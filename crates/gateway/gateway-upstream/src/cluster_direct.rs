//! Cluster direct link (TLS 1.3 + SHA-256 certificate pinning + `KSG1` preface)
//! for dialing remote cluster nodes' `kin-slot-gate` directly from Rust without
//! double-hopping through Node's local `SocketRelay` UDS proxy.
//!
//! Wire contract (SSOT: `src/lib/cluster/direct-link.mjs` & `worker/internal/slotgate/slotgate.go`):
//! - TCP + TLS 1.3 only (`minVersion = TLSv1.3`), `TCP_NODELAY = true`, TCP keepalive 30s.
//! - Server presents a self-signed ECDSA P-256 cert (CN `kin-slot-gate`, no CA / no SAN IP).
//!   Client verifies `lowercase_hex(sha256(peer_end_entity_der)) == cert_sha256` (constant-time)
//!   and verifies the TLS 1.3 handshake signature before writing any token bytes.
//! - Preface frame: `KSG1 <token> <vm_id> <kernel|worker|ping|codex-continuation>\n` (max 512 bytes; `vm_id` = `"-"` for `ping`).
//! - Reply frame: `OK\n` or `ERR <code>\n` (max 64 bytes; codes: `auth`, `bad_request`, `no_socket`).
//! - `codex-continuation` prefixes the spliced stream with the 32-byte SHA-256 of the active workspace.
//! - Backoff: failures other than `NoSocket` trigger a 30s per-node backoff (`DIRECT_LINK_BACKOFF_MS`)
//!   falling back to local UDS (`SocketRelay` / SSH).

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use bytes::Bytes;
use compact_str::CompactString;
use dashmap::DashMap;
use gateway_store::VmRuntimeRecord;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme,
};
use rustls_pki_types::{CertificateDer, IpAddr as PkiIpAddr, ServerName, UnixTime};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpSocket, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

pub const GATE_DEFAULT_PORT: u16 = 7790;
pub const GATE_DIAL_TIMEOUT_MS: u64 = 3_000;
pub const GATE_PREFACE_MAGIC: &str = "KSG1";
pub const GATE_PREFACE_MAX_BYTES: usize = 512;
pub const GATE_REPLY_MAX_BYTES: usize = 64;
pub const DIRECT_LINK_BACKOFF_MS: u64 = 30_000;
pub const ENC_V1_PREFIX: &str = "enc:v1:";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateSocketKind {
    Kernel,
    CodexContinuation,
    Worker,
    Ping,
}

impl GateSocketKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Kernel => "kernel",
            Self::CodexContinuation => "codex-continuation",
            Self::Worker => "worker",
            Self::Ping => "ping",
        }
    }
}

/// Decrypted direct-link target for one cluster node (from `cluster_node_direct_links`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClusterDirectLinkConfig {
    pub node_id: CompactString,
    /// IP literal (IPv4 or IPv6); no DNS lookup on the request path.
    pub address: String,
    pub port: u16,
    /// Decrypted per-node gate token (>= 32 non-whitespace chars), or `enc:v1:...` at-rest ciphertext.
    pub token: String,
    /// Lowercase 64-char hex SHA-256 of the gate's self-signed DER certificate.
    pub cert_sha256: String,
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum GateConfigError {
    #[error("invalid direct-link IP literal: {0}")]
    InvalidAddress(String),
    #[error("invalid direct-link port: {0}")]
    InvalidPort(u16),
    #[error("missing database secret (VM2API_DB_SECRET / KIN_DB_SECRET) for enc:v1 token")]
    MissingSecret,
    #[error("invalid enc:v1 ciphertext: {0}")]
    InvalidCiphertext(String),
    #[error("AES-256-GCM authentication tag mismatch")]
    DecryptAuthFailed,
    #[error("invalid gate token (must be >= 32 non-whitespace chars)")]
    InvalidToken,
    #[error("invalid pinned certificate SHA-256 hex")]
    InvalidCertPin,
}

impl ClusterDirectLinkConfig {
    /// Construct and validate a `ClusterDirectLinkConfig` from a raw `cluster_node_direct_links` row,
    /// decrypting `enc:v1:<iv_b64>:<tag_b64>:<ct_b64>` tokens when present (`src/lib/db/secure.mjs`).
    pub fn from_db_row(
        node_id: impl Into<CompactString>,
        address: &str,
        port: Option<u16>,
        raw_token: &str,
        cert_sha256: Option<&str>,
        secret_override: Option<&str>,
    ) -> Result<Self, GateConfigError> {
        let trimmed_addr = address.trim();
        let _: IpAddr = trimmed_addr
            .parse()
            .map_err(|_| GateConfigError::InvalidAddress(trimmed_addr.to_owned()))?;
        let resolved_port = match port {
            None | Some(0) => GATE_DEFAULT_PORT,
            Some(p) if p >= 1024 => p,
            Some(p) => return Err(GateConfigError::InvalidPort(p)),
        };
        let token = decrypt_gate_token(raw_token, secret_override)?;
        if !is_valid_gate_token(&token) {
            return Err(GateConfigError::InvalidToken);
        }
        let pin = cert_sha256.unwrap_or("").trim().to_ascii_lowercase();
        if !pin.is_empty() && parse_sha256_hex(&pin).is_none() {
            return Err(GateConfigError::InvalidCertPin);
        }
        Ok(Self {
            node_id: node_id.into(),
            address: trimmed_addr.to_owned(),
            port: resolved_port,
            token,
            cert_sha256: pin,
        })
    }
}

/// Compute lowercase 64-char hex SHA-256 digest of a DER-encoded X.509 certificate,
/// matching `direct-link.mjs:certSha256`.
pub fn cert_der_sha256_hex(der: &[u8]) -> String {
    let digest = Sha256::digest(der);
    hex::encode(digest)
}

/// Decrypt a `cluster_node_direct_links.token` value matching `src/lib/db/secure.mjs:maybeDecrypt`.
///
/// Format: `enc:v1:<iv_b64>:<tag_b64>:<ciphertext_b64>` with AES-256-GCM (`key = SHA256(secret)`).
/// Values without the `enc:v1:` prefix are returned verbatim as plaintext.
pub fn decrypt_gate_token(
    raw_value: &str,
    secret_override: Option<&str>,
) -> Result<String, GateConfigError> {
    let Some(rest) = raw_value.strip_prefix(ENC_V1_PREFIX) else {
        return Ok(raw_value.to_owned());
    };

    let env_secret;
    let secret = match secret_override.filter(|s| !s.is_empty()) {
        Some(s) => s,
        None => {
            env_secret = std::env::var("VM2API_DB_SECRET")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    std::env::var("KIN_DB_SECRET")
                        .ok()
                        .filter(|s| !s.is_empty())
                })
                .ok_or(GateConfigError::MissingSecret)?;
            env_secret.as_str()
        }
    };

    let mut parts = rest.split(':');
    let iv_b64 = parts
        .next()
        .ok_or_else(|| GateConfigError::InvalidCiphertext("missing iv".to_owned()))?;
    let tag_b64 = parts
        .next()
        .ok_or_else(|| GateConfigError::InvalidCiphertext("missing tag".to_owned()))?;
    let ct_b64 = parts
        .next()
        .ok_or_else(|| GateConfigError::InvalidCiphertext("missing ciphertext".to_owned()))?;
    if parts.next().is_some() {
        return Err(GateConfigError::InvalidCiphertext(
            "unexpected trailing segment".to_owned(),
        ));
    }

    let iv = BASE64_STD
        .decode(iv_b64)
        .map_err(|e| GateConfigError::InvalidCiphertext(format!("invalid iv base64: {e}")))?;
    if iv.is_empty() {
        return Err(GateConfigError::InvalidCiphertext("empty iv".to_owned()));
    }
    let tag_vec = BASE64_STD
        .decode(tag_b64)
        .map_err(|e| GateConfigError::InvalidCiphertext(format!("invalid tag base64: {e}")))?;
    let tag: [u8; 16] = tag_vec
        .try_into()
        .map_err(|_| GateConfigError::InvalidCiphertext("gcm tag must be 16 bytes".to_owned()))?;
    let ciphertext = BASE64_STD.decode(ct_b64).map_err(|e| {
        GateConfigError::InvalidCiphertext(format!("invalid ciphertext base64: {e}"))
    })?;

    let key: [u8; 32] = Sha256::digest(secret.as_bytes()).into();
    let plain_bytes = aes256_gcm_decrypt(&key, &iv, &ciphertext, &tag)?;
    String::from_utf8(plain_bytes)
        .map_err(|e| GateConfigError::InvalidCiphertext(format!("invalid utf8 plaintext: {e}")))
}

/// Encrypt a gate token in `enc:v1:<iv_b64>:<tag_b64>:<ciphertext_b64>` format,
/// matching `src/lib/db/secure.mjs:encryptString`.
pub fn encrypt_gate_token(plain: &str, secret: &str, iv: &[u8; 12]) -> String {
    let key: [u8; 32] = Sha256::digest(secret.as_bytes()).into();
    let (ciphertext, tag) = aes256_gcm_encrypt(&key, iv, plain.as_bytes());
    format!(
        "{ENC_V1_PREFIX}{}:{}:{}",
        BASE64_STD.encode(iv),
        BASE64_STD.encode(tag),
        BASE64_STD.encode(ciphertext)
    )
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum GateDialError {
    #[error("gate certificate does not match pinned SHA-256")]
    CertMismatch,
    #[error("gate refused authentication")]
    AuthFailed,
    #[error("remote slot socket is absent")]
    NoSocket,
    #[error("gate rejected malformed preface")]
    BadRequest,
    #[error("gate returned unexpected reply: {0}")]
    BadReply(String),
    #[error("gate dial timed out")]
    Timeout,
    #[error("gate unreachable: {0}")]
    Unreachable(String),
}

impl GateDialError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::CertMismatch => "gate_cert_mismatch",
            Self::AuthFailed => "gate_auth",
            Self::NoSocket => "gate_no_socket",
            Self::BadRequest => "gate_bad_request",
            Self::BadReply(_) => "gate_bad_reply",
            Self::Timeout | Self::Unreachable(_) => "gate_unreachable",
        }
    }

    /// `gate_no_socket` means the slot kernel is restarting, and `gate_bad_request`
    /// is a per-request parameter validation error rather than a broken node link.
    pub const fn triggers_backoff(&self) -> bool {
        !matches!(self, Self::NoSocket | Self::BadRequest)
    }
}

/// Authenticated TLS 1.3 stream spliced to a remote slot's `kernel.sock` or `worker.sock`,
/// preserving any leftover bytes read after the `OK\n` preface reply.
pub struct GateStream {
    inner: TlsStream<TcpStream>,
    pending_read: Bytes,
}

impl GateStream {
    pub fn new(inner: TlsStream<TcpStream>, pending_read: Bytes) -> Self {
        Self {
            inner,
            pending_read,
        }
    }

    pub fn pending_bytes(&self) -> &[u8] {
        &self.pending_read
    }

    pub fn into_inner(self) -> (TlsStream<TcpStream>, Bytes) {
        (self.inner, self.pending_read)
    }
}

impl AsyncRead for GateStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.pending_read.is_empty() {
            let take = self.pending_read.len().min(buf.remaining());
            let chunk = self.pending_read.split_to(take);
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
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Optional async lookup hook for resolving `cluster_node_direct_links` rows on demand.
#[async_trait]
pub trait DirectLinkResolver: Send + Sync {
    async fn resolve_direct_link(&self, node_id: &str) -> Option<ClusterDirectLinkConfig>;
}

/// Outcome of attempting to dial a slot via `ClusterDirectDialer` before falling back to local UDS.
pub enum DirectSlotDialOutcome {
    /// Slot has no remote `node_id` (runs on the local host); dial local `UnixStream` as normal.
    LocalOnly,
    /// Authenticated TLS 1.3 stream spliced to the remote slot's `kernel.sock` or `worker.sock`.
    Connected {
        node_id: CompactString,
        stream: GateStream,
    },
    /// Slot belongs to a remote node whose direct link is unconfigured, in 30s backoff, or just failed;
    /// caller should fall back to the local UDS (`SocketRelay` / SSH).
    FallbackLocalUds {
        node_id: CompactString,
        reason: Option<GateDialError>,
    },
}

#[derive(Clone, Debug)]
struct CachedVmNodePlacement {
    len: u64,
    mtime_nanos: u128,
    node_id: Option<CompactString>,
}

/// Shared dialer managing per-node 30s backoff, VM placement lookup, and TLS 1.3 pinned
/// connections to remote `kin-slot-gate` instances.
#[derive(Default)]
pub struct ClusterDirectDialer {
    backoff_until_ms: DashMap<CompactString, u64>,
    links: DashMap<CompactString, Arc<ClusterDirectLinkConfig>>,
    vm_nodes: DashMap<CompactString, CompactString>,
    vm_file_cache: DashMap<PathBuf, CachedVmNodePlacement>,
    resolver: Option<Arc<dyn DirectLinkResolver>>,
}

impl fmt::Debug for ClusterDirectDialer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClusterDirectDialer")
            .field("backoff_entries", &self.backoff_until_ms.len())
            .field("cached_links", &self.links.len())
            .field("explicit_vm_nodes", &self.vm_nodes.len())
            .field("has_resolver", &self.resolver.is_some())
            .finish()
    }
}

impl ClusterDirectDialer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_resolver(mut self, resolver: Arc<dyn DirectLinkResolver>) -> Self {
        self.resolver = Some(resolver);
        self
    }

    /// Insert or update a node's direct-link configuration. If the config changed relative to the
    /// previous entry (e.g. rotated certificate pin or address), stale backoff state is cleared.
    pub fn upsert_link(&self, cfg: ClusterDirectLinkConfig) {
        let node_id = cfg.node_id.clone();
        let changed = self
            .links
            .get(&node_id)
            .map(|prev| prev.as_ref() != &cfg)
            .unwrap_or(true);
        self.links.insert(node_id.clone(), Arc::new(cfg));
        if changed {
            self.backoff_until_ms.remove(&node_id);
        }
    }

    pub fn remove_link(&self, node_id: &str) {
        self.links.remove(node_id);
        self.backoff_until_ms.remove(node_id);
    }

    pub fn replace_links(&self, items: impl IntoIterator<Item = ClusterDirectLinkConfig>) {
        let mut keep = HashSet::new();
        for cfg in items {
            keep.insert(cfg.node_id.clone());
            self.upsert_link(cfg);
        }
        self.links.retain(|k, _| keep.contains(k));
        self.backoff_until_ms.retain(|k, _| keep.contains(k));
    }

    pub fn get_link(&self, node_id: &str) -> Option<Arc<ClusterDirectLinkConfig>> {
        self.links.get(node_id).map(|r| Arc::clone(r.value()))
    }

    /// Explicitly bind `vm_id -> node_id` in memory (used by tests or runtime placement sync).
    pub fn register_vm_node(
        &self,
        vm_id: impl Into<CompactString>,
        node_id: impl Into<CompactString>,
    ) {
        let nid = node_id.into();
        let trimmed = nid.trim();
        if trimmed.is_empty() {
            self.vm_nodes.remove(vm_id.into().as_str());
        } else {
            self.vm_nodes
                .insert(vm_id.into(), CompactString::from(trimmed));
        }
    }

    pub fn unregister_vm_node(&self, vm_id: &str) {
        self.vm_nodes.remove(vm_id);
    }

    pub fn is_in_backoff(&self, node_id: &str, now_ms: u64) -> bool {
        let expired = match self.backoff_until_ms.get(node_id) {
            Some(until) if *until > now_ms => return true,
            Some(_) => true,
            None => false,
        };
        if expired {
            self.backoff_until_ms
                .remove_if(node_id, |_, until| *until <= now_ms);
        }
        false
    }

    pub fn record_failure(&self, node_id: &str, err: &GateDialError, now_ms: u64) {
        if err.triggers_backoff() && !node_id.is_empty() {
            self.backoff_until_ms.insert(
                CompactString::from(node_id),
                now_ms.saturating_add(DIRECT_LINK_BACKOFF_MS),
            );
        }
    }

    pub fn clear_backoff(&self, node_id: &str) {
        self.backoff_until_ms.remove(node_id);
    }

    /// Resolve the cluster `node_id` for `vm` (`None` when the VM runs locally):
    /// 1. Explicit in-memory `vm_nodes` registration;
    /// 2. Relay socket path `<socket_dir>/<node_id>/slots/<vm_id>/{kernel,worker}.sock`;
    /// 3. `<project_root>/vms/<vm_id>.json` `"node_id"` field (mtime-cached, matching `placement.mjs:55`).
    pub fn resolve_vm_node_id(
        &self,
        project_root: &Path,
        vm: &VmRuntimeRecord,
    ) -> Option<CompactString> {
        let vm_id = vm.vm_id.as_str().trim();
        if !is_valid_vm_id(vm_id) {
            return None;
        }
        if let Some(explicit) = self.vm_nodes.get(vm_id) {
            return Some(explicit.value().clone());
        }
        if let Some(ref sock_path) = vm.kernel_socket {
            if let Some(relay_node) = extract_node_id_from_relay_socket_path(sock_path, vm_id) {
                return Some(relay_node);
            }
        }
        self.read_vm_json_node_id(project_root, vm_id)
    }

    fn read_vm_json_node_id(&self, project_root: &Path, vm_id: &str) -> Option<CompactString> {
        if !is_valid_vm_id(vm_id) {
            return None;
        }
        let json_path = project_root.join("vms").join(format!("{vm_id}.json"));
        let Ok(meta) = std::fs::metadata(&json_path) else {
            self.vm_file_cache.remove(&json_path);
            return None;
        };
        let len = meta.len();
        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        if let Some(cached) = self.vm_file_cache.get(&json_path) {
            if cached.len == len && cached.mtime_nanos == mtime_nanos {
                return cached.node_id.clone();
            }
        }

        let parsed_node_id = std::fs::read(&json_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|val| {
                val.get("node_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(CompactString::from)
            });

        if self.vm_file_cache.len() >= 4_096 {
            self.vm_file_cache.clear();
        }
        self.vm_file_cache.insert(
            json_path,
            CachedVmNodePlacement {
                len,
                mtime_nanos,
                node_id: parsed_node_id.clone(),
            },
        );
        parsed_node_id
    }

    async fn resolve_link_config(&self, node_id: &str) -> Option<Arc<ClusterDirectLinkConfig>> {
        if let Some(cfg) = self.get_link(node_id) {
            return Some(cfg);
        }
        if let Some(ref resolver) = self.resolver {
            if let Some(mut cfg) = resolver.resolve_direct_link(node_id).await {
                if cfg.node_id.trim().is_empty() {
                    cfg.node_id = CompactString::from(node_id);
                }
                let resolved_id = cfg.node_id.clone();
                self.upsert_link(cfg);
                if resolved_id.as_str() != node_id {
                    if let Some(arc) = self.get_link(resolved_id.as_str()) {
                        self.links
                            .insert(CompactString::from(node_id), Arc::clone(&arc));
                        self.backoff_until_ms.remove(node_id);
                        return Some(arc);
                    }
                }
                return self.get_link(node_id);
            }
        }
        None
    }

    /// Attempt to dial a remote slot's `kernel.sock` or `worker.sock` through `kin-slot-gate`,
    /// enforcing per-node 30s backoff (excluding `NoSocket`) and signalling fallback to local UDS
    /// whenever the slot is remote and the gate cannot be used.
    pub async fn try_dial_vm_slot(
        &self,
        project_root: &Path,
        vm: &VmRuntimeRecord,
        kind: GateSocketKind,
        timeout: Duration,
    ) -> DirectSlotDialOutcome {
        let Some(node_id) = self.resolve_vm_node_id(project_root, vm) else {
            return DirectSlotDialOutcome::LocalOnly;
        };
        let Some(cfg) = self.resolve_link_config(node_id.as_str()).await else {
            return DirectSlotDialOutcome::FallbackLocalUds {
                node_id,
                reason: None,
            };
        };
        if cfg.cert_sha256.trim().is_empty() {
            return DirectSlotDialOutcome::FallbackLocalUds {
                node_id,
                reason: None,
            };
        }
        let now_ms = current_unix_ms();
        if self.is_in_backoff(node_id.as_str(), now_ms) {
            return DirectSlotDialOutcome::FallbackLocalUds {
                node_id,
                reason: None,
            };
        }

        match self.dial_gate(&cfg, vm.vm_id.as_str(), kind, timeout).await {
            Ok(stream) => {
                self.clear_backoff(node_id.as_str());
                DirectSlotDialOutcome::Connected { node_id, stream }
            }
            Err(err) => {
                self.record_failure(node_id.as_str(), &err, current_unix_ms());
                tracing::warn!(
                    node_id = %node_id,
                    vm_id = %vm.vm_id,
                    kind = kind.as_str(),
                    code = err.code(),
                    backoff = err.triggers_backoff(),
                    "cluster direct gate dial failed; falling back to local UDS"
                );
                DirectSlotDialOutcome::FallbackLocalUds {
                    node_id,
                    reason: Some(err),
                }
            }
        }
    }

    /// Dial a remote node's `kin-slot-gate`, verify the pinned TLS 1.3 certificate SHA-256,
    /// send `KSG1 <token> <vm_id> <kind>\n`, and consume the `OK\n` reply.
    pub async fn dial_gate(
        &self,
        cfg: &ClusterDirectLinkConfig,
        vm_id: &str,
        kind: GateSocketKind,
        timeout: Duration,
    ) -> Result<GateStream, GateDialError> {
        let Some(expected_sha256) = parse_sha256_hex(cfg.cert_sha256.trim()) else {
            return Err(GateDialError::CertMismatch);
        };

        let addr_trimmed = cfg.address.trim();
        let ip: IpAddr = addr_trimmed.parse().map_err(|_| {
            GateDialError::Unreachable(format!(
                "direct-link address '{addr_trimmed}' is not an IP literal"
            ))
        })?;
        let port = if cfg.port == 0 {
            GATE_DEFAULT_PORT
        } else {
            cfg.port
        };
        if port == 0 {
            return Err(GateDialError::Unreachable("invalid gate port 0".to_owned()));
        }

        let plain_token =
            decrypt_gate_token(&cfg.token, None).map_err(|_| GateDialError::AuthFailed)?;
        if !is_valid_gate_token(&plain_token) {
            return Err(GateDialError::BadRequest);
        }

        let effective_vm_id = match kind {
            GateSocketKind::Ping => "-",
            GateSocketKind::Kernel | GateSocketKind::CodexContinuation | GateSocketKind::Worker => {
                let trimmed_vm = vm_id.trim();
                if !is_valid_vm_id(trimmed_vm) {
                    return Err(GateDialError::BadRequest);
                }
                trimmed_vm
            }
        };

        let preface = format!(
            "{GATE_PREFACE_MAGIC} {plain_token} {effective_vm_id} {}\n",
            kind.as_str()
        );
        if preface.len() > GATE_PREFACE_MAX_BYTES {
            return Err(GateDialError::BadRequest);
        }

        let effective_timeout = if timeout.is_zero() {
            Duration::from_millis(GATE_DIAL_TIMEOUT_MS)
        } else {
            timeout
        };

        let target_addr = SocketAddr::new(ip, port);
        match tokio::time::timeout(
            effective_timeout,
            dial_gate_inner(target_addr, ip, expected_sha256, preface.as_bytes()),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Err(GateDialError::Timeout),
        }
    }

    /// Perform one authenticated `ping` round-trip against `kin-slot-gate`.
    /// Clears any active backoff on `cfg.node_id` upon success and records 30s backoff on failure.
    pub async fn ping_gate(
        &self,
        cfg: &ClusterDirectLinkConfig,
        timeout: Duration,
    ) -> Result<Duration, GateDialError> {
        let start = tokio::time::Instant::now();
        match self
            .dial_gate(cfg, "-", GateSocketKind::Ping, timeout)
            .await
        {
            Ok(mut stream) => {
                let _ = stream.shutdown().await;
                self.clear_backoff(cfg.node_id.as_str());
                Ok(start.elapsed())
            }
            Err(err) => {
                self.record_failure(cfg.node_id.as_str(), &err, current_unix_ms());
                Err(err)
            }
        }
    }
}

async fn dial_gate_inner(
    target_addr: SocketAddr,
    ip: IpAddr,
    expected_sha256: [u8; 32],
    preface_bytes: &[u8],
) -> Result<GateStream, GateDialError> {
    let tcp_sock = match target_addr {
        SocketAddr::V4(_) => TcpSocket::new_v4(),
        SocketAddr::V6(_) => TcpSocket::new_v6(),
    }
    .map_err(|e| GateDialError::Unreachable(format!("create tcp socket failed: {e}")))?;

    let _ = tcp_sock.set_keepalive(true);

    let tcp_stream = tcp_sock.connect(target_addr).await.map_err(|e| {
        GateDialError::Unreachable(format!("tcp connect {target_addr} failed: {e}"))
    })?;
    let _ = tcp_stream.set_nodelay(true);

    let provider = ring_crypto_provider();
    let mismatch_seen = Arc::new(AtomicBool::new(false));
    let verifier = Arc::new(PinnedGateCertVerifier {
        expected_sha256,
        mismatch_seen: Arc::clone(&mismatch_seen),
        provider: Arc::clone(&provider),
    });

    let mut tls_cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| GateDialError::Unreachable(format!("tls13 config build failed: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls_cfg.enable_sni = false;

    let server_name = ServerName::IpAddress(PkiIpAddr::from(ip));
    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let mut tls_stream = match connector.connect(server_name, tcp_stream).await {
        Ok(s) => s,
        Err(err) => {
            if mismatch_seen.load(Ordering::Acquire) {
                return Err(GateDialError::CertMismatch);
            }
            return Err(GateDialError::Unreachable(format!(
                "tls13 handshake with {target_addr} failed: {err}"
            )));
        }
    };

    // Pin matched and TLS 1.3 CertificateVerify passed: now safe to transmit gate token preface.
    tls_stream
        .write_all(preface_bytes)
        .await
        .map_err(|e| GateDialError::Unreachable(format!("write gate preface failed: {e}")))?;
    tls_stream
        .flush()
        .await
        .map_err(|e| GateDialError::Unreachable(format!("flush gate preface failed: {e}")))?;

    let mut buf = Vec::with_capacity(128);
    let mut scratch = [0u8; 256];
    loop {
        if let Some(nl_idx) = buf.iter().position(|&b| b == b'\n') {
            if nl_idx > GATE_REPLY_MAX_BYTES {
                return Err(GateDialError::BadReply("gate reply too long".to_owned()));
            }
            let raw_line = std::str::from_utf8(&buf[..nl_idx])
                .map_err(|_| GateDialError::BadReply("non-utf8 gate reply".to_owned()))?;
            let reply_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if reply_line == "OK" {
                let leftover = Bytes::copy_from_slice(&buf[nl_idx + 1..]);
                return Ok(GateStream::new(tls_stream, leftover));
            }
            return Err(parse_gate_err_reply(reply_line));
        }

        if buf.len() > GATE_REPLY_MAX_BYTES {
            return Err(GateDialError::BadReply("gate reply too long".to_owned()));
        }

        let n = tls_stream
            .read(&mut scratch)
            .await
            .map_err(|e| GateDialError::Unreachable(format!("read gate reply failed: {e}")))?;
        if n == 0 {
            if mismatch_seen.load(Ordering::Acquire) {
                return Err(GateDialError::CertMismatch);
            }
            return Err(GateDialError::Unreachable("gate closed".to_owned()));
        }
        buf.extend_from_slice(&scratch[..n]);
    }
}

fn parse_gate_err_reply(reply_line: &str) -> GateDialError {
    if let Some(code) = reply_line.strip_prefix("ERR ") {
        if !code.is_empty() && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            return match code {
                "auth" => GateDialError::AuthFailed,
                "no_socket" => GateDialError::NoSocket,
                "bad_request" => GateDialError::BadRequest,
                other => GateDialError::BadReply(other.to_owned()),
            };
        }
    }
    GateDialError::BadReply(reply_line.to_owned())
}

#[derive(Debug)]
struct PinnedGateCertVerifier {
    expected_sha256: [u8; 32],
    mismatch_seen: Arc<AtomicBool>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedGateCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let actual: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if !bool::from(actual.ct_eq(&self.expected_sha256)) {
            self.mismatch_seen.store(true, Ordering::Release);
            return Err(TlsError::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::PeerIncompatible(
            rustls::PeerIncompatible::Tls12NotOfferedOrEnabled,
        ))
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
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[allow(deprecated)]
fn ring_crypto_provider() -> Arc<CryptoProvider> {
    // Workspace pins `rustls` with `features = ["ring", "std"]` (pure Rust / zero OpenSSL).
    Arc::new(rustls::crypto::ring::default_provider())
}

fn parse_sha256_hex(raw: &str) -> Option<[u8; 32]> {
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let decoded = hex::decode(raw).ok()?;
    decoded.try_into().ok()
}

fn is_valid_gate_token(tok: &str) -> bool {
    tok.len() >= 32
        && !tok
            .bytes()
            .any(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
}

fn is_valid_vm_id(vm_id: &str) -> bool {
    (1..=128).contains(&vm_id.len())
        && vm_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn extract_node_id_from_relay_socket_path(sock_path: &Path, vm_id: &str) -> Option<CompactString> {
    let file_name = sock_path.file_name()?.to_str()?;
    if file_name != "kernel.sock" && file_name != "worker.sock" {
        return None;
    }
    let vm_dir = sock_path.parent()?;
    if vm_dir.file_name()?.to_str()? != vm_id {
        return None;
    }
    let slots_dir = vm_dir.parent()?;
    if slots_dir.file_name()?.to_str()? != "slots" {
        return None;
    }
    let node_dir = slots_dir.parent()?;
    let node_id = node_dir.file_name()?.to_str()?.trim();
    if node_id.is_empty() {
        return None;
    }
    Some(CompactString::from(node_id))
}

pub(crate) fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// --- Pure-Rust NIST SP 800-38D AES-256-GCM (`src/lib/db/secure.mjs` compatibility) ---

const AES_SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const AES_RCON: [u8; 8] = [0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40];

fn aes_sub_word(w: u32) -> u32 {
    let b = w.to_be_bytes();
    u32::from_be_bytes([
        AES_SBOX[b[0] as usize],
        AES_SBOX[b[1] as usize],
        AES_SBOX[b[2] as usize],
        AES_SBOX[b[3] as usize],
    ])
}

fn aes256_expand_key(key: &[u8; 32]) -> [[u8; 16]; 15] {
    let mut w = [0u32; 60];
    for (word, chunk) in w.iter_mut().take(8).zip(key.chunks_exact(4)) {
        *word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    for i in 8..60 {
        let mut temp = w[i - 1];
        if i % 8 == 0 {
            temp = aes_sub_word(temp.rotate_left(8)) ^ ((AES_RCON[i / 8] as u32) << 24);
        } else if i % 8 == 4 {
            temp = aes_sub_word(temp);
        }
        w[i] = w[i - 8] ^ temp;
    }

    let mut rk = [[0u8; 16]; 15];
    for (r, round_key) in rk.iter_mut().enumerate() {
        for c in 0..4 {
            let bytes = w[r * 4 + c].to_be_bytes();
            round_key[c * 4..c * 4 + 4].copy_from_slice(&bytes);
        }
    }
    rk
}

#[inline]
fn gf256_xtime(x: u8) -> u8 {
    let hi = x >> 7;
    (x << 1) ^ (0x1b & 0u8.wrapping_sub(hi))
}

fn aes256_encrypt_block(rk: &[[u8; 16]; 15], block: &[u8; 16]) -> [u8; 16] {
    let mut s = *block;
    for (dst, &k) in s.iter_mut().zip(rk[0].iter()) {
        *dst ^= k;
    }

    for round_key in rk.iter().take(14).skip(1) {
        for byte in &mut s {
            *byte = AES_SBOX[*byte as usize];
        }
        s = [
            s[0], s[5], s[10], s[15], s[4], s[9], s[14], s[3], s[8], s[13], s[2], s[7], s[12],
            s[1], s[6], s[11],
        ];
        for c in 0..4 {
            let o = c * 4;
            let (a0, a1, a2, a3) = (s[o], s[o + 1], s[o + 2], s[o + 3]);
            let t = a0 ^ a1 ^ a2 ^ a3;
            s[o] = a0 ^ t ^ gf256_xtime(a0 ^ a1);
            s[o + 1] = a1 ^ t ^ gf256_xtime(a1 ^ a2);
            s[o + 2] = a2 ^ t ^ gf256_xtime(a2 ^ a3);
            s[o + 3] = a3 ^ t ^ gf256_xtime(a3 ^ a0);
        }
        for (dst, &k) in s.iter_mut().zip(round_key.iter()) {
            *dst ^= k;
        }
    }

    for byte in &mut s {
        *byte = AES_SBOX[*byte as usize];
    }
    s = [
        s[0], s[5], s[10], s[15], s[4], s[9], s[14], s[3], s[8], s[13], s[2], s[7], s[12], s[1],
        s[6], s[11],
    ];
    for (dst, &k) in s.iter_mut().zip(rk[14].iter()) {
        *dst ^= k;
    }
    s
}

fn gf128_mul(x: u128, y: u128) -> u128 {
    let mut z = 0u128;
    let mut v = y;
    for i in 0..128 {
        let xi = (x >> (127 - i)) & 1;
        let mask = 0u128.wrapping_sub(xi);
        z ^= v & mask;
        let lsb = v & 1;
        v = (v >> 1) ^ (0xe100_0000_0000_0000_0000_0000_0000_0000u128 & 0u128.wrapping_sub(lsb));
    }
    z
}

fn ghash_update_padded(mut acc: u128, h: u128, data: &[u8]) -> u128 {
    let mut chunks = data.chunks_exact(16);
    for chunk in &mut chunks {
        let mut blk = [0u8; 16];
        blk.copy_from_slice(chunk);
        acc = gf128_mul(acc ^ u128::from_be_bytes(blk), h);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut blk = [0u8; 16];
        blk[..rem.len()].copy_from_slice(rem);
        acc = gf128_mul(acc ^ u128::from_be_bytes(blk), h);
    }
    acc
}

fn ghash(h: u128, aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let mut y = 0u128;
    y = ghash_update_padded(y, h, aad);
    y = ghash_update_padded(y, h, ciphertext);
    let mut len_blk = [0u8; 16];
    len_blk[..8].copy_from_slice(&((aad.len() as u64) * 8).to_be_bytes());
    len_blk[8..].copy_from_slice(&((ciphertext.len() as u64) * 8).to_be_bytes());
    y = gf128_mul(y ^ u128::from_be_bytes(len_blk), h);
    y.to_be_bytes()
}

fn gcm_inc32(counter: &mut [u8; 16]) {
    let c = u32::from_be_bytes([counter[12], counter[13], counter[14], counter[15]]);
    counter[12..16].copy_from_slice(&c.wrapping_add(1).to_be_bytes());
}

fn gcm_j0(h: u128, iv: &[u8]) -> [u8; 16] {
    if iv.len() == 12 {
        let mut j0 = [0u8; 16];
        j0[..12].copy_from_slice(iv);
        j0[15] = 1;
        j0
    } else {
        ghash(h, &[], iv)
    }
}

fn gcm_gctr(rk: &[[u8; 16]; 15], initial_counter: [u8; 16], input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut cb = initial_counter;
    for chunk in input.chunks(16) {
        let ks = aes256_encrypt_block(rk, &cb);
        for (&b, &k) in chunk.iter().zip(ks.iter()) {
            out.push(b ^ k);
        }
        gcm_inc32(&mut cb);
    }
    out
}

fn aes256_gcm_encrypt(key: &[u8; 32], iv: &[u8], plaintext: &[u8]) -> (Vec<u8>, [u8; 16]) {
    let rk = aes256_expand_key(key);
    let h = u128::from_be_bytes(aes256_encrypt_block(&rk, &[0u8; 16]));
    let j0 = gcm_j0(h, iv);
    let mut icb = j0;
    gcm_inc32(&mut icb);
    let ciphertext = gcm_gctr(&rk, icb, plaintext);
    let s = ghash(h, &[], &ciphertext);
    let ej0 = aes256_encrypt_block(&rk, &j0);
    let mut tag = [0u8; 16];
    for i in 0..16 {
        tag[i] = ej0[i] ^ s[i];
    }
    (ciphertext, tag)
}

fn aes256_gcm_decrypt(
    key: &[u8; 32],
    iv: &[u8],
    ciphertext: &[u8],
    tag: &[u8; 16],
) -> Result<Vec<u8>, GateConfigError> {
    let rk = aes256_expand_key(key);
    let h = u128::from_be_bytes(aes256_encrypt_block(&rk, &[0u8; 16]));
    let j0 = gcm_j0(h, iv);
    let s = ghash(h, &[], ciphertext);
    let ej0 = aes256_encrypt_block(&rk, &j0);
    let mut expected_tag = [0u8; 16];
    for i in 0..16 {
        expected_tag[i] = ej0[i] ^ s[i];
    }
    if !bool::from(expected_tag.ct_eq(tag)) {
        return Err(GateConfigError::DecryptAuthFailed);
    }
    let mut icb = j0;
    gcm_inc32(&mut icb);
    Ok(gcm_gctr(&rk, icb, ciphertext))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rustls::ServerConfig;
    use rustls_pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use std::sync::atomic::AtomicUsize;
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    // RFC 6979 Appendix A.2.5 public standard ECDSA P-256 test vector (NOT a real secret; zero PEM).
    const RFC6979_P256_D_HEX: &str =
        "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721";
    const RFC6979_P256_QX_HEX: &str =
        "60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6";
    const RFC6979_P256_QY_HEX: &str =
        "7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299";

    fn der_len(len: usize) -> Vec<u8> {
        if len < 0x80 {
            vec![len as u8]
        } else if len <= 0xff {
            vec![0x81, len as u8]
        } else {
            vec![0x82, (len >> 8) as u8, (len & 0xff) as u8]
        }
    }

    fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        out.extend_from_slice(&der_len(body.len()));
        out.extend_from_slice(body);
        out
    }

    /// Synthesize a self-signed ECDSA P-256 X.509v3 certificate (`CN=kin-slot-gate`, no CA,
    /// no IP SAN, matching `worker/internal/slotgate/cert.go`) + PKCS#8 DER key in memory.
    pub(crate) fn make_mock_gate_tls_identity(
        serial_num: u64,
    ) -> (CertificateDer<'static>, PrivateKeyDer<'static>, String) {
        let d = hex::decode(RFC6979_P256_D_HEX).unwrap();
        let qx = hex::decode(RFC6979_P256_QX_HEX).unwrap();
        let qy = hex::decode(RFC6979_P256_QY_HEX).unwrap();

        let mut uncompressed_pub = Vec::with_capacity(65);
        uncompressed_pub.push(0x04);
        uncompressed_pub.extend_from_slice(&qx);
        uncompressed_pub.extend_from_slice(&qy);

        // OID 1.2.840.10045.2.1 (id-ecPublicKey) + OID 1.2.840.10045.3.1.7 (secp256r1)
        let ec_alg_id = der_tlv(
            0x30,
            &[
                0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48,
                0xce, 0x3d, 0x03, 0x01, 0x07,
            ],
        );

        // RFC 5915 ECPrivateKey: SEQUENCE { version INTEGER(1), privateKey OCTET STRING(d), [1] BIT STRING(pub) }
        let mut pub_bit_string_body = Vec::with_capacity(66);
        pub_bit_string_body.push(0x00);
        pub_bit_string_body.extend_from_slice(&uncompressed_pub);
        let pub_bit_string = der_tlv(0x03, &pub_bit_string_body);
        let mut ec_priv_body = Vec::new();
        ec_priv_body.extend_from_slice(&[0x02, 0x01, 0x01]);
        ec_priv_body.extend_from_slice(&der_tlv(0x04, &d));
        ec_priv_body.extend_from_slice(&der_tlv(0xa1, &pub_bit_string));
        let ec_priv_der = der_tlv(0x30, &ec_priv_body);

        // RFC 5958 PrivateKeyInfo (PKCS#8 v1)
        let mut pkcs8_body = Vec::new();
        pkcs8_body.extend_from_slice(&[0x02, 0x01, 0x00]);
        pkcs8_body.extend_from_slice(&ec_alg_id);
        pkcs8_body.extend_from_slice(&der_tlv(0x04, &ec_priv_der));
        let pkcs8_der = der_tlv(0x30, &pkcs8_body);

        let provider = ring_crypto_provider();
        let priv_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8_der));
        let signing_key = provider
            .key_provider
            .load_private_key(priv_key.clone_key())
            .expect("load P-256 PKCS#8 key");
        let signer = signing_key
            .choose_scheme(&[SignatureScheme::ECDSA_NISTP256_SHA256])
            .expect("choose ECDSA_NISTP256_SHA256");

        // OID 1.2.840.10045.4.3.2 (ecdsa-with-SHA256)
        let sig_alg = der_tlv(
            0x30,
            &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02],
        );

        // Name: RDNSequence { SET { SEQUENCE { OID(commonName 2.5.4.3), UTF8String("kin-slot-gate") } } }
        let mut atv_body = vec![0x06, 0x03, 0x55, 0x04, 0x03];
        atv_body.extend_from_slice(&der_tlv(0x0c, b"kin-slot-gate"));
        let rdn = der_tlv(0x31, &der_tlv(0x30, &atv_body));
        let name = der_tlv(0x30, &rdn);

        // Validity: GeneralizedTime 20240101000000Z .. 20460101000000Z
        let mut validity_body = Vec::new();
        validity_body.extend_from_slice(&der_tlv(0x18, b"20240101000000Z"));
        validity_body.extend_from_slice(&der_tlv(0x18, b"20460101000000Z"));
        let validity = der_tlv(0x30, &validity_body);

        // SubjectPublicKeyInfo
        let mut spki_body = Vec::new();
        spki_body.extend_from_slice(&ec_alg_id);
        spki_body.extend_from_slice(&pub_bit_string);
        let spki = der_tlv(0x30, &spki_body);

        // Extensions: KeyUsage (digitalSignature) + ExtKeyUsage (serverAuth 1.3.6.1.5.5.7.3.1)
        // KeyUsage OID 2.5.29.15, critical=TRUE, OCTET STRING(BIT STRING unused=7, 0x80)
        let ku_ext = der_tlv(
            0x30,
            &[
                0x06, 0x03, 0x55, 0x1d, 0x0f, 0x01, 0x01, 0xff, 0x04, 0x04, 0x03, 0x02, 0x07, 0x80,
            ],
        );
        // ExtKeyUsage OID 2.5.29.37, OCTET STRING(SEQUENCE { OID 1.3.6.1.5.5.7.3.1 })
        let eku_ext = der_tlv(
            0x30,
            &[
                0x06, 0x03, 0x55, 0x1d, 0x25, 0x04, 0x0c, 0x30, 0x0a, 0x06, 0x08, 0x2b, 0x06, 0x01,
                0x05, 0x05, 0x07, 0x03, 0x01,
            ],
        );
        let mut exts_seq_body = Vec::new();
        exts_seq_body.extend_from_slice(&ku_ext);
        exts_seq_body.extend_from_slice(&eku_ext);
        let exts = der_tlv(0xa3, &der_tlv(0x30, &exts_seq_body));

        // Serial INTEGER (positive)
        let mut serial_bytes = serial_num.max(1).to_be_bytes().to_vec();
        while serial_bytes.len() > 1 && serial_bytes[0] == 0 {
            serial_bytes.remove(0);
        }
        if serial_bytes[0] & 0x80 != 0 {
            serial_bytes.insert(0, 0x00);
        }

        let mut tbs_body = Vec::new();
        tbs_body.extend_from_slice(&der_tlv(0xa0, &[0x02, 0x01, 0x02])); // v3
        tbs_body.extend_from_slice(&der_tlv(0x02, &serial_bytes));
        tbs_body.extend_from_slice(&sig_alg);
        tbs_body.extend_from_slice(&name);
        tbs_body.extend_from_slice(&validity);
        tbs_body.extend_from_slice(&name);
        tbs_body.extend_from_slice(&spki);
        tbs_body.extend_from_slice(&exts);
        let tbs_der = der_tlv(0x30, &tbs_body);

        let signature = signer.sign(&tbs_der).expect("sign TBSCertificate");
        let mut sig_bit_body = Vec::with_capacity(signature.len() + 1);
        sig_bit_body.push(0x00);
        sig_bit_body.extend_from_slice(&signature);

        let mut cert_body = Vec::new();
        cert_body.extend_from_slice(&tbs_der);
        cert_body.extend_from_slice(&sig_alg);
        cert_body.extend_from_slice(&der_tlv(0x03, &sig_bit_body));
        let cert_der_vec = der_tlv(0x30, &cert_body);
        let pin = cert_der_sha256_hex(&cert_der_vec);

        (CertificateDer::from(cert_der_vec), priv_key, pin)
    }

    pub(crate) fn build_mock_gate_acceptor(
        cert: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
    ) -> TlsAcceptor {
        let provider = ring_crypto_provider();
        let srv_cfg = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap();
        TlsAcceptor::from(Arc::new(srv_cfg))
    }

    #[test]
    fn enc_v1_aes256_gcm_matches_node_secure_mjs_vector_and_roundtrips() {
        // Exact vector generated by Node `src/lib/db/secure.mjs`:
        // encryptString("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef", "unit-test-db-secret-2026")
        let node_cipher = "enc:v1:APV+LSLYRUFGgrPJ:dRIH7FGXjl8sG2DmBUCMlQ==:Zng+6M0k1CoHchNa8HMW1ppdsvSia8jnzT82/ohu2NfsfBEnEjC9FN4uTSbE/H7oOOc8OQaxU1kaXl6WbKuoug==";
        let expected_plain = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        let decrypted = decrypt_gate_token(node_cipher, Some("unit-test-db-secret-2026")).unwrap();
        assert_eq!(decrypted, expected_plain);

        // Wrong secret must fail closed with tag mismatch.
        assert_eq!(
            decrypt_gate_token(node_cipher, Some("wrong-secret")),
            Err(GateConfigError::DecryptAuthFailed)
        );

        // Round-trip encrypt -> decrypt + plaintext passthrough.
        let iv = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc,
        ];
        let re_enc = encrypt_gate_token(expected_plain, "another-secret", &iv);
        assert!(re_enc.starts_with("enc:v1:"));
        assert_eq!(
            decrypt_gate_token(&re_enc, Some("another-secret")).unwrap(),
            expected_plain
        );
        assert_eq!(
            decrypt_gate_token(expected_plain, None).unwrap(),
            expected_plain
        );
    }

    #[tokio::test]
    async fn cert_pin_mismatch_aborts_before_sending_any_token_bytes_and_triggers_backoff() {
        let (srv_cert, srv_key, _srv_pin) = make_mock_gate_tls_identity(1001);
        let (_other_cert, _other_key, wrong_pin) = make_mock_gate_tls_identity(2002);
        assert_ne!(_srv_pin, wrong_pin);

        let acceptor = build_mock_gate_acceptor(srv_cert, srv_key);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bytes_read_by_server = Arc::new(AtomicUsize::new(0));
        let srv_bytes = Arc::clone(&bytes_read_by_server);

        let srv = tokio::spawn(async move {
            if let Ok((tcp, _)) = listener.accept().await {
                if let Ok(mut tls) = acceptor.accept(tcp).await {
                    let mut buf = [0u8; 256];
                    if let Ok(n) = tls.read(&mut buf).await {
                        srv_bytes.fetch_add(n, Ordering::SeqCst);
                    }
                }
            }
        });

        let dialer = ClusterDirectDialer::new();
        let cfg = ClusterDirectLinkConfig {
            node_id: CompactString::const_new("node-pin-mismatch"),
            address: addr.ip().to_string(),
            port: addr.port(),
            token: "a".repeat(64),
            cert_sha256: wrong_pin,
        };

        let err = dialer
            .ping_gate(&cfg, Duration::from_secs(3))
            .await
            .expect_err("wrong pin must reject with CertMismatch");
        assert_eq!(err, GateDialError::CertMismatch);
        assert!(dialer.is_in_backoff("node-pin-mismatch", current_unix_ms()));

        let _ = tokio::time::timeout(Duration::from_millis(200), srv).await;
        // Zero preface/token bytes ever reached the server!
        assert_eq!(bytes_read_by_server.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn dial_gate_preserves_trailing_bytes_and_distinguishes_no_socket_from_backoff_errors() {
        let (cert, key, pin) = make_mock_gate_tls_identity(3003);
        let acceptor = build_mock_gate_acceptor(cert, key);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let expected_token = "t".repeat(64);
        let srv_token = expected_token.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acc = acceptor.clone();
                let expected_tok = srv_token.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acc.accept(tcp).await else {
                        return;
                    };
                    let mut line = Vec::new();
                    let mut b = [0u8; 1];
                    while tls.read(&mut b).await.unwrap_or(0) == 1 {
                        line.push(b[0]);
                        if b[0] == b'\n' {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&line);
                    let parts: Vec<&str> = text.split_whitespace().collect();
                    if parts.len() != 4 || parts[0] != "KSG1" {
                        let _ = tls.write_all(b"ERR bad_request\n").await;
                        return;
                    }
                    if parts[1] != expected_tok {
                        let _ = tls.write_all(b"ERR auth\n").await;
                        return;
                    }
                    match (parts[2], parts[3]) {
                        ("-", "ping") => {
                            let _ = tls.write_all(b"OK\n").await;
                        }
                        ("vm-missing", "kernel") => {
                            let _ = tls.write_all(b"ERR no_socket\n").await;
                        }
                        ("vm-ready", "kernel") => {
                            // Coalesce `OK\n` and early spliced payload in a single TLS record!
                            let _ = tls.write_all(b"OK\nearly-spliced-greeting:").await;
                            let _ = tls.flush().await;
                            let mut req_buf = [0u8; 64];
                            let n = tls.read(&mut req_buf).await.unwrap_or(0);
                            let _ = tls.write_all(&req_buf[..n]).await;
                            let _ = tls.shutdown().await;
                        }
                        _ => {
                            let _ = tls.write_all(b"ERR bad_request\n").await;
                        }
                    }
                });
            }
        });

        let dialer = ClusterDirectDialer::new();
        let good_cfg = ClusterDirectLinkConfig {
            node_id: CompactString::const_new("node-alpha"),
            address: addr.ip().to_string(),
            port: addr.port(),
            token: expected_token,
            cert_sha256: pin.clone(),
        };

        // 1. `ERR no_socket` maps to `GateDialError::NoSocket` and MUST NOT trigger 30s node backoff.
        dialer.upsert_link(good_cfg.clone());
        dialer.register_vm_node("vm-missing", "node-alpha");
        let vm_missing = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-missing"),
            ..Default::default()
        };
        let outcome = dialer
            .try_dial_vm_slot(
                Path::new("/nonexistent"),
                &vm_missing,
                GateSocketKind::Kernel,
                Duration::from_secs(3),
            )
            .await;
        match outcome {
            DirectSlotDialOutcome::FallbackLocalUds { reason, .. } => {
                assert_eq!(reason, Some(GateDialError::NoSocket));
            }
            _ => panic!("expected FallbackLocalUds(NoSocket)"),
        }
        assert!(!dialer.is_in_backoff("node-alpha", current_unix_ms()));

        // 2. Coalesced `OK\n` + trailing bytes preserves every byte and splices bidirectionally.
        let mut gate_stream = dialer
            .dial_gate(
                &good_cfg,
                "vm-ready",
                GateSocketKind::Kernel,
                Duration::from_secs(3),
            )
            .await
            .expect("dial vm-ready should succeed");
        assert_eq!(gate_stream.pending_bytes(), b"early-spliced-greeting:");
        gate_stream.write_all(b"ping-payload").await.unwrap();
        gate_stream.flush().await.unwrap();
        let mut full_reply = Vec::new();
        gate_stream.read_to_end(&mut full_reply).await.unwrap();
        assert_eq!(full_reply, b"early-spliced-greeting:ping-payload");

        // 3. `ERR auth` triggers 30s backoff, and subsequent `ping_gate` with valid token clears it.
        let bad_tok_cfg = ClusterDirectLinkConfig {
            token: "x".repeat(64),
            ..good_cfg.clone()
        };
        let auth_err = dialer
            .ping_gate(&bad_tok_cfg, Duration::from_secs(3))
            .await
            .expect_err("bad token must fail with AuthFailed");
        assert_eq!(auth_err, GateDialError::AuthFailed);
        assert!(dialer.is_in_backoff("node-alpha", current_unix_ms()));

        let rtt = dialer
            .ping_gate(&good_cfg, Duration::from_secs(3))
            .await
            .expect("valid ping_gate should lift backoff");
        assert!(rtt < Duration::from_secs(3));
        assert!(!dialer.is_in_backoff("node-alpha", current_unix_ms()));

        srv.abort();
    }

    struct StaticLinkResolver(Option<ClusterDirectLinkConfig>);

    #[async_trait]
    impl DirectLinkResolver for StaticLinkResolver {
        async fn resolve_direct_link(&self, _node_id: &str) -> Option<ClusterDirectLinkConfig> {
            self.0.clone()
        }
    }

    #[tokio::test]
    async fn replace_links_prunes_stale_backoff_and_resolver_clears_backoff_on_fresh_upsert() {
        let cfg_a = ClusterDirectLinkConfig {
            node_id: CompactString::const_new("node-a"),
            address: "10.0.0.1".to_owned(),
            port: 9443,
            token: "a".repeat(64),
            cert_sha256: "b".repeat(64),
        };
        let cfg_b = ClusterDirectLinkConfig {
            node_id: CompactString::const_new("node-b"),
            address: "10.0.0.2".to_owned(),
            port: 9443,
            token: "c".repeat(64),
            cert_sha256: "d".repeat(64),
        };

        let dialer = ClusterDirectDialer::new();
        dialer.replace_links(vec![cfg_a.clone(), cfg_b]);
        dialer.record_failure("node-a", &GateDialError::Timeout, 1_000);
        dialer.record_failure("node-b", &GateDialError::AuthFailed, 1_000);
        assert!(dialer.is_in_backoff("node-a", 2_000));
        assert!(dialer.is_in_backoff("node-b", 2_000));

        // Removing `node-b` via `replace_links` must evict its stale backoff entry as well.
        dialer.replace_links(vec![cfg_a.clone()]);
        assert!(!dialer.backoff_until_ms.contains_key("node-b"));
        assert!(dialer.is_in_backoff("node-a", 2_000));

        // Expired backoff entry is evicted on check.
        assert!(!dialer.is_in_backoff("node-a", 1_000 + DIRECT_LINK_BACKOFF_MS + 1));
        assert!(!dialer.backoff_until_ms.contains_key("node-a"));

        // On-demand `DirectLinkResolver` routes through `upsert_link` and clears stale backoff.
        let resolver_dialer =
            ClusterDirectDialer::new().with_resolver(Arc::new(StaticLinkResolver(Some(cfg_a))));
        resolver_dialer.record_failure("node-a", &GateDialError::Timeout, 5_000);
        assert!(resolver_dialer.is_in_backoff("node-a", 5_500));
        let resolved = resolver_dialer.resolve_link_config("node-a").await;
        assert!(resolved.is_some());
        assert!(!resolver_dialer.is_in_backoff("node-a", 5_500));
    }

    #[tokio::test]
    async fn bad_request_skips_backoff_traversal_vm_id_is_rejected_and_crlf_replies_parse() {
        assert!(!GateDialError::BadRequest.triggers_backoff());
        assert!(!GateDialError::NoSocket.triggers_backoff());
        assert!(GateDialError::AuthFailed.triggers_backoff());

        let dialer = ClusterDirectDialer::new();
        dialer.record_failure("node-a", &GateDialError::BadRequest, 1_000);
        assert!(
            !dialer.is_in_backoff("node-a", 1_500),
            "per-request BadRequest must not poison node direct-link backoff"
        );

        // Path traversal vm_id (`../secret`) must never escape `<project_root>/vms/` or populate `vm_file_cache`.
        let unique = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("kcd-r18-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(root.join("vms")).unwrap();
        std::fs::write(root.join("secret.json"), br#"{"node_id":"escaped-node"}"#).unwrap();
        let traversal_vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("../secret"),
            ..Default::default()
        };
        assert_eq!(dialer.resolve_vm_node_id(&root, &traversal_vm), None);
        assert!(dialer.vm_file_cache.is_empty());
        let _ = std::fs::remove_dir_all(&root);

        // CRLF gate replies (`OK\r\n` and `ERR no_socket\r\n`) must parse identically to LF replies.
        let (cert, key, pin) = make_mock_gate_tls_identity(4004);
        let acceptor = build_mock_gate_acceptor(cert, key);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tok = "r".repeat(64);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acc = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acc.accept(tcp).await else {
                        return;
                    };
                    let mut line = Vec::new();
                    let mut b = [0u8; 1];
                    while tls.read(&mut b).await.unwrap_or(0) == 1 {
                        line.push(b[0]);
                        if b[0] == b'\n' {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&line);
                    if text.contains(" vm-crlf-ok ") {
                        let _ = tls.write_all(b"OK\r\ncrlf-payload").await;
                        let _ = tls.shutdown().await;
                    } else {
                        let _ = tls.write_all(b"ERR no_socket\r\n").await;
                    }
                });
            }
        });

        let cfg = ClusterDirectLinkConfig {
            node_id: CompactString::const_new("node-crlf"),
            address: addr.ip().to_string(),
            port: addr.port(),
            token: tok,
            cert_sha256: pin,
        };
        let mut ok_stream = dialer
            .dial_gate(
                &cfg,
                "vm-crlf-ok",
                GateSocketKind::Kernel,
                Duration::from_secs(3),
            )
            .await
            .expect("CRLF OK reply should succeed");
        let mut body = Vec::new();
        ok_stream.read_to_end(&mut body).await.unwrap();
        assert_eq!(body, b"crlf-payload");

        let Err(err) = dialer
            .dial_gate(
                &cfg,
                "vm-crlf-missing",
                GateSocketKind::Kernel,
                Duration::from_secs(3),
            )
            .await
        else {
            panic!("CRLF ERR no_socket should fail with NoSocket");
        };
        assert_eq!(err, GateDialError::NoSocket);
        srv.abort();
    }
}
