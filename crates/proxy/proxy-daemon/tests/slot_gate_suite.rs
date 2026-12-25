//! `kin-proxy slot-gate`: the eight cases of `worker/internal/slotgate/slotgate_test.go`
//! (same names), the real `gateway-upstream` client, and certificates made by Go.
#![cfg(unix)]
// `rustls::crypto::ring::default_provider`: the workspace pins `rustls` to `ring`.
#![allow(deprecated)]

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use gateway_upstream::{
    ClusterDirectDialer, ClusterDirectLinkConfig, GateDialError, GateSocketKind, GateStream,
};
use proxy_daemon::slot_gate::{Config, SlotGate, bind};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const WAIT: Duration = Duration::from_secs(5);

/// Test-only certificate written by Go's `crypto/x509` with the template of
/// `slotgate/cert.go`, for the public RFC 6979 A.2.5 P-256 key. Never deployed.
const GO_CERT: &str = include_str!("fixtures/slot-gate-go/cert.pem");
const GO_FINGERPRINT: &str = "44079792805fa3d5a3052d16f78220f64290cef11c6204966dc2c07ea301d5c9";
/// Go's `MarshalPKCS8PrivateKey` of that published test vector (not a secret).
const GO_KEY_PKCS8_HEX: &str = concat!(
    "308187020100301306072a8648ce3d020106082a8648ce3d030107046d306b0201010420",
    "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721",
    "a14403420004",
    "60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6",
    "7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299",
);

/// `key.pem` as Go writes it, assembled here so no key file is committed.
fn go_key_pem() -> String {
    let der: Vec<u8> = (0..GO_KEY_PKCS8_HEX.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&GO_KEY_PKCS8_HEX[i..i + 2], 16).unwrap())
        .collect();
    let body = STANDARD.encode(der);
    let lines: Vec<&str> = body
        .as_bytes()
        .chunks(64)
        .map(|line| std::str::from_utf8(line).unwrap())
        .collect();
    let label = "PRIVATE KEY";
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        lines.join("\n")
    )
}

/// Unix socket paths are capped near 104 bytes, so the tree lives in a short /tmp dir.
struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = PathBuf::from(format!(
            "/tmp/ksg{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn run_dir(&self, vm: &str) -> PathBuf {
        let dir = self.0.join("vms").join(vm).join("run");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn config(&self) -> Config {
        Config {
            listen: "127.0.0.1:0".to_owned(),
            root: self.0.clone(),
            token: TOKEN.to_owned(),
            tls_dir: self.0.join("tls"),
        }
    }

    fn fingerprint(&self) -> String {
        let pem = std::fs::read_to_string(self.0.join("tls/cert.pem")).unwrap();
        let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        hex(&Sha256::digest(STANDARD.decode(body).unwrap()))
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Serves an upper-casing echo that half-closes after the client does.
fn slot_socket(root: &Root, vm: &str, name: &str) {
    let listener = UnixListener::bind(root.run_dir(vm).join(name)).unwrap();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut data = Vec::new();
                if conn.read_to_end(&mut data).await.is_ok() {
                    let _ = conn.write_all(&data.to_ascii_uppercase()).await;
                }
            });
        }
    });
}

struct Gate {
    addr: SocketAddr,
    stop: oneshot::Sender<()>,
    served: JoinHandle<std::io::Result<()>>,
}

async fn start_gate(root: &Root) -> Gate {
    let gate = SlotGate::new(root.config()).unwrap();
    let listener = bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let served = tokio::spawn(gate.serve(listener, async move {
        let _ = stopped.await;
    }));
    Gate { addr, stop, served }
}

#[derive(Debug)]
struct Pinned(String);

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        assert_eq!(hex(&Sha256::digest(end_entity)), self.0);
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("tls 1.2".to_owned()))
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
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Raw TLS client, so a test controls every byte of the preface.
async fn connect(
    root: &Root,
    addr: SocketAddr,
    version: &'static rustls::SupportedProtocolVersion,
) -> std::io::Result<TlsStream<TcpStream>> {
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[version])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned(root.fingerprint())))
            .with_no_client_auth();
    let tcp = TcpStream::connect(addr).await?;
    TlsConnector::from(Arc::new(config))
        .connect(ServerName::from(addr.ip()), tcp)
        .await
}

/// Sends `preface` and returns the stream with the reply line.
async fn send(root: &Root, addr: SocketAddr, preface: &[u8]) -> (TlsStream<TcpStream>, String) {
    let mut conn = connect(root, addr, &rustls::version::TLS13).await.unwrap();
    conn.write_all(preface).await.unwrap();
    conn.flush().await.unwrap();
    let mut reply = Vec::new();
    let mut byte = [0u8; 1];
    while reply.last() != Some(&b'\n') {
        match timeout(WAIT, conn.read(&mut byte)).await.unwrap() {
            Ok(1) => reply.push(byte[0]),
            _ => break,
        }
    }
    (conn, String::from_utf8(reply).unwrap())
}

fn preface(vm: &str, kind: &str) -> Vec<u8> {
    format!("KSG1 {TOKEN} {vm} {kind}\n").into_bytes()
}

async fn read_all(stream: &mut (impl AsyncReadExt + Unpin)) -> String {
    let mut got = Vec::new();
    timeout(WAIT, stream.read_to_end(&mut got))
        .await
        .unwrap()
        .unwrap();
    String::from_utf8(got).unwrap()
}

#[tokio::test]
async fn splices_to_slot_socket_with_half_close() {
    let root = Root::new();
    slot_socket(&root, "vm-1", "kernel.sock");
    let gate = start_gate(&root).await;
    // The bytes behind the preface in the same record belong to the slot too.
    let (mut conn, reply) = send(
        &root,
        gate.addr,
        &[preface("vm-1", "kernel"), b"hello ".to_vec()].concat(),
    )
    .await;
    assert_eq!(reply, "OK\n");
    conn.write_all(b"slot").await.unwrap();
    conn.shutdown().await.unwrap();
    assert_eq!(read_all(&mut conn).await, "HELLO SLOT");

    // A bare TCP FIN without close_notify is a half-close too, as in Go.
    let (mut conn, _) = send(&root, gate.addr, &preface("vm-1", "kernel")).await;
    conn.write_all(b"fin only").await.unwrap();
    conn.flush().await.unwrap();
    conn.get_mut().0.shutdown().await.unwrap();
    assert_eq!(read_all(&mut conn).await, "FIN ONLY");
}

#[tokio::test]
async fn rejects_bad_prefaces() {
    let root = Root::new();
    slot_socket(&root, "vm-1", "worker.sock");
    let gate = start_gate(&root).await;
    let long_vm = "v".repeat(129);
    for (line, want) in [
        (
            "KSG1 wrong-token-wrong-token-wrong-token vm-1 worker\n".to_owned(),
            "ERR auth\n",
        ),
        (
            format!("KSG1 {TOKEN} ../vm-1 worker\n"),
            "ERR bad_request\n",
        ),
        (
            format!("KSG1 {TOKEN} {long_vm} worker\n"),
            "ERR bad_request\n",
        ),
        (format!("KSG1 {TOKEN} vm-1 docker\n"), "ERR bad_request\n"),
        (format!("KSG0 {TOKEN} vm-1 worker\n"), "ERR bad_request\n"),
        (format!("KSG1 {TOKEN} vm-1\n"), "ERR bad_request\n"),
        (format!("KSG1 {TOKEN} vm-2 worker\n"), "ERR no_socket\n"),
        (format!("KSG1 {TOKEN} - ping\n"), "OK\n"),
        (format!("KSG1 {TOKEN} vm-1 worker\r\n"), "OK\n"),
        // No newline within 512 bytes: closed without a reply.
        ("x".repeat(512), ""),
    ] {
        let (_, reply) = send(&root, gate.addr, line.as_bytes()).await;
        assert_eq!(reply, want, "{:?}", line.replace(TOKEN, "<token>"));
    }
    assert!(
        connect(&root, gate.addr, &rustls::version::TLS12)
            .await
            .is_err(),
        "TLS 1.2 accepted"
    );
}

#[tokio::test]
async fn does_not_follow_planted_symlink() {
    let root = Root::new();
    slot_socket(&root, "victim", "worker.sock");
    std::os::unix::fs::symlink(
        root.run_dir("victim").join("worker.sock"),
        root.run_dir("guest").join("worker.sock"),
    )
    .unwrap();
    std::fs::write(root.run_dir("guest").join("kernel.sock"), "not a socket").unwrap();
    let gate = start_gate(&root).await;
    for kind in ["worker", "kernel"] {
        let (_, reply) = send(&root, gate.addr, &preface("guest", kind)).await;
        assert_eq!(reply, "ERR no_socket\n", "{kind}");
    }
}

#[test]
fn certificate_survives_restart_and_is_recreated_when_lost() {
    let root = Root::new();
    SlotGate::new(root.config()).unwrap();
    let first = root.fingerprint();
    let tls = root.0.join("tls");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&tls), 0o700);
    assert_eq!(mode(&tls.join("key.pem")), 0o600);
    assert_eq!(mode(&tls.join("cert.pem")), 0o644);
    assert_eq!(
        std::fs::read_dir(&tls).unwrap().count(),
        2,
        "temp file left"
    );
    let key = std::fs::read_to_string(tls.join("key.pem")).unwrap();
    assert!(
        key.starts_with("-----BEGIN PRIVATE KEY-----\n"),
        "PKCS8 PEM"
    );

    SlotGate::new(root.config()).unwrap();
    assert_eq!(
        root.fingerprint(),
        first,
        "certificate changed across restart"
    );

    std::fs::remove_file(tls.join("key.pem")).unwrap();
    SlotGate::new(root.config()).unwrap();
    let second = root.fingerprint();
    assert_ne!(second, first, "lost key did not produce a new certificate");

    std::fs::write(tls.join("cert.pem"), "broken").unwrap();
    SlotGate::new(root.config()).unwrap();
    assert_ne!(root.fingerprint(), second, "broken cert was kept");

    // A valid key that does not belong to the certificate.
    let third = root.fingerprint();
    std::fs::write(tls.join("key.pem"), go_key_pem()).unwrap();
    SlotGate::new(root.config()).unwrap();
    assert_ne!(root.fingerprint(), third, "mismatched pair was kept");
}

#[tokio::test]
async fn plain_tcp_client_gets_nothing() {
    let root = Root::new();
    slot_socket(&root, "vm-1", "kernel.sock");
    let gate = start_gate(&root).await;
    let mut conn = TcpStream::connect(gate.addr).await.unwrap();
    conn.write_all(&preface("vm-1", "kernel")).await.unwrap();
    let mut got = Vec::new();
    // Closed with a TLS alert or a reset; never a reply line.
    let _ = timeout(WAIT, conn.read_to_end(&mut got)).await.unwrap();
    assert!(!got.starts_with(b"OK"), "plaintext preface accepted");
}

#[test]
fn new_validates_config() {
    let root = Root::new();
    let base = root.config();
    for (what, cfg) in [
        (
            "listen",
            Config {
                listen: String::new(),
                ..base.clone()
            },
        ),
        (
            "root",
            Config {
                root: "rel".into(),
                ..base.clone()
            },
        ),
        (
            "short token",
            Config {
                token: "short".to_owned(),
                ..base.clone()
            },
        ),
        (
            "spaced token",
            Config {
                token: format!("{TOKEN} x"),
                ..base.clone()
            },
        ),
        (
            "tls_dir",
            Config {
                tls_dir: "rel".into(),
                ..base.clone()
            },
        ),
    ] {
        assert!(SlotGate::new(cfg).is_err(), "{what} accepted");
    }
}

#[tokio::test]
async fn serve_listener_drains_idle_and_half_closed_streams_on_cancel() {
    let root = Root::new();
    let listener = UnixListener::bind(root.run_dir("vm-stall").join("kernel.sock")).unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((conn, _)) = listener.accept().await {
            held.push(conn);
        }
    });
    let gate = start_gate(&root).await;
    let (mut idle, reply) = send(&root, gate.addr, &preface("vm-stall", "kernel")).await;
    assert_eq!(reply, "OK\n");
    let (mut half, reply) = send(&root, gate.addr, &preface("vm-stall", "kernel")).await;
    assert_eq!(reply, "OK\n");
    half.shutdown().await.unwrap();

    gate.stop.send(()).unwrap();
    timeout(Duration::from_secs(2), gate.served)
        .await
        .expect("serve blocked on active streams")
        .unwrap()
        .unwrap();
    for conn in [&mut idle, &mut half] {
        let mut byte = [0u8; 1];
        let got = timeout(WAIT, conn.read(&mut byte))
            .await
            .expect("stream left open");
        // `close_notify` first, as Go's `Close` sends it.
        assert!(matches!(got, Ok(0)), "{got:?}");
    }
    assert!(
        TcpStream::connect(gate.addr).await.is_err(),
        "listener left open"
    );
}

#[test]
fn expired_certificate_is_rotated_on_restart() {
    let root = Root::new();
    let tls = root.0.join("tls");
    SlotGate::new(root.config()).unwrap();
    // Move the end date (the second UTCTime) into the past. The signature no longer
    // matches, which loading does not check, so only the validity test can reject it.
    let pem = std::fs::read_to_string(tls.join("cert.pem")).unwrap();
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let mut der = STANDARD.decode(body).unwrap();
    let end = (0..der.len() - 2)
        .filter(|&i| der[i] == 0x17 && der[i + 1] == 13)
        .nth(1)
        .unwrap();
    der[end + 2..end + 4].copy_from_slice(b"20");
    std::fs::write(
        tls.join("cert.pem"),
        format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            STANDARD.encode(&der)
        ),
    )
    .unwrap();
    let expired = root.fingerprint();

    SlotGate::new(root.config()).unwrap();
    assert_ne!(
        root.fingerprint(),
        expired,
        "expired certificate was not rotated"
    );
}

/// The control plane pins the fingerprint of the pair already on the node.
#[tokio::test]
async fn keeps_the_pair_written_by_the_go_gate() {
    let root = Root::new();
    let tls = root.0.join("tls");
    std::fs::create_dir_all(&tls).unwrap();
    std::fs::write(tls.join("cert.pem"), GO_CERT).unwrap();
    std::fs::write(tls.join("key.pem"), go_key_pem()).unwrap();
    let gate = start_gate(&root).await;
    assert_eq!(
        std::fs::read_to_string(tls.join("cert.pem")).unwrap(),
        GO_CERT
    );
    assert_eq!(
        std::fs::read_to_string(tls.join("key.pem")).unwrap(),
        go_key_pem()
    );
    assert_eq!(root.fingerprint(), GO_FINGERPRINT);
    // `send` pins that fingerprint: the Go pair is what the gate serves.
    let (_, reply) = send(&root, gate.addr, &preface("-", "ping")).await;
    assert_eq!(reply, "OK\n");
}

#[tokio::test]
async fn idle_stream_outlives_the_preface_deadline() {
    let root = Root::new();
    slot_socket(&root, "vm-1", "kernel.sock");
    let gate = start_gate(&root).await;
    let (mut conn, reply) = send(&root, gate.addr, &preface("vm-1", "kernel")).await;
    assert_eq!(reply, "OK\n");
    // A client that never finishes its handshake is dropped at the deadline ...
    let mut stalled = TcpStream::connect(gate.addr).await.unwrap();
    let started = tokio::time::Instant::now();
    let mut byte = [0u8; 1];
    let got = timeout(Duration::from_secs(8), stalled.read(&mut byte))
        .await
        .expect("stalled handshake kept open");
    assert!(!matches!(got, Ok(1)));
    assert!(started.elapsed() >= Duration::from_secs(4));
    // ... while the established stream, idle all that time, still works.
    tokio::time::sleep(Duration::from_secs(1)).await;
    conn.write_all(b"still here").await.unwrap();
    conn.shutdown().await.unwrap();
    assert_eq!(read_all(&mut conn).await, "STILL HERE");
}

fn link(addr: SocketAddr, cert_sha256: String) -> ClusterDirectLinkConfig {
    ClusterDirectLinkConfig {
        node_id: "node-1".into(),
        address: addr.ip().to_string(),
        port: addr.port(),
        token: TOKEN.to_owned(),
        cert_sha256,
    }
}

async fn echo(mut stream: GateStream) -> Vec<u8> {
    stream.write_all(b"abc").await.unwrap();
    stream.shutdown().await.unwrap();
    let mut got = Vec::new();
    timeout(WAIT, stream.read_to_end(&mut got))
        .await
        .unwrap()
        .unwrap();
    got
}

#[tokio::test]
async fn gateway_dial_gate_speaks_to_the_slot_gate() {
    let root = Root::new();
    slot_socket(&root, "vm-1", "kernel.sock");
    let gate = start_gate(&root).await;
    let dialer = ClusterDirectDialer::new();
    let cfg = link(gate.addr, root.fingerprint());
    let dial = async |kind| dialer.dial_gate(&cfg, "vm-1", kind, WAIT).await;

    assert_eq!(
        echo(dial(GateSocketKind::Kernel).await.unwrap()).await,
        b"ABC"
    );
    dialer.ping_gate(&cfg, WAIT).await.unwrap();

    let wrong = link(gate.addr, "0".repeat(64));
    assert_eq!(
        dialer.ping_gate(&wrong, WAIT).await,
        Err(GateDialError::CertMismatch)
    );

    // codex-continuation: the digest of the first usable account's workspace.
    let creds = root.0.join("vms/vm-1/codex-credentials.json");
    let claims = URL_SAFE_NO_PAD
        .encode(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":" acct-from-jwt "}}"#);
    for (file, workspace) in [
        (
            r#"{"accounts":[{"access_token":" "},{"access_token":"a","chatgpt_account_id":" acct-1 "}]}"#
                .to_owned(),
            Some("acct-1"),
        ),
        (
            format!(r#"{{"accounts":[{{"access_token":"h.{claims}.s"}}]}}"#),
            Some("acct-from-jwt"),
        ),
        // Only the first account with an access token is looked at.
        (
            r#"{"accounts":[{"access_token":"a"},{"access_token":"b","chatgpt_account_id":"x"}]}"#
                .to_owned(),
            None,
        ),
        ("not json".to_owned(), None),
    ] {
        std::fs::write(&creds, &file).unwrap();
        let result = dial(GateSocketKind::CodexContinuation).await;
        match workspace {
            Some(workspace) => {
                let mut got = echo(result.unwrap()).await;
                let tail = got.split_off(32);
                assert_eq!(got, Sha256::digest(workspace).to_vec(), "{workspace}");
                assert_eq!(tail, b"ABC");
            }
            None => assert_eq!(result.err(), Some(GateDialError::BadRequest), "{file}"),
        }
    }
    // A symlinked credentials file is not read.
    let real = root.0.join("real-credentials.json");
    std::fs::write(
        &real,
        r#"{"accounts":[{"access_token":"a","chatgpt_account_id":"x"}]}"#,
    )
    .unwrap();
    std::fs::remove_file(&creds).unwrap();
    std::os::unix::fs::symlink(&real, &creds).unwrap();
    assert_eq!(
        dial(GateSocketKind::CodexContinuation).await.err(),
        Some(GateDialError::BadRequest)
    );
}

#[tokio::test]
async fn wildcard_listen_is_dual_stack_like_go() {
    for listen in ["0.0.0.0:0", ":0", "[::]:0"] {
        let listener = bind(listen).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        for host in ["127.0.0.1", "::1"] {
            TcpStream::connect((host, port))
                .await
                .unwrap_or_else(|e| panic!("{listen} via {host}: {e}"));
        }
    }
}

/// Kills the gate when an assertion fails, so it cannot outlive the test.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The binary as the node container runs it: config errors stay quiet about the
/// token, and SIGTERM drops open streams and exits.
#[tokio::test]
async fn subcommand_serves_logs_no_token_and_exits_on_sigterm() {
    let root = Root::new();
    slot_socket(&root, "vm-1", "kernel.sock");
    let config = root.0.join("gate.json");
    let bin = env!("CARGO_BIN_EXE_kin-proxy");
    let run = |args: &[&str]| std::process::Command::new(bin).args(args).output().unwrap();
    let config_arg = config.to_str().unwrap();

    // A token of the wrong JSON type must not be echoed back by the decoder.
    std::fs::write(
        &config,
        format!(r#"{{"listen":"127.0.0.1:0","token":["{TOKEN}"]}}"#),
    )
    .unwrap();
    let out = run(&["slot-gate", "-config", config_arg]);
    assert_eq!(out.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&out.stderr).contains(TOKEN));
    assert_eq!(run(&["slot-gate", "--bogus"]).status.code(), Some(2));
    // Without the subcommand, positional arguments are still refused.
    assert_eq!(run(&["-proxy-id", "x", "slot-gate"]).status.code(), Some(2));
    assert!(String::from_utf8_lossy(&run(&["--help"]).stdout).contains("kin-proxy slot-gate"));

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let body = serde_json::json!({
        "listen": format!("127.0.0.1:{port}"),
        "root": root.0,
        "token": TOKEN,
        "tls_dir": root.0.join("tls"),
    });
    std::fs::write(&config, body.to_string()).unwrap();
    let log = root.0.join("gate.log");
    let mut child = KillOnDrop(
        std::process::Command::new(bin)
            .args(["slot-gate", &format!("-config={config_arg}")])
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    for _ in 0..100 {
        if TcpStream::connect(addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (mut conn, reply) = send(&root, addr, &preface("vm-1", "kernel")).await;
    assert_eq!(reply, "OK\n");
    let bad = format!("KSG1 {TOKEN}x vm-1 kernel\n");
    assert_eq!(send(&root, addr, bad.as_bytes()).await.1, "ERR auth\n");

    let status = std::process::Command::new("kill")
        .args(["-TERM", &child.0.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let mut byte = [0u8; 1];
    let got = timeout(WAIT, conn.read(&mut byte))
        .await
        .expect("stream left open");
    assert!(!matches!(got, Ok(1)));
    let mut exit = None;
    for _ in 0..100 {
        exit = child.0.try_wait().unwrap();
        if exit.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(exit.and_then(|s| s.code()), Some(0));
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(
        log.contains("kin-slot-gate listening on 127.0.0.1:"),
        "{log}"
    );
    assert!(!log.contains(TOKEN) && !log.contains("KSG1"), "{log}");
}
