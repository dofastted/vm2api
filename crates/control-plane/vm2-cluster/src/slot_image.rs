//! Self-contained slot image for cluster nodes (`cluster/slot-image.mjs`, `cluster/tar.mjs`):
//! the kin-os guest image plus every slot service baked in. The tag carries a content hash of
//! the payload (`vm2api/kin-slot-<kernel>:<hash12>`, KVM `vm2api/kin-slot-kvm-<kernel>:…`), and
//! the image is built on the node itself via `POST /build` with a gzip tar context streamed
//! over SSH, so neither a registry nor node → registry credentials for the payload are needed.
//!
//! Which files go into the image (`slotPayload`: kin-kernel + wrapper, cli-node, cc-node, glibc
//! shim, kin-oauth-auth, kin-egress, the CRAG v2 package, kin-codex-kernel; no kin-worker since
//! CRAGFIX 12-12, vm2-hostports H-22) is the
//! packaging layer's knowledge (wrap-cli runtime, CRAG package verification); it reaches this
//! module through [`SlotPayloadSource`]. Hashing, Dockerfile, tar layout and gzip are here.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use vm2_slot::env::SlotEnv;
use vm2_slot::naming::{image_for_kernel, kvm_image_for_kernel, os_spec};

use crate::error::{ClusterError, ClusterResult};

/// One tar entry of the payload (`{ name, src?, body?, mode }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayloadFile {
    pub name: String,
    pub mode: u32,
    pub data: PayloadData,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PayloadData {
    /// `body`: bytes held in memory (wrapper scripts, manifests).
    Body(Vec<u8>),
    /// `src`: a file on the control plane, read when hashed / streamed.
    Src(PathBuf),
}

/// `slotPayload(projectRoot, { runtime, kernel, vm })`: the files of the image, or Node's
/// `slot_payload_missing` / `slot_payload_invalid` error naming the offending path.
pub trait SlotPayloadSource: Send + Sync {
    fn slot_payload(&self, runtime: &str, kernel: &str) -> ClusterResult<Vec<PayloadFile>>;
}

/// `runtime === 'kvm' ? 'kvm' : 'docker'`.
pub fn image_runtime(runtime: &str) -> &'static str {
    if runtime == "kvm" { "kvm" } else { "docker" }
}

/// `slotDockerfile(baseImage, { runtime })`.
pub fn slot_dockerfile(base: &str, runtime: &str) -> String {
    if runtime == "kvm" {
        return [
            format!("FROM {base}"),
            "COPY opt/kin/ /opt/kin-guest/opt/kin/".into(),
            "COPY usr/local/bin/ /opt/kin-guest/usr/local/bin/".into(),
            "LABEL kin.slot.full=1".into(),
            String::new(),
        ]
        .join("\n");
    }
    [
        format!("FROM {base}"),
        "COPY opt/kin/ /opt/kin/".into(),
        "COPY usr/local/bin/ /usr/local/bin/".into(),
        "LABEL kin.slot.full=1".into(),
        String::new(),
    ]
    .join("\n")
}

/// `{ ref, base, hash, files, runtime }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotImageSpec {
    pub reference: String,
    pub base: String,
    pub hash: String,
    pub files: Vec<PayloadFile>,
    pub runtime: &'static str,
}

/// `fileDigest(file)`: SHA-256 of a payload file, cached by path + size + mtime so preflight and
/// every link-ready warm do not rehash 100 MB.
#[derive(Default)]
pub struct DigestCache {
    map: Mutex<HashMap<PathBuf, (u64, i128, String)>>,
}

impl DigestCache {
    pub fn digest(&self, file: &Path) -> ClusterResult<String> {
        let meta = std::fs::metadata(file).map_err(|e| missing(file, &e))?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i128)
            .unwrap_or(-1);
        if let Some((size, m, d)) = self.map.lock().get(file) {
            if *size == meta.len() && *m == mtime {
                return Ok(d.clone());
            }
        }
        let bytes = std::fs::read(file).map_err(|e| missing(file, &e))?;
        let d = hex::encode(Sha256::digest(&bytes));
        self.map
            .lock()
            .insert(file.to_path_buf(), (meta.len(), mtime, d.clone()));
        Ok(d)
    }
}

fn missing(file: &Path, e: &std::io::Error) -> ClusterError {
    ClusterError::new(
        500,
        "slot_payload_missing",
        format!("{}：{e}", file.display()),
    )
}

/// `slotImageSpec(projectRoot, kernel, { runtime })`.
pub fn slot_image_spec(
    source: &dyn SlotPayloadSource,
    cache: &DigestCache,
    kernel: &str,
    runtime: &str,
    env: &SlotEnv,
) -> ClusterResult<SlotImageSpec> {
    if kernel.is_empty() || os_spec(kernel).is_none() {
        return Err(ClusterError::new(
            400,
            "invalid_kernel",
            format!("未知系统：{kernel}"),
        ));
    }
    let kvm = runtime == "kvm";
    let base = if kvm {
        kvm_image_for_kernel(kernel, env)
    } else {
        image_for_kernel(kernel, env)
    };
    let files = source.slot_payload(runtime, kernel)?;
    let mut h = Sha256::new();
    h.update(slot_dockerfile(&base, if kvm { "kvm" } else { "docker" }).as_bytes());
    for f in &files {
        h.update(format!("{}\0{}\0", f.name, f.mode).as_bytes());
        let d = match &f.data {
            PayloadData::Body(b) => hex::encode(Sha256::digest(b)),
            PayloadData::Src(p) => cache.digest(p)?,
        };
        h.update(d.as_bytes());
    }
    let hash = hex::encode(h.finalize())[..12].to_string();
    Ok(SlotImageSpec {
        reference: if kvm {
            format!("vm2api/kin-slot-kvm-{kernel}:{hash}")
        } else {
            format!("vm2api/kin-slot-{kernel}:{hash}")
        },
        base,
        hash,
        files,
        runtime: if kvm { "kvm" } else { "docker" },
    })
}

/// `slotImageAction({ slotPresent, basePresent })`.
pub fn slot_image_action(slot_present: bool, base_present: bool) -> &'static str {
    if slot_present {
        "skip"
    } else if !base_present {
        "pull-base"
    } else {
        "build-payload"
    }
}

// ---- tar (cluster/tar.mjs) ---------------------------------------------------------------------

fn octal(n: u64, width: usize) -> String {
    format!("{:0>w$o}\0", n, w = width - 1)
}

/// `tarHeader({ name, size, mode, type, linkname })` with Node's `Date.now()` as `mtime_s`.
pub fn tar_header(
    name: &str,
    size: u64,
    mode: u32,
    typeflag: u8,
    linkname: &str,
    mtime_s: u64,
) -> ClusterResult<[u8; 512]> {
    if name.len() > 100 {
        return Err(ClusterError::new(
            500,
            "tar_failed",
            format!("tar name too long: {name}"),
        ));
    }
    if linkname.len() > 100 {
        return Err(ClusterError::new(
            500,
            "tar_failed",
            format!("tar link too long: {linkname}"),
        ));
    }
    let mut h = [0u8; 512];
    let put = |h: &mut [u8; 512], off: usize, s: &[u8]| {
        h[off..off + s.len()].copy_from_slice(s);
    };
    put(&mut h, 0, name.as_bytes());
    put(&mut h, 100, octal(u64::from(mode & 0o7777), 8).as_bytes());
    put(&mut h, 108, b"0000000\0");
    put(&mut h, 116, b"0000000\0");
    put(&mut h, 124, octal(size, 12).as_bytes());
    put(&mut h, 136, octal(mtime_s, 12).as_bytes());
    put(&mut h, 148, b"        ");
    h[156] = typeflag;
    put(&mut h, 157, linkname.as_bytes());
    put(&mut h, 257, b"ustar\0");
    put(&mut h, 263, b"00");
    let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
    put(&mut h, 148, format!("{sum:0>6o}\0 ").as_bytes());
    Ok(h)
}

/// The build context's tar entries (`slotBuildContext`): the Dockerfile, then the payload.
pub fn build_context_entries(spec: &SlotImageSpec) -> Vec<PayloadFile> {
    let mut out = vec![PayloadFile {
        name: "Dockerfile".into(),
        mode: 0o644,
        data: PayloadData::Body(slot_dockerfile(&spec.base, spec.runtime).into_bytes()),
    }];
    out.extend(spec.files.iter().cloned());
    out
}

/// Where [`write_tar`] puts its bytes.
pub trait TarSink: Send {
    fn put(&mut self, b: &[u8]) -> impl std::future::Future<Output = ClusterResult<()>> + Send;
}

/// Plain bytes (`tarBuffer`).
impl TarSink for Vec<u8> {
    async fn put(&mut self, b: &[u8]) -> ClusterResult<()> {
        self.extend_from_slice(b);
        Ok(())
    }
}

/// gzip (level 6) → bounded channel, in pieces of at least 256 KiB.
pub struct GzChannelSink {
    gz: flate2::write::GzEncoder<Vec<u8>>,
    tx: mpsc::Sender<ClusterResult<Vec<u8>>>,
}

impl TarSink for GzChannelSink {
    async fn put(&mut self, b: &[u8]) -> ClusterResult<()> {
        use std::io::Write;
        self.gz
            .write_all(b)
            .map_err(|e| ClusterError::new(502, "docker_io_failed", e.to_string()))?;
        if self.gz.get_ref().len() >= 256 << 10 {
            let piece = std::mem::take(self.gz.get_mut());
            self.tx
                .send(Ok(piece))
                .await
                .map_err(|_| ClusterError::new(502, "docker_io_failed", "upload closed"))?;
        }
        Ok(())
    }
}

/// `tarStream(entries)`: headers, bytes, 512 padding, then two zero blocks. A source file
/// shorter than its size at stat time is zero-filled, a longer one cut, like Node.
pub async fn write_tar<S: TarSink>(
    entries: &[PayloadFile],
    mtime_s: u64,
    sink: &mut S,
) -> ClusterResult<()> {
    for e in entries {
        match &e.data {
            PayloadData::Body(b) => {
                sink.put(&tar_header(
                    &e.name,
                    b.len() as u64,
                    e.mode,
                    b'0',
                    "",
                    mtime_s,
                )?)
                .await?;
                if !b.is_empty() {
                    sink.put(b).await?;
                }
                pad(b.len() as u64, sink).await?;
            }
            PayloadData::Src(p) => {
                let size = tokio::fs::metadata(p)
                    .await
                    .map_err(|err| missing(p, &err))?
                    .len();
                sink.put(&tar_header(&e.name, size, e.mode, b'0', "", mtime_s)?)
                    .await?;
                let mut f = tokio::fs::File::open(p)
                    .await
                    .map_err(|err| missing(p, &err))?;
                let mut remaining = size;
                let mut buf = vec![0u8; 1 << 20];
                while remaining > 0 {
                    let n = f.read(&mut buf).await.map_err(|err| missing(p, &err))?;
                    if n == 0 {
                        break;
                    }
                    let take = (n as u64).min(remaining) as usize;
                    sink.put(&buf[..take]).await?;
                    remaining -= take as u64;
                }
                if remaining > 0 {
                    sink.put(&vec![0u8; remaining as usize]).await?;
                }
                pad(size, sink).await?;
            }
        }
    }
    sink.put(&[0u8; 1024]).await
}

async fn pad<S: TarSink>(size: u64, sink: &mut S) -> ClusterResult<()> {
    let p = (512 - (size % 512)) % 512;
    if p > 0 {
        sink.put(&vec![0u8; p as usize]).await?;
    }
    Ok(())
}

/// `slotBuildContext(spec)`: tar → gzip (level 6), produced on a task into a bounded channel
/// (back-pressure from the upload). An error ends the stream with `Err`.
pub fn spawn_build_context(
    spec: Arc<SlotImageSpec>,
    mtime_s: u64,
) -> mpsc::Receiver<ClusterResult<Vec<u8>>> {
    let (tx, rx) = mpsc::channel::<ClusterResult<Vec<u8>>>(4);
    tokio::spawn(async move {
        let entries = build_context_entries(&spec);
        let mut sink = GzChannelSink {
            gz: flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6)),
            tx: tx.clone(),
        };
        let res = write_tar(&entries, mtime_s, &mut sink).await;
        match res.and_then(|()| {
            sink.gz
                .finish()
                .map_err(|e| ClusterError::new(502, "docker_io_failed", e.to_string()))
        }) {
            Ok(tail) => {
                if !tail.is_empty() {
                    let _ = tx.send(Ok(tail)).await;
                }
            }
            Err(e) => {
                let _ = tx.send(Err(e)).await;
            }
        }
    });
    rx
}
