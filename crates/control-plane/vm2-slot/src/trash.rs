//! Slot recycle bin (user decision U3, 12-10): delete and reset move the
//! slot's files into a recycle area and keep them for 24 hours, then purge.
//!
//! Node removes `vms/<id>/` outright (`wipeSlotHome`, vm-recreate.mjs:80;
//! delete via panel-routes.mjs:7526), losing the KVM disk, the agent token and
//! the guest SSH key. Here:
//!
//! * the recycle area is `<project>/vms/.slot-trash/` (mode 0700): **inside
//!   the same directory as the slots**, so moving a slot in or out is one
//!   `rename(2)` on one mount — instant, no copy, no extra disk while kept.
//!   (SLOTDEL 12-13: the first bin lived in `<project>/data/slot-trash/`; in
//!   production `vms/` and `data/` are two bind mounts of the vm2api
//!   container, so every delete failed with `EXDEV` after the exit had already
//!   been released.) Nothing that scans `vms/` takes a dot entry for a slot:
//!   every slot listing (Rust `vm_file::list_vm_record_files` /
//!   `scan_vm_records`, Node `listVmRecordFiles` / `isVmRecordFile`, the PG
//!   reconcile and watch, backups, `slot-inventory`) wants `<id>.json` files
//!   that do not start with `.`, and `.slot-trash` is not a valid slot id
//!   either (`tests/slotdel_scan.rs` checks every scanner, Rust and Node);
//! * one entry per operation: `<id>.<epoch ms>.<8 hex>/` holding
//!   `meta.json`, `record.json` (the vm.json bytes, when there was one) and
//!   `slot/` (the whole former `vms/<id>/` tree);
//! * `meta.json` (0600) says who/why/when and the size, so the panel can list
//!   entries and count them against disk quota;
//! * an operation is two steps: [`SlotTrash::prepare`] writes the entry and
//!   proves the move can be done (same filesystem) **before** the caller
//!   touches anything else (container, exit, PG row); [`SlotTrash::commit`]
//!   does the renames and puts everything back if one of them fails. A failed
//!   or abandoned entry is removed again ([`SlotTrash::abandon`]); an entry
//!   left by a crash between the two steps has only `meta.json` and is purged
//!   by [`SlotTrash::maintain`] (`meta_only`), never restored;
//! * restore renames everything back, only when the slot id is free (no record
//!   and no directory); reset entries restore over nothing, so a reset slot
//!   must be deleted (trashed) first — the caller decides;
//! * [`SlotTrash::maintain`] is the clean-up job (startup + periodic, leader
//!   only): expiry = `trashed_at + 24 h`; entries of the old area
//!   `data/slot-trash/` are still listed, restorable (when on the same mount)
//!   and purged — moved into the new area when that is a plain rename, purged
//!   right away when they hold nothing (meta only), otherwise purged on expiry.
//!
//! What is *not* moved: the container (destroyed first by the driver, with
//! 404 confirmation), the PG `vms` row (deleted by the store layer; a restore
//! re-inserts it from `record.json`), the egress binding, CRAG seats.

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

/// Retention of a trashed slot.
pub const TRASH_RETENTION_MS: i64 = 24 * 3600 * 1000;
/// [`SlotTrash::maintain`] leaves an unfinished entry (meta only, or a commit cut between its
/// renames) alone for this long after `trashed_at`: a teardown of another process (handover,
/// standby) may still be running between its prepare and its commit.
pub const UNFINISHED_GRACE_MS: i64 = 30 * 60 * 1000;
/// Recycle area relative to the project root: next to the slots, same mount (SLOTDEL).
pub const TRASH_DIR: &str = "vms/.slot-trash";
/// The first recycle area (12-10 … 12-13): outside `vms/`, a different mount in production.
/// Only read, migrated and purged.
pub const LEGACY_TRASH_DIR: &str = "data/slot-trash";
pub const META_FILE: &str = "meta.json";
pub const RECORD_FILE: &str = "record.json";
pub const SLOT_SUBDIR: &str = "slot";
/// A deleted slot's pinned custom spec / database copy (`/specs` store `slots/<id>/`).
pub const PIN_SUBDIR: &str = "computer-spec";

/// Why a slot went to the bin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrashReason {
    Delete,
    /// Reset (both modes): the old tree is kept; the slot is rebuilt under the same id.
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

/// Which recycle area an entry lives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrashArea {
    /// `vms/.slot-trash/`.
    Current,
    /// `data/slot-trash/` (before SLOTDEL).
    Legacy,
}

/// One recycle-bin entry (`meta.json`).
#[derive(Clone, Debug, PartialEq)]
pub struct TrashEntry {
    /// Directory name under the recycle area.
    pub entry: String,
    pub slot_id: String,
    pub reason: String,
    pub trashed_at_ms: i64,
    pub expires_at_ms: i64,
    pub bytes: u64,
    pub had_record: bool,
    pub had_dir: bool,
    /// Free text from the caller (operator, request id …).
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

/// One listed entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub area: TrashArea,
    /// Directory name under its area.
    pub name: String,
    /// `None`: no readable `meta.json`.
    pub meta: Option<TrashEntry>,
    /// Neither `record.json` nor `slot/` is present: nothing to restore. A crash between
    /// [`SlotTrash::prepare`] and [`SlotTrash::commit`], or a commit that failed and could not
    /// remove its entry (the two 12-13 production leftovers of the half-deleted slot).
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
    /// The recycle area is not on the slot's filesystem: a move would be a copy. Nothing moved.
    #[error("recycle bin {bin} is on another filesystem than {slot}; nothing was moved")]
    CrossDevice { bin: String, slot: String },
    /// A rename failed and the steps already done were put back (the slot is as before).
    #[error("moving {what} into the recycle bin failed ({source}); nothing was moved")]
    MoveFailed {
        what: &'static str,
        #[source]
        source: std::io::Error,
    },
    /// A rename failed and putting the completed steps back failed too: `left` names what is
    /// still in the entry (never deleted automatically; restore or move it back by hand).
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

impl TrashError {
    /// Whether the slot's files are exactly where they were (the caller may report and stop).
    pub fn slot_untouched(&self) -> bool {
        !matches!(self, TrashError::RollbackFailed { .. })
    }
}

/// A prepared entry: `meta.json` written, same filesystem proven, nothing of the slot moved yet.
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

/// What [`SlotTrash::maintain`] did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Maintenance {
    /// Commits cut off between their two renames (crash / power cut): the directory was put
    /// back next to its record and the entry removed (slot ids).
    pub rolled_back: Vec<String>,
    /// Legacy entries renamed into the current area.
    pub migrated: Vec<String>,
    /// Entries removed (expired, meta-only, damaged and old), `area/name`.
    pub purged: Vec<String>,
    /// Entries that could not be handled this pass (`area/name: error`); retried next pass.
    pub failed: Vec<String>,
}

/// Fixed-size striped lock table count for [`SlotTrash`] (`P2-1 / N5`) so swept or missing
/// entry names can never accumulate unboundedly in memory.
const ENTRY_LOCK_STRIPES: usize = 64;

fn entry_lock_stripe(entry: &str) -> usize {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in entry.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    (h as usize) % ENTRY_LOCK_STRIPES
}

/// The recycle bin of one project.
pub struct SlotTrash {
    project_root: String,
    clock: Arc<dyn Clock>,
    /// Entries between [`SlotTrash::prepare`] and [`SlotTrash::commit`] / [`SlotTrash::abandon`]
    /// in this process: [`SlotTrash::maintain`] leaves them alone (they look meta-only while the
    /// teardown runs).
    in_flight: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// Bounded fixed-size hash-striped coordination locks (`P2-1 / N5`) shared across
    /// [`Self::restore_with_executor`] (initial snapshot & commit), [`Self::maintain`],
    /// [`Self::purge_expired`], and [`Self::purge`] so memory stays strictly O(1) while preventing
    /// concurrent sweeps from removing an entry mid-read or mid-restore!
    entry_locks: Vec<std::sync::Mutex<()>>,
    /// The `/specs` store root whose `slots/<id>/` pinned copies travel with a deleted slot.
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
        // Allocated blocks: sparse qcow2 / ext4 images count what they occupy.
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

/// fsync a directory so a rename into or out of it survives a power cut.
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

/// Prove that a rename from `from_dir` into `to_dir` works: a probe file created in `from_dir`
/// is renamed into `to_dir`, then removed. Comparing `st_dev` is not enough: two bind mounts of
/// one disk (the vm2api container's `vms/` and `data/`) have the same device number, and a
/// rename between them still fails with `EXDEV`.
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

/// Entry names are `<id>.<ms>.<hex>`: no separators, no leading dot.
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

    /// The `/specs` store whose `slots/<id>/` pinned copies travel with a slot: a delete copies
    /// them into the entry (`computer-spec/`, the store may be on another mount) and drops them
    /// from the store once committed; a restore verifies and puts them back first.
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

    /// Path of an entry's directory (current area first, then the legacy area).
    pub fn entry_path(&self, entry: &str) -> Option<String> {
        if !valid_entry_name(entry) {
            return None;
        }
        [TrashArea::Current, TrashArea::Legacy]
            .into_iter()
            .map(|a| jspath::join(&[&self.area_dir(a), entry]))
            .find(|p| Path::new(p).is_dir())
    }

    /// Step 1 of a move into the bin: check the slot, create the entry with its `meta.json`, and
    /// prove that the record and the directory can be *renamed* into it (same filesystem).
    /// Nothing of the slot is moved. On any error the entry is gone again.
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
        // Same filesystem or nothing: a cross-device "move" would copy a multi-GB disk.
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

    /// The fallible part of [`Self::prepare`] once the entry directory exists: a rename probe
    /// from `vms/` (where the record and the slot directory live) into the entry, then
    /// `meta.json`. Nothing is written into the slot's own tree.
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
        // Metadata first: a crash after this point leaves a listable, purgeable entry.
        write_private(
            &jspath::join(&[entry_dir, META_FILE]),
            &jsjson::stringify_pretty(&JsValue::Object(meta.to_json())),
        )?;
        Ok(meta)
    }

    /// Drop a prepared entry that will not be committed (the caller's next step failed).
    pub fn abandon(&self, p: Prepared) {
        let _ = fs::remove_dir_all(&p.entry_dir);
        self.set_in_flight(&p.meta.entry, false);
    }

    /// Step 2: move `vms/<id>.json` (delete) or copy its bytes (reset) and `vms/<id>/` into the
    /// prepared entry. All or nothing: a failed rename puts back what was already moved and
    /// removes the entry; only when that rollback fails too is the entry kept (and named in the
    /// error). A delete moves the directory first and the record last, so the slot "exists"
    /// (has its record) until the very last step.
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

    /// Every entry keeps the slot's pinned copy (`computer-spec/`), so it restores on its own
    /// even after the live slot and its pin are gone. A reset copies it and leaves the live pin
    /// in the store (the rebuild reads it); a delete's live pin is dropped after the commit.
    /// Nothing of the slot is moved yet when this fails.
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

    /// [`Self::prepare`] + [`Self::commit`] (callers with nothing to do in between).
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

    /// Every entry of both areas, oldest first.
    pub fn list_all(&self) -> Result<Vec<Listed>, TrashError> {
        let mut out = self.list_area(TrashArea::Current)?;
        // The legacy area is best effort: an unreadable old directory must not hide the new one.
        out.extend(self.list_area(TrashArea::Legacy).unwrap_or_default());
        out.sort_by_key(|l| {
            (
                l.meta.as_ref().map_or(i64::MIN, |m| m.trashed_at_ms),
                l.name.clone(),
            )
        });
        Ok(out)
    }

    /// All entries (both areas), oldest first. Damaged entries (no readable meta) are reported
    /// with `None`.
    pub fn list(&self) -> Result<Vec<(String, Option<TrashEntry>)>, TrashError> {
        Ok(self
            .list_all()?
            .into_iter()
            .map(|l| (l.name, l.meta))
            .collect())
    }

    /// Total bytes held by the bin (panel quota line).
    pub fn usage_bytes(&self) -> Result<u64, TrashError> {
        Ok(self
            .list_all()?
            .iter()
            .map(|l| {
                l.meta.as_ref().map_or_else(
                    || dir_size(Path::new(&jspath::join(&[&self.area_dir(l.area), &l.name]))),
                    |m| m.bytes,
                )
            })
            .sum())
    }

    /// Snapshot a single entry directly while the caller holds [`Self::lock_entry`] (`P2-2 / N6`)
    /// so concurrent maintenance removal can never interleave between directory check and `meta.json`
    /// read to produce a spurious `Damaged` error instead of `NoSuchEntry`.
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

    /// Put an entry back while holding the target slot's shared [`crate::executor::SlotExecutor`]
    /// exclusively AND this trash bin's bounded entry coordination lock (`P2-1` + `P2-2`),
    /// serializing BOTH the initial snapshot AND final restore commit against concurrent
    /// retirement, create, post-trash sweep, [`Self::maintain`], [`Self::purge_expired`], and
    /// [`Self::purge`] on the exact same entry.
    ///
    /// Restricted to `pub(crate)`: external callers MUST go through
    /// [`crate::lifecycle::SlotLifecycle::restore_from_trash`] so the owning lifecycle's executor
    /// is always used.
    pub(crate) async fn restore_with_executor(
        &self,
        entry: &str,
        exec: &crate::executor::SlotExecutor,
    ) -> Result<TrashEntry, TrashError> {
        // P2-2 (N6): Take the entry guard briefly for the initial snapshot, then release it
        // BEFORE awaiting `exec.acquire_exclusive` and revalidate inside the guard at commit!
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
        // Coordinate per-entry with `maintain()`, `purge_expired()`, and `purge()` so an expired
        // entry can never be purged mid-restore between directory rename and record rename!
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

    /// Unlocked restore implementation — ONLY reachable through [`Self::restore_with_executor`]
    /// (or `SlotLifecycle::restore_from_trash`) in non-test builds so trash restoration always
    /// serializes on the shared `SlotExecutor` and re-validates identity inside the lock.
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
        // The pinned copy first, verified against the record it belongs to: a copy that is
        // missing or altered refuses the restore with nothing moved.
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
        // The record goes last: a slot only "exists" again once its record is back.
        let publish = if let Some(mut vm) = remote_record {
            // Publish a new generation atomically. The original backup remains retryable
            // until the replacement record is durable in the live tree.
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

    /// Put the entry's `computer-spec/` copy back into the store when the entry's record pins
    /// a file. Return the pin status and any remote record needing a fresh generation.
    /// A record that pins a file needs `computer-spec/<file>` with
    /// the record's digest: without it the entry is damaged (refused, kept), never restored
    /// into a slot that cannot rebuild its computer.
    fn restore_pin(
        &self,
        name: &str,
        entry_dir: &str,
        rec_src: &str,
        slot_id: &str,
    ) -> Result<(bool, Option<JsObject>), TrashError> {
        let damaged = || TrashError::Damaged(name.to_string());
        // Nothing of an entry is followed through a symlink (Codex round 4 P2-2): `record.json`
        // must be a regular file, `slot/` and `computer-spec/` real directories, when present.
        // A dangling `record.json` link is damage, never "no record".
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
        // A `record.json` that is there but cannot be read as a record is damage: the restore
        // is refused and the entry kept, never restored as a record without a pin (Codex
        // round 3 P2).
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

    /// Delete entries whose retention has passed (and damaged ones older than the retention by
    /// their directory mtime), in both areas. Returns the purged entry names.
    /// P2-2 (N6): Coordinates per-entry through the same bounded stripe lock as `restore_with_executor`
    /// and `maintain`.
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

    /// The slot id when `l` is a current-area commit cut off after the directory rename: the
    /// slot had a record, the entry has `slot/` but no `record.json`, the record is still in
    /// `vms/` and `vms/<id>/` is free.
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

    /// The clean-up job (vm2d: once at startup and every few minutes, leader only):
    /// * a commit cut off between its two renames is undone (directory back next to its record);
    /// * meta-only entries (nothing to restore) are removed at once;
    /// * expired entries (and damaged ones older than the retention) are removed;
    /// * the remaining entries of the old `data/slot-trash/` area move into `vms/.slot-trash/`
    ///   when that is a rename (same filesystem); otherwise they stay where they are (still
    ///   listed, purged on expiry — never copied);
    /// * the old area itself is removed once it is empty.
    ///
    /// Never fails as a whole: per-entry errors are reported in `failed` and retried next pass.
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
                // Restored or purged concurrently while waiting for `entry_lock`.
                continue;
            }
            if l.area == TrashArea::Current && self.is_in_flight(&l.name) {
                // A delete / reset of this process is between prepare and commit.
                continue;
            }
            // Unfinished entries of the current area younger than the grace may belong to a
            // teardown still running elsewhere (handover): leave them for a later pass. The old
            // area is never written any more, so its leftovers go at once.
            let young = l.area == TrashArea::Current
                && l.meta
                    .as_ref()
                    .is_some_and(|m| now - m.trashed_at_ms < UNFINISHED_GRACE_MS);
            if young && (l.meta_only || self.interrupted_commit(&l).is_some()) {
                continue;
            }
            if let Some(id) = self.interrupted_commit(&l) {
                // `commit` moves the directory first and the record (or its copy) second; an
                // entry with `slot/` but no `record.json` although the slot had a record is a
                // commit that never finished. The record is still in `vms/`: put the directory
                // back next to it (one rename) and drop the entry.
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
                // A real rename probe, not `st_dev`: production's two bind mounts share it.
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
        // The old area goes once nothing is left in it (the directory only, never a file in it).
        let legacy = self.legacy_trash_dir();
        if fs::read_dir(&legacy).is_ok_and(|mut rd| rd.next().is_none()) {
            let _ = fs::remove_dir(&legacy);
        }
        out
    }

    /// Slot ids deleted into the bin (full `reason: delete` entries, either area) that have no
    /// record and no directory in `vms/` any more. vm2d releases their exit rows at startup: a
    /// delete cut off after its files reached the bin but before the exit was released (the
    /// delete releases it only after the move, SLOTDEL) would otherwise leave the id listed.
    /// Nothing here can belong to an existing slot: an id with a record or a directory is left
    /// out (restored, or re-created under the same id).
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

    /// Delete one entry now (operator "empty this item"), in either area.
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

        // Seed a valid trash entry for `vm-tr-1`.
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

        // Hold exclusive executor lock on `vm-tr-1` while restore starts!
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

        // Mutate the trash entry's generation (`trashed_at_ms`) while lock is held!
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

        // P2-1 (Round 7): Deterministic lock coordination — hold per-entry lock (simulating active
        // restore), launch real `maintain()` on a blocking thread, assert `maintain()` blocks on
        // the exact same per-entry lock until released, and finishes with 0 errors!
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

        // P2-1 (N5): Verify lock table stays strictly O(1) bounded regardless of missing/purged names!
        for k in 0..256 {
            let _ = trash.purge(&format!("missing-entry-{k}.1000.aaaa"));
        }
        assert_eq!(trash.entry_locks.len(), ENTRY_LOCK_STRIPES);

        // P2-2 (N6): Gate initial metadata-read interleaving AND `purge_expired` coordination —
        // when `purge_expired` holds the entry lock, `restore_with_executor` waits at the initial
        // snapshot and sees clean `NoSuchEntry` (NEVER `Damaged`) once `purge_expired` removes it!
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
        // Simulate maintenance winning right before restore reads metadata:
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
