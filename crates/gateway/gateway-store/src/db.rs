use crate::config::{
    DEFAULT_PG_CONNECT_TIMEOUT_MS, DEFAULT_PG_POOL_MAX, DbBackend, MAX_PG_POOL_MAX,
    MIN_PG_POOL_MAX, StoreConfig,
};
use crate::error::StoreError;
pub use deadpool_postgres::Pool as PgPool;
use deadpool_postgres::{Manager, ManagerConfig, RecyclingMethod, Runtime, Timeouts};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    CryptoProvider, WebPkiSupportedAlgorithms, ring as rustls_ring, verify_tls12_signature,
    verify_tls13_signature,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{
    ClientConfig, DigitallySignedStruct, Error as RustlsError, RootCertStore, SignatureScheme,
};
use sha2::{Digest, Sha256};
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};
use tokio_rustls::TlsConnector;

const DEFAULT_PG_WAIT_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_PG_RECYCLE_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_PG_KEEPALIVE_IDLE_SECS: u64 = 30;
/// Linux closes a TCP connection whose data, or whose keepalive probe, stays
/// unacknowledged for this long. The kernel of the server acknowledges, so a
/// slow query does not count. Without it unanswered data is resent for about
/// 15 minutes. It has to leave room for several probes after the idle time:
/// once it has passed, a single lost probe closes a healthy idle connection.
const PG_TCP_USER_TIMEOUT: Duration = Duration::from_secs(45);
const PG_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const DEFAULT_PG_APPLICATION_NAME: &str = "vm2api-gateway";
/// Longest wait for a query behind a lock which other requests need, equal to
/// the settlement's `statement_timeout`. A dead connection never answers, so PG
/// cannot end the wait. The pool wait has its own limit and does not count: a
/// busy pool is no failed query. Close the connection afterwards, since the
/// pool would hand it to the next caller.
pub(crate) const LOCKED_QUERY_TIMEOUT: Duration = Duration::from_secs(3);
/// The same limit inside PG, which would otherwise keep a query nobody waits
/// for. A little shorter: when PG answers in time, the connection stays usable.
pub(crate) const LIMIT_STATEMENT_SQL: &str = "SET LOCAL statement_timeout='2500ms'";

/// Longest try to end a statement in PG. Nobody waits for it.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(1);

/// Closes a connection which may still run a statement nobody waits for, and
/// asks PG in the background to end it. PG would not notice the closed
/// connection while the statement waits for a lock.
pub(crate) fn abandon(client: deadpool_postgres::Client) {
    let running = client.cancel_token();
    // Closed first: the request can then only hit what this client left.
    drop(deadpool_postgres::Object::take(client));
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    rt.spawn(async move {
        let Some(tls) = cancel_tls() else { return };
        let sent = tokio::time::timeout(CANCEL_TIMEOUT, running.cancel_query(tls)).await;
        if !matches!(sent, Ok(Ok(()))) {
            tracing::warn!("could not ask PostgreSQL to end an abandoned statement");
        }
    });
}

/// The driver only uses it where the closed connection was allowed to. It does
/// not check the certificate: such a request carries no data and gets no answer.
fn cancel_tls() -> Option<PgMakeTlsConnect> {
    static TLS: std::sync::OnceLock<Option<PgMakeTlsConnect>> = std::sync::OnceLock::new();
    TLS.get_or_init(|| {
        let ssl_mode = PgSslMode::Require;
        let config = build_rustls_client_config(ssl_mode, None).ok()?;
        Some(PgMakeTlsConnect { ssl_mode, config })
    })
    .clone()
}

/// A client in the middle of its work. Without [`InUse::release`], after a
/// timeout, a cancelled caller or a panic, it does not go back to the pool.
pub(crate) struct InUse(Option<deadpool_postgres::Client>);

impl InUse {
    pub(crate) fn new(client: deadpool_postgres::Client) -> Self {
        Self(Some(client))
    }

    /// The work has ended, with whatever result.
    pub(crate) fn release(mut self) -> deadpool_postgres::Client {
        self.0.take().expect("only release and drop take it")
    }
}

impl std::ops::Deref for InUse {
    type Target = deadpool_postgres::Client;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("only release and drop take it")
    }
}

impl std::ops::DerefMut for InUse {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("only release and drop take it")
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        if let Some(client) = self.0.take() {
            abandon(client);
        }
    }
}

/// Production PostgreSQL 18 pool and TCP keepalive tuning options.
#[derive(Clone, Debug)]
pub struct PgPoolOptions {
    pub max_size: usize,
    pub connect_timeout: Duration,
    pub wait_timeout: Duration,
    pub create_timeout: Duration,
    pub recycle_timeout: Duration,
    pub keepalives: bool,
    pub keepalives_idle: Duration,
    pub application_name: String,
}

impl Default for PgPoolOptions {
    fn default() -> Self {
        Self {
            max_size: DEFAULT_PG_POOL_MAX,
            connect_timeout: Duration::from_millis(DEFAULT_PG_CONNECT_TIMEOUT_MS),
            wait_timeout: Duration::from_millis(DEFAULT_PG_WAIT_TIMEOUT_MS),
            create_timeout: Duration::from_millis(DEFAULT_PG_CONNECT_TIMEOUT_MS),
            recycle_timeout: Duration::from_millis(DEFAULT_PG_RECYCLE_TIMEOUT_MS),
            keepalives: true,
            keepalives_idle: Duration::from_secs(DEFAULT_PG_KEEPALIVE_IDLE_SECS),
            application_name: DEFAULT_PG_APPLICATION_NAME.to_string(),
        }
    }
}

impl PgPoolOptions {
    pub fn from_store_config(config: &StoreConfig) -> Self {
        let connect_timeout =
            Duration::from_millis(config.pg_connect_timeout_ms.clamp(1_000, 120_000));
        Self {
            max_size: config.pg_pool_max.clamp(MIN_PG_POOL_MAX, MAX_PG_POOL_MAX),
            connect_timeout,
            create_timeout: connect_timeout,
            ..Self::default()
        }
    }
}

/// Supported PostgreSQL SSL/TLS modes (matching libpq and `src/lib/db/pg/config.mjs`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PgSslMode {
    Disable,
    #[default]
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl PgSslMode {
    fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "disable" | "false" | "0" => Ok(Self::Disable),
            "allow" | "prefer" => Ok(Self::Prefer),
            "require" | "true" | "1" => Ok(Self::Require),
            "verify-ca" => Ok(Self::VerifyCa),
            "verify-full" => Ok(Self::VerifyFull),
            other => Err(StoreError::Config(format!(
                "unsupported postgres sslmode '{other}' (expected disable|prefer|require|verify-ca|verify-full)"
            ))),
        }
    }

    fn as_tokio_ssl_mode(self) -> tokio_postgres::config::SslMode {
        match self {
            Self::Disable => tokio_postgres::config::SslMode::Disable,
            Self::Prefer => tokio_postgres::config::SslMode::Prefer,
            Self::Require | Self::VerifyCa | Self::VerifyFull => {
                tokio_postgres::config::SslMode::Require
            }
        }
    }
}

/// Parsed PostgreSQL connection configuration alongside extracted TLS policy (`sslmode` / `sslrootcert`),
/// since `tokio_postgres::Config::from_str` rejects `verify-ca`/`verify-full` and `sslrootcert`.
#[derive(Clone, Debug)]
pub struct ParsedPgConnection {
    pub pg_config: tokio_postgres::Config,
    pub ssl_mode: PgSslMode,
    pub ssl_root_cert: Option<String>,
}

fn non_empty_env_var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parse a PostgreSQL URL (or libpq key=value DSN) into a `tokio_postgres::Config` hardened
/// with connect timeout, TCP keepalive, `application_name`, plus extracted `PgSslMode` and `sslrootcert`.
pub fn parse_pg_connection(
    database_url: &str,
    opts: &PgPoolOptions,
) -> Result<ParsedPgConnection, StoreError> {
    let raw = database_url.trim();
    let mut raw_sslmode: Option<String> = None;
    let mut ssl_root_cert: Option<String> = None;
    let sanitized_url: String;

    if raw.contains("://") {
        let mut parsed = url::Url::parse(raw)
            .map_err(|e| StoreError::Config(format!("invalid postgres database_url: {e}")))?;
        let mut preserved: Vec<(String, String)> = Vec::new();
        for (k, v) in parsed.query_pairs() {
            if k.eq_ignore_ascii_case("sslmode") {
                let mode = PgSslMode::parse(&v)?;
                raw_sslmode = Some(v.into_owned());
                let rewritten = match mode {
                    PgSslMode::Disable => "disable",
                    PgSslMode::Prefer => "prefer",
                    PgSslMode::Require | PgSslMode::VerifyCa | PgSslMode::VerifyFull => "require",
                };
                preserved.push(("sslmode".to_string(), rewritten.to_string()));
            } else if k.eq_ignore_ascii_case("sslrootcert") {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    ssl_root_cert = Some(trimmed.to_string());
                }
            } else {
                preserved.push((k.into_owned(), v.into_owned()));
            }
        }
        if preserved.is_empty() {
            parsed.set_query(None);
        } else {
            let mut pairs = parsed.query_pairs_mut();
            pairs.clear();
            for (k, v) in preserved {
                pairs.append_pair(&k, &v);
            }
        }
        sanitized_url = parsed.to_string();
    } else {
        sanitized_url = raw.to_string();
    }

    let mut pg_cfg: tokio_postgres::Config = sanitized_url
        .parse()
        .map_err(|e| StoreError::Config(format!("invalid postgres database_url: {e}")))?;

    let ssl_mode = if let Some(ref mode_str) = raw_sslmode {
        PgSslMode::parse(mode_str)?
    } else if let Some(env_mode) =
        non_empty_env_var("DATABASE_SSLMODE").or_else(|| non_empty_env_var("PGSSLMODE"))
    {
        let parsed_mode = PgSslMode::parse(&env_mode)?;
        pg_cfg.ssl_mode(parsed_mode.as_tokio_ssl_mode());
        parsed_mode
    } else {
        match pg_cfg.get_ssl_mode() {
            tokio_postgres::config::SslMode::Disable => PgSslMode::Disable,
            tokio_postgres::config::SslMode::Require => PgSslMode::Require,
            _ => PgSslMode::Prefer,
        }
    };

    if ssl_root_cert.is_none() {
        ssl_root_cert = non_empty_env_var("DATABASE_SSLROOTCERT")
            .or_else(|| non_empty_env_var("PGSSLROOTCERT"));
    }

    pg_cfg.connect_timeout(opts.connect_timeout);
    pg_cfg.keepalives(opts.keepalives);
    pg_cfg.keepalives_idle(opts.keepalives_idle);
    if pg_cfg.get_keepalives_interval().is_none() {
        pg_cfg.keepalives_interval(PG_KEEPALIVE_INTERVAL);
    }
    if pg_cfg.get_tcp_user_timeout().is_none() {
        pg_cfg.tcp_user_timeout(PG_TCP_USER_TIMEOUT);
    }
    if !opts.application_name.is_empty() {
        pg_cfg.application_name(&opts.application_name);
    }

    Ok(ParsedPgConnection {
        pg_config: pg_cfg,
        ssl_mode,
        ssl_root_cert,
    })
}

#[derive(Debug)]
struct RequireEncryptedVerifier {
    supported: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for RequireEncryptedVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

#[derive(Debug)]
struct VerifyCaVerifier {
    roots: RootCertStore,
    supported: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for VerifyCaVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let cert = ParsedCertificate::try_from(end_entity)?;
        rustls::client::verify_server_cert_signed_by_trust_anchor(
            &cert,
            &self.roots,
            intermediates,
            now,
            self.supported.all,
        )?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

fn load_pg_root_store(ssl_root_cert: Option<&str>) -> Result<RootCertStore, StoreError> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(cert_path) = ssl_root_cert.map(str::trim).filter(|s| !s.is_empty()) {
        let iter = CertificateDer::pem_file_iter(Path::new(cert_path)).map_err(|e| {
            StoreError::Config(format!("failed to open PG sslrootcert '{cert_path}': {e}"))
        })?;
        let mut loaded = 0usize;
        for cert_res in iter {
            let cert = cert_res.map_err(|e| {
                StoreError::Config(format!(
                    "failed to decode PEM certificate in '{cert_path}': {e}"
                ))
            })?;
            roots.add(cert).map_err(|e| {
                StoreError::Config(format!(
                    "failed to add CA certificate from '{cert_path}': {e}"
                ))
            })?;
            loaded += 1;
        }
        if loaded == 0 {
            return Err(StoreError::Config(format!(
                "PG sslrootcert '{cert_path}' contained no PEM certificates"
            )));
        }
    }
    Ok(roots)
}

#[allow(deprecated)]
fn build_rustls_client_config(
    ssl_mode: PgSslMode,
    ssl_root_cert: Option<&str>,
) -> Result<Option<Arc<ClientConfig>>, StoreError> {
    if ssl_mode == PgSslMode::Disable {
        return Ok(None);
    }

    let provider: Arc<CryptoProvider> = Arc::new(rustls_ring::default_provider());
    let builder = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| StoreError::Config(format!("failed to configure rustls versions: {e}")))?;

    let cfg = match ssl_mode {
        PgSslMode::Disable => return Ok(None),
        PgSslMode::Prefer | PgSslMode::Require => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(RequireEncryptedVerifier {
                supported: provider.signature_verification_algorithms,
            }))
            .with_no_client_auth(),
        PgSslMode::VerifyCa => {
            let roots = load_pg_root_store(ssl_root_cert)?;
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(VerifyCaVerifier {
                    roots,
                    supported: provider.signature_verification_algorithms,
                }))
                .with_no_client_auth()
        }
        PgSslMode::VerifyFull => {
            let roots = load_pg_root_store(ssl_root_cert)?;
            builder.with_root_certificates(roots).with_no_client_auth()
        }
    };
    Ok(Some(Arc::new(cfg)))
}

#[derive(Clone, Debug)]
pub struct PgMakeTlsConnect {
    ssl_mode: PgSslMode,
    config: Option<Arc<ClientConfig>>,
}

impl PgMakeTlsConnect {
    pub fn from_parsed(parsed: &ParsedPgConnection) -> Result<Self, StoreError> {
        let config = build_rustls_client_config(parsed.ssl_mode, parsed.ssl_root_cert.as_deref())?;
        Ok(Self {
            ssl_mode: parsed.ssl_mode,
            config,
        })
    }
}

#[derive(Debug)]
pub struct PgTlsConfigError(String);

impl fmt::Display for PgTlsConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PgTlsConfigError {}

pub enum PgTlsConnect {
    Disabled(String),
    Enabled {
        connector: TlsConnector,
        server_name: ServerName<'static>,
    },
}

pub struct PgTlsStream<S>(tokio_rustls::client::TlsStream<S>);

impl<S> AsyncRead for PgTlsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S> AsyncWrite for PgTlsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl<S> TlsStream for PgTlsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn channel_binding(&self) -> ChannelBinding {
        let (_, session) = self.0.get_ref();
        if let Some(certs) = session.peer_certificates() {
            if let Some(leaf) = certs.first() {
                let hash = Sha256::digest(leaf.as_ref());
                return ChannelBinding::tls_server_end_point(hash.to_vec());
            }
        }
        ChannelBinding::none()
    }
}

impl<S> MakeTlsConnect<S> for PgMakeTlsConnect
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = PgTlsStream<S>;
    type TlsConnect = PgTlsConnect;
    type Error = PgTlsConfigError;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Self::TlsConnect, Self::Error> {
        let Some(ref cfg) = self.config else {
            return Ok(PgTlsConnect::Disabled(format!(
                "TLS disabled for postgres sslmode {:?}",
                self.ssl_mode
            )));
        };
        let normalized = domain.trim().trim_start_matches('[').trim_end_matches(']');
        if normalized.is_empty() {
            return Ok(PgTlsConnect::Disabled(
                "no hostname provided for postgres TLS handshake".to_string(),
            ));
        }
        let server_name = ServerName::try_from(normalized.to_string()).map_err(|e| {
            PgTlsConfigError(format!("invalid postgres TLS server name '{domain}': {e}"))
        })?;
        Ok(PgTlsConnect::Enabled {
            connector: TlsConnector::from(Arc::clone(cfg)),
            server_name,
        })
    }
}

impl<S> TlsConnect<S> for PgTlsConnect
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = PgTlsStream<S>;
    type Error = std::io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Stream, Self::Error>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            match self {
                PgTlsConnect::Disabled(msg) => {
                    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, msg))
                }
                PgTlsConnect::Enabled {
                    connector,
                    server_name,
                } => {
                    let tls_stream = connector.connect(server_name, stream).await?;
                    Ok(PgTlsStream(tls_stream))
                }
            }
        })
    }
}

/// Connect a standalone `tokio_postgres::Client` honoring full `sslmode` & `sslrootcert` Rustls TLS.
pub async fn connect_pg_client(
    database_url: &str,
    opts: &PgPoolOptions,
) -> Result<
    (
        tokio_postgres::Client,
        tokio_postgres::Connection<tokio_postgres::Socket, PgTlsStream<tokio_postgres::Socket>>,
    ),
    StoreError,
> {
    let parsed = parse_pg_connection(database_url, opts)?;
    let tls = PgMakeTlsConnect::from_parsed(&parsed)?;
    parsed
        .pg_config
        .connect(tls)
        .await
        .map_err(|e| StoreError::Database(format!("postgres connect failed: {e}")))
}

/// Build a production-hardened `deadpool-postgres` connection pool with connect/wait/create/recycle
/// timeouts, TCP keepalives, `application_name`, Rustls TLS (`disable|prefer|require|verify-ca|verify-full`),
/// and `RecyclingMethod::Fast`.
pub fn build_pg_pool_with_options(
    database_url: &str,
    opts: &PgPoolOptions,
) -> Result<PgPool, StoreError> {
    let parsed = parse_pg_connection(database_url, opts)?;
    let tls = PgMakeTlsConnect::from_parsed(&parsed)?;
    let mgr_cfg = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };
    let mgr = Manager::from_config(parsed.pg_config, tls, mgr_cfg);
    PgPool::builder(mgr)
        .max_size(opts.max_size.clamp(2, MAX_PG_POOL_MAX))
        .timeouts(Timeouts {
            wait: Some(opts.wait_timeout),
            create: Some(opts.create_timeout),
            recycle: Some(opts.recycle_timeout),
        })
        .runtime(Runtime::Tokio1)
        .build()
        .map_err(|e| StoreError::Database(format!("failed to create postgres pool: {e}")))
}

/// Build a `deadpool-postgres` connection pool from a PostgreSQL connection URL.
pub fn build_pg_pool(database_url: &str, max_size: usize) -> Result<PgPool, StoreError> {
    let opts = PgPoolOptions {
        max_size: max_size.max(2),
        ..PgPoolOptions::default()
    };
    build_pg_pool_with_options(database_url, &opts)
}

/// Unified PostgreSQL 18 database handle shared by `AuthStore`, `LogSink`,
/// `RuntimeViewStore`, `RiskSnapshotStore`, `GatewayObservabilityStore`, and `SchedulerPersistenceStore`.
#[derive(Clone)]
pub enum StoreDatabase {
    Postgres(PgPool),
}

impl StoreDatabase {
    pub fn open(config: &StoreConfig) -> Result<Self, StoreError> {
        match config.db_driver {
            DbBackend::Postgres => {
                let url = config
                    .database_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                    .ok_or_else(|| {
                        StoreError::Config(
                            "StoreConfig.db_driver=postgres requires database_url".to_string(),
                        )
                    })?;
                let opts = PgPoolOptions::from_store_config(config);
                Ok(Self::Postgres(build_pg_pool_with_options(url, &opts)?))
            }
        }
    }

    pub fn backend(&self) -> DbBackend {
        match self {
            Self::Postgres(_) => DbBackend::Postgres,
        }
    }

    pub fn pool(&self) -> &PgPool {
        match self {
            Self::Postgres(pool) => pool,
        }
    }

    pub fn pg_pool_status(&self) -> Option<(usize, usize)> {
        let st = self.pool().status();
        Some((st.size, st.available))
    }
}

/// Database address for the tests that need PostgreSQL, shared by every crate's tests. Without it
/// they skip, except in CI, where a skipped test would be reported as passed.
pub fn test_pg_url() -> Option<String> {
    let url = std::env::var("VM2API_TEST_PG_URL")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    assert!(
        url.is_some() || std::env::var_os("CI").is_none(),
        "VM2API_TEST_PG_URL is required when CI is set"
    );
    url
}

#[cfg(test)]
pub(crate) mod test_pg {
    use super::*;

    pub(crate) use super::test_pg_url;

    /// The ignored cases which start processes only accept a local PG.
    pub(crate) fn is_loopback(url: &str) -> bool {
        url::Url::parse(url).is_ok_and(|u| u.host_str() == Some("127.0.0.1"))
    }

    pub(crate) fn with_search_path(base_url: &str, schema: &str) -> String {
        let sep = if base_url.contains('?') { '&' } else { '?' };
        format!("{base_url}{sep}options=-csearch_path%3D{schema}")
    }

    pub(crate) struct IsolatedPgSchema {
        base_url: String,
        schema: String,
        pub url: String,
        pub pool: PgPool,
    }

    impl IsolatedPgSchema {
        pub(crate) async fn open(tag: &str, max_conns: usize) -> Option<Self> {
            let base_url = test_pg_url()?;
            let clean_tag: String = tag
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(16)
                .collect();
            let suffix = uuid::Uuid::new_v4().simple().to_string();
            let schema = format!("t_{clean_tag}_{}", &suffix[..12]);
            let admin_pool = build_pg_pool(&base_url, 2).expect("build admin pg pool");
            let client = admin_pool.get().await.expect("connect admin pg");
            client
                .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
                .await
                .expect("create isolated test schema");
            drop(client);
            drop(admin_pool);

            let url = with_search_path(&base_url, &schema);
            let pool = build_pg_pool(&url, max_conns.max(2)).expect("build schema pg pool");
            Some(Self {
                base_url,
                schema,
                url,
                pool,
            })
        }

        pub(crate) fn db(&self) -> StoreDatabase {
            StoreDatabase::Postgres(self.pool.clone())
        }

        pub(crate) async fn cleanup(self) {
            self.pool.close();
            if let Ok(admin_pool) = build_pg_pool(&self.base_url, 2) {
                if let Ok(client) = admin_pool.get().await {
                    let _ = client
                        .batch_execute(&format!(
                            "DROP SCHEMA IF EXISTS \"{}\" CASCADE",
                            self.schema
                        ))
                        .await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::resolve_pg_database_url_from_lookup;
    use rustls::pki_types::PrivateKeyDer;
    use std::process::Command;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    struct TempTlsDir(std::path::PathBuf);

    impl TempTlsDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "vm2api-pg-tls-{tag}-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&dir).expect("create temp tls dir");
            Self(dir)
        }
    }

    impl Drop for TempTlsDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run_openssl(args: &[&str], dir: &Path) {
        let out = Command::new("openssl")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn openssl");
        assert!(
            out.status.success(),
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn generate_test_certs(
        dir: &Path,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        // Root CA
        run_openssl(
            &[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "ca.key",
                "-out",
                "ca.pem",
                "-days",
                "1",
                "-subj",
                "/CN=vm2api-test-ca",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-addext",
                "keyUsage=critical,keyCertSign,cRLSign",
            ],
            dir,
        );
        // Server cert valid for localhost & 127.0.0.1
        std::fs::write(
            dir.join("valid-ext.cnf"),
            "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n",
        )
        .unwrap();
        run_openssl(
            &[
                "req",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "valid.key",
                "-out",
                "valid.csr",
                "-subj",
                "/CN=localhost",
            ],
            dir,
        );
        run_openssl(
            &[
                "x509",
                "-req",
                "-in",
                "valid.csr",
                "-CA",
                "ca.pem",
                "-CAkey",
                "ca.key",
                "-CAcreateserial",
                "-out",
                "valid.crt",
                "-days",
                "1",
                "-extfile",
                "valid-ext.cnf",
            ],
            dir,
        );
        // Server cert signed by trusted CA, but with wrong SAN
        std::fs::write(
            dir.join("wrong-ext.cnf"),
            "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:wrong.example.com\n",
        )
        .unwrap();
        run_openssl(
            &[
                "req",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "wrong.key",
                "-out",
                "wrong.csr",
                "-subj",
                "/CN=wrong.example.com",
            ],
            dir,
        );
        run_openssl(
            &[
                "x509",
                "-req",
                "-in",
                "wrong.csr",
                "-CA",
                "ca.pem",
                "-CAkey",
                "ca.key",
                "-CAcreateserial",
                "-out",
                "wrong.crt",
                "-days",
                "1",
                "-extfile",
                "wrong-ext.cnf",
            ],
            dir,
        );
        // Untrusted self-signed cert for localhost/127.0.0.1
        run_openssl(
            &[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "untrusted.key",
                "-out",
                "untrusted.crt",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-addext",
                "subjectAltName=DNS:localhost,IP:127.0.0.1",
            ],
            dir,
        );
        (
            dir.join("ca.pem"),
            dir.join("valid.crt"),
            dir.join("wrong.crt"),
        )
    }

    #[allow(deprecated)]
    fn build_tls_acceptor(cert_path: &Path, key_path: &Path) -> TlsAcceptor {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let key = PrivateKeyDer::from_pem_file(key_path).unwrap();
        let cfg =
            rustls::ServerConfig::builder_with_provider(Arc::new(rustls_ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .unwrap();
        TlsAcceptor::from(Arc::new(cfg))
    }

    async fn spawn_pg_tls_probe_server(
        acceptor: Option<TlsAcceptor>,
    ) -> (u16, tokio::task::JoinHandle<bool>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return false;
            };
            let mut hdr = [0u8; 8];
            if socket.read_exact(&mut hdr).await.is_err() {
                return false;
            }
            // PG SSLRequest code: length 8, code 80877103 (0x04d2162f)
            let is_ssl_request = hdr == [0, 0, 0, 8, 4, 210, 22, 47];
            if !is_ssl_request {
                // Consume remaining StartupMessage body when disable skips SSLRequest
                let len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
                if (9..8192).contains(&len) {
                    let mut rest = vec![0u8; len - 8];
                    if socket.read_exact(&mut rest).await.is_err() {
                        return false;
                    }
                }
                // Respond AuthenticationOk + ReadyForQuery over plaintext so connect() succeeds without TLS
                let _ = socket
                    .write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 0, b'Z', 0, 0, 0, 5, b'I'])
                    .await;
                let _ = socket.flush().await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                return false;
            }
            let Some(acc) = acceptor else {
                let _ = socket.write_all(b"N").await;
                return false;
            };
            let _ = socket.write_all(b"S").await;
            let Ok(mut tls_stream) = acc.accept(socket).await else {
                return false;
            };
            // Read PG StartupMessage over TLS, then send minimal AuthenticationOk + ReadyForQuery!
            let mut len_buf = [0u8; 4];
            if tls_stream.read_exact(&mut len_buf).await.is_err() {
                return true;
            }
            let msg_len = u32::from_be_bytes(len_buf) as usize;
            if (4..8192).contains(&msg_len) {
                let mut rest = vec![0u8; msg_len - 4];
                if tls_stream.read_exact(&mut rest).await.is_err() {
                    return true;
                }
            }
            // AuthenticationOk ('R', len=8, status=0) + ReadyForQuery ('Z', len=5, 'I')
            let _ = tls_stream
                .write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 0, b'Z', 0, 0, 0, 5, b'I'])
                .await;
            let _ = tls_stream.flush().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            true
        });
        (port, handle)
    }

    #[test]
    fn parse_pg_connection_preserves_verify_modes_and_strips_sslrootcert() {
        let opts = PgPoolOptions::default();
        let parsed = parse_pg_connection(
            "postgresql://vm2api:p%401@db.example.com:5432/vm2api?options=-csearch_path%3Ds1&sslmode=verify-full&sslrootcert=%2Ftmp%2Fca.pem",
            &opts,
        )
        .expect("parse verify-full DSN");
        assert_eq!(parsed.ssl_mode, PgSslMode::VerifyFull);
        assert_eq!(parsed.ssl_root_cert.as_deref(), Some("/tmp/ca.pem"));
        assert_eq!(
            parsed.pg_config.get_ssl_mode(),
            tokio_postgres::config::SslMode::Require
        );
        assert_eq!(parsed.pg_config.get_options(), Some("-csearch_path=s1"));
        // A dead network: 30 seconds idle, then several probes before the end.
        let config = &parsed.pg_config;
        assert_eq!(
            (
                config.get_tcp_user_timeout().copied(),
                config.get_keepalives_interval()
            ),
            (Some(Duration::from_secs(45)), Some(Duration::from_secs(5)))
        );

        let parsed_ca = parse_pg_connection(
            "postgresql://vm2api:secret@db.example.com:5432/vm2api?sslmode=verify-ca",
            &opts,
        )
        .expect("parse verify-ca DSN");
        assert_eq!(parsed_ca.ssl_mode, PgSslMode::VerifyCa);

        assert!(
            parse_pg_connection(
                "postgresql://vm2api:secret@db.example.com:5432/vm2api?sslmode=bogus",
                &opts,
            )
            .is_err()
        );

        let assembled = resolve_pg_database_url_from_lookup(|k| match k {
            "PGHOST" => Some("pg.example.com".to_string()),
            "PGUSER" => Some("vm2api".to_string()),
            "PGPASSWORD" => Some("s3cr3t".to_string()),
            "PGSSLMODE" => Some("verify-full".to_string()),
            "PGSSLROOTCERT" => Some("/etc/ssl/pg-ca.pem".to_string()),
            _ => None,
        })
        .expect("assembled DSN");
        assert!(assembled.contains("sslmode=verify-full"));
        assert!(assembled.contains("sslrootcert=%2Fetc%2Fssl%2Fpg-ca.pem"));
    }

    #[tokio::test]
    async fn pg_rustls_ssl_modes_enforce_handshake_trust_and_hostname_verification() {
        let dir = TempTlsDir::new("suite");
        let (ca_pem, valid_crt, wrong_crt) = generate_test_certs(&dir.0);
        let valid_acc = build_tls_acceptor(&valid_crt, &dir.0.join("valid.key"));
        let wrong_acc = build_tls_acceptor(&wrong_crt, &dir.0.join("wrong.key"));
        let untrusted_acc =
            build_tls_acceptor(&dir.0.join("untrusted.crt"), &dir.0.join("untrusted.key"));
        let opts = PgPoolOptions::default();

        // 1. sslmode=disable must succeed over plaintext without initiating TLS (no SSLRequest)
        let (port_dis, h_dis) = spawn_pg_tls_probe_server(None).await;
        let url_dis = format!("postgresql://vm2api:pw@127.0.0.1:{port_dis}/vm2api?sslmode=disable");
        let (client_dis, conn_dis) = connect_pg_client(&url_dis, &opts)
            .await
            .expect("disable mode must succeed over plaintext without TLS");
        tokio::spawn(async move {
            let _ = conn_dis.await;
        });
        drop(client_dis);
        assert!(!h_dis.await.unwrap(), "disable mode must not initiate TLS");

        // 2. sslmode=require accepts self-signed TLS without CA verification
        let (port_req, h_req) = spawn_pg_tls_probe_server(Some(untrusted_acc.clone())).await;
        let url_req = format!("postgresql://vm2api:pw@127.0.0.1:{port_req}/vm2api?sslmode=require");
        let (client_req, conn_req) = connect_pg_client(&url_req, &opts)
            .await
            .expect("require mode must complete TLS handshake with self-signed cert");
        tokio::spawn(async move {
            let _ = conn_req.await;
        });
        drop(client_req);
        assert!(h_req.await.unwrap());

        // 3. sslmode=verify-full succeeds with matching CA + SAN and fails closed on wrong SAN or untrusted CA
        let ca_str = ca_pem.to_str().unwrap();
        let (port_vf_ok, h_vf_ok) = spawn_pg_tls_probe_server(Some(valid_acc.clone())).await;
        let url_vf_ok = format!(
            "postgresql://vm2api:pw@127.0.0.1:{port_vf_ok}/vm2api?sslmode=verify-full&sslrootcert={ca_str}"
        );
        let (client_vf, conn_vf) = connect_pg_client(&url_vf_ok, &opts)
            .await
            .expect("verify-full must accept cert signed by sslrootcert with matching IP SAN");
        tokio::spawn(async move {
            let _ = conn_vf.await;
        });
        drop(client_vf);
        assert!(h_vf_ok.await.unwrap());

        let (port_vf_wrong, h_vf_wrong) = spawn_pg_tls_probe_server(Some(wrong_acc.clone())).await;
        let url_vf_wrong = format!(
            "postgresql://vm2api:pw@127.0.0.1:{port_vf_wrong}/vm2api?sslmode=verify-full&sslrootcert={ca_str}"
        );
        assert!(
            connect_pg_client(&url_vf_wrong, &opts).await.is_err(),
            "verify-full must reject cert with mismatched SAN"
        );
        let _ = h_vf_wrong.await;

        let (port_vf_untrusted, h_vf_untrusted) =
            spawn_pg_tls_probe_server(Some(untrusted_acc)).await;
        let url_vf_untrusted = format!(
            "postgresql://vm2api:pw@127.0.0.1:{port_vf_untrusted}/vm2api?sslmode=verify-full&sslrootcert={ca_str}"
        );
        assert!(
            connect_pg_client(&url_vf_untrusted, &opts).await.is_err(),
            "verify-full must reject untrusted self-signed cert"
        );
        let _ = h_vf_untrusted.await;

        // 4. sslmode=verify-ca verifies CA chain even when SAN does not match 127.0.0.1
        let (port_vca, h_vca) = spawn_pg_tls_probe_server(Some(wrong_acc)).await;
        let url_vca = format!(
            "postgresql://vm2api:pw@127.0.0.1:{port_vca}/vm2api?sslmode=verify-ca&sslrootcert={ca_str}"
        );
        let (client_vca, conn_vca) = connect_pg_client(&url_vca, &opts)
            .await
            .expect("verify-ca must accept CA-trusted cert regardless of hostname SAN mismatch");
        tokio::spawn(async move {
            let _ = conn_vca.await;
        });
        drop(client_vca);
        assert!(h_vca.await.unwrap());
    }
}
