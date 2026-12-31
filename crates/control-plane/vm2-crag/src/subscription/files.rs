//! The host subscription's on-disk state (`crag-subscription.mjs:402-452`, `:543-571`,
//! `:625-1013`): directory layout and modes, the strict `load` reader, the stored identity
//! (`host_id`, `device_uuid`, `credential`) and its retire / restore moves.

use super::HostSubscription;
use crate::error::{CragError, CragResult};
use crate::fsx::{self, Meta};
use crate::host_id::{
    self, format_device_uuid, host_id_from_raw, normalize_device_uuid, uuid_to_host_id,
};
use std::path::{Path, PathBuf};

/// `localFilesystems` (ext4, overlayfs, xfs, btrfs, zfs, f2fs).
pub const LOCAL_FILESYSTEMS: [u32; 6] = [
    0xef53, 0x794c7630, 0x58465342, 0x9123683e, 0x2fc12fc1, 0xf2f52010,
];
/// `SHARED_HOST_ID_FILESYSTEMS` (9p, virtiofs).
pub const SHARED_HOST_ID_FILESYSTEMS: [u32; 2] = [0x01021997, 0x65735546];
pub const MAX_REDEEM_INTENT_BYTES: u64 = 1024;
pub const MAX_DEFERRED_RELEASE_BYTES: u64 = 4 * 1024 * 1024;

/// `cragSubscriptionPublicDirectory(projectRoot)` and its siblings.
#[derive(Clone, Debug)]
pub struct SubPaths {
    pub public_dir: PathBuf,
    pub base: PathBuf,
    pub data_dir: PathBuf,
    pub private_dir: PathBuf,
    pub host_file: PathBuf,
    pub uuid_file: PathBuf,
    pub key_file: PathBuf,
    pub entitlement_file: PathBuf,
    pub intent_file: PathBuf,
    pub roster_intent_file: PathBuf,
    pub deferred_release_file: PathBuf,
    /// Slots that gave their seat back when they stopped (`seats`).
    pub released_file: PathBuf,
    pub marker: PathBuf,
}

impl SubPaths {
    /// `KIN_DATA_DIR` or `<project>/src/data`, then `crag-subscription/{public,private}`.
    pub fn new(project_root: &Path, kin_data_dir: Option<&Path>) -> Self {
        let data = match kin_data_dir {
            Some(d) => fsx::resolve(d),
            None => fsx::resolve(&project_root.join("src").join("data")),
        };
        let public_dir = data.join("crag-subscription").join("public");
        let base = data.join("crag-subscription");
        let private_dir = base.join("private");
        Self {
            host_file: public_dir.join("host_id"),
            uuid_file: public_dir.join("device_uuid"),
            entitlement_file: public_dir.join("entitlement.code"),
            marker: public_dir.join("sync-pending"),
            key_file: private_dir.join("credential"),
            intent_file: private_dir.join("redeem.json"),
            roster_intent_file: private_dir.join("roster.json"),
            deferred_release_file: private_dir.join("deleted-slots.json"),
            released_file: private_dir.join("released-seats.json"),
            data_dir: data,
            base,
            public_dir,
            private_dir,
        }
    }

    /// `IDENTITY_FILES`, in the order `retireIdentity` slices on.
    pub fn identity_files(&self) -> [&PathBuf; 8] {
        [
            &self.host_file,
            &self.key_file,
            &self.uuid_file,
            &self.entitlement_file,
            &self.intent_file,
            &self.roster_intent_file,
            &self.deferred_release_file,
            &self.marker,
        ]
    }
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// One identity source: its kind and a lazy sampler.
pub(crate) type Candidate<'a> = (
    &'static str,
    Box<dyn Fn(&HostSubscription) -> Option<String> + 'a>,
);

/// Owner rule of `load(file, mode, limit, owner)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    /// Exactly this uid.
    Uid(u32),
    /// `owner === null`: root or this process.
    RootOrSelf,
}

impl HostSubscription {
    /// `load(file, mode, limit, owner = uid())`: a regular, single-link, non-empty file opened
    /// without following symlinks, size ≤ `limit`, with the exact owner and mode (`mode: None` =
    /// not group/other writable), decoded as strict UTF-8. `Ok(None)` when it does not exist.
    pub fn load(
        &self,
        file: &Path,
        mode: Option<u32>,
        limit: u64,
        owner: Option<Owner>,
    ) -> CragResult<Option<String>> {
        let owner = owner.unwrap_or(Owner::Uid(self.env.uid));
        let mut f = match fsx::open_read_nofollow(file) {
            Ok(f) => f,
            Err(e) if fsx::is_enoent(&e) => return Ok(None),
            Err(e) => return Err(CragError::io(&e)),
        };
        let st = fsx::fstat(&f)?;
        let owner_safe = match owner {
            Owner::Uid(u) => st.uid == u,
            Owner::RootOrSelf => st.uid == 0 || st.uid == self.env.uid,
        };
        let mode_safe = match mode {
            None => st.mode & 0o022 == 0,
            Some(m) => st.mode & 0o777 == m,
        };
        let shared_mount = || {
            file == self.sources.host_id_mount
                && mode.is_none()
                && self.read_only_shared_host_id(file)
        };
        if !st.is_file()
            || st.nlink != 1
            || st.size < 1
            || st.size > limit
            || (!(owner_safe && mode_safe) && !shared_mount())
        {
            return Err(CragError::unavailable());
        }
        let data = fsx::read_at_start(&mut f, st.size as usize)?;
        if data.len() as u64 != st.size {
            return Err(CragError::unavailable());
        }
        match fsx::decode_utf8_fatal(&data) {
            Some(s) => Ok(Some(s)),
            None => Err(CragError::raw(
                "ERR_ENCODING_INVALID_ENCODED_DATA",
                "invalid utf-8",
            )),
        }
    }

    /// `readOnlySharedHostId(fd)`: the host-id mount is a read-only 9p/virtiofs bind (Linux only).
    fn read_only_shared_host_id(&self, file: &Path) -> bool {
        if !self.env.linux {
            return false;
        }
        match (self.env.fs_magic)(file) {
            Some(m) if SHARED_HOST_ID_FILESYSTEMS.contains(&m) => {}
            _ => return false,
        }
        // mountinfo: the mount point of this path must be HOST_ID_MOUNT with the `ro` option.
        let Ok(info) = std::fs::read_to_string("/proc/self/mountinfo") else {
            return false;
        };
        let target = self.sources.host_id_mount.to_string_lossy().to_string();
        info.lines().any(|line| {
            let f: Vec<&str> = line.splitn(7, ' ').collect();
            f.len() >= 6 && f[4] == target && f[5].split(',').any(|o| o == "ro")
        })
    }

    /// `checkParents(directory)`: every ancestor is a real directory owned by us or root, and not
    /// group/other writable unless root-owned and sticky.
    pub fn check_parents(&self, directory: &Path) -> CragResult<()> {
        let mut current = fsx::resolve(directory);
        loop {
            let st = fsx::lstat(&current)?;
            if !st.is_dir()
                || (st.uid != self.env.uid && st.uid != 0)
                || (st.mode & 0o022 != 0 && !(st.uid == 0 && st.mode & 0o1000 != 0))
            {
                return Err(CragError::unavailable());
            }
            if current == Path::new("/") {
                return Ok(());
            }
            current = current
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("/"));
        }
    }

    /// `storage(create)`.
    pub fn storage(&self, create: bool) -> CragResult<()> {
        let p = &self.paths;
        self.check_parents(&p.data_dir)?;
        match (self.env.fs_magic)(&p.data_dir) {
            Some(m) if LOCAL_FILESYSTEMS.contains(&m) => {}
            _ => return Err(CragError::unavailable()),
        }
        for (dir, mode) in [
            (&p.base, 0o755u32),
            (&p.public_dir, 0o755),
            (&p.private_dir, 0o700),
        ] {
            if create {
                use std::os::unix::fs::DirBuilderExt;
                match std::fs::DirBuilder::new().mode(mode).create(dir) {
                    Ok(()) => {
                        let fd = fsx::open_path(dir, fsx::DIR_FLAGS)?;
                        let st = fsx::fstat_fd(&fd)?;
                        if st.uid != self.env.uid {
                            return Err(CragError::unavailable());
                        }
                        let f = std::fs::File::from(fd);
                        use std::os::unix::fs::PermissionsExt;
                        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
                        f.sync_all()?;
                        fsx::sync_dir(dir.parent().unwrap_or(Path::new("/")))?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(CragError::io(&e)),
                }
            }
            if !fsx::exists(dir) {
                continue;
            }
            let st: Meta = fsx::lstat(dir)?;
            if !st.is_dir() || st.mode & 0o777 != mode || st.uid != self.env.uid {
                return Err(CragError::unavailable());
            }
        }
        Ok(())
    }

    /// `machineIdRaw(file, native)`.
    fn machine_id_raw(&self, file: &Path, native: bool) -> Option<String> {
        let resolved = if native {
            let r = std::fs::canonicalize(file).ok()?;
            self.check_parents(r.parent().unwrap_or(Path::new("/")))
                .ok()?;
            r
        } else {
            file.to_path_buf()
        };
        let owner = if self.sources.machine_id_files.is_some() {
            Owner::RootOrSelf
        } else {
            Owner::Uid(0)
        };
        let text = self.load(&resolved, None, 64, Some(owner)).ok()??;
        host_id::machine_id_from_text(&text)
    }

    /// `candidateRaws()`, evaluated in order (sampling stops lazily at the caller).
    pub(crate) fn candidate_raws(&self) -> Vec<Candidate<'_>> {
        let mut out: Vec<Candidate<'_>> = Vec::new();
        if let Some(files) = &self.sources.machine_id_files {
            for f in files {
                out.push((
                    "override",
                    Box::new(move |s: &Self| s.machine_id_raw(f, false)),
                ));
            }
            return out;
        }
        out.push((
            "mac",
            Box::new(|s: &Self| host_id::mac_device_raw(&s.sources.net_directory)),
        ));
        out.push((
            "dmi",
            Box::new(|s: &Self| host_id::dmi_device_raw(&s.sources.dmi_uuid_file)),
        ));
        if !fsx::exists(&self.sources.host_id_mount) && !self.sources.containerized {
            for f in &self.sources.native_machine_ids {
                out.push((
                    "machine-id",
                    Box::new(move |s: &Self| s.machine_id_raw(f, true)),
                ));
            }
        } else {
            out.push((
                "mount",
                Box::new(|s: &Self| s.machine_id_raw(&s.sources.host_id_mount, false)),
            ));
        }
        out.push((
            "cpu",
            Box::new(|s: &Self| host_id::cpu_device_raw(&s.sources.cpu_info_file)),
        ));
        out
    }

    fn sampled_sources(&self) -> Vec<(&'static str, String)> {
        self.candidate_raws()
            .into_iter()
            .filter_map(|(k, f)| f(self).map(|raw| (k, raw)))
            .collect()
    }

    /// `restoreRetiredIdentity()`: undo a v1.4.186 automatic retirement (`.legacy` only).
    pub fn restore_retired_identity(&self) -> CragResult<()> {
        let p = &self.paths;
        if !fsx::exists(&with_suffix(&p.host_file, ".legacy")) {
            return Ok(());
        }
        for file in p.identity_files() {
            let legacy = with_suffix(file, ".legacy");
            let r: std::io::Result<()> = (|| {
                if !fsx::exists(&legacy) {
                    return Ok(());
                }
                fsx::rm_force(file);
                std::fs::rename(&legacy, file)
            })();
            if r.is_err() && (file == &p.host_file || file == &p.key_file) {
                return Err(CragError::new("crag_subscription_storage_unavailable", 503));
            }
        }
        Ok(())
    }

    /// `readStoredUuid(hostId)`.
    fn read_stored_uuid(&self, host_id: &str) -> Option<String> {
        let stored = self
            .load(&self.paths.uuid_file, Some(0o644), 36, None)
            .ok()??;
        (normalize_device_uuid(&stored).as_deref() == Some(stored.as_str())
            && uuid_to_host_id(&stored).as_deref() == Some(host_id))
        .then_some(stored)
    }

    /// `backfillUuid(hostId, sources)`.
    fn backfill_uuid(&self, host_id: &str, sources: &[(&'static str, String)]) -> Option<String> {
        for (_, raw) in sources {
            if host_id_from_raw(raw) != host_id {
                continue;
            }
            let uuid = format_device_uuid(raw);
            let _ = fsx::publish(
                &self.env,
                &self.paths.uuid_file,
                uuid.as_bytes(),
                0o644,
                false,
            );
            return Some(uuid);
        }
        None
    }

    /// `deviceIdentity()` → `{ hostId, uuid, source }`. A stored identity wins.
    pub fn device_identity(&self) -> CragResult<DeviceIdentity> {
        if !self.env.linux {
            return Err(host_identity_unavailable());
        }
        let saved = (|| {
            self.storage(false)?;
            self.restore_retired_identity()?;
            self.load(&self.paths.host_file, Some(0o644), 64, None)
        })()
        .map_err(|_| CragError::new("crag_subscription_storage_unavailable", 503))?;
        if let Some(saved) = saved {
            if let Some(stored) = self.read_stored_uuid(&saved) {
                for (_, f) in self.candidate_raws() {
                    if f(self).is_some() {
                        return Ok(DeviceIdentity {
                            host_id: saved,
                            uuid: Some(stored),
                            source: "saved",
                        });
                    }
                }
                return Err(host_identity_unavailable());
            }
            let sources = self.sampled_sources();
            if sources.is_empty() {
                return Err(host_identity_unavailable());
            }
            let uuid = self.backfill_uuid(&saved, &sources);
            return Ok(DeviceIdentity {
                host_id: saved,
                uuid,
                source: "saved",
            });
        }
        // Lazily: the first sound source decides.
        for (kind, f) in self.candidate_raws() {
            if let Some(raw) = f(self) {
                return Ok(DeviceIdentity {
                    host_id: host_id_from_raw(&raw),
                    uuid: Some(format_device_uuid(&raw)),
                    source: kind,
                });
            }
        }
        Err(host_identity_unavailable())
    }

    /// `identity()`.
    pub fn identity(&self) -> CragResult<String> {
        Ok(self.device_identity()?.host_id)
    }

    /// `retireIdentity(suffix)`.
    pub fn retire_identity(&self, suffix: &str) -> CragResult<()> {
        let files = self.paths.identity_files();
        for file in &files[..5] {
            if let Err(e) = std::fs::rename(file, with_suffix(file, suffix)) {
                if !fsx::is_enoent(&e) {
                    return Err(CragError::new("crag_subscription_storage_unavailable", 503));
                }
            }
        }
        for file in &files[5..] {
            let _ = std::fs::rename(file, with_suffix(file, suffix));
        }
        Ok(())
    }

    /// `rebuildDeviceIdentity({ reason })`.
    pub fn rebuild_device_identity(&self, reason: &str) -> CragResult<DeviceIdentity> {
        if reason.is_empty() {
            return Err(CragError::unavailable());
        }
        self.storage(true)?;
        let previous = match self.load(&self.paths.host_file, Some(0o644), 64, None)? {
            Some(saved) => Some(saved),
            None => self.device_identity().ok().map(|id| id.host_id),
        };
        let mut picked: Option<(&'static str, String)> = None;
        let mut fallback: Option<(&'static str, String)> = None;
        for (kind, f) in self.candidate_raws() {
            let Some(raw) = f(self) else { continue };
            if fallback.is_none() {
                fallback = Some((kind, raw.clone()));
            }
            if previous
                .as_deref()
                .is_none_or(|p| host_id_from_raw(&raw) != p)
            {
                picked = Some((kind, raw));
                break;
            }
        }
        if picked.is_none() {
            if reason == "host_id_collision" {
                loop {
                    let generated = hex::encode(self.env.random_bytes(16));
                    if previous
                        .as_deref()
                        .is_none_or(|p| host_id_from_raw(&generated) != p)
                    {
                        picked = Some(("generated", generated));
                        break;
                    }
                }
            } else {
                picked = fallback;
            }
        }
        let Some((source, raw)) = picked else {
            return Err(host_identity_unavailable());
        };
        let uuid = format_device_uuid(&raw);
        let host_id = host_id_from_raw(&raw);
        for file in self.paths.identity_files() {
            fsx::rm_force(&with_suffix(file, ".legacy"));
        }
        self.retire_identity(".retired")?;
        fsx::publish(
            &self.env,
            &self.paths.host_file,
            host_id.as_bytes(),
            0o644,
            false,
        )?;
        fsx::publish(
            &self.env,
            &self.paths.uuid_file,
            uuid.as_bytes(),
            0o644,
            false,
        )?;
        let key = crate::js::b64url(&self.env.random_bytes(32));
        fsx::publish(
            &self.env,
            &self.paths.key_file,
            key.as_bytes(),
            0o600,
            false,
        )?;
        Ok(DeviceIdentity {
            host_id,
            uuid: Some(uuid),
            source,
        })
    }

    /// `optionalCredential(hostId)`.
    pub fn optional_credential(&self, host_id: &str) -> CragResult<Option<String>> {
        let prior = self.load(&self.paths.host_file, Some(0o644), 64, None)?;
        if prior.as_deref().is_some_and(|p| p != host_id) {
            return Ok(None);
        }
        let key = self.load(&self.paths.key_file, Some(0o600), 43, None)?;
        Ok(key.filter(|k| valid_voucher(&format!("CRAGR1.{k}"))))
    }

    /// `credential(hostId, initialize)`.
    pub fn credential(&self, host_id: &str, initialize: bool) -> CragResult<String> {
        let p = &self.paths;
        let prior = self.load(&p.host_file, Some(0o644), 64, None)?;
        if prior.as_deref().is_some_and(|x| x != host_id) {
            return Err(CragError::unavailable());
        }
        let mut key = self.load(&p.key_file, Some(0o600), 43, None)?;
        if key.is_none() {
            if !initialize
                || prior.is_some()
                || self
                    .load(&p.intent_file, Some(0o600), MAX_REDEEM_INTENT_BYTES, None)?
                    .is_some()
                || self
                    .load(&p.entitlement_file, Some(0o644), 8192, None)?
                    .is_some()
                || self.load(&p.marker, Some(0o644), 32, None)?.is_some()
            {
                return Err(CragError::unavailable());
            }
            let k = crate::js::b64url(&self.env.random_bytes(32));
            fsx::publish(&self.env, &p.key_file, k.as_bytes(), 0o600, true)?;
            key = Some(k);
        }
        let key = key.unwrap_or_default();
        if !valid_voucher(&format!("CRAGR1.{key}")) {
            return Err(CragError::unavailable());
        }
        if prior.is_none() {
            if !initialize {
                return Err(CragError::unavailable());
            }
            fsx::publish(&self.env, &p.host_file, host_id.as_bytes(), 0o644, true)?;
        }
        Ok(key)
    }

    pub fn host_file_present(&self) -> CragResult<bool> {
        Ok(self
            .load(&self.paths.host_file, Some(0o644), 64, None)?
            .is_some())
    }
    pub fn key_file_present(&self) -> CragResult<bool> {
        Ok(self
            .load(&self.paths.key_file, Some(0o600), 43, None)?
            .is_some())
    }
}

/// `{ hostId, uuid, source }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub host_id: String,
    pub uuid: Option<String>,
    pub source: &'static str,
}

pub fn host_identity_unavailable() -> CragError {
    CragError::new("crag_subscription_host_identity_unavailable", 503)
}

/// `validVoucher(code)`: `CRAGR1.` + 43 base64url chars that round-trip.
pub fn valid_voucher(code: &str) -> bool {
    let Some(body) = code.strip_prefix("CRAGR1.") else {
        return false;
    };
    body.len() == 43
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && crate::js::b64url(&crate::js::b64url_decode_lenient(body)) == body
}
