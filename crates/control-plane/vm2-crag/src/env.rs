//! Host facts the Node code reads from the process (`process.platform`, `process.getuid()`,
//! `fs.statfsSync().type`, `crypto.randomBytes`, `Date.now()`), behind one injectable struct so
//! the golden tests can run the Linux code paths on a developer machine exactly as the Node
//! generators do (tests/golden/gen/harness.mjs).

use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

/// `crypto.randomBytes`.
pub trait Rng: Send + Sync {
    fn fill(&self, buf: &mut [u8]);
}

/// OS randomness.
#[derive(Debug, Default)]
pub struct OsRng;

impl Rng for OsRng {
    fn fill(&self, buf: &mut [u8]) {
        if getrandom::getrandom(buf).is_err() {
            // getrandom never fails on the supported hosts; never hand out predictable bytes.
            panic!("getrandom failed");
        }
    }
}

/// The deterministic generator of the golden harness: each call takes
/// `sha256(seed ‖ decimal(counter++))` blocks and drops the tail of the last block.
#[derive(Debug)]
pub struct Drbg {
    seed: Vec<u8>,
    counter: std::sync::Mutex<u64>,
}

impl Drbg {
    pub fn new(seed: &str) -> Self {
        Self {
            seed: seed.as_bytes().to_vec(),
            counter: std::sync::Mutex::new(0),
        }
    }
}

impl Rng for Drbg {
    fn fill(&self, buf: &mut [u8]) {
        let mut c = self.counter.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(buf.len() + 32);
        while out.len() < buf.len() {
            let mut h = Sha256::new();
            h.update(&self.seed);
            h.update(c.to_string().as_bytes());
            *c += 1;
            out.extend_from_slice(&h.finalize());
        }
        buf.copy_from_slice(&out[..buf.len()]);
    }
}

/// `Date.now()`.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

/// A settable clock for tests and replays.
#[derive(Debug)]
pub struct ManualClock(pub AtomicI64);

impl ManualClock {
    pub fn new(ms: i64) -> Arc<Self> {
        Arc::new(Self(AtomicI64::new(ms)))
    }
    pub fn set(&self, ms: i64) {
        self.0.store(ms, Ordering::SeqCst)
    }
    pub fn advance(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// statfs magic of a path (`fs.statfsSync(p).type >>> 0`).
pub type FsMagic = Arc<dyn Fn(&Path) -> Option<u32> + Send + Sync>;

#[derive(Clone)]
pub struct HostEnv {
    /// `process.platform === 'linux'`.
    pub linux: bool,
    /// `process.getuid()`.
    pub uid: u32,
    pub fs_magic: FsMagic,
    pub rng: Arc<dyn Rng>,
    pub clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for HostEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostEnv")
            .field("linux", &self.linux)
            .field("uid", &self.uid)
            .finish()
    }
}

/// Real statfs magic (Linux `f_type`; other systems report their own numbers, which never match
/// the Linux sets the callers check — the same outcome as Node's platform gates).
pub fn statfs_magic(p: &Path) -> Option<u32> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `s` a properly sized out buffer.
    let rc = unsafe { libc::statfs(c.as_ptr(), &mut s) };
    if rc != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)]
    Some(s.f_type as u32)
}

impl HostEnv {
    pub fn system() -> Self {
        Self {
            linux: cfg!(target_os = "linux"),
            // SAFETY: getuid has no preconditions.
            uid: unsafe { libc::getuid() },
            fs_magic: Arc::new(statfs_magic),
            rng: Arc::new(OsRng),
            clock: Arc::new(SystemClock),
        }
    }

    /// The golden-harness environment: Linux, ext4 everywhere, seeded randomness.
    pub fn harness(seed: &str, clock: Arc<dyn Clock>) -> Self {
        Self {
            linux: true,
            // SAFETY: getuid has no preconditions.
            uid: unsafe { libc::getuid() },
            fs_magic: Arc::new(|_| Some(0xef53)),
            rng: Arc::new(Drbg::new(seed)),
            clock,
        }
    }

    pub fn random_bytes(&self, n: usize) -> Vec<u8> {
        let mut b = vec![0u8; n];
        self.rng.fill(&mut b);
        b
    }

    /// `crypto.randomUUID()`.
    pub fn random_uuid(&self) -> String {
        let mut b = self.random_bytes(16);
        b[6] = (b[6] & 0x0f) | 0x40;
        b[8] = (b[8] & 0x3f) | 0x80;
        let h = hex::encode(b);
        format!(
            "{}-{}-{}-{}-{}",
            &h[0..8],
            &h[8..12],
            &h[12..16],
            &h[16..20],
            &h[20..]
        )
    }

    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// `Math.floor(Date.now() / 1000)`.
    pub fn now_s(&self) -> i64 {
        self.clock.now_ms().div_euclid(1000)
    }
}
