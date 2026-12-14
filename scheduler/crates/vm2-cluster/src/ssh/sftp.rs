//! The SFTP operations the control plane uses (`remote-fs.mjs`), and a small SFTP v3 client
//! over a subsystem channel (`openSftp`). Only the requests Node issues exist:
//! open (`wx` + mode), write, fsetstat (mode / uid+gid), close, `posix-rename@openssh.com`,
//! remove, lstat, readlink, symlink (OpenSSH argument order, as ssh2 sends it to OpenSSH).
//! Requests are pipelined (ids → waiters), so `writeRemoteFile`'s 32-write window works.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::oneshot;

use crate::error::SshError;
use crate::ssh::session::{BoxFut, BoxIo};

/// `SSH_FX_*` status codes the callers look at.
pub const FX_OK: u32 = 0;
pub const FX_EOF: u32 = 1;
pub const FX_NO_SUCH_FILE: u32 = 2;
pub const FX_PERMISSION_DENIED: u32 = 3;
pub const FX_FAILURE: u32 = 4;

/// `S_IFMT` / `S_IFLNK`.
const S_IFMT: u32 = 0o170000;
const S_IFLNK: u32 = 0o120000;
const S_IFREG: u32 = 0o100000;
const S_IFDIR: u32 = 0o040000;

/// An SFTP failure (`err.code` = `SSH_FX_*`, ssh2's `err.code`).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct SftpError {
    pub code: u32,
    pub message: String,
}

impl SftpError {
    pub fn new(code: u32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    fn gone() -> Self {
        Self::new(FX_FAILURE, "SFTP session closed")
    }
}

/// `Stats` fields the callers read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileAttrs {
    pub size: Option<u64>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mode: Option<u32>,
}

impl FileAttrs {
    pub fn is_symlink(&self) -> bool {
        self.mode.is_some_and(|m| m & S_IFMT == S_IFLNK)
    }
    pub fn is_file(&self) -> bool {
        self.mode.is_some_and(|m| m & S_IFMT == S_IFREG)
    }
    pub fn is_dir(&self) -> bool {
        self.mode.is_some_and(|m| m & S_IFMT == S_IFDIR)
    }
}

pub type Handle = Vec<u8>;

/// The SFTP calls of `remote-fs.mjs`.
pub trait Sftp: Send + Sync {
    /// `sftp.open(path, 'wx', { mode })`.
    fn open_excl(&self, path: &str, mode: u32) -> BoxFut<'_, Result<Handle, SftpError>>;
    fn write<'a>(
        &'a self,
        h: &'a Handle,
        offset: u64,
        data: &'a [u8],
    ) -> BoxFut<'a, Result<(), SftpError>>;
    fn fchmod<'a>(&'a self, h: &'a Handle, mode: u32) -> BoxFut<'a, Result<(), SftpError>>;
    fn fchown<'a>(&'a self, h: &'a Handle, uid: u32, gid: u32)
    -> BoxFut<'a, Result<(), SftpError>>;
    fn close<'a>(&'a self, h: &'a Handle) -> BoxFut<'a, Result<(), SftpError>>;
    /// `sftp.ext_openssh_rename(from, to)`.
    fn rename<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFut<'a, Result<(), SftpError>>;
    fn unlink<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<(), SftpError>>;
    fn lstat<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<FileAttrs, SftpError>>;
    fn readlink<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<String, SftpError>>;
    /// `sftp.symlink(target, linkPath)`.
    fn symlink<'a>(
        &'a self,
        target: &'a str,
        link_path: &'a str,
    ) -> BoxFut<'a, Result<(), SftpError>>;
    fn is_closed(&self) -> bool;
}

// ---------------------------------------------------------------------------
// Wire client

const FXP_INIT: u8 = 1;
const FXP_VERSION: u8 = 2;
const FXP_OPEN: u8 = 3;
const FXP_CLOSE: u8 = 4;
const FXP_WRITE: u8 = 6;
const FXP_LSTAT: u8 = 7;
const FXP_FSETSTAT: u8 = 10;
const FXP_REMOVE: u8 = 13;
const FXP_READLINK: u8 = 19;
const FXP_SYMLINK: u8 = 20;
const FXP_STATUS: u8 = 101;
const FXP_HANDLE: u8 = 102;
const FXP_NAME: u8 = 104;
const FXP_ATTRS: u8 = 105;
const FXP_EXTENDED: u8 = 200;

const ATTR_SIZE: u32 = 0x1;
const ATTR_UIDGID: u32 = 0x2;
const ATTR_PERMISSIONS: u32 = 0x4;
const ATTR_ACMODTIME: u32 = 0x8;
const ATTR_EXTENDED: u32 = 0x8000_0000;

/// `OPEN_MODE` of `'wx'`: TRUNC | CREAT | WRITE | EXCL.
pub const OPEN_WX: u32 = 0x10 | 0x08 | 0x02 | 0x20;

/// Largest packet accepted from the server (OpenSSH sends ≤ 256 KiB).
const MAX_PACKET: usize = 1 << 20;

enum Reply {
    Status(u32, String),
    Handle(Vec<u8>),
    Name(Vec<String>),
    Attrs(FileAttrs),
}

type Waiters = Arc<Mutex<Option<HashMap<u32, oneshot::Sender<Reply>>>>>;

/// SFTP v3 over one subsystem channel.
pub struct SftpClient {
    writer: tokio::sync::Mutex<WriteHalf<BoxIo>>,
    waiters: Waiters,
    next_id: AtomicU32,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for SftpClient {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

fn put_u32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_be_bytes());
}
fn put_str(b: &mut Vec<u8>, s: &[u8]) {
    put_u32(b, s.len() as u32);
    b.extend_from_slice(s);
}

struct Cur<'a>(&'a [u8]);
impl Cur<'_> {
    fn u32(&mut self) -> Option<u32> {
        let (h, t) = self.0.split_at_checked(4)?;
        self.0 = t;
        Some(u32::from_be_bytes([h[0], h[1], h[2], h[3]]))
    }
    fn u64(&mut self) -> Option<u64> {
        let hi = self.u32()? as u64;
        let lo = self.u32()? as u64;
        Some(hi << 32 | lo)
    }
    fn bytes(&mut self) -> Option<Vec<u8>> {
        let n = self.u32()? as usize;
        let (h, t) = self.0.split_at_checked(n)?;
        self.0 = t;
        Some(h.to_vec())
    }
    fn string(&mut self) -> Option<String> {
        Some(String::from_utf8_lossy(&self.bytes()?).into_owned())
    }
    fn attrs(&mut self) -> Option<FileAttrs> {
        let flags = self.u32()?;
        let mut a = FileAttrs::default();
        if flags & ATTR_SIZE != 0 {
            a.size = Some(self.u64()?);
        }
        if flags & ATTR_UIDGID != 0 {
            a.uid = Some(self.u32()?);
            a.gid = Some(self.u32()?);
        }
        if flags & ATTR_PERMISSIONS != 0 {
            a.mode = Some(self.u32()?);
        }
        if flags & ATTR_ACMODTIME != 0 {
            self.u32()?;
            self.u32()?;
        }
        if flags & ATTR_EXTENDED != 0 {
            let n = self.u32()?;
            for _ in 0..n {
                self.bytes()?;
                self.bytes()?;
            }
        }
        Some(a)
    }
}

async fn read_packet(r: &mut ReadHalf<BoxIo>) -> std::io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let n = u32::from_be_bytes(len) as usize;
    if n == 0 || n > MAX_PACKET {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bad SFTP packet length",
        ));
    }
    let mut p = vec![0u8; n];
    r.read_exact(&mut p).await?;
    Ok(p)
}

impl SftpClient {
    /// Run the `INIT`/`VERSION` exchange on a fresh subsystem stream.
    pub async fn start(io: BoxIo) -> Result<Self, SshError> {
        let (mut r, mut w) = tokio::io::split(io);
        let mut init = Vec::new();
        put_u32(&mut init, 5);
        init.push(FXP_INIT);
        put_u32(&mut init, 3);
        w.write_all(&init)
            .await
            .map_err(|e| SshError::new(format!("SFTP init: {e}")))?;
        let p = read_packet(&mut r)
            .await
            .map_err(|e| SshError::new(format!("SFTP init: {e}")))?;
        if p.first() != Some(&FXP_VERSION) {
            return Err(SshError::new("SFTP init: unexpected reply"));
        }
        let waiters: Waiters = Arc::new(Mutex::new(Some(HashMap::new())));
        let wt = waiters.clone();
        let reader = tokio::spawn(async move {
            while let Ok(p) = read_packet(&mut r).await {
                let Some((&kind, rest)) = p.split_first() else {
                    break;
                };
                let mut c = Cur(rest);
                let Some(id) = c.u32() else { break };
                let reply = match kind {
                    FXP_STATUS => {
                        let code = c.u32().unwrap_or(FX_FAILURE);
                        let msg = c.string().unwrap_or_default();
                        Reply::Status(code, msg)
                    }
                    FXP_HANDLE => Reply::Handle(c.bytes().unwrap_or_default()),
                    FXP_NAME => {
                        let n = c.u32().unwrap_or(0);
                        let mut names = Vec::new();
                        for _ in 0..n {
                            let Some(f) = c.string() else { break };
                            let _ = c.string();
                            let _ = c.attrs();
                            names.push(f);
                        }
                        Reply::Name(names)
                    }
                    FXP_ATTRS => Reply::Attrs(c.attrs().unwrap_or_default()),
                    _ => Reply::Status(FX_FAILURE, format!("unexpected SFTP reply {kind}")),
                };
                let tx = wt.lock().as_mut().and_then(|m| m.remove(&id));
                if let Some(tx) = tx {
                    let _ = tx.send(reply);
                }
            }
            // Session gone: fail everyone waiting and refuse new requests.
            wt.lock().take();
        });
        Ok(Self {
            writer: tokio::sync::Mutex::new(w),
            waiters,
            next_id: AtomicU32::new(0),
            reader,
        })
    }

    async fn request(&self, kind: u8, body: &[u8]) -> Result<Reply, SftpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut g = self.waiters.lock();
            let Some(m) = g.as_mut() else {
                return Err(SftpError::gone());
            };
            m.insert(id, tx);
        }
        let mut pkt = Vec::with_capacity(body.len() + 9);
        put_u32(&mut pkt, (body.len() + 5) as u32);
        pkt.push(kind);
        put_u32(&mut pkt, id);
        pkt.extend_from_slice(body);
        {
            let mut w = self.writer.lock().await;
            if w.write_all(&pkt).await.is_err() {
                if let Some(m) = self.waiters.lock().as_mut() {
                    m.remove(&id);
                }
                return Err(SftpError::gone());
            }
        }
        rx.await.map_err(|_| SftpError::gone())
    }

    async fn status(&self, kind: u8, body: &[u8]) -> Result<(), SftpError> {
        match self.request(kind, body).await? {
            Reply::Status(FX_OK, _) => Ok(()),
            Reply::Status(code, msg) => Err(SftpError::new(code, msg)),
            _ => Err(SftpError::new(FX_FAILURE, "unexpected SFTP reply")),
        }
    }

    fn attrs_mode(mode: u32) -> Vec<u8> {
        let mut b = Vec::new();
        put_u32(&mut b, ATTR_PERMISSIONS);
        put_u32(&mut b, mode);
        b
    }
}

impl Sftp for SftpClient {
    fn open_excl(&self, path: &str, mode: u32) -> BoxFut<'_, Result<Handle, SftpError>> {
        let mut b = Vec::new();
        put_str(&mut b, path.as_bytes());
        put_u32(&mut b, OPEN_WX);
        b.extend_from_slice(&Self::attrs_mode(mode));
        Box::pin(async move {
            match self.request(FXP_OPEN, &b).await? {
                Reply::Handle(h) => Ok(h),
                Reply::Status(code, msg) => Err(SftpError::new(code, msg)),
                _ => Err(SftpError::new(FX_FAILURE, "unexpected SFTP reply")),
            }
        })
    }

    fn write<'a>(
        &'a self,
        h: &'a Handle,
        offset: u64,
        data: &'a [u8],
    ) -> BoxFut<'a, Result<(), SftpError>> {
        Box::pin(async move {
            let mut b = Vec::with_capacity(data.len() + h.len() + 16);
            put_str(&mut b, h);
            b.extend_from_slice(&offset.to_be_bytes());
            put_str(&mut b, data);
            self.status(FXP_WRITE, &b).await
        })
    }

    fn fchmod<'a>(&'a self, h: &'a Handle, mode: u32) -> BoxFut<'a, Result<(), SftpError>> {
        Box::pin(async move {
            let mut b = Vec::new();
            put_str(&mut b, h);
            b.extend_from_slice(&Self::attrs_mode(mode));
            self.status(FXP_FSETSTAT, &b).await
        })
    }

    fn fchown<'a>(
        &'a self,
        h: &'a Handle,
        uid: u32,
        gid: u32,
    ) -> BoxFut<'a, Result<(), SftpError>> {
        Box::pin(async move {
            let mut b = Vec::new();
            put_str(&mut b, h);
            put_u32(&mut b, ATTR_UIDGID);
            put_u32(&mut b, uid);
            put_u32(&mut b, gid);
            self.status(FXP_FSETSTAT, &b).await
        })
    }

    fn close<'a>(&'a self, h: &'a Handle) -> BoxFut<'a, Result<(), SftpError>> {
        Box::pin(async move {
            let mut b = Vec::new();
            put_str(&mut b, h);
            self.status(FXP_CLOSE, &b).await
        })
    }

    fn rename<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFut<'a, Result<(), SftpError>> {
        Box::pin(async move {
            let mut b = Vec::new();
            put_str(&mut b, b"posix-rename@openssh.com");
            put_str(&mut b, from.as_bytes());
            put_str(&mut b, to.as_bytes());
            self.status(FXP_EXTENDED, &b).await
        })
    }

    fn unlink<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<(), SftpError>> {
        Box::pin(async move {
            let mut b = Vec::new();
            put_str(&mut b, path.as_bytes());
            self.status(FXP_REMOVE, &b).await
        })
    }

    fn lstat<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<FileAttrs, SftpError>> {
        Box::pin(async move {
            let mut b = Vec::new();
            put_str(&mut b, path.as_bytes());
            match self.request(FXP_LSTAT, &b).await? {
                Reply::Attrs(a) => Ok(a),
                Reply::Status(code, msg) => Err(SftpError::new(code, msg)),
                _ => Err(SftpError::new(FX_FAILURE, "unexpected SFTP reply")),
            }
        })
    }

    fn readlink<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<String, SftpError>> {
        Box::pin(async move {
            let mut b = Vec::new();
            put_str(&mut b, path.as_bytes());
            match self.request(FXP_READLINK, &b).await? {
                Reply::Name(mut n) if !n.is_empty() => Ok(n.swap_remove(0)),
                Reply::Status(code, msg) => Err(SftpError::new(code, msg)),
                _ => Err(SftpError::new(FX_FAILURE, "unexpected SFTP reply")),
            }
        })
    }

    fn symlink<'a>(
        &'a self,
        target: &'a str,
        link_path: &'a str,
    ) -> BoxFut<'a, Result<(), SftpError>> {
        Box::pin(async move {
            // OpenSSH swaps the two fields relative to the draft; ssh2 sends target first to it.
            let mut b = Vec::new();
            put_str(&mut b, target.as_bytes());
            put_str(&mut b, link_path.as_bytes());
            self.status(FXP_SYMLINK, &b).await
        })
    }

    fn is_closed(&self) -> bool {
        self.waiters.lock().is_none()
    }
}
