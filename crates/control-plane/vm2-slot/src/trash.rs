//! Lives at `vms/.slot-trash/` (same mount as `vms/`) so moves are atomic `rename(2)` without EXDEV.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::Arc;

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue};
use crate::jscompat_local::path as jspath;
use crate::jscompat_local::time::iso_from_ms;
use crate::util::{Clock, random_hex};
use crate::vm_file::is_valid_vm_id;

pub const TRASH_RETENTION_MS: i64 = 24 * 3600 * 1000;
/// Grace period before `maintain` purges unfinished entries that another process may still be committing.
pub const UNFINISHED_GRACE_MS: i64 = 30 * 60 * 1000;
pub const TRASH_DIR: &str = "vms/.slot-trash";
pub const LEGACY_TRASH_DIR: &str = "data/slot-trash";
pub const META_FILE: &str = "meta.json";
pub const RECORD_FILE: &str = "record.json";
pub const SLOT_SUBDIR: &str = "slot";
pub const PIN_SUBDIR: &str = "computer-spec";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrashReason {
    Delete,
    Reset,
}

impl TrashReason {
    pub fn as_str(self) -> &'static str {
        match self {
            TrashReason::Delete => "delete",
            TrashReason::Reset => "reset",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrashArea {
    Current,
    Legacy,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TrashEntry {
    pub entry: String,
    pub slot_id: String,
    pub reason: String,
    pub trashed_at_ms: i64,
    pub expires_at_ms: i64,
    pub bytes: u64,
    pub had_record: bool,
    pub had_dir: bool,
    pub actor: String,
}

impl TrashEntry {
    pub(crate) fn to_json(&self) -> JsObject {
        let mut o = JsObject::new();
        o.set("schema", "vm2-slot-trash/1");
        o.set("entry", self.entry.clone());
        o.set("slot_id", self.slot_id.clone());
        o.set("reason", self.reason.clone());
        o.set("trashed_at", iso_from_ms(self.trashed_at_ms));
        o.set("trashed_at_ms", self.trashed_at_ms as f64);
        o.set("expires_at", iso_from_ms(self.expires_at_ms));
        o.set("expires_at_ms", self.expires_at_ms as f64);
        o.set("bytes", self.bytes as f64);
        o.set("had_record", self.had_record);
        o.set("had_dir", self.had_dir);
        o.set("actor", self.actor.clone());
        o
    }

    fn from_json(entry: &str, v: &JsValue) -> Option<Self> {
        let num = |k: &str| v.get(k).and_then(JsValue::as_f64);
        let st = |k: &str| v.get(k).and_then(JsValue::as_str).map(str::to_string);
        Some(Self {
            entry: entry.to_string(),
            slot_id: st("slot_id")?,
            reason: st("reason")?,
            trashed_at_ms: num("trashed_at_ms")? as i64,
            expires_at_ms: num("expires_at_ms")? as i64,
            bytes: num("bytes").unwrap_or(0.0) as u64,
            had_record: v
                .get("had_record")
                .and_then(JsValue::as_bool)
                .unwrap_or(false),
            had_dir: v.get("had_dir").and_then(JsValue::as_bool).unwrap_or(false),
            actor: st("actor").unwrap_or_default(),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub area: TrashArea,
    pub name: String,
    pub meta: Option<TrashEntry>,
    pub meta_only: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum TrashError {
    #[error("invalid slot id: {0:?}")]
    InvalidId(String),
    #[error("slot {0} has neither a record nor a directory")]
    NothingToTrash(String),
    #[error("trash entry not found: {0}")]
    NoSuchEntry(String),
    #[error("slot id {0} is in use; delete or rename the current slot first")]
    SlotIdTaken(String),
    #[error("trash entry {0} is damaged")]
    Damaged(String),
    #[error("recycle bin {bin} is on another filesystem than {slot}; nothing was moved")]
    CrossDevice { bin: String, slot: String },
    #[error("moving {what} into the recycle bin failed ({source}); nothing was moved")]
    MoveFailed {
        what: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "moving {what} into the recycle bin failed ({source}); rollback failed ({rollback}); {left}"
    )]
    RollbackFailed {
        what: &'static str,
        source: std::io::Error,
        rollback: std::io::Error,
        left: String,
    },
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug)]
pub struct Prepared {
    pub meta: TrashEntry,
    reason: TrashReason,
    entry_dir: String,
    record: String,
    dir: String,
}

impl Prepared {
    pub fn entry(&self) -> &TrashEntry {
        &self.meta
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Maintenance {
    pub rolled_back: Vec<String>,
    pub migrated: Vec<String>,
    pub purged: Vec<String>,
    pub failed: Vec<String>,
}

/// Fixed stripe count keeps entry lock memory O(1) regardless of swept/missing entry names.
const ENTRY_LOCK_STRIPES: usize = 64;

fn entry_lock_stripe(entry: &str) -> usize {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in entry.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    (h as usize) % ENTRY_LOCK_STRIPES
}

pub struct SlotTrash {
    project_root: String,
    clock: Arc<dyn Clock>,
    /// Entries between `prepare` and `commit`/`abandon`; `maintain` skips them while teardown runs.
    in_flight: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// Hash-striped locks coordinating restore against concurrent `maintain`/`purge` sweeps.
    entry_locks: Vec<std::sync::Mutex<()>>,
    pinned_specs: Option<std::path::PathBuf>,
}

fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_dir() {
        fs::read_dir(path)
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| dir_size(&e.path())).sum())
            .unwrap_or(0)
    } else {
        // Allocated blocks so sparse qcow2/ext4 images count actual disk usage.
        meta.blocks() * 512
    }
}

fn write_private(path: &str, body: &str) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(body.as_bytes())?;
    f.sync_all()
}

fn sync_dir(path: &str) {
    if let Ok(f) = fs::File::open(path) {
        let _ = f.sync_all();
    }
}

fn device_of(path: &str) -> std::io::Result<u64> {
    fs::symlink_metadata(path).map(|m| m.dev())
}

fn is_exdev(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::EXDEV)
}

/// Probe with a real `rename(2)` rather than `st_dev`: separate bind mounts of the same
/// disk (e.g. `vms/` and `data/`) share `st_dev` yet still fail rename with EXDEV.
fn probe_rename(from_dir: &str, to_dir: &str) -> std::io::Result<()> {
    let name = format!(
        ".slot-trash-probe.{}.{}",
        std::process::id(),
        random_hex(4)?
    );
    let src = jspath::join(&[from_dir, &name]);
    let dst = jspath::join(&[to_dir, &name]);
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&src)?;
    let r = fs::rename(&src, &dst);
    let _ = fs::remove_file(&src);
    let _ = fs::remove_file(&dst);
    r
}

fn valid_entry_name(entry: &str) -> bool {
    !entry.is_empty()
        && !entry.starts_with('.')
        && !entry.contains('/')
        && entry != ".."
        && entry
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
}

impl SlotTrash {
    pub fn new(project_root: impl Into<String>, clock: Arc<dyn Clock>) -> Self {
        Self {
            project_root: project_root.into(),
            clock,
            in_flight: std::sync::Mutex::default(),
            entry_locks: (0..ENTRY_LOCK_STRIPES)
                .map(|_| std::sync::Mutex::new(()))
                .collect(),
            pinned_specs: None,
        }
    }

    fn lock_entry(&self, entry: &str) -> std::sync::MutexGuard<'_, ()> {
        self.entry_locks[entry_lock_stripe(entry)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn set_in_flight(&self, entry: &str, on: bool) {
        let mut s = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if on {
            s.insert(entry.to_string());
        } else {
            s.remove(entry);
        }
    }

    fn is_in_flight(&self, entry: &str) -> bool {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(entry)
    }

    pub fn with_pinned_specs(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.pinned_specs = Some(root.into());
        self
    }

    fn spec_store(&self) -> Option<crate::identity::custom_spec::ComputerSpecStore> {
        self.pinned_specs
            .as_ref()
            .map(|r| crate::identity::custom_spec::ComputerSpecStore::new(r.clone()))
    }

    pub fn trash_dir(&self) -> String {
        jspath::join(&[&self.project_root, TRASH_DIR])
    }

    pub fn legacy_trash_dir(&self) -> String {
        jspath::join(&[&self.project_root, LEGACY_TRASH_DIR])
    }

    fn area_dir(&self, area: TrashArea) -> String {
        match area {
            TrashArea::Current => self.trash_dir(),
            TrashArea::Legacy => self.legacy_trash_dir(),
        }
    }

    fn vms_dir(&self) -> String {
        jspath::join(&[&self.project_root, "vms"])
    }

    fn vm_record(&self, id: &str) -> String {
        jspath::join(&[&self.project_root, "vms", &format!("{id}.json")])
    }

    fn vm_dir(&self, id: &str) -> String {
        jspath::join(&[&self.project_root, "vms", id])
    }

    fn ensure_trash_dir(&self) -> std::io::Result<String> {
        let dir = self.trash_dir();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        Ok(dir)
    }

    pub fn entry_path(&self, entry: &str) -> Option<String> {
        if !valid_entry_name(entry) {
            return None;
        }
        [TrashArea::Current, TrashArea::Legacy]
            .into_iter()
            .map(|a| jspath::join(&[&self.area_dir(a), entry]))
            .find(|p| Path::new(p).is_dir())
    }

    pub fn prepare(
        &self,
        slot_id: &str,
        reason: TrashReason,
        actor: &str,
    ) -> Result<Prepared, TrashError> {
        if !is_valid_vm_id(slot_id) {
            return Err(TrashError::InvalidId(slot_id.into()));
        }
        let record = self.vm_record(slot_id);
        let dir = self.vm_dir(slot_id);
        let had_record = Path::new(&record).is_file();
        let had_dir = Path::new(&dir).is_dir();
        if !had_record && !had_dir {
            return Err(TrashError::NothingToTrash(slot_id.into()));
        }
        let base = self.ensure_trash_dir()?;
        let bin_dev = device_of(&base)?;
        for (present, path) in [(had_record, &record), (had_dir, &dir)] {
            if present && device_of(path)? != bin_dev {
                return Err(TrashError::CrossDevice {
                    bin: base.clone(),
                    slot: path.clone(),
                });
            }
        }
        let now = self.clock.now_ms();
        let entry = format!("{slot_id}.{now}.{}", random_hex(4)?);
        let entry_dir = jspath::join(&[&base, &entry]);
        self.set_in_flight(&entry, true);
        if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&entry_dir) {
            self.set_in_flight(&entry, false);
            return Err(e.into());
        }
        match self.prepare_entry(&entry_dir, &entry, slot_id, reason, actor, now) {
            Ok(meta) => Ok(Prepared {
                meta,
                reason,
                entry_dir,
                record,
                dir,
            }),
            Err(e) => {
                let _ = fs::remove_dir_all(&entry_dir);
                self.set_in_flight(&entry, false);
                Err(e)
            }
        }
    }

    fn prepare_entry(
        &self,
        entry_dir: &str,
        entry: &str,
        slot_id: &str,
        reason: TrashReason,
        actor: &str,
        now: i64,
    ) -> Result<TrashEntry, TrashError> {
        let record = self.vm_record(slot_id);
        let dir = self.vm_dir(slot_id);
        let had_record = Path::new(&record).is_file();
        let had_dir = Path::new(&dir).is_dir();
        let vms = self.vms_dir();
        probe_rename(&vms, entry_dir).map_err(|e| {
            if is_exdev(&e) {
                TrashError::CrossDevice {
                    bin: entry_dir.to_string(),
                    slot: vms.clone(),
                }
            } else {
                TrashError::Io(e)
            }
        })?;
        let bytes = if had_dir {
            dir_size(Path::new(&dir))
        } else {
            0
        } + if had_record {
            fs::metadata(&record).map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };
        let meta = TrashEntry {
            entry: entry.to_string(),
            slot_id: slot_id.to_string(),
            reason: reason.as_str().into(),
            trashed_at_ms: now,
            expires_at_ms: now + TRASH_RETENTION_MS,
            bytes,
            had_record,
            had_dir,
            actor: actor.to_string(),
        };
        // Write metadata first so a crash after this leaves a listable, purgeable entry.
        write_private(
            &jspath::join(&[entry_dir, META_FILE]),
            &jsjson::stringify_pretty(&JsValue::Object(meta.to_json())),
        )?;
        Ok(meta)
    }

    pub fn abandon(&self, p: Prepared) {
        let _ = fs::remove_dir_all(&p.entry_dir);
        self.set_in_flight(&p.meta.entry, false);
    }

    /// Delete moves `slot/` before `record.json` so the slot appears present until the final rename.
    pub fn commit(&self, p: Prepared) -> Result<TrashEntry, TrashError> {
        let r = self.copy_pin(&p).and_then(|()| self.commit_moves(&p));
        if r.is_ok() && p.reason == TrashReason::Delete {
            if let Some(store) = self.spec_store() {
                store.forget_slot_pin(&p.meta.slot_id);
            }
        }
        if r.is_err() {
            let _ = fs::remove_dir_all(jspath::join(&[&p.entry_dir, PIN_SUBDIR]));
        }
        self.set_in_flight(&p.meta.entry, false);
        r.map(|()| p.meta)
    }

    fn copy_pin(&self, p: &Prepared) -> Result<(), TrashError> {
        let Some(store) = self.spec_store() else {
            return Ok(());
        };
        let dest = jspath::join(&[&p.entry_dir, PIN_SUBDIR]);
        match store.export_slot_pin(&p.meta.slot_id, Path::new(&dest)) {
            Ok(_) => {
                sync_dir(&p.entry_dir);
                Ok(())
            }
            Err(source) => {
                let _ = fs::remove_dir_all(&p.entry_dir);
                Err(TrashError::MoveFailed {
                    what: "the pinned computer spec",
                    source,
                })
            }
        }
    }

    fn commit_moves(&self, p: &Prepared) -> Result<(), TrashError> {
        let rec_dest = jspath::join(&[&p.entry_dir, RECORD_FILE]);
        let slot_dest = jspath::join(&[&p.entry_dir, SLOT_SUBDIR]);
        let mut moved_dir = false;
        let fail = |what: &'static str, source: std::io::Error, moved_dir: bool| {
            let rollback = if moved_dir {
                fs::rename(&slot_dest, &p.dir).err()
            } else {
                None
            };
            match rollback {
                None => {
                    let _ = fs::remove_dir_all(&p.entry_dir);
                    TrashError::MoveFailed { what, source }
                }
                Some(rb) => TrashError::RollbackFailed {
                    what,
                    source,
                    rollback: rb,
                    left: format!("the slot directory is in {slot_dest}"),
                },
            }
        };
        if p.meta.had_dir {
            if let Err(e) = fs::rename(&p.dir, &slot_dest) {
                return Err(fail("the slot directory", e, false));
            }
            moved_dir = true;
        }
        if p.meta.had_record {
            let r = match p.reason {
                TrashReason::Delete => fs::rename(&p.record, &rec_dest),
                TrashReason::Reset => fs::copy(&p.record, &rec_dest).map(|_| ()),
            };
            if let Err(e) = r {
                return Err(fail("the slot record", e, moved_dir));
            }
        }
        sync_dir(&self.vms_dir());
        sync_dir(&p.entry_dir);
        Ok(())
    }

    pub fn trash(
        &self,
        slot_id: &str,
        reason: TrashReason,
        actor: &str,
    ) -> Result<TrashEntry, TrashError> {
        let p = self.prepare(slot_id, reason, actor)?;
        self.commit(p)
    }

    fn list_area(&self, area: TrashArea) -> Result<Vec<Listed>, TrashError> {
        let dir = self.area_dir(area);
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        Ok(rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| valid_entry_name(name))
            .map(|name| {
                let path = jspath::join(&[&dir, &name]);
                let meta = fs::read_to_string(jspath::join(&[&path, META_FILE]))
                    .ok()
                    .and_then(|t| jsjson::parse(&t).ok())
                    .and_then(|v| TrashEntry::from_json(&name, &v));
                let meta_only = fs::symlink_metadata(jspath::join(&[&path, RECORD_FILE])).is_err()
                    && fs::symlink_metadata(jspath::join(&[&path, SLOT_SUBDIR])).is_err();
                Listed {
                    area,
                    name,
                    meta,
                    meta_only,
                }
            })
            .collect())
    }

    pub fn list_all(&self) -> Result<Vec<Listed>, TrashError> {
        let mut out = self.list_area(TrashArea::Current)?;
        out.extend(self.list_area(TrashArea::Legacy).unwrap_or_default());
        out.sort_by_key(|l| {
            (
                l.meta.as_ref().map_or(i64::MIN, |m| m.trashed_at_ms),
                l.name.clone(),
            )
        });
        Ok(out)
    }

    pub fn list(&self) -> Result<Vec<(String, Option<TrashEntry>)>, TrashError> {
        Ok(self
            .list_all()?
            .into_iter()
            .map(|l| (l.name, l.meta))
            .collect())
    }

    fn snapshot_entry_locked(&self, entry: &str) -> Result<Listed, TrashError> {
        if !valid_entry_name(entry) {
            return Err(TrashError::NoSuchEntry(entry.into()));
        }
        for area in [TrashArea::Current, TrashArea::Legacy] {
            let path = jspath::join(&[&self.area_dir(area), entry]);
            match fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() => {
                    let meta = fs::read_to_string(jspath::join(&[&path, META_FILE]))
                        .ok()
                        .and_then(|t| jsjson::parse(&t).ok())
                        .and_then(|v| TrashEntry::from_json(entry, &v));
                    let meta_only = fs::symlink_metadata(jspath::join(&[&path, RECORD_FILE]))
                        .is_err()
                        && fs::symlink_metadata(jspath::join(&[&path, SLOT_SUBDIR])).is_err();
                    return Ok(Listed {
                        area,
                        name: entry.to_owned(),
                        meta,
                        meta_only,
                    });
                }
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(TrashError::NoSuchEntry(entry.into()))
    }

    /// `pub(crate)` so callers go through `SlotLifecycle::restore_from_trash` with the owning `SlotExecutor`.
    pub(crate) async fn restore_with_executor(
        &self,
        entry: &str,
        exec: &crate::executor::SlotExecutor,
    ) -> Result<TrashEntry, TrashError> {
        // Release entry lock before awaiting `exec.acquire_exclusive` to avoid deadlock, then revalidate.
        let (expected_slot_id, expected_trashed_at_ms, expected_area) = {
            let _snap_guard = self.lock_entry(entry);
            let listed = self.snapshot_entry_locked(entry)?;
            let meta = listed
                .meta
                .ok_or_else(|| TrashError::Damaged(listed.name.clone()))?;
            if !is_valid_vm_id(&meta.slot_id) || listed.meta_only {
                return Err(TrashError::Damaged(listed.name));
            }
            (meta.slot_id, meta.trashed_at_ms, listed.area)
        };
        let _guard = exec
            .acquire_exclusive(&expected_slot_id)
            .await
            .map_err(|e| {
                TrashError::Io(std::io::Error::other(format!(
                    "slot executor unavailable for {expected_slot_id}: {e}"
                )))
            })?;
        // Hold entry lock across restore so `maintain`/`purge` cannot remove the entry mid-rename.
        let _entry_guard = self.lock_entry(entry);
        self.restore_unlocked(
            entry,
            Some((&expected_slot_id, expected_trashed_at_ms, expected_area)),
        )
    }

    #[cfg(test)]
    pub(crate) fn restore(&self, entry: &str) -> Result<TrashEntry, TrashError> {
        self.restore_unlocked(entry, None)
    }

    fn restore_unlocked(
        &self,
        entry: &str,
        expected: Option<(&str, i64, TrashArea)>,
    ) -> Result<TrashEntry, TrashError> {
        let listed = self.snapshot_entry_locked(entry)?;
        let name = listed.name.clone();
        let meta = listed
            .meta
            .ok_or_else(|| TrashError::Damaged(name.clone()))?;
        if !is_valid_vm_id(&meta.slot_id) || listed.meta_only {
            return Err(TrashError::Damaged(name));
        }
        if let Some((exp_slot, exp_ts, exp_area)) = expected
            && (meta.slot_id != exp_slot || meta.trashed_at_ms != exp_ts || listed.area != exp_area)
        {
            return Err(TrashError::Damaged(name));
        }
        let record = self.vm_record(&meta.slot_id);
        let dir = self.vm_dir(&meta.slot_id);
        if Path::new(&record).exists() || Path::new(&dir).exists() {
            return Err(TrashError::SlotIdTaken(meta.slot_id.clone()));
        }
        let entry_dir = jspath::join(&[&self.area_dir(listed.area), &name]);
        let slot_src = jspath::join(&[&entry_dir, SLOT_SUBDIR]);
        let rec_src = jspath::join(&[&entry_dir, RECORD_FILE]);
        let vms = self.vms_dir();
        fs::create_dir_all(&vms)?;
        let cross = |e: std::io::Error| {
            if is_exdev(&e) {
                TrashError::CrossDevice {
                    bin: entry_dir.clone(),
                    slot: vms.clone(),
                }
            } else {
                TrashError::Io(e)
            }
        };
        if device_of(&entry_dir)? != device_of(&vms)? {
            return Err(cross(std::io::Error::from_raw_os_error(libc::EXDEV)));
        }
        let (pinned, remote_record) =
            self.restore_pin(&name, &entry_dir, &rec_src, &meta.slot_id)?;
        let unpin = || {
            if pinned {
                if let Some(store) = self.spec_store() {
                    store.forget_slot_pin(&meta.slot_id);
                }
            }
        };
        let has_dir = Path::new(&slot_src).is_dir();
        if has_dir {
            if let Err(e) = fs::rename(&slot_src, &dir) {
                unpin();
                return Err(cross(e));
            }
        }
        // Restore record last so the slot only becomes visible once its files and pin are back.
        let publish = if let Some(mut vm) = remote_record {
            // Publish new generation atomically so backup stays retryable until durable in live tree.
            vm.set(
                "slot_generation",
                crate::lifecycle::remove::fresh_slot_generation(),
            );
            crate::vm_file::write_atomic_text(
                &record,
                &jsjson::stringify_pretty(&JsValue::Object(vm)),
                Some(0o600),
            )
        } else if Path::new(&rec_src).is_file() {
            fs::rename(&rec_src, &record)
        } else {
            Ok(())
        };
        if let Err(e) = publish {
            if has_dir {
                let _ = fs::rename(&dir, &slot_src);
            }
            unpin();
            return Err(cross(e));
        }
        sync_dir(&vms);
        fs::remove_dir_all(&entry_dir)?;
        Ok(meta)
    }

    fn restore_pin(
        &self,
        name: &str,
        entry_dir: &str,
        rec_src: &str,
        slot_id: &str,
    ) -> Result<(bool, Option<JsObject>), TrashError> {
        let damaged = || TrashError::Damaged(name.to_string());
        // Refuse symlinks (`symlink_metadata`): a dangling `record.json` link is damage, not absent.
        let present = |path: &str, want_file: bool| match fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err(damaged()),
            Ok(m) if m.file_type().is_symlink() => Err(damaged()),
            Ok(m) if (want_file && m.is_file()) || (!want_file && m.is_dir()) => Ok(true),
            Ok(_) => Err(damaged()),
        };
        let pin_src = jspath::join(&[entry_dir, PIN_SUBDIR]);
        let has_record = present(rec_src, true)?;
        present(&jspath::join(&[entry_dir, SLOT_SUBDIR]), false)?;
        let has_copy = present(&pin_src, false)?;
        // Unparseable `record.json` is damage; refuse restore rather than dropping its pin check.
        let record = if has_record {
            match fs::read_to_string(rec_src).map(|t| jsjson::parse(&t)) {
                Ok(Ok(JsValue::Object(v))) => Some(v),
                _ => return Err(damaged()),
            }
        } else {
            None
        };
        let snap = record
            .as_ref()
            .and_then(|v| v.get("computer_spec_snapshot").cloned());
        let remote = record.filter(|v| v.get("node_id").is_some_and(JsValue::truthy));
        let Some(store) = self.spec_store() else {
            return Ok((false, remote));
        };
        let file = snap
            .as_ref()
            .and_then(|s| s.get("file"))
            .and_then(JsValue::as_str)
            .map(str::to_string);
        let Some(file) = file else {
            return Ok((false, remote));
        };
        if !has_copy {
            return Err(damaged());
        }
        let sha = snap
            .as_ref()
            .and_then(|s| s.get("sha256"))
            .and_then(JsValue::as_str)
            .unwrap_or("")
            .to_string();
        store
            .import_slot_pin(slot_id, Path::new(&pin_src), &file, &sha)
            .map_err(|_| TrashError::Damaged(name.to_string()))?;
        Ok((true, remote))
    }

    fn mtime_ms(path: &str) -> Option<i64> {
        fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
    }

    fn expired(&self, l: &Listed, now: i64) -> bool {
        match &l.meta {
            Some(m) => m.expires_at_ms <= now,
            None => Self::mtime_ms(&jspath::join(&[&self.area_dir(l.area), &l.name]))
                .is_some_and(|ms| ms + TRASH_RETENTION_MS <= now),
        }
    }

    pub fn purge_expired(&self) -> Result<Vec<String>, TrashError> {
        let now = self.clock.now_ms();
        let mut purged = Vec::new();
        for l in self.list_all()? {
            let _entry_guard = self.lock_entry(&l.name);
            let path = jspath::join(&[&self.area_dir(l.area), &l.name]);
            if !Path::new(&path).exists() {
                continue;
            }
            if l.area == TrashArea::Current && self.is_in_flight(&l.name) {
                continue;
            }
            if self.expired(&l, now) {
                match fs::remove_dir_all(&path) {
                    Ok(()) => purged.push(l.name),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(purged)
    }

    fn interrupted_commit(&self, l: &Listed) -> Option<String> {
        let m = l.meta.as_ref()?;
        if l.area != TrashArea::Current || !m.had_record || !is_valid_vm_id(&m.slot_id) {
            return None;
        }
        let path = jspath::join(&[&self.trash_dir(), &l.name]);
        let slot_in =
            fs::symlink_metadata(jspath::join(&[&path, SLOT_SUBDIR])).is_ok_and(|s| s.is_dir());
        let rec_in = fs::symlink_metadata(jspath::join(&[&path, RECORD_FILE])).is_ok();
        (slot_in
            && !rec_in
            && Path::new(&self.vm_record(&m.slot_id)).is_file()
            && fs::symlink_metadata(self.vm_dir(&m.slot_id)).is_err())
        .then(|| m.slot_id.clone())
    }

    pub fn maintain(&self) -> Maintenance {
        let now = self.clock.now_ms();
        let mut out = Maintenance::default();
        let listed = match self.list_all() {
            Ok(l) => l,
            Err(e) => {
                out.failed.push(format!("list: {e}"));
                return out;
            }
        };
        let tag = |l: &Listed| match l.area {
            TrashArea::Current => format!("vms/.slot-trash/{}", l.name),
            TrashArea::Legacy => format!("data/slot-trash/{}", l.name),
        };
        let mut legacy_mount: Option<bool> = None;
        for l in listed {
            let _entry_guard = self.lock_entry(&l.name);
            let path = jspath::join(&[&self.area_dir(l.area), &l.name]);
            if !Path::new(&path).exists() {
                continue;
            }
            if l.area == TrashArea::Current && self.is_in_flight(&l.name) {
                continue;
            }
            let young = l.area == TrashArea::Current
                && l.meta
                    .as_ref()
                    .is_some_and(|m| now - m.trashed_at_ms < UNFINISHED_GRACE_MS);
            if young && (l.meta_only || self.interrupted_commit(&l).is_some()) {
                continue;
            }
            if let Some(id) = self.interrupted_commit(&l) {
                let r = fs::rename(jspath::join(&[&path, SLOT_SUBDIR]), self.vm_dir(&id))
                    .and_then(|()| fs::remove_dir_all(&path));
                match r {
                    Ok(()) => out.rolled_back.push(id),
                    Err(e) => out.failed.push(format!("{}: rollback: {e}", tag(&l))),
                }
                continue;
            }
            if l.meta_only || self.expired(&l, now) {
                match fs::remove_dir_all(&path) {
                    Ok(()) => out.purged.push(tag(&l)),
                    Err(e) => out.failed.push(format!("{}: {e}", tag(&l))),
                }
                continue;
            }
            if l.area == TrashArea::Legacy {
                // Probe via rename, not `st_dev` (separate bind mounts on one disk share `st_dev`).
                let same = *legacy_mount.get_or_insert_with(|| {
                    self.ensure_trash_dir()
                        .and_then(|bin| probe_rename(&self.legacy_trash_dir(), &bin))
                        .is_ok()
                });
                if same {
                    let dest = jspath::join(&[&self.trash_dir(), &l.name]);
                    if Path::new(&dest).exists() {
                        out.failed.push(format!("{}: {dest} exists", tag(&l)));
                        continue;
                    }
                    match fs::rename(&path, &dest) {
                        Ok(()) => out.migrated.push(l.name.clone()),
                        Err(e) => out.failed.push(format!("{}: {e}", tag(&l))),
                    }
                }
            }
        }
        let legacy = self.legacy_trash_dir();
        if fs::read_dir(&legacy).is_ok_and(|mut rd| rd.next().is_none()) {
            let _ = fs::remove_dir(&legacy);
        }
        out
    }

    pub fn deleted_ids_without_record(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .list_all()
            .unwrap_or_default()
            .into_iter()
            .filter(|l| !l.meta_only)
            .filter_map(|l| l.meta)
            .filter(|m| m.reason == TrashReason::Delete.as_str() && is_valid_vm_id(&m.slot_id))
            .filter(|m| {
                fs::symlink_metadata(self.vm_record(&m.slot_id)).is_err()
                    && fs::symlink_metadata(self.vm_dir(&m.slot_id)).is_err()
            })
            .map(|m| m.slot_id)
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    pub fn purge(&self, entry: &str) -> Result<(), TrashError> {
        let _entry_guard = self.lock_entry(entry);
        let path = self
            .entry_path(entry)
            .ok_or_else(|| TrashError::NoSuchEntry(entry.into()))?;
        fs::remove_dir_all(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod p2_1_trash_executor_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    #[tokio::test]
    async fn restore_remote_slot_publishes_fresh_generation() {
        let tmp = std::env::temp_dir().join(format!("vm2-restore-{}", random_hex(8).unwrap()));
        let vms = tmp.join("vms");
        fs::create_dir_all(vms.join("vm-restore")).unwrap();
        let record = vms.join("vm-restore.json");
        fs::write(
            &record,
            r#"{"id":"vm-restore","node_id":"node","slot_generation":"G1","created_at":"old"}"#,
        )
        .unwrap();
        let trash = SlotTrash::new(tmp.to_string_lossy(), Arc::new(crate::util::SystemClock));
        let archived = trash
            .trash("vm-restore", TrashReason::Delete, "test")
            .unwrap();
        trash
            .restore_with_executor(&archived.entry, &crate::executor::SlotExecutor::new())
            .await
            .unwrap();
        let restored = jsjson::parse(&fs::read_to_string(record).unwrap()).unwrap();
        assert!(
            restored
                .get("slot_generation")
                .and_then(JsValue::as_str)
                .is_some_and(|g| !g.is_empty() && g != "G1")
        );
        assert_eq!(
            restored.get("created_at").and_then(JsValue::as_str),
            Some("old")
        );
        fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn p2_1_restore_with_executor_revalidates_entry_identity_after_lock() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-trash-p21-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = tmp.to_string_lossy().into_owned();
        let vms = tmp.join("vms");
        fs::create_dir_all(&vms).unwrap();
        let trash = Arc::new(SlotTrash::new(
            root.clone(),
            Arc::new(crate::util::SystemClock),
        ));
        let exec = Arc::new(crate::executor::SlotExecutor::new());

        let entry_name = "vm-tr-1.1700000000000.abcd";
        let entry_dir = PathBuf::from(trash.trash_dir()).join(entry_name);
        fs::create_dir_all(entry_dir.join(SLOT_SUBDIR)).unwrap();
        fs::write(
            entry_dir.join(RECORD_FILE),
            r#"{"id":"vm-tr-1","name":"restorable"}"#,
        )
        .unwrap();
        let meta1 = TrashEntry {
            entry: entry_name.into(),
            slot_id: "vm-tr-1".into(),
            reason: TrashReason::Delete.as_str().into(),
            trashed_at_ms: 1_700_000_000_000,
            expires_at_ms: 1_700_000_000_000 + TRASH_RETENTION_MS,
            bytes: 32,
            had_record: true,
            had_dir: true,
            actor: "op".into(),
        };
        fs::write(
            entry_dir.join(META_FILE),
            jsjson::stringify_pretty(&JsValue::Object(meta1.to_json())),
        )
        .unwrap();

        let hold = exec.acquire_exclusive("vm-tr-1").await.unwrap();
        let t_clone = Arc::clone(&trash);
        let e_clone = Arc::clone(&exec);
        let task =
            tokio::spawn(async move { t_clone.restore_with_executor(entry_name, &e_clone).await });
        tokio::task::yield_now().await;
        assert!(
            !task.is_finished(),
            "restore_with_executor must wait on shared SlotExecutor"
        );

        let meta2 = TrashEntry {
            entry: entry_name.into(),
            slot_id: "vm-tr-1".into(),
            reason: TrashReason::Delete.as_str().into(),
            trashed_at_ms: 1_700_086_400_000,
            expires_at_ms: 1_700_086_400_000 + TRASH_RETENTION_MS,
            bytes: 32,
            had_record: true,
            had_dir: true,
            actor: "op".into(),
        };
        fs::write(
            entry_dir.join(META_FILE),
            jsjson::stringify_pretty(&JsValue::Object(meta2.to_json())),
        )
        .unwrap();
        drop(hold);

        let err = task
            .await
            .unwrap()
            .expect_err("swapped trash entry identity after lock acquisition must fail closed");
        assert!(
            matches!(err, TrashError::Damaged(_)),
            "expected TrashError::Damaged on generation swap, got {err:?}"
        );
        assert!(
            !vms.join("vm-tr-1.json").exists(),
            "swapped trash entry must NOT be restored to vms/"
        );

        let exp_entry = "vm-tr-exp.1000.beef";
        let exp_dir = PathBuf::from(trash.trash_dir()).join(exp_entry);
        fs::create_dir_all(exp_dir.join(SLOT_SUBDIR)).unwrap();
        fs::write(exp_dir.join(SLOT_SUBDIR).join("marker.txt"), "intact").unwrap();
        fs::write(
            exp_dir.join(RECORD_FILE),
            r#"{"id":"vm-tr-exp","name":"expired-but-restorable"}"#,
        )
        .unwrap();
        let exp_meta = TrashEntry {
            entry: exp_entry.into(),
            slot_id: "vm-tr-exp".into(),
            reason: TrashReason::Delete.as_str().into(),
            trashed_at_ms: 1_000,
            expires_at_ms: 2_000, // already expired relative to SystemClock!
            bytes: 32,
            had_record: true,
            had_dir: true,
            actor: "op".into(),
        };
        fs::write(
            exp_dir.join(META_FILE),
            jsjson::stringify_pretty(&JsValue::Object(exp_meta.to_json())),
        )
        .unwrap();

        let guard = trash.lock_entry(exp_entry);
        let t_maint = Arc::clone(&trash);
        let maint_handle = std::thread::spawn(move || t_maint.maintain());
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert!(
            !maint_handle.is_finished(),
            "P2-1: maintain() must coordinate on the same per-entry lock as restore"
        );
        drop(guard);
        let maint_res = maint_handle.join().unwrap();
        assert!(maint_res.failed.is_empty());

        for k in 0..256 {
            let _ = trash.purge(&format!("missing-entry-{k}.1000.aaaa"));
        }
        assert_eq!(trash.entry_locks.len(), ENTRY_LOCK_STRIPES);

        let exp2 = "vm-tr-exp2.1000.cafe";
        let exp2_dir = PathBuf::from(trash.trash_dir()).join(exp2);
        fs::create_dir_all(exp2_dir.join(SLOT_SUBDIR)).unwrap();
        fs::write(exp2_dir.join(SLOT_SUBDIR).join("marker.txt"), "intact").unwrap();
        fs::write(exp2_dir.join(RECORD_FILE), r#"{"id":"vm-tr-exp2"}"#).unwrap();
        let exp2_meta = TrashEntry {
            entry: exp2.into(),
            slot_id: "vm-tr-exp2".into(),
            reason: TrashReason::Delete.as_str().into(),
            trashed_at_ms: 1_000,
            expires_at_ms: 2_000,
            bytes: 16,
            had_record: true,
            had_dir: true,
            actor: "op".into(),
        };
        fs::write(
            exp2_dir.join(META_FILE),
            jsjson::stringify_pretty(&JsValue::Object(exp2_meta.to_json())),
        )
        .unwrap();
        let guard2 = trash.lock_entry(exp2);
        let t_pe = Arc::clone(&trash);
        let pe_handle = std::thread::spawn(move || t_pe.purge_expired());
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(
            !pe_handle.is_finished(),
            "P2-2/N6: purge_expired() must coordinate on the entry stripe lock"
        );
        fs::remove_dir_all(&exp2_dir).unwrap();
        drop(guard2);
        let _ = pe_handle.join().unwrap().unwrap();
        let res_after_purge = trash.restore_with_executor(exp2, &exec).await;
        assert!(
            matches!(res_after_purge, Err(TrashError::NoSuchEntry(_))),
            "P2-2/N6: restore after maintenance wins must return NoSuchEntry, never Damaged: {res_after_purge:?}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
