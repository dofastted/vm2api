//! NOTIFY3: notify.mjs:1180-1334 `sendEmailNotify` (SMTP: implicit TLS when `secure`, else plain with
//! STARTTLS when the server offers it; AUTH LOGIN when `user` is set; one message, text/plain UTF-8,
//! RFC 2047 base64 subject). Replies are read until a line `NNN ` like `smtpRead`; an unexpected code
//! fails with the reply's last line (`smtpExpectOk`, 180 chars).
//!
//! Production has email configured but disabled; this sender is golden-tested against the real
//! `sendEmailNotify` (scripted fake SMTP server, both sides over plain TCP).

use base64::Engine as _;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

fn b64(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
}

fn js_str(v: Option<&Value>) -> String {
    vm2_core::jscompat_local::value::to_js_string_or_empty(v)
}

/// `encodeAddress(value)`.
pub fn encode_address(v: &str) -> String {
    let s = v.trim();
    if let Some(open) = s.rfind('<') {
        if s.ends_with('>') && open > 0 && !s[open + 1..s.len() - 1].contains('>') {
            let name = s[..open].trim_end();
            if !name.is_empty() {
                return format!("<{}>", s[open + 1..s.len() - 1].trim());
            }
        }
    }
    format!("<{s}>")
}

/// `new Date().toUTCString()`.
pub fn utc_string(ms: f64) -> String {
    let (y, mo, d, h, mi, s) = vm2_panel::tz::zoned_parts(&vm2_panel::tz::zone("UTC"), ms as i64);
    let days = (ms / 86_400_000.0).floor() as i64;
    let wd = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days.rem_euclid(7) as usize];
    let mon = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(mo - 1) as usize];
    format!("{wd}, {d:02} {mon} {y} {h:02}:{mi:02}:{s:02} GMT")
}

struct Conn {
    s: Box<dyn Stream>,
    timeout: std::time::Duration,
}

impl Conn {
    /// `smtpRead`: accumulate until the last non-empty line starts with `NNN `.
    async fn read(&mut self) -> Result<(u16, String), String> {
        let mut buf = String::new();
        let fut = async {
            let mut chunk = [0u8; 4096];
            loop {
                let n = self.s.read(&mut chunk).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("smtp_connection_closed".to_owned());
                }
                buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
                let last = buf
                    .split('\n')
                    .map(|l| l.trim_end_matches('\r'))
                    .rfind(|l| !l.is_empty());
                if let Some(l) = last {
                    let b = l.as_bytes();
                    if b.len() >= 4 && b[..3].iter().all(u8::is_ascii_digit) && b[3] == b' ' {
                        return Ok((l[..3].parse::<u16>().unwrap_or(0), buf.clone()));
                    }
                }
            }
        };
        tokio::time::timeout(self.timeout, fut)
            .await
            .map_err(|_| "smtp_timeout".to_owned())?
    }

    async fn talk(&mut self, line: Option<&str>, allowed: &[u16]) -> Result<(u16, String), String> {
        if let Some(l) = line {
            let l = if l.ends_with("\r\n") {
                l.to_owned()
            } else {
                format!("{l}\r\n")
            };
            self.s
                .write_all(l.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
        }
        let (code, text) = self.read().await?;
        if !allowed.contains(&code) {
            let hint = text
                .split('\n')
                .map(|l| l.trim_end_matches('\r'))
                .rfind(|l| !l.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("smtp_{code}"));
            return Err(vm2_core::jscompat_local::utf16_prefix(&hint, 180).to_owned());
        }
        Ok((code, text))
    }
}

/// Transport: plain TCP and TLS (implicit or STARTTLS upgrade).
#[async_trait::async_trait]
pub trait Transport: Send + Sync {
    async fn connect(&self, host: &str, port: u16, secure: bool)
    -> Result<Box<dyn Stream>, String>;
    async fn upgrade(&self, s: Box<dyn Stream>, host: &str) -> Result<Box<dyn Stream>, String>;
}

/// Real sockets: tokio TCP + rustls (ring, webpki roots), SNI = host.
pub struct NetTransport {
    tls: Arc<rustls::ClientConfig>,
}

impl Default for NetTransport {
    fn default() -> Self {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        // Same provider as shipped (no TLS behaviour change in HOTFIX1); only the lint is scoped.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("ring provider supports default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self { tls: Arc::new(cfg) }
    }
}

#[async_trait::async_trait]
impl Transport for NetTransport {
    async fn connect(
        &self,
        host: &str,
        port: u16,
        secure: bool,
    ) -> Result<Box<dyn Stream>, String> {
        let tcp = tokio::net::TcpStream::connect((host, port))
            .await
            .map_err(|e| e.to_string())?;
        if secure {
            return self.upgrade(Box::new(tcp), host).await;
        }
        Ok(Box::new(tcp))
    }
    async fn upgrade(&self, s: Box<dyn Stream>, host: &str) -> Result<Box<dyn Stream>, String> {
        let name =
            rustls_pki_types::ServerName::try_from(host.to_owned()).map_err(|e| e.to_string())?;
        let c = tokio_rustls::TlsConnector::from(self.tls.clone());
        let t = c.connect(name, s).await.map_err(|e| e.to_string())?;
        Ok(Box::new(t))
    }
}

/// `sendEmailNotify(cfg, message, { timeoutMs })` → `{ ok, channel: 'email', to }` or the error text.
pub async fn send_email(
    cfg: &Value,
    message: &Value,
    transport: &dyn Transport,
    now_ms: f64,
    timeout_ms: f64,
) -> Result<Value, String> {
    let email = cfg.get("email").cloned().unwrap_or(json!({}));
    let to: Vec<String> = email
        .get("to")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| js_str(Some(v))).collect())
        .unwrap_or_default();
    if js_str(email.get("host")).is_empty() || to.is_empty() {
        return Err("email_not_configured".into());
    }
    let from = {
        let f = js_str(email.get("from"));
        if f.is_empty() {
            js_str(email.get("user"))
        } else {
            f
        }
    };
    if from.is_empty() {
        return Err("email_from_missing".into());
    }
    let host = js_str(email.get("host"));
    let port = email.get("port").and_then(Value::as_f64).unwrap_or(587.0) as u16;
    let secure = vm2_core::jscompat_local::value::truthy(email.get("secure"));
    let timeout = std::time::Duration::from_millis(timeout_ms as u64);
    let s = tokio::time::timeout(timeout, transport.connect(&host, port, secure))
        .await
        .map_err(|_| "smtp_connect_timeout".to_owned())??;
    let mut c = Conn { s, timeout };
    let r: Result<Value, String> = async {
        c.talk(None, &[220]).await?;
        let (_, ehlo) = c.talk(Some("EHLO kin-gateway"), &[250]).await?;
        if !secure && ehlo.to_uppercase().contains("STARTTLS") {
            c.talk(Some("STARTTLS"), &[220]).await?;
            let plain = std::mem::replace(&mut c.s, Box::new(empty::Empty));
            c.s = tokio::time::timeout(timeout, transport.upgrade(plain, &host))
                .await
                .map_err(|_| "smtp_starttls_timeout".to_owned())??;
            c.talk(Some("EHLO kin-gateway"), &[250]).await?;
        }
        let user = js_str(email.get("user"));
        if !user.is_empty() {
            c.talk(Some("AUTH LOGIN"), &[334]).await?;
            c.talk(Some(&b64(&user)), &[334]).await?;
            c.talk(Some(&b64(&js_str(email.get("pass")))), &[235])
                .await?;
        }
        c.talk(
            Some(&format!("MAIL FROM:{}", encode_address(&from))),
            &[250],
        )
        .await?;
        for t in &to {
            c.talk(Some(&format!("RCPT TO:{}", encode_address(t))), &[250, 251])
                .await?;
        }
        c.talk(Some("DATA"), &[354]).await?;
        let subject = {
            let s = js_str(message.get("subject"));
            let t = js_str(message.get("title"));
            if !s.is_empty() {
                s
            } else if !t.is_empty() {
                t
            } else {
                "KIN".into()
            }
        };
        let body = [
            format!("From: {from}"),
            format!("To: {}", to.join(", ")),
            format!("Subject: =?UTF-8?B?{}?=", b64(&subject)),
            "MIME-Version: 1.0".into(),
            "Content-Type: text/plain; charset=UTF-8".into(),
            "Content-Transfer-Encoding: 8bit".into(),
            format!("Date: {}", utc_string(now_ms)),
            String::new(),
            js_str(message.get("text")),
            ".".into(),
        ]
        .join("\r\n");
        c.talk(Some(&body), &[250]).await?;
        let _ = c.talk(Some("QUIT"), &[221, 250]).await;
        Ok(json!({ "ok": true, "channel": "email", "to": to }))
    }
    .await;
    let _ = c.s.shutdown().await;
    r
}

/// An empty placeholder stream used while the plain socket moves into the TLS upgrade.
mod empty {
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    pub struct Empty;
    impl AsyncRead for Empty {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl AsyncWrite for Empty {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            b: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(b.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
}
